// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Job creation: parameter preprocessing and template instantiation.
//!
//! Mirrors Python `_create_job.py` and `_merge_job_parameter.py`.

mod composition;
mod env_params;
mod external;
mod host_requirements;
mod instantiate;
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

use staged::{Stage, StagedErrors};

// Re-exports — preserve the existing public API
pub use external::{
    check_environment_templates, known_environment_statuses, known_service_environment_statuses,
    AttachedEnvironmentTemplate, SubmissionWarning,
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
/// paths, with every other error. The one exception is the `SERVICE` (RFC
/// 0009) requirement matching, which relates the Job Template to the
/// Services of the attachments: `create_job` does not match
/// `externalServices` entries (a Job Template that requires an external
/// Service creates a Job without one, §1.2.2 item 2), so the Job's
/// [`requirement_bindings`](job::Job::requirement_bindings) are empty.
pub fn create_job(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
) -> Result<job::Job, ModelError> {
    create_job_for_submission(job_template, &[], job_parameter_values, ctx, false)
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
/// With `SERVICE` (RFC 0009) every Service of the combined Job (the
/// attachments' `services` first, then the Job Template's) selects
/// Environments as a Step does, gets its combined host requirements, and
/// gets its scope over the combined Job; the Job Template's
/// `externalServices` are matched to the attached Services first, and a
/// failure there is reported alone (§1.2.2 item 2). See
/// `specs/model/job-creation.md`, "Services (SERVICE)".
pub fn create_job_with_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
) -> Result<job::Job, ModelError> {
    create_job_for_submission(job_template, attached, job_parameter_values, ctx, true)
}

/// [`create_job_with_environment_templates`], and with `match_requirements`
/// false [`create_job`]: the Job Template alone is not a submission for the
/// RFC 0009 requirement matching (§1.2.2 item 2), which relates its
/// `externalServices` to the Services of the attached Environment
/// Templates.
fn create_job_for_submission(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    match_requirements: bool,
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
        attached: external::Attachments::new(&sub, &mut attachment_errors, &mut warnings),
        job: job_envs,
    };
    // RFC 0009: the Job Template's Services are instantiated before the
    // Steps, in pass 8's order, but take §7.4.1's steps after them, so that
    // a decision they share with the Steps names the Steps first.
    let services = instantiate::instantiate_job_services(&sub, &mut staged)?;
    let mut steps = Vec::with_capacity(job_template.steps.len());
    let mut states = Vec::with_capacity(job_template.steps.len() + services.len());
    for (index, st) in job_template.steps.iter().enumerate() {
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
    let service_count = services.len();
    let mut own_services = Vec::with_capacity(service_count);
    for (service, mut state) in services.into_iter().flatten() {
        take_job_creation_steps(&sub, &envs, &mut state, &mut staged, &mut warnings);
        // The Service keeps the symbols it references, set by
        // `instantiate_service`; its template scope is not needed after
        // §7.4.1's steps.
        state.symtab = openjd_expr::SymbolTable::new();
        own_services.push(service);
        states.push(state);
    }
    // A Step or Service whose `let` binding failed cannot be instantiated,
    // so the attachments are not applied: the others get only §7.4.1 step
    // 2, and the errors so far are reported.
    if steps.len() < job_template.steps.len() || own_services.len() < service_count {
        staged.discard_after(Stage::Step2);
        staged.finish(sub.model_name())?;
        return Err(ModelError::DecodeValidation(
            "internal error: a step or Service was skipped without a recorded error".to_string(),
        ));
    }
    // Template Schemas §1.2.2 item 2, against the attached Services: a
    // failure is reported alone.
    let bindings = if match_requirements {
        external::check_services(job_template.external_services(), attached, &sub.job_path)?
    } else {
        Vec::new()
    };
    staged
        .at(Stage::Validation, staged::NO_SINGLE_INDEX, 0)
        .errors
        .extend(attachment_errors.errors);
    let external =
        external::AttachedServices::new(&sub, &envs.attached, &mut staged, &mut warnings)?;
    sub.check_attached_environments_carried_forward(&mut staged)?;
    env_params::report_shared_errors(&envs, &states, &mut staged);
    let job = sub.job(steps, own_services);
    external::created_job(&sub, &envs, job, states, external, staged, bindings)
}

/// §7.4.1 steps 2–7 for one Step or Service (Template Schemas §3.2, the
/// paragraph before constraint 10), among the Environments `envs` offers
/// it. One with an error from steps 2–4 has no fixed set of Environments,
/// so steps 5–8 are not taken for it, at job creation and before it
/// ([`Submission::before_job_creation`]) alike; at job creation a Step's
/// Step Environments' `enableIf`s are evaluated once for the Job instead
/// ([`env_params::evaluate_step_environment_enable_ifs_for_job`]).
pub(super) fn take_job_creation_steps<'a>(
    sub: &Submission<'_>,
    envs: &dyn env_params::EnvironmentChoices<'a>,
    state: &mut env_params::EntityState<'a>,
    staged: &mut StagedErrors,
    warnings: &mut Vec<SubmissionWarning>,
) {
    take_job_creation_steps_2_to_4(sub, envs, state, staged, warnings);
    take_job_creation_steps_5_to_7(sub, envs, state, staged);
}

