// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Which Steps a `completedTasks: RERUN` returns to the queue, and which
//! Services consumed their results (How Jobs Are Run "Service failure and
//! restart" step 7).
//!
//! Invariant P (`specs/cli/run.md` "The rerun plan"): both are a function of
//! the run's dependency graph and of the scope of the Service whose `RERUN`
//! was observed, and of nothing else. This module holds that function,
//! [`RerunGraph::plan`]. It cannot see a Service's state
//! (`services::State`), so no change of state between the moment a `RERUN` is
//! observed and the requeue can change what the requeue returns.
//!
//! A Service that has not consumed a returned Step's results is in the plan
//! like one that has. That returns nothing extra: a Task in the Service's
//! scope completes only while the Service is READY (lifecycle constraint 3),
//! which is only after the Steps it lists, and those listed by the Services
//! it depends on, have completed (constraint 2). So a completed Task in its
//! scope shows that the results were consumed, and without one there is
//! nothing to return. The agreement test
//! (`services::rerun_agreement`) checks this against a model that tracks what
//! each Service and Task consumed.

use std::collections::BTreeSet;

use openjd_model::job::ServiceScope;

use super::services::ServiceKey;

/// A Step the run selected.
#[derive(Debug, Clone)]
pub(super) struct StepNode {
    pub name: String,
    /// The Steps it lists in its own `dependencies`. A Step that waits for
    /// another only through a Service it lists is in that Service's scope,
    /// and is returned with that Service.
    pub listed_steps: Vec<String>,
}

/// A Service of the combined Job.
#[derive(Debug, Clone)]
pub(super) struct ServiceNode {
    pub key: ServiceKey,
    pub scope: ServiceScope,
    /// Whether its `completedTasks` returns its scope's completed Tasks when
    /// it is stopped and started again: `RERUN`, or none given (Template
    /// Schemas §9.5 item 2).
    pub returns_scope: bool,
    /// The Steps it lists in its `dependencies`, in the order it lists them.
    pub listed_steps: Vec<String>,
    /// The Services it depends on, by listing them or by entering a Job
    /// Environment that lists them.
    pub depends_on: BTreeSet<ServiceKey>,
}

/// The run's Steps and Services with the edges between them, fixed when the
/// Services are registered.
#[derive(Debug, Default)]
pub(super) struct RerunGraph {
    /// In run order.
    steps: Vec<StepNode>,
    /// In registration order.
    services: Vec<ServiceNode>,
}

/// Why a Service is in a [`RerunPlan`].
#[derive(Debug, Clone, PartialEq)]
pub(super) enum ConsumedThrough {
    /// It lists this returned Step.
    Step(String),
    /// It depends on this Service, which is in the plan.
    Service(ServiceKey),
}

/// What the `RERUN`s observed since the last requeue return to the queue.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct RerunPlan {
    /// Every Step that returns to pending.
    returned: BTreeSet<String>,
    /// Every Service that lists a Step of `returned`, or depends on a
    /// Service that does.
    consumers: BTreeSet<ServiceKey>,
    /// The Steps of `returned` in the scope of a Service whose `RERUN` was
    /// observed.
    rerun_scope: BTreeSet<String>,
    /// The Steps of `returned` that `rerun_scope` returns without any
    /// consumer: its own, and those that depend on them.
    without_consumers: BTreeSet<String>,
    /// The Steps of `returned` in the scope of a consumer whose
    /// `completedTasks` returns it.
    consumer_scope: BTreeSet<String>,
}

impl RerunGraph {
    pub(super) fn new(steps: Vec<StepNode>, services: Vec<ServiceNode>) -> Self {
        Self { steps, services }
    }

    /// The selected Steps in `scope`.
    fn steps_in(&self, scope: &ServiceScope) -> BTreeSet<String> {
        self.steps
            .iter()
            .filter(|s| scope.contains(&s.name))
            .map(|s| s.name.clone())
            .collect()
    }

    /// Add to `returned` every selected Step that depends on one of its
    /// Steps, directly or transitively.
    fn add_dependent_steps(&self, returned: &mut BTreeSet<String>) {
        loop {
            let before = returned.len();
            for step in &self.steps {
                if step.listed_steps.iter().any(|d| returned.contains(d)) {
                    returned.insert(step.name.clone());
                }
            }
            if returned.len() == before {
                return;
            }
        }
    }

