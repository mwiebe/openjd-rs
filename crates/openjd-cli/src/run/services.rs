// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Service orchestration for `openjd run` (RFC 0009 "Modifications to How
//! Jobs Are Run", wiki *How Jobs Are Run* § Services).
//!
//! `openjd run` is both the scheduler and the only host, so this module
//! takes the scheduler's side of the split that
//! `specs/sessions/service-session.md` describes: it allocates endpoints
//! ([`super::service_ports`]), decides when each Service Session starts
//! (lifecycle constraints 2 and 9: after every entry of the Service's
//! `dependencies` is satisfied — its Steps completed, its Services READY),
//! gates Tasks on readiness (constraint 3), watches for instance failures
//! while Tasks run — an `onRun` exit, or an UNHEALTHY verdict from the
//! Session's health check — and applies the restart policy ("Service
//! failure and restart"), and stops Services when their scope completes
//! (constraints 4, 6, 7). The Service Sessions themselves are
//! `openjd_sessions::ServiceSession`s.
//!
//! Every Service of the combined Job is registered once, with the scope job
//! creation computed for it from the template's `dependencies` lists
//! ([`Service::scope`], Template Schemas §9.1): a Service whose scope is
//! every Step is started before the Task Session enters the Job's
//! Environments and stopped at the end of the run; one scoped to some Steps
//! is *activated* when the first of them is about to run — after every Step
//! in its `dependencies` has completed — and stopped once no Step in its
//! scope remains to run. Steps outside a Service's scope never wait on it. A
//! Service stopped because its scope completed returns to idle and is
//! started again, in a new Service Session, if a `RERUN` returns a Step of
//! its scope to the queue. A Service that lists a Step a `RERUN` returns
//! consumed that Step's results (How Jobs Are Run "Service failure and
//! restart" step 7): one with a Session is stopped and started again like
//! the dependents below, once the Step has completed again, and one that
//! had stopped because its scope completed has its `completedTasks`
//! applied to its scope the same way — under `RERUN` its scope's Steps
//! return too and it starts again when they next run; under `KEEP` they
//! stand, and it starts again only if a Step of its scope runs again for
//! another reason. The Steps a `RERUN` returns, and the Services it handles
//! this way, are decided once, when the `RERUN` is observed, from the run's
//! dependency graph alone ([`RerunGraph::plan`], `specs/cli/run.md`
//! invariant P), and kept as the manager's one pending [`RerunPlan`]
//! ([`ServiceManager::observe_rerun`]). A plan only grows, until the requeue
//! applies it ([`ServiceManager::apply_rerun_plan`]); a Service's state
//! decides what the requeue does to a Service of the plan, never which
//! Services or Steps are in it. Lifecycle constraint 2 says no action of a
//! Service begins while a Step it lists is being returned; the run checks it
//! at every first start, restart and relaunch, against the pending plan. One
//! rule decides it, [`Holds::hold`]: a Service is held when it lists a Step
//! being returned, or depends on a held Service. Every failure one poll
//! observes is handled together, so the plan holds the Steps all of them
//! return, and is published, before any of their relaunches begins
//! ([`ServiceManager::begin_recovery`]). The manager applies
//! the rule to every Service it would start ([`ServiceManager::hold_for_returned_steps`],
//! before each wave of [`ServiceManager::start_pending`] and at the
//! requeue), and a background relaunch applies it to its own Service before
//! it begins (`start_or_recover`, from the inputs the manager publishes,
//! [`ServiceManager::publish_holds`]). A held Service
//! waits idle until the Step has completed again; a held relaunch has used
//! its attempt, its Service Session ends, and it starts again in a new one.
//! A Step whose scope includes a held Service waits for the requeue before
//! it enters any Environment or runs another Task
//! ([`ServiceManager::held_for_step`]), and resumes after it at its first
//! Task that has not completed unless the requeue returns it. No Task of a
//! Step the plan returns starts before the requeue
//! ([`ServiceManager::rerun_returns`]).
//!
//! Services are keyed by [`ServiceKey`] — the document that declares a
//! Service plus its name (Template Schemas §1.2.2 item 3: Service names are
//! per document, so an inline Service and an attached one may share a name,
//! and two attachments may both declare a `Cache`). A Service Session is
//! seeded with the endpoints of the Services it lists with the `service` key
//! in its `dependencies` — of its own document, or the attached Service bound
//! to the Job Template's `externalServices` entry of that name for an inline
//! Service — and a Task Session with the inline Services whose scope includes
//! its Step and the bound required Services.
//!
//! When a Service begins a new Service Session (How Jobs Are Run "Service
//! failure and restart" step 8 — locally after a start failure or an
//! `onRun` exit before READY, which may be a port conflict), every Service
//! that lists it, directly or transitively, holds endpoint values that are
//! no longer valid: each is stopped, dependents before the Services they
//! list (constraint 4), and started again in a new Service Session once
//! every Service it lists is READY. The stop consumes none of the
//! dependent's relaunch attempts, and its own `completedTasks` applies to
//! its scope — the completed Tasks of its scope are returned under `RERUN`
//! and kept under `KEEP`; a dependent that gives none (allowed only with
//! `maxRestarts` 0) is treated as `RERUN`. The gate reports every Service
//! that began a new Service Session ([`GateOutcome::new_sessions`]), and the
//! run ends a Task Session that entered an Environment that lists one. A
//! relaunch within the same Service Session keeps the same ports and
//! requires nothing of dependents.
//!
//! See `specs/cli/run.md` § Services for the orchestration rules.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use openjd_expr::SerializedSymbolTable;
use openjd_model::job::service_symbols::{build_service_symbol_table, ServiceEndpoints};
use openjd_model::job::RequirementBinding;
use openjd_model::job::{
    CompletedTasksPolicy, Document, Environment, EnvironmentParameterValues, Job, Service,
    ServicePlacement, ServiceScope,
};
use openjd_model::types::{JobParameterValues, ModelProfile};
use openjd_sessions::path_mapping::PathMappingRule;
use openjd_sessions::session::SessionConfig;
use openjd_sessions::{
    ActionCheck, ServiceAction, ServiceHealth, ServiceRunExit, ServiceSession,
    ServiceSessionConfig, ServiceSessionState, ServiceUnhealthy, SessionLimits,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::rerun_plan::{ConsumedThrough, RerunGraph, RerunPlan, ServiceNode, StepNode};
use super::service_ports::{describe_endpoints, PortAllocator};
use super::RunError;

#[cfg(test)]
mod rerun_agreement;

/// What identifies one Service of the combined Job: the document that
/// declares it and its name (Template Schemas §1.2.2 item 3). Two Services
/// with the same name from different documents are different Services.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ServiceKey {
    pub document: Document,
    pub name: String,
}

impl ServiceKey {
    pub(super) fn of(service: &Service) -> Self {
        Self {
            document: service.document.clone(),
            name: service.name.clone(),
        }
    }

    /// The Service `name` names from inside a Service of `document`: a
    /// `service: <name>` dependency on an inline Service never crosses a
    /// document boundary.
    pub(super) fn sibling(document: &Document, name: &str) -> Self {
        Self {
            document: document.clone(),
            name: name.to_string(),
        }
    }

    /// The attached Service a requirement was bound to.
    fn of_binding(binding: &RequirementBinding) -> Self {
        Self {
            document: binding.document.clone(),
            name: binding.service.clone(),
        }
    }

    /// `(from <doc>)` for an external Service, nothing for the Job
    /// Template's own — what disambiguates same-named Services in the log.
    pub(super) fn origin_suffix(&self) -> String {
        origin_suffix(&self.document)
    }
}

/// Which `Service.*` values a Task Session action may see (Template Schemas
/// §9 scope list): the entity's kind decides the rule
/// [`ServiceManager::task_scope_endpoints`] applies.
#[derive(Clone, Copy)]
pub(super) enum Visibility<'a> {
    /// A Task of the named Step, or one of its Step Environments, which
    /// follow the Step's `dependencies`: the Services whose scope includes
    /// the Step, plus every bound requirement.
    Step(&'a str),
    /// A Job Environment — the Job Template's own or an attached one —
    /// which has a `dependencies` list of its own: exactly the Services it
    /// lists.
    Environment(&'a Environment),
}

/// `Service 'X'`, or `Service 'X' (from <doc>)` for an external Service.
impl std::fmt::Display for ServiceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Service '{}'{}", self.name, self.origin_suffix())
    }
}

/// `" (from <doc>)"` when `document` is an attached Environment Template,
/// else empty.
pub(super) fn origin_suffix(document: &Document) -> String {
    if matches!(document, Document::JobTemplate) {
        String::new()
    } else {
        format!(" (from {document})")
    }
}

/// ` (placement: WITH_CONSUMERS)` for a Service placed with its consumers
/// (`COLOCATED_SERVICE`, RFC 0014, Template Schemas §9.10), for its
/// `Starting Service:` banner; nothing for `ANY_HOST`, the placement of
/// every RFC 0009 Service, whose banner names no placement. `openjd run` runs
/// both placements the same way, as the one instance on its one host
/// (`specs/cli/run.md` "Services placed with their consumers"), so the
/// banner is where a reader of the log tells them apart.
pub(super) fn placement_suffix(placement: ServicePlacement) -> String {
    match placement {
        ServicePlacement::AnyHost => String::new(),
        ServicePlacement::WithConsumers => format!(" (placement: {})", placement.as_str()),
    }
}

/// At most this many Environments are named in one list of a
/// [`loopback_under_wrapper`] line, so the line does not grow with the
/// number of Steps (Q14).
const MAX_NAMED_WRAPPERS: usize = 10;

/// `'A', 'B' and 3 more`: `names`, the first [`MAX_NAMED_WRAPPERS`] of them
/// named and the rest counted.
fn bounded_name_list(names: &[String]) -> String {
    let mut listed = names[..names.len().min(MAX_NAMED_WRAPPERS)].join(", ");
    if names.len() > MAX_NAMED_WRAPPERS {
        listed.push_str(&format!(" and {} more", names.len() - MAX_NAMED_WRAPPERS));
    }
    listed
}

/// Whether `env` is a wrapping Environment: it defines a wrap hook (RFC
/// 0008's, RFC 0009's `onWrapService*` or RFC 0014's `onWrapDaemon*`).
fn is_wrapping(env: &Environment) -> bool {
    env.script
        .as_ref()
        .is_some_and(|script| script.actions.has_any_wrap_hook())
}

/// The wrapping Environments, among the Job Environments `entered`
/// (indices into `job.job_environments`), each named `'X'` with its
/// document's [`origin_suffix`].
fn wrapping_job_environments(
    job: &Job,
    environment_documents: &[Document],
    entered: &[usize],
) -> Vec<String> {
    let envs: &[Environment] = job.job_environments.as_deref().unwrap_or_default();
    entered
        .iter()
        .filter(|&&e| is_wrapping(&envs[e]))
        .map(|&e| {
            format!(
                "'{}'{}",
                envs[e].name,
                origin_suffix(&environment_documents[e])
            )
        })
        .collect()
}

/// The wrapping Environments that the Task Sessions of the Steps of
/// `scope` among `steps_to_run` enter: the Job Environments each Step
/// enters, named as [`wrapping_job_environments`] names them, and its Step
/// Environments, named `'X' of Step S`. Each is named once, in run order.
fn wrapping_step_environments(
    job: &Job,
    environment_documents: &[Document],
    steps_to_run: &[usize],
    scope: &ServiceScope,
) -> Vec<String> {
    let envs: &[Environment] = job.job_environments.as_deref().unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for step in steps_to_run.iter().map(|&i| &job.steps[i]) {
        if !scope.contains(&step.name) {
            continue;
        }
        let entered: Vec<usize> = (0..envs.len())
            .filter(|&e| step.enters_job_environment(&environment_documents[e], &envs[e].name))
            .collect();
        let step_wrappers = step
            .step_environments
            .iter()
            .flatten()
            .filter(|env| is_wrapping(env))
            .map(|env| format!("'{}' of Step {}", env.name, step.name));
        for name in wrapping_job_environments(job, environment_documents, &entered)
            .into_iter()
            .chain(step_wrappers)
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// For a `WITH_CONSUMERS` Service, the log line's text (after its label and
/// scope) that says its `connectAddress` is loopback although a wrapping
/// Environment may be entered on either side: `own`, the ones its Service
/// Session enters; `steps`, the ones the Task Sessions of the Steps of its
/// scope that the run selects enter ([`wrapping_step_environments`]); and
/// `dependents`, the ones the Service Sessions of the Services that depend
/// on it enter, among those whose scope holds a Step the run selects
/// ([`ServiceScope::contains`]), each named `'X' of Service 'D'` (with the
/// dependent's document for an attached one). `None` when all three are
/// empty. The lists are decided when the run registers its Services,
/// before any Step runs, from the Steps the run selects, so a selected
/// Step that the run does not reach, because an earlier Step failed, is
/// still counted. How Jobs Are Run "Services placed with
/// their consumers" item 3 asks for an address that both sides reach, which
/// `openjd run` cannot tell, since it does not know whether a wrapper gives
/// its actions a network namespace; it gives the loopback address it gives
/// an `ANY_HOST` Service, and says so here (`specs/cli/run.md` "Services
/// placed with their consumers").
fn loopback_under_wrapper(
    own: &[String],
    steps: &[String],
    dependents: &[String],
) -> Option<String> {
    let sides: Vec<String> = [
        ("its Service Session enters", own),
        ("the Sessions of the Steps of its scope enter", steps),
        (
            "the Service Sessions of the Services that depend on it enter",
            dependents,
        ),
    ]
    .into_iter()
    .filter(|(_, names)| !names.is_empty())
    .map(|(who, names)| format!("{who} {}", bounded_name_list(names)))
    .collect();
    if sides.is_empty() {
        return None;
    }
    Some(format!(
        "its connectAddress is this host's loopback address, as for an ANY_HOST Service, \
         although a wrapping Environment may be entered: {}. A wrapper that runs actions in a \
         network namespace of their own does not reach it.",
        sides.join("; ")
    ))
}

/// `(scope: every Step)` / `(scope: Steps A, B)` — how every log line names
/// a Service's scope.
pub(super) fn scope_label(scope: &ServiceScope) -> String {
    format!("(scope: {scope})")
}

/// A Service that became FAILED: its scope fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServiceFailure {
    pub name: String,
    /// The document declaring the Service; `JobTemplate` for the Job
    /// Template's own.
    pub document: Document,
    pub scope: ServiceScope,
    pub reason: String,
}

impl ServiceFailure {
    fn key(&self) -> ServiceKey {
        ServiceKey {
            document: self.document.clone(),
            name: self.name.clone(),
        }
    }
}

impl std::fmt::Display for ServiceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} failed: {}",
            self.key(),
            scope_label(&self.scope),
            self.reason
        )
    }
}

/// Why a Service is stopped, or has its `completedTasks` applied, to be
/// started again in a new Service Session
/// ([`ServiceManager::restart_dependents`],
/// [`ServiceManager::apply_rerun_plan`]).
#[derive(Clone, Debug, PartialEq)]
enum StaleCause {
    /// A Service it depends on begins a new Service Session: its endpoint
    /// values are no longer valid (How Jobs Are Run "Service failure and
    /// restart" step 8), or that Service consumed the results of a returned
    /// Step (step 7).
    Service(ServiceKey),
    /// A `RERUN` returned a Step it lists in its `dependencies` to the
    /// queue: it waited on that Step and consumed its results (step 7).
    Step(String),
}

impl StaleCause {
    /// The reason in an `is stopping:` line.
    fn stopping(&self) -> String {
        match self {
            StaleCause::Service(key) => format!("{key} began a new Service Session"),
            StaleCause::Step(step) => format!(
                "Step '{step}' it lists was returned to the queue, and it consumed that Step's \
                 results"
            ),
        }
    }

    /// The reason in an `is starting again` line.
    fn starting(&self) -> String {
        match self {
            StaleCause::Service(key) => format!("{key} is READY"),
            StaleCause::Step(step) => format!("Step '{step}' has completed again"),
        }
    }
}

/// The union of two scopes.
fn merge_scopes(a: Option<ServiceScope>, b: &ServiceScope) -> ServiceScope {
    match (a, b) {
        (None, b) => b.clone(),
        (Some(ServiceScope::AllSteps), _) | (_, ServiceScope::AllSteps) => ServiceScope::AllSteps,
        (Some(ServiceScope::Steps { steps: mut a }), ServiceScope::Steps { steps: b }) => {
            a.extend(b.iter().cloned());
            ServiceScope::Steps { steps: a }
        }
    }
}

/// What lifecycle constraint 2 holds back while Steps are being returned to
/// the queue: the one rule ([`Holds::hold`]) that decides whether a
/// Service's actions may begin now. The manager applies it to every Service
/// it would start ([`ServiceManager::hold_for_returned_steps`]), and a
/// background relaunch applies it to its own Service before it begins
/// ([`Shared::hold_instance`], in `start_or_recover`), from the copy
/// the manager publishes in [`Shared::holds`]
/// ([`ServiceManager::publish_holds`]).
#[derive(Debug, Default)]
struct Holds {
    /// The Steps the pending [`RerunPlan`] returns to the queue; none
    /// without one.
    returned: BTreeSet<String>,
    /// The Services held, each with the Step it waits for: those the
    /// manager holds idle ([`Managed::held_for`]), and those a background
    /// task held that the manager has not yet collected.
    held: BTreeMap<ServiceKey, String>,
}

/// Why [`Holds::hold`] holds a Service: the Step being returned that it
/// waits for, and, when it does not list that Step itself, the held
/// Service it depends on.
#[derive(Debug, Clone, PartialEq)]
struct Hold {
    step: String,
    via: Option<ServiceKey>,
}

impl Hold {
    /// The reason in an `is not relaunched until` line.
    fn reason(&self) -> String {
        match &self.via {
            None => format!(
                "Step '{}' it lists is being returned to the queue",
                self.step
            ),
            Some(key) => format!(
                "{key}, which it depends on, is not started until Step '{}' has completed again",
                self.step
            ),
        }
    }
}

impl Holds {
    /// Lifecycle constraint 2: whether a Service that lists the Steps
    /// `listed_steps` and depends on the Services `depends_on` must wait
    /// before any of its actions begins. It must when it lists a Step being
    /// returned (which has not completed again), or depends on a held
    /// Service (which is not READY, and starts in a new Service Session).
    fn hold<'a>(
        &self,
        mut listed_steps: impl Iterator<Item = &'a str>,
        depends_on: &BTreeSet<ServiceKey>,
    ) -> Option<Hold> {
        if let Some(step) = listed_steps.find(|d| self.returned.contains(*d)) {
            return Some(Hold {
                step: step.to_string(),
                via: None,
            });
        }
        depends_on.iter().find_map(|d| {
            self.held.get(d).map(|step| Hold {
                step: step.clone(),
                via: Some(d.clone()),
            })
        })
    }
}

/// The run-wide inputs every Service Session shares with the Task Session.
pub(super) struct ServiceRunConfig {
    pub job_parameter_values: JobParameterValues,
    pub path_mapping_rules: Option<Vec<PathMappingRule>>,
    pub retain_working_dir: bool,
    /// The Job Template's profile: the profile of its `services` and of its
    /// own Environments.
    pub profile: ModelProfile,
    /// The `--environment` templates' profiles, by attachment index. An
    /// external Service's Session runs under its own template's profile,
    /// and every Environment a Service Session enters is evaluated under
    /// the profile of the document that declares it (Template Schemas §1.2
    /// item 3).
    pub attached_profiles: Vec<ModelProfile>,
    /// The attached Service each `externalServices` entry of the Job
    /// Template was bound to at submission (§1.2.2 item 2). The Job
    /// Template's Tasks, Environments and inline Services see
    /// `Service.<requirement>.*` as that Service's endpoints.
    pub requirement_bindings: Vec<RequirementBinding>,
    /// The record of the port numbers in use on the host, shared with the
    /// run's Task Sessions, whose daemons allocate from it (RFC 0014): the
    /// Services' numbers are recorded in it.
    pub host_ports: openjd_sessions::HostPorts,
    /// The run's interruption token. A Service Session does not share it
    /// (a token canceled while a Session is being torn down would cancel
    /// its `onExit` and Environment exits too, which constraint 7 wants
    /// run); instead the manager watches a child of it while a Service
    /// starts and cancels the running action through the Session's cancel
    /// handle, then ends the Session as for a scope completion.
    pub cancel_token: CancellationToken,
    /// Canceled by a second interruption (`openjd run`'s signal handler):
    /// the session-wide cancel token of every Service Session
    /// ([`SessionConfig::cancel_token`]), so every action of a Service
    /// Session that is running then or begins later, the `onExit` and the
    /// Environment exits of its teardown included, is canceled with its
    /// own cancelation method.
    pub teardown_cancel_token: CancellationToken,
    pub limits: SessionLimits,
}

impl ServiceRunConfig {
    /// The profile of the document `document` (see [`super::profile_for`]).
    fn profile_for(&self, document: &Document) -> &ModelProfile {
        super::profile_for(&self.profile, &self.attached_profiles, document)
    }

    /// The bound Service of the requirement named `name`, if any.
    fn binding(&self, name: &str) -> Option<&RequirementBinding> {
        self.requirement_bindings
            .iter()
            .find(|b| b.requirement == name)
    }
}

/// What the readiness gate found.
#[derive(Debug, Default)]
pub(super) struct GateOutcome {
    /// The Services that became FAILED, in the order the gate collected
    /// them; each one's scope fails, and each is named in the Results.
    pub failure: Vec<ServiceFailure>,
    /// The Services that began a new Service Session (new endpoints) since
    /// the last gate, each once: those relaunched in one, and those stopped
    /// and started again because a Service they list did. A Task Session
    /// that entered an Environment that lists one of them holds its old
    /// endpoint, so it runs no further Tasks (How Jobs Are Run "Service
    /// failure and restart" step 8).
    pub new_sessions: Vec<ServiceKey>,
    /// The dependents whose stop under "Service failure and restart" step 8
    /// the gate left undone, stopping early, because the Task Session is
    /// inside an Environment that lists one of them ([`TaskSessionHolder`]).
    /// Lifecycle constraint 6 keeps such a Service up until the Session has
    /// exited that Environment, so the caller exits it and runs the gate
    /// again, which then stops them. Empty when the gate ran to the end.
    pub deferred_stops: Vec<ServiceKey>,
}

impl GateOutcome {
    /// Record that `key` began a new Service Session.
    fn new_session(&mut self, key: &ServiceKey) {
        if !self.new_sessions.contains(key) {
            self.new_sessions.push(key.clone());
        }
    }

    /// Add the failures of the gate's second pass, run after the Task
    /// Session exited its Environments for
    /// [`deferred_stops`](Self::deferred_stops), to this outcome's. The
    /// second pass's `new_sessions` are not needed: the caller forms a new
    /// Task Session in any case. Its `deferred_stops` is empty, since it runs
    /// with no Task Session holders.
    pub(super) fn absorb(&mut self, later: GateOutcome) {
        self.failure.extend(later.failure);
    }
}

/// An Environment the Task Session is inside, with the document that
/// declares it and the names (as written in `dependencies`; for a Step
/// Environment, its Step's) of the Services it lists. The readiness gate
/// stops before stopping a Service that one of these lists
/// ([`GateOutcome::deferred_stops`]).
#[derive(Debug, Clone)]
pub(super) struct TaskSessionHolder {
    pub document: Document,
    pub names: BTreeSet<String>,
}

/// An instance failure or start failure, as How Jobs Are Run "Service
/// failure and restart" classifies them for the restart decision.
#[derive(Debug)]
enum FailureKind {
    /// A start failure: a requested port is unavailable, the Session could
    /// not be created, an Environment `onEnter` failed, or `onEnter`
    /// failed. Always begins a new Service Session.
    Start(String),
    /// `onRun` exited before a health-check probe passed — possibly a port
    /// conflict, so the relaunch begins a new Service Session (new ports).
    ExitedBeforeReady(Box<ServiceRunExit>),
    /// `readinessTimeoutSeconds` elapsed while `onRun` kept running (it has
    /// been canceled and has exited by the time this is reported).
    ReadyTimedOut,
    /// `onRun` exited after READY while the scope still had work.
    Exited(Box<ServiceRunExit>),
    /// The instance became UNHEALTHY: `failureThreshold` consecutive health
    /// probes failed after READY. The runtime has canceled `onRun`; it has
    /// exited by the time the restart decision is taken.
    Unhealthy(ServiceUnhealthy),
    /// `onRun` reported with `openjd_fail` that it cannot serve (Template
    /// Schemas §9.7): an instance failure in itself. The runtime has
    /// canceled `onRun`, as on UNHEALTHY; the message is the reason. Whether
    /// the instance was READY does not matter: the Service said so itself,
    /// so this is not a suspected port conflict and the relaunch stays in
    /// the Session.
    Reported(String),
    /// RFC 0014 (Template Schemas §4.6 item 11): a daemon of an Environment
    /// the Service Session entered became FAILED after `onRun` was launched
    /// there: an instance failure, and the relaunch begins a new Service
    /// Session.
    DaemonFailed(String),
    /// RFC 0014 (§4.6 item 11): a daemon became FAILED in a Service Session
    /// whose current instance had already failed, before the relaunch
    /// launched `onRun` again there. It is no further failure of the
    /// Service and uses no restart, but the Service Session ends, and the
    /// relaunch decided for the failed instance begins a new one.
    DaemonFailedAfterFailure(String),
}

impl FailureKind {
    fn requires_new_session(&self) -> bool {
        matches!(
            self,
            Self::Start(_)
                | Self::ExitedBeforeReady(_)
                | Self::DaemonFailed(_)
                | Self::DaemonFailedAfterFailure(_)
        )
    }

    /// Whether this failure uses one of the Service's restarts ("Service
    /// failure and restart" step 3); every failure does except
    /// [`DaemonFailedAfterFailure`](Self::DaemonFailedAfterFailure).
    fn uses_a_restart(&self) -> bool {
        !matches!(self, Self::DaemonFailedAfterFailure(_))
    }

