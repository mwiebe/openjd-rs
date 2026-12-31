// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The agreement test of invariant P (`specs/cli/run.md` "The rerun plan"):
//! the [`ServiceManager`] is driven through every interleaving of a bounded
//! number of Service failures over small graphs of Services and Steps, and
//! what each requeue returns is compared with a reference model of How Jobs
//! Are Run "Service failure and restart" step 7.
//!
//! No process is started. The manager, its gates, its background relaunches
//! and their backoff are the real ones, on one thread with tokio's paused
//! clock. Only the launch of an instance is scripted ([`scripted_launch`]),
//! and an instance failure is a flag on the instance
//! ([`ScriptedSession::failed`]), which `published_failure` reads.
//! [`Run::run`] calls the manager in the order `execution::run_workload`
//! does, for a Task Session with no Environment that lists a Service.
//!
//! The model ([`Model`]) does not know the manager's plan or its rules. It
//! records what happened: which run of each Step it lists, and which Session
//! of each Service it depends on, every Service Session was started with,
//! and which Service Sessions every Task used. A Task is returned when the
//! spec's rules reach it through those records.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use openjd_model::StepDependencyGraph;

// ---------------------------------------------------------------- the seams

/// A Service Session a scripted launch began: what
/// [`Instance::scripted`](super::Instance) holds in place of a real one.
pub(super) struct ScriptedSession {
    /// The instance has failed: `published_failure` reports it.
    pub(super) failed: bool,
}

/// The script of a manager's launches ([`Shared::script`]).
#[derive(Default)]
pub(super) struct Script {
    model: Model,
    /// The Services whose next relaunch in their Session fails to start, so
    /// that they begin a new one.
    fails_in_session: BTreeSet<usize>,
}

/// The scripted result of launching `inst`, when the manager has a script.
pub(super) fn scripted_launch(
    inst: &mut Instance,
    shared: &Shared,
) -> Option<Result<Launch, FailureKind>> {
    let mut script = shared.script.lock().unwrap();
    let script = script.as_mut()?;
    let model = &mut script.model;
    model.note_ended(&shared.ended.lock().unwrap(), Phase::Gate);
    let service = model.graph.service_index(&inst.service.name);
    let relaunch = inst.scripted.is_some();
    model.check_launch(service);
    let current: Vec<Option<u32>> = model.graph.services[service]
        .depends_on
        .iter()
        .map(|d| model.ready.get(d).copied())
        .collect();
    if relaunch {
        // What the Session's `action_check` refuses: a dependency that is
        // not READY, or is READY in another Session.
        let held = &model.sessions[inst.session_number.unwrap() as usize].depends_on;
        if current != held.iter().copied().map(Some).collect::<Vec<_>>() {
            return Some(Ok(Launch::Regate));
        }
        if script.fails_in_session.remove(&service) {
            return Some(Err(FailureKind::Start("scripted".into())));
        }
    } else {
        script.fails_in_session.remove(&service);
        let number = shared.session_counter.fetch_add(1, Ordering::SeqCst);
        assert_eq!(number as usize, model.sessions.len());
        inst.session_number = Some(number);
        inst.endpoints = Some(ServiceEndpoints::new(inst.service.name.clone(), Vec::new()));
        model.begin_session(service, &current);
    }
    model.ready.insert(service, inst.session_number.unwrap());
    inst.scripted = Some(ScriptedSession { failed: false });
    Some(Ok(Launch::Ready))
}

// ---------------------------------------------------------------- the graphs

#[derive(Clone, Copy, Debug, PartialEq)]
enum Policy {
    Keep,
    Rerun,
    /// No `restartPolicy`: `maxRestarts` 0, and `completedTasks` read as
    /// `RERUN`. Its failure fails the run, so none is injected.
    Omitted,
}

#[derive(Clone, Debug)]
struct ServiceShape {
    name: String,
    policy: Policy,
    lists_steps: BTreeSet<usize>,
    depends_on: BTreeSet<usize>,
    scope: BTreeSet<usize>,
}

#[derive(Clone, Debug)]
struct StepShape {
    name: String,
    lists_services: BTreeSet<usize>,
    lists_steps: BTreeSet<usize>,
}

#[derive(Clone, Debug, Default)]
struct Graph {
    services: Vec<ServiceShape>,
    steps: Vec<StepShape>,
    /// Declare the Services in the reverse order, dependents first.
    dependents_first: bool,
}

impl Graph {
    /// `services`: name, policy, listed Steps, listed Services. `steps`:
    /// name, listed Services, listed Steps. Names are looked up in the lists.
    fn of(
        services: &[(&str, Policy, &[&str], &[&str])],
        steps: &[(&str, &[&str], &[&str])],
    ) -> Graph {
        let service = |n: &&str| services.iter().position(|s| s.0 == *n).unwrap();
        let step = |n: &&str| steps.iter().position(|s| s.0 == *n).unwrap();
        let mut graph = Graph {
            services: services
                .iter()
                .map(|(name, policy, lists_steps, lists_services)| ServiceShape {
                    name: name.to_string(),
                    policy: *policy,
                    lists_steps: lists_steps.iter().map(step).collect(),
                    depends_on: lists_services.iter().map(service).collect(),
                    scope: BTreeSet::new(),
                })
                .collect(),
            steps: steps
                .iter()
                .map(|(name, lists_services, lists_steps)| StepShape {
                    name: name.to_string(),
                    lists_services: lists_services.iter().map(service).collect(),
                    lists_steps: lists_steps.iter().map(step).collect(),
                })
                .collect(),
            dependents_first: false,
        };
        assert!(graph.resolve_scopes());
        graph
    }

