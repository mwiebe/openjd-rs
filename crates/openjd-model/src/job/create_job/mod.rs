// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Job creation: parameter preprocessing and template instantiation.
//!
//! Mirrors Python `_create_job.py` and `_merge_job_parameter.py`.

mod binding;
mod env_params;
mod external;
mod host_requirements;
mod instantiate;
mod job_outputs;
mod loop_memory;
mod loops;
pub mod parameters;
mod ranges;
mod staged;

use std::borrow::Cow;

use indexmap::IndexMap;

use openjd_expr::path_mapping::PathFormat;

use openjd_expr::{ExprValue, SymbolTable};

use crate::error::{path_field, path_index, ModelError, PathElement};
use crate::job;
use crate::template::validate_v2023_09::EffectiveLimits;
use crate::template::{Environment, JobTemplate};
use crate::types::{JobParameterValues, ModelExtension, ValidationContext};

pub(crate) use binding::host_scope_symbols;
pub use binding::{advance_step_binding, attach_step_inputs, step_group_inputs};
pub use job_outputs::{evaluate_job_output, job_output_inputs};
pub use loops::{
    advance_body_step_binding, advance_loop_binding, end_without_iterations,
    evaluate_iteration_boundary, loop_inputs, start_iteration,
};
use staged::{Stage, StagedErrors};

// Re-exports — preserve the existing public API
pub use external::{
    check_environment_templates, known_environment_statuses, AttachedEnvironmentTemplate,
    SubmissionWarning,
};
pub use instantiate::{
    convert_environment, convert_environment_with_symtab, evaluate_let_bindings,
};
pub use parameters::{
    build_symbol_table, merge_job_parameter_definitions, preprocess_job_parameters,
    MergedParameterDefinition, PathParameterOptions,
};

/// Caller evaluation budgets applied to every expression evaluation job
/// creation performs (format-string resolution, `let` bindings, task
/// ranges) — `CallerLimits::max_eval_memory_bytes` /
/// `max_eval_operations`, the Expression Language spec's
/// "Memory-bounded evaluation" lever. `None` uses the spec-recommended
/// defaults. Template validation and the session runtime apply the
/// same budgets, so job creation is never the stage where a lowered
/// budget silently stops applying.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EvalBudgets {
    pub(crate) memory: Option<usize>,
    pub(crate) operations: Option<usize>,
}

impl EvalBudgets {
    pub(crate) fn from_ctx(ctx: &ValidationContext) -> Self {
        Self {
            memory: ctx.caller_limits.max_eval_memory_bytes,
            operations: ctx.caller_limits.max_eval_operations,
        }
    }

    /// The standard job-creation resolution options: POSIX path format
    /// (job creation resolves no host paths) plus the caller budgets.
    /// Call sites chain their field-specific target type onto it.
    pub(crate) fn fs_options(&self) -> openjd_expr::FormatStringOptions<'static> {
        let mut opts = openjd_expr::FormatStringOptions::new().with_path_format(PathFormat::Posix);
        if let Some(m) = self.memory {
            opts = opts.with_memory_limit(m);
        }
        if let Some(o) = self.operations {
            opts = opts.with_operation_limit(o);
        }
        opts
    }
}

/// Create an instantiated Job from a validated JobTemplate and preprocessed
/// parameter values, with no Environment Templates attached.
///
/// This is [`create_job_with_environment_templates`] with no attachments;
/// `specs/model/job-creation.md`, "create_job", gives every rule. In particular, with
/// `ENV_PARAMS` an enabled `environment:` entry that names no
/// `jobEnvironments` entry is an error unless it has `required: false`
/// (then it has no effect, and the Step's statuses record it), and the
/// error is reported for `JobTemplate`, at the Job Template's
/// paths, with every other error.
pub fn create_job(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
) -> Result<job::Job, ModelError> {
    create_job_with_environment_templates(job_template, &[], job_parameter_values, ctx)
}

/// Create an instantiated Job from a validated JobTemplate, the
/// Environment Templates the scheduler attaches to its submission, in the
/// scheduler's order, and parameter values that [`preprocess_job_parameters`]
/// produced with the same Environment Templates (Template Schemas §7.4).
///
/// `ctx` must have the template's revision and enable at least its
/// extensions, or the result is a `Compatibility` error; its caller limits
/// apply to every document. Job creation takes the steps of §7.4.1 over the
/// Job Template and the attachments together, and returns the combined Job,
/// with the attached Environments first, and each Step's decisions on it
/// ([`job::Step::environment_statuses`]). It reports no warnings:
/// [`check_environment_templates`] reports an attached Environment named
/// like a Job Environment (§3.2.1 item 4). Every check failure
/// is reported in one `ModelError::ModelValidation`: for `JobTemplate`, at
/// the Job Template's paths, with no attachments, and for `Submission`, with
/// every path starting with its document, with them. The steps, the error
/// order and the aborts are in `specs/model/job-creation.md`, "create_job"
/// and "Error order".
///
/// With `CONTROL_FLOW` (RFC 0011 §When groups are evaluated, RFC 0013 §Loop
/// binding), every Step, top-level or in a loop's body, makes its
/// Environment selection ([`job::EnvironmentSelection`]: §7.4.1 steps 2–8
/// for that Step, with its errors and warnings) from what is known at job
/// creation, and each Step and loop is then bound as far as the values
/// concrete at job creation allow, in dependency order. A Step applies its
/// selection once its `enableIf` is `true`: one decided `true` here has the
/// selection's errors reported with job creation's others, one skipped
/// here never makes one and its errors are dropped, a pending one keeps it
/// in [`job::PendingBinding::environment_selection`], and a loop keeps its
/// body Steps' in [`job::Loop::body_environment_selections`]. The job
/// outputs whose inputs are concrete are evaluated, and the caller limits
/// are checked once the Steps are bound.
pub fn create_job_with_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
) -> Result<job::Job, ModelError> {
    let mut staged = StagedErrors::default();
    let sub = Submission::new(
        job_template,
        attached,
        job_parameter_values,
        ctx,
        &mut staged,
    )?;
    // §4.5 item 2: the Job Environments' literal `default`s are checked
    // before any Step, since one that fails is an error even when no Step
    // takes it.
    let job_envs = env_params::job_environments(&sub, staged.at(Stage::Validation, 0, 0));
    // The warnings that the shared steps collect are what
    // `check_environment_templates` reports; job creation reports none
    // (§3.2.1 items 2 and 4 say an implementation should warn, and that
    // function is where openjd-rs does), so these are dropped.
    let mut warnings = Vec::new();
    // The attachments' literal `default`s, filed below unless a Step's
    // `let` binding fails.
    let mut attachment_errors = crate::error::ValidationErrors::default();
    let envs = env_params::Environments {
        attached: external::Attachments::new(
            attached,
            &sub.candidates,
            sub.lists_env_params,
            sub.control_flow,
            &sub.default_symtab,
            &mut attachment_errors,
            &mut warnings,
        ),
        job: job_envs,
    };
    if sub.control_flow {
        return control_flow_job(&sub, &envs, staged, attachment_errors, warnings);
    }
    // Without CONTROL_FLOW a template has no loops (validation), so these
    // are all the entries.
    let step_count = job_template.steps.len();
    let mut steps = Vec::with_capacity(step_count);
    let mut states = Vec::with_capacity(step_count);
    for (index, st) in job_template.top_level_steps().enumerate() {
        let Some((mut step, mut state)) =
            instantiate::instantiate_step(st, index, &sub, &mut staged)?
        else {
            continue;
        };
        take_job_creation_steps(&sub, &envs, &mut state, &mut staged, &mut warnings);
        instantiate::finish_step(&mut step, &mut state);
        steps.push(step);
        states.push(state);
    }
    // A Step whose `let` binding failed cannot be instantiated, so the
    // attachments are not applied: the other Steps get only §7.4.1 step 2,
    // and the errors so far are reported.
    if steps.len() < step_count {
        staged.discard_after(Stage::Step2);
        staged.finish(sub.model_name())?;
        return Err(ModelError::DecodeValidation(
            "internal error: a step was skipped without a recorded error".to_string(),
        ));
    }
    staged
        .at(Stage::Validation, staged::NO_SINGLE_INDEX, 0)
        .errors
        .extend(attachment_errors.errors);
    sub.check_attached_environments_carried_forward(&mut staged)?;
    env_params::report_shared_errors(&sub, &envs, &states, &mut staged);
    let job = sub.job(steps);
    external::created_job(&sub, job, states, staged)
}