    fn describe(&self) -> String {
        match self {
            Self::Start(reason) => format!("failed to start: {reason}"),
            Self::ExitedBeforeReady(exit) => {
                format!(
                    "onRun exited before becoming READY ({})",
                    describe_exit(exit)
                )
            }
            Self::ReadyTimedOut => {
                "did not become READY within readinessTimeoutSeconds".to_string()
            }
            Self::Exited(exit) => format!(
                "onRun exited while the scope still had work ({})",
                describe_exit(exit)
            ),
            Self::Unhealthy(unhealthy) => format!("instance UNHEALTHY: {unhealthy}"),
            Self::Reported(message) => format!("onRun reported openjd_fail: {message}"),
            Self::DaemonFailed(reason) => reason.clone(),
            Self::DaemonFailedAfterFailure(reason) => format!(
                "{reason}, after the instance had failed; no further failure of the Service"
            ),
        }
    }
}

/// The effective health check, for the launch log line: the type, `on
/// <port>, <port>` for the ports a `TCP_CONNECT` check probes, then in
/// parentheses `readinessTimeoutSeconds N`, `readinessIntervalSeconds N` when
/// the type has one, and `healthIntervalSeconds N, failureThreshold N`, or
/// `no heartbeat after READY` when health is not checked after READY.
fn describe_health_check(check: &openjd_model::job::ServiceHealthCheck) -> String {
    let mut s = check.type_name().to_string();
    if let openjd_model::job::ServiceHealthCheck::TcpConnect { ports, .. } = check {
        s.push_str(&format!(" on {}", ports.join(", ")));
    }
    s.push_str(&format!(
        " (readinessTimeoutSeconds {}",
        check.readiness_timeout_seconds()
    ));
    if let Some(i) = check.readiness_interval_seconds() {
        s.push_str(&format!(", readinessIntervalSeconds {i}"));
    }
    match check.health_interval_seconds() {
        Some(i) => s.push_str(&format!(
            ", healthIntervalSeconds {i}, failureThreshold {})",
            check.failure_threshold()
        )),
        None => s.push_str(", no heartbeat after READY)"),
    }
    s
}

/// `Service 'X' onRun (launch N) canceled; exit code: 143` — how the
/// instance the runtime canceled (after UNHEALTHY or a readiness timeout)
/// ended, logged before the relaunch or FAILED line so the log shows the
/// old instance gone before the new one starts (How Jobs Are Run "Service
/// failure and restart" step 2, constraint 5). `exited` instead of
/// `canceled` when the exit was the process's own.
fn log_run_exit(label: &str, launch: u32, exit: &ServiceRunExit) {
    let how = if exit.canceled || exit.state == openjd_sessions::ActionState::Canceled {
        "canceled"
    } else {
        "exited"
    };
    log_line(format!(
        "{label} onRun (launch {launch}) {how}; {}",
        describe_exit(exit)
    ));
}

fn describe_exit(exit: &ServiceRunExit) -> String {
    let mut s = match exit.exit_code {
        Some(code) => format!("exit code: {code}"),
        None if exit.state == openjd_sessions::ActionState::Canceled => {
            "exit code: N/A".to_string()
        }
        None => format!("{}", exit.state).to_lowercase(),
    };
    if let Some(msg) = &exit.fail_message {
        s.push_str(&format!("; {msg}"));
    }
    s
}

/// The part of a Service's state that a background task owns while it
/// starts or recovers the Service.
struct Instance {
    /// The Service's key, for [`Shared::hold_instance`].
    key: ServiceKey,
    service: Service,
    /// `Service 'X'` or `Service 'X' (from <doc>)`, for every log line.
    label: String,
    /// `(scope: …)`, for every log line.
    scope_label: String,
    /// The Job Environments the Service's Sessions enter, in entry order
    /// (`Job::service_entered_job_environments`, Template Schemas §4 item 8).
    environments: Vec<Environment>,
    /// The profile of each entry of `environments` whose document is not
    /// the Service's own (`None` for those that share it), index for index
    /// — `ServiceSessionConfig::environment_profiles`.
    environment_profiles: Vec<Option<ModelProfile>>,
    /// The Service's own effective values for each entry of
    /// `environments`, index for index (`job::Service::environment_parameters`).
    environment_parameters: Vec<Option<EnvironmentParameterValues>>,
    /// Endpoints of the Services this one lists in its `dependencies` that
    /// were READY when this Session was started: Services of its own
    /// document, and the bound required Services for an inline Service.
    in_scope: Vec<ServiceEndpoints>,
    /// For each entry of `environments`, the endpoints of the Services it
    /// lists, READY when this Session was started: the Session enters the
    /// Environment with them, as a Task Session does.
    environment_endpoints: Vec<Vec<ServiceEndpoints>>,
    /// Set by its Sessions' [`action_check`] when it refuses an Action, and
    /// cleared at the start of each [`launch_until_ready`].
    action_refused: Arc<std::sync::atomic::AtomicBool>,
    /// The Services the Service depends on ([`Managed::depends_on_services`]),
    /// for [`Shared::hold_instance`] and for every Action its Sessions begin
    /// ([`action_check`]).
    depends_on: BTreeSet<ServiceKey>,
    /// Whether the Service depends on any Service, by listing it or by
    /// entering a Job Environment that lists it: a new Session must then
    /// wait at the gate for those to be READY (constraint 2).
    has_service_dependencies: bool,
    endpoints: Option<ServiceEndpoints>,
    session: Option<ServiceSession>,
    /// The number of this instance's Service Session (`Shared::session_counter`),
    /// once it has one: what tells one Service Session of a Service from the
    /// next in `Shared::ready` ([`DependencyWatch::session`]).
    session_number: Option<u32>,
    /// For each Service of `depends_on`, the number of the Service Session it
    /// was READY in when this Service Session was started, whose endpoints
    /// this Session holds (`in_scope`, `environment_endpoints`): set by
    /// `start_pending`. [`action_check`] refuses an Action once one of them
    /// is READY in another Service Session ("Service failure and restart"
    /// step 8: the endpoint values this Session holds are no longer valid).
    dependency_sessions: BTreeMap<ServiceKey, u32>,
    /// Relaunches consumed so far (RFC 0009 `restartPolicy.maxRestarts`).
    relaunches: u64,
    /// `--preserve`: the Session's working directory is kept and its path
    /// reported when the Service stops.
    retain_working_dir: bool,
    /// The agreement test's stand-in for `session`.
    #[cfg(test)]
    scripted: Option<rerun_agreement::ScriptedSession>,
    /// [`Managed::loopback_under_wrapper`], logged with each new Service
    /// Session's endpoints.
    loopback_under_wrapper: Option<String>,
}

/// How a background start/recovery ended.
enum Outcome {
    /// The Service is READY. `replaced` is set when a new Service Session
    /// was begun along the way (new endpoints).
    Ready { replaced: bool },
    /// The Service is FAILED (attempts exhausted). Its Session has ended.
    Failed(String),
    /// The Service is stopping; the Service's Session is returned for
    /// `end()`.
    Stopped,
    /// A new-Session relaunch of a Service that lists other Services, or a
    /// start or relaunch whose Action the Session's [`action_check`] refused
    /// because a Service it depends on was not READY, or was READY in another
    /// Service Session than the one whose endpoints the Session holds: its
    /// old Session has
    /// ended and `relaunches` attempts are consumed (a refusal consumes
    /// none). The gate returns it to idle and `start_pending` restarts it in
    /// a new Service Session once its dependencies are READY (constraint 2),
    /// with their current endpoints.
    Regate { relaunches: u64 },
    /// Lifecycle constraint 2 held a relaunch ([`Shared::hold_instance`]):
    /// the Service waits idle for `step`, a Step being returned to the
    /// queue, to complete again. Its Session has ended, the relaunch has
    /// used its attempt (a daemon failure that uses no restart, RFC 0014
    /// §4.6 item 11, has used none), and the Service starts again in a new
    /// Service Session.
    Held { step: String },
}

type Background = JoinHandle<(Instance, Outcome)>;

enum State {
    /// Not started, or stopped because its scope completed. Started by the
    /// gate when active.
    Idle,
    /// A background task is starting or relaunching the Service.
    Busy(Background),
    /// READY; the Session is held here and watched for an exit.
    Ready(Box<Instance>),
    /// Its start or relaunch was cut short by its stop token
    /// (`Outcome::Stopped`) while a gate awaited it: its end is decided, and
    /// the Service Session it had begun, if any, is held here, still live,
    /// until [`stop_set`](ServiceManager::stop_set) or
    /// [`restart_dependents`](ServiceManager::restart_dependents) ends it in
    /// [`stop_order`](ServiceManager::stop_order), before the Services it
    /// lists and after every Service with a live Session that lists it
    /// (lifecycle constraint 4). Never started or watched again.
    Stopping(Box<Instance>),
    /// FAILED; the Session has ended.
    Failed,
}

struct Managed {
    key: ServiceKey,
    service: Service,
    scope: ServiceScope,
    /// The Service's `completedTasks`; `None` only when its `maxRestarts`
    /// is 0, so a relaunch never happens (an instance failure fails the
    /// scope). An omitted value reads as `RERUN` when a Service this one
    /// depends on begins a new Service Session and when a `RERUN` returns a
    /// Step that this Service, or one it depends on, lists (Template Schemas
    /// §9.5 item 2); `openjd run` never suspends a Service.
    policy: Option<CompletedTasksPolicy>,
    /// The Services this one depends on (§9 item 4, `<StepDependency>`
    /// constraint 12): those it lists with the `service` key in its
    /// `dependencies` — Services of the same document, plus the bound
    /// required Services an inline Service lists — and those listed by a
    /// Job Environment its Sessions enter. It starts after each is READY and
    /// is stopped before any of them.
    depends_on_services: BTreeSet<ServiceKey>,
    /// The Services it lists itself, whose endpoints its own actions see.
    listed_services: Vec<ServiceKey>,
    /// Set while the Service is idle because it was stopped to be started
    /// again in a new Service Session ([`StaleCause`]): a Service it depends
    /// on began one, or a Step it lists was returned to the queue. Also set
    /// for one stopped because its scope completed once
    /// [`apply_rerun_plan`](ServiceManager::apply_rerun_plan) has
    /// applied its `completedTasks` (under `KEEP` it may never start
    /// again). The gate starts it again once it is active and its
    /// dependencies are READY, and logs that it is starting again.
    restart_after: Option<StaleCause>,
    /// Set while the Service is idle because its scope completed and it was
    /// stopped ([`stop_completed_scopes`](ServiceManager::stop_completed_scopes)),
    /// until it is started again or [`apply_rerun_plan`](ServiceManager::apply_rerun_plan)
    /// has applied its `completedTasks` after a Step whose results it
    /// consumed was returned to the queue.
    scope_stopped: bool,
    /// Set while the Service is idle inactive because it lists a Step being
    /// returned to the queue, directly or through a Service it depends on
    /// that is held for the same reason: the Step it waits for
    /// ([`Holds::hold`], applied by
    /// [`hold_for_returned_steps`](ServiceManager::hold_for_returned_steps)
    /// and, for a background relaunch, by `start_or_recover`,
    /// whose `Outcome::Held` the gate records here). Cleared wherever the
    /// Service is activated
    /// ([`activate_for_step`](ServiceManager::activate_for_step),
    /// [`activate_job_wide`](ServiceManager::activate_job_wide)), so it is
    /// set only while the Service is inactive.
    held_for: Option<String>,
    /// The Job Environments its Sessions enter, with their profiles, the
    /// Service's values for them, and the Services each lists.
    environments: Vec<Environment>,
    environment_profiles: Vec<Option<ModelProfile>>,
    environment_parameters: Vec<Option<EnvironmentParameterValues>>,
    environment_listed: Vec<Vec<ServiceKey>>,
    /// Whether a Step in the Service's scope is pending in the current
    /// round: the gate starts active idle Services and leaves inactive ones
    /// idle (constraint 9: a Service whose scope schedules no Task need
    /// not start).
    active: bool,
    /// Cancels background work when the Service is stopped. Replaced when
    /// the Service is started again from idle.
    stop: CancellationToken,
    state: State,
    /// Set when a relaunch that began a new Service Session (new endpoints)
    /// was promoted to `Ready` by the in-Task watcher before any gate saw
    /// it; the next gate consumes it as it would the `replaced` flag of a
    /// `Ready` outcome it awaited itself — also when the instance has
    /// failed again by then and the gate awaits a later relaunch of it.
    /// `await_busy` takes it at the start of a Service's turn and restores
    /// it on each early return (an interrupted wait, a panicked task), so it
    /// is consumed only by an outcome the gate has decided.
    pending_replaced: bool,
    /// The relaunches the Service has used, carried into its next Service
    /// Session while it has none: `restartPolicy.maxRestarts` bounds them
    /// for the whole run. Set whenever the Service is left without an
    /// instance other than as FAILED (a relaunch in the background keeps
    /// the count in its `Instance`): when it was sent back to the gate for a
    /// new-Session relaunch (`Outcome::Regate`; the gate restarts it from
    /// idle once its dependencies are READY, constraint 2, re-seeding its
    /// in-scope endpoints, instead of relaunching in the background with
    /// stale ones), when its relaunch was held (`Outcome::Held`), when it is
    /// stopped to start again under How Jobs Are Run "Service failure and
    /// restart" step 7 or 8 ([`ServiceManager::stop_to_restart`]; a start
    /// failure of that restart is the Service's own, decided by its restart
    /// policy), and when it is stopped because its scope completed
    /// ([`stop_managed`]). A new instance takes it over
    /// ([`Managed::new_instance`]).
    pending_relaunches: u64,
    /// Set alongside `pending_relaunches` for a `Regate`: the restart the
    /// gate performs opens a NEW Service Session (new ports), so the gate
    /// must treat its `Ready` as `replaced` — restarting this Service's own
    /// dependents and reporting it in [`GateOutcome::new_sessions`],
    /// exactly as a `Ready { replaced: true }` it had awaited directly
    /// (constraint 8).
    pending_new_session: bool,
    /// Set once the in-Task watcher has reported this Service's FAILED
    /// verdict ([`InTaskEvent::Failed`]), so that it is reported once: the
    /// verdict itself stays in the `Busy` handle for the next gate.
    failed_noticed: bool,
    /// Set while the Service's READY instance has an instance failure that
    /// the watcher of an Environment exit left to the next gate
    /// ([`defer_failure`](ServiceManager::defer_failure)): the watchers skip
    /// it so it is not reported again, and `poll_failures` still gives it to
    /// the gate. Cleared wherever the instance is handled or dropped: its
    /// recovery begun (`spawn_recovery`), a stop (`stop_managed`,
    /// `stop_to_restart`), and a new instance held READY.
    deferred_failure: bool,
    /// The names of the wrapping Environments among `environments`, as
    /// [`wrapping_job_environments`] gives them.
    wrapping_environment_names: Vec<String>,
    /// For a `WITH_CONSUMERS` Service for which a wrapping Environment may
    /// be entered by its Service Session, the Sessions of the Steps of its
    /// scope, or the Service Sessions of its dependents, the line that says
    /// its `connectAddress` is loopback all the same
    /// ([`loopback_under_wrapper`]); `None` otherwise.
    loopback_under_wrapper: Option<String>,
}

impl Managed {
    /// A fresh [`Instance`] for a new Service Session (constraint 8: new
    /// host selection, new ports, new working directory).
    fn new_instance(&self, retain_working_dir: bool) -> Instance {
        Instance {
            key: self.key.clone(),
            service: self.service.clone(),
            label: self.key.to_string(),
            scope_label: scope_label(&self.scope),
            environments: self.environments.clone(),
            environment_profiles: self.environment_profiles.clone(),
            environment_parameters: self.environment_parameters.clone(),
            in_scope: Vec::new(),
            environment_endpoints: Vec::new(),
            action_refused: Arc::default(),
            depends_on: self.depends_on_services.clone(),
            has_service_dependencies: !self.depends_on_services.is_empty(),
            endpoints: None,
            session: None,
            session_number: None,
            dependency_sessions: BTreeMap::new(),
            // The relaunches the Service has used in its earlier Service
            // Sessions (`pending_relaunches`).
            relaunches: self.pending_relaunches,
            retain_working_dir,
            #[cfg(test)]
            scripted: None,
            loopback_under_wrapper: self.loopback_under_wrapper.clone(),
        }
    }

    fn is_job_wide(&self) -> bool {
        self.scope.is_all_steps()
    }

    /// Whether the Service has a Service Session, or a start or relaunch
    /// under way that may have one.
    fn has_session(&self) -> bool {
        matches!(
            self.state,
            State::Ready(_) | State::Busy(_) | State::Stopping(_)
        )
    }

    /// Whether the completed Tasks of the Service's scope return to the
    /// queue when it is stopped to start again: its `completedTasks` is
    /// `RERUN`, or omitted (see [`policy`](Self::policy)).
    fn returns_scope(&self) -> bool {
        self.policy.unwrap_or(CompletedTasksPolicy::Rerun) == CompletedTasksPolicy::Rerun
    }

    /// The scheduler has decided to end this Service's current Service
    /// Session (its scope completed, or it is to be stopped): cancel its
    /// stop token. That cuts a start or relaunch in the background short,
    /// and, because every Service Session of the Service is created with
    /// the token as its `decide_end_on`, decides the end of the Session
    /// wherever it is held ([`ServiceSession::decide_end`]), so nothing
    /// observed in it from now on is a failure and its health check no
    /// longer cancels `onRun` (How Jobs Are Run "Service failure and
    /// restart"; lifecycle constraint 6: a client Environment's `onExit`
    /// still reaches it).
    fn decide_end(&self) {
        self.stop.cancel();
    }

    /// Whether this Service is active, or holds a Session whose end is
    /// decided ([`State::Stopping`]), is scoped to some Steps, and none of
    /// them is in `remaining`: its scope completes (constraint 6).
    fn scope_completes(&self, remaining: &BTreeSet<String>) -> bool {
        (self.active || matches!(self.state, State::Stopping(_)))
            && !self.is_job_wide()
            && self
                .scope
                .step_names()
                .is_some_and(|steps| steps.is_disjoint(remaining))
    }
}

struct Shared {
    config: ServiceRunConfig,
    ports: Mutex<PortAllocator>,
    session_counter: AtomicU32,
    /// Signaled (one permit, `notify_one`) each time a background start or
    /// relaunch finishes, so the in-Task watcher can re-scan the `Busy`
    /// Services and promote one that became READY.
    settled: tokio::sync::Notify,
    /// The task IDs of the background starts and relaunches whose future
    /// has returned, recorded before `settled` is signaled. The signal can
    /// wake the watcher before the task itself has finished, so
    /// `JoinHandle::is_finished` may still be false at the re-scan, and no
    /// second signal follows; the re-scan treats a task recorded here as
    /// finished instead.
    settled_tasks: Mutex<HashSet<tokio::task::Id>>,
    /// The rule's inputs as the manager last published them
    /// ([`ServiceManager::publish_holds`]), for the background relaunches,
    /// which cannot see the manager's state.
    holds: Mutex<Holds>,
    /// The health and exit watches of every READY Service's instance, as
    /// the manager last published them ([`ServiceManager::publish_ready`]),
    /// for the [`action_check`] of the background starts and relaunches,
    /// which cannot see the manager's state.
    ready: Mutex<BTreeMap<ServiceKey, DependencyWatch>>,
    /// The error of every Service Session whose teardown (`end()`, lifecycle
    /// constraint 7) failed, in the order they ended, not yet taken by
    /// [`ServiceManager::take_teardown_errors`]. A failed action fails the
    /// run (specs/cli/run.md "Error Handling"), though it is not a failure
    /// of the Service.
    teardown_errors: Mutex<Vec<String>>,
    /// The Services whose instance `end_session_of` ended, in order: every
    /// READY or `Stopping` instance, whether or not it has a Session, and a
    /// `Busy` one whose task returned anything but FAILED (`Ready`,
    /// `Stopped`, `Regate` or `Held`, the last two with their Session ended
    /// already), so the unit tests can check the stop order with instances
    /// that have no real Session.
    #[cfg(test)]
    ended: Mutex<Vec<String>>,
    /// The agreement test's results for the launches of `launch_until_ready`.
    #[cfg(test)]
    script: Mutex<Option<rerun_agreement::Script>>,
}

impl Shared {
    /// Run a Service's background start or relaunch, signaling `settled`
    /// when it finishes.
    fn spawn_background(
        self: &Arc<Self>,
        fut: impl Future<Output = (Instance, Outcome)> + Send + 'static,
    ) -> JoinHandle<(Instance, Outcome)> {
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let out = fut.await;
            shared
                .settled_tasks
                .lock()
                .expect("settled_tasks lock")
                .insert(tokio::task::id());
            shared.settled.notify_one();
            out
        })
    }

    /// Whether the background task `handle` has finished, or its future has
    /// returned and it is about to (see [`settled_tasks`](Self::settled_tasks)).
    fn background_settled(&self, handle: &Background) -> bool {
        handle.is_finished()
            || self
                .settled_tasks
                .lock()
                .expect("settled_tasks lock")
                .contains(&handle.id())
    }

    /// [`Holds::hold`] for the Service of `inst`, from the published
    /// [`holds`](Self::holds): called by `start_or_recover` before every
    /// relaunch. A Service held here is recorded as held, so that a Service
    /// depending on it is held too before the manager collects the
    /// outcome.
    fn hold_instance(&self, inst: &Instance) -> Option<Hold> {
        let mut holds = self.holds.lock().unwrap_or_else(|p| p.into_inner());
        let hold = holds.hold(inst.service.depends_on_steps(), &inst.depends_on)?;
        holds.held.insert(inst.key.clone(), hold.step.clone());
        Some(hold)
    }

    /// Forget `handle`'s task once its output has been taken.
    fn forget_background(&self, id: tokio::task::Id) {
        self.settled_tasks
            .lock()
            .expect("settled_tasks lock")
            .remove(&id);
    }
}

/// An instance failure observed on a READY Service (How Jobs Are Run
/// "Service failure and restart"): its `onRun` exited other than by the
/// runner's cancelation, or its health check declared it UNHEALTHY (on
/// which the Service Session has already canceled `onRun`). What the
/// in-Task watcher ([`ServiceManager::wait_in_task_event`]) observed.
pub(super) enum InTaskEvent {
    /// A READY instance failed; the caller begins its recovery.
    Instance(Detected),
    /// A Service became FAILED, with this scope: a running Task in it fails
    /// (How Jobs Are Run "Service failure and restart" step 4).
    Failed(ServiceScope),
}

pub(super) struct Detected {
    idx: usize,
    failure: InstanceFailure,
}

enum InstanceFailure {
    Exit(ServiceRunExit),
    Unhealthy(ServiceUnhealthy),
    /// `onRun` reported `openjd_fail`; the runtime canceled it.
    Reported(String),
    /// A daemon of the Service Session became FAILED (RFC 0014); the
    /// runtime canceled `onRun`.
    Daemon(String),
}

impl InstanceFailure {
    /// Classify an `onRun` exit the Session reported: UNHEALTHY when the
    /// health check forced it, a reported failure when `onRun`'s own
    /// `openjd_fail` did, an ordinary exit otherwise.
    fn from_exit(exit: ServiceRunExit) -> Self {
        if let Some(u) = exit.unhealthy {
            return Self::Unhealthy(u);
        }
        match exit.reported_failure {
            Some(message) => Self::Reported(message),
            None => Self::Exit(exit),
        }
    }

    fn into_kind(self) -> FailureKind {
        match self {
            Self::Exit(exit) => FailureKind::Exited(Box::new(exit)),
            Self::Unhealthy(u) => FailureKind::Unhealthy(u),
            Self::Reported(message) => FailureKind::Reported(message),
            Self::Daemon(reason) => FailureKind::DaemonFailed(reason),
        }
    }
}

/// How the log names a daemon failure the Session reported in
/// [`ServiceHealth::DaemonFailed`].
fn describe_daemon_failure(environment: &str, reason: &str) -> String {
    format!("the daemon of Environment '{environment}' is FAILED: {reason}")
}

/// The scheduler side of RFC 0009 for one `openjd run`.
pub(super) struct ServiceManager {
    shared: Arc<Shared>,
    services: Vec<Managed>,
    /// The run's Steps and Services with the edges between them, which
    /// decide what a `RERUN` returns.
    rerun_graph: RerunGraph,
    /// What the `RERUN`s observed since the last requeue return
    /// ([`observe_rerun`](Self::observe_rerun)), until the requeue applies
    /// it ([`apply_rerun_plan`](Self::apply_rerun_plan)). A relaunch
    /// observed while a Task of a Step *in* the failed Service's scope runs
    /// cancels that Task and requeues at once; one observed while a Step
    /// outside the scope runs (or between Tasks) waits here until that Step
    /// completes, or reaches its next Task when the plan returns it or holds
    /// a Service of its scope, since only the Tasks in the Service's scope
    /// are canceled (How Jobs Are Run "Service failure and restart" step 1).
    rerun_plan: Option<RerunPlan>,
}

fn log_line(msg: impl std::fmt::Display) {
    #[cfg(test)]
    if rerun_agreement::QUIET.get() {
        return;
    }
    println!("{}\t{msg}", crate::format_log_timestamp());
}

fn log_banner(label: &str) {
    let ts = crate::format_log_timestamp();
    println!("{ts}\t");
    println!("{ts}\t==============================================");
    println!("{ts}\t--------- {label}");
    println!("{ts}\t==============================================");
}

impl ServiceManager {
    pub(super) fn new(config: ServiceRunConfig) -> Self {
        let ports = PortAllocator::with_host_ports(config.host_ports.clone());
        Self {
            shared: Arc::new(Shared {
                config,
                ports: Mutex::new(ports),
                session_counter: AtomicU32::new(0),
                settled: tokio::sync::Notify::new(),
                settled_tasks: Mutex::new(HashSet::new()),
                holds: Mutex::new(Holds::default()),
                ready: Mutex::new(BTreeMap::new()),
                teardown_errors: Mutex::new(Vec::new()),
                #[cfg(test)]
                ended: Mutex::new(Vec::new()),
                #[cfg(test)]
                script: Mutex::new(None),
            }),
            services: Vec::new(),
            rerun_graph: RerunGraph::default(),
            rerun_plan: None,
        }
    }