    /// The graph the bits of `code` give, when it is a valid Job with a
    /// Service that a `RERUN` of another can reach. A Service lists only
    /// Services before it, and a Step only Steps before it.
    fn from_code(services: usize, steps: usize, mut code: u64) -> Option<Graph> {
        let mut take = |n: usize| {
            let bits = code & ((1 << n) - 1);
            code >>= n;
            (0..n)
                .filter(|i| bits & (1 << i) != 0)
                .collect::<BTreeSet<_>>()
        };
        let mut graph = Graph {
            dependents_first: !take(1).is_empty(),
            ..Graph::default()
        };
        for i in 0..services {
            let lists_steps = take(steps);
            let depends_on = take(i);
            let policy = match take(2).into_iter().map(|b| 1 << b).sum::<usize>() {
                0 => Policy::Keep,
                1 | 2 => Policy::Rerun,
                _ => Policy::Omitted,
            };
            graph.services.push(ServiceShape {
                name: format!("V{i}"),
                policy,
                lists_steps,
                depends_on,
                scope: BTreeSet::new(),
            });
        }
        for i in 0..steps {
            graph.steps.push(StepShape {
                name: format!("S{i}"),
                lists_services: take(services),
                lists_steps: take(i),
            });
        }
        (graph.resolve_scopes() && graph.a_rerun_reaches_a_consumer()).then_some(graph)
    }

    /// The number of bits [`from_code`](Self::from_code) reads.
    fn code_bits(services: usize, steps: usize) -> usize {
        1 + services * (steps + 2 + steps) + services * (services - 1) / 2 + steps * (steps - 1) / 2
    }

    /// Compute every Service's scope (Template Schemas §9.1): the Steps that
    /// list it, or list a Service that depends on it. Whether each is
    /// non-empty and the Steps can be ordered.
    fn resolve_scopes(&mut self) -> bool {
        let mut scopes: Vec<BTreeSet<usize>> = (0..self.services.len())
            .map(|v| {
                (0..self.steps.len())
                    .filter(|s| self.steps[*s].lists_services.contains(&v))
                    .collect()
            })
            .collect();
        for _ in 0..self.services.len() {
            for v in 0..self.services.len() {
                for d in self.services[v].depends_on.clone() {
                    let steps = scopes[v].clone();
                    scopes[d].extend(steps);
                }
            }
        }
        for (service, scope) in self.services.iter_mut().zip(scopes) {
            service.scope = scope;
        }
        if self.services.iter().any(|v| v.scope.is_empty()) {
            return false;
        }
        let mut done: BTreeSet<usize> = BTreeSet::new();
        for _ in 0..self.steps.len() {
            for s in 0..self.steps.len() {
                let ready = self.steps[s].lists_steps.is_subset(&done)
                    && self
                        .services
                        .iter()
                        .filter(|v| v.scope.contains(&s))
                        .all(|v| v.lists_steps.is_subset(&done));
                if ready {
                    done.insert(s);
                }
            }
        }
        done.len() == self.steps.len()
    }

    /// Whether some Service that can be relaunched under `RERUN` has a Step
    /// in its scope that another Service lists.
    fn a_rerun_reaches_a_consumer(&self) -> bool {
        self.services.iter().any(|a| {
            a.policy == Policy::Rerun
                && self
                    .services
                    .iter()
                    .any(|b| !b.lists_steps.is_disjoint(&a.scope))
        })
    }

    fn service_index(&self, name: &str) -> usize {
        self.services.iter().position(|v| v.name == name).unwrap()
    }

    fn step_index(&self, name: &str) -> usize {
        self.steps.iter().position(|s| s.name == name).unwrap()
    }

    fn step_names(&self, steps: &BTreeSet<usize>) -> BTreeSet<String> {
        steps.iter().map(|s| self.steps[*s].name.clone()).collect()
    }

    /// The Job of this graph, created from a template by `openjd-model`,
    /// and the order its Steps run in.
    fn job(&self) -> (Job, Vec<usize>) {
        use serde_json::json;
        let service_entries = |set: &BTreeSet<usize>| -> Vec<serde_json::Value> {
            set.iter()
                .map(|v| json!({"service": self.services[*v].name}))
                .collect()
        };
        let step_entries = |set: &BTreeSet<usize>| -> Vec<serde_json::Value> {
            set.iter()
                .map(|s| json!({"dependsOn": self.steps[*s].name}))
                .collect()
        };
        let with_dependencies = |mut value: serde_json::Value, deps: Vec<serde_json::Value>| {
            if !deps.is_empty() {
                value["dependencies"] = deps.into();
            }
            value
        };
        let mut services: Vec<serde_json::Value> = self
            .services
            .iter()
            .map(|v| {
                let mut value = json!({
                    "name": v.name,
                    "ports": [{"name": "main"}],
                    "healthCheck": {"type": "STDOUT"},
                    "script": {"actions": {"onRun": {"command": "run"}}}
                });
                match v.policy {
                    Policy::Keep => {
                        value["restartPolicy"] = json!({"maxRestarts": 9, "completedTasks": "KEEP"})
                    }
                    Policy::Rerun => {
                        value["restartPolicy"] =
                            json!({"maxRestarts": 9, "completedTasks": "RERUN"})
                    }
                    Policy::Omitted => {}
                }
                let mut deps = step_entries(&v.lists_steps);
                deps.extend(service_entries(&v.depends_on));
                with_dependencies(value, deps)
            })
            .collect();
        if self.dependents_first {
            services.reverse();
        }
        let steps: Vec<serde_json::Value> = self
            .steps
            .iter()
            .map(|s| {
                let mut deps = service_entries(&s.lists_services);
                deps.extend(step_entries(&s.lists_steps));
                with_dependencies(
                    json!({
                        "name": s.name,
                        "script": {"actions": {"onRun": {"command": "run"}}}
                    }),
                    deps,
                )
            })
            .collect();
        let template = openjd_model::decode_job_template(
            json!({
                "specificationVersion": "jobtemplate-2023-09",
                "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
                "name": "J",
                "services": services,
                "steps": steps
            }),
            Some(&["SERVICE", "ENV_PARAMS", "EXPR"]),
            &openjd_model::CallerLimits::default(),
        )
        .unwrap_or_else(|e| panic!("{e}\n{self:#?}"));
        let job = openjd_model::create_job(
            &template,
            &[],
            &JobParameterValues::new(),
            &template.default_validation_context(),
        )
        .unwrap_or_else(|e| panic!("{e}\n{self:#?}"));
        let ordered = super::super::with_implied_step_dependencies(&job);
        let order = StepDependencyGraph::new(&ordered)
            .and_then(|g| g.topo_sorted())
            .unwrap();
        (job, order)
    }
}