/// §7.4.1 steps 2–4 of [`take_job_creation_steps`], which set
/// [`stopped`](env_params::EntityState::stopped).
pub(super) fn take_job_creation_steps_2_to_4<'a>(
    sub: &Submission<'_>,
    envs: &dyn env_params::EnvironmentChoices<'a>,
    state: &mut env_params::EntityState<'a>,
    staged: &mut StagedErrors,
    warnings: &mut Vec<SubmissionWarning>,
) {
    env_params::step2_entry_enable_ifs(sub, state, staged);
    env_params::step3_resolve_entries(envs, state, staged, warnings);
    env_params::step4_environment_set(envs, state, staged);
    state.stopped = staged.stopped(state.index);
}

/// §7.4.1 steps 5–7 of [`take_job_creation_steps`], for an entity that is not
/// [`stopped`](env_params::EntityState::stopped); for a stopped Step, its
/// Step Environments' `enableIf`s evaluated once for the Job
/// ([`env_params::evaluate_step_environment_enable_ifs_for_job`]). An Environment Template's
/// Service files their errors apart from those of steps 2–4, since they are
/// reported only when it is used (`external`).
pub(super) fn take_job_creation_steps_5_to_7<'a>(
    sub: &Submission<'_>,
    envs: &dyn env_params::EnvironmentChoices<'a>,
    state: &mut env_params::EntityState<'a>,
    staged: &mut StagedErrors,
) {
    if state.stopped {
        env_params::evaluate_step_environment_enable_ifs_for_job(sub, envs, state, staged);
    } else {
        env_params::step5_effective_values(sub, envs, state, staged);
        env_params::step6_enable_ifs_and_groups(sub, envs, state, staged);
        env_params::step7_value_checks(envs, state, staged);
    }
}