/// The rest of [`create_job_with_environment_templates`] for a Job Template
/// that lists `CONTROL_FLOW` (RFC 0011 `<Environment>` items 3 to 6): make
/// every Step's Environment selection, top-level or in a loop's body, with
/// what job creation knows (§7.4.1 steps 2–8 for that Step, on a
/// [`env_params::StepState`]), then bind the Steps and loops, applying each
/// Step's selection once its `enableIf` is `true`. A Step whose `enableIf`
/// is decided `true` here has its selection's errors reported with job
/// creation's others; a Step that is skipped here never makes it, and its
/// errors are dropped; and any other Step, and every loop body Step, keeps
/// its selection, errors included, for step input binding.
///
/// `staged` holds the errors so far, `attachment_errors` the attachments'
/// literal `default`s, and `warnings` the attachment-level warnings.
fn control_flow_job(
    sub: &Submission<'_>,
    envs: &env_params::Environments<'_>,
    mut staged: StagedErrors,
    attachment_errors: crate::error::ValidationErrors,
    mut warnings: Vec<SubmissionWarning>,
) -> Result<CreatedJob, ModelError> {
    let jt = sub.job_template;
    staged
        .at(Stage::Validation, staged::NO_SINGLE_INDEX, 0)
        .errors
        .extend(attachment_errors.errors);
    let step_templates: Vec<_> = jt.step_templates().collect();
    // RFC 0011 `<Environment>` items 2 and 3: every Step's selection, from
    // the values concrete at job creation. Its `environment:` entries may
    // read no `Steps.*`, `Loop.*` or `RawLoop.*` value, directly or
    // through `let`.
    let mut subjects = Vec::with_capacity(step_templates.len());
    let mut states = Vec::with_capacity(step_templates.len());
    // For each warning, the Step whose entry it is about; `None` for one
    // about an attachment.
    let mut warning_steps: Vec<Option<usize>> = vec![None; warnings.len()];
    for (i, st) in step_templates.iter().enumerate() {
        let path: Vec<PathElement> = sub.job_path.iter().cloned().chain(st.path()).collect();
        let (symtab, let_errors) =
            binding::creation_scope_symtab(st.step, &path, &sub.symtab, sub.has_expr, sub.ctx)?;
        let mut state = env_params::StepState::new(sub, i, st.step, path, symtab, Vec::new());
        if !let_errors.is_empty() {
            // A `let` an entry reads failed: the entries cannot be
            // resolved, so the Step's selection fails with the error (a
            // §7.4.1 step 2 error, which stops the Step), and the entries
            // are not evaluated.
            staged
                .at(Stage::Step2, i, staged::NO_SINGLE_INDEX)
                .errors
                .extend(let_errors);
            state.entries_failed = true;
        }
        take_job_creation_steps(sub, envs, &mut state, &mut staged, &mut warnings);
        warning_steps.resize(warnings.len(), Some(i));
        let mut shell = instantiate::step_shell(st.step)?;
        external::set_step_environments(sub, &mut shell, &mut state);
        subjects.push(shell);
        states.push(state);
    }
    env_params::report_shared_errors(sub, envs, &states, &mut staged);
    // The entered Environments' requirements, resolved for each Step and
    // combined with each other (RFC 0011 `<Environment>` item 5); the
    // Steps' own are combined with them in host selection.
    let mut kept = Vec::new();
    let requirements_resolved_for = host_requirements::combine_step_host_requirements(
        &mut subjects,
        sub,
        &mut states,
        &mut staged,
        Some(&mut kept),
    );
    // Each Step's selection carries its errors, so a Step whose `enableIf`
    // is decided `true` fails its enablement group with them and evaluates
    // nothing else.
    let mut by_step = staged.errors_by_step();
    let mut selections: Vec<job::EnvironmentSelection> = subjects
        .iter()
        .zip(kept)
        .zip(&states)
        .map(|((step, host), state)| job::EnvironmentSelection {
            entered_job_environments: step.entered_job_environments.clone(),
            environment_parameters: step.environment_parameters.clone(),
            host_requirements: host,
            wrap_layers: if state.stopped {
                Vec::new()
            } else {
                external::job_wrap_layers(sub, state)
            },
            errors: by_step
                .remove(&state.index)
                .unwrap_or_default()
                .into_iter()
                .map(|e| job::SelectionError {
                    path: e.path,
                    message: e.message,
                })
                .collect(),
            warnings: Vec::new(),
            model: sub.model_name().to_string(),
        })
        .collect();
    // Each selection's entry warnings, for the caller to report when it
    // applies a selection made later.
    for (w, step) in warnings.iter().zip(&warning_steps) {
        if let Some(sel) = step.and_then(|i| selections.get_mut(i)) {
            sel.warnings.push(job::SelectionError {
                path: w.path.clone(),
                message: w.message.clone(),
            });
        }
    }
    // For each subject, the entry of its Step when it is a top-level Step.
    let top_level: Vec<Option<usize>> = step_templates
        .iter()
        .map(|st| st.body_index.is_none().then_some(st.entry_index))
        .collect();

    let mut check_errors = crate::error::ValidationErrors::default();
    let own_discarded = std::cell::RefCell::new(Vec::new());
    let mut remaining_failed = vec![false; jt.steps.len()];
    let (mut built, aborted) = instantiate_steps_with_binding(
        jt,
        &sub.symtab,
        sub.has_expr,
        &sub.limits,
        sub.ctx,
        sub.budgets,
        &selections,
        &mut check_errors,
        &own_discarded,
        &mut remaining_failed,
    )?;
    // The Steps' collected errors are reported after the template-
    // validation-style checks of the Job Environments, at the Job
    // Template's paths.
    staged.at(Stage::Validation, 0, 0).errors.extend(
        check_errors
            .errors
            .into_iter()
            .map(|e| staged::prefixed(&sub.job_path, e)),
    );
    // Which subjects' selections were applied here: the top-level Steps
    // whose `enableIf` was decided `true`, including one whose group failed
    // later (its error is collected) or whose selection failed it. Every
    // other subject's errors are its own, for step input binding, and a
    // skipped Step's, or a Step's not reached before an abort, are dropped.
    let mut applied_at_creation = vec![false; top_level.len()];
    let mut not_applied = std::collections::HashSet::new();
    for (i, top) in top_level.iter().enumerate() {
        let applied = top.is_some_and(|e| match &built[e] {
            Some(binding::Built::Step(step)) => match &step.binding {
                job::StepBinding::Bound => true,
                job::StepBinding::PendingInputs(p) => p.enablement.is_known(),
                job::StepBinding::Skipped => false,
            },
            Some(binding::Built::Loop(_)) => false,
            None => aborted.as_ref().is_none_or(|a| a.applied[e]),
        });
        if applied {
            applied_at_creation[i] = true;
            continue;
        }
        not_applied.insert(i);
        if let Some(Some(binding::Built::Step(step))) = top.map(|e| &mut built[e]) {
            if let job::StepBinding::PendingInputs(p) = &mut step.binding {
                // A selection with nothing to apply is not stored, but one
                // with errors is.
                if !selections[i].is_empty() {
                    p.environment_selection = Some(selections[i].clone());
                }
            }
        }
    }
    staged.drop_steps(&not_applied);
    // Template Schemas §4 `CONTROL_FLOW` rule 3: after the selections and
    // groups made here, the evaluation once for the Job of each
    // Environment's `enableIf` and `hostRequirements` that no applied
    // selection evaluated or resolved, and of the Step Environments'
    // `enableIf` of each Step whose remaining group is not evaluated here.
    let for_job: Vec<env_params::ForJobStep<'_>> = step_templates
        .iter()
        .zip(&states)
        .zip(&top_level)
        .enumerate()
        .map(|(i, ((st, state), top))| env_params::ForJobStep {
            template: st.step,
            index: state.index,
            location: crate::template::validate_v2023_09::steps_scope::StepLocation::of(st),
            path: &state.path,
            applied: applied_at_creation[i],
            remaining_evaluated: top.is_some_and(|e| match &built[e] {
                Some(binding::Built::Step(step)) => remaining_decided(step),
                Some(binding::Built::Loop(_)) => false,
                None => remaining_failed[e],
            }),
        })
        .collect();
    env_params::evaluate_enable_ifs_for_job_with_control_flow(sub, envs, &for_job, &mut staged);
    for (e, resolved_for) in requirements_resolved_for.iter().enumerate() {
        if !resolved_for.iter().any(|&s| applied_at_creation[s]) {
            host_requirements::requirements_once_for_job(
                sub,
                e,
                host_requirements::CONTROL_FLOW_REQUIREMENTS_FOR_THE_JOB_NOTE,
                &mut staged,
            );
        }
    }
    // An abort is reported with every error found before it: the Job
    // Environments' and the Steps' collected errors, and the selection
    // errors of the Steps whose selections were applied. It is filed with
    // its own Step's errors. An abort that is not a validation error is
    // reported alone.
    if let Some(aborted) = aborted {
        match aborted.error {
            ModelError::ModelValidation(ve) => {
                // A Step stopped by a §7.4.1 step 2–4 error has its later
                // errors left out by `finish`; the abort is reported
                // anyway.
                let subject = if staged.stopped(aborted.subject) {
                    staged::NO_SINGLE_INDEX
                } else {
                    aborted.subject
                };
                staged
                    .at(Stage::Step8, subject, staged::NO_SINGLE_INDEX)
                    .errors
                    .extend(
                        ve.errors
                            .into_iter()
                            .map(|e| staged::prefixed(&sub.job_path, e)),
                    );
            }
            other => return Err(other),
        }
        staged.finish(sub.model_name())?;
        return Err(ModelError::DecodeValidation(
            "internal error: an aborted job creation reported no error".to_string(),
        ));
    }
    staged.finish(sub.model_name())?;

    // Each Step's own discarded host requirements come first (§3.3).
    let mut own_by_name: std::collections::HashMap<String, Vec<host_requirements::Discarded>> =
        own_discarded.into_inner().into_iter().collect();
    let mut environment_statuses = Vec::new();
    let mut discarded_host_requirements = Vec::new();
    for ((i, top), state) in top_level.iter().enumerate().zip(states) {
        let Some(entry) = top else {
            continue;
        };
        if !applied_at_creation[i] {
            environment_statuses.push(StepEnvironmentStatuses::default());
            discarded_host_requirements.push(Vec::new());
            continue;
        }
        let (mut statuses, env_discarded) = external::step_statuses(sub, state);
        // The selection leaves the Step Environments' `enableIf` to the
        // Step's remaining group (RFC 0011 `<Environment>` item 4). Where
        // that group was evaluated here, report what it decided; where it
        // was not, the Step Environments are not decided, so they are left
        // out.
        if let Some(binding::Built::Step(step)) = &built[*entry] {
            let decided = remaining_decided(step);
            let entered: Vec<&str> = step
                .step_environments
                .iter()
                .flatten()
                .map(|e| e.name.as_str())
                .collect();
            statuses.environments.retain_mut(|s| {
                if s.scope != EnvironmentScope::Step {
                    return true;
                }
                s.status = if entered.contains(&s.name.as_str()) {
                    EnvironmentStatus::Entered
                } else {
                    EnvironmentStatus::Disabled
                };
                decided
            });
        }
        environment_statuses.push(statuses);
        let own = own_by_name
            .remove(&state_name(&step_templates, i))
            .unwrap_or_default()
            .into_iter()
            .map(|(kind, name)| DiscardedHostRequirement {
                environment: None,
                kind: kind.into(),
                name,
            });
        discarded_host_requirements.push(own.chain(env_discarded).collect());
    }

    let mut steps = Vec::new();
    let mut loops = Vec::new();
    for entry in built {
        match entry {
            Some(binding::Built::Step(step)) => steps.push(step),
            Some(binding::Built::Loop(job_loop)) => loops.push(job_loop),
            None => {
                return Err(ModelError::DecodeValidation(
                    "internal error: a step was skipped without a recorded error".to_string(),
                ))
            }
        }
    }
    // Each loop's body Steps' selections, for their instances.
    let mut body_selections: std::collections::HashMap<usize, Vec<job::EnvironmentSelection>> =
        std::collections::HashMap::new();
    for (st, sel) in step_templates.iter().zip(selections) {
        if st.body_index.is_some() {
            body_selections.entry(st.entry_index).or_default().push(sel);
        }
    }
    for job_loop in &mut loops {
        let selections = body_selections
            .remove(&job_loop.entry_index)
            .unwrap_or_default();
        // None when no body Step has one to apply.
        if selections.iter().any(|s| !s.is_empty()) {
            job_loop.body_environment_selections = selections;
        }
    }

    // CONTROL_FLOW (RFC 0011 §Job outputs item 1): every job output whose
    // inputs are concrete now is evaluated, and a failure fails Job
    // creation, as an invalid job parameter value does.
    let outputs =
        job_outputs::evaluate_at_creation(jt, sub.ctx, &sub.symtab, &steps, &loops, sub.budgets)
            .map_err(|e| binding::for_submission(e, !sub.attached.is_empty()))?;

    let mut job = sub.job(Vec::new());
    let environments = external::combined_environments(sub, job.job_environments.take());
    check_caller_limits(&steps, Some(&environments), false, sub.ctx)?;
    // Every Step's script and Step Environments as written, top-level and
    // a loop's body Steps alike (RFC 0013 §Limits item 3): a body Step's
    // instances share its script, and whether one of its Step Environments
    // is enabled can differ per iteration, so a Step Environment counts
    // whether or not it is disabled, for every Step, and the limit does not
    // depend on when an `enableIf` is decided.
    if sub.ctx.caller_limits.max_step_script_size.is_some()
        || sub.ctx.caller_limits.max_environment_size.is_some()
    {
        let all: Vec<job::Step> = step_templates
            .iter()
            .map(|st| instantiate::step_shell(st.step))
            .collect::<Result<_, _>>()?;
        check_caller_limits(&all, None, false, sub.ctx)?;
    }
    // A warning about a Step's entry is part of its Environment selection
    // (RFC 0011 `<Environment>` item 3, Template Schemas §3.2.1 items 1
    // and 2), so it is reported only for a Step whose selection is applied
    // here; one about an attachment is reported whatever the Steps'
    // `enableIf`.
    let warnings: Vec<_> = warnings
        .into_iter()
        .zip(warning_steps)
        .filter(|(_, step)| {
            step.is_none_or(|i| applied_at_creation.get(i).copied().unwrap_or(false))
        })
        .map(|(w, _)| w)
        .collect();
    job.steps = steps;
    job.loops = loops;
    job.outputs = outputs;
    job.job_environments = (!environments.is_empty()).then_some(environments);
    Ok(CreatedJob {
        job,
        environment_documents: sub.candidates.iter().map(|c| c.document.clone()).collect(),
        warnings,
        environment_statuses,
        discarded_host_requirements,
    })
}