    /// What the `RERUN` of a Service whose scope is `scope` returns: the
    /// Steps of `scope`, every Step that depends on a returned Step, and the
    /// scope of every consumer whose `completedTasks` returns it, until
    /// nothing is added.
    ///
    /// Each rule adds a Step or a Service because of one other Step or
    /// Service, so the plan of two `RERUN`s is the union of their plans
    /// ([`RerunPlan::absorb`]).
    pub(super) fn plan(&self, scope: &ServiceScope) -> RerunPlan {
        let rerun_scope = self.steps_in(scope);
        let mut returned = rerun_scope.clone();
        self.add_dependent_steps(&mut returned);
        let mut plan = RerunPlan {
            without_consumers: returned.clone(),
            returned,
            rerun_scope,
            ..RerunPlan::default()
        };
        loop {
            let before = plan.consumers.len();
            for service in &self.services {
                let consumed = service
                    .listed_steps
                    .iter()
                    .any(|d| plan.returned.contains(d))
                    || !service.depends_on.is_disjoint(&plan.consumers);
                if !consumed || !plan.consumers.insert(service.key.clone()) {
                    continue;
                }
                if service.returns_scope {
                    let steps = self.steps_in(&service.scope);
                    plan.returned.extend(steps.iter().cloned());
                    plan.consumer_scope.extend(steps);
                    self.add_dependent_steps(&mut plan.returned);
                }
            }
            if plan.consumers.len() == before {
                return plan;
            }
        }
    }

    /// Why the Service `key` is in `plan`: the first returned Step it lists,
    /// otherwise the first Service it depends on that is in the plan. `None`
    /// when it is not in the plan.
    pub(super) fn consumed_through(
        &self,
        plan: &RerunPlan,
        key: &ServiceKey,
    ) -> Option<ConsumedThrough> {
        let service = self.services.iter().find(|s| s.key == *key)?;
        if let Some(step) = service
            .listed_steps
            .iter()
            .find(|d| plan.returned.contains(*d))
        {
            return Some(ConsumedThrough::Step(step.clone()));
        }
        service
            .depends_on
            .iter()
            .find(|d| plan.consumers.contains(*d))
            .map(|d| ConsumedThrough::Service(d.clone()))
    }
}

impl RerunPlan {
    /// Add the plan of another `RERUN`. A plan only grows until the requeue
    /// applies it.
    pub(super) fn absorb(&mut self, other: RerunPlan) {
        self.returned.extend(other.returned);
        self.consumers.extend(other.consumers);
        self.rerun_scope.extend(other.rerun_scope);
        self.without_consumers.extend(other.without_consumers);
        self.consumer_scope.extend(other.consumer_scope);
    }

    /// Every Step that returns to pending.
    pub(super) fn returned(&self) -> &BTreeSet<String> {
        &self.returned
    }

    /// Every Service that lists a returned Step, or depends on one that does.
    pub(super) fn consumers(&self) -> &BTreeSet<ServiceKey> {
        &self.consumers
    }