// ------------------------------------------------------- the reference model

/// What a Service Session was started with.
struct SessionRecord {
    service: usize,
    /// The run of each Step the Service lists that had completed.
    lists: Vec<(usize, u32)>,
    /// The Session each Service it depends on was READY in, in the order of
    /// `ServiceShape::depends_on`.
    depends_on: Vec<u32>,
}

/// A Task that ran, or is running: the Session it used of each Service in
/// whose scope it falls.
struct TaskRecord {
    sessions: Vec<u32>,
}

#[derive(Default)]
struct StepRecord {
    /// How many times the Step has been returned to pending.
    run: u32,
    tasks: Vec<TaskRecord>,
    complete: bool,
}

/// What the manager was doing when it ended the Sessions a
/// [`Model::note_ended`] reads.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    Gate,
    ScopeCompleted,
    Requeue,
}

/// How Jobs Are Run "Service failure and restart" step 7 over the records
/// of what happened. A broken rule is a violation, reported with the
/// interleaving that led to it.
#[derive(Default)]
struct Model {
    graph: Graph,
    sessions: Vec<SessionRecord>,
    steps: Vec<StepRecord>,
    /// The Session each READY Service is READY in.
    ready: BTreeMap<usize, u32>,
    /// The scopes of the Services whose `RERUN` the runner has observed
    /// since the last requeue.
    observed: BTreeSet<usize>,
    /// How many entries of `Shared::ended` have been read.
    ended_read: usize,
    violations: Vec<String>,
}

impl Model {
    fn violation(&mut self, what: String) {
        self.violations.push(what);
    }

    /// Whether the Service's `completedTasks`, or its omission, returns its
    /// scope when it is stopped and started again (step 8, last sentences).
    fn returns_scope(&self, service: usize) -> bool {
        self.graph.services[service].policy != Policy::Keep
    }

    /// A Service in whose scope Tasks are returned was observed: its scope
    /// returns to pending (step 7, first sentence).
    fn observe_rerun(&mut self, service: usize) {
        let scope = self.graph.services[service].scope.clone();
        self.observed.extend(scope);
    }

    /// The instance of `service` failed.
    fn observe_failure(&mut self, service: usize) {
        self.ready.remove(&service);
        if self.graph.services[service].policy == Policy::Rerun {
            self.observe_rerun(service);
        }
    }

    /// The Session consumed the results of a Step of `returned`: it waited
    /// on that Step, or on a Service whose Session did.
    fn consumed(&self, session: u32, returned: &BTreeSet<usize>) -> bool {
        let record = &self.sessions[session as usize];
        record.lists.iter().any(|(step, _)| returned.contains(step))
            || record
                .depends_on
                .iter()
                .any(|d| self.consumed(*d, returned))
    }

    /// The Steps the observed `RERUN`s return, from the Tasks that ran:
    ///
    /// - every Step of the observed scopes;
    /// - a Step whose Tasks consumed the results of a returned Step it lists;
    /// - a Step with a Task that used a Session, of a Service whose
    ///   `completedTasks` returns its scope, that consumed the results of a
    ///   returned Step.
    fn returned(&self) -> BTreeSet<usize> {
        let mut returned = self.observed.clone();
        loop {
            let before = returned.len();
            for (s, step) in self.steps.iter().enumerate() {
                let through_a_step = !step.tasks.is_empty()
                    && !self.graph.steps[s].lists_steps.is_disjoint(&returned);
                let through_a_service = step.tasks.iter().any(|t| {
                    t.sessions.iter().any(|n| {
                        self.returns_scope(self.sessions[*n as usize].service)
                            && self.consumed(*n, &returned)
                    })
                });
                if through_a_step || through_a_service {
                    returned.insert(s);
                }
            }
            if returned.len() == before {
                return returned;
            }
        }
    }

    /// Lifecycle constraint 2: no action of `service` begins while a Step it
    /// lists has not completed or is being returned.
    fn check_launch(&mut self, service: usize) {
        let returned = self.returned();
        for step in self.graph.services[service].lists_steps.clone() {
            if !self.steps[step].complete || returned.contains(&step) {
                self.violation(format!(
                    "{} is launched while {}, which it lists, is {}",
                    self.graph.services[service].name,
                    self.graph.steps[step].name,
                    if self.steps[step].complete {
                        "being returned"
                    } else {
                        "not complete"
                    }
                ));
            }
        }
    }