/// The name of subject `i`'s Step.
fn state_name(step_templates: &[crate::template::StepTemplateRef<'_>], i: usize) -> String {
    step_templates[i].step.name.clone()
}

/// `create_job`'s Steps and loops under `CONTROL_FLOW` (RFC 0011 §When groups
/// are evaluated, RFC 0013 §Loop binding): every Step and loop is bound as far
/// as the values concrete at job creation allow, in dependency order so that
/// a producer skipped or with known Tasks makes its symbols concrete for the
/// entries that read them. Returns each entry of the template's `steps`, in
/// template order: `None` for a Step whose group failed with an error
/// collected into `check_errors`.
///
/// `selections` holds each Step's Environment selection, index for index
/// with [`JobTemplate::step_templates`]; a top-level Step applies its own
/// once its `enableIf` is `true` (RFC 0011 `<Environment>` item 3). Their
/// errors are not reported here: job creation reports those of the Steps
/// that apply them.
///
/// A Step group failure that is a step `let` error or a remaining-group check
/// error is collected into `check_errors` with the other Steps' errors, in
/// template order; any other Step group failure, and every loop group
/// failure, aborts at once. The Task-count limits are checked as each Step's
/// Tasks become known. `remaining_failed[i]` is set for each entry not
/// built whose group of `stepEnvironments` and `script` fields was
/// evaluated and failed.
#[allow(clippy::too_many_arguments)]
fn instantiate_steps_with_binding(
    job_template: &JobTemplate,
    symtab: &SymbolTable,
    has_expr: bool,
    limits: &EffectiveLimits,
    ctx: &ValidationContext,
    budgets: EvalBudgets,
    selections: &[job::EnvironmentSelection],
    check_errors: &mut crate::error::ValidationErrors,
    own_discarded: &binding::OwnDiscarded,
    remaining_failed: &mut [bool],
) -> Result<(Vec<Option<binding::Built>>, Option<Aborted>), ModelError> {
    use crate::template::StepEntry;
    let n = job_template.steps.len();
    // Validation rejects a cycle; template order is a safe fallback.
    let order = crate::template::validate_v2023_09::step_dependency_order(&job_template.steps)
        .unwrap_or_else(|| (0..n).collect());
    // The index in `selections` of each top-level Step's entry.
    let mut flat_of_entry = vec![None; n];
    for (flat, st) in job_template.step_templates().enumerate() {
        if st.body_index.is_none() {
            flat_of_entry[st.entry_index] = Some(flat);
        }
    }
    let cx = binding::BindContext {
        jt: job_template,
        ctx,
        symtab,
        has_expr,
        limits,
        budgets,
        own_discarded: Some(own_discarded),
    };
    let mut built: Vec<Option<binding::Built>> = vec![None; n];
    let mut step_errors: Vec<crate::error::ValidationErrors> =
        (0..n).map(|_| Default::default()).collect();
    // u128, so the Job total is compared and reported exactly.
    let mut committed: u128 = 0;
    // Whether each entry not built applied its Environment selection
    // before it failed.
    let mut applied = vec![false; n];
    // Each built producer's `TaskParam` lists, built once for all of its
    // consumers.
    let mut task_params = job::StepInputs::new();
    let memory = ctx.caller_limits.max_eval_memory_bytes;
    for i in order {
        match &job_template.steps[i] {
            StepEntry::Step(st) => {
                let mut site = binding::StepSite::top(job_template, i)?;
                site.selection = flat_of_entry[i].and_then(|f| selections.get(f));
                let inputs = binding::step_creation_inputs(
                    job_template,
                    st,
                    &built,
                    &mut task_params,
                    memory,
                )?;
                match binding::bind_step(&cx, &site, None, &inputs, committed) {
                    Ok(step) => {
                        if let Some(tasks) = step.tasks_known() {
                            committed += u128::from(tasks);
                        }
                        built[i] = Some(binding::Built::Step(step));
                    }
                    Err(binding::GroupFailure {
                        group,
                        failure: binding::Failure::Collected(errors),
                        evaluated,
                    }) => {
                        applied[i] = true;
                        remaining_failed[i] =
                            evaluated && group == job::MaterializationGroup::Remaining;
                        step_errors[i] = errors;
                    }
                    // Its errors are in the caller's selection errors.
                    Err(binding::GroupFailure {
                        failure: binding::Failure::Selection(_),
                        ..
                    }) => applied[i] = true,
                    Err(binding::GroupFailure {
                        group,
                        failure: binding::Failure::Abort(error),
                        ..
                    }) => {
                        applied[i] = group != job::MaterializationGroup::Enablement;
                        remaining_failed[i] = group == job::MaterializationGroup::Remaining;
                        let subject = flat_of_entry[i].unwrap_or(staged::NO_SINGLE_INDEX);
                        for errors in step_errors {
                            check_errors.errors.extend(errors.errors);
                        }
                        return Ok((
                            built,
                            Some(Aborted {
                                error,
                                applied,
                                subject,
                            }),
                        ));
                    }
                }
            }
            StepEntry::Loop(l) => {
                let inputs =
                    loops::loop_creation_inputs(job_template, l, &built, &mut task_params, memory)?;
                match loops::bind_loop(&cx, i, l, None, &inputs) {
                    Ok(job_loop) => built[i] = Some(binding::Built::Loop(job_loop)),
                    Err(binding::GroupFailure {
                        failure: binding::Failure::Abort(error) | binding::Failure::Selection(error),
                        ..
                    }) => {
                        for errors in step_errors {
                            check_errors.errors.extend(errors.errors);
                        }
                        return Ok((
                            built,
                            Some(Aborted {
                                error,
                                applied,
                                subject: staged::NO_SINGLE_INDEX,
                            }),
                        ));
                    }
                    Err(binding::GroupFailure {
                        failure: binding::Failure::Collected(errors),
                        ..
                    }) => step_errors[i] = errors,
                }
            }
        }
    }
    for errors in step_errors {
        check_errors.errors.extend(errors.errors);
    }
    Ok((built, None))
}

/// Whether job creation evaluated `step`'s remaining group (its
/// `stepEnvironments` and `script` fields): it is bound, or pending with
/// that group known.
fn remaining_decided(step: &job::Step) -> bool {
    match &step.binding {
        job::StepBinding::Bound => true,
        job::StepBinding::PendingInputs(p) => p.remaining.is_known(),
        job::StepBinding::Skipped => false,
    }
}

/// A Job creation that a Step's or a loop's failed group stopped: the
/// error, for each entry of the template's `steps` whether its Environment
/// selection was applied before then, and where to file the error.
struct Aborted {
    error: ModelError,
    applied: Vec<bool>,
    /// The index in [`JobTemplate::step_templates`] of the Step that
    /// aborted, to file its error with that Step's; `staged::NO_SINGLE_INDEX` for a
    /// loop.
    subject: usize,
}

/// §7.4.1 steps 2–7 for one Step. A Step with an error from steps 2–4 has
/// no fixed set of Environments, so steps 5–8 are not taken for it, at job
/// creation and before it ([`Submission::before_job_creation`]) alike; at job creation
/// its Step Environments' `enableIf`s are evaluated once for the Job
/// instead ([`env_params::evaluate_step_environment_enable_ifs_for_job`]).
pub(super) fn take_job_creation_steps<'a>(
    sub: &Submission<'_>,
    envs: &env_params::Environments<'a>,
    state: &mut env_params::StepState<'a>,
    staged: &mut StagedErrors,
    warnings: &mut Vec<SubmissionWarning>,
) {
    env_params::step2_entry_enable_ifs(sub, state, staged);
    env_params::step3_resolve_entries(envs, state, staged, warnings);
    env_params::step4_environment_set(envs, state, staged);
    state.stopped = staged.stopped(state.index);
    if state.stopped {
        // With CONTROL_FLOW, job creation makes this evaluation for every
        // Step whose remaining group it does not evaluate
        // (`env_params::evaluate_enable_ifs_for_job_with_control_flow`).
        if !sub.control_flow {
            env_params::evaluate_step_environment_enable_ifs_for_job(sub, envs, state, staged);
        }
    } else {
        env_params::step5_effective_values(sub, envs, state, staged);
        env_params::step6_enable_ifs_and_groups(sub, envs, state, staged);
        env_params::step7_value_checks(sub, envs, state, staged);
    }
}