    /// Register every Service of the combined Job (`job.services`: external
    /// Services then the Job Template's own), none started or active. Each
    /// Service's Sessions enter the Job Environments job creation decided
    /// for it (`Service::enters_job_environment`), with its own effective values
    /// (`job::Service::environment_parameters`); `environment_documents`
    /// is the document of each entry of `job.job_environments`, index for
    /// index. A Service depends on the Services it lists and on those a Job
    /// Environment its Sessions enter lists (Template Schemas §3.2
    /// constraint 12). `steps_to_run` are the indices in `job.steps` of the
    /// Steps the run selected, in run order.
    pub(super) fn register(
        &mut self,
        job: &Job,
        environment_documents: &[Document],
        steps_to_run: &[usize],
    ) {
        if !self.services.is_empty() {
            return;
        }
        let steps = steps_to_run
            .iter()
            .map(|&i| {
                let step = &job.steps[i];
                StepNode {
                    name: step.name.clone(),
                    listed_steps: step
                        .dependencies
                        .iter()
                        .flatten()
                        .filter_map(|d| d.step())
                        .map(str::to_string)
                        .collect(),
                }
            })
            .collect();
        let envs: Vec<Environment> = job.job_environments.clone().unwrap_or_default();
        // A `service: <name>` entry written in `document` names a Service of
        // that document — or, in the Job Template, a required external
        // Service bound at submission.
        let resolve = |document: &Document, name: &str| match (
            matches!(document, Document::JobTemplate),
            self.shared.config.binding(name),
        ) {
            (true, Some(binding)) if !service_declared(job, name) => {
                ServiceKey::of_binding(binding)
            }
            _ => ServiceKey::sibling(document, name),
        };
        let mut registered = Vec::new();
        for service in job.services.iter().flatten() {
            let key = ServiceKey::of(service);
            let entered: Vec<usize> = envs
                .iter()
                .zip(environment_documents)
                .enumerate()
                .filter(|(_, (env, doc))| service.enters_job_environment(doc, &env.name))
                .map(|(e, _)| e)
                .collect();
            let documents: Vec<Document> = entered
                .iter()
                .map(|e| environment_documents[*e].clone())
                .collect();
            let profiles = self.environment_profiles(service, &documents);
            let environment_parameters = entered
                .iter()
                .map(|e| {
                    service
                        .environment_parameters
                        .iter()
                        .flatten()
                        .find(|v| {
                            v.document == environment_documents[*e]
                                && v.environment == envs[*e].name
                        })
                        .cloned()
                })
                .collect();
            let environment_listed: Vec<Vec<ServiceKey>> = entered
                .iter()
                .map(|e| {
                    envs[*e]
                        .depends_on_services()
                        .map(|name| resolve(&environment_documents[*e], name))
                        .collect()
                })
                .collect();
            let listed_services: Vec<ServiceKey> = service
                .depends_on_services()
                .map(|name| resolve(&key.document, name))
                .collect();
            let depends_on_services = listed_services
                .iter()
                .chain(environment_listed.iter().flatten())
                .filter(|k| **k != key)
                .cloned()
                .collect();
            registered.push(Managed {
                key,
                service: service.clone(),
                scope: service.scope.clone(),
                policy: service.restart_policy.completed_tasks,
                depends_on_services,
                listed_services,
                restart_after: None,
                scope_stopped: false,
                held_for: None,
                environments: entered.iter().map(|e| envs[*e].clone()).collect(),
                environment_profiles: profiles,
                environment_parameters,
                environment_listed,
                active: false,
                stop: self.shared.config.cancel_token.child_token(),
                state: State::Idle,
                pending_replaced: false,
                pending_relaunches: 0,
                pending_new_session: false,
                failed_noticed: false,
                deferred_failure: false,
                wrapping_environment_names: wrapping_job_environments(
                    job,
                    environment_documents,
                    &entered,
                ),
                loopback_under_wrapper: None,
            });
        }
        // The loopback line of each `WITH_CONSUMERS` Service, once every
        // Service's own wrapping Environments are known: its dependents'
        // are its third side.
        for i in 0..registered.len() {
            if registered[i].service.placement != ServicePlacement::WithConsumers {
                continue;
            }
            let key = registered[i].key.clone();
            let mut dependents: Vec<String> = Vec::new();
            // A dependent counts when the run may start it: its scope holds
            // a Step the run selects.
            let selected = |d: &Managed| {
                steps_to_run
                    .iter()
                    .any(|&s| d.scope.contains(&job.steps[s].name))
            };
            for d in registered
                .iter()
                .filter(|d| d.depends_on_services.contains(&key) && selected(d))
            {
                for name in &d.wrapping_environment_names {
                    dependents.push(format!("{name} of {}", d.key));
                }
            }
            let steps = wrapping_step_environments(
                job,
                environment_documents,
                steps_to_run,
                &registered[i].scope,
            );
            registered[i].loopback_under_wrapper = loopback_under_wrapper(
                &registered[i].wrapping_environment_names,
                &steps,
                &dependents,
            );
        }
        self.services = registered;
        self.set_rerun_graph(steps);
    }

    /// Fix the graph that decides what a `RERUN` returns: the run's Steps
    /// `steps` and the registered Services.
    fn set_rerun_graph(&mut self, steps: Vec<StepNode>) {
        let services = self
            .services
            .iter()
            .map(|m| ServiceNode {
                key: m.key.clone(),
                scope: m.scope.clone(),
                returns_scope: m.returns_scope(),
                listed_steps: m.service.depends_on_steps().map(str::to_string).collect(),
                depends_on: m.depends_on_services.clone(),
            })
            .collect();
        self.rerun_graph = RerunGraph::new(steps, services);
    }

    /// The `environment_profiles` of `service`'s Session for the Job
    /// Environments declared by `environment_documents`: `Some(profile)` for
    /// each from a document other than the Service's own, `None` for those
    /// sharing it (the Session's own profile — the Service's document's —
    /// applies).
    fn environment_profiles(
        &self,
        service: &Service,
        environment_documents: &[Document],
    ) -> Vec<Option<ModelProfile>> {
        environment_documents
            .iter()
            .map(|doc| {
                (*doc != service.document).then(|| self.shared.config.profile_for(doc).clone())
            })
            .collect()
    }

    /// Check and reserve the requested ports of `services` before any
    /// Service starts ([`PortAllocator::reserve_requested`]).
    pub(super) fn reserve_requested_ports(&self, services: &[Service]) -> Result<(), String> {
        self.shared
            .ports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reserve_requested(services)
    }

    /// `true` when any Service is registered.
    pub(super) fn any_registered(&self) -> bool {
        !self.services.is_empty()
    }

    /// The number of registered Services whose scope is every Step
    /// (including external Services).
    pub(super) fn job_wide_count(&self) -> usize {
        self.services.iter().filter(|m| m.is_job_wide()).count()
    }

    /// Observe the `RERUN` of a Service whose scope is `scope` (How Jobs Are
    /// Run "Service failure and restart" step 7): add what it returns
    /// ([`RerunGraph::plan`]) to the pending plan. The only place a plan is
    /// computed (`specs/cli/run.md` invariant P). The caller publishes the
    /// plan ([`publish_holds`](Self::publish_holds)) before it begins any
    /// start or relaunch.
    fn observe_rerun(&mut self, scope: &ServiceScope) {
        let plan = self.rerun_graph.plan(scope);
        self.rerun_plan
            .get_or_insert_with(RerunPlan::default)
            .absorb(plan);
    }

    /// Whether a `RERUN` has been observed whose Steps the requeue has not
    /// yet returned.
    pub(super) fn rerun_is_pending(&self) -> bool {
        self.rerun_plan.is_some()
    }

    /// Whether the pending plan returns `step`: no further Task of it starts
    /// before the requeue, which would only run it again.
    pub(super) fn rerun_returns(&self, step: &str) -> bool {
        self.rerun_plan
            .as_ref()
            .is_some_and(|plan| plan.returned().contains(step))
    }

    /// The Services with a Session that How Jobs Are Run "Service failure
    /// and restart" step 8 stops because those of `replaced` began a new
    /// Service Session, each with the Service it depends on that makes it
    /// stale: it depends on one of `replaced` whose current Session it does
    /// not hold ([`holds_current_session`](Self::holds_current_session)), or
    /// on a Service stopped here. A Service of `replaced` is a candidate too
    /// (lifecycle constraint 4): being in `replaced` does not make it stale.
    fn stale_dependents(&self, replaced: &[ServiceKey]) -> BTreeMap<ServiceKey, ServiceKey> {
        let mut stale: BTreeMap<ServiceKey, ServiceKey> = BTreeMap::new();
        loop {
            let before = stale.len();
            for m in self.services.iter().filter(|m| m.has_session()) {
                if stale.contains_key(&m.key) {
                    continue;
                }
                let depends_on = || m.depends_on_services.iter();
                let cause = depends_on()
                    .find(|d| replaced.contains(d) && !self.holds_current_session(m, d))
                    .or_else(|| depends_on().find(|d| stale.contains_key(d)));
                if let Some(cause) = cause {
                    stale.insert(m.key.clone(), cause.clone());
                }
            }
            if stale.len() == before {
                return stale;
            }
        }
    }

    /// Whether `m`'s READY instance holds the endpoints of `d`'s current
    /// Service Session: the Session number `d` was READY in when `m`'s
    /// Session started (`Instance::dependency_sessions`, set by
    /// `start_pending`) is the number of the Session `d` is READY in now.
    /// Anything not known on either side (`m` not READY, so its instance
    /// cannot be read while a start or relaunch is under way, or `d` not
    /// READY) counts as not holding it, so `stale_dependents` errs toward
    /// stopping: at worst a restart more, never a dead endpoint kept.
    fn holds_current_session(&self, m: &Managed, d: &ServiceKey) -> bool {
        let State::Ready(inst) = &m.state else {
            return false;
        };
        let current = self
            .services
            .iter()
            .find(|o| &o.key == d)
            .and_then(|o| match &o.state {
                State::Ready(dep) => dep.session_number,
                _ => None,
            });
        matches!(
            (inst.dependency_sessions.get(d), current),
            (Some(held), Some(now)) if *held == now
        )
    }

    /// Lifecycle constraint 2 for a Service that lists Steps: whether a
    /// Service may start now. Every active idle Service that [`Holds::hold`]
    /// holds, given the Steps the pending plan returns (which have not
    /// completed again) and the Services already held, is held:
    /// it lists a returned Step, or depends on a Service held here or
    /// before. It returns to inactive, with [`Managed::held_for`] naming
    /// the Step, so no gate starts it, first time or again. Its scope's
    /// Steps run after the Steps it lists (`run_workload`'s implied Step
    /// dependencies, specs/cli/run.md "Step Selection Logic"; a dependent's
    /// scope is within the scope of the Service it lists, Template Schemas
    /// §9.1 rule 2), so [`activate_for_step`](Self::activate_for_step)
    /// activates it again when its next Step is reached, once the Step has
    /// completed again. A held Service that lists the Step and was stopped
    /// to start again logs `is starting again ...: Step 'S1' has completed
    /// again` then. [`start_pending`](Self::start_pending) applies it
    /// before each wave, and the requeue
    /// ([`apply_rerun_plan`](Self::apply_rerun_plan))
    /// once it has stopped the Services of the plan. It then
    /// publishes the rule's inputs for the background relaunches
    /// ([`publish_holds`](Self::publish_holds)).
    fn hold_for_returned_steps(&mut self) {
        let mut holds = Holds {
            returned: self.steps_being_returned(),
            held: self.held_services(),
        };
        loop {
            let mut changed = false;
            for m in self.services.iter_mut() {
                if !m.active || !matches!(m.state, State::Idle) {
                    continue;
                }
                let Some(hold) = holds.hold(m.service.depends_on_steps(), &m.depends_on_services)
                else {
                    continue;
                };
                m.active = false;
                if hold.via.is_none() && m.restart_after.is_some() {
                    m.restart_after = Some(StaleCause::Step(hold.step.clone()));
                }
                holds.held.insert(m.key.clone(), hold.step.clone());
                m.held_for = Some(hold.step);
                changed = true;
            }
            if !changed {
                break;
            }
        }
        self.publish_holds();
    }

    /// The Steps the pending plan returns to the queue; none without one.
    fn steps_being_returned(&self) -> BTreeSet<String> {
        self.rerun_plan
            .as_ref()
            .map(|plan| plan.returned().clone())
            .unwrap_or_default()
    }

    /// The Services the manager holds idle, each with the Step it waits
    /// for ([`Managed::held_for`]).
    fn held_services(&self) -> BTreeMap<ServiceKey, String> {
        self.services
            .iter()
            .filter_map(|m| m.held_for.clone().map(|step| (m.key.clone(), step)))
            .collect()
    }

    /// Publish the inputs of [`Holds::hold`] in [`Shared::holds`] for the
    /// background relaunches: the Steps the pending plan returns
    /// and the held Services. A
    /// Service a background task held stays recorded while that task's
    /// outcome is uncollected (the Service is `Busy`); once collected, the
    /// Service's [`Managed::held_for`] records it.
    fn publish_holds(&self) {
        let returned = self.steps_being_returned();
        let held = self.held_services();
        let mut holds = self.shared.holds.lock().unwrap_or_else(|p| p.into_inner());
        holds.returned = returned;
        holds.held.retain(|key, _| {
            self.services
                .iter()
                .any(|m| m.key == *key && matches!(m.state, State::Busy(_)))
        });
        holds.held.extend(held);
    }

    /// Activate every Service whose scope is every Step (constraint 9: the
    /// Job will schedule a Task), so the next gate starts them. Called
    /// before the Task Session enters the Job's Environments, which may
    /// reference them.
    pub(super) fn activate_job_wide(&mut self) {
        for m in self.services.iter_mut().filter(|m| m.is_job_wide()) {
            m.active = true;
            m.held_for = None;
        }
    }

    /// Activate every Service whose scope includes `step`, so the next gate
    /// starts those not yet READY (a Service stopped because its scope had
    /// completed starts again in a new Session, constraint 8). A Service that
    /// lists Steps in its `dependencies` is activated only once every listed
    /// Step has completed (`completed`) — a listed Step outside the run's
    /// selection (`selected`) counts as completed, as a Step's own
    /// dependencies do under `--step` — and an error names a Service whose
    /// Step dependency is selected but not yet completed, which the Step
    /// ordering prevents. (Its Service dependencies are the gate's: it
    /// starts once they are READY, constraint 2.) Returns the names of the
    /// Services activated.
    pub(super) fn activate_for_step(
        &mut self,
        step: &str,
        completed: &BTreeSet<String>,
        selected: &BTreeSet<String>,
    ) -> Result<Vec<String>, RunError> {
        let mut activated = Vec::new();
        for m in self.services.iter_mut() {
            if m.active || !m.scope.contains(step) {
                continue;
            }
            let unmet: Vec<&str> = m
                .service
                .depends_on_steps()
                .filter(|d| selected.contains(*d) && !completed.contains(*d))
                .collect();
            // A Step dependency outside the selection (`--step` without
            // `--run-dependencies`) is taken as completed, as a Step's own
            // dependencies are; say so, since whatever that Step would have
            // produced for the Service is not there.
            let skipped: Vec<String> = m
                .service
                .depends_on_steps()
                .filter(|d| !selected.contains(*d))
                .map(|d| format!("'{d}'"))
                .collect();
            if !skipped.is_empty() {
                log_line(format!(
                    "{} depends on Step(s) {}, which {} not being run (--step without \
                     --run-dependencies); starting it as if {} had completed",
                    m.key,
                    skipped.join(", "),
                    if skipped.len() == 1 { "is" } else { "are" },
                    if skipped.len() == 1 { "it" } else { "they" },
                ));
            }
            if !unmet.is_empty() {
                return Err(format!(
                    "{} {} cannot start before Step '{step}': it depends on Step(s) {} which \
                     have not completed",
                    m.key,
                    scope_label(&m.scope),
                    unmet
                        .iter()
                        .map(|d| format!("'{d}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
                .into());
            }
            m.active = true;
            m.held_for = None;
            activated.push(m.key.name.clone());
        }
        Ok(activated)
    }

    /// The names of the registered Services whose scope includes `step` and
    /// which are not active (will be started for it).
    pub(super) fn inactive_for_step(&self, step: &str) -> Vec<String> {
        self.services
            .iter()
            .filter(|m| !m.active && m.scope.contains(step))
            .map(|m| m.key.to_string())
            .collect()
    }

    /// The first registered Service whose scope includes `step` and that a
    /// gate holds idle until a Step being returned to the queue has
    /// completed again ([`hold_for_returned_steps`](Self::hold_for_returned_steps)),
    /// described for the log: `Service 'B' (scope: Step T) is not started
    /// again until Step 'S1' has completed again` (`is not started until`
    /// for a Service not stopped to start again, which may never have
    /// started). No Task of `step` can run before that Service is READY
    /// (lifecycle constraint 3), which is after the requeue. `run_workload`
    /// calls [`activate_for_step`](Self::activate_for_step), which activates
    /// every Service in `step`'s scope, before the gates run for `step`, so
    /// a Service this finds was held by one of those gates.
    pub(super) fn held_for_step(&self, step: &str) -> Option<String> {
        self.services
            .iter()
            .filter(|m| !m.active && matches!(m.state, State::Idle) && m.scope.contains(step))
            .find_map(|m| {
                m.held_for.as_ref().map(|held| {
                    format!(
                        "{} {} is not started {}until Step '{held}' has completed again",
                        m.key,
                        scope_label(&m.scope),
                        if m.restart_after.is_some() {
                            "again "
                        } else {
                            ""
                        },
                    )
                })
            })
    }

    /// The endpoints an entity declared by `document` may reference in the
    /// Task Session (`port` and `connectAddress`; `bindAddress` is never
    /// seeded here), per `visibility`:
    ///
    /// - [`Visibility::Step`] — a Task of the Step, or one of its Step
    ///   Environments: the READY inline Services of the Job Template whose
    ///   scope includes the Step, and the READY attached Services bound to
    ///   the Job Template's `externalServices` — seeded by scope, which is
    ///   every Step, not by visibility: a Step that does not list
    ///   `service: <requirement>` gets the symbols too, but template
    ///   validation has already rejected any reference from it (Template
    ///   Schemas §9 scope rule 3, §9.8 item 2);
    /// - [`Visibility::Environment`] — a Job Environment, the Job Template's
    ///   own or an attached one: the READY Services of `document` it lists in
    ///   its `dependencies` and, for the Job Template's own, the READY
    ///   attached Services bound to the requirements it lists (Template
    ///   Schemas §4 item 8, §9 scope rules 4–5, §1.2.2 item 3). A Job
    ///   Environment that lists an inline Service has put every Step in its
    ///   scope, so the Service is READY before the Environment is entered.
    pub(super) fn task_scope_endpoints(
        &self,
        document: &Document,
        visibility: Visibility<'_>,
    ) -> Vec<ServiceEndpoints> {
        let mut out: Vec<ServiceEndpoints> = self
            .services
            .iter()
            .filter(|m| m.key.document == *document)
            .filter(|m| match visibility {
                Visibility::Step(step) => m.scope.contains(step),
                Visibility::Environment(env) => env.depends_on_service(&m.key.name),
            })
            .filter_map(|m| match &m.state {
                State::Ready(inst) => inst.endpoints.clone(),
                _ => None,
            })
            .collect();
        if matches!(document, Document::JobTemplate) {
            for binding in &self.shared.config.requirement_bindings {
                let listed = match visibility {
                    Visibility::Step(_) => true,
                    Visibility::Environment(env) => env.depends_on_service(&binding.requirement),
                };
                if !listed {
                    continue;
                }
                let key = ServiceKey::of_binding(binding);
                if let Some(endpoints) = self.ready_endpoints_of(&key) {
                    out.push(endpoints);
                }
            }
        }
        out
    }

    /// The names, among those of the run's Services, that `lists` accepts:
    /// the names an Environment lists, for a [`TaskSessionHolder`]. A Job
    /// Template's `externalServices` requirement has the name of the
    /// attached Service it is bound to ([`RequirementBinding`]), so its
    /// name is among them.
    pub(super) fn listed_names(&self, lists: &dyn Fn(&str) -> bool) -> BTreeSet<String> {
        self.services
            .iter()
            .map(|m| m.key.name.as_str())
            .filter(|name| lists(name))
            .map(str::to_string)
            .collect()
    }

    /// The Services of `keys` that an Environment in `holders` lists:
    /// those whose stop must wait until the Task Session has exited it
    /// (lifecycle constraint 6).
    fn held_by(&self, holders: &[TaskSessionHolder], keys: &[ServiceKey]) -> Vec<ServiceKey> {
        keys.iter()
            .filter(|key| {
                holders.iter().any(|h| {
                    self.lists_one_of(
                        &h.document,
                        &|name| h.names.contains(name),
                        std::slice::from_ref(*key),
                    )
                })
            })
            .cloned()
            .collect()
    }

    /// Lifecycle constraint 6 for a stop under "Service failure and
    /// restart" step 8: when a dependent that
    /// [`restart_dependents`](Self::restart_dependents) would stop for
    /// `replaced` is listed by an Environment the Task Session is inside
    /// (`holders`), record it on `outcome` and leave the stops for the next
    /// gate pass, which the caller runs once it has ended the Task Session:
    /// each of `replaced` is flagged `pending_replaced`, so that pass
    /// handles it as this one would have. Returns whether the gate should
    /// stop here.
    fn defer_stops_for_task_session(
        &mut self,
        replaced: &[ServiceKey],
        holders: &[TaskSessionHolder],
        outcome: &mut GateOutcome,
    ) -> bool {
        if replaced.is_empty() || holders.is_empty() {
            return false;
        }
        let keys: Vec<ServiceKey> = self.stale_dependents(replaced).into_keys().collect();
        let held = self.held_by(holders, &keys);
        if held.is_empty() {
            return false;
        }
        for m in self.services.iter_mut() {
            if replaced.contains(&m.key) {
                m.pending_replaced = true;
            }
            // Each of these is stopped by the next gate pass, once the Task
            // Session has exited its Environments: their ends are decided
            // now, so nothing observed meanwhile is a failure, and a client
            // Environment's onExit still reaches them.
            if keys.contains(&m.key) {
                if let State::Ready(inst) = &m.state {
                    decide_end_of(inst);
                }
            }
        }
        outcome.deferred_stops = held;
        true
    }

    /// Whether an Environment declared by `document` that lists the
    /// Services `lists` accepts (by name, as written in `dependencies`; for
    /// a Step Environment, its Step's, which it shares) lists one of `keys`,
    /// directly or, for the Job Template's, through a bound
    /// `externalServices` requirement.
    pub(super) fn lists_one_of(
        &self,
        document: &Document,
        lists: &dyn Fn(&str) -> bool,
        keys: &[ServiceKey],
    ) -> bool {
        self.lists_any(document, lists, |m| keys.contains(&m.key))
    }

    /// Whether `env`, declared by `document`, lists a Service whose scope
    /// completes once no Step of `remaining` is left to run
    /// ([`stop_completed_scopes`](Self::stop_completed_scopes)): the Task
    /// Session exits such an Environment before the Service stops
    /// (constraint 6).
    pub(super) fn lists_completing(
        &self,
        document: &Document,
        env: &Environment,
        remaining: &BTreeSet<String>,
    ) -> bool {
        self.lists_any(document, &|name| env.depends_on_service(name), |m| {
            m.scope_completes(remaining)
        })
    }

    /// Whether an entity declared by `document` that lists the Services
    /// `lists` accepts (by name) lists a Service `pred` holds for: one of
    /// its own document's, or for the Job Template's, the attached Service
    /// bound to a requirement it lists.
    fn lists_any(
        &self,
        document: &Document,
        lists: &dyn Fn(&str) -> bool,
        pred: impl Fn(&Managed) -> bool,
    ) -> bool {
        let holds = |key: &ServiceKey| self.services.iter().any(|m| m.key == *key && pred(m));
        self.services
            .iter()
            .any(|m| m.key.document == *document && lists(&m.key.name) && pred(m))
            || (matches!(document, Document::JobTemplate)
                && self
                    .shared
                    .config
                    .requirement_bindings
                    .iter()
                    .any(|b| lists(&b.requirement) && holds(&ServiceKey::of_binding(b))))
    }

    fn ready_endpoints_of(&self, key: &ServiceKey) -> Option<ServiceEndpoints> {
        self.services
            .iter()
            .find(|m| m.key == *key)
            .and_then(|m| match &m.state {
                State::Ready(inst) => inst.endpoints.clone(),
                _ => None,
            })
    }

    /// The readiness gate (constraint 3), run before every Task: observe
    /// any instance failure since the last gate and begin the restart decision
    /// for it; await every background start/relaunch; stop the Services
    /// that depend on one whose Session was replaced, to start them again;
    /// start every active Service not yet started, in waves of Services
    /// whose Service dependencies are READY (constraint 2); repeat until
    /// every active Service is READY or FAILED.
    ///
    /// While a `RERUN` is pending, its completed Tasks are returned before
    /// the relaunch ("Service failure and restart" step 3): no Service that
    /// lists a Step the plan returns, or depends on a held Service, is
    /// started by this gate, first time or again (lifecycle constraint 2;
    /// [`hold_for_returned_steps`](Self::hold_for_returned_steps)): it
    /// starts once the Step has completed again. The instance failures one
    /// poll of it observes are handled together
    /// ([`begin_recovery`](Self::begin_recovery)), so the plan holds what
    /// all of them return before any of their relaunches begins.
    ///
    /// `holders` are the Environments the Task Session is inside. When a
    /// Service the gate would stop under step 8 is listed by one of them,
    /// the gate stops before that stop and returns it in
    /// [`GateOutcome::deferred_stops`] (lifecycle constraint 6); the caller
    /// ends the Task Session and runs the gate again with no holders.
    pub(super) async fn gate(
        &mut self,
        holders: &[TaskSessionHolder],
    ) -> Result<GateOutcome, RunError> {
        let mut outcome = GateOutcome::default();
        loop {
            // The run is stopping: nothing more is started or awaited here —
            // `stop_all` tears the Services down. Terminating the loop
            // explicitly on cancellation is what keeps a Service left `Idle`
            // but `active` (e.g. a dependent whose upstream was `Stopped`
            // mid-relaunch) from either erroring or spinning the loop, since
            // the per-round predicates below (`any_busy` / `any_startable` /
            // `any_pending_replaced`) know nothing of cancellation.
            if self.shared.config.cancel_token.is_cancelled() {
                break;
            }
            // An instance whose onRun process has exited is not READY; its
            // exit is published once its output is read (invariant H), and
            // the gate decides on it first.
            self.await_exit_drains().await;
            let detected = self.poll_failures();
            if !detected.is_empty() {
                self.begin_recovery(detected).await;
            }
            if !self.any_busy() && !self.any_startable() && !self.any_pending_replaced() {
                break;
            }
            let (settled, interrupted) = self.await_busy(&mut outcome).await?;
            if !outcome.failure.is_empty() {
                break;
            }
            if self.defer_stops_for_task_session(&settled, holders, &mut outcome) {
                break;
            }
            self.restart_dependents(&settled, &mut outcome).await;
            if interrupted {
                // A READY Service failed while the gate waited: handled at
                // the top of the loop before anything is started.
                continue;
            }
            self.start_pending(&mut outcome, holders).await?;
            if !outcome.failure.is_empty() || !outcome.deferred_stops.is_empty() {
                break;
            }
        }
        Ok(outcome)
    }

    /// Constraint 6: stop every active Service whose scope contains none of
    /// `remaining` (the Steps still to run), in dependency order — a Service
    /// before any it depends on (constraint 4) — and return each to idle.
    /// A Service whose scope is every Step is stopped only by
    /// [`stop_all`](Self::stop_all).
    ///
    /// Returns the FAILED verdicts that were decided during the scope's last
    /// Task and that no readiness gate ran to collect (see
    /// [`stop_set`](Self::stop_set)), so the caller fails the scope
    /// ("Service failure and restart" step 4). A relaunch still undecided is
    /// cut short, not awaited: the scope has completed, so its outcome is no
    /// longer a failure.
    pub(super) async fn stop_completed_scopes(
        &mut self,
        remaining: &BTreeSet<String>,
    ) -> Result<Vec<ServiceFailure>, RunError> {
        let done: BTreeSet<ServiceKey> = self
            .services
            .iter()
            .filter(|m| m.scope_completes(remaining))
            .map(|m| m.key.clone())
            .collect();
        let failures = self.stop_set(&done).await?;
        for m in self.services.iter_mut().filter(|m| done.contains(&m.key)) {
            m.scope_stopped = matches!(m.state, State::Idle);
        }
        Ok(failures)
    }

    /// Signal scope completion to every active Service whose scope contains
    /// none of `remaining` (constraint 6): decide its end
    /// ([`Managed::decide_end`]), so that a relaunch in flight returns
    /// `Stopped` rather than deciding FAILED and the Service Session's own
    /// health check, `onRun` timeout or `openjd_fail` no longer stops it.
    /// Called the moment the scope's last Task returns, before the Task
    /// Session exits its Environments, so that nothing observed during those
    /// exits is a failure ("an exit observed after the scope has completed
    /// is not a failure") and an Environment's `onExit` still reaches the
    /// Service. The Session teardown itself follows in
    /// [`stop_completed_scopes`](Self::stop_completed_scopes).
    pub(super) fn complete_scopes(&mut self, remaining: &BTreeSet<String>) {
        for m in self
            .services
            .iter()
            .filter(|m| m.scope_completes(remaining))
        {
            m.decide_end();
        }
    }

    /// Signal completion of every scope, as [`complete_scopes`](Self::complete_scopes)
    /// does for one Step's: the run goes on to no other Task. Called when
    /// the run's last Task has returned or its Tasks ended with an error
    /// (`execute_step`), when the run fails (`RunFailure::set`), and as a
    /// guard before the Job Environments exit (`run_workload`, `execute`).
    pub(super) fn complete_all_scopes(&mut self) {
        for m in self.services.iter().filter(|m| m.active) {
            m.decide_end();
        }
    }

    /// Stop everything, in dependency order (constraint 4), after the Task
    /// Session has exited the Job's Environments. Returns the FAILED
    /// verdicts decided during the run's last Task that no gate collected,
    /// as [`stop_completed_scopes`](Self::stop_completed_scopes) does: a
    /// job-wide Service whose attempts ran out during that Task fails the
    /// Job.
    pub(super) async fn stop_all(&mut self) -> Result<Vec<ServiceFailure>, RunError> {
        let all: BTreeSet<ServiceKey> = self.services.iter().map(|m| m.key.clone()).collect();
        self.stop_set(&all).await
    }

    /// Stop the Services in `keys`: decide their ends
    /// ([`Managed::decide_end`], which also cancels their background work)
    /// and end their Sessions, each before any Service it depends on
    /// (constraint 4; see [`stop_order`](Self::stop_order)).
    ///
    /// A background task that had already decided FAILED when its stop token
    /// was canceled — and may still have been running `onExit` — returns
    /// `Outcome::Failed` rather than `Stopped`; those verdicts are collected
    /// and returned, since no gate will run to see them. A task cut short
    /// before deciding returns `Stopped`, and is not a failure.
    async fn stop_set(
        &mut self,
        keys: &BTreeSet<ServiceKey>,
    ) -> Result<Vec<ServiceFailure>, RunError> {
        let mut failures = Vec::new();
        if keys.is_empty() {
            return Ok(failures);
        }
        for m in self.services.iter().filter(|m| keys.contains(&m.key)) {
            m.decide_end();
        }
        // A background task that panicked is an internal error, but every
        // other Service is still stopped (in order) before it is reported.
        let mut first_error = None;
        for idx in self.stop_order(keys) {
            let m = &mut self.services[idx];
            match stop_managed(m, &self.shared).await {
                Ok(Some(reason)) => failures.push(ServiceFailure {
                    name: m.key.name.clone(),
                    document: m.key.document.clone(),
                    scope: m.scope.clone(),
                    reason,
                }),
                Ok(None) => {}
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(failures),
        }
    }

    /// The order in which to stop the Services in `keys` (constraint 4):
    /// each before any Service it depends on — the reverse topological order
    /// of the dependency graph restricted to `keys`, in waves of Services no
    /// other pending Service depends on; registration order breaks ties,
    /// latest first.
    fn stop_order(&self, keys: &BTreeSet<ServiceKey>) -> Vec<usize> {
        let mut order = Vec::with_capacity(keys.len());
        let mut pending: BTreeSet<ServiceKey> = keys.clone();
        while !pending.is_empty() {
            let depended_on_by_pending: BTreeSet<ServiceKey> = self
                .services
                .iter()
                .filter(|m| pending.contains(&m.key))
                .flat_map(|m| m.depends_on_services.iter().cloned())
                .collect();
            let mut wave: Vec<usize> = self
                .services
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    pending.contains(&m.key) && !depended_on_by_pending.contains(&m.key)
                })
                .map(|(i, _)| i)
                .collect();
            if wave.is_empty() {
                // Cannot happen for an acyclic dependency graph; take the
                // rest in reverse registration order rather than spin.
                wave = self
                    .services
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| pending.contains(&m.key))
                    .map(|(i, _)| i)
                    .collect();
            }
            wave.reverse();
            for idx in wave {
                pending.remove(&self.services[idx].key);
                order.push(idx);
            }
        }
        order
    }

    /// Resolve when, while a Task runs, a READY Service suffers an instance
    /// failure (its health check declares it UNHEALTHY, or its `onRun` exits
    /// other than by cancelation), or a Service's background recovery
    /// decides FAILED. Pending forever when neither can happen.
    pub(super) async fn wait_in_task_event(&mut self) -> InTaskEvent {
        loop {
            // A relaunch that became READY while the Task ran is still
            // `Busy` (its READY outcome waits in the JoinHandle for a gate
            // that will not run until the Task ends). Promote it so that
            // its exit is watched like any READY instance's.
            if let Some(scope) = self.promote_finished_relaunches().await {
                return InTaskEvent::Failed(scope);
            }
            if let Some(d) = self.wait_ready_instance_failure().await {
                return InTaskEvent::Instance(d);
            }
        }
    }

    /// Take every `Busy` background task that has finished with
    /// `Outcome::Ready` and hold its instance as `State::Ready`, so that it
    /// is watched. `Failed` and `Stopped` outcomes are left in place for the
    /// next gate (or scope end) to collect; the union of the scopes of the
    /// `Failed` ones not yet reported is returned, so that the running Task
    /// can be failed if it falls in any of them (How Jobs Are Run "Service failure and
    /// restart" step 4).
    async fn promote_finished_relaunches(&mut self) -> Option<ServiceScope> {
        let mut failed: Option<ServiceScope> = None;
        let retain = self.shared.config.retain_working_dir;
        let shared = Arc::clone(&self.shared);
        for m in self.services.iter_mut() {
            // The handle is awaited in place (`&mut JoinHandle` is a
            // Future) and the state replaced only once its output is in
            // hand: this future runs inside the Task's `select!` and may be
            // dropped at any await, after which the handle — still `Busy`,
            // its output untaken — is awaited by the next gate.
            // A settled task whose output is not yet stored is awaited
            // too: it finishes at once.
            let result = match &mut m.state {
                State::Busy(handle) if shared.background_settled(handle) => {
                    let id = handle.id();
                    let result = handle.await;
                    shared.forget_background(id);
                    result
                }
                _ => continue,
            };
            match result {
                Ok((inst, Outcome::Ready { replaced })) => {
                    // A new-Session relaunch changed the endpoints; the
                    // gate's dependents check runs next time it is reached.
                    m.pending_replaced |= replaced;
                    m.deferred_failure = false;
                    m.state = State::Ready(Box::new(inst));
                }
                Ok((inst, outcome)) => {
                    if matches!(outcome, Outcome::Failed(_)) && !m.failed_noticed {
                        m.failed_noticed = true;
                        // Every FAILED this pass marks is reported: the
                        // union of their scopes, so a running Task in any
                        // of them is canceled.
                        failed = Some(merge_scopes(failed.take(), &m.scope));
                    }
                    // Re-spawn a trivial task carrying the finished outcome,
                    // so the gate's `await_busy` sees exactly what it would
                    // have.
                    m.state = State::Busy(tokio::spawn(async move { (inst, outcome) }));
                }
                Err(e) => {
                    // The task panicked (an internal error): its instance is
                    // gone with it. Hand the next gate a FAILED outcome, as
                    // `await_busy` would have reported had it awaited the
                    // panic itself, so the run fails rather than carrying on
                    // without the Service.
                    let reason = format!("background task failed: {e}");
                    log_line(format!(
                        "{} {} is FAILED: {reason}",
                        m.key,
                        scope_label(&m.scope)
                    ));
                    let inst = m.new_instance(retain);
                    m.state =
                        State::Busy(tokio::spawn(async move { (inst, Outcome::Failed(reason)) }));
                    m.failed_noticed = true;
                    failed = Some(merge_scopes(failed.take(), &m.scope));
                }
            }
        }
        self.publish_ready();
        failed
    }

    /// Take the errors of the Service Session teardowns that failed since
    /// the last call (`Shared::teardown_errors`), each already logged; the
    /// caller fails the run with them.
    pub(super) fn take_teardown_errors(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .shared
                .teardown_errors
                .lock()
                .expect("teardown_errors lock"),
        )
    }

