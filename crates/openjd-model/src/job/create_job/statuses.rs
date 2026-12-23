// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Each Step's Environment statuses, effective Environment parameter
//! values and discarded host requirements on the Job that
//! [`create_job`](super::create_job()) returns, and the last checks of §7.4.1 over each Step's set of
//! Environments as job creation decides it.

use crate::error::ModelError;
use crate::job;
use crate::template::validate_v2023_09::wrap_actions::{
    report_wrap_layers, wrap_layers_of_documents,
};
use crate::template::{Environment, KnownStatus};
use crate::types::ModelExtension;

use super::env_params::StepState;
use super::staged::{Stage, StagedErrors, NO_SINGLE_INDEX};

/// The Job of `sub`, from `job`, the Job built from the Job Template alone,
/// and every Step's `states`, after §7.4.1 steps 1–6 and 7's value checks:
/// the attached Environments before the Job Template's own (§1.1 item 7),
/// each Step's values, then the `WRAP_ACTIONS` single-layer rule over each
/// Step's set (RFC 0008, step 7), then each Step's combined host
/// requirements over the Environments `envs` (step 8), then each Step's
/// statuses and discarded host requirements. Every error in `staged` is
/// reported in one `ModelValidation` error ([`StagedErrors::finish`]); the
/// caller limits only when there is no other, measured before step 8, on
/// the Steps and every Environment of the Job, which it does not change.
pub(super) fn created_job(
    sub: &super::Submission<'_>,
    envs: &super::env_params::Environments<'_>,
    mut job: job::Job,
    mut states: Vec<StepState<'_>>,
    mut staged: StagedErrors,
) -> Result<job::Job, ModelError> {
    if !sub.attached.is_empty() {
        let own = job.job_environments.take();
        job.job_environments = Some(combined_environments(sub, own));
        job.job_environment_documents = job_environment_documents(sub);
    }
    // The caller limits abort job creation alone, and only when no other
    // error was found, so they are reported after every other check.
    let limits = super::check_caller_limits(
        &job.steps,
        job.job_environments.as_deref(),
        job.job_environment_documents.as_deref(),
        true,
        sub.ctx,
    );
    for (step, state) in job.steps.iter_mut().zip(&mut states) {
        set_environment_parameters(step, state);
    }
    check_wrap_layers(sub, &states, |_| true, &mut staged);
    super::host_requirements::combine_step_host_requirements(
        &mut job.steps,
        sub,
        envs,
        &mut states,
        &mut staged,
        None,
    );
    staged.finish(sub.model_name())?;
    limits?;

    // Some exactly when a document of the Job lists `ENV_PARAMS`.
    let lists_env_params = sub.lists_env_params
        || sub.attached.iter().any(|a| {
            a.template
                .profile()
                .has_extension(ModelExtension::EnvParams)
        });
    for (step, mut state) in job.steps.iter_mut().zip(states) {
        step.discarded_host_requirements = std::mem::take(&mut state.discarded_host_requirements);
        step.environment_statuses = lists_env_params.then(|| step_statuses(sub, envs, &state));
    }
    Ok(job)
}

/// The Job's [`job::Job::job_environment_documents`]: the document of each
/// of its Environments, index for index, or `None` when nothing is attached.
pub(super) fn job_environment_documents(sub: &super::Submission<'_>) -> Option<Vec<job::Document>> {
    (!sub.attached.is_empty()).then(|| sub.candidates.iter().map(|c| c.document.clone()).collect())
}

/// The Job's Environments: the attached ones, in the scheduler's order,
/// before the Job Template's own (`own`), which is the Job's Environment
/// order (§1.1 item 7). An attached one is converted filtered to the
/// symbols it references, so `Job.EnvNames` is kept only by one that reads
/// it.
pub(super) fn combined_environments(
    sub: &super::Submission<'_>,
    own: Option<Vec<job::Environment>>,
) -> Vec<job::Environment> {
    let mut environments: Vec<job::Environment> = sub.candidates[..sub.attached.len()]
        .iter()
        .map(|c| super::convert_environment_with_symtab(c.environment, Some(&sub.attached_symtab)))
        .collect();
    environments.extend(own.unwrap_or_default());
    environments
}