/// One Environment of the Job, in the Job's Environment order: the
/// attached Environments, in the scheduler's order, then the Job
/// Template's `jobEnvironments` (§1.1 item 7). Its index in
/// [`Submission::candidates`] is its position in that order, under which
/// its errors are filed ([`staged`]).
pub(super) struct Candidate<'a> {
    /// The Environment as written.
    pub(super) environment: &'a Environment,
    /// The document that defines it.
    pub(super) document: job::Document,
    /// Its path, starting with its document (see [`Submission::job_path`]).
    pub(super) path: Vec<PathElement>,
    /// Its document's validation context: an attachment's own profile with
    /// the caller's limits, or the Job Template's `ctx`.
    pub(super) ctx: Cow<'a, ValidationContext>,
    /// Whether any field of the Environment, as written, mentions
    /// `EnvNames`, so that it may read `Job.EnvNames`. Only then is the
    /// list bound for its `enableIf`, its `hostRequirements` and the
    /// conversion of an attached one ([`Submission::env_names_scope`]), so
    /// the cost of those does not grow with the number of Environments
    /// times the length of the list, as for a Job Environment's
    /// carried-forward checks. A field reads the symbol only by naming it,
    /// so the test may bind it for an Environment that does not read it,
    /// never the other way.
    pub(super) mentions_env_names: bool,
}