    /// Whether an entity declared by `document` that lists the Services
    /// `lists` accepts (by name) lists any registered Service, whatever its
    /// state: one of its own document's, or for the Job Template's, the
    /// attached Service bound to a requirement it lists.
    pub(super) fn lists_a_service(
        &self,
        document: &Document,
        lists: &dyn Fn(&str) -> bool,
    ) -> bool {
        self.lists_any(document, lists, |_| true)
    }

    /// Take the FAILED verdict of every background start or relaunch that
    /// has reached one, without reporting it (unlike
    /// [`promote_finished_relaunches`](Self::promote_finished_relaunches)):
    /// every `Busy` task that has settled, or whose FAILED outcome the
    /// in-Task watcher has already reported (`failed_noticed`, a trivial
    /// task that finishes at once), is awaited; a FAILED (or panicked) one
    /// leaves its Service FAILED and is returned for the Results, and any
    /// other outcome is put back for the next gate as it was. The caller
    /// fails the run with them before a Step's Environments exit
    /// (specs/sessions/service-session.md, the route table of `openjd run`).
    pub(super) async fn take_finished_failures(&mut self) -> Vec<ServiceFailure> {
        let mut failures = Vec::new();
        let shared = Arc::clone(&self.shared);
        for m in self.services.iter_mut() {
            let result = match &mut m.state {
                State::Busy(handle) if m.failed_noticed || shared.background_settled(handle) => {
                    let id = handle.id();
                    let result = handle.await;
                    shared.forget_background(id);
                    result
                }
                _ => continue,
            };
            let reason = match result {
                Ok((_, Outcome::Failed(reason))) => reason,
                Err(e) => {
                    let reason = format!("background task failed: {e}");
                    log_line(format!(
                        "{} {} is FAILED: {reason}",
                        m.key,
                        scope_label(&m.scope)
                    ));
                    reason
                }
                Ok((inst, outcome)) => {
                    // Put back through `spawn_background`, which signals
                    // `settled`, so a watcher waiting on it re-scans.
                    m.state = State::Busy(shared.spawn_background(async move { (inst, outcome) }));
                    continue;
                }
            };
            m.state = State::Failed;
            failures.push(ServiceFailure {
                name: m.key.name.clone(),
                document: m.key.document.clone(),
                scope: m.scope.clone(),
                reason,
            });
        }
        failures
    }

    /// Wait for a READY instance to exit or become UNHEALTHY, or for a
    /// background start or relaunch to finish (returning `None`, so the
    /// caller re-scans and re-arms).
    async fn wait_ready_instance_failure(&self) -> Option<Detected> {
        let mut watchers: Vec<Pin<Box<dyn Future<Output = Option<Detected>> + Send>>> = Vec::new();
        if self.any_busy() {
            // `notify_one` stores a permit when nothing waits, so a finish
            // between the caller's scan and this await is not missed; a
            // stale permit costs one extra scan.
            let shared = Arc::clone(&self.shared);
            watchers.push(Box::pin(async move {
                shared.settled.notified().await;
                None
            }));
        }
        for (idx, m) in self.services.iter().enumerate() {
            let State::Ready(inst) = &m.state else {
                continue;
            };
            // Already handed to the next gate (`defer_failure`).
            if m.deferred_failure {
                continue;
            }
            // As in `poll_failures`.
            let Some(session) = inst.session.as_ref().filter(|s| !s.end_is_decided()) else {
                continue;
            };
            let (Some(mut exit_rx), Some(mut health_rx)) =
                (session.exit_watch(), session.health_watch())
            else {
                continue;
            };
            watchers.push(Box::pin(async move {
                loop {
                    // The rule of `instance_failure_of`, waited on.
                    // UNHEALTHY — and a reported openjd_fail — are published
                    // as soon as the Session decides them, before the
                    // canceled onRun has exited: the instance is UNREADY
                    // now, and no further Task is gated on it.
                    match health_rx.borrow_and_update().clone() {
                        ServiceHealth::Unhealthy(u) => {
                            return Some(Detected {
                                idx,
                                failure: InstanceFailure::Unhealthy(u),
                            });
                        }
                        ServiceHealth::Failed { message } => {
                            return Some(Detected {
                                idx,
                                failure: InstanceFailure::Reported(message),
                            });
                        }
                        ServiceHealth::DaemonFailed {
                            environment,
                            reason,
                        } => {
                            return Some(Detected {
                                idx,
                                failure: InstanceFailure::Daemon(describe_daemon_failure(
                                    &environment,
                                    &reason,
                                )),
                            });
                        }
                        _ => {}
                    }
                    let current = exit_rx.borrow_and_update().clone();
                    match current {
                        Some(exit) if exit.canceled => std::future::pending::<()>().await,
                        Some(exit) => {
                            return Some(Detected {
                                idx,
                                failure: InstanceFailure::from_exit(exit),
                            })
                        }
                        None => {}
                    }
                    tokio::select! {
                        r = exit_rx.changed() => {
                            if r.is_err() {
                                return Some(Detected {
                                    idx,
                                    failure: InstanceFailure::Exit(driver_lost_exit()),
                                });
                            }
                        }
                        r = health_rx.changed() => {
                            if r.is_err() {
                                // The driver is gone; the exit watcher
                                // reports what happened.
                                health_rx.mark_unchanged();
                                if exit_rx.changed().await.is_err() {
                                    return Some(Detected {
                                        idx,
                                        failure: InstanceFailure::Exit(driver_lost_exit()),
                                    });
                                }
                            }
                        }
                    }
                }
            }));
        }
        if watchers.is_empty() {
            std::future::pending::<()>().await;
        }
        let (detected, _, _) = futures_util::future::select_all(watchers).await;
        detected
    }

    /// Observe the restart decision for the instance failures `detected`,
    /// every failure one poll observed (How Jobs Are Run "Service failure
    /// and restart"): each Service becomes UNREADY (an UNHEALTHY instance
    /// once its canceled `onRun` has exited, which the background relaunch
    /// awaits) and its relaunch (or FAILED verdict) proceeds in the
    /// background. Returns the scopes of the Services among them whose
    /// `completedTasks` is `RERUN`, so the caller can cancel a running Task
    /// in one of them. (A Service that gave none, which only one with
    /// `maxRestarts` 0 may, is not relaunched: the failure fails the scope.)
    ///
    /// Every such `RERUN` is added to the pending plan
    /// ([`observe_rerun`](Self::observe_rerun)), and the plan is published
    /// ([`publish_holds`](Self::publish_holds)), once, before any of these
    /// relaunches begins, so that a relaunch is
    /// not begun while a Step its Service lists is being returned (lifecycle
    /// constraint 2), whatever the order of the failures in the poll. A
    /// relaunch already under way checks the same published inputs before
    /// it next launches.
    pub(super) async fn begin_recovery(&mut self, detected: Vec<Detected>) -> Vec<ServiceScope> {
        let rerun: Vec<ServiceScope> = detected
            .iter()
            .filter_map(|d| self.rerun_scope_of(d))
            .collect();
        for scope in &rerun {
            self.observe_rerun(scope);
        }
        self.publish_holds();
        for d in detected {
            self.spawn_recovery(d);
            test_delay_after_relaunch_spawn().await;
        }
        rerun
    }

    /// The scope whose completed Tasks the failure `detected` returns to
    /// the queue: its Service's, when its `completedTasks` is `RERUN`.
    fn rerun_scope_of(&self, detected: &Detected) -> Option<ServiceScope> {
        let m = &self.services[detected.idx];
        (m.policy == Some(CompletedTasksPolicy::Rerun)).then(|| m.scope.clone())
    }

    /// Mark the Service of `detected` UNREADY and spawn its relaunch, or
    /// its FAILED verdict, in the background ([`begin_recovery`](Self::begin_recovery),
    /// which has published the inputs of lifecycle constraint 2 first).
    fn spawn_recovery(&mut self, detected: Detected) {
        let Detected { idx, failure } = detected;
        let policy = self.services[idx].policy;
        let m = &mut self.services[idx];
        m.deferred_failure = false;
        // Only a READY instance is recovered; any other state is left as it
        // is (replacing a `Busy` one would drop its JoinHandle and leave its
        // Session without an end, `end_session_of`).
        if !matches!(m.state, State::Ready(_)) {
            return;
        }
        if let State::Ready(inst) = std::mem::replace(&mut m.state, State::Failed) {
            if let InstanceFailure::Unhealthy(u) = &failure {
                log_line(format!(
                    "{} {} is UNHEALTHY: {u}",
                    inst.label, inst.scope_label
                ));
            }
            let kind = failure.into_kind();
            log_line(format!(
                "{} {} is UNREADY: {} ({})",
                inst.label,
                inst.scope_label,
                kind.describe(),
                describe_policy(policy)
            ));
            m.state = State::Busy(self.shared.spawn_background(start_or_recover(
                *inst,
                Some(kind),
                self.shared.clone(),
                m.stop.clone(),
            )));
        }
    }

    /// Leave the instance failure `detected` to the next gate, which applies
    /// its restart policy: the watchers skip the
    /// instance from now on, so it is not reported again, and `poll_failures`
    /// still gives it to the gate (see [`Managed::deferred_failure`]). Its
    /// `RERUN` is observed now, so it is added to the pending plan now, and
    /// published for the relaunches under way.
    pub(super) fn defer_failure(&mut self, detected: &Detected) {
        self.services[detected.idx].deferred_failure = true;
        if let Some(scope) = self.rerun_scope_of(detected) {
            self.observe_rerun(&scope);
            self.publish_holds();
        }
    }

    /// Whether the instance failure `detected` uses its Service's last
    /// relaunch attempt (`restartPolicy.maxRestarts`), so the Service will
    /// be FAILED.
    pub(super) fn uses_last_attempt(&self, detected: &Detected) -> bool {
        match &self.services[detected.idx].state {
            State::Ready(inst) => inst.relaunches >= inst.service.restart_policy.max_restarts,
            _ => false,
        }
    }

    /// `first`, the failure the in-Task watcher observed
    /// ([`wait_in_task_event`](Self::wait_in_task_event)), followed by every
    /// other instance failure a poll observes now
    /// ([`poll_failures`](Self::poll_failures)), for
    /// [`begin_recovery`](Self::begin_recovery) to handle together.
    pub(super) fn failures_observed_with(&self, first: Detected) -> Vec<Detected> {
        let idx = first.idx;
        let mut out = vec![first];
        out.extend(self.poll_failures().into_iter().filter(|d| d.idx != idx));
        out
    }

    /// Every instance failure of a READY Service that its Session has
    /// published ([`published_failure`]): an UNHEALTHY or reported failure,
    /// a FAILED daemon of its Service Session (RFC 0014), an `onRun` exit
    /// other than by cancelation, or a lost driver. In Service order.
    fn poll_failures(&self) -> Vec<Detected> {
        self.services
            .iter()
            .enumerate()
            .filter_map(|(idx, m)| published_failure(m).map(|failure| Detected { idx, failure }))
            .collect()
    }

    /// Publish the health and exit watches of every READY Service's
    /// instance to `Shared::ready`, for the [`action_check`] of the
    /// background starts and relaunches. Called wherever a Service may have
    /// become READY. An entry a Service no longer has the instance of is
    /// safe to leave until the next publish: that instance's watches show an
    /// exit, or a later launch replaced them with fresh channels, and the
    /// check refuses either.
    fn publish_ready(&self) {
        let ready: BTreeMap<ServiceKey, DependencyWatch> = self
            .services
            .iter()
            .filter_map(|m| {
                let State::Ready(inst) = &m.state else {
                    return None;
                };
                let session = inst.session.as_ref()?;
                Some((
                    m.key.clone(),
                    DependencyWatch {
                        label: inst.label.clone(),
                        session: inst.session_number?,
                        exit: session.exit_watch()?,
                        process_exited: session.run_process_exit_watch()?,
                        health: session.health_watch()?,
                    },
                ))
            })
            .collect();
        *self.shared.ready.lock().unwrap_or_else(|p| p.into_inner()) = ready;
    }

    /// How READY the Services are that an entity declared by `document`
    /// lists (those `lists` accepts by name; [`lists_any`](Self::lists_any)),
    /// for the enters of invariant W (specs/sessions/service-session.md): an
    /// Environment that lists a Service is entered only once the Service is
    /// READY (lifecycle constraint 3).
    pub(super) fn listed_readiness(
        &self,
        document: &Document,
        lists: &dyn Fn(&str) -> bool,
    ) -> ListedReadiness {
        if self.lists_any(document, lists, |m| {
            published_failure(m).is_some() || exit_draining(m)
        }) {
            ListedReadiness::Failed
        } else if self.lists_any(document, lists, |m| {
            m.active && matches!(m.state, State::Busy(_) | State::Idle)
        }) {
            ListedReadiness::Pending
        } else {
            ListedReadiness::Ready
        }
    }

    /// A READY instance the in-Task watcher promoted from a new-Session
    /// relaunch, whose replaced endpoints no gate has yet acted on.
    fn any_pending_replaced(&self) -> bool {
        self.services.iter().any(|m| m.pending_replaced)
    }

    /// Whether a gate has something to handle: a failure deferred to it
    /// ([`defer_failure`](Self::defer_failure)), or a start or relaunch
    /// under way.
    pub(super) fn needs_gate(&self) -> bool {
        self.any_busy() || self.services.iter().any(|m| m.deferred_failure)
    }

    /// Wait until every READY instance whose `onRun` process has exited
    /// ([`exit_draining`]) has published its exit, or its driver is lost, so
    /// that `poll_failures` sees it. The exit is published once the rest of
    /// its output is read (at most 5 s, invariant H) and a `COMMAND` health
    /// check invocation in flight then has been stopped, which its
    /// cancelation method bounds: from the process's exit the
    /// instance is not READY (lifecycle constraint 10), and the gate decides
    /// on the exit before it starts anything or lets an Environment that
    /// lists the Service be entered (invariant W). Returns at once when the
    /// run is stopping.
    async fn await_exit_drains(&self) {
        let cancel = self.shared.config.cancel_token.clone();
        let mut exits: Vec<_> = self
            .services
            .iter()
            .filter(|m| exit_draining(m))
            .filter_map(|m| match &m.state {
                State::Ready(inst) => inst.session.as_ref().and_then(ServiceSession::exit_watch),
                _ => None,
            })
            .collect();
        if exits.is_empty() {
            return;
        }
        let published = futures_util::future::join_all(
            exits
                .iter_mut()
                // `Err` once the driver is gone: `exit_lost`.
                .map(|rx| async move { rx.wait_for(Option::is_some).await.is_ok() }),
        );
        tokio::select! {
            () = cancel.cancelled() => {}
            _ = published => {}
        }
    }

    fn any_busy(&self) -> bool {
        self.services
            .iter()
            .any(|m| matches!(m.state, State::Busy(_)))
    }

    /// An active Service that is idle: the gate has something to start.
    fn any_startable(&self) -> bool {
        self.services
            .iter()
            .any(|m| m.active && matches!(m.state, State::Idle))
    }