    /// `service` begins a Session, with the Services it depends on READY in
    /// the Sessions `depends_on`.
    fn begin_session(&mut self, service: usize, depends_on: &[Option<u32>]) {
        if depends_on.contains(&None) {
            self.violation(format!(
                "{} is started while a Service it depends on is not READY",
                self.graph.services[service].name
            ));
        }
        self.sessions.push(SessionRecord {
            service,
            lists: self.graph.services[service]
                .lists_steps
                .iter()
                .map(|s| (*s, self.steps[*s].run))
                .collect(),
            depends_on: depends_on.iter().flatten().copied().collect(),
        });
    }

    /// Read the names the manager added to `ended` since the last call: the
    /// Sessions it ended, in `phase`.
    fn note_ended(&mut self, ended: &[String], phase: Phase) -> BTreeSet<usize> {
        let batch: BTreeSet<usize> = ended[self.ended_read..]
            .iter()
            .map(|n| self.graph.service_index(n))
            .collect();
        self.ended_read = ended.len();
        if phase == Phase::Gate {
            for service in &batch {
                // Step 8: only a dependent that holds the endpoints of a
                // Session that is over, or about to be, is stopped.
                let stale = self.ready.get(service).is_some_and(|n| {
                    let held = &self.sessions[*n as usize].depends_on;
                    self.graph.services[*service]
                        .depends_on
                        .iter()
                        .zip(held)
                        .any(|(d, n)| self.ready.get(d) != Some(n) || batch.contains(d))
                });
                if !stale {
                    self.violation(format!(
                        "{} is stopped at a gate though it holds no old endpoint",
                        self.graph.services[*service].name
                    ));
                }
                if self.returns_scope(*service) {
                    self.observe_rerun(*service);
                }
            }
        }
        for service in &batch {
            self.ready.remove(service);
        }
        batch
    }

    /// The Session `n` is the one its Service is READY in, and what it was
    /// started with is what stands now.
    fn is_current(&self, n: u32) -> bool {
        let record = &self.sessions[n as usize];
        self.ready.get(&record.service) == Some(&n)
            && record
                .lists
                .iter()
                .all(|(s, run)| self.steps[*s].complete && self.steps[*s].run == *run)
            && record.depends_on.iter().all(|d| self.is_current(*d))
    }

    /// A Task of `step` starts: what the Step lists has completed, every
    /// Service in whose scope it falls is READY and consumed results that
    /// stand, and the Step is not one being returned.
    fn start_task(&mut self, step: usize) {
        let name = self.graph.steps[step].name.clone();
        if self.returned().contains(&step) {
            self.violation(format!(
                "a Task of {name} starts while it is being returned"
            ));
        }
        if let Some(s) = self.graph.steps[step]
            .lists_steps
            .iter()
            .find(|s| !self.steps[**s].complete)
        {
            let listed = self.graph.steps[*s].name.clone();
            self.violation(format!("a Task of {name} starts before {listed} completes"));
        }
        let mut sessions = Vec::new();
        for (v, service) in self.graph.services.iter().enumerate() {
            if service.scope.contains(&step) {
                sessions.push((v, self.ready.get(&v).copied()));
            }
        }
        for (v, session) in &sessions {
            if !session.is_some_and(|n| self.is_current(n)) {
                self.violation(format!(
                    "a Task of {name} starts while {} is not READY with current results",
                    self.graph.services[*v].name
                ));
            }
        }
        self.steps[step].tasks.push(TaskRecord {
            sessions: sessions.into_iter().filter_map(|(_, n)| n).collect(),
        });
    }

    /// The requeue returned the Steps `returned`.
    fn requeue(&mut self, returned: &BTreeSet<usize>) {
        for s in returned {
            let step = &mut self.steps[*s];
            step.run += 1;
            step.tasks.clear();
            step.complete = false;
        }
        self.observed.clear();
    }
}

// -------------------------------------------------------- the interleavings

/// When the runner observes an injected instance failure.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Observed {
    /// While a Task runs, by the in-Task watcher.
    InTask,
    /// While an Environment is entered or exited: deferred to the next gate.
    Deferred,
    /// By the poll of a gate, with every other one published by then.
    AtGate,
}

/// Where the script may inject a failure: the Step the runner is at, and
/// how the failure is observed there.
#[derive(Clone, Debug, PartialEq)]
struct Point {
    step: Option<String>,
    observed: Observed,
}

/// One injected failure.
#[derive(Clone, Debug, PartialEq)]
struct Failure {
    service: usize,
    /// The relaunch fails in the Service Session, and the next begins a new
    /// one (through `Outcome::Regate` for a Service that depends on others).
    new_session: bool,
    /// The relaunch has finished before the runner goes on, so the in-Task
    /// watcher promotes it; otherwise the next gate waits for it. Only for a
    /// failure observed in a Task.
    settles: bool,
}

/// What decides each choice of an interleaving.
trait Choose {
    /// Which of `options` to take at `point`, or none.
    fn choose(&mut self, point: &Point, options: &[Failure]) -> Option<usize>;
}

/// Every interleaving with at most `max_failures` failures, one after
/// another: each run replays the choices of the last up to the last one that
/// has another option left.
struct Exhaustive {
    max_failures: usize,
    failures: usize,
    at: usize,
    /// The option taken (0 is none) and the number of options of each choice.
    taken: Vec<(usize, usize)>,
}