/// Whether any field of `env`, as written, mentions `EnvNames`
/// ([`Candidate::mentions_env_names`]). The `Debug` text holds every field,
/// each expression and format string as its source.
fn mentions_env_names(env: &Environment) -> bool {
    format!("{env:?}").contains("EnvNames")
}

/// The base table of `env`'s carried-forward checks: `with_names`, its
/// document's table with `Job.EnvNames`, when a field those checks read
/// reads `Job.EnvNames`, else `without_names`, the same table without it.
/// So an Environment that does not read the list does not copy it, and
/// the checks of many Environments cost the same however long the list
/// is.
fn carried_forward_base<'t>(
    env: &Environment,
    with_names: &'t SymbolTable,
    without_names: &'t SymbolTable,
) -> &'t SymbolTable {
    if instantiate::reads_symbol(env, "Job.EnvNames") {
        with_names
    } else {
        without_names
    }
}

/// The carried-forward resolved-value checks of Environment `c` (see
/// `specs/model/job-creation.md`, "Resolved-value checks on carried-forward
/// fields"), under its document's context, with its `let` bindings
/// evaluated when that context enables `EXPR`. `base` is the table its
/// TEMPLATE-scope fields resolve in, which its session-scope check table
/// is built on; failures go to `errors` at `c`'s paths.
fn check_environment_carried_forward(
    c: &Candidate<'_>,
    base: &SymbolTable,
    errors: &mut crate::error::ValidationErrors,
) -> Result<(), ModelError> {
    let env_symtab = instantiate::build_env_check_symtab(
        c.environment,
        base,
        None,
        c.ctx.profile.has_extension(ModelExtension::Expr),
        &c.ctx,
        &c.path,
        errors,
    )?;
    crate::template::validate_v2023_09::format_strings::check_carried_forward_environment(
        c.environment,
        &env_symtab,
        base,
        &c.ctx,
        &c.path,
        errors,
    );
    Ok(())
}

/// The Environments of a Job made from `job_template` and `attached`
/// under `ctx`, whose paths into the Job Template start with `job_path`.
pub(super) fn candidates<'a>(
    job_template: &'a JobTemplate,
    attached: &'a [AttachedEnvironmentTemplate<'a>],
    job_path: &[PathElement],
    ctx: &'a ValidationContext,
) -> Vec<Candidate<'a>> {
    let docs = external::Documents { attached };
    attached
        .iter()
        .enumerate()
        .map(|(doc, att)| Candidate {
            mentions_env_names: mentions_env_names(att.template.environment()),
            environment: att.template.environment(),
            document: job::Document::environment_template(doc, att.label),
            path: path_field(&docs.path(Some(doc)), "environment"),
            ctx: Cow::Owned(
                att.template
                    .default_validation_context()
                    .with_caller_limits(ctx.caller_limits.clone()),
            ),
        })
        .chain(
            job_template
                .job_environments
                .iter()
                .flatten()
                .enumerate()
                .map(|(k, env)| Candidate {
                    mentions_env_names: mentions_env_names(env),
                    environment: env,
                    document: job::Document::JobTemplate,
                    path: path_index(&path_field(job_path, "jobEnvironments"), k),
                    ctx: Cow::Borrowed(ctx),
                }),
        )
        .collect()
}