    /// Await every background task. Records FAILED Services on `outcome`
    /// (the first as its `failure`) and returns the keys of the Services
    /// that became READY in a new Session, and whether the wait was
    /// interrupted.
    ///
    /// The READY Services stay watched while it waits
    /// ([`wait_ready_instance_failure`](Self::wait_ready_instance_failure)):
    /// when one suffers an instance failure, the task awaited then is put
    /// back, still `Busy`, the rest are not awaited, and the wait returns
    /// interrupted, so the gate handles the failure (`poll_failures`) before
    /// it starts anything (invariant W, specs/sessions/service-session.md).
    async fn await_busy(
        &mut self,
        outcome: &mut GateOutcome,
    ) -> Result<(Vec<ServiceKey>, bool), RunError> {
        let mut replaced = Vec::new();
        for idx in 0..self.services.len() {
            let m = &mut self.services[idx];
            // A relaunch the in-Task watcher promoted to READY began a new
            // Session this gate has not yet accounted for. The instance may
            // since have failed again and be relaunching (`Busy`, possibly
            // in the same Session): its dependents still hold the endpoints
            // of the Session before, so the flag carries over to whatever
            // outcome is awaited below, and is put back when the wait
            // returns before deciding one. A Service no longer running (its
            // scope completed, or FAILED) has nothing to restart.
            let promoted = std::mem::take(&mut m.pending_replaced);
            if promoted && matches!(m.state, State::Ready(_)) {
                replaced.push(m.key.clone());
                outcome.new_session(&m.key);
            }
            if !matches!(m.state, State::Busy(_)) {
                continue;
            }
            let State::Busy(handle) = std::mem::replace(&mut m.state, State::Failed) else {
                unreachable!("checked above");
            };
            let id = handle.id();
            let mut handle = handle;
            // An instance failure the watcher reports that `poll_failures`
            // does not would interrupt the wait at once on every pass: stop
            // watching then, and await the task alone. (Both report a lost
            // driver, `exit_lost`; this keeps a difference between the two
            // rules from spinning the wait.)
            let mut watching = true;
            let joined = loop {
                if !watching {
                    break Some((&mut handle).await);
                }
                tokio::select! {
                    biased;
                    j = &mut handle => break Some(j),
                    d = self.wait_ready_instance_failure() => match d {
                        Some(d) if published_failure(&self.services[d.idx]).is_some() => break None,
                        Some(_) => watching = false,
                        None => {}
                    },
                }
            };
            let m = &mut self.services[idx];
            let Some(joined) = joined else {
                // Put back as it was, the promotion's flag included, for the
                // next pass to consume: the task's own outcome may say
                // `replaced: false`.
                m.pending_replaced |= promoted;
                m.state = State::Busy(handle);
                self.publish_ready();
                return Ok((replaced, true));
            };
            self.shared.forget_background(id);
            let (inst, result) = match joined {
                Ok(joined) => joined,
                Err(e) => {
                    // The run fails with this internal error; the flag is
                    // kept all the same, so no return path drops it.
                    m.pending_replaced |= promoted;
                    return Err(format!("{}: background task failed: {e}", m.key).into());
                }
            };
            match result {
                Outcome::Ready { replaced: r } => {
                    // `r`: this Session began anew along the way.
                    // `promoted`: an in-Task promotion already flagged it.
                    // `pending_new_session`: a `Regate` restart, whose new
                    // ports the gate must now propagate.
                    let new_session = r || promoted || m.pending_new_session;
                    m.pending_new_session = false;
                    if new_session {
                        replaced.push(m.key.clone());
                        outcome.new_session(&m.key);
                    }
                    m.deferred_failure = false;
                    m.state = State::Ready(Box::new(inst));
                }
                Outcome::Failed(reason) => {
                    let failure = ServiceFailure {
                        name: m.key.name.clone(),
                        document: m.key.document.clone(),
                        scope: m.scope.clone(),
                        reason,
                    };
                    // Reported once in the log (the `is FAILED:` line
                    // above) and once in the Results; not echoed here.
                    outcome.failure.push(failure);
                    m.state = State::Failed;
                }
                Outcome::Stopped => {
                    // Its end is decided (the run is stopping), but its
                    // Session, live once `onRun` was launched, is ended in
                    // `stop_order` by `stop_set` or `restart_dependents`,
                    // after the Services with a live Session that list it
                    // (lifecycle constraint 4).
                    m.pending_relaunches = inst.relaunches;
                    m.state = State::Stopping(Box::new(inst));
                    m.active = false;
                }
                Outcome::Regate { relaunches } => {
                    // The old Session has ended; restart from idle once the
                    // Services it lists are READY (constraint 2), carrying
                    // the consumed attempts. `start_pending`, run next in
                    // this gate loop, waits for the dependencies and
                    // re-seeds the new Session's in-scope endpoints. The
                    // restart opens a NEW Session (new ports), so flag it so
                    // this Service's own dependents are restarted when it is
                    // READY again (constraint 8).
                    m.pending_relaunches = relaunches;
                    m.pending_new_session = true;
                    m.state = State::Idle;
                }
                Outcome::Held { step } => {
                    // Lifecycle constraint 2 held the relaunch: the Service
                    // waits idle inactive, as `hold_for_returned_steps`
                    // holds one, carrying the attempts its failures used.
                    // It starts again in a new Service Session (new ports),
                    // so its dependents are restarted when it is READY
                    // again (constraint 8).
                    m.pending_relaunches = inst.relaunches;
                    m.pending_new_session = true;
                    m.restart_after = Some(StaleCause::Step(step.clone()));
                    m.held_for = Some(step);
                    m.active = false;
                    m.state = State::Idle;
                }
            }
        }
        self.publish_ready();
        Ok((replaced, false))
    }

    /// How Jobs Are Run "Service failure and restart" step 8: stop every
    /// Service with a Session that holds endpoint values of one of
    /// `replaced` (Services that began a new Service Session), or depends on
    /// a Service stopped here ([`stale_dependents`](Self::stale_dependents)),
    /// to be started again in a new Service Session
    /// ([`stop_to_restart`](Self::stop_to_restart)). They are stopped in the
    /// order of constraint 4 (dependents before the Services they list).
    ///
    /// The `completedTasks` of each applies to its own scope: under `RERUN`,
    /// or when it gave none, that is a `RERUN` observed now, added to the
    /// pending plan before the stops ([`observe_rerun`](Self::observe_rerun)),
    /// and the requeue handles the Services that list a Step it returns.
    /// Under `KEEP` the completed Tasks stand. A `Stopping` Service's end is
    /// decided, so it runs its scope no more and returns nothing.
    async fn restart_dependents(&mut self, replaced: &[ServiceKey], outcome: &mut GateOutcome) {
        let stale = self.stale_dependents(replaced);
        if stale.is_empty() {
            return;
        }
        let returned: Vec<ServiceScope> = self
            .services
            .iter()
            .filter(|m| stale.contains_key(&m.key))
            .filter(|m| m.returns_scope() && !matches!(m.state, State::Stopping(_)))
            .map(|m| m.scope.clone())
            .collect();
        for scope in &returned {
            self.observe_rerun(scope);
        }
        self.publish_holds();
        let keys: BTreeSet<ServiceKey> = stale.keys().cloned().collect();
        self.decide_ends_before_stops(&keys);
        for idx in self.stop_order(&keys) {
            let cause = stale[&self.services[idx].key].clone();
            self.stop_to_restart(idx, StaleCause::Service(cause), outcome)
                .await;
        }
    }

    /// One decision stops every Service of `keys` (How Jobs Are Run "Service
    /// failure and restart" steps 7 and 8), and the stops are then carried
    /// out one at a time ([`stop_to_restart`](Self::stop_to_restart)). Decide
    /// the end of each one's Session here, before the first stop, so that
    /// nothing observed in one while another is being stopped is a failure
    /// of it. A `Stopping` one's end is decided already.
    fn decide_ends_before_stops(&self, keys: &BTreeSet<ServiceKey>) {
        for m in self.services.iter().filter(|m| keys.contains(&m.key)) {
            if matches!(m.state, State::Ready(_) | State::Busy(_)) {
                m.decide_end();
            }
        }
    }

    /// Stop the Service `idx`, which has a Session (READY, or `Busy` after an
    /// interrupted `await_busy`), because of `cause`, to be started again in
    /// a new Service Session. This consumes none of its relaunch attempts.
    /// It is reported on `outcome` as beginning a new Service Session, and
    /// returns to idle still active, so a gate starts it again once every
    /// Service it depends on is READY, unless
    /// [`hold_for_returned_steps`](Self::hold_for_returned_steps) holds it
    /// because it lists a Step being returned. A `Stopping` one is ended and
    /// not started again. The caller has decided its end
    /// ([`decide_ends_before_stops`](Self::decide_ends_before_stops)).
    async fn stop_to_restart(&mut self, idx: usize, cause: StaleCause, outcome: &mut GateOutcome) {
        let shared = self.shared.clone();
        let m = &mut self.services[idx];
        let failure = |m: &Managed, reason: String| ServiceFailure {
            name: m.key.name.clone(),
            document: m.key.document.clone(),
            scope: m.scope.clone(),
            reason,
        };
        if matches!(m.state, State::Stopping(_)) {
            // Its end is decided (`await_busy` held it as `Stopping`):
            // its Session is ended here, in the caller's order, before the
            // Services it lists, and it is not started again.
            if let Err(e) = end_session_of(m, &shared).await {
                outcome.failure.push(failure(m, e.to_string()));
                m.state = State::Failed;
            }
            return;
        }
        log_line(format!(
            "{} {} is stopping: {} ({}; no relaunch attempt consumed)",
            m.key,
            scope_label(&m.scope),
            cause.stopping(),
            describe_dependent_restart_policy(m.policy)
        ));
        // Without the caller's decision, a `Busy` one's background task would
        // not be cut short, and the wait for it below could last forever.
        debug_assert!(m.stop.is_cancelled(), "{}: its end is not decided", m.key);
        // It starts again in a new Service Session, with new ports.
        outcome.new_session(&m.key);
        // READY, or `Busy` when a gate's wait for it was interrupted
        // (`await_busy`): its Session is ended, a background start or
        // relaunch first awaited and cut short through its stop token,
        // as `stop_managed` does, and the Service returns to idle, to be
        // started again by `start_pending`. The stop consumes none of
        // its relaunches, and does not give back those it used: a start
        // failure of the restart is its own.
        m.deferred_failure = false;
        match end_session_of(m, &shared).await {
            Ok(None) => {
                m.stop = shared.config.cancel_token.child_token();
                m.restart_after = Some(cause);
            }
            // The background task had decided FAILED before the
            // stop: that verdict stands, and it is not restarted.
            Ok(Some(reason)) => outcome.failure.push(failure(m, reason)),
            Err(e) => {
                outcome.failure.push(failure(m, e.to_string()));
                m.state = State::Failed;
            }
        }
    }

    /// How Jobs Are Run "Service failure and restart" step 7, at the
    /// requeue: apply the pending plan and clear it. Each Service of the
    /// plan consumed the results of a returned Step, through the Steps it
    /// lists or a Service it depends on, and is handled as its state now
    /// needs, in the order of constraint 4 among themselves:
    ///
    /// - one with a Session is stopped, to start again once the Step has
    ///   completed again ([`stop_to_restart`](Self::stop_to_restart));
    /// - one stopped because its scope completed has its `completedTasks`
    ///   applied ([`apply_completed_tasks`](Self::apply_completed_tasks));
    /// - an idle one, held or not yet started, has nothing to stop.
    ///
    /// Every active idle Service that lists a returned Step is then held
    /// ([`hold_for_returned_steps`](Self::hold_for_returned_steps)). Called
    /// by `run_workload` once the gate has settled the relaunches, before
    /// the Steps run again. The outcome's `new_sessions` names every stopped
    /// Service; the caller returns the plan's Steps to the queue.
    pub(super) async fn apply_rerun_plan(&mut self) -> (GateOutcome, RerunPlan) {
        let mut outcome = GateOutcome::default();
        let plan = self.rerun_plan.clone().unwrap_or_default();
        self.decide_ends_before_stops(plan.consumers());
        for idx in self.stop_order(plan.consumers()) {
            let m = &self.services[idx];
            let cause = match self.rerun_graph.consumed_through(&plan, &m.key) {
                Some(ConsumedThrough::Step(step)) => StaleCause::Step(step),
                Some(ConsumedThrough::Service(key)) => StaleCause::Service(key),
                None => continue,
            };
            if m.scope_stopped {
                self.apply_completed_tasks(idx, cause);
            } else if m.has_session() {
                self.stop_to_restart(idx, cause, &mut outcome).await;
            }
        }
        self.hold_for_returned_steps();
        self.rerun_plan = None;
        self.publish_holds();
        (outcome, plan)
    }

    /// Apply the `completedTasks` of the Service `idx`, stopped because its
    /// scope completed, at the requeue of a Step whose results it consumed
    /// (`cause`). It has no Session to end. Under `RERUN`, or when it gave
    /// none, the plan returns its scope's Steps, and it starts again when
    /// they next run. Under `KEEP` they stand, and it starts again, once the
    /// Step it lists has completed again, only if a Step of its scope runs
    /// again for another reason (a Step that depends on a returned Step, or
    /// one another `RERUN` returns).
    fn apply_completed_tasks(&mut self, idx: usize, cause: StaleCause) {
        let m = &mut self.services[idx];
        m.scope_stopped = false;
        if m.returns_scope() {
            log_line(format!(
                "{} {} stopped when its scope completed and starts again in a new Service \
                 Session when its scope runs again: {} ({}; no relaunch attempt consumed)",
                m.key,
                scope_label(&m.scope),
                cause.stopping(),
                describe_dependent_restart_policy(m.policy)
            ));
        } else {
            log_line(format!(
                "{} {} stopped when its scope completed: {}, but completedTasks: KEEP \
                 keeps its scope's completed Tasks; it starts again in a new Service \
                 Session when a Step of its scope runs again",
                m.key,
                scope_label(&m.scope),
                cause.stopping()
            ));
        }
        m.restart_after = Some(cause);
    }

    /// Start every active idle Service, in waves of Services whose Service
    /// dependencies are all READY (constraint 2). Each wave starts
    /// concurrently; the next begins when the wave has settled. Before each
    /// wave, every Service that lists a Step the pending plan returns, or
    /// depends on a held one, is held instead
    /// ([`hold_for_returned_steps`](Self::hold_for_returned_steps)).
    async fn start_pending(
        &mut self,
        outcome: &mut GateOutcome,
        holders: &[TaskSessionHolder],
    ) -> Result<(), RunError> {
        // The run is stopping: start nothing (and do not log a restart for a
        // Service that will not start). `gate` breaks on the same condition;
        // `stop_all` tears the Services down.
        if self.shared.config.cancel_token.is_cancelled() {
            return Ok(());
        }
        loop {
            // A READY Service whose instance failure is published (deferred
            // to the gate or not) is not READY to start a dependent against:
            // the gate handles it first (`gate`'s loop), so no Service
            // Session enters an Environment that lists it while it is dead
            // (invariant W).
            if self
                .services
                .iter()
                .any(|m| published_failure(m).is_some() || exit_draining(m))
            {
                return Ok(());
            }
            self.hold_for_returned_steps();
            self.publish_ready();
            let ready: BTreeMap<ServiceKey, ServiceEndpoints> = self
                .services
                .iter()
                .filter_map(|m| match &m.state {
                    State::Ready(inst) => inst.endpoints.clone().map(|e| (m.key.clone(), e)),
                    _ => None,
                })
                .collect();
            // The Service Session each READY Service runs in, recorded on a
            // new instance for the Services it depends on, whose endpoints it
            // is given here (`Instance::dependency_sessions`).
            let sessions: BTreeMap<ServiceKey, u32> = self
                .services
                .iter()
                .filter_map(|m| match &m.state {
                    State::Ready(inst) => inst.session_number.map(|n| (m.key.clone(), n)),
                    _ => None,
                })
                .collect();
            let known: BTreeSet<ServiceKey> = self.services.iter().map(|m| m.key.clone()).collect();
            let mut spawned = false;
            let mut blocked = Vec::new();
            for idx in 0..self.services.len() {
                let m = &self.services[idx];
                if !m.active || !matches!(m.state, State::Idle) {
                    continue;
                }
                let waiting_on: Vec<&ServiceKey> = m
                    .depends_on_services
                    .iter()
                    .filter(|r| known.contains(*r) && !ready.contains_key(*r))
                    .collect();
                if !waiting_on.is_empty() {
                    blocked.push(m.key.to_string());
                    continue;
                }
                // Constraint 2: the Services it depends on are READY; the
                // endpoints of those it lists seed its own actions, and those
                // of the Services each of its Environments lists seed that
                // Environment.
                let in_scope: Vec<ServiceEndpoints> = m
                    .listed_services
                    .iter()
                    .filter_map(|r| ready.get(r).cloned())
                    .collect();
                let environment_endpoints: Vec<Vec<ServiceEndpoints>> = m
                    .environment_listed
                    .iter()
                    .map(|keys| keys.iter().filter_map(|r| ready.get(r).cloned()).collect())
                    .collect();
                let retain = self.shared.config.retain_working_dir;
                let m = &mut self.services[idx];
                if m.stop.is_cancelled() {
                    m.stop = self.shared.config.cancel_token.child_token();
                }
                m.scope_stopped = false;
                if let Some(cause) = m.restart_after.take() {
                    log_line(format!(
                        "{} {} is starting again in a new Service Session: {}",
                        m.key,
                        scope_label(&m.scope),
                        cause.starting()
                    ));
                }
                let mut inst = m.new_instance(retain);
                // The instance carries the count now; it is set again when
                // the Service is left without an instance other than as
                // FAILED (`pending_relaunches`).
                m.pending_relaunches = 0;
                inst.in_scope = in_scope;
                inst.environment_endpoints = environment_endpoints;
                inst.dependency_sessions = inst
                    .depends_on
                    .iter()
                    .filter_map(|r| sessions.get(r).map(|n| (r.clone(), *n)))
                    .collect();
                m.state = State::Busy(self.shared.spawn_background(start_or_recover(
                    inst,
                    None,
                    self.shared.clone(),
                    m.stop.clone(),
                )));
                spawned = true;
            }
            if !spawned {
                if !blocked.is_empty()
                    && !self.any_busy()
                    && !self.shared.config.cancel_token.is_cancelled()
                {
                    return Err(format!(
                        "cannot order the start of Services {}: each depends on a Service that \
                         is not READY and is not starting",
                        blocked.join(", ")
                    )
                    .into());
                }
                return Ok(());
            }
            let (replaced, interrupted) = self.await_busy(outcome).await?;
            if !outcome.failure.is_empty() {
                return Ok(());
            }
            if self.defer_stops_for_task_session(&replaced, holders, outcome) {
                return Ok(());
            }
            self.restart_dependents(&replaced, outcome).await;
            if interrupted {
                // The gate handles the failure first (`gate`'s loop).
                return Ok(());
            }
        }
    }
}

/// What [`ServiceManager::listed_readiness`] found of the Services an
/// Environment lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListedReadiness {
    /// Every one is READY, or not active (nothing will start it).
    Ready,
    /// One is active and starting, relaunching or idle to be started: a gate
    /// starts it or waits for it. One that is still not READY after a gate
    /// (held, or its start blocked) is entered against.
    Pending,
    /// One is READY with a published instance failure that no gate has
    /// handled, or with an `onRun` process that has exited and an exit not
    /// yet published ([`exit_draining`]): a gate always runs first, since it
    /// always handles it (for the second, once the exit is published).
    Failed,
}

/// The health and exit watches of a READY Service that an Environment of a
/// dependent Service's Session depends on (`Shared::ready`).
#[derive(Clone)]
struct DependencyWatch {
    label: String,
    /// The number of the Service Session the instance runs in
    /// ([`Instance::session_number`]).
    session: u32,
    exit: tokio::sync::watch::Receiver<Option<ServiceRunExit>>,
    /// `true` once the instance's `onRun` process has exited, before its exit
    /// is on `exit` ([`ServiceSession::run_process_exit_watch`]).
    process_exited: tokio::sync::watch::Receiver<bool>,
    health: tokio::sync::watch::Receiver<ServiceHealth>,
}

/// The [`ActionCheck`] of a Service Session of `inst`: an Action begins only
/// while every Service the Session depends on is READY (lifecycle
/// constraint 2: "No Action of a Service Session … begins until … every
/// listed Service is READY, and every Service that an Environment the
/// Service Session enters lists is READY"). One set for every Action,
/// `inst.depends_on`, which is `Managed::depends_on_services`, the set
/// `start_pending` waits on before it starts the Service. A Service is
/// READY here when `Shared::ready` has its instance, that instance runs in
/// the Service Session whose endpoints this Session holds
/// (`inst.dependency_sessions`), and it has neither published an instance
/// failure (an UNHEALTHY or reported failure) nor exited, by any cause: its
/// `onRun` process has exited once the Session says so
/// ([`ServiceSession::run_process_exit_watch`]), before the exit itself is
/// published (lifecycle constraint 10). A dependency READY in another
/// Service Session than the one this Session was started against has new
/// endpoints, and the values this Session holds are no longer valid
/// ("Service failure and restart" step 8). `refused` is set when it
/// refuses, so the caller can tell a refusal from another failure.
fn action_check(
    inst: &Instance,
    shared: &Arc<Shared>,
    refused: Arc<std::sync::atomic::AtomicBool>,
) -> Option<ActionCheck> {
    if inst.depends_on.is_empty() {
        return None;
    }
    let depends_on = inst.depends_on.clone();
    let dependency_sessions = inst.dependency_sessions.clone();
    let shared = Arc::clone(shared);
    Some(Arc::new(move |_action: ServiceAction| {
        let ready = shared.ready.lock().unwrap_or_else(|p| p.into_inner());
        for key in &depends_on {
            let reason = match ready.get(key) {
                None => Some(format!("{key}, which it depends on, is not READY")),
                Some(w)
                    if dependency_sessions
                        .get(key)
                        .is_some_and(|n| *n != w.session) =>
                {
                    Some(format!(
                        "{}, which it depends on, began a new Service Session, so the endpoint \
                         values this Service Session holds are no longer valid",
                        w.label
                    ))
                }
                Some(w) => {
                    let exit = w.exit.borrow().clone();
                    let failed = exit.is_some()
                        || exit_lost(&w.exit)
                        || *w.process_exited.borrow()
                        || instance_failure_of(&w.health.borrow(), None).is_some();
                    failed.then(|| format!("{}, which it depends on, has failed", w.label))
                }
            };
            if let Some(reason) = reason {
                refused.store(true, Ordering::SeqCst);
                return Err(format!(
                    "{reason}; it starts again in a new Service Session once that Service is READY"
                ));
            }
        }
        Ok(())
    }))
}

/// The instance failure the Session of `m`'s READY instance has published
/// and the gate has not yet handled: an UNHEALTHY or reported failure, or an
/// `onRun` exit other than by cancelation, or a lost `onRun` driver (its
/// exit channel closed without an exit, [`exit_lost`]), which the in-Task
/// watcher reports the same way. `None` for a Service that is not READY,
/// and for a Session whose end is decided, in which nothing observed is a
/// failure.
fn published_failure(m: &Managed) -> Option<InstanceFailure> {
    let State::Ready(inst) = &m.state else {
        return None;
    };
    #[cfg(test)]
    if inst.scripted.as_ref().is_some_and(|s| s.failed) && !m.stop.is_cancelled() {
        return Some(InstanceFailure::Exit(driver_lost_exit()));
    }
    let session = inst.session.as_ref().filter(|s| !s.end_is_decided())?;
    watched_failure(&session.health_watch()?, &session.exit_watch()?)
}

/// The instance failure the watches of a READY instance say it has: a lost
/// driver ([`exit_lost`]), or what [`instance_failure_of`] decides from its
/// health and published exit. For [`published_failure`].
fn watched_failure(
    health: &tokio::sync::watch::Receiver<ServiceHealth>,
    exit: &tokio::sync::watch::Receiver<Option<ServiceRunExit>>,
) -> Option<InstanceFailure> {
    if exit_lost(exit) {
        return Some(InstanceFailure::Exit(driver_lost_exit()));
    }
    let exit = exit.borrow().clone();
    instance_failure_of(&health.borrow(), exit.as_ref())
}

/// Whether the `onRun` driver behind `exit` has gone without publishing an
/// exit: the channel is closed and carries none. A published exit stays
/// readable after the driver has returned, so this is `false` then.
fn exit_lost(exit: &tokio::sync::watch::Receiver<Option<ServiceRunExit>>) -> bool {
    exit.has_changed().is_err() && exit.borrow().is_none()
}

/// Whether `m`'s READY instance's `onRun` process has exited while its exit
/// is not yet published: the rest of its output is still being read
/// (invariant H's drain). Such an instance is not READY (lifecycle
/// constraint 10: the scheduler has learned of the exit), and its exit
/// decides once it is published, so the gate waits for it
/// ([`ServiceManager::await_exit_drains`]). `false` for a Session whose end
/// is decided, as in [`published_failure`]. A lost driver after the process
/// exit was recorded, which will publish no exit, also reads as draining
/// here: `listed_readiness` and `start_pending` check `published_failure`,
/// which reports it as an instance failure, and
/// [`ServiceManager::await_exit_drains`] returns at once for it (its exit
/// channel is closed), after which the gate's `poll_failures` reports it.
fn exit_draining(m: &Managed) -> bool {
    let State::Ready(inst) = &m.state else {
        return false;
    };
    let Some(session) = inst.session.as_ref().filter(|s| !s.end_is_decided()) else {
        return false;
    };
    let exited = session
        .run_process_exit_watch()
        .is_some_and(|w| *w.borrow());
    exited && session.exit_watch().is_some_and(|w| w.borrow().is_none())
}

/// The rule of what a READY instance's health and published exit say is an
/// instance failure: an UNHEALTHY or reported failure, a FAILED daemon of its
/// Service Session (RFC 0014), or an `onRun` exit other than by cancelation. A lost driver (no exit, channel closed) is
/// one too, decided beside it: [`watched_failure`] reads both for
/// `published_failure`; the in-Task watcher (`wait_ready_instance_failure`)
/// applies both as the watches change, waiting rather than reading
/// (`changed()` failing is the lost driver); and a Session's
/// [`action_check`] counts any exit, a canceled one too, and a lost driver
/// as not READY, since a dependency that has stopped is not READY either.
fn instance_failure_of(
    health: &ServiceHealth,
    exit: Option<&ServiceRunExit>,
) -> Option<InstanceFailure> {
    match health {
        ServiceHealth::Unhealthy(u) => return Some(InstanceFailure::Unhealthy(u.clone())),
        ServiceHealth::Failed { message } => {
            return Some(InstanceFailure::Reported(message.clone()))
        }
        ServiceHealth::DaemonFailed {
            environment,
            reason,
        } => {
            return Some(InstanceFailure::Daemon(describe_daemon_failure(
                environment,
                reason,
            )))
        }
        _ => {}
    }
    exit.filter(|e| !e.canceled)
        .cloned()
        .map(InstanceFailure::from_exit)
}