impl Exhaustive {
    fn new(max_failures: usize) -> Self {
        Self {
            max_failures,
            failures: 0,
            at: 0,
            taken: Vec::new(),
        }
    }

    /// Move to the next interleaving; `false` after the last.
    fn advance(&mut self) -> bool {
        self.failures = 0;
        self.at = 0;
        while let Some((taken, count)) = self.taken.pop() {
            if taken + 1 < count {
                self.taken.push((taken + 1, count));
                return true;
            }
        }
        false
    }
}

impl Choose for Exhaustive {
    fn choose(&mut self, _: &Point, options: &[Failure]) -> Option<usize> {
        if self.failures == self.max_failures || options.is_empty() {
            return None;
        }
        if self.at == self.taken.len() {
            self.taken.push((0, options.len() + 1));
        }
        let (taken, count) = self.taken[self.at];
        assert_eq!(count, options.len() + 1, "a replay is deterministic");
        self.at += 1;
        self.failures += usize::from(taken > 0);
        taken.checked_sub(1)
    }
}

/// The failures of one named case, each taken the first time the run is at
/// its point, in order.
struct Named(Vec<(Point, Failure)>);

impl Choose for Named {
    fn choose(&mut self, point: &Point, options: &[Failure]) -> Option<usize> {
        let (at, failure) = self.0.first()?;
        if at != point {
            return None;
        }
        let taken = options.iter().position(|o| o == failure)?;
        self.0.remove(0);
        Some(taken)
    }
}

/// The Tasks of every Step: two, so that a failure can come between them.
const TASKS: usize = 2;

/// What happened in one run that broke no rule.
#[derive(Debug)]
struct Ran {
    /// What each requeue returned that had a Task.
    requeues: Vec<BTreeSet<String>>,
    log: Vec<String>,
}

/// One run of a Job through the manager, in the order `run_workload` calls
/// it.
struct Run<'a> {
    graph: &'a Graph,
    manager: ServiceManager,
    choices: &'a mut dyn Choose,
    /// What happened, for a violation's report.
    log: Vec<String>,
    /// What each requeue returned that had a Task.
    requeues: Vec<BTreeSet<String>>,
}

impl<'a> Run<'a> {
    fn new(graph: &'a Graph, job: &Job, order: &[usize], choices: &'a mut dyn Choose) -> Self {
        let mut manager = tests::empty_manager();
        manager.register(job, &[], order);
        *manager.shared.script.lock().unwrap() = Some(Script {
            model: Model {
                graph: graph.clone(),
                steps: graph.steps.iter().map(|_| StepRecord::default()).collect(),
                ..Model::default()
            },
            ..Script::default()
        });
        Self {
            graph,
            manager,
            choices,
            log: Vec::new(),
            requeues: Vec::new(),
        }
    }

    fn with_model<T>(&self, f: impl FnOnce(&mut Model) -> T) -> T {
        f(&mut self
            .manager
            .shared
            .script
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .model)
    }

    fn note_ended(&self, phase: Phase) -> BTreeSet<usize> {
        let ended = tests::ended(&self.manager);
        self.with_model(|m| m.note_ended(&ended, phase))
    }

    /// Let the script inject a failure of a READY Service whose scope has
    /// work left, and return its index in the manager.
    fn inject(&mut self, point: &Point) -> Option<(usize, Failure)> {
        let mut options = Vec::new();
        let mut index = Vec::new();
        for (idx, m) in self.manager.services.iter().enumerate() {
            let service = self.graph.service_index(&m.key.name);
            let State::Ready(inst) = &m.state else {
                continue;
            };
            let failed = inst.scripted.as_ref().unwrap().failed;
            if failed
                || m.stop.is_cancelled()
                || self.graph.services[service].policy == Policy::Omitted
            {
                continue;
            }
            for new_session in [false, true] {
                for settles in [false, true] {
                    if settles && point.observed != Observed::InTask {
                        continue;
                    }
                    options.push(Failure {
                        service,
                        new_session,
                        settles,
                    });
                    index.push(idx);
                }
            }
        }
        let taken = self.choices.choose(point, &options)?;
        let (idx, failure) = (index[taken], options.swap_remove(taken));
        self.log.push(format!(
            "{} fails {:?} at {:?} (new Session: {}, settles: {})",
            self.graph.services[failure.service].name,
            point.observed,
            point.step,
            failure.new_session,
            failure.settles
        ));
        let State::Ready(inst) = &mut self.manager.services[idx].state else {
            unreachable!("an option is READY");
        };
        inst.scripted.as_mut().unwrap().failed = true;
        let mut guard = self.manager.shared.script.lock().unwrap();
        let script = guard.as_mut().unwrap();
        script.model.observe_failure(failure.service);
        if failure.new_session {
            script.fails_in_session.insert(failure.service);
        } else {
            script.fails_in_session.remove(&failure.service);
        }
        drop(guard);
        Some((idx, failure))
    }

    fn detected(idx: usize) -> Detected {
        Detected {
            idx,
            failure: InstanceFailure::Exit(driver_lost_exit()),
        }
    }

    /// `RunContext::gate_services`, with any failures published before its
    /// poll.
    async fn gate(&mut self, step: Option<&str>) {
        let point = Point {
            step: step.map(str::to_string),
            observed: Observed::AtGate,
        };
        while self.inject(&point).is_some() {}
        let outcome = self.manager.gate(&[]).await.unwrap();
        assert!(outcome.failure.is_empty(), "{:?}", outcome.failure);
        self.note_ended(Phase::Gate);
    }