/// One job creation's inputs and what is derived from them once, before
/// §7.4.1's steps: the documents, the three symbol tables, and the
/// Environments of the Job ([`Candidate`]).
pub(super) struct Submission<'a> {
    pub(super) job_template: &'a JobTemplate,
    /// The attached Environment Templates, in the scheduler's order.
    pub(super) attached: &'a [AttachedEnvironmentTemplate<'a>],
    job_parameter_values: &'a JobParameterValues,
    /// The Job Template's parameter names, in definition order.
    parameter_order: Vec<String>,
    pub(super) ctx: &'a ValidationContext,
    /// The prefix of every path into the Job Template: `JobTemplate` when
    /// Environment Templates are attached, and empty when none is, so that
    /// every error path starts with its document from the start.
    pub(super) job_path: Vec<PathElement>,
    /// The resolved `Job.Name`.
    pub(super) job_name: String,
    /// The Job Template's TEMPLATE scope (§7.3.1): the Job Parameters,
    /// with `EXPR` `Job.Name`, and with `ENV_PARAMS` `Job.EnvNames`.
    pub(super) symtab: SymbolTable,
    /// [`symtab`](Self::symtab) without `Job.EnvNames`: the base of a Job
    /// Environment's carried-forward checks when its fields do not read it,
    /// so the checks of Environments that do not read it cost the same
    /// however many Job Environments there are.
    env_check_symtab: SymbolTable,
    /// The table `default`s resolve in: the Job Parameters and `Job.Name`,
    /// without `Job.EnvNames` (§4.5 item 1, §7.3.2).
    pub(super) default_symtab: SymbolTable,
    /// [`default_symtab`](Self::default_symtab) with `Job.EnvNames`: the
    /// table an attached Environment's own `enableIf` resolves in before
    /// its `Env.*` symbols (§7.3.2), and an attachment that lists `EXPR` is
    /// converted with.
    pub(super) expr_symtab: SymbolTable,
    /// The Environments of the Job, in the Job's Environment order.
    pub(super) candidates: Vec<Candidate<'a>>,
    /// Whether `ctx` enables `EXPR`.
    pub(super) has_expr: bool,
    /// Whether the template itself lists `EXPR`, which decides how a
    /// numeric range list element resolves
    /// (`TaskParameterType::range_list_item_target`). Taken from the
    /// template, as template validation takes it, not from `ctx`, which may
    /// enable extensions the template does not declare: a template's
    /// element must resolve the way it was validated.
    pub(super) template_expr: bool,
    /// Whether the Job Template lists `ENV_PARAMS`.
    pub(super) lists_env_params: bool,
    /// Whether the Job Template lists `CONTROL_FLOW`. Keyed on the
    /// template's own extensions, not the context's: a template that does
    /// not list it keeps the behavior without it (RFC 0011 Technical
    /// Requirement 1).
    pub(super) control_flow: bool,
    pub(super) limits: EffectiveLimits,
    pub(super) budgets: EvalBudgets,
    /// `None` at job creation; for `check_environment_templates`, what is
    /// known before any Job Parameter value is, which §7.4.1's steps read
    /// in place of the values.
    pub(super) known: Option<env_params::KnownInputs>,
}

impl Submission<'_> {
    /// The table Environment `c` resolves in where `Job.EnvNames` and the
    /// Job Parameters' defaults' scope apply (its `enableIf` for an
    /// attached one, its `hostRequirements`, and the conversion of an
    /// attached one): [`expr_symtab`](Self::expr_symtab) when the
    /// Environment may read `Job.EnvNames`, else
    /// [`default_symtab`](Self::default_symtab), which differs from it only
    /// by that symbol.
    pub(super) fn env_names_scope(&self, c: usize) -> &SymbolTable {
        if self.candidates[c].mentions_env_names {
            &self.expr_symtab
        } else {
            &self.default_symtab
        }
    }
}