/// True when the Job Template declares an inline Service named `name` (its
/// own `Service.<name>.*` references mean that one; an attached Service of
/// the same name is a different Service, Template Schemas §1.2.2 item 3).
fn service_declared(job: &Job, name: &str) -> bool {
    job.services
        .iter()
        .flatten()
        .any(|s| matches!(s.document, Document::JobTemplate) && s.name == name)
}

fn policy_name(policy: CompletedTasksPolicy) -> &'static str {
    match policy {
        CompletedTasksPolicy::Keep => "KEEP",
        CompletedTasksPolicy::Rerun => "RERUN",
    }
}

/// `completedTasks: KEEP`, or, for a Service that gave none (so its
/// `maxRestarts` is 0 and a failure fails the scope), `completedTasks:
/// none; maxRestarts 0`.
fn describe_policy(policy: Option<CompletedTasksPolicy>) -> String {
    match policy {
        Some(p) => format!("completedTasks: {}", policy_name(p)),
        None => "completedTasks: none; maxRestarts 0, so the failure fails the scope".to_string(),
    }
}

/// How a dependent's `completedTasks` reads when it is stopped and started
/// again because a Service it lists began a new Service Session: as given,
/// or `RERUN` when none was.
fn describe_dependent_restart_policy(policy: Option<CompletedTasksPolicy>) -> String {
    match policy {
        Some(p) => format!("completedTasks: {}", policy_name(p)),
        None => "completedTasks omitted, read as RERUN".to_string(),
    }
}

/// The longest delay, in milliseconds, that
/// `OPENJD_RUN_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS` can ask
/// [`test_delay_after_relaunch_spawn`] for: a larger value delays this
/// long.
const MAX_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS: u64 = 10_000;