    /// The Steps to name when the requeue is announced, given the Steps that
    /// have `begun` (a Task of them has started since they were last
    /// returned): those in the scope of a Service that returns them, then
    /// those that only depend on a returned Step. A Step that only a
    /// consumer adds and that has not begun has nothing to return, so it is
    /// left out.
    pub(super) fn announced(&self, begun: &BTreeSet<String>) -> (Vec<String>, Vec<String>) {
        self.returned
            .iter()
            .filter(|s| self.without_consumers.contains(*s) || begun.contains(*s))
            .cloned()
            .partition(|s| {
                self.rerun_scope.contains(s)
                    || (self.consumer_scope.contains(s) && begun.contains(s))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openjd_model::job::Document;

    fn scope(steps: &[&str]) -> ServiceScope {
        ServiceScope::Steps {
            steps: steps.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn key(name: &str) -> ServiceKey {
        ServiceKey::sibling(&Document::JobTemplate, name)
    }

    fn step(name: &str, listed: &[&str]) -> StepNode {
        StepNode {
            name: name.to_string(),
            listed_steps: listed.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn service(
        name: &str,
        in_scope: &[&str],
        returns_scope: bool,
        listed: &[&str],
        depends_on: &[&str],
    ) -> ServiceNode {
        ServiceNode {
            key: key(name),
            scope: scope(in_scope),
            returns_scope,
            listed_steps: listed.iter().map(|s| s.to_string()).collect(),
            depends_on: depends_on.iter().map(|n| key(n)).collect(),
        }
    }

    fn names(steps: &[&str]) -> BTreeSet<String> {
        steps.iter().map(|s| s.to_string()).collect()
    }

    /// S1 is A's scope. K (`KEEP`) lists S1, and R (`RERUN`), which depends
    /// on K, has T1 as its scope. U depends on T1, L (`KEEP`) lists U.
    fn graph() -> RerunGraph {
        RerunGraph::new(
            vec![
                step("S1", &[]),
                step("T1", &[]),
                step("T2", &[]),
                step("U", &["T1"]),
                step("V", &[]),
            ],
            vec![
                service("L", &["V"], false, &["U"], &[]),
                service("R", &["T1"], true, &[], &["K"]),
                service("K", &["T1", "T2"], false, &["S1"], &[]),
                service("A", &["S1"], true, &[], &[]),
            ],
        )
    }

    /// The closure crosses a `KEEP` Service to the `RERUN` one that depends
    /// on it, then a dependent Step, then the Service that lists that Step,
    /// in whatever order the Services were registered.
    #[test]
    fn a_plan_follows_consumers_and_dependent_steps() {
        let g = graph();
        let plan = g.plan(&scope(&["S1"]));
        assert_eq!(plan.returned, names(&["S1", "T1", "U"]));
        assert_eq!(plan.consumers, [key("K"), key("R"), key("L")].into());
        assert_eq!(plan.rerun_scope, names(&["S1"]));
        assert_eq!(plan.without_consumers, names(&["S1"]));
        assert_eq!(plan.consumer_scope, names(&["T1"]));
        let through = |n: &str| g.consumed_through(&plan, &key(n));
        assert_eq!(through("K"), Some(ConsumedThrough::Step("S1".into())));
        assert_eq!(through("R"), Some(ConsumedThrough::Service(key("K"))));
        assert_eq!(through("L"), Some(ConsumedThrough::Step("U".into())));
        assert_eq!(through("A"), None);
    }

    /// A Service whose scope is every Step returns the selected Steps only.
    #[test]
    fn a_job_wide_scope_returns_every_selected_step() {
        let plan = graph().plan(&ServiceScope::AllSteps);
        assert_eq!(plan.returned, names(&["S1", "T1", "T2", "U", "V"]));
        assert_eq!(plan.rerun_scope, plan.returned);
        assert_eq!(graph().plan(&scope(&["Unselected"])), RerunPlan::default());
    }

    /// The plan of two `RERUN`s is the union of theirs, whatever the order.
    #[test]
    fn plans_absorb_to_the_plan_of_the_union() {
        let g = graph();
        let (a, b) = (g.plan(&scope(&["S1"])), g.plan(&scope(&["T2"])));
        let both = g.plan(&scope(&["S1", "T2"]));
        let mut ab = a.clone();
        ab.absorb(b.clone());
        let mut ba = b;
        ba.absorb(a);
        assert_eq!(ab, both);
        assert_eq!(ba, both);
    }

    /// Only a Step that a consumer adds is left out for not having begun.
    #[test]
    fn announced_leaves_out_a_consumers_steps_that_have_not_begun() {
        let plan = graph().plan(&scope(&["S1"]));
        let owned = |steps: &[&str]| -> Vec<String> { names(steps).into_iter().collect() };
        assert_eq!(plan.announced(&names(&[])), (owned(&["S1"]), vec![]));
        assert_eq!(
            plan.announced(&names(&["T1"])),
            (owned(&["S1", "T1"]), vec![])
        );
        assert_eq!(
            plan.announced(&names(&["T1", "U", "T2"])),
            (owned(&["S1", "T1"]), owned(&["U"]))
        );
    }
}