impl<'a> Submission<'a> {
    /// Check `ctx` and the Job Parameter values, resolve `Job.Name`, build
    /// the symbol tables and the candidates, and file the Job Environments'
    /// carried-forward checks in `staged` ([`Stage::Validation`]).
    fn new(
        job_template: &'a JobTemplate,
        attached: &'a [AttachedEnvironmentTemplate<'a>],
        job_parameter_values: &'a JobParameterValues,
        ctx: &'a ValidationContext,
        staged: &mut StagedErrors,
    ) -> Result<Self, ModelError> {
        check_context_compatible(job_template, ctx)?;
        // A RANGE_EXPR value is a `range_expr`, whose spelling as submitted
        // is not known here, so only its canonical form is checked, and
        // only in a template that lists ENV_PARAMS (§2.10);
        // `preprocess_job_parameters` checks the value as written.
        let merged = parameters::merge_job_parameter_definitions(job_template, &[])?;
        for param in &merged {
            if let Some(jpv) = job_parameter_values.get(&param.name) {
                param.check_constraints(&jpv.value)?;
            }
        }
        let parameter_order = merged.into_iter().map(|p| p.name).collect();
        let limits = EffectiveLimits::from_context(ctx);
        let budgets = EvalBudgets::from_ctx(ctx);
        let has_expr = ctx.profile.has_extension(ModelExtension::Expr);

        let mut symtab = build_symbol_table(job_parameter_values)?;
        let job_name = resolve_job_name(job_template, &symtab, &limits, budgets)?;
        let mut default_symtab = symtab.clone();
        default_symtab.set("Job.Name", ExprValue::String(job_name.clone()))?;

        let job_path = if attached.is_empty() {
            Vec::new()
        } else {
            vec![PathElement::Field("JobTemplate".to_string())]
        };
        let candidates = candidates(job_template, attached, &job_path, ctx);
        // §7.4.1: the attached Environments are known first, so
        // `Job.EnvNames` is concrete before any TEMPLATE-scope expression.
        let env_names = external::env_names_value(
            &candidates
                .iter()
                .map(|c| c.environment.name.clone())
                .collect::<Vec<_>>(),
        );
        let mut expr_symtab = default_symtab.clone();
        expr_symtab.set("Job.EnvNames", env_names.clone())?;
        if has_expr {
            symtab.set("Job.Name", ExprValue::String(job_name.clone()))?;
        }
        let env_check_symtab = symtab.clone();
        let lists_env_params = job_template
            .profile()
            .has_extension(ModelExtension::EnvParams);
        // §7.3.1, §7.4.1: concrete before any TEMPLATE-scope expression,
        // including a Step's `let` bindings.
        if binds_job_env_names(job_template) {
            symtab.set("Job.EnvNames", env_names.clone())?;
        }

        let sub = Self {
            job_template,
            attached,
            job_parameter_values,
            parameter_order,
            ctx,
            job_path,
            job_name,
            symtab,
            env_check_symtab,
            default_symtab,
            expr_symtab,
            candidates,
            has_expr,
            template_expr: job_template.profile().has_extension(ModelExtension::Expr),
            lists_env_params,
            control_flow: job_template
                .profile()
                .has_extension(ModelExtension::ControlFlow),
            limits,
            budgets,
            known: None,
        };
        sub.check_job_environments_carried_forward(staged.at(Stage::Validation, 0, 0))?;
        Ok(sub)
    }

    /// The Submission `check_environment_templates` takes §7.4.1's steps
    /// over, before any Job Parameter value is known: `ctx` is the Job
    /// Template's own context with the caller's limits, every symbol table
    /// is empty, and each `enableIf` is what template validation knows.
    pub(super) fn before_job_creation(
        job_template: &'a JobTemplate,
        attached: &'a [AttachedEnvironmentTemplate<'a>],
        no_values: &'a JobParameterValues,
        ctx: &'a ValidationContext,
    ) -> Self {
        let job_path = if attached.is_empty() {
            Vec::new()
        } else {
            vec![PathElement::Field("JobTemplate".to_string())]
        };
        let candidates = candidates(job_template, attached, &job_path, ctx);
        let known = env_params::KnownInputs {
            enable_ifs: crate::template::validate_v2023_09::format_strings::known_enable_ifs(
                job_template,
                ctx,
            ),
            attached: attached
                .iter()
                .zip(&candidates)
                .map(|(a, c)| {
                    crate::template::validate_v2023_09::format_strings::known_environment_template_enable_if(
                        a.template, &c.ctx,
                    )
                })
                .collect(),
        };
        let lists = |e| job_template.profile().has_extension(e);
        Self {
            job_template,
            attached,
            job_parameter_values: no_values,
            parameter_order: Vec::new(),
            ctx,
            job_path,
            job_name: String::new(),
            symtab: SymbolTable::new(),
            env_check_symtab: SymbolTable::new(),
            default_symtab: SymbolTable::new(),
            expr_symtab: SymbolTable::new(),
            candidates,
            has_expr: lists(ModelExtension::Expr),
            template_expr: lists(ModelExtension::Expr),
            lists_env_params: lists(ModelExtension::EnvParams),
            control_flow: lists(ModelExtension::ControlFlow),
            limits: EffectiveLimits::from_context(ctx),
            budgets: EvalBudgets::from_ctx(ctx),
            known: Some(known),
        }
    }

    /// The model the error is for: `Submission` when Environment Templates
    /// are attached, else `JobTemplate`.
    pub(super) fn model_name(&self) -> &'static str {
        if self.attached.is_empty() {
            "JobTemplate"
        } else {
            "Submission"
        }
    }

    /// Re-run the carried-forward resolved-value checks of the Job
    /// Environments (and evaluate the `let` bindings feeding them) against
    /// check symbol tables where the Job Parameters are bound to their
    /// values. A violation template validation could only lower-bound is
    /// decidable here: fail at submission, not on the worker.
    fn check_job_environments_carried_forward(
        &self,
        errors: &mut crate::error::ValidationErrors,
    ) -> Result<(), ModelError> {
        for c in &self.candidates[self.attached.len()..] {
            let base = carried_forward_base(c.environment, &self.symtab, &self.env_check_symtab);
            check_environment_carried_forward(c, base, errors)?;
        }
        Ok(())
    }

    /// The carried-forward checks of
    /// [`check_job_environments_carried_forward`](Self::check_job_environments_carried_forward)
    /// for each attached Environment, under its own document's context
    /// ([`Candidate::ctx`]: its profile, so its own extensions, with the
    /// caller's limits), so that a value Template Schemas §7.4 says is
    /// known at job creation, such as a `FEATURE_BUNDLE_1` `timeout` that
    /// resolves to `0`, fails at submission as it does in a Job
    /// Environment, not on the worker. Its base table is
    /// [`default_symtab`](Self::default_symtab), the merged Job Parameters
    /// and `Job.Name`, which an attachment's TEMPLATE scope holds
    /// (§7.3.2), and [`expr_symtab`](Self::expr_symtab), which adds
    /// `Job.EnvNames`, only when a field it checks reads that, as for a
    /// Job Environment. Attachment `doc`'s errors are filed after the
    /// attachments' literal `default`s, under its own position
    /// (`1 + doc`), at its paths.
    fn check_attached_environments_carried_forward(
        &self,
        staged: &mut StagedErrors,
    ) -> Result<(), ModelError> {
        for (doc, c) in self.candidates[..self.attached.len()].iter().enumerate() {
            let base = carried_forward_base(c.environment, &self.expr_symtab, &self.default_symtab);
            check_environment_carried_forward(
                c,
                base,
                staged.at(Stage::Validation, staged::NO_SINGLE_INDEX, 1 + doc),
            )?;
        }
        Ok(())
    }

    /// `Job.parameters`: the entries given for the Job Template's
    /// parameters, in definition order, then the rest, such as those
    /// Environment Templates contribute, in byte-wise name order.
    /// `job_parameter_values` is a HashMap, so its iteration order can
    /// differ from one map to the next.
    fn parameters(&self) -> IndexMap<String, job::JobParameter> {
        let values = self.job_parameter_values;
        let defined: std::collections::HashSet<&str> =
            self.parameter_order.iter().map(String::as_str).collect();
        let mut others: Vec<_> = values
            .iter()
            .filter(|(name, _)| !defined.contains(name.as_str()))
            .collect();
        others.sort_unstable_by(|a, b| a.0.cmp(b.0));
        self.parameter_order
            .iter()
            .filter_map(|name| values.get_key_value(name))
            .chain(others)
            .map(|(name, pv)| {
                (
                    name.clone(),
                    job::JobParameter {
                        name: name.clone(),
                        param_type: pv.param_type,
                        value: pv.value.clone(),
                    },
                )
            })
            .collect()
    }

    /// The Job from the Job Template alone: without the attached
    /// Environments, and with no Step's `environment_statuses` set.
    fn job(&self, steps: Vec<job::Step>) -> job::Job {
        let jt = self.job_template;
        job::Job {
            name: self.job_name.clone(),
            description: jt.description.as_ref().map(|d| d.0.clone()),
            // Every entry has passed decode-time recognition; one that does
            // not parse (a directly-constructed JobTemplate bypassing
            // decode) is skipped, since decode is the single source of
            // truth for extension recognition.
            extensions: jt.extensions.as_ref().map(|exts| {
                exts.iter()
                    .filter_map(|e| std::str::FromStr::from_str(e.as_str()).ok())
                    .collect()
            }),
            parameters: self.parameters(),
            steps,
            loops: Vec::new(),
            job_environments: jt.job_environments.as_ref().map(|envs| {
                envs.iter()
                    .map(|e| instantiate::convert_environment_with_symtab(e, Some(&self.symtab)))
                    .collect()
            }),
            job_environment_documents: None,
            outputs: None,
        }
    }
}

/// Whether a Job's template scope binds `Job.EnvNames` (Template Schemas
/// §7.3.1): only for a Job Template that lists `ENV_PARAMS`, which lists
/// `EXPR`, since template validation rejects a reference without it. Job
/// creation ([`Submission`]) and every later evaluation on the Job, at step
/// input binding, in a loop, and of a Job output
/// ([`binding::job_symbol_table`]), bind it by this rule.
pub(super) fn binds_job_env_names(job_template: &JobTemplate) -> bool {
    job_template
        .profile()
        .has_extension(ModelExtension::EnvParams)
}