/// A test hook, read in every build profile: when the environment variable
/// `OPENJD_RUN_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS` holds a whole number of
/// milliseconds, sleep that long (at most
/// [`MAX_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS`]) after each failure
/// [`ServiceManager::begin_recovery`] handles (its relaunch, or its FAILED
/// verdict, spawned), before it handles the next failure of the same poll.
/// A background relaunch then reaches its check of lifecycle constraint 2
/// (`Shared::hold_instance`) before the manager goes on, so a CLI test can
/// pin that the inputs of that check were published for every failure of
/// the poll first, which otherwise only a race between threads would show.
/// The sleep leaves the decisions for the failures already observed as they
/// are, but it changes the run's timing, and so can change its outcome: it
/// delays the next poll, so failures that would be observed by separate
/// polls can be observed together, which changes which relaunches are held
/// (the in-Task CLI test relies on this); and in the in-Task watcher the
/// running Task is not polled during the sleep while its `timeout` keeps
/// running, so a Task whose timeout is shorter than the delay can fail. It
/// is for tests only. The
/// CLI tests run the `openjd` binary of the profile they are built in
/// (`cargo test --release` and CI's `cargo nextest run --release` run a
/// release binary), so the hook works the same in both.
///
/// The value is read strictly ([`parse_test_delay_ms`]): one or more ASCII
/// digits and nothing else. Any other value, unset included, delays
/// nothing, and is not reported: the hook is for tests, which set it
/// exactly.
async fn test_delay_after_relaunch_spawn() {
    let ms = std::env::var("OPENJD_RUN_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS")
        .ok()
        .and_then(|v| parse_test_delay_ms(&v));
    if let Some(ms) = ms {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
}

/// The delay `value` asks [`test_delay_after_relaunch_spawn`] for: `None`
/// unless it is one or more ASCII digits (no sign, white space or other
/// text), and at most [`MAX_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS`] (a larger
/// number, however many digits, gives that cap).
fn parse_test_delay_ms(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // All digits, so the only parse failure is overflow, which is over the cap.
    Some(
        value
            .parse::<u64>()
            .map_or(MAX_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS, |ms| {
                ms.min(MAX_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS)
            }),
    )
}

fn driver_lost_exit() -> ServiceRunExit {
    ServiceRunExit {
        state: openjd_sessions::ActionState::Failed,
        exit_code: None,
        canceled: false,
        unhealthy: None,
        reported_failure: None,
        fail_message: Some("onRun driver ended without reporting an exit".into()),
        stdout: String::new(),
    }
}

/// End `m`'s Session, if one is live, awaiting (and thereby cutting short,
/// through its stop token) any background start or relaunch first, and
/// return the Service to idle. Returns the reason when the background task
/// had already decided FAILED: that verdict stands (the failure was observed
/// while the scope had work) and the Service is left FAILED.
async fn stop_managed(m: &mut Managed, shared: &Shared) -> Result<Option<String>, RunError> {
    // A stopped Service's dependents are stopped with it (or already were).
    m.pending_replaced = false;
    m.deferred_failure = false;
    let failed = end_session_of(m, shared).await?;
    m.active = false;
    m.pending_new_session = false;
    m.stop = shared.config.cancel_token.child_token();
    Ok(failed)
}

/// End `m`'s live Service Session, if it has one, and leave it `Idle`, or
/// `Failed` when its background task had decided FAILED (returned as the
/// reason; `start_or_recover` ended that Session itself). A `Busy` entry's
/// task is awaited first, which its stop token, canceled by the caller's
/// decision, cuts short: the one place a `Managed` state is replaced while a
/// Session may be live, so no JoinHandle is dropped and no Session is left
/// without its end (`end_instance`, which runs `onExit`). `m.pending_relaunches`
/// takes the ended instance's count.
async fn end_session_of(m: &mut Managed, shared: &Shared) -> Result<Option<String>, RunError> {
    match std::mem::replace(&mut m.state, State::Idle) {
        State::Busy(handle) => {
            let id = handle.id();
            let joined = handle.await;
            shared.forget_background(id);
            let (mut inst, outcome) =
                joined.map_err(|e| format!("{}: background task failed: {e}", m.key))?;
            match outcome {
                Outcome::Failed(reason) => {
                    m.state = State::Failed;
                    Ok(Some(reason))
                }
                Outcome::Ready { .. }
                | Outcome::Stopped
                | Outcome::Regate { .. }
                | Outcome::Held { .. } => {
                    m.pending_relaunches = inst.relaunches;
                    record_end(m, shared);
                    end_instance(&mut inst, shared).await;
                    Ok(None)
                }
            }
        }
        State::Ready(mut inst) | State::Stopping(mut inst) => {
            m.pending_relaunches = inst.relaunches;
            record_end(m, shared);
            end_instance(&mut inst, shared).await;
            Ok(None)
        }
        State::Idle | State::Failed => Ok(None),
    }
}

/// Record, for the unit tests, that `m`'s Session is being ended
/// (`Shared::ended`); nothing outside them.
fn record_end(m: &Managed, shared: &Shared) {
    #[cfg(test)]
    shared
        .ended
        .lock()
        .expect("ended lock")
        .push(m.key.name.clone());
    #[cfg(not(test))]
    let _ = (m, shared);
}

/// The scheduler has decided to end `inst`'s Service Session, if one is
/// live ([`ServiceSession::decide_end`]): nothing observed in it from now on
/// is a failure of the Service, and its runtime cancels `onRun` no more.
fn decide_end_of(inst: &Instance) {
    if let Some(session) = inst.session.as_ref() {
        session.decide_end();
    }
}

/// Constraint 7: end the Service Session, if one is live. A teardown
/// error is logged and recorded in `shared` (`Shared::teardown_errors`),
/// for the run to fail with.
async fn end_instance(inst: &mut Instance, shared: &Shared) {
    #[cfg(test)]
    {
        inst.scripted = None;
    }
    let Some(mut session) = inst.session.take() else {
        return;
    };
    log_banner(&format!(
        "Stopping Service: {}{}",
        inst.service.name,
        origin_suffix(&inst.service.document)
    ));
    let working_dir = session.session().working_directory().to_path_buf();
    if let Err(e) = session.end().await {
        let error = format!("{} teardown reported an error: {e}", inst.label);
        eprintln!("ERROR: {error}");
        shared
            .teardown_errors
            .lock()
            .expect("teardown_errors lock")
            .push(error);
    }
    let mut msg = format!("{} stopped", inst.label);
    if inst.retain_working_dir {
        msg.push_str(&format!(
            "; working directory preserved at: {}",
            working_dir.display()
        ));
    }
    log_line(msg);
}

/// The Session configuration of `service`'s Service Session. Its profile is
/// that of the Service's own document: an external Service's actions,
/// `variables`, `let` bindings and embedded files are evaluated under its
/// Environment Template's extensions, a Job
/// Template Service's under the Job Template's. Its `log_tag` — `Service
/// <name>`, plus `(from <document>)` for an external Service — prefixes
/// every line the Session logs (`[Service Files] …`), so a Service's output
/// stays attributable once it interleaves with Task output in the single
/// run log, and its section banners (`Entering Environment: …`, `Service
/// onEnter: …`) appear as single tagged lines.
fn session_config(service: &Service, shared: &Shared, n: u32) -> SessionConfig {
    SessionConfig {
        session_id: format!("cli-{}-svc-{}-{n}", std::process::id(), service.name),
        job_parameter_values: shared.config.job_parameter_values.clone(),
        path_mapping_rules: shared.config.path_mapping_rules.clone(),
        retain_working_dir: shared.config.retain_working_dir,
        callback: None,
        os_env_vars: None,
        session_root_directory: None,
        user: None,
        profile: Some(shared.config.profile_for(&service.document).clone()),
        // Canceled only by a second interruption (the rule in
        // specs/cli/run.md "Stopping"): until then every action, the
        // teardown's included, runs as constraint 7 says.
        cancel_token: Some(shared.config.teardown_cancel_token.clone()),
        sticky_bit_policy: Default::default(),
        debug_collect_stdout: false,
        echo_openjd_directives: true,
        log_tag: Some(format!(
            "Service {}{}",
            service.name,
            origin_suffix(&service.document)
        )),
        limits: shared.config.limits,
    }
}

/// `Job Environment(s): A, B` or `no Job Environment`: which of the Job's
/// Environments a Service Session enters (Template Schemas §4 item 8), for
/// the run log.
fn describe_entered_environments(environments: &[Environment]) -> String {
    if environments.is_empty() {
        return "no Job Environment".to_string();
    }
    let names: Vec<&str> = environments.iter().map(|e| e.name.as_str()).collect();
    format!("Job Environment(s): {}", names.join(", "))
}

/// The Environments `inst`'s Session enters, each with the `Service.*`
/// symbols of the READY Services it lists layered onto its symbol table, as
/// a Task Session enters them: an Environment's format strings may reference
/// the Services it lists (Template Schemas §9 scope list item 4), and the
/// Service waited for them to be READY before starting.
fn environments_with_endpoints(inst: &Instance) -> Result<Vec<Environment>, String> {
    inst.environments
        .iter()
        .enumerate()
        .map(|(i, env)| {
            let endpoints = inst
                .environment_endpoints
                .get(i)
                .map_or(&[][..], Vec::as_slice);
            if endpoints.is_empty() {
                return Ok(env.clone());
            }
            let table = build_service_symbol_table(endpoints, None)
                .map_err(|e| format!("Failed to build the Service.* symbol table: {e}"))?;
            let mut entries = env
                .resolved_symtab
                .as_value()
                .as_array()
                .cloned()
                .unwrap_or_default();
            entries.extend(
                SerializedSymbolTable::from_symtab(&table)
                    .as_value()
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
            let mut env = env.clone();
            env.resolved_symtab =
                SerializedSymbolTable::from_value(serde_json::Value::Array(entries));
            Ok(env)
        })
        .collect()
}

/// Lifecycle constraint 2, for a relaunch `start_or_recover` has decided:
/// when [`Shared::hold_instance`] holds the Service, log why (`used` names
/// the relaunches it has used), end its Service Session, and return the
/// Step it waits for, for an `Outcome::Held`; `None` when the relaunch may
/// begin.
async fn hold_relaunch(inst: &mut Instance, shared: &Arc<Shared>, used: &str) -> Option<String> {
    let hold = shared.hold_instance(inst)?;
    log_line(format!(
        "{} {} is not relaunched until Step '{}' has completed again: {} ({used}); it starts \
         again in a new Service Session then",
        inst.label,
        inst.scope_label,
        hold.step,
        hold.reason(),
    ));
    end_instance(inst, shared).await;
    Some(hold.step)
}

/// Start the Service (when `first` is `None`) or apply the restart decision
/// to `first` and relaunch, until it is READY, FAILED, held, or the Service
/// is stopping. Runs in a background task so Services start concurrently and
/// a `KEEP` relaunch proceeds while Tasks continue. Every relaunch, after
/// `first` or after a launch that failed, is first checked against lifecycle
/// constraint 2 ([`Shared::hold_instance`]), and a held one returns
/// `Outcome::Held`; a first start was checked by
/// [`ServiceManager::start_pending`], which spawned it.
async fn start_or_recover(
    mut inst: Instance,
    first: Option<FailureKind>,
    shared: Arc<Shared>,
    stop: CancellationToken,
) -> (Instance, Outcome) {
    let mut kind = first;
    let mut replaced = false;
    loop {
        if stop.is_cancelled() {
            return (inst, Outcome::Stopped);
        }
        if let Some(k) = kind.take() {
            // Step 2: an UNHEALTHY instance's onRun was canceled by the
            // runtime; its exit is awaited — and logged — before the
            // restart decision, so the log shows the old instance gone
            // before the relaunch or FAILED line (constraint 5).
            if let Some(session) = inst.session.as_mut() {
                if session.state() == ServiceSessionState::Running {
                    let launch = session.launch_count();
                    if let Ok(exit) = session.wait_exit().await {
                        log_run_exit(&inst.label, launch, &exit);
                    }
                }
            }
            if !k.uses_a_restart() {
                // RFC 0014 (§4.6 item 11): no further failure of the Service
                // and no restart, but the Service Session ends and the
                // relaunch decided for the failed instance begins a new one.
                // Lifecycle constraint 2 holds this relaunch as any other.
                let used = format!(
                    "{} of {} relaunch(es) used",
                    inst.relaunches, inst.service.restart_policy.max_restarts
                );
                if let Some(step) = hold_relaunch(&mut inst, &shared, &used).await {
                    return (inst, Outcome::Held { step });
                }
                replaced = true;
                log_line(format!(
                    "Relaunching {} in a new Service Session ({used}): {}",
                    inst.label,
                    k.describe()
                ));
                let relaunches = inst.relaunches;
                end_instance(&mut inst, &shared).await;
                if inst.has_service_dependencies {
                    return (inst, Outcome::Regate { relaunches });
                }
            } else {
                // How Jobs Are Run "Service failure and restart" step 3/4.
                let max_restarts = inst.service.restart_policy.max_restarts;
                if inst.relaunches >= max_restarts {
                    let reason = format!(
                        "{}; {} of {} relaunch(es) used (restartPolicy.maxRestarts)",
                        k.describe(),
                        inst.relaunches,
                        max_restarts
                    );
                    log_line(format!(
                        "{} {} is FAILED: {reason}",
                        inst.label, inst.scope_label
                    ));
                    end_instance(&mut inst, &shared).await;
                    return (inst, Outcome::Failed(reason));
                }
                // The failure uses this attempt whether or not the relaunch
                // begins: a stop during the backoff, like a hold below, leaves it
                // used.
                inst.relaunches += 1;
                // The relaunch backoff (invariant B, specs/sessions/service-session.md):
                // a wait in which nothing is decided, ended at once by the stop
                // token, so a Service whose `onRun` fails at once does not relaunch
                // in a tight loop.
                let backoff = relaunch_backoff(inst.relaunches);
                if !backoff.is_zero() {
                    log_line(format!(
                        "Waiting {:.3} s before relaunching {} (relaunch {} of {})",
                        backoff.as_secs_f64(),
                        inst.label,
                        inst.relaunches,
                        max_restarts
                    ));
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => return (inst, Outcome::Stopped),
                        _ = tokio::time::sleep(backoff) => {}
                    }
                }
                // Lifecycle constraint 2, for a relaunch: one not begun while a
                // Step the Service lists is being returned has still used this
                // attempt (the failure counts), and the Service starts again in
                // a new Service Session once the Step has completed again.
                let used = format!("relaunch {} of {max_restarts} used", inst.relaunches);
                if let Some(step) = hold_relaunch(&mut inst, &shared, &used).await {
                    return (inst, Outcome::Held { step });
                }
                if k.requires_new_session() {
                    replaced = true;
                    log_line(format!(
                        "Relaunching {} in a new Service Session (relaunch {} of {}): {}",
                        inst.label,
                        inst.relaunches,
                        max_restarts,
                        k.describe()
                    ));
                    let relaunches = inst.relaunches;
                    end_instance(&mut inst, &shared).await;
                    // A Service that lists other Services must start only after
                    // they are READY (constraint 2) and with their current
                    // endpoints. This background task cannot see their state, so
                    // hand the new Session back to the gate: it restarts the
                    // Service from idle once its dependencies are READY,
                    // re-seeding `in_scope`. (A Service with no dependencies has
                    // nothing to wait for and relaunches here at once.)
                    if inst.has_service_dependencies {
                        return (inst, Outcome::Regate { relaunches });
                    }
                } else {
                    log_line(format!(
                        "Relaunching {} onRun in its Service Session (relaunch {} of {}): {}",
                        inst.label,
                        inst.relaunches,
                        max_restarts,
                        k.describe()
                    ));
                }
            }
        }

        match launch_until_ready(&mut inst, &shared, &stop).await {
            Ok(Launch::Ready) => return (inst, Outcome::Ready { replaced }),
            Ok(Launch::Stopped) => return (inst, Outcome::Stopped),
            Ok(Launch::Regate) => {
                // Started again from idle by the gate, in a new Service
                // Session, once every Service of its dependency set is
                // READY; no attempt is used.
                let relaunches = inst.relaunches;
                end_instance(&mut inst, &shared).await;
                return (inst, Outcome::Regate { relaunches });
            }
            Err(k) => {
                if stop.is_cancelled() {
                    return (inst, Outcome::Stopped);
                }
                log_line(format!(
                    "{} {} is UNREADY: {} ({})",
                    inst.label,
                    inst.scope_label,
                    k.describe(),
                    describe_policy(inst.service.restart_policy.completed_tasks)
                ));
                kind = Some(k);
            }
        }
    }
}

/// The first relaunch that waits before it begins
/// ([`relaunch_backoff`]).
const RELAUNCH_BACKOFF_FIRST: std::time::Duration = std::time::Duration::from_millis(250);
/// The longest wait before a relaunch ([`relaunch_backoff`]).
const RELAUNCH_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// How long `openjd run` waits before the Service's relaunch number
/// `relaunch` (1 for the first): none before the first, then 250 ms,
/// doubling with each later relaunch, at most 30 s. RFC 0009 leaves the
/// delay between relaunches to the scheduler; this bounds how fast a
/// `maxRestarts` that input sets can make the runner relaunch.
fn relaunch_backoff(relaunch: u64) -> std::time::Duration {
    if relaunch <= 1 {
        return std::time::Duration::ZERO;
    }
    // 250 ms × 2^(relaunch − 2); 2^7 × 250 ms is past the cap already.
    let doublings = u32::try_from(relaunch - 2).unwrap_or(u32::MAX).min(7);
    RELAUNCH_BACKOFF_FIRST
        .saturating_mul(1 << doublings)
        .min(RELAUNCH_BACKOFF_CAP)
}

/// How [`launch_until_ready`] ended without a failure to decide on.
enum Launch {
    /// The instance is READY.
    Ready,
    /// The Service is stopping.
    Stopped,
    /// The Session's [`action_check`] refused an Action (an Environment's
    /// enter, `onEnter` or `onRun`) because a Service of the Session's
    /// dependency set was not READY, or was READY in another Service Session
    /// than the one whose endpoints the Session holds; the gate starts the
    /// Service again in a new Service Session.
    Regate,
}

/// Open a Service Session if none is live (allocate endpoints, enter), then
/// launch `onRun` and wait for the readiness verdict ([`Launch`]). `Err`:
/// the failure to decide on.
async fn launch_until_ready(
    inst: &mut Instance,
    shared: &Arc<Shared>,
    stop: &CancellationToken,
) -> Result<Launch, FailureKind> {
    #[cfg(test)]
    if let Some(result) = rerun_agreement::scripted_launch(inst, shared) {
        return result;
    }
    inst.action_refused.store(false, Ordering::SeqCst);
    if inst.session.is_none() {
        let endpoints = shared
            .ports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .allocate(&inst.service)
            .map_err(FailureKind::Start)?;
        log_banner(&format!(
            "Starting Service: {}{}{}",
            inst.service.name,
            origin_suffix(&inst.service.document),
            placement_suffix(inst.service.placement)
        ));
        log_line(format!(
            "{} {} endpoints: {}",
            inst.label,
            inst.scope_label,
            describe_endpoints(&endpoints)
        ));
        if let Some(note) = &inst.loopback_under_wrapper {
            log_line(format!("{} {}: {note}", inst.label, inst.scope_label));
        }
        log_line(format!(
            "{} Session enters {}",
            inst.label,
            describe_entered_environments(&inst.environments)
        ));
        inst.endpoints = Some(endpoints.clone());
        let environments = environments_with_endpoints(inst).map_err(FailureKind::Start)?;
        let n = shared.session_counter.fetch_add(1, Ordering::SeqCst);
        inst.session_number = Some(n);
        let mut session = ServiceSession::with_config(ServiceSessionConfig {
            session: session_config(&inst.service, shared, n),
            service: inst.service.clone(),
            environments,
            environment_profiles: inst.environment_profiles.clone(),
            environment_parameters: inst.environment_parameters.clone(),
            endpoints,
            in_scope_endpoints: inst.in_scope.clone(),
            // The Service's stop token is canceled exactly when the manager
            // has decided to stop the Service (its scope completed, it is
            // stopped to start again, or the run is stopping), so its
            // cancel decides the end of this Service Session wherever the
            // Session is held then: READY in the manager, or in a start or
            // relaunch in the background.
            decide_end_on: Some(stop.clone()),
            action_check: action_check(inst, shared, inst.action_refused.clone()),
        })
        .map(|s| s.with_host_ports(shared.config.host_ports.clone()))
        .map_err(|e| FailureKind::Start(e.to_string()))?;
        log_line(format!(
            "{} working directory: {}",
            inst.label,
            session.session().working_directory().display()
        ));
        // Interruption while an Environment's onEnter or the Service's
        // onEnter runs: cancel it with its own cancelation method and let
        // enter() report the (start) failure; the stop token then ends
        // the attempt without consuming a relaunch.
        let cancel = session.cancel_handle();
        let entered = {
            let enter = session.enter();
            tokio::pin!(enter);
            tokio::select! {
                r = &mut enter => r,
                _ = stop.cancelled() => {
                    cancel.cancel(None, false);
                    enter.await
                }
            }
        };
        inst.session = Some(session);
        if entered.is_err() && inst.action_refused.load(Ordering::SeqCst) {
            // A Service an Action of this Session depends on failed while
            // the Session began an earlier one: not a failure of this
            // Service. Back to the gate, which starts it again once that
            // Service is READY (lifecycle constraint 2, invariant W).
            if let Err(e) = &entered {
                log_line(format!("{} {}: {e}", inst.label, inst.scope_label));
            }
            return Ok(Launch::Regate);
        }
        entered.map_err(|e| FailureKind::Start(e.to_string()))?;
    }
    let label = inst.label.clone();
    let refused = inst.action_refused.clone();
    let session = inst
        .session
        .as_mut()
        .expect("a Service Session is live at this point");
    if session.state() == ServiceSessionState::Running {
        // The exit was observed on the watch channel — or, for an UNHEALTHY
        // instance, is on its way: the Session canceled onRun and the
        // restart decision waits for it (How Jobs Are Run "Service failure
        // and restart" step 2, constraint 5). The Session moves to EXITED
        // (and reclaims its driver) when the exit is awaited here.
        let launch = session.launch_count();
        if let Ok(exit) = session.wait_exit().await {
            log_run_exit(&label, launch, &exit);
        }
    }
    if stop.is_cancelled() {
        return Ok(Launch::Stopped);
    }
    // A relaunch in this Service Session follows a failed instance: a
    // daemon that fails before it is launched is no further failure of the
    // Service (RFC 0014, Template Schemas §4.6 item 11). In a new Service
    // Session it is a start failure.
    let relaunch = session.launch_count() > 0;
    if let Err(e) = session.launch().await {
        if refused.load(Ordering::SeqCst) {
            // A Service of the Session's dependency set is not READY, or is
            // READY in a new Service Session whose endpoints this Session
            // does not hold: onRun is not launched against it (lifecycle
            // constraint 2; step 8). The Service starts again in a new
            // Service Session once it is READY, using none of its attempts;
            // its dependents are restarted then (step 8, `Outcome::Regate`).
            log_line(format!("{} {}: {e}", inst.label, inst.scope_label));
            return Ok(Launch::Regate);
        }
        return Err(match e {
            openjd_sessions::SessionError::EnvironmentDaemonFailed {
                environment,
                reason,
            } if relaunch => FailureKind::DaemonFailedAfterFailure(describe_daemon_failure(
                &environment,
                &reason,
            )),
            e => FailureKind::Start(format!("could not launch onRun: {e}")),
        });
    }
    log_line(format!(
        "{} onRun launched (launch {} in this Session); health check: {}",
        inst.label,
        session.launch_count(),
        describe_health_check(&inst.service.health_check)
    ));
    let health = tokio::select! {
        r = session.wait_ready() => r,
        _ = stop.cancelled() => return Ok(Launch::Stopped),
    };
    match health {
        Ok(ServiceHealth::Ready { message, .. }) => {
            let suffix = message.map(|m| format!(": {m}")).unwrap_or_default();
            log_line(format!("{} is READY{suffix}", inst.label));
            Ok(Launch::Ready)
        }
        Ok(ServiceHealth::TimedOut) => {
            // How Jobs Are Run "Service failure and restart" step 2: cancel
            // onRun and wait for it to exit before deciding.
            let launch = session.launch_count();
            session.cancel_run(None);
            if let Ok(exit) = session.wait_exit().await {
                log_run_exit(&label, launch, &exit);
            }
            Err(FailureKind::ReadyTimedOut)
        }
        Ok(ServiceHealth::Unhealthy(u)) => {
            // READY and UNHEALTHY before this task observed either: the
            // Session has canceled onRun; wait for it (step 2).
            log_line(format!(
                "{} {} is UNHEALTHY: {u}",
                inst.label, inst.scope_label
            ));
            let launch = session.launch_count();
            if let Ok(exit) = session.wait_exit().await {
                log_run_exit(&label, launch, &exit);
            }
            Err(FailureKind::Unhealthy(u))
        }
        Ok(ServiceHealth::Failed { message }) => {
            // onRun said so itself, before READY: the Session has canceled
            // it; wait for the exit (step 2). Not a suspected port conflict,
            // so the relaunch stays in the Session.
            let launch = session.launch_count();
            if let Ok(exit) = session.wait_exit().await {
                log_run_exit(&label, launch, &exit);
            }
            Err(FailureKind::Reported(message))
        }
        Ok(ServiceHealth::DaemonFailed {
            environment,
            reason,
        }) => {
            // RFC 0014 (§4.6 item 11): a daemon of the Service Session failed
            // after onRun was launched: the Session has canceled onRun; wait
            // for the exit, then relaunch in a new Service Session.
            let launch = session.launch_count();
            if let Ok(exit) = session.wait_exit().await {
                log_run_exit(&label, launch, &exit);
            }
            Err(FailureKind::DaemonFailed(describe_daemon_failure(
                &environment,
                &reason,
            )))
        }
        Ok(ServiceHealth::ExitedBeforeReady | ServiceHealth::Pending) => {
            let exit = session
                .wait_exit()
                .await
                .unwrap_or_else(|_| driver_lost_exit());
            if exit.canceled {
                Ok(Launch::Stopped)
            } else {
                // A reported failure never reaches this arm: `Failed` is
                // published before the exit and is terminal, so `wait_ready`
                // returned it above.
                Err(FailureKind::ExitedBeforeReady(Box::new(exit)))
            }
        }
        Err(e) => Err(FailureKind::Start(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// None before the first relaunch, then 250 ms doubling, at most 30 s,
    /// for every relaunch number a `maxRestarts` can reach.
    #[test]
    fn relaunch_backoff_doubles_up_to_its_cap() {
        let ms = |n| relaunch_backoff(n).as_millis();
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9].map(ms),
            [0, 0, 250, 500, 1000, 2000, 4000, 8000, 16000, 30000]
        );
        for n in [10, 64, 65, u64::from(u32::MAX) + 3, u64::MAX] {
            assert_eq!(ms(n), 30000, "{n}");
        }
    }

    /// A Job Template Service named `name` that lists the Services `lists`.
    fn listing(name: &str, lists: &[&str]) -> serde_json::Value {
        let deps: Vec<_> = lists
            .iter()
            .map(|l| serde_json::json!({"service": l}))
            .collect();
        let mut svc = serde_json::json!({
            "name": name,
            "ports": [{"name": "main"}],
            "healthCheck": {"type": "STDOUT"},
            "script": {"actions": {"onRun": {"command": "run"}}}
        });
        if !deps.is_empty() {
            svc["dependencies"] = serde_json::Value::Array(deps);
        }
        svc
    }

    /// A Job of the Services `services` and one Step, A, that lists `step_lists`.
    fn job_of(services: Vec<serde_json::Value>, step_lists: &str) -> serde_json::Value {
        serde_json::json!({
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
            "name": "J",
            "services": services,
            "steps": [{
                "name": "A",
                "dependencies": [{"service": step_lists}],
                "script": {"actions": {"onRun": {"command": "run"}}}
            }]
        })
    }

    fn index_of(manager: &ServiceManager, name: &str) -> usize {
        manager
            .services
            .iter()
            .position(|m| m.key.name == name)
            .unwrap()
    }

    pub(super) fn ended(manager: &ServiceManager) -> Vec<String> {
        manager.shared.ended.lock().unwrap().clone()
    }

    /// Lifecycle constraint 4 (specs/cli/run.md invariant O) at the gate: M
    /// relaunches in a new Service Session, T (READY) lists M, and S, whose
    /// start the gate awaits, lists T. The run is interrupted while the gate
    /// waits for S, so `await_busy` holds S as `Stopping`, and
    /// `restart_dependents`, which stops T because M began a new Session,
    /// ends S's live Session first, and does not start S again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_service_cut_short_at_the_gate_is_ended_before_a_service_it_lists() {
        let mut manager = manager_for(job_of(
            vec![
                listing("M", &[]),
                listing("T", &["M"]),
                listing("S", &["T"]),
            ],
            "S",
        ));
        let (m, t, s) = (
            index_of(&manager, "M"),
            index_of(&manager, "T"),
            index_of(&manager, "S"),
        );
        for svc in &mut manager.services {
            svc.active = true;
        }
        let inst = manager.services[t].new_instance(false);
        manager.services[t].state = State::Ready(Box::new(inst));
        let inst = manager.services[m].new_instance(false);
        manager.services[m].state = State::Busy(
            manager
                .shared
                .spawn_background(async move { (inst, Outcome::Ready { replaced: true }) }),
        );
        let inst = manager.services[s].new_instance(false);
        let stop = manager.services[s].stop.clone();
        manager.services[s].state = State::Busy(manager.shared.spawn_background(async move {
            stop.cancelled().await;
            (inst, Outcome::Stopped)
        }));
        // Interrupt once the gate is waiting.
        let cancel = manager.shared.config.cancel_token.clone();
        tokio::spawn(async move {
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            cancel.cancel();
        });
        manager.gate(&[]).await.unwrap();
        assert_eq!(ended(&manager), ["S", "T"]);
        assert!(matches!(manager.services[s].state, State::Idle));
        assert!(!manager.services[s].active);
        assert!(manager.services[s].restart_after.is_none());
        assert!(matches!(manager.services[t].state, State::Idle));
        assert!(matches!(manager.services[m].state, State::Ready(_)));
    }

    /// A `Stopping` Service whose `completedTasks` reads as `RERUN` adds
    /// nothing to the plan in `restart_dependents`: its end is decided, so
    /// it runs its scope no more. X (cut short, `Stopping`) lists M, which
    /// begins a new Service Session; L (READY) lists Step A, the scope of X.
    /// The gate ends X, before M, and leaves L to `stop_all`.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stopping_service_adds_nothing_to_the_rerun_plan() {
        let mut l = listing("L", &[]);
        l["dependencies"] = serde_json::json!([{"dependsOn": "A"}]);
        let template = serde_json::json!({
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
            "name": "J",
            "services": [listing("M", &[]), listing("X", &["M"]), l],
            "steps": [
                {
                    "name": "A",
                    "dependencies": [{"service": "X"}],
                    "script": {"actions": {"onRun": {"command": "run"}}}
                },
                {
                    "name": "B",
                    "dependencies": [{"service": "L"}, {"dependsOn": "A"}],
                    "script": {"actions": {"onRun": {"command": "run"}}}
                }
            ]
        });
        let mut manager = manager_for(template);
        let (m, x, l) = (
            index_of(&manager, "M"),
            index_of(&manager, "X"),
            index_of(&manager, "L"),
        );
        assert_eq!(manager.services[x].policy, None, "reads as RERUN");
        // The run's Steps, so a requeue of X's scope would return A, and B,
        // which lists A.
        manager.set_rerun_graph(vec![step_node("A", &[]), step_node("B", &["A"])]);
        for svc in &mut manager.services {
            svc.active = true;
        }
        let inst = manager.services[l].new_instance(false);
        manager.services[l].state = State::Ready(Box::new(inst));
        let inst = manager.services[m].new_instance(false);
        manager.services[m].state = State::Busy(
            manager
                .shared
                .spawn_background(async move { (inst, Outcome::Ready { replaced: true }) }),
        );
        let inst = manager.services[x].new_instance(false);
        let stop = manager.services[x].stop.clone();
        manager.services[x].state = State::Busy(manager.shared.spawn_background(async move {
            stop.cancelled().await;
            (inst, Outcome::Stopped)
        }));
        let cancel = manager.shared.config.cancel_token.clone();
        tokio::spawn(async move {
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            cancel.cancel();
        });
        manager.gate(&[]).await.unwrap();
        assert_eq!(ended(&manager), ["X"]);
        assert!(matches!(manager.services[l].state, State::Ready(_)));
        assert!(!manager.rerun_is_pending());
    }

    /// How Jobs Are Run "Service failure and restart" step 8 with lifecycle
    /// constraint 4: M and L began new Service Sessions in the same gate
    /// pass, X lists M, and L lists X. X holds M's old endpoints, so it is
    /// stopped; L holds X's, which X's restart replaces, so L is stopped
    /// too, and first, though it began a new Session itself.
    #[tokio::test]
    async fn a_replaced_service_that_lists_a_stale_one_is_stopped_first() {
        let mut manager = manager_for(job_of(
            vec![
                listing("M", &[]),
                listing("X", &["M"]),
                listing("L", &["X"]),
            ],
            "L",
        ));
        let keys: Vec<ServiceKey> = ["M", "L"]
            .iter()
            .map(|n| manager.services[index_of(&manager, n)].key.clone())
            .collect();
        for svc in &mut manager.services {
            svc.active = true;
            let inst = svc.new_instance(false);
            svc.state = State::Ready(Box::new(inst));
        }
        let mut outcome = GateOutcome::default();
        manager.restart_dependents(&keys, &mut outcome).await;
        assert_eq!(ended(&manager), ["L", "X"]);
    }

    /// A Service that lists one that did not begin a new Service Session is
    /// not stale for that, whatever the Session numbers say: with nothing
    /// replaced, no Service is, though L's instance records no Session of M.
    #[tokio::test]
    async fn a_lister_of_a_service_not_replaced_is_not_stale() {
        let mut manager = manager_for(job_of(vec![listing("M", &[]), listing("L", &["M"])], "L"));
        for svc in &mut manager.services {
            svc.active = true;
            let inst = svc.new_instance(false);
            svc.state = State::Ready(Box::new(inst));
        }
        let stale = manager.stale_dependents(&[]);
        assert!(stale.is_empty(), "{:?}", stale.keys().collect::<Vec<_>>());
    }

    /// `restart_dependents` over every kind of candidate crossed with every
    /// cause (lifecycle constraint 4 and How Jobs Are Run "Service failure
    /// and restart" step 8). M began a new Service Session; X lists M,
    /// so X is stale; candidate C lists M ("replaced dep"), X ("stale
    /// dep") or Z, which did not begin one. C is READY,
    /// `Busy`, `Stopping`, READY and itself in `replaced` holding an older
    /// or the current Session of M (`dependency_sessions`), or stopped when
    /// its scope completed (`scope_stopped`), which holds no endpoint. A
    /// stale C whose `completedTasks` reads as `RERUN` returns its scope,
    /// Step B, unless it is `Stopping`; B is checked where C
    /// does not list X, since X's scope then holds B too.
    #[tokio::test]
    async fn restart_dependents_handles_every_candidate_kind_and_cause() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Kind {
            Ready,
            Busy,
            Stopping,
            /// In `replaced`, started before M's new Session: it holds
            /// an older Session of M.
            Replaced,
            /// In `replaced`, started after M's new Session: it holds M's
            /// current one (`dependency_sessions`).
            ReplacedAfter,
            ScopeStopped,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Cause {
            ReplacedService,
            StaleDependent,
            /// C lists Z, which did not begin a new Session, and holds no
            /// Session number of it: not a cause.
            Unrelated,
        }
        use Cause::*;
        use Kind::*;
        for kind in [Ready, Busy, Stopping, Replaced, ReplacedAfter, ScopeStopped] {
            for cause in [ReplacedService, StaleDependent, Unrelated] {
                let c = match cause {
                    ReplacedService => listing("C", &["M"]),
                    StaleDependent => listing("C", &["X"]),
                    Unrelated => listing("C", &["Z"]),
                };
                let mut manager = manager_for(serde_json::json!({
                    "specificationVersion": "jobtemplate-2023-09",
                    "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
                    "name": "J",
                    "services": [listing("M", &[]), listing("X", &["M"]), listing("Z", &[]), c],
                    "steps": [
                        {
                            "name": "A",
                            "dependencies": [{"service": "X"}, {"service": "Z"}],
                            "script": {"actions": {"onRun": {"command": "run"}}}
                        },
                        {
                            "name": "B",
                            "dependencies": [{"service": "C"}],
                            "script": {"actions": {"onRun": {"command": "run"}}}
                        }
                    ]
                }));
                manager.set_rerun_graph(vec![step_node("A", &[]), step_node("B", &[])]);
                let ci = index_of(&manager, "C");
                for svc in &mut manager.services {
                    svc.active = true;
                    let inst = svc.new_instance(false);
                    svc.state = State::Ready(Box::new(inst));
                }
                let mi = index_of(&manager, "M");
                match kind {
                    Ready | Replaced => {}
                    ReplacedAfter => {
                        let m_key = manager.services[mi].key.clone();
                        if let State::Ready(inst) = &mut manager.services[mi].state {
                            inst.session_number = Some(7);
                        }
                        if let State::Ready(inst) = &mut manager.services[ci].state {
                            inst.dependency_sessions = [(m_key, 7)].into();
                        }
                    }
                    Busy => make_busy(&mut manager, ci),
                    Stopping => {
                        let inst = manager.services[ci].new_instance(false);
                        manager.services[ci].state = State::Stopping(Box::new(inst));
                        manager.services[ci].active = false;
                    }
                    ScopeStopped => {
                        manager.services[ci].state = State::Idle;
                        manager.services[ci].active = false;
                        manager.services[ci].scope_stopped = true;
                    }
                }
                let key = |n: &str| manager.services[index_of(&manager, n)].key.clone();
                let mut replaced = vec![key("M")];
                if matches!(kind, Replaced | ReplacedAfter) {
                    replaced.push(key("C"));
                }
                let mut outcome = GateOutcome::default();
                manager.restart_dependents(&replaced, &mut outcome).await;
                // A stopped one holds no endpoint; one that holds M's
                // current Session is not stale for listing M.
                let expect_stale = !matches!(
                    (kind, cause),
                    (_, Unrelated) | (ScopeStopped, _) | (ReplacedAfter, ReplacedService)
                );
                let case = format!("{kind:?} x {cause:?}");
                let ended = ended(&manager);
                assert!(ended.contains(&"X".to_string()), "{case}");
                assert_eq!(ended.contains(&"C".to_string()), expect_stale, "{case}");
                if expect_stale && cause == StaleDependent {
                    assert_eq!(ended, ["C", "X"], "{case}");
                }
                assert!(manager.rerun_returns("A"), "{case}");
                // B is in C's scope only, unless C lists X, whose scope
                // then holds B as well.
                if cause != StaleDependent {
                    assert_eq!(
                        manager.rerun_returns("B"),
                        expect_stale && kind != Stopping,
                        "{case}"
                    );
                }
                // The plan is published for the background relaunches.
                assert_eq!(
                    manager.shared.holds.lock().unwrap().returned,
                    manager.steps_being_returned(),
                    "{case}"
                );
                assert_eq!(
                    manager.services[ci].scope_stopped,
                    kind == ScopeStopped,
                    "{case}"
                );
            }
        }
    }

    /// Invariant P (specs/cli/run.md): the requeue returns the same Steps
    /// whatever the state of the Services that consumed them, and the state
    /// decides only what is done to each. A is relaunched under `RERUN` and
    /// its scope is Step S. K (`KEEP`) lists S, and C, which depends on K,
    /// has Step T as its scope, under every `completedTasks`; both are in
    /// every state a requeue can find.
    #[tokio::test]
    async fn the_requeue_returns_the_same_steps_whatever_the_services_states() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Kind {
            Ready,
            Busy,
            Stopping,
            ScopeStopped,
            /// Its relaunch was held (`Outcome::Held`).
            Held,
            /// Between a relaunch that exited before READY and its next
            /// start (`Outcome::Regate`).
            Regated,
            NotStarted,
        }
        use Kind::*;
        let kinds = [
            Ready,
            Busy,
            Stopping,
            ScopeStopped,
            Held,
            Regated,
            NotStarted,
        ];
        for policy in [Some("KEEP"), Some("RERUN"), None] {
            for k_kind in kinds {
                for c_kind in kinds {
                    let mut a = listing("A", &[]);
                    a["restartPolicy"] =
                        serde_json::json!({"maxRestarts": 1, "completedTasks": "RERUN"});
                    let mut k = listing("K", &[]);
                    k["dependencies"] = serde_json::json!([{"dependsOn": "S"}]);
                    k["restartPolicy"] =
                        serde_json::json!({"maxRestarts": 1, "completedTasks": "KEEP"});
                    let mut c = listing("C", &["K"]);
                    if let Some(policy) = policy {
                        c["restartPolicy"] =
                            serde_json::json!({"maxRestarts": 1, "completedTasks": policy});
                    }
                    let mut manager = manager_for(serde_json::json!({
                        "specificationVersion": "jobtemplate-2023-09",
                        "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
                        "name": "J",
                        "services": [c, k, a],
                        "steps": [
                            {
                                "name": "S",
                                "dependencies": [{"service": "A"}],
                                "script": {"actions": {"onRun": {"command": "run"}}}
                            },
                            {
                                "name": "T",
                                "dependencies": [{"service": "C"}],
                                "script": {"actions": {"onRun": {"command": "run"}}}
                            }
                        ]
                    }));
                    manager.set_rerun_graph(vec![step_node("S", &[]), step_node("T", &[])]);
                    let (ki, ci) = (index_of(&manager, "K"), index_of(&manager, "C"));
                    for (idx, kind) in [(ki, k_kind), (ci, c_kind)] {
                        let m = &mut manager.services[idx];
                        m.active = matches!(kind, Ready | Busy | Regated);
                        match kind {
                            Ready => m.state = State::Ready(Box::new(m.new_instance(false))),
                            Busy => make_busy(&mut manager, idx),
                            Stopping => m.state = State::Stopping(Box::new(m.new_instance(false))),
                            ScopeStopped => m.scope_stopped = true,
                            Held => m.held_for = Some("S".into()),
                            Regated => m.pending_new_session = true,
                            NotStarted => {}
                        }
                    }
                    manager.observe_rerun(&ServiceScope::steps(["S"]));
                    let (outcome, plan) = manager.apply_rerun_plan().await;
                    let case = format!("K {k_kind:?}, C {c_kind:?} under {policy:?}");
                    let expected: BTreeSet<String> = match policy {
                        Some("KEEP") => ["S".to_string()].into(),
                        _ => ["S".to_string(), "T".to_string()].into(),
                    };
                    assert_eq!(*plan.returned(), expected, "{case}");
                    assert!(!manager.rerun_is_pending(), "{case}");
                    let holds = manager.shared.holds.lock().unwrap();
                    assert!(holds.returned.is_empty(), "{case}");
                    drop(holds);
                    // C, which depends on K, is ended first.
                    let with_session = |kind| matches!(kind, Ready | Busy | Stopping);
                    let restarts = |kind| matches!(kind, Ready | Busy);
                    let names = |pred: &dyn Fn(Kind) -> bool| -> Vec<&str> {
                        [("C", c_kind), ("K", k_kind)]
                            .into_iter()
                            .filter(|(_, kind)| pred(*kind))
                            .map(|(n, _)| n)
                            .collect()
                    };
                    assert_eq!(ended(&manager), names(&with_session), "{case}");
                    let new_sessions: Vec<&str> = outcome
                        .new_sessions
                        .iter()
                        .map(|k| k.name.as_str())
                        .collect();
                    assert_eq!(new_sessions, names(&restarts), "{case}");
                    let k_held = matches!(k_kind, Ready | Busy | Regated | Held);
                    for (idx, kind) in [(ki, k_kind), (ci, c_kind)] {
                        let m = &manager.services[idx];
                        assert!(matches!(m.state, State::Idle), "{case}");
                        assert!(!m.scope_stopped, "{case}");
                        // An active Service waits for S: K lists it, and C
                        // depends on a K that waits.
                        let held = matches!(kind, Ready | Busy | Regated) && (idx == ki || k_held);
                        assert_eq!(
                            m.held_for.as_deref() == Some("S"),
                            held || kind == Held,
                            "{case}"
                        );
                        let step = StaleCause::Step("S".into());
                        let expected = match (idx == ki, kind) {
                            (true, Ready | Busy | ScopeStopped) => Some(step),
                            (false, Ready | Busy | ScopeStopped) => {
                                Some(StaleCause::Service(manager.services[ki].key.clone()))
                            }
                            _ => None,
                        };
                        assert_eq!(m.restart_after, expected, "{case}");
                    }
                }
            }
        }
    }

    /// A `RERUN` failure left to the next gate (`defer_failure`) is in the
    /// plan, and published, from the moment it is observed; a `KEEP` one
    /// returns nothing.
    #[tokio::test]
    async fn a_deferred_failure_is_in_the_plan_at_once() {
        for (policy, returns) in [("RERUN", true), ("KEEP", false)] {
            let mut x = listing("X", &[]);
            x["restartPolicy"] = serde_json::json!({"maxRestarts": 1, "completedTasks": policy});
            let mut manager = manager_for(job_of(vec![x], "X"));
            manager.set_rerun_graph(vec![step_node("A", &[])]);
            manager.defer_failure(&Detected {
                idx: 0,
                failure: InstanceFailure::Exit(driver_lost_exit()),
            });
            assert!(manager.services[0].deferred_failure);
            assert_eq!(manager.rerun_is_pending(), returns, "{policy}");
            assert_eq!(manager.rerun_returns("A"), returns, "{policy}");
            assert_eq!(
                manager.shared.holds.lock().unwrap().returned.contains("A"),
                returns,
                "{policy}"
            );
        }
    }

    /// The end of every Service that one requeue (step 7), or one gate pass
    /// (step 8), stops is decided before the first is stopped: C's is while
    /// L, stopped first, is ended.
    #[tokio::test]
    async fn every_end_is_decided_before_the_first_stop() {
        for at_requeue in [true, false] {
            let mut services = vec![listing("M", &[])];
            for name in ["C", "L"] {
                let mut s = listing(name, if at_requeue { &[] } else { &["M"] });
                if at_requeue {
                    s["dependencies"] = serde_json::json!([{"dependsOn": "S"}]);
                }
                services.push(s);
            }
            let run = serde_json::json!({"actions": {"onRun": {"command": "run"}}});
            let mut manager = manager_for(serde_json::json!({
                "specificationVersion": "jobtemplate-2023-09",
                "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
                "name": "J",
                "services": services,
                "steps": [
                    {"name": "S", "dependencies": [{"service": "M"}], "script": run},
                    {
                        "name": "T",
                        "dependencies": [{"service": "C"}, {"service": "L"}],
                        "script": run
                    }
                ]
            }));
            manager.set_rerun_graph(vec![step_node("S", &[]), step_node("T", &[])]);
            let (c, l) = (index_of(&manager, "C"), index_of(&manager, "L"));
            manager.services[c].state =
                State::Ready(Box::new(manager.services[c].new_instance(false)));
            let inst = manager.services[l].new_instance(false);
            let (stop, c_stop) = (
                manager.services[l].stop.clone(),
                manager.services[c].stop.clone(),
            );
            let c_was_decided = Arc::new(Mutex::new(None));
            let seen = c_was_decided.clone();
            manager.services[l].state = State::Busy(manager.shared.spawn_background(async move {
                stop.cancelled().await;
                *seen.lock().unwrap() = Some(c_stop.is_cancelled());
                (inst, Outcome::Stopped)
            }));
            if at_requeue {
                manager.observe_rerun(&ServiceScope::steps(["S"]));
                manager.apply_rerun_plan().await;
            } else {
                let m = manager.services[index_of(&manager, "M")].key.clone();
                let mut outcome = GateOutcome::default();
                manager.restart_dependents(&[m], &mut outcome).await;
            }
            assert_eq!(ended(&manager), ["L", "C"], "at_requeue {at_requeue}");
            assert_eq!(
                *c_was_decided.lock().unwrap(),
                Some(true),
                "at_requeue {at_requeue}"
            );
            // Each may start again: its next Session's end is not decided.
            for idx in [c, l] {
                assert!(!manager.services[idx].stop.is_cancelled());
            }
        }
    }

    /// A published hold lasts no longer than the Service is held, so a
    /// Service that depends on it is relaunched after a later failure. One a
    /// background relaunch recorded lasts while that relaunch is uncollected.
    #[tokio::test]
    async fn a_hold_is_published_only_while_its_service_is_held() {
        let mut k = listing("K", &[]);
        k["dependencies"] = serde_json::json!([{"dependsOn": "S"}]);
        let run = serde_json::json!({"actions": {"onRun": {"command": "run"}}});
        let mut manager = manager_for(serde_json::json!({
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
            "name": "J",
            "services": [k, listing("C", &["K"])],
            "steps": [
                {"name": "S", "script": run},
                {"name": "T", "dependencies": [{"service": "C"}], "script": run}
            ]
        }));
        let (ki, ci) = (index_of(&manager, "K"), index_of(&manager, "C"));
        let held = |manager: &ServiceManager| -> Vec<String> {
            let holds = manager.shared.holds.lock().unwrap();
            holds.held.keys().map(|key| key.name.clone()).collect()
        };
        manager.services[ki].held_for = Some("S".into());
        manager.publish_holds();
        assert_eq!(held(&manager), ["K"]);

        // C's relaunch is held in the background, since C depends on K.
        make_busy(&mut manager, ci);
        let c = manager.services[ci].new_instance(false);
        assert_eq!(manager.shared.hold_instance(&c).unwrap().step, "S");
        manager.services[ki].held_for = None;
        manager.publish_holds();
        assert_eq!(held(&manager), ["C"]);

        manager.services[ci].stop.cancel();
        manager.services[ci].state = State::Idle;
        manager.publish_holds();
        assert!(held(&manager).is_empty());
        assert_eq!(manager.shared.hold_instance(&c), None);
    }

    fn step_node(name: &str, listed: &[&str]) -> StepNode {
        StepNode {
            name: name.to_string(),
            listed_steps: listed.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Hold the Service `idx` as `Busy` with a start that ends only when it
    /// is stopped.
    fn make_busy(manager: &mut ServiceManager, idx: usize) {
        let inst = manager.services[idx].new_instance(false);
        let stop = manager.services[idx].stop.clone();
        manager.services[idx].state = State::Busy(manager.shared.spawn_background(async move {
            stop.cancelled().await;
            (inst, Outcome::Stopped)
        }));
    }

    /// A `Stopping` Service is in `stop_completed_scopes`'s set when its
    /// scope completes (`scope_completes`), so it is ended before X, the
    /// READY Service it lists whose scope completes with it.
    #[tokio::test]
    async fn a_stopping_service_is_ended_with_its_completed_scope_before_a_service_it_lists() {
        let mut manager = manager_for(job_of(vec![listing("X", &[]), listing("S", &["X"])], "S"));
        let (x, s) = (index_of(&manager, "X"), index_of(&manager, "S"));
        let inst = manager.services[x].new_instance(false);
        manager.services[x].state = State::Ready(Box::new(inst));
        manager.services[x].active = true;
        let inst = manager.services[s].new_instance(false);
        manager.services[s].state = State::Stopping(Box::new(inst));
        manager.services[s].active = false;
        let failures = manager
            .stop_completed_scopes(&BTreeSet::new())
            .await
            .unwrap();
        assert!(failures.is_empty());
        assert_eq!(ended(&manager), ["S", "X"]);
        assert!(matches!(manager.services[s].state, State::Idle));
        assert!(matches!(manager.services[x].state, State::Idle));
    }

    /// A manager with the one Service `X` of a minimal Job Template
    /// registered (scope: Step A), started by nothing.
    fn manager_with_one_service() -> ServiceManager {
        manager_for(serde_json::json!({
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
            "name": "J",
            "services": [{
                "name": "X",
                "ports": [{"name": "main"}],
                "healthCheck": {"type": "STDOUT"},
                "script": {"actions": {"onRun": {"command": "run"}}}
            }],
            "steps": [{
                "name": "A",
                "dependencies": [{"service": "X"}],
                "script": {"actions": {"onRun": {"command": "run"}}}
            }]
        }))
    }

    /// A manager with the Services of the Job of `template`, registered.
    fn manager_for(template: serde_json::Value) -> ServiceManager {
        let jt = openjd_model::decode_job_template(
            template,
            Some(&["SERVICE", "ENV_PARAMS", "EXPR"]),
            &openjd_model::CallerLimits::default(),
        )
        .unwrap();
        let job = openjd_model::create_job(
            &jt,
            &[],
            &JobParameterValues::new(),
            &jt.default_validation_context(),
        )
        .unwrap();
        let mut manager = empty_manager();
        manager.register(&job, &[], &[]);
        manager
    }

    /// A manager with nothing registered.
    pub(super) fn empty_manager() -> ServiceManager {
        ServiceManager::new(ServiceRunConfig {
            job_parameter_values: JobParameterValues::new(),
            path_mapping_rules: None,
            retain_working_dir: false,
            profile: ModelProfile::default(),
            attached_profiles: Vec::new(),
            requirement_bindings: Vec::new(),
            host_ports: openjd_sessions::HostPorts::new(),
            cancel_token: CancellationToken::new(),
            teardown_cancel_token: CancellationToken::new(),
            limits: Default::default(),
        })
    }

    /// The start gate and the action check share one dependency set
    /// (lifecycle constraint 2): for D, which lists nothing and whose
    /// Sessions enter J, which lists X, `start_pending`'s set
    /// (`depends_on_services`) and the set `action_check` checks
    /// (`Instance::depends_on`) are both {X}, and the check refuses every
    /// Action kind while X is not READY and allows each once it is.
    #[test]
    fn the_start_gate_and_the_action_check_share_one_dependency_set() {
        let template = serde_json::json!({
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
            "name": "J",
            "jobEnvironments": [{
                "name": "J",
                "dependencies": [{"service": "X"}],
                "script": {"actions": {"onEnter": {"command": "run"}}}
            }],
            "services": [
                {
                    "name": "X",
                    "dependencies": [{"environment": "J", "enableIf": false}],
                    "ports": [{"name": "main"}],
                    "healthCheck": {"type": "STDOUT"},
                    "script": {"actions": {"onRun": {"command": "run"}}}
                },
                {
                    "name": "D",
                    "ports": [{"name": "main"}],
                    "healthCheck": {"type": "STDOUT"},
                    "script": {"actions": {"onRun": {"command": "run"}}}
                }
            ],
            "steps": [{
                "name": "A",
                "dependencies": [{"service": "D"}],
                "script": {"actions": {"onRun": {"command": "run"}}}
            }]
        });
        let jt = openjd_model::decode_job_template(
            template,
            Some(&["SERVICE", "ENV_PARAMS", "EXPR"]),
            &openjd_model::CallerLimits::default(),
        )
        .unwrap();
        let job = openjd_model::create_job(
            &jt,
            &[],
            &JobParameterValues::new(),
            &jt.default_validation_context(),
        )
        .unwrap();
        let mut manager = ServiceManager::new(ServiceRunConfig {
            job_parameter_values: JobParameterValues::new(),
            path_mapping_rules: None,
            retain_working_dir: false,
            profile: ModelProfile::default(),
            attached_profiles: Vec::new(),
            requirement_bindings: Vec::new(),
            host_ports: openjd_sessions::HostPorts::new(),
            cancel_token: CancellationToken::new(),
            teardown_cancel_token: CancellationToken::new(),
            limits: Default::default(),
        });
        let documents = vec![Document::JobTemplate; 1];
        manager.register(&job, &documents, &[]);
        let d = manager.services.iter().find(|m| m.key.name == "D").unwrap();
        let x = ServiceKey::sibling(&Document::JobTemplate, "X");
        assert_eq!(d.depends_on_services, BTreeSet::from([x.clone()]));
        let inst = d.new_instance(false);
        assert_eq!(inst.depends_on, d.depends_on_services);
        let refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let check = action_check(&inst, &manager.shared, refused.clone()).unwrap();
        for action in [
            ServiceAction::Environment(0),
            ServiceAction::OnEnter,
            ServiceAction::OnRun,
        ] {
            assert!(check(action).is_err(), "{action:?}");
        }
        assert!(refused.load(Ordering::SeqCst));
        let (_exit_tx, exit) = tokio::sync::watch::channel(None);
        let (_health_tx, health) = tokio::sync::watch::channel(ServiceHealth::Ready {
            message: None,
            failed_probes: 0,
        });
        let (exited_tx, process_exited) = tokio::sync::watch::channel(false);
        manager.shared.ready.lock().unwrap().insert(
            x.clone(),
            DependencyWatch {
                label: "Service 'X'".into(),
                session: 0,
                exit,
                process_exited,
                health,
            },
        );
        for action in [
            ServiceAction::Environment(0),
            ServiceAction::OnEnter,
            ServiceAction::OnRun,
        ] {
            assert!(check(action).is_ok(), "{action:?}");
        }
        // Lifecycle constraint 10: once X's onRun process has exited, X is
        // not READY, though its exit is not yet published.
        exited_tx.send_replace(true);
        refused.store(false, Ordering::SeqCst);
        let e = check(ServiceAction::OnRun).unwrap_err();
        assert!(
            e.contains("Service 'X', which it depends on, has failed"),
            "{e}"
        );
        assert!(refused.load(Ordering::SeqCst));
        exited_tx.send_replace(false);
        // Step 8: a Session started against X's Service Session 0 refuses
        // once X is READY in Service Session 1; one started against 1, or
        // with no Session recorded for X, allows it.
        let started_against = |n: Option<u32>| {
            let mut inst = d.new_instance(false);
            inst.dependency_sessions = n.map(|n| (x.clone(), n)).into_iter().collect();
            action_check(&inst, &manager.shared, Arc::default()).unwrap()
        };
        let in_0 = started_against(Some(0));
        let in_1 = started_against(Some(1));
        let unrecorded = started_against(None);
        manager
            .shared
            .ready
            .lock()
            .unwrap()
            .get_mut(&x)
            .unwrap()
            .session = 1;
        let e = in_0(ServiceAction::OnRun).unwrap_err();
        assert_eq!(
            e,
            "Service 'X', which it depends on, began a new Service Session, so the endpoint \
             values this Service Session holds are no longer valid; it starts again in a new \
             Service Session once that Service is READY"
        );
        assert!(in_1(ServiceAction::OnRun).is_ok());
        assert!(unrecorded(ServiceAction::OnRun).is_ok());
        // A lost driver (its exit channel closed with no exit) is not READY.
        let (lost_tx, lost) = tokio::sync::watch::channel(None);
        drop(lost_tx);
        assert!(exit_lost(&lost));
        manager
            .shared
            .ready
            .lock()
            .unwrap()
            .get_mut(&x)
            .unwrap()
            .exit = lost;
        let e = in_1(ServiceAction::OnRun).unwrap_err();
        assert!(
            e.contains("Service 'X', which it depends on, has failed"),
            "{e}"
        );
        // A published exit stays readable once the driver has gone.
        let (done_tx, done) = tokio::sync::watch::channel(Some(driver_lost_exit()));
        drop(done_tx);
        assert!(!exit_lost(&done));
    }

    /// The gate's rule (`published_failure`, through `watched_failure`): a
    /// lost driver is an instance failure, as the in-Task watcher reports
    /// it; a READY instance with an open exit channel and no exit is not; a
    /// published exit stays the exit's after the driver has gone.
    #[test]
    fn a_lost_driver_is_an_instance_failure_at_the_gate() {
        let ready = ServiceHealth::Ready {
            message: None,
            failed_probes: 0,
        };
        let (_health_tx, health) = tokio::sync::watch::channel(ready);
        let (exit_tx, exit) = tokio::sync::watch::channel(None);
        assert!(watched_failure(&health, &exit).is_none());
        drop(exit_tx);
        match watched_failure(&health, &exit) {
            Some(InstanceFailure::Exit(e)) => assert_eq!(
                e.fail_message.as_deref(),
                Some("onRun driver ended without reporting an exit")
            ),
            _ => panic!("a lost driver is not an instance failure"),
        }
        let mut code_3 = driver_lost_exit();
        code_3.exit_code = Some(3);
        code_3.fail_message = None;
        let (done_tx, done) = tokio::sync::watch::channel(Some(code_3));
        drop(done_tx);
        match watched_failure(&health, &done) {
            Some(InstanceFailure::Exit(e)) => assert_eq!(e.exit_code, Some(3)),
            _ => panic!("a published exit is not the exit's"),
        }
    }

    /// The in-Task watcher can be woken by `settled` before the background
    /// task that signaled it has finished. A task whose future has returned
    /// (recorded in `settled_tasks`) is taken as finished, so its FAILED
    /// verdict is reported now rather than waiting for a second signal
    /// that never comes.
    #[tokio::test]
    async fn a_settled_background_task_not_yet_finished_is_promoted() {
        let mut manager = manager_with_one_service();
        let inst = manager.services[0].new_instance(false);
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let handle: Background = tokio::spawn(async move {
            let _ = wait.await;
            (inst, Outcome::Failed("injected".into()))
        });
        manager
            .shared
            .settled_tasks
            .lock()
            .unwrap()
            .insert(handle.id());
        assert!(!handle.is_finished());
        manager.services[0].state = State::Busy(handle);
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = release.send(());
        });
        assert_eq!(
            manager.promote_finished_relaunches().await,
            Some(ServiceScope::steps(["A"]))
        );
        assert!(manager.shared.settled_tasks.lock().unwrap().is_empty());
    }

    /// A background start or relaunch that is still running is neither
    /// settled nor finished: the re-scan leaves it `Busy` and returns at
    /// once, so the in-Task watcher goes on watching the READY Services
    /// instead of waiting for it.
    #[tokio::test]
    async fn a_running_background_task_is_left_busy() {
        use futures_util::FutureExt;
        let mut manager = manager_with_one_service();
        let inst = manager.services[0].new_instance(false);
        let (_release, wait) = tokio::sync::oneshot::channel::<()>();
        manager.services[0].state = State::Busy(tokio::spawn(async move {
            let _ = wait.await;
            (inst, Outcome::Failed("injected".into()))
        }));
        assert_eq!(
            manager.promote_finished_relaunches().now_or_never(),
            Some(None)
        );
        assert!(matches!(manager.services[0].state, State::Busy(_)));
        assert!(!manager.services[0].failed_noticed);
    }

    /// Lifecycle constraint 2 holds the relaunch decided for a daemon failure
    /// that uses no restart (RFC 0014, §4.6 item 11) as it holds any other:
    /// a Service that depends on a held Service is held and has used no
    /// relaunch. (The instance here has no Service Session to end; the
    /// restart branch's CLI hold tests cover `end_instance` on a hold.) The CLI cannot reach this branch
    /// with a hold in place on demand (it needs a daemon failure after an
    /// instance failure while a `RERUN` returns a Step), so the decision is
    /// driven here through `start_or_recover` itself.
    #[tokio::test]
    async fn a_daemon_failure_that_uses_no_restart_is_held_as_any_relaunch() {
        let manager = manager_with_one_service();
        let mut inst = manager.services[0].new_instance(false);
        let upstream = ServiceKey::sibling(&Document::JobTemplate, "Upstream");
        inst.depends_on.insert(upstream.clone());
        manager
            .shared
            .holds
            .lock()
            .unwrap()
            .held
            .insert(upstream, "B".into());
        let first =
            FailureKind::DaemonFailedAfterFailure(describe_daemon_failure("Helper", "it exited"));
        let (inst, outcome) = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            start_or_recover(
                inst,
                Some(first),
                manager.shared.clone(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("start_or_recover returns");
        assert!(
            matches!(&outcome, Outcome::Held { step } if step == "B"),
            "{}",
            match &outcome {
                Outcome::Failed(reason) => format!("FAILED: {reason}"),
                Outcome::Ready { .. } => "READY".into(),
                _ => "another outcome".into(),
            }
        );
        assert_eq!(inst.relaunches, 0);
        assert_eq!(
            manager.shared.holds.lock().unwrap().held.get(&inst.key),
            Some(&"B".to_string())
        );
    }

    /// A failure deferred to the next gate does not outlive its instance:
    /// stopping the Service (`stop_managed`), and beginning its recovery
    /// (`spawn_recovery`, through `begin_recovery`), clear the flag, so the
    /// next instance's failure is reported again.
    #[tokio::test]
    async fn a_deferred_failure_is_cleared_when_the_service_is_stopped_or_recovered() {
        let mut manager = manager_with_one_service();
        let inst = manager.services[0].new_instance(false);
        manager.services[0].state = State::Ready(Box::new(inst));
        manager.services[0].deferred_failure = true;
        let shared = manager.shared.clone();
        stop_managed(&mut manager.services[0], &shared)
            .await
            .unwrap();
        assert!(!manager.services[0].deferred_failure);
        assert!(matches!(manager.services[0].state, State::Idle));

        let inst = manager.services[0].new_instance(false);
        manager.services[0].state = State::Ready(Box::new(inst));
        manager.services[0].deferred_failure = true;
        manager.services[0].stop.cancel();
        manager.spawn_recovery(Detected {
            idx: 0,
            failure: InstanceFailure::Exit(driver_lost_exit()),
        });
        assert!(!manager.services[0].deferred_failure);
        assert!(matches!(manager.services[0].state, State::Busy(_)));
        if let State::Busy(handle) = std::mem::replace(&mut manager.services[0].state, State::Idle)
        {
            let _ = handle.await;
        }
    }

    /// `await_busy` restores `pending_replaced` when it returns the error of
    /// a background task that panicked, so no return path drops it; the
    /// stop that follows the failed run clears it (`stop_managed`).
    #[tokio::test]
    async fn a_panicked_background_task_keeps_the_new_session_flag() {
        let mut manager = manager_with_one_service();
        let handle: Background = tokio::spawn(async { panic!("injected") });
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
        manager.services[0].state = State::Busy(handle);
        manager.services[0].pending_replaced = true;
        let err = manager
            .await_busy(&mut GateOutcome::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("background task failed"), "{err}");
        assert!(manager.services[0].pending_replaced);
        manager.stop_all().await.unwrap();
        assert!(!manager.services[0].pending_replaced);
    }

    /// A background task that panicked (an internal error) is reported as
    /// a FAILED Service by the in-Task watcher, once, and left for the next
    /// gate as a FAILED outcome rather than a lost instance.
    #[tokio::test]
    async fn a_panicked_background_task_is_promoted_as_failed() {
        let mut manager = manager_with_one_service();
        let handle: Background = tokio::spawn(async { panic!("injected") });
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
        manager.services[0].state = State::Busy(handle);
        assert_eq!(
            manager.promote_finished_relaunches().await,
            Some(ServiceScope::steps(["A"]))
        );
        assert!(manager.services[0].failed_noticed);
        // Reported once: a second pass leaves the FAILED outcome in place.
        while matches!(&manager.services[0].state, State::Busy(h) if !h.is_finished()) {
            tokio::task::yield_now().await;
        }
        assert_eq!(manager.promote_finished_relaunches().await, None);
        let State::Busy(handle) = std::mem::replace(&mut manager.services[0].state, State::Idle)
        else {
            panic!("the FAILED outcome is held for the next gate");
        };
        let (_, outcome) = handle.await.unwrap();
        let Outcome::Failed(reason) = outcome else {
            panic!("expected a FAILED outcome");
        };
        assert!(
            reason.starts_with("background task failed: ") && reason.contains("panicked"),
            "{reason}"
        );
    }

    #[test]
    fn merge_scopes_unions_steps_and_absorbs_into_all() {
        let a = ServiceScope::steps(["A"]);
        let b = ServiceScope::steps(["B"]);
        assert_eq!(merge_scopes(None, &a), a);
        assert_eq!(
            merge_scopes(Some(a.clone()), &b),
            ServiceScope::steps(["A", "B"])
        );
        assert_eq!(
            merge_scopes(Some(a.clone()), &ServiceScope::AllSteps),
            ServiceScope::AllSteps
        );
        assert_eq!(
            merge_scopes(Some(ServiceScope::AllSteps), &b),
            ServiceScope::AllSteps
        );
        assert_eq!(scope_label(&ServiceScope::AllSteps), "(scope: every Step)");
        assert_eq!(
            scope_label(&ServiceScope::steps(["B", "A"])),
            "(scope: Steps A, B)"
        );
    }

    /// The banner suffix names `WITH_CONSUMERS` only; an `ANY_HOST`
    /// Service's banner names no placement.
    #[test]
    fn placement_suffix_names_only_with_consumers() {
        assert_eq!(placement_suffix(ServicePlacement::AnyHost), "");
        assert_eq!(
            placement_suffix(ServicePlacement::WithConsumers),
            " (placement: WITH_CONSUMERS)"
        );
    }

    /// A list of wrapping Environments names at most ten and counts the
    /// rest: ten are all named, eleven name ten and count one.
    #[test]
    fn bounded_name_list_names_ten_and_counts_the_rest() {
        let names = |n: usize| (0..n).map(|i| format!("'E{i}'")).collect::<Vec<_>>();
        assert_eq!(bounded_name_list(&names(1)), "'E0'");
        let ten = bounded_name_list(&names(10));
        assert!(ten.ends_with("'E8', 'E9'"), "{ten}");
        assert!(!ten.contains("more"), "{ten}");
        let eleven = bounded_name_list(&names(11));
        assert!(eleven.ends_with("'E8', 'E9' and 1 more"), "{eleven}");
        assert!(!eleven.contains("'E10'"), "{eleven}");
    }

    #[test]
    fn failure_kind_new_session_policy_and_descriptions() {
        let exit = ServiceRunExit {
            state: openjd_sessions::ActionState::Failed,
            exit_code: Some(3),
            canceled: false,
            unhealthy: None,
            reported_failure: None,
            fail_message: Some("boom".into()),
            stdout: String::new(),
        };
        let start = FailureKind::Start("port 1 unavailable".into());
        let before = FailureKind::ExitedBeforeReady(Box::new(exit.clone()));
        let timed_out = FailureKind::ReadyTimedOut;
        let exited = FailureKind::Exited(Box::new(exit.clone()));
        let unhealthy = FailureKind::Unhealthy(ServiceUnhealthy {
            failed_probes: 2,
            failure_threshold: 2,
            last_failure: "onHealthCheck exit code: 1".into(),
        });
        assert_eq!(
            describe_policy(Some(CompletedTasksPolicy::Keep)),
            "completedTasks: KEEP"
        );
        assert_eq!(
            describe_policy(None),
            "completedTasks: none; maxRestarts 0, so the failure fails the scope"
        );
        assert_eq!(
            describe_dependent_restart_policy(Some(CompletedTasksPolicy::Rerun)),
            "completedTasks: RERUN"
        );
        assert_eq!(
            describe_dependent_restart_policy(None),
            "completedTasks omitted, read as RERUN"
        );
        assert!(start.requires_new_session());
        assert!(before.requires_new_session());
        assert!(!timed_out.requires_new_session());
        assert!(!exited.requires_new_session());
        assert!(!unhealthy.requires_new_session());
        // RFC 0014 (§4.6 item 11): a daemon failure begins a new Service
        // Session; one after the instance had failed uses no restart.
        let daemon = FailureKind::DaemonFailed(describe_daemon_failure("Helper", "it exited"));
        let after =
            FailureKind::DaemonFailedAfterFailure(describe_daemon_failure("Helper", "it exited"));
        assert!(daemon.requires_new_session() && after.requires_new_session());
        assert!(daemon.uses_a_restart() && !after.uses_a_restart());
        assert!(start.uses_a_restart() && exited.uses_a_restart() && unhealthy.uses_a_restart());
        assert_eq!(
            daemon.describe(),
            "the daemon of Environment 'Helper' is FAILED: it exited"
        );
        assert_eq!(
            after.describe(),
            "the daemon of Environment 'Helper' is FAILED: it exited, after the instance had \
             failed; no further failure of the Service"
        );
        assert_eq!(start.describe(), "failed to start: port 1 unavailable");
        assert_eq!(
            before.describe(),
            "onRun exited before becoming READY (exit code: 3; boom)"
        );
        assert_eq!(
            timed_out.describe(),
            "did not become READY within readinessTimeoutSeconds"
        );
        assert_eq!(
            exited.describe(),
            "onRun exited while the scope still had work (exit code: 3; boom)"
        );
        assert_eq!(
            unhealthy.describe(),
            "instance UNHEALTHY: 2 consecutive health probes failed (failureThreshold: 2); last \
             probe: onHealthCheck exit code: 1"
        );
        // An exit the health check forced is classified UNHEALTHY; the
        // runner's Canceled state does not make it a caller cancelation.
        let forced = ServiceRunExit {
            state: openjd_sessions::ActionState::Canceled,
            exit_code: None,
            unhealthy: Some(ServiceUnhealthy {
                failed_probes: 3,
                failure_threshold: 3,
                last_failure: "no openjd_service_ready line within 5s".into(),
            }),
            fail_message: None,
            ..exit.clone()
        };
        assert!(matches!(
            InstanceFailure::from_exit(forced).into_kind(),
            FailureKind::Unhealthy(u) if u.failed_probes == 3
        ));
        // An exit the runtime forced because onRun reported openjd_fail is
        // a reported failure: relaunched in the same Session, the message
        // is the reason.
        let reported = ServiceRunExit {
            state: openjd_sessions::ActionState::Canceled,
            exit_code: None,
            reported_failure: Some("store corrupt".into()),
            fail_message: Some("store corrupt".into()),
            ..exit
        };
        let kind = InstanceFailure::from_exit(reported).into_kind();
        assert!(matches!(&kind, FailureKind::Reported(m) if m == "store corrupt"));
        assert!(!kind.requires_new_session());
        assert_eq!(kind.describe(), "onRun reported openjd_fail: store corrupt");
        assert_eq!(
            describe_exit(&driver_lost_exit()),
            "failed; onRun driver ended without reporting an exit"
        );
    }

    #[test]
    fn service_failure_display_names_scope() {
        let f = ServiceFailure {
            name: "Cache".into(),
            document: Document::JobTemplate,
            scope: ServiceScope::steps(["Render"]),
            reason: "did not become READY within readinessTimeoutSeconds; 1 of 1 relaunch(es) used"
                .into(),
        };
        assert_eq!(
            f.to_string(),
            "Service 'Cache' (scope: Step Render) failed: did not become READY within \
             readinessTimeoutSeconds; 1 of 1 relaunch(es) used"
        );

        // An external Service names its document.
        let f = ServiceFailure {
            document: Document::EnvironmentTemplate {
                index: 0,
                label: Some("queue-cache.yaml".to_string()),
            },
            scope: ServiceScope::AllSteps,
            ..f
        };
        assert_eq!(
            f.to_string(),
            "Service 'Cache' (from queue-cache.yaml) (scope: every Step) failed: did not become \
             READY within readinessTimeoutSeconds; 1 of 1 relaunch(es) used"
        );
    }

    #[test]
    fn service_keys_distinguish_documents_not_names() {
        let own = ServiceKey {
            document: Document::JobTemplate,
            name: "Cache".into(),
        };
        let external = ServiceKey {
            document: Document::EnvironmentTemplate {
                index: 1,
                label: None,
            },
            name: "Cache".into(),
        };
        assert_ne!(own, external);
        assert_eq!(own.to_string(), "Service 'Cache'");
        assert_eq!(
            external.to_string(),
            "Service 'Cache' (from EnvironmentTemplate[1])"
        );
        // A `service:` dependency written inside the external Service stays
        // in its document.
        assert_eq!(
            ServiceKey::sibling(&external.document, "Store"),
            ServiceKey {
                document: external.document.clone(),
                name: "Store".into()
            }
        );
        // A requirement resolves to the attached Service it was bound to.
        let binding = RequirementBinding {
            requirement: "Cache".into(),
            document: external.document.clone(),
            service: "Cache".into(),
        };
        assert_eq!(ServiceKey::of_binding(&binding), external);
        assert_eq!(origin_suffix(&Document::JobTemplate), "");
    }

    /// The test hook's value is read strictly and capped: only ASCII
    /// digits delay, by at most `MAX_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS`.
    #[test]
    fn test_delay_value_is_digits_only_and_capped() {
        assert_eq!(parse_test_delay_ms("0"), Some(0));
        assert_eq!(parse_test_delay_ms("500"), Some(500));
        assert_eq!(parse_test_delay_ms("10000"), Some(10_000));
        assert_eq!(parse_test_delay_ms("10001"), Some(10_000));
        assert_eq!(parse_test_delay_ms("99999999999999999999999"), Some(10_000));
        for bad in [
            "", "+5", "-1", " 5", "5 ", "1_000", "5.0", "five", "\u{663}",
        ] {
            assert_eq!(parse_test_delay_ms(bad), None, "{bad:?}");
        }
    }
}