/// Set `step`'s `environment_parameters`: its checked values, taken from
/// `state`, in the Job's Environment order, or `None` when it has none.
pub(super) fn set_environment_parameters(step: &mut job::Step, state: &mut StepState<'_>) {
    let values: Vec<_> = state
        .envs
        .iter_mut()
        .filter_map(|e| e.values.take())
        .collect();
    step.environment_parameters = (!values.is_empty()).then_some(values);
}

/// The scope of an Environment of the Job declared by `document`.
fn scope_of(document: &job::Document) -> job::EnvironmentScope {
    match document {
        job::Document::JobTemplate => job::EnvironmentScope::Job,
        job::Document::EnvironmentTemplate { .. } => job::EnvironmentScope::Attached,
    }
}

/// What job creation decided about one Step's Environments: every
/// Environment it considered, with its status, and its optional entries
/// that named nothing.
pub(super) fn step_statuses(
    sub: &super::Submission<'_>,
    envs: &super::env_params::Environments<'_>,
    state: &StepState<'_>,
) -> job::StepEnvironmentStatuses {
    let job_envs = sub
        .candidates
        .iter()
        .zip(&state.envs)
        .enumerate()
        .filter_map(|(c, (cand, decided))| {
            let status = decided.status?;
            debug_assert!(
                decided.superseded_by.is_none() || status == job::EnvironmentStatus::Superseded,
                "a winner is recorded only for a superseded Environment"
            );
            // A `jobEnvironments` entry whose name an earlier one has (a
            // template-validation error) takes the first's decision, its
            // group's included (`Environments::reached_environment`), so
            // its row records the first's group. An Environment from a
            // document that does not list `ENV_PARAMS` has no group (§4
            // item 4), whatever was set in code.
            let first = &sub.candidates[envs.reached_environment(c)];
            Some(job::StepEnvironmentStatus {
                document: cand.document.clone(),
                environment: cand.environment.name.clone(),
                scope: scope_of(&cand.document),
                status,
                exclusive_group: first
                    .environment
                    .effective_exclusive_group()
                    .filter(|_| first.lists_env_params)
                    .map(str::to_string),
                superseded_by: decided.superseded_by.map(|w| {
                    let winner = &sub.candidates[w];
                    job::SupersedingEnvironment {
                        document: winner.document.clone(),
                        environment: winner.environment.name.clone(),
                        scope: scope_of(&winner.document),
                    }
                }),
            })
        });
    let step = state
        .template
        .step_environments
        .iter()
        .flatten()
        .zip(&state.step_environments_enabled)
        .map(|(env, &enabled)| step_environment_status(env, enabled));
    job::StepEnvironmentStatuses {
        environments: job_envs.chain(step).collect(),
        optional_entries_not_found: state.not_found.clone(),
    }
}

/// The status item of Step Environment `env`, whose `enableIf` is
/// `enabled` for the Step: `Entered` or `Disabled`, or `NotKnown` when that
/// is not decided.
pub(super) fn step_environment_status(
    env: &crate::template::Environment,
    enabled: Option<bool>,
) -> job::StepEnvironmentStatus {
    job::StepEnvironmentStatus {
        document: job::Document::JobTemplate,
        environment: env.name.clone(),
        scope: job::EnvironmentScope::Step,
        status: match KnownStatus::from_enable_if(enabled) {
            KnownStatus::Known(status) => status,
            // Only before the Job is created, or with CONTROL_FLOW before
            // the Step's remaining group decides it.
            KnownStatus::NotKnown | KnownStatus::NotConsidered => job::EnvironmentStatus::NotKnown,
        },
        // Template validation rejects `exclusiveGroup` on a
        // `stepEnvironments` entry, so none is superseded.
        exclusive_group: None,
        superseded_by: None,
    }
}