/// One Environment of the Job, in the Job's Environment order: the
/// attached Environments, in the scheduler's order, then the Job
/// Template's `jobEnvironments` (§1.1 item 7). Its index in
/// [`Submission::candidates`] is its position in that order, under which
/// its errors are filed ([`staged`]). An attached Environment Template
/// that defines only `services` (RFC 0009) has none.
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
    /// carried-forward checks, which decide by the exact form of this test,
    /// `instantiate::reads_symbol` (`tests::reads_env_names_implies_mentions_env_names`
    /// pins that this one holds wherever that one does). A field reads the symbol only by naming
    /// it, so the test may bind it for an Environment that does not read
    /// it, never the other way.
    pub(super) mentions_env_names: bool,
    /// The index of the attached Environment Template that defines it;
    /// `None` for a Job Environment.
    pub(super) attachment: Option<usize>,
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
/// is built on, with the `Service.*` endpoints of `services` and
/// `requirements`, the inline Services and Service requirements of its
/// document that it lists in its `dependencies` (Template Schemas §9 scope
/// list item 4); failures go to `errors` at `c`'s paths.
fn check_environment_carried_forward<'s>(
    c: &Candidate<'_>,
    base: &SymbolTable,
    errors: &mut crate::error::ValidationErrors,
    services: impl Iterator<Item = &'s crate::template::Service>,
    requirements: impl IntoIterator<Item = &'s crate::template::ServiceRequirement>,
) -> Result<(), ModelError> {
    let env_symtab = instantiate::build_env_check_symtab(
        c.environment,
        base,
        c.ctx.profile.has_extension(ModelExtension::Expr),
        &c.ctx,
        &c.path,
        errors,
        services,
        requirements,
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

/// The validation context under which the content of the attached
/// Environment Template `att` resolves, at job creation and in
/// `check_environment_templates` alike: its own profile with the caller's
/// limits from `ctx`.
pub(super) fn attachment_context(
    att: &AttachedEnvironmentTemplate<'_>,
    ctx: &ValidationContext,
) -> ValidationContext {
    att.template
        .default_validation_context()
        .with_caller_limits(ctx.caller_limits.clone())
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
        .filter_map(|(doc, att)| {
            let environment = att.template.environment()?;
            Some(Candidate {
                mentions_env_names: mentions_env_names(environment),
                environment,
                document: job::Document::environment_template(doc, att.label),
                path: path_field(&docs.path(Some(doc)), "environment"),
                ctx: Cow::Owned(attachment_context(att, ctx)),
                attachment: Some(doc),
            })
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
                    attachment: None,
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
    /// How many of [`candidates`](Self::candidates) are attached
    /// Environments, which come first: the attachments less those that
    /// define only `services` (RFC 0009).
    pub(super) attached_envs: usize,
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
        let attached_envs = attached_env_count(&candidates);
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
        // including a Step's `let` bindings. Template validation rejects a
        // reference without ENV_PARAMS, which lists EXPR, so it is bound only
        // then.
        if lists_env_params {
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
            attached_envs,
            has_expr,
            template_expr: job_template.profile().has_extension(ModelExtension::Expr),
            lists_env_params,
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
        let attached_envs = attached_env_count(&candidates);
        let known = env_params::KnownInputs {
            enable_ifs: crate::template::validate_v2023_09::format_strings::known_enable_ifs(
                job_template,
                ctx,
            ),
            attached: candidates[..attached_envs]
                .iter()
                .map(|c| {
                    crate::template::validate_v2023_09::format_strings::known_environment_template_enable_if(
                        attached[c.attachment.unwrap_or_default()].template, &c.ctx,
                    )
                })
                .collect(),
            attached_services: attached
                .iter()
                .map(|att| {
                    crate::template::validate_v2023_09::format_strings::known_environment_template_enable_ifs(
                        att.template,
                        &attachment_context(att, ctx),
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
            attached_envs,
            has_expr: lists(ModelExtension::Expr),
            template_expr: lists(ModelExtension::Expr),
            lists_env_params: lists(ModelExtension::EnvParams),
            limits: EffectiveLimits::from_context(ctx),
            budgets: EvalBudgets::from_ctx(ctx),
            known: Some(known),
        }
    }

    /// The document of attachment `doc`.
    pub(super) fn attachment_document(&self, doc: usize) -> job::Document {
        job::Document::environment_template(doc, self.attached[doc].label)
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
        for c in &self.candidates[self.attached_envs..] {
            let base = carried_forward_base(c.environment, &self.symtab, &self.env_check_symtab);
            let deps = c.environment.dependencies.as_deref();
            check_environment_carried_forward(
                c,
                base,
                errors,
                crate::template::listed_services(deps, self.job_template.services()),
                crate::template::listed_requirements(deps, self.job_template.external_services()),
            )?;
        }
        Ok(())
    }

    /// The carried-forward checks of
    /// [`check_job_environments_carried_forward`](Self::check_job_environments_carried_forward)
    /// for each attached Environment, with the endpoints of the Services of
    /// its own document it lists, under its own document's context
    /// ([`Candidate::ctx`]: its profile, so its own extensions, with the
    /// caller's limits), whatever extensions that document lists, so that
    /// a value Template Schemas §7.4 says is known at job creation, such as
    /// a `FEATURE_BUNDLE_1` `timeout` that resolves to `0`, or with
    /// `ENV_DAEMON` one of its daemon's format string numbers, fails at
    /// submission as it does in a Job Environment, not on the worker. Its
    /// base table is [`default_symtab`](Self::default_symtab), the merged
    /// Job Parameters and `Job.Name`, which an attachment's TEMPLATE scope
    /// holds (§7.3.2), and [`expr_symtab`](Self::expr_symtab), which adds
    /// `Job.EnvNames`, only when a field it checks reads that, as for a Job
    /// Environment. Attachment `doc`'s errors are filed after the
    /// attachments' literal `default`s, under its own position
    /// (`1 + doc`), at its paths.
    fn check_attached_environments_carried_forward(
        &self,
        staged: &mut StagedErrors,
    ) -> Result<(), ModelError> {
        for c in &self.candidates[..self.attached_envs] {
            // An attached Environment's candidate always names its document.
            let Some(doc) = c.attachment else { continue };
            let base = carried_forward_base(c.environment, &self.expr_symtab, &self.default_symtab);
            let deps = c.environment.dependencies.as_deref();
            check_environment_carried_forward(
                c,
                base,
                staged.at(Stage::Validation, staged::NO_SINGLE_INDEX, 1 + doc),
                crate::template::listed_services(deps, self.attached[doc].template.services()),
                std::iter::empty(),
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
    /// Environments and Services, and with no Step's or Service's
    /// `environment_statuses` set. `services` are the Job Template's own (RFC 0009).
    fn job(&self, steps: Vec<job::Step>, services: Vec<job::Service>) -> job::Job {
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
            job_environments: jt.job_environments.as_ref().map(|envs| {
                envs.iter()
                    .map(|e| instantiate::convert_environment_with_symtab(e, Some(&self.symtab)))
                    .collect()
            }),
            job_environment_documents: None,
            services: (!services.is_empty()).then_some(services),
            external_services: jt.external_services.as_ref().map(|reqs| {
                reqs.iter()
                    .map(|r| job::ServiceRequirement {
                        name: r.name.clone(),
                        ports: r
                            .ports
                            .iter()
                            .map(|p| job::ServiceRequirementPort {
                                name: p.name.clone(),
                                protocol: p.protocol,
                            })
                            .collect(),
                    })
                    .collect()
            }),
            requirement_bindings: Vec::new(),
        }
    }
}

/// How many of `candidates` are attached Environments: they come first.
fn attached_env_count(candidates: &[Candidate<'_>]) -> usize {
    candidates
        .iter()
        .take_while(|c| c.attachment.is_some())
        .count()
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

/// The caller limits (`ctx.caller_limits`): the total task count across
/// all steps, each step script's size, and each Environment's size
/// (JSON-encoded bytes), every Step's Step Environments before the Job
/// Environments. The first one exceeded is the error; a value equal to its
/// limit is within it.
pub(super) fn check_caller_limits(
    steps: &[job::Step],
    job_environments: Option<&[job::Environment]>,
    ctx: &ValidationContext,
) -> Result<(), ModelError> {
    if let Some(max_task_count) = ctx.caller_limits.max_task_count {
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
            total += u128::from(step_tasks);
        }
        if total > u128::from(max_task_count) {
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
        let base = carried_forward_base(reads.environment().unwrap(), &with_names, &without_names);
        assert!(std::ptr::eq(base, &with_names));
        let does_not = environment(serde_json::json!({"V": "EnvNames"}));
        let base =
            carried_forward_base(does_not.environment().unwrap(), &with_names, &without_names);
        assert!(std::ptr::eq(base, &without_names));
    }

    /// `instantiate::reads_symbol(env, "Job.EnvNames")`, which decides a Job
    /// Environment's carried-forward checks, implies
    /// [`mentions_env_names`], which decides the other places the list is
    /// bound: so the two never disagree on an Environment that reads it.
    /// One Environment per field that can read it, and one that does not.
    #[test]
    fn reads_env_names_implies_mentions_env_names() {
        let daemon = |name: &str, field: serde_json::Value| {
            let mut env = serde_json::json!({
                "name": name,
                "healthCheck": { "type": "STDOUT" },
                "script": { "actions": { "onDaemonRun": { "command": "s" } } }
            });
            for (k, v) in field.as_object().unwrap() {
                env[k] = v.clone();
            }
            env
        };
        let reads = "{{ len(Job.EnvNames) }}";
        let envs = vec![
            daemon(
                "R",
                serde_json::json!({ "restartPolicy": { "maxRestarts": reads } }),
            ),
            daemon(
                "RT",
                serde_json::json!({
                    "healthCheck": { "type": "STDOUT", "readinessTimeoutSeconds": reads }
                }),
            ),
            daemon(
                "HI",
                serde_json::json!({
                    "healthCheck": { "type": "STDOUT", "healthIntervalSeconds": reads }
                }),
            ),
            serde_json::json!({ "name": "V", "variables": { "N": reads } }),
            serde_json::json!({
                "name": "A",
                "script": { "actions": { "onEnter": { "command": "s", "args": [reads] } } }
            }),
            serde_json::json!({
                "name": "T",
                "script": { "actions": { "onEnter": { "command": "s", "timeout": reads } } }
            }),
            daemon("None", serde_json::json!({})),
        ];
        let template = serde_json::json!({
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["EXPR", "ENV_DAEMON", "ENV_PARAMS", "FEATURE_BUNDLE_1"],
            "name": "J",
            "jobEnvironments": envs,
            "steps": [{ "name": "S", "script": { "actions": { "onRun": { "command": "run" } } } }]
        });
        let jt = crate::decode_job_template(
            template,
            Some(&["EXPR", "ENV_DAEMON", "ENV_PARAMS", "FEATURE_BUNDLE_1"]),
            &crate::CallerLimits::default(),
        )
        .unwrap();
        let envs = jt.job_environments.as_ref().unwrap();
        let (last, reading) = envs.split_last().unwrap();
        for env in reading {
            assert!(
                instantiate::reads_symbol(env, "Job.EnvNames"),
                "{} reads it",
                env.name
            );
            assert!(mentions_env_names(env), "{} mentions it", env.name);
        }
        assert!(!instantiate::reads_symbol(last, "Job.EnvNames"));
        assert!(!mentions_env_names(last));
    }
}