    /// `RunContext::gate_services_for_step`: whether `step` waits for the
    /// requeue.
    async fn gate_for_step(&mut self, step: &str) -> bool {
        self.gate(Some(step)).await;
        self.manager.rerun_is_pending()
            && (self.manager.held_for_step(step).is_some() || self.manager.rerun_returns(step))
    }

    /// Failures observed while the Step's Environments are entered or
    /// exited (`watch_services_while`).
    fn environment_action(&mut self, step: &str) {
        let point = Point {
            step: Some(step.to_string()),
            observed: Observed::Deferred,
        };
        while let Some((idx, _)) = self.inject(&point) {
            self.manager.defer_failure(&Self::detected(idx));
        }
    }

    /// `RunContext::run_task` from its gate on; whether the Task completed.
    async fn run_task(&mut self, step: &str) -> bool {
        let s = self.graph.step_index(step);
        if self.gate_for_step(step).await {
            return false;
        }
        self.log.push(format!("a Task of {step} runs"));
        self.with_model(|m| m.start_task(s));
        let point = Point {
            step: Some(step.to_string()),
            observed: Observed::InTask,
        };
        while let Some((idx, failure)) = self.inject(&point) {
            let detected = self.manager.failures_observed_with(Self::detected(idx));
            let scopes = self.manager.begin_recovery(detected).await;
            if failure.settles {
                // Past every backoff: the paused clock moves only when
                // nothing else can run.
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
            assert_eq!(self.manager.promote_finished_relaunches().await, None);
            if scopes.iter().any(|scope| scope.contains(step)) {
                // Canceled: it did not complete, but it ran.
                return false;
            }
        }
        true
    }

    /// The requeue of `run_workload`: compare what the plan returns with
    /// what the model does.
    async fn requeue(&mut self) -> BTreeSet<String> {
        let (expected, with_tasks, live) = self.with_model(|m| {
            let expected = m.returned();
            let with_tasks: BTreeSet<usize> = (0..m.steps.len())
                .filter(|s| !m.steps[*s].tasks.is_empty())
                .collect();
            // Step 7: a Service with a Session that consumed the results of
            // a returned Step is stopped, and no other.
            let live: BTreeSet<usize> = m
                .ready
                .iter()
                .filter(|(_, n)| m.consumed(**n, &expected))
                .map(|(v, _)| *v)
                .collect();
            (expected, with_tasks, live)
        });
        let (outcome, plan) = self.manager.apply_rerun_plan().await;
        assert!(outcome.failure.is_empty(), "{:?}", outcome.failure);
        let stopped = self.note_ended(Phase::Requeue);
        let returned: BTreeSet<usize> = plan
            .returned()
            .iter()
            .map(|n| self.graph.step_index(n))
            .collect();
        let names = |steps: &BTreeSet<usize>| self.graph.step_names(steps);
        self.log
            .push(format!("requeue: returns {:?}", names(&returned)));
        // A Step without a Task has nothing to return, so the plan may name
        // it where the model does not.
        let returned_tasks: BTreeSet<usize> = returned.intersection(&with_tasks).copied().collect();
        let expected_tasks: BTreeSet<usize> = expected.intersection(&with_tasks).copied().collect();
        self.with_model(|m| {
            if returned_tasks != expected_tasks || !expected.is_subset(&returned) {
                m.violation(format!(
                    "the requeue returns {:?}; step 7 returns {:?} (with a Task: {:?})",
                    names(&returned),
                    names(&expected),
                    names(&with_tasks)
                ));
            }
            if stopped != live {
                m.violation(format!(
                    "the requeue stops Services {stopped:?}; step 7 stops {live:?}"
                ));
            }
            m.requeue(&returned);
        });
        self.requeues.push(names(&returned_tasks));
        plan.returned().clone()
    }

    /// Run the Job to its end; the violations are returned as one report.
    async fn run(mut self, job: &Job, order: &[usize]) -> Result<Ran, String> {
        let selected: BTreeSet<String> = job.steps.iter().map(|s| s.name.clone()).collect();
        let mut completed: BTreeSet<String> = BTreeSet::new();
        let mut tasks_done: BTreeMap<String, usize> = BTreeMap::new();
        for round in 0.. {
            if round > 40 {
                self.with_model(|m| m.violation("the run does not end".into()));
                break;
            }
            self.gate(None).await;
            let mut rerun = false;
            for (pos, &idx) in order.iter().enumerate() {
                let step = job.steps[idx].name.clone();
                if completed.contains(&step) {
                    continue;
                }
                self.manager
                    .activate_for_step(&step, &completed, &selected)
                    .unwrap();
                if self.gate_for_step(&step).await {
                    rerun = true;
                    break;
                }
                self.environment_action(&step);
                let done = tasks_done.entry(step.clone()).or_default();
                while *done < TASKS && self.run_task(&step).await {
                    *done += 1;
                }
                let waits = *done < TASKS;
                let remaining: BTreeSet<String> = order[pos + 1..]
                    .iter()
                    .map(|&i| job.steps[i].name.clone())
                    .filter(|n| !completed.contains(n))
                    .collect();
                if !waits {
                    self.manager.complete_scopes(&remaining);
                    if remaining.is_empty() {
                        self.manager.complete_all_scopes();
                    }
                }
                self.environment_action(&step);
                if waits {
                    rerun = true;
                    break;
                }
                let failures = self.manager.stop_completed_scopes(&remaining).await;
                assert!(failures.unwrap().is_empty());
                for service in self.note_ended(Phase::ScopeCompleted) {
                    let name = &self.graph.services[service].name;
                    self.log.push(format!("the scope of {name} completes"));
                }
                let s = self.graph.step_index(&step);
                self.with_model(|m| m.steps[s].complete = true);
                completed.insert(step);
                if self.manager.rerun_is_pending() {
                    rerun = true;
                    break;
                }
            }
            if self.with_model(|m| !m.violations.is_empty()) {
                break;
            }
            if !rerun {
                self.manager.complete_all_scopes();
                break;
            }
            self.gate(None).await;
            for name in self.requeue().await {
                completed.remove(&name);
                tasks_done.remove(&name);
            }
        }
        let failures = self.manager.stop_all().await.unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        let violations = self.with_model(|m| {
            if m.violations.is_empty() && m.steps.iter().any(|s| !s.complete) {
                m.violation("the run ends with a Step that has not completed".into());
            }
            std::mem::take(&mut m.violations)
        });
        if violations.is_empty() {
            return Ok(Ran {
                requeues: self.requeues,
                log: self.log,
            });
        }
        Err(format!(
            "{}\nafter:\n  {}\n{:#?}",
            violations.join("\n"),
            self.log.join("\n  "),
            self.graph
        ))
    }
}

/// Run one interleaving of `graph` on a paused clock.
fn run_one(
    runtime: &tokio::runtime::Runtime,
    graph: &Graph,
    (job, order): &(Job, Vec<usize>),
    choices: &mut dyn Choose,
) -> Result<Ran, String> {
    let run = Run::new(graph, job, order, choices);
    runtime.block_on(run.run(job, order))
}

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

/// How much [`run_every`] covered.
#[derive(Debug, Default, Clone, Copy)]
struct Covered {
    graphs: usize,
    interleavings: usize,
    requeues: usize,
}

/// Run every interleaving of at most `max_failures` failures over each of
/// `graphs`, on `threads` threads, and panic on the first violation.
fn run_every(graphs: &[Graph], max_failures: usize, threads: usize) -> Covered {
    let covered = Mutex::new(Covered::default());
    std::thread::scope(|scope| {
        for t in 0..threads {
            let covered = &covered;
            scope.spawn(move || {
                QUIET.set(true);
                let runtime = paused_runtime();
                for graph in graphs.iter().skip(t).step_by(threads) {
                    let job = graph.job();
                    let mut choices = Exhaustive::new(max_failures);
                    let mut mine = Covered {
                        graphs: 1,
                        ..Covered::default()
                    };
                    loop {
                        match run_one(&runtime, graph, &job, &mut choices) {
                            Ok(ran) => mine.requeues += ran.requeues.len(),
                            Err(report) => panic!("{report}"),
                        }
                        mine.interleavings += 1;
                        if !choices.advance() {
                            break;
                        }
                    }
                    let mut all = covered.lock().unwrap();
                    all.graphs += mine.graphs;
                    all.interleavings += mine.interleavings;
                    all.requeues += mine.requeues;
                }
            });
        }
    });
    let covered = *covered.lock().unwrap();
    covered
}

thread_local! {
    /// Leave out the run's log lines on this thread: the enumerator's runs
    /// would write millions.
    pub(super) static QUIET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `count` valid graphs of `services` Services and `steps` Steps, from a
/// fixed sequence of codes (a full-period linear congruential generator).
fn sampled_graphs(services: usize, steps: usize, count: usize) -> Vec<Graph> {
    let bits = Graph::code_bits(services, steps);
    let mut state: u64 = 0x5EED;
    let mut out = Vec::new();
    while out.len() < count {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        // The high bits: the low ones of such a generator have short periods.
        out.extend(Graph::from_code(services, steps, state >> (64 - bits)));
    }
    out
}

/// The number of threads an enumeration uses.
const THREADS: usize = 4;

/// Every interleaving of one failure over sampled graphs of 2 Services and
/// 3 Steps, and of 3 Services and 4 Steps, and over the largest graph of the
/// named cases.
#[test]
fn every_requeue_agrees_with_step_7_after_one_failure() {
    let mut graphs = sampled_graphs(2, 3, 100);
    graphs.extend(sampled_graphs(3, 4, 200));
    graphs.push(chain_of_consumers());
    let covered = run_every(&graphs, 1, THREADS);
    println!("{covered:?}");
    assert!(covered.interleavings > 15_000, "{covered:?}");
}

/// Every interleaving of two failures over fewer of them, and over the other
/// graphs of the named cases.
#[test]
fn every_requeue_agrees_with_step_7_after_two_failures() {
    let mut graphs = sampled_graphs(2, 3, 6);
    graphs.extend(sampled_graphs(3, 4, 2));
    graphs.extend([held_consumer(), consumer_mid_step()]);
    let covered = run_every(&graphs, 2, THREADS);
    println!("{covered:?}");
    assert!(covered.interleavings > 20_000, "{covered:?}");
}

/// The same check over many more graphs, for a change to the plan, the hold
/// or the requeue: `cargo test -p openjd-cli --bins -- --ignored wider`.
#[test]
#[ignore = "takes several minutes"]
fn every_requeue_agrees_with_step_7_over_a_wider_sample() {
    let mut graphs = sampled_graphs(2, 3, 60);
    graphs.extend(sampled_graphs(3, 4, 40));
    graphs.push(chain_of_consumers());
    println!("two failures: {:?}", run_every(&graphs, 2, THREADS));
    let graphs = sampled_graphs(3, 4, 4000);
    println!("one failure: {:?}", run_every(&graphs, 1, THREADS));
}

/// A run of `graph` with the failures `named`, each of which must happen.
fn run_named(graph: &Graph, named: Vec<(Point, Failure)>) -> Ran {
    let mut choices = Named(named);
    let ran = run_one(&paused_runtime(), graph, &graph.job(), &mut choices)
        .unwrap_or_else(|report| panic!("{report}"));
    assert_eq!(choices.0, [], "{:#?}", ran.log);
    ran
}

/// `service` fails while `step` is at a point of the kind `observed`.
fn fails(
    graph: &Graph,
    service: &str,
    step: &str,
    observed: Observed,
    new_session: bool,
) -> (Point, Failure) {
    (
        Point {
            step: Some(step.to_string()),
            observed,
        },
        Failure {
            service: graph.service_index(service),
            new_session,
            settles: observed == Observed::InTask,
        },
    )
}

fn returned(ran: &Ran) -> Vec<Vec<&str>> {
    ran.requeues
        .iter()
        .map(|r| r.iter().map(String::as_str).collect())
        .collect()
}

/// A (`RERUN`) has S1 and S9 in its scope. K (`KEEP`) lists S1 and has T1
/// and T2; R (`RERUN`) depends on K and has T1.
fn held_consumer() -> Graph {
    Graph::of(
        &[
            ("A", Policy::Rerun, &[], &[]),
            ("K", Policy::Keep, &["S1"], &[]),
            ("R", Policy::Rerun, &[], &["K"]),
        ],
        &[
            ("S1", &["A"], &[]),
            ("T1", &["R"], &[]),
            ("T2", &["K"], &[]),
            ("S9", &["A"], &["T2"]),
        ],
    )
}

/// K's relaunch is held while A's `RERUN` is pending, so K is idle at the
/// requeue with work left in its scope, and R had stopped when its scope
/// completed. T1 consumed S1's results through both, so it is returned; T2
/// stands under K's `KEEP`.
#[test]
fn a_held_consumer_does_not_hide_the_steps_its_dependents_return() {
    let graph = held_consumer();
    let ran = run_named(
        &graph,
        vec![
            fails(&graph, "A", "T2", Observed::InTask, false),
            fails(&graph, "K", "T2", Observed::InTask, false),
        ],
    );
    assert_eq!(returned(&ran), [["S1", "T1"]]);
}

/// K's scope completes between the moment A's `RERUN` is observed and the
/// requeue.
#[test]
fn a_consumer_whose_scope_completes_before_the_requeue_is_handled() {
    let graph = held_consumer();
    let ran = run_named(
        &graph,
        vec![fails(&graph, "A", "T2", Observed::InTask, false)],
    );
    assert_eq!(returned(&ran), [["S1", "T1"]]);
    let after = |line: &str| ran.log.iter().position(|l| l.starts_with(line)).unwrap();
    assert!(after("the scope of K completes") < after("requeue"));
}

/// As [`held_consumer`], with H between K and the Step, and F (`KEEP`),
/// which lists T1 and starts for the first time while K is idle.
fn chain_of_consumers() -> Graph {
    Graph::of(
        &[
            ("A", Policy::Rerun, &[], &[]),
            ("H", Policy::Keep, &["S1"], &[]),
            ("K", Policy::Keep, &[], &["H"]),
            ("R", Policy::Rerun, &[], &["K"]),
            ("F", Policy::Keep, &["T1"], &[]),
        ],
        &[
            ("S1", &["A"], &[]),
            ("T1", &["R"], &[]),
            ("V", &["F"], &[]),
            ("T2", &["K"], &["V"]),
            ("S9", &["A"], &["T2"]),
        ],
    )
}

/// K's relaunch exits before READY, so K is idle until the gate starts it
/// again in a new Session (`Outcome::Regate`), in the same wave as F's first
/// start. R's scope is still being returned then, so F waits for T1
/// ([`Model::check_launch`] fails the run otherwise).
#[test]
fn a_consumer_between_sessions_does_not_drop_a_step_from_the_hold() {
    let graph = chain_of_consumers();
    let ran = run_named(
        &graph,
        vec![
            fails(&graph, "A", "V", Observed::AtGate, false),
            fails(&graph, "K", "V", Observed::AtGate, true),
        ],
    );
    assert_eq!(returned(&ran), [["S1", "T1"]]);
}

/// B is in the scope of R (`RERUN`), which lists S1, not in A's.
fn consumer_mid_step() -> Graph {
    Graph::of(
        &[
            ("A", Policy::Rerun, &[], &[]),
            ("R", Policy::Rerun, &["S1"], &[]),
        ],
        &[
            ("S1", &["A"], &[]),
            ("B", &["R"], &[]),
            ("S9", &["A"], &["B"]),
        ],
    )
}

/// A fails while B's first Task runs. The Task finishes, since B is not in
/// A's scope; the requeue returns it, and B's second Task does not start
/// before that.
#[test]
fn no_further_task_starts_of_a_step_a_consumer_returns() {
    let graph = consumer_mid_step();
    let ran = run_named(
        &graph,
        vec![fails(&graph, "A", "B", Observed::InTask, false)],
    );
    assert_eq!(returned(&ran), [["B", "S1"]]);
    let requeue = ran
        .log
        .iter()
        .position(|l| l.starts_with("requeue"))
        .unwrap();
    let of_b = |lines: &[String]| lines.iter().filter(|l| *l == "a Task of B runs").count();
    assert_eq!(of_b(&ran.log[..requeue]), 1, "{:#?}", ran.log);
    assert_eq!(of_b(&ran.log[requeue..]), TASKS, "{:#?}", ran.log);
}