/// The `WRAP_ACTIONS` single-layer rule (RFC 0008) over each Step's
/// Environment set (§7.4.1 step 7): the Environments of the Job its
/// Sessions enter, attached ones included, each named with its document,
/// and its Step Environments whose own `enableIf` is not `false`, as steps
/// 4 and 6 decided them, built with [`wrap_layers_of_documents`] as
/// template validation builds them (§7.6 rule 5, from what it knows): the
/// Step's final set, without a disabled or superseded one. This check also
/// covers an `enableIf` known only at job creation, on an entry or an
/// Environment, an `exclusiveGroup` that template validation does not
/// decide, and the attached Environments, which it does not know. Steps
/// with the same layers get one error, filed under the first of those
/// `included` accepts (by Step index); a Step it rejects is not checked.
pub(super) fn check_wrap_layers(
    sub: &super::Submission<'_>,
    states: &[StepState<'_>],
    included: impl Fn(usize) -> bool,
    staged: &mut StagedErrors,
) {
    // A stopped Step enters no Environment for the rule, so it neither
    // joins nor heads a group, and neither does one `included` leaves out.
    let steps = states
        .iter()
        .filter(|state| !state.stopped && included(state.index))
        .map(|state| {
            let step_envs = state
                .template
                .step_environments
                .iter()
                .flatten()
                .zip(&state.step_environments_enabled)
                .map(|(env, &enabled)| (env, KnownStatus::from_enable_if(enabled)));
            (
                state.index,
                state.template.name.as_str(),
                wrap_layers_of_documents(job_layer_statuses(sub, state), step_envs),
            )
        });
    // Which Environments a Step's Sessions enter depends on the Step, so no
    // layer is shared by all of them.
    report_wrap_layers(&[], steps, |i, message| {
        staged
            .at(Stage::Step7, i, NO_SINGLE_INDEX)
            .add(&states[i].path, message);
    });
}

/// Each Environment of the Job, with its document (`None` for the Job
/// Template) and whether the Step of `state` enters it, for
/// [`wrap_layers_of_documents`]. Step 6 gives a `jobEnvironments` entry
/// whose name an earlier one has (a template-validation error) the first's
/// decision, so each counts exactly when the Step's statuses mark it
/// `Entered`.
fn job_layer_statuses<'s>(
    sub: &'s super::Submission<'_>,
    state: &'s StepState<'_>,
) -> impl Iterator<Item = (&'s Environment, Option<&'s job::Document>, KnownStatus)> + 's {
    sub.candidates.iter().enumerate().map(|(c, cand)| {
        let status = if state.enters_job_environment(c) {
            KnownStatus::Known(job::EnvironmentStatus::Entered)
        } else {
            KnownStatus::NotConsidered
        };
        let document = match &cand.document {
            job::Document::JobTemplate => None,
            attached => Some(attached),
        };
        (cand.environment, document, status)
    })
}

/// The wrap-hook layers the Step of `state` enters from the Job's
/// Environments (the attachments and the Job Template's own), labelled as
/// the single-layer message names them ([`wrap_layers_of_documents`]).
pub(super) fn job_wrap_layers(sub: &super::Submission<'_>, state: &StepState<'_>) -> Vec<String> {
    wrap_layers_of_documents(job_layer_statuses(sub, state), std::iter::empty())
}

/// Whether `env` defines a wrap hook (RFC 0008).
fn environment_wraps(env: &job::Environment) -> bool {
    env.script
        .as_ref()
        .is_some_and(|s| s.actions.has_any_wrap_hook())
}

/// The single-layer rule's message for `step`, whose Sessions enter the
/// wrapping Job and attached Environments `layers` and its own Step
/// Environments: `None` when there is at most one layer.
pub(super) fn step_wrap_layers_error(mut layers: Vec<String>, step: &job::Step) -> Option<String> {
    layers.extend(
        step.step_environments
            .iter()
            .flatten()
            .filter(|env| environment_wraps(env))
            .map(|env| format!("'{}' (stepEnvironments)", env.name)),
    );
    (layers.len() > 1).then(|| wrap_layers_message(&layers))
}

/// The single-layer rule's message for one Step whose Sessions would enter
/// the wrapping Environments `layers` (two or more), as
/// [`report_wrap_layers`] words it.
pub(super) fn wrap_layers_message(layers: &[String]) -> String {
    let mut message = String::new();
    report_wrap_layers(&[], [(0, "", layers.to_vec())], |_, m| message = m);
    message
}