/// The context must be compatible with what the template declares: the
/// same revision, and at least the template's extensions enabled. Anything
/// less makes evaluation ambiguous (an error could be a context artifact
/// instead of a template defect), which is why evaluation errors can be
/// reported strictly.
fn check_context_compatible(
    job_template: &JobTemplate,
    ctx: &ValidationContext,
) -> Result<(), ModelError> {
    let template_profile = job_template.profile();
    // Unreachable until a second SpecificationRevision variant exists
    // (V2023_09 is the only one today, so both sides are always equal);
    // written now so revision coverage doesn't silently go missing when
    // one is added. No test can pin this error message until then.
    if ctx.profile.revision() != template_profile.revision() {
        return Err(ModelError::Compatibility(format!(
            "create_job requires a context matching the template's specification revision: \
             the template is {}, but the context is {}.",
            template_profile.revision(),
            ctx.profile.revision(),
        )));
    }
    // Iterate the template's own extension set rather than
    // `ModelExtension::ALL`: exhaustive by construction, so a future
    // variant omitted from `ALL` cannot escape the check. Sorted so the
    // message is deterministic (the set is a HashSet).
    let mut missing: Vec<&str> = template_profile
        .extensions()
        .iter()
        .filter(|e| !ctx.profile.has_extension(**e))
        .map(|e| e.as_str())
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        return Err(ModelError::Compatibility(format!(
            "create_job requires a context enabling every extension the template declares: \
             missing {}. An application that does not support an extension should reject \
             the template at decode via its supported-extensions list.",
            missing.join(", "),
        )));
    }
    Ok(())
}

/// Resolve the Job Template's `name` in `symtab` and check it (§1.1.1).
fn resolve_job_name(
    job_template: &JobTemplate,
    symtab: &SymbolTable,
    limits: &EffectiveLimits,
    budgets: EvalBudgets,
) -> Result<String, ModelError> {
    // Required string field (§1.1.1): a single whole-field expression
    // resolves with target type `string` (Expression Language §1.3.2), so
    // `null` and list values are errors rather than display renderings.
    let job_name = job_template
        .name
        .resolve_with(
            symtab,
            &budgets
                .fs_options()
                .with_target_type(&openjd_expr::ExprType::STRING),
        )
        .map(|v| match v {
            ExprValue::String(s) => s,
            other => other.to_display_string(),
        })
        .map_err(|e| ModelError::FormatStringError {
            message: format!("Failed to resolve job name: {e}"),
            input: Some(job_template.name.raw().to_string()),
            start: None,
            end: None,
            source: Some(e),
        })?;

    if job_name.chars().count() > limits.max_job_name_len {
        return Err(ModelError::DecodeValidation(format!(
            "Job name exceeds maximum length of {} characters (got {})",
            limits.max_job_name_len,
            job_name.chars().count()
        )));
    }
    // §1.1.1 minimum length 1: the raw-text pass rejects an empty literal,
    // but an interpolated name is only known here.
    if job_name.is_empty() {
        return Err(ModelError::DecodeValidation(
            "Job name must not resolve to an empty string".to_string(),
        ));
    }
    // §1.1.1 forbids control (Cc) characters in the resolved name. The
    // raw-text pass rejects control characters in the literal text, and
    // the format-string pass checks the resolved value when the name is
    // fully static — but a control character introduced by an
    // interpolated value is only known here.
    if job_name.chars().any(char::is_control) {
        return Err(ModelError::DecodeValidation(
            "Job name must not contain control characters".to_string(),
        ));
    }
    Ok(job_name)
}

/// The caller limits (`ctx.caller_limits`): each Step's task count and the
/// total across all steps (when `check_task_count`; with `CONTROL_FLOW`
/// they are checked as each Step's Tasks become known), each step script's
/// size, and each Environment's size (JSON-encoded bytes), every Step's
/// Step Environments before the Job Environments. The first one exceeded is
/// the error; a value equal to its limit is within it.
pub(super) fn check_caller_limits(
    steps: &[job::Step],
    job_environments: Option<&[job::Environment]>,
    check_task_count: bool,
    ctx: &ValidationContext,
) -> Result<(), ModelError> {
    let limits_set = ctx.caller_limits.max_task_count.is_some()
        || ctx.caller_limits.max_step_task_count.is_some();
    if check_task_count && limits_set {
        // u128: each step's count is a u64, so the sum cannot overflow, and
        // the total is compared and reported exactly.
        let mut total: u128 = 0;
        for step in steps {
            let step_tasks = step
                .parameter_space
                .as_ref()
                .map(|ps| {
                    crate::job::step_param_space::StepParameterSpaceIterator::new_with_chunk_override(ps, Some(1))
                        // `len` is an exact u64 on every target.
                        .map(|iter| iter.len())
                })
                .transpose()?
                .unwrap_or(1); // Steps without a parameter space have 1 task
            binding::check_step_task_count(ctx, &step.name, step_tasks)?;
            total += u128::from(step_tasks);
        }
        if let Some(max_task_count) = ctx
            .caller_limits
            .max_task_count
            .filter(|max| total > u128::from(*max))
        {
            return Err(ModelError::ModelValidation(
                crate::error::ValidationErrors::single(format!(
                    "Total task count ({total}) exceeds caller limit of {max_task_count}."
                )),
            ));
        }
    }
    if let Some(max) = ctx.caller_limits.max_step_script_size {
        for step in steps {
            let size = serde_json::to_string(&step.script)
                .map(|s| s.len())
                .unwrap_or(0);
            if size > max {
                return Err(ModelError::ModelValidation(
                    crate::error::ValidationErrors::single(format!(
                        "Step '{}' script size ({size} bytes) exceeds caller limit of {max} bytes.",
                        step.name
                    )),
                ));
            }
        }
    }
    if let Some(max) = ctx.caller_limits.max_environment_size {
        let all_envs = steps
            .iter()
            .flat_map(|s| s.step_environments.iter().flatten())
            .chain(job_environments.into_iter().flatten());
        for env in all_envs {
            let size = serde_json::to_string(env).map(|s| s.len()).unwrap_or(0);
            if size > max {
                return Err(ModelError::ModelValidation(
                    crate::error::ValidationErrors::single(format!(
                        "Environment '{}' size ({size} bytes) exceeds caller limit of {max} bytes.",
                        env.name
                    )),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(variables: serde_json::Value) -> crate::template::EnvironmentTemplate {
        crate::decode_environment_template(
            serde_json::json!({
                "specificationVersion": "environment-2023-09",
                "extensions": ["ENV_PARAMS", "EXPR"],
                "environment": {"name": "E", "variables": variables},
            }),
            Some(&["ENV_PARAMS", "EXPR"]),
            &crate::CallerLimits::default(),
        )
        .unwrap()
    }

    /// Only an Environment whose checked fields read `Job.EnvNames` gets
    /// the table with the list (`carried_forward_base`).
    #[test]
    fn only_an_environment_that_reads_job_env_names_gets_the_list() {
        let with_names = SymbolTable::new();
        let without_names = SymbolTable::new();
        let reads = environment(serde_json::json!({"V": "{{ Job.EnvNames[0] }}"}));
        let base = carried_forward_base(reads.environment(), &with_names, &without_names);
        assert!(std::ptr::eq(base, &with_names));
        let does_not = environment(serde_json::json!({"V": "EnvNames"}));
        let base = carried_forward_base(does_not.environment(), &with_names, &without_names);
        assert!(std::ptr::eq(base, &without_names));
    }
}
