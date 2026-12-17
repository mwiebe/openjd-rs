// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Step and environment instantiation — converting template types to job types.

use openjd_expr::format_string::copy_symbol_value;
use openjd_expr::path_mapping::PathFormat;
use openjd_expr::symbol_table::SymbolTable;

use crate::error::{path_field, path_index, ModelError, PathElement, ValidationErrors};
use crate::job;
use crate::template;
use openjd_expr::ExpressionError;

use super::ranges;

/// The document-wide inputs a Service's instantiation reads: whether the
/// context enables `EXPR`, the context, the caller budgets, and the
/// document's requirements (whose `Service.*` symbols are in scope for the
/// Services that list them).
#[derive(Clone, Copy)]
pub(super) struct InstantiateCtx<'a> {
    pub(super) has_expr: bool,
    pub(super) ctx: &'a crate::types::ValidationContext,
    pub(super) budgets: super::EvalBudgets,
    /// A Job Template's `externalServices` (empty for an Environment
    /// Template, or when none), indexed by name ([`Submission::listed`](super::Submission::listed)).
    pub(super) requirements: &'a template::ListedByName<'a, template::ServiceRequirement>,
    /// The model of a rule its own `hostRequirements` break once they
    /// resolve, and the prefix of that error's paths
    /// ([`Site::owner`](super::host_requirements::Site::owner)): the
    /// submission's model and [`Submission::job_path`](super::Submission::job_path)
    /// for a Job Template's Service; for an attached one, whose aborts are
    /// re-rooted at its document, `Submission` and none.
    pub(super) error_root: (&'static str, &'a [PathElement]),
}

/// Instantiate a StepTemplate into a Step, the `step_index`th of `sub`'s
/// Job Template.
///
/// The step's carried-forward resolved-value checks — and its `let`
/// bindings, step-level and script/environment-level — are filed in
/// `staged` under [`Stage::Validation`](super::staged::Stage::Validation),
/// with the rest of job creation's errors (whole-template aggregation, as
/// pass 8 reports). Resolution failures that leave the step
/// uninstantiable — host requirements, the parameter space — are returned
/// as `Err` and abort job creation immediately.
///
/// Returns the Step, with its Step Environments and its symbol table left
/// for [`finish_step`] once its Environments are decided, and its
/// [`EntityState`](super::env_params::EntityState) for §7.4.1's steps.
///
/// Returns `Ok(None)` when a step-level `let` binding failed: the
/// failed names are bound `Unresolved` so the step's carried-forward
/// checks still run (as at pass 8), but host requirements and the
/// parameter space need the concrete values, so they are skipped. The
/// failure is already filed, so job creation fails.
pub(super) fn instantiate_step<'a>(
    st: &'a template::StepTemplate,
    step_index: usize,
    sub: &super::Submission<'a>,
    staged: &mut super::staged::StagedErrors,
) -> Result<Option<(job::Step, super::env_params::EntityState<'a>)>, ModelError> {
    let (has_expr, ctx, budgets) = (sub.has_expr, sub.ctx, sub.budgets);
    let services = &sub.listed.job_services;
    let requirements = &sub.listed.job_requirements;
    let mut step_symtab = sub.symtab.clone();

    let step_name = st.name.clone();
    let step_path = path_index(&path_field(&sub.job_path, "steps"), step_index);

    if has_expr {
        step_symtab.set(
            "Step.Name",
            openjd_expr::ExprValue::String(step_name.clone()),
        )?;
    }

    // Evaluate step-level let bindings (TEMPLATE scope — no PATH Param.*,
    // no host context), reported at `steps[i] -> let[j]` like pass 8.
    let mut step_let_failed = false;
    if has_expr {
        if let Some(bindings) = &st.let_bindings {
            let check_errors = checks(staged);
            let before = check_errors.len();
            crate::template::validate_v2023_09::format_strings::check_carried_forward_let_bindings(
                bindings,
                &path_field(&step_path, "let"),
                &mut step_symtab,
                ctx,
                openjd_expr::HostContext::None,
                check_errors,
            );
            step_let_failed = check_errors.len() > before;
        }
    }

    let script_template = st.resolve_syntax_sugar();
    let script = script_template.as_ref().map(convert_step_script);
    // When the script came from a SimpleAction (§8), diagnostics on the
    // desugared form must point at the field the author wrote.
    let sugar_kind = if st.script.is_none() {
        st.simple_actions().next().map(|(kind, _)| kind)
    } else {
        None
    };

    // The Services whose `Service.*` endpoints this Step's Task Sessions
    // may reference (Template Schemas §9 scope list item 3, §9.8 item 2):
    // the inline and required Services the Step lists with the `service`
    // key in its `dependencies`.
    let in_scope_services = || services.listed(st.dependencies.as_deref());
    let listed_requirements = || requirements.listed(st.dependencies.as_deref());

    // Re-run the carried-forward format-string resolved-value checks —
    // the script's `let` bindings, the `onRun` action's
    // `command`/`args`/`timeout`/`cancelation`, and each embedded file's
    // `data` — against check symbol tables where job parameters are
    // bound to real values. A violation template validation could only
    // lower-bound is decidable here: fail at submission, not on every
    // worker. These are exactly the checks pass 8 applies — to the same
    // desugared form for a SimpleAction step, with the same path remap
    // back onto the authored field.
    if let Some(s) = &script_template {
        // A SimpleAction's checks run into a scratch collection rooted at
        // the desugared `script` node and are re-rooted afterwards.
        let mut scratch = ValidationErrors::default();
        let (script_path, target): (Vec<PathElement>, &mut ValidationErrors) = match sugar_kind {
            Some(_) => (Vec::new(), &mut scratch),
            None => (path_field(&step_path, "script"), checks(staged)),
        };
        // Check symbol table for the step script's carried-forward
        // (session/task-scope) format strings: `step_symtab`'s concrete
        // values plus `Unresolved` placeholders for everything only a
        // session can bind, with the script-level `let` bindings
        // evaluated in (reported at `<script> -> let[j]`).
        let cst = build_task_check_symtab(
            st,
            s,
            &step_symtab,
            has_expr,
            ctx,
            &script_path,
            target,
            in_scope_services(),
            listed_requirements(),
        )?;
        crate::template::validate_v2023_09::format_strings::check_carried_forward_step_script(
            s,
            &cst,
            &step_symtab,
            ctx,
            &script_path,
            target,
        );
        if let Some(kind) = sugar_kind {
            let sa_path = path_field(&step_path, kind.field_name());
            checks(staged).extend_remapped(scratch, |rel| {
                let mut p = sa_path.clone();
                p.extend(kind.remap_desugared_path(rel));
                p
            });
        }
    }

    // The same checks for this step's environments (session scope):
    // `let` bindings, `variables` values, every action's
    // `command`/`args`/`timeout`/`cancelation`, embedded-file `data`. A
    // Step Environment sees the `Service.*` endpoints its Step lists (RFC
    // 0009: a Step Environment follows its Step's dependencies and is
    // entered only by Task Sessions).
    if let Some(envs) = &st.step_environments {
        for (j, env) in envs.iter().enumerate() {
            let env_path = path_index(&path_field(&step_path, "stepEnvironments"), j);
            let check_errors = checks(staged);
            let env_symtab = build_env_check_symtab(
                env,
                &step_symtab,
                has_expr,
                ctx,
                &env_path,
                check_errors,
                in_scope_services(),
                listed_requirements(),
            )?;
            crate::template::validate_v2023_09::format_strings::check_carried_forward_environment(
                env,
                &env_symtab,
                &step_symtab,
                ctx,
                &env_path,
                check_errors,
            );
        }
    }

    // Host requirements and the parameter space are resolved for real
    // and need the step-level `let` values; with one of those failed
    // (already reported) the step cannot be instantiated.
    if step_let_failed {
        return Ok(None);
    }

    // With ENV_PARAMS in the Job Template, the Step's own requirements that
    // resolve to nothing are discarded,
    // and a Step left with none has none (§3.3).
    let (host_requirements, discarded_host_requirements) = match &st.host_requirements {
        None => (None, Vec::new()),
        Some(hr) => {
            let resolved = super::host_requirements::resolve_host_requirements(
                hr,
                &step_symtab,
                ctx,
                &super::host_requirements::Site::step(
                    step_index,
                    &st.name,
                    sub.model_name(),
                    &sub.job_path,
                ),
                budgets,
                sub.job_template
                    .profile()
                    .has_extension(crate::types::ModelExtension::EnvParams),
            )?;
            let discarded = resolved
                .discarded
                .into_iter()
                .map(|(kind, name)| crate::job::DiscardedHostRequirement {
                    environment: None,
                    kind: kind.into(),
                    name,
                })
                .collect();
            (resolved.requirements, discarded)
        }
    };

    let parameter_space = st
        .parameter_space
        .as_ref()
        .map(|ps| {
            ranges::resolve_parameter_space(
                ps,
                &step_symtab,
                sub.template_expr,
                &sub.limits,
                budgets,
            )
        })
        .transpose()?;

    // Validate the resolved parameter space (e.g. association length mismatches)
    if let Some(ref ps) = parameter_space {
        let _ = crate::job::step_param_space::StepParameterSpaceIterator::new(ps)?;
    }

    // Step entries (`dependsOn` and its ENV_PARAMS synonym `step`, §3.2
    // item 2, each written `dependsOn`) and SERVICE `service` entries become
    // job dependencies. An `environment:` entry (ENV_PARAMS) does not delay
    // scheduling (§3.2 item 3), so it has no place in the dependency graph;
    // a list left empty by the filter becomes `None`, as for a Step with no
    // dependencies.
    let dependencies = st
        .dependencies
        .as_ref()
        .map(|deps| {
            deps.iter()
                .filter(|d| d.step().is_some() || d.service().is_some())
                .map(job::StepDependency::from)
                .collect::<Vec<_>>()
        })
        .filter(|deps| !deps.is_empty());

    let script = script.ok_or_else(|| {
        ModelError::DecodeValidation("Step must have a script or SimpleAction".to_string())
    })?;
    let step = job::Step {
        name: step_name,
        description: st.description.as_ref().map(|d| d.0.clone()),
        script,
        step_environments: st
            .step_environments
            .as_ref()
            .map(|envs| envs.iter().map(convert_environment).collect()),
        parameter_space,
        host_requirements,
        dependencies,
        // Set by `finish_step`.
        resolved_symtab: crate::job::empty_symbol_table(),
        // Set once the Environments are decided.
        environment_parameters: None,
        environment_statuses: None,
        discarded_host_requirements: Vec::new(),
    };
    let state = super::env_params::EntityState::step(
        sub,
        step_index,
        st,
        step_symtab,
        discarded_host_requirements,
    );
    Ok(Some((step, state)))
}

/// Finish a Step that [`instantiate_step`] built, once its Environments
/// are decided (`state`): a Step Environment whose own `enableIf` is
/// `false` (§4 item 6) is not entered by the Step's Sessions, so it is left
/// out of the Job (with none left the Step has none). Each remaining Step
/// Environment keeps the symbols of the Step's template scope that it
/// references, and the Step keeps those that its script, `let` bindings and
/// remaining Step Environments reference. The scope itself is dropped.
pub(super) fn finish_step(step: &mut job::Step, state: &mut super::env_params::EntityState<'_>) {
    // Job creation decides every one (`Some`).
    let enabled = &state.step_environments_enabled;
    if enabled.contains(&Some(false)) {
        step.step_environments = step.step_environments.take().and_then(|envs| {
            let kept: Vec<_> = envs
                .into_iter()
                .zip(enabled)
                .filter_map(|(env, &enabled)| (enabled != Some(false)).then_some(env))
                .collect();
            (!kept.is_empty()).then_some(kept)
        });
    }
    // Each Step Environment gets the symbols of the Step's scope that it
    // references, as a Job Environment gets those of the Job's.
    for env in step.step_environments.iter_mut().flatten() {
        let filtered = filter_symtab_for_environment(env, &state.symtab);
        env.resolved_symtab = openjd_expr::SerializedSymbolTable::from_symtab(&filtered);
    }
    let let_bindings = match state.requester {
        super::env_params::Requester::Step(st) => st.let_bindings.as_deref(),
        super::env_params::Requester::Service { .. } => None,
    };
    let filtered = filter_symtab_for_step(
        &std::mem::take(&mut state.symtab),
        Some(&step.script),
        &step.step_environments,
        let_bindings,
    );
    step.resolved_symtab = openjd_expr::SerializedSymbolTable::from_symtab(&filtered);
}

/// The bucket job creation's template-validation-style checks are filed in,
/// first and in the order they are made.
fn checks(staged: &mut super::staged::StagedErrors) -> &mut ValidationErrors {
    staged.at(super::staged::Stage::Validation, 0, 0)
}

// ── RFC 0009 Services ─────────────────────────────────────────────────

/// Instantiate the Job Template's `services` (RFC 0009) in job scope, in
/// declaration order, each as [`instantiate_service`] does, with its checks
/// filed in `staged` with the other template-validation-style checks, at
/// paths starting with the Job Template's ([`Submission::job_path`](super::Submission::job_path)).
/// Each Service sees the Services and requirements it lists in its
/// `dependencies`, and its scope is computed with the combined Job's
/// (`composition`). Returns, per Service, the Service with its
/// [`EntityState`](super::env_params::EntityState), filed after every Step
/// (at `n + k` for `services[k]` in a Job of `n` Steps), for §7.4.1's
/// steps; `None` for one whose failure is filed.
pub(super) fn instantiate_job_services<'a>(
    sub: &super::Submission<'a>,
    staged: &mut super::staged::StagedErrors,
) -> Result<Vec<Option<(job::Service, super::env_params::EntityState<'a>)>>, ModelError> {
    let jt = sub.job_template;
    let services = jt.services();
    let icx = InstantiateCtx {
        has_expr: sub.has_expr,
        ctx: sub.ctx,
        budgets: sub.budgets,
        requirements: &sub.listed.job_requirements,
        error_root: (sub.model_name(), &sub.job_path),
    };
    let n_steps = jt.steps.len();
    let mut out = Vec::with_capacity(services.len());
    for (k, svc) in services.iter().enumerate() {
        let rel = path_index(&path_field(&[], "services"), k);
        // The checks report at paths relative to the Job Template, so the
        // Service's resolution failures name the same paths whether or not
        // Environment Templates are attached; they are re-rooted here.
        let mut scratch = ValidationErrors::default();
        let built = instantiate_service(
            svc,
            &sub.symtab,
            icx,
            &rel,
            sub.listed.job_services.listed(svc.dependencies.as_deref()),
            job::ServiceScope::AllSteps,
            OwnHostRequirements::Resolve,
            &mut scratch,
        )?;
        let job_path = &sub.job_path;
        checks(staged).extend_remapped(scratch, |p| job_path.iter().chain(p).cloned().collect());
        out.push(built.map(|(service, symtab, discarded)| {
            let state = super::env_params::EntityState::new(
                sub,
                n_steps + k,
                super::env_params::Requester::Service {
                    template: svc,
                    k,
                    attachment: None,
                },
                path_index(&path_field(&sub.job_path, "services"), k),
                symtab,
                discarded,
            );
            (service, state)
        }));
    }
    Ok(out)
}

/// Instantiate one `<Service>` (Template Schemas §9) at `path`
/// (`services[k]` of the Job Template or of an attached Environment
/// Template).
///
/// `base` is the job-creation symbol table (`Param.*`, `RawParam.*`,
/// `Job.Name`). `in_scope` is every Service whose `Service.<name>.<port>.port`
/// / `.connectAddress` the Service's host-resolved fields may reference: the
/// Services of its own document it lists in its `dependencies` (§9 scope
/// rule 2); the Service itself is seeded separately, with `bindAddress`, and
/// the `requirements` of a Job Template it lists are seeded as well
/// (`listed_requirements`, §9.8 item 2). `scope` is the
/// §9.1 result for the Service (for an external Service, over the combined
/// Job).
///
/// Job-creation-stage fields resolve here: `<Service>.let` (template scope,
/// like `<StepTemplate>.let`), the numeric `@fmtstring` fields with their
/// §9 ranges and defaults, and `hostRequirements`. `variables` and `script`
/// are `@fmtstring[host]`: they are carried forward unresolved and re-checked
/// against a check table where `Param.*` have real values, like an
/// Environment's.
///
/// Like [`instantiate_step`], the Service's checks report into
/// `check_errors`, which the caller files with job creation's
/// template-validation-style errors, in pass 8's order: `let`,
/// `hostRequirements`, the numeric fields and then §9's rules over their
/// resolved values ([`check_service_number_rules`]), then the script's
/// `let`, `variables`, actions, embedded files. A numeric field that
/// fails to resolve or resolves out of range, a broken rule, and a failed
/// `let` binding are recorded there, and the Service is returned as
/// `Ok(None)` (the remaining checks still run, with the failed names bound
/// `Unresolved`); only a `hostRequirements` failure is returned as `Err`
/// and aborts job creation alone.
///
/// `own_host_requirements` says whether the Service's own
/// `hostRequirements` are resolved here ([`OwnHostRequirements`]). When
/// they are not, the Service is returned without them, and with nothing
/// discarded.
///
/// Returns the Service; for a Job Template's Service (`requester`), what
/// job creation decided about its Environments, as for a Step; and its own
/// host requirements that resolved to nothing and were discarded (§3.3), in
/// written order with amounts first.
#[allow(clippy::too_many_arguments)]
pub(super) fn instantiate_service<'s>(
    svc: &template::Service,
    base: &SymbolTable,
    icx: InstantiateCtx<'_>,
    path: &[PathElement],
    in_scope: impl Iterator<Item = &'s template::Service>,
    scope: job::ServiceScope,
    own_host_requirements: OwnHostRequirements,
    check_errors: &mut ValidationErrors,
) -> Result<Option<InstantiatedService>, ModelError> {
    let InstantiateCtx {
        has_expr,
        ctx,
        budgets,
        requirements,
        error_root,
    } = icx;
    let before = check_errors.len();
    let mut service_symtab = base.clone();
    if has_expr {
        if let Some(bindings) = &svc.let_bindings {
            crate::template::validate_v2023_09::format_strings::check_carried_forward_let_bindings(
                bindings,
                &path_field(path, "let"),
                &mut service_symtab,
                ctx,
                openjd_expr::HostContext::None,
                check_errors,
            );
        }
    }
    let let_failed = check_errors.len() > before;

    // The carried-forward (host-resolved) fields are re-checked with the
    // job parameters bound whatever happened above — `variables`, every
    // action (`command`/`args`, and `timeout`/`cancelation` in the
    // `<Service>.let` scope), embedded-file `data`, after evaluating
    // `<ServiceScript>.let` into the check table.
    let check_fields = |service_symtab: &SymbolTable, check_errors: &mut ValidationErrors| {
        let check_symtab = build_service_check_symtab(
            svc,
            service_symtab,
            has_expr,
            ctx,
            path,
            in_scope,
            requirements.listed(svc.dependencies.as_deref()),
            check_errors,
        )?;
        crate::template::validate_v2023_09::format_strings::check_carried_forward_service(
            svc,
            &check_symtab,
            service_symtab,
            ctx,
            path,
            check_errors,
        );
        Ok::<(), ModelError>(())
    };

    // The job-creation-stage fields need the concrete `let` values.
    if let_failed {
        check_fields(&service_symtab, check_errors)?;
        return Ok(None);
    }

    let (host_requirements, discarded_host_requirements) = match own_host_requirements {
        OwnHostRequirements::Resolve => {
            resolve_service_host_requirements(svc, &service_symtab, ctx, budgets, path, error_root)?
        }
        OwnHostRequirements::WhenUsed => (None, Vec::new()),
    };

    // §9.5.1 numeric `@fmtstring` fields, then §9's rules over their
    // resolved values (`check_service_number_rules`, which
    // `check_environment_templates` applies too).
    let numbers = resolve_service_numbers(
        svc,
        &service_symtab,
        ctx,
        budgets,
        path,
        &|_| true,
        check_errors,
    );
    check_service_number_rules(svc, &numbers, path, check_errors);
    // Every field is known here, so none is `NotKnown`; a field that is
    // not provided or failed (its error is recorded) takes its default.
    let value = |n: ServiceNumber| match n {
        ServiceNumber::Value(v) => Some(v),
        ServiceNumber::NotProvided | ServiceNumber::Failed | ServiceNumber::NotKnown => None,
    };
    // A range starting at 1 or 0 makes every value non-negative.
    let value_or = |n: ServiceNumber, default: u64| value(n).map_or(default, i64::unsigned_abs);
    let ports = svc
        .ports
        .iter()
        .zip(&numbers.ports)
        .map(|(p, n)| job::ServicePort {
            name: p.name.clone(),
            // Range-checked to 1..=65535, so the narrowing cannot fail;
            // were the range ever widened by mistake, failing loudly beats
            // silently clamping to 65535.
            port: value(*n).map(|v| u16::try_from(v).expect("port range-checked to 1..=65535")),
            protocol: p.protocol,
        })
        .collect::<Vec<_>>();

    // §9.4 <ServiceHealthCheck>: the defaults differ by type
    // (readinessIntervalSeconds 1 for TCP_CONNECT and 5 for COMMAND;
    // healthIntervalSeconds 30, or no heartbeat for STDOUT).
    let declared = svc.health_check();
    let [readiness_interval, readiness_timeout, health_interval, threshold] = numbers.health_check;
    let readiness_timeout_seconds = value_or(
        readiness_timeout,
        template::ServiceHealthCheck::DEFAULT_READY_TIMEOUT_SECONDS,
    );
    let failure_threshold = value_or(
        threshold,
        template::ServiceHealthCheck::DEFAULT_FAILURE_THRESHOLD,
    );
    let health_check = match &declared {
        template::ServiceHealthCheck::TcpConnect { ports: probed, .. } => {
            job::ServiceHealthCheck::TcpConnect {
                // §9 item 7 / §9.4 item 2: the default port set is every
                // TCP port. Template validation rejects a Service with none,
                // and job creation rejects one edited to have none
                // (`services::report_invalid_service_names`).
                ports: probed
                    .clone()
                    .unwrap_or_else(|| svc.tcp_port_names().map(str::to_string).collect()),
                readiness_interval_seconds: value_or(
                    readiness_interval,
                    template::ServiceHealthCheck::DEFAULT_TCP_CONNECT_READINESS_INTERVAL_SECONDS,
                ),
                readiness_timeout_seconds,
                health_interval_seconds: value_or(
                    health_interval,
                    template::ServiceHealthCheck::DEFAULT_HEALTH_INTERVAL_SECONDS,
                ),
                failure_threshold,
            }
        }
        template::ServiceHealthCheck::Command { .. } => job::ServiceHealthCheck::Command {
            readiness_interval_seconds: value_or(
                readiness_interval,
                template::ServiceHealthCheck::DEFAULT_COMMAND_READINESS_INTERVAL_SECONDS,
            ),
            readiness_timeout_seconds,
            health_interval_seconds: value_or(
                health_interval,
                template::ServiceHealthCheck::DEFAULT_HEALTH_INTERVAL_SECONDS,
            ),
            failure_threshold,
        },
        // No default: a `null` resolution, like an absent field, means no
        // heartbeat is expected (§9.4 item 5).
        template::ServiceHealthCheck::Stdout { .. } => job::ServiceHealthCheck::Stdout {
            readiness_timeout_seconds,
            health_interval_seconds: value(health_interval).map(i64::unsigned_abs),
            failure_threshold,
        },
    };

    let policy = svc.restart_policy();
    let restart_policy = job::ServiceRestartPolicy {
        max_restarts: value_or(
            numbers.max_restarts,
            // DEFAULT_MAX_RESTARTS is 0, which fits every unsigned width.
            template::ServiceRestartPolicy::DEFAULT_MAX_RESTARTS.unsigned_abs(),
        ),
        completed_tasks: policy.completed_tasks,
    };

    check_fields(&service_symtab, check_errors)?;

    // A recorded job-creation-stage violation leaves the Service without
    // its resolved values; job creation fails on the collection.
    if check_errors.len() > before {
        return Ok(None);
    }

    let converted = job::Service {
        name: svc.name.clone(),
        description: svc.description.as_ref().map(|d| d.0.clone()),
        // A Service of the Job Template until job creation stamps an
        // external Service with its attachment.
        document: job::Document::JobTemplate,
        // Template validation rejects `placement` in a document that does
        // not list COLOCATED_SERVICE, so it is ANY_HOST there.
        placement: svc.placement(),
        scope,
        // Step and Service entries; an `environment:` entry (ENV_PARAMS)
        // orders nothing (§3.2 constraint 12), so it has no place here, as
        // for a Step.
        dependencies: svc
            .dependencies
            .as_ref()
            .map(|deps| {
                deps.iter()
                    .filter(|d| d.step().is_some() || d.service().is_some())
                    .map(job::StepDependency::from)
                    .collect::<Vec<_>>()
            })
            .filter(|deps| !deps.is_empty()),
        host_requirements,
        // Set once job creation decides the Service's Environments.
        environment_parameters: None,
        environment_statuses: None,
        discarded_host_requirements: Vec::new(),
        ports,
        health_check,
        restart_policy,
        variables: svc.variables.clone(),
        script: job::ServiceScript {
            let_bindings: svc.script.let_bindings.clone(),
            actions: job::ServiceActions {
                on_enter: svc.script.actions.on_enter.as_ref().map(convert_action),
                on_run: convert_action(&svc.script.actions.on_run),
                on_health_check: svc
                    .script
                    .actions
                    .on_health_check
                    .as_ref()
                    .map(convert_action),
                on_exit: svc.script.actions.on_exit.as_ref().map(convert_action),
            },
            embedded_files: svc
                .script
                .embedded_files
                .as_ref()
                .map(|files| files.iter().map(convert_embedded_file).collect()),
        },
        resolved_symtab: crate::job::empty_symbol_table(),
    };
    let filtered = filter_symtab_for_service(&converted, &service_symtab);
    Ok(Some((
        job::Service {
            resolved_symtab: openjd_expr::SerializedSymbolTable::from_symtab(&filtered),
            ..converted
        },
        service_symtab,
        discarded_host_requirements,
    )))
}

/// What [`instantiate_service`] returns for a Service it builds: the
/// Service, its template scope (the symbols its `environment:` entries'
/// format strings and `enableIf`s resolve in, §7.3.2), and its own
/// discarded host requirements.
pub(super) type InstantiatedService = (
    job::Service,
    SymbolTable,
    Vec<crate::job::DiscardedHostRequirement>,
);

/// When [`instantiate_service`] resolves a Service's own
/// `hostRequirements`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OwnHostRequirements {
    /// While instantiating it: a Job Template's Service, whose Sessions run
    /// unless job creation finds its scope empty, which is then an error
    /// (§9.1 rule 4).
    Resolve,
    /// Only once its scope is known not to be empty: an Environment
    /// Template's Service, for which no `hostRequirements` are resolved
    /// while its scope is empty, its own included (Template Schemas
    /// §1.2.2). Job creation resolves them then, with
    /// [`resolve_service_host_requirements`] (`statuses::created_job`).
    WhenUsed,
}

/// The Service `svc`'s own `hostRequirements`, resolved with `symtab`, its
/// symbol table after its `let` bindings, under `ctx` and `budgets`, at
/// `path`, its `services[k]`, with errors rooted at `error_root`
/// ([`InstantiateCtx::error_root`]): its requirements, and those that
/// resolved to nothing and were discarded, in written order with amounts
/// first. With `ENV_PARAMS`, which `SERVICE` requires, a Service left with
/// none has none (§3.3), as for a Step. A failure is returned as `Err`,
/// which aborts job creation alone.
pub(super) fn resolve_service_host_requirements(
    svc: &template::Service,
    symtab: &SymbolTable,
    ctx: &crate::types::ValidationContext,
    budgets: super::EvalBudgets,
    path: &[PathElement],
    error_root: (&'static str, &[PathElement]),
) -> Result<
    (
        Option<job::HostRequirements>,
        Vec<crate::job::DiscardedHostRequirement>,
    ),
    ModelError,
> {
    let Some(hr) = &svc.host_requirements else {
        return Ok((None, Vec::new()));
    };
    let resolved = super::host_requirements::resolve_host_requirements(
        hr,
        symtab,
        ctx,
        &super::host_requirements::Site::owner(
            path,
            &format!(
                "Service '{}'",
                crate::template::validate_v2023_09::service::shortened_name(&svc.name)
            ),
            error_root.0,
            error_root.1,
        ),
        budgets,
        ctx.profile
            .has_extension(crate::types::ModelExtension::EnvParams),
    )?;
    let discarded = resolved
        .discarded
        .into_iter()
        .map(|(kind, name)| crate::job::DiscardedHostRequirement {
            environment: None,
            kind: kind.into(),
            name,
        })
        .collect();
    Ok((resolved.requirements, discarded))
}

/// What is known of one of a Service's numeric `@fmtstring` fields
/// (Template Schemas §9.5.1) once it is resolved
/// ([`resolve_service_numbers`]), for the rules that read more than one
/// of them ([`check_service_number_rules`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ServiceNumber {
    /// The field is absent, or resolves to `null`: it is not provided.
    NotProvided,
    /// The field resolves to this integer, which is in its range.
    Value(i64),
    /// The field fails to resolve or is out of its range; its error is
    /// recorded at the field.
    Failed,
    /// The field reads a value that is not known, so it was not resolved:
    /// only for `check_environment_templates`, before the Job Parameter
    /// values are known.
    NotKnown,
}

/// A Service's numeric `@fmtstring` fields, resolved
/// ([`resolve_service_numbers`]).
pub(super) struct ServiceNumbers {
    /// Each port's `port`, index for index with the Service's `ports`.
    pub(super) ports: Vec<ServiceNumber>,
    /// The `healthCheck`'s numeric fields, in
    /// [`numeric_fields`](template::ServiceHealthCheck::numeric_fields)
    /// order: `readinessIntervalSeconds`, `readinessTimeoutSeconds`,
    /// `healthIntervalSeconds`, `failureThreshold`.
    pub(super) health_check: [ServiceNumber; 4],
    /// The `restartPolicy`'s `maxRestarts`.
    pub(super) max_restarts: ServiceNumber,
}

/// Resolve the numeric `@fmtstring` fields of Service `svc`, at `path`,
/// with `symtab`, in the order pass 8 checks them: each port's `port`,
/// the `healthCheck`'s four, then `restartPolicy.maxRestarts`
/// ([`resolve_service_int`], whose errors go to `errors`). A field for
/// which `known` is `false` is not resolved and is
/// [`NotKnown`](ServiceNumber::NotKnown): job creation passes a `known`
/// that is always `true`, and `check_environment_templates` one that says
/// whether the field reads only what is known before the Job is created.
pub(super) fn resolve_service_numbers(
    svc: &template::Service,
    symtab: &SymbolTable,
    ctx: &crate::types::ValidationContext,
    budgets: super::EvalBudgets,
    path: &[PathElement],
    known: &dyn Fn(&openjd_expr::FormatString) -> bool,
    errors: &mut ValidationErrors,
) -> ServiceNumbers {
    let mut resolve = |fs: Option<&openjd_expr::FormatString>,
                       field_path: Vec<PathElement>,
                       range: std::ops::RangeInclusive<i64>,
                       range_msg: &str| match fs {
        None => ServiceNumber::NotProvided,
        Some(fs) if !known(fs) => ServiceNumber::NotKnown,
        Some(fs) => resolve_service_int(
            fs,
            symtab,
            ctx,
            budgets,
            &field_path,
            range,
            range_msg,
            errors,
        ),
    };
    let ports_path = path_field(path, "ports");
    let ports = svc
        .ports
        .iter()
        .enumerate()
        .map(|(i, p)| {
            resolve(
                p.port.as_ref(),
                path_field(&path_index(&ports_path, i), "port"),
                1..=65535,
                "must be between 1 and 65535.",
            )
        })
        .collect();
    let hc_path = path_field(path, "healthCheck");
    let health_check = svc.health_check().numeric_fields().map(|(name, value)| {
        resolve(
            value,
            path_field(&hc_path, name),
            1..=i64::MAX,
            "must be > 0.",
        )
    });
    let max_restarts = resolve(
        svc.restart_policy().max_restarts.as_ref(),
        path_field(&path_field(path, "restartPolicy"), "maxRestarts"),
        0..=i64::MAX,
        "must be >= 0.",
    );
    ServiceNumbers {
        ports,
        health_check,
        max_restarts,
    }
}

/// Template Schemas §9's rules over the resolved numeric fields `numbers`
/// of Service `svc`, at `path`, which template validation applies only to
/// the literal forms (pass 12), reported into `errors` with pass 12's
/// messages, in this order. A field that is not known, or failed with
/// its own error, breaks none of them.
///
/// 1. §9 item 6.4: no two ports of the same `protocol` share a resolved
///    number. The later port is reported at `ports[i] -> port`, with the
///    earlier one's name shortened as pass 12 shortens it. Template
///    validation has rejected a list of more than 10 ports, so the search
///    over the earlier ports and the number of errors are bounded without
///    a cap.
/// 2. §9.4 item 6 with §9.5.1: a STDOUT `failureThreshold` that resolves
///    to a number beside a `healthIntervalSeconds` that is not provided
///    (absent or `null`) is reported at `healthCheck -> failureThreshold`.
///    Both not provided is accepted.
/// 3. §9.5 item 2: a `maxRestarts` that resolves above 0 without
///    `completedTasks` is reported at `restartPolicy`.
///
/// Job creation applies them in `instantiate_service`, and
/// `check_environment_templates` to the fields it knows.
pub(super) fn check_service_number_rules(
    svc: &template::Service,
    numbers: &ServiceNumbers,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    use crate::template::validate_v2023_09::service;
    let ports_path = path_field(path, "ports");
    let resolved = |i: usize| match numbers.ports.get(i) {
        Some(ServiceNumber::Value(number)) => Some(*number),
        _ => None,
    };
    for (i, later) in svc.ports.iter().enumerate() {
        let Some(number) = resolved(i) else {
            continue;
        };
        if let Some(earlier) = svc.ports[..i]
            .iter()
            .enumerate()
            .find(|(j, p)| p.protocol == later.protocol && resolved(*j) == Some(number))
            .map(|(_, p)| p)
        {
            errors.add(
                &path_field(&path_index(&ports_path, i), "port"),
                format!(
                    "{} port {number} is also used by port '{}'; two ports with the same \
                     protocol must not have the same port number.",
                    later.protocol,
                    service::shortened_name(&earlier.name)
                ),
            );
        }
    }
    let [_, _, health_interval, failure_threshold] = numbers.health_check;
    if matches!(
        svc.health_check(),
        template::ServiceHealthCheck::Stdout { .. }
    ) && health_interval == ServiceNumber::NotProvided
        && matches!(failure_threshold, ServiceNumber::Value(_))
    {
        errors.add(
            &path_field(&path_field(path, "healthCheck"), "failureThreshold"),
            service::STDOUT_FAILURE_THRESHOLD_WITHOUT_INTERVAL,
        );
    }
    if let ServiceNumber::Value(n @ 1..) = numbers.max_restarts {
        if svc.restart_policy().completed_tasks.is_none() {
            errors.add(
                &path_field(path, "restartPolicy"),
                service::completed_tasks_required_message(n),
            );
        }
    }
}

/// Resolve one of a Service's numeric `@fmtstring` fields (`port`, the
/// `healthCheck` seconds and threshold, `maxRestarts`) with target type
/// `int?` (Template Schemas §9.5.1), in TEMPLATE scope under `ctx`:
/// [`NotProvided`](ServiceNumber::NotProvided) when a whole-field
/// expression resolves to `null` (the field is treated as not provided),
/// otherwise the integer, which must lie in `range`. A multi-segment
/// string concatenates and parses with surrounding whitespace tolerated,
/// as `<Action>.timeout` does. A value outside the range (`range_msg`), a
/// multi-segment string that is not an integer in it, and a format string
/// that fails to resolve are recorded in `errors` at `path`, as pass 8
/// reports the same field (the first two with the message the raw-text
/// check gives its literal form,
/// [`int_in_range`](crate::template::validate_v2023_09::service::int_in_range);
/// a resolution failure with pass 8's located error,
/// [`report_resolution_failure`](crate::template::validate_v2023_09::format_strings::report_resolution_failure)),
/// and returned as [`Failed`](ServiceNumber::Failed), so the caller keeps
/// checking and discards the Service afterwards.
#[allow(clippy::too_many_arguments)]
fn resolve_service_int(
    fs: &openjd_expr::FormatString,
    symtab: &SymbolTable,
    ctx: &crate::types::ValidationContext,
    budgets: super::EvalBudgets,
    path: &[PathElement],
    range: std::ops::RangeInclusive<i64>,
    range_msg: &str,
    errors: &mut ValidationErrors,
) -> ServiceNumber {
    let target = crate::types::fixed_type(openjd_expr::ExprType::union(vec![
        openjd_expr::ExprType::INT,
        openjd_expr::ExprType::NULLTYPE,
    ]));
    let resolved = match fs.resolve_with(symtab, &budgets.fs_options().with_target_type(&target)) {
        Ok(resolved) => resolved,
        Err(e) => {
            crate::template::validate_v2023_09::format_strings::report_resolution_failure(
                fs, symtab, ctx, &target, path, &e, errors,
            );
            return ServiceNumber::Failed;
        }
    };
    let checked = match resolved {
        openjd_expr::ExprValue::Null => return ServiceNumber::NotProvided,
        openjd_expr::ExprValue::Int(v) if range.contains(&v) => Ok(v),
        openjd_expr::ExprValue::Int(_) => Err(range_msg),
        other => crate::template::validate_v2023_09::service::int_in_range(
            &other.to_display_string(),
            range,
            range_msg,
        ),
    };
    match checked {
        Ok(value) => ServiceNumber::Value(value),
        Err(message) => {
            errors.add(path, message);
            ServiceNumber::Failed
        }
    }
}

/// Build the check symbol table for a Service's carried-forward
/// (host-resolved) format strings: `base` (the Service's job-creation
/// table: concrete `Param.*` / `RawParam.*` / `Job.Name` / `<Service>.let`
/// bindings, a binding holding a path made unresolved because the Service
/// Session gives it the service host's path format, as for a Step
/// (`unresolve_template_paths`)) plus `Unresolved` placeholders
/// for `Session.*`, PATH `Param.*`, this Service's `Service.File.*`, its
/// own `Service.<name>.<port>.*` (with `bindAddress`) and the `port` /
/// `connectAddress` of every Service in `in_scope`, with the
/// `<ServiceScript>.let` bindings evaluated in — the scope the Service
/// Session binds at run time. `Task.*` is never in scope within a Service.
///
/// A `let` binding that fails to evaluate is reported into `errors` at
/// `<path> -> script -> let[j]` exactly as for a step script (see
/// [`build_task_check_symtab`]) and bound `Unresolved`.
#[allow(clippy::too_many_arguments)]
fn build_service_check_symtab<'a, 'r>(
    svc: &template::Service,
    base: &SymbolTable,
    has_expr: bool,
    ctx: &crate::types::ValidationContext,
    path: &[PathElement],
    in_scope: impl Iterator<Item = &'a template::Service>,
    requirements: impl IntoIterator<Item = &'r template::ServiceRequirement>,
    errors: &mut ValidationErrors,
) -> Result<SymbolTable, ModelError> {
    let mut symtab = base.clone();
    crate::template::validate_v2023_09::format_strings::unresolve_template_paths(&mut symtab);
    add_unresolved_session_symbols(&mut symtab)?;
    crate::job::service_symbols::add_unresolved_service_file_symbols(&mut symtab, svc);
    crate::job::service_symbols::seed_unresolved_service_symbols(
        &mut symtab,
        in_scope,
        Some(svc),
        requirements,
    );
    if has_expr {
        if let Some(bindings) = &svc.script.let_bindings {
            crate::template::validate_v2023_09::format_strings::check_carried_forward_let_bindings(
                bindings,
                &path_field(&path_field(path, "script"), "let"),
                &mut symtab,
                ctx,
                openjd_expr::HostContext::Unresolved,
                errors,
            );
        }
    }
    Ok(symtab)
}

/// Add `Unresolved` placeholders for the symbols only a session can
/// bind: `Session.*`, plus `Param.*` for PATH-typed job parameters
/// (excluded from the job-creation symtab because they require
/// session-time path mapping — the Param type is derived from the
/// `RawParam.*` value that is present).
///
/// Seed failures (a key path colliding with an existing scalar) are
/// propagated rather than ignored — a silently failed seed would
/// degrade the downstream checks to no-ops. The seed keys are
/// uppercase-rooted and `let` bindings must start lowercase, so this
/// only fails if an internal invariant is broken.
fn add_unresolved_session_symbols(symtab: &mut SymbolTable) -> Result<(), ModelError> {
    let raw_param_names: Vec<String> = symtab
        .get_table("RawParam")
        .map(|t| t.keys().map(str::to_string).collect())
        .unwrap_or_default();
    for name in raw_param_names {
        let param_key = format!("Param.{name}");
        if !symtab.contains(&param_key) {
            let raw_key = format!("RawParam.{name}");
            let unresolved_type = match symtab.get_value(&raw_key) {
                Some(
                    openjd_expr::ExprValue::ListPath(..) | openjd_expr::ExprValue::ListString(..),
                ) => crate::types::fixed_type(openjd_expr::ExprType::list(
                    openjd_expr::ExprType::PATH,
                )),
                _ => openjd_expr::ExprType::PATH,
            };
            symtab.set(
                &param_key,
                openjd_expr::ExprValue::Unresolved(unresolved_type),
            )?;
        }
    }
    symtab.set(
        "Session.WorkingDirectory",
        openjd_expr::ExprValue::Unresolved(openjd_expr::ExprType::PATH),
    )?;
    symtab.set(
        "Session.HasPathMappingRules",
        openjd_expr::ExprValue::Unresolved(openjd_expr::ExprType::BOOL),
    )?;
    symtab.set(
        "Session.PathMappingRulesFile",
        openjd_expr::ExprValue::Unresolved(openjd_expr::ExprType::PATH),
    )?;
    Ok(())
}

/// Build the check symbol table for a step script's carried-forward
/// format strings (task scope): the step's symtab (concrete `Param.*` /
/// `RawParam.*` / `Job.Name` / `Step.Name` / step-level `let`
/// bindings) plus `Unresolved` placeholders for `Session.*`, PATH
/// `Param.*`, `Task.Param.*` / `Task.RawParam.*`, and `Task.File.*` —
/// the same scope the session runtime binds when it resolves these
/// format strings at run time. A step-level binding holding a path is
/// unresolved too: the session gives it the worker's path format
/// (`unresolve_template_paths`).
///
/// Script-level `let` bindings are evaluated into the table with
/// unresolved host context through pass 8's own evaluation helper
/// (`check_carried_forward_let_bindings`): a binding that fails with the
/// real parameter values is reported into `errors` at
/// `<script_path> -> let[j]` with pass 8's message and caret, and bound
/// `Unresolved` so the script's remaining checks still run.
///
/// `in_scope_services` are the Services whose `Service.<name>.<port>.port`
/// / `.connectAddress` a Task of this Step may reference (RFC 0009): the
/// inline Services the Step lists in its `dependencies`; `requirements` are
/// the `externalServices` entries it lists, seeded the same way for their
/// declared ports.
///
/// `Err` only for a failed symbol seed — an internal invariant (see
/// [`add_unresolved_session_symbols`]).
#[allow(clippy::too_many_arguments)]
fn build_task_check_symtab<'a>(
    st: &template::StepTemplate,
    script: &template::StepScript,
    step_symtab: &SymbolTable,
    has_expr: bool,
    ctx: &crate::types::ValidationContext,
    script_path: &[PathElement],
    errors: &mut ValidationErrors,
    in_scope_services: impl Iterator<Item = &'a template::Service>,
    requirements: impl IntoIterator<Item = &'a template::ServiceRequirement>,
) -> Result<SymbolTable, ModelError> {
    let mut check_symtab = step_symtab.clone();
    crate::template::validate_v2023_09::format_strings::unresolve_template_paths(&mut check_symtab);
    add_unresolved_session_symbols(&mut check_symtab)?;
    crate::job::service_symbols::seed_unresolved_service_symbols(
        &mut check_symtab,
        in_scope_services,
        None,
        requirements,
    );

    if let Some(ps) = &st.parameter_space {
        for tp in &ps.task_parameter_definitions {
            for (key, t) in tp.task_symbols() {
                check_symtab.set(&key, openjd_expr::ExprValue::Unresolved(t))?;
            }
        }
    }

    if let Some(files) = &script.embedded_files {
        for f in files {
            check_symtab.set(
                &format!("Task.File.{}", f.name),
                openjd_expr::ExprValue::Unresolved(openjd_expr::ExprType::PATH),
            )?;
        }
    }

    if has_expr {
        if let Some(bindings) = &script.let_bindings {
            crate::template::validate_v2023_09::format_strings::check_carried_forward_let_bindings(
                bindings,
                &path_field(script_path, "let"),
                &mut check_symtab,
                ctx,
                openjd_expr::HostContext::Unresolved,
                errors,
            );
        }
    }

    Ok(check_symtab)
}

/// Build the check symbol table for an environment's carried-forward
/// format strings (session scope; job-level or step-level
/// environments): the base symtab (concrete `Param.*` / `RawParam.*` /
/// `Job.Name`, plus `Step.Name` and step-level `let` bindings when
/// `base` is a step's table) with `Unresolved` placeholders for
/// `Session.*`, PATH `Param.*`, this environment's `Env.File.*`, its
/// `Env.Param.*` / `Env.RawParam.*` (ENV_PARAMS) and its `Env.Port.*`
/// (ENV_DAEMON), and step-level bindings
/// holding a path (see [`build_task_check_symtab`]),
/// and the environment's script-level `let` bindings evaluated in —
/// mirroring what the session runtime binds when it resolves the
/// environment at run time.
///
/// A `let` binding that fails to evaluate is reported into `errors` at
/// `<env_path> -> script -> let[j]` exactly as for a step script (see
/// [`build_task_check_symtab`]): the bindings only evaluate when the
/// context profile enables EXPR, their expressions already type-checked
/// at pass 8 with everything unresolved, so a failure here comes from
/// the real parameter values and would deterministically recur in every
/// session entering the environment.
///
/// `in_scope_services` are the Services the environment may reference and
/// `requirements` the required Services it may: those it lists in its own
/// `dependencies` for a Job Environment or an attached Environment (which
/// has no requirements), those its Step lists for a Step Environment; their
/// `Service.<name>.<port>.port` / `.connectAddress` are seeded (Template
/// Schemas §9 scope rules 3–5, RFC 0009).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_env_check_symtab<'a>(
    env: &template::Environment,
    base: &SymbolTable,
    has_expr: bool,
    ctx: &crate::types::ValidationContext,
    env_path: &[PathElement],
    errors: &mut ValidationErrors,
    in_scope_services: impl Iterator<Item = &'a template::Service>,
    requirements: impl IntoIterator<Item = &'a template::ServiceRequirement>,
) -> Result<SymbolTable, ModelError> {
    let mut symtab = base.clone();
    crate::template::validate_v2023_09::format_strings::unresolve_template_paths(&mut symtab);
    add_unresolved_session_symbols(&mut symtab)?;
    // `Env.Param.*` / `Env.RawParam.*` (ENV_PARAMS) are bound only when a
    // Session enters the Environment, so they stay unresolved here.
    {
        use crate::template::validate_v2023_09::format_strings as tvfs;
        tvfs::add_params(
            &mut symtab,
            "Env.",
            tvfs::env_param_names_and_types(env),
            true,
        );
        // `Env.Port.*` (ENV_DAEMON) are allocated only when a Session
        // enters the Environment.
        tvfs::add_unresolved_daemon_ports(&mut symtab, env);
    }
    crate::job::service_symbols::seed_unresolved_service_symbols(
        &mut symtab,
        in_scope_services,
        None,
        requirements,
    );
    if let Some(script) = &env.script {
        if let Some(files) = &script.embedded_files {
            for f in files {
                symtab.set(
                    &format!("Env.File.{}", f.name),
                    openjd_expr::ExprValue::Unresolved(openjd_expr::ExprType::PATH),
                )?;
            }
        }
        if has_expr {
            if let Some(bindings) = &script.let_bindings {
                crate::template::validate_v2023_09::format_strings::check_carried_forward_let_bindings(
                    bindings,
                    &path_field(&path_field(env_path, "script"), "let"),
                    &mut symtab,
                    ctx,
                    openjd_expr::HostContext::Unresolved,
                    errors,
                );
            }
        }
    }
    Ok(symtab)
}

fn convert_action(a: &template::Action) -> job::Action {
    job::Action {
        command: a.command.clone(),
        args: a.args.clone(),
        timeout: a.timeout.clone(),
        cancelation: a.cancelation.as_ref().map(|c| match c {
            template::CancelationMode::Terminate => job::CancelationMode::Terminate,
            template::CancelationMode::NotifyThenTerminate {
                notify_period_in_seconds,
            } => job::CancelationMode::NotifyThenTerminate {
                notify_period_in_seconds: notify_period_in_seconds.clone(),
            },
            template::CancelationMode::DeferredMode {
                mode,
                notify_period_in_seconds,
            } => job::CancelationMode::DeferredMode {
                mode: mode.clone(),
                notify_period_in_seconds: notify_period_in_seconds.clone(),
            },
        }),
    }
}

fn convert_step_script(s: &template::StepScript) -> job::StepScript {
    job::StepScript {
        let_bindings: s.let_bindings.clone(),
        actions: job::StepActions {
            on_run: convert_action(&s.actions.on_run),
        },
        embedded_files: s
            .embedded_files
            .as_ref()
            .map(|files| files.iter().map(convert_embedded_file).collect()),
    }
}

fn convert_embedded_file(f: &template::EmbeddedFile) -> job::EmbeddedFile {
    job::EmbeddedFile {
        name: f.name.clone(),
        file_type: f.file_type,
        filename: f.filename.clone(),
        data: f.data.clone(),
        runnable: f.runnable,
        end_of_line: f.end_of_line,
    }
}

/// Convert a template Environment (a `jobEnvironments` entry, a Step
/// Environment, or an Environment Template's `environment`) to a
/// [`job::Environment`] (SESSION scope — keep FormatString), with an empty
/// symbol table ([`job::Environment::resolved_symtab`]).
#[must_use]
pub fn convert_environment(env: &template::Environment) -> job::Environment {
    convert_environment_with_symtab(env, None)
}

/// Convert a template Environment to a [`job::Environment`] whose symbol table
/// ([`job::Environment::resolved_symtab`]) is the symbols of `symtab` that this
/// environment's format strings and `let` bindings reference, and empty when
/// `symtab` is `None`.
#[must_use]
pub fn convert_environment_with_symtab(
    env: &template::Environment,
    symtab: Option<&SymbolTable>,
) -> job::Environment {
    let converted = job::Environment {
        name: env.name.clone(),
        description: env.description.as_ref().map(|d| d.0.clone()),
        // §4 item 8: carried as written; validation (pass 12) has rejected
        // every entry that is not `service: <name>` naming a Service the
        // Environment may depend on.
        dependencies: env
            .dependencies
            .as_ref()
            .map(|deps| deps.iter().map(job::StepDependency::from).collect()),
        script: env.script.as_ref().map(|s| job::EnvironmentScript {
            let_bindings: s.let_bindings.clone(),
            actions: job::EnvironmentActions {
                on_enter: s.actions.on_enter.as_ref().map(convert_action),
                on_wrap_env_enter: s.actions.on_wrap_env_enter.as_ref().map(convert_action),
                on_wrap_task_run: s.actions.on_wrap_task_run.as_ref().map(convert_action),
                on_wrap_env_exit: s.actions.on_wrap_env_exit.as_ref().map(convert_action),
                on_wrap_service_enter: s.actions.on_wrap_service_enter.as_ref().map(convert_action),
                on_wrap_service_run: s.actions.on_wrap_service_run.as_ref().map(convert_action),
                on_wrap_service_health_check: s
                    .actions
                    .on_wrap_service_health_check
                    .as_ref()
                    .map(convert_action),
                on_wrap_service_exit: s.actions.on_wrap_service_exit.as_ref().map(convert_action),
                on_exit: s.actions.on_exit.as_ref().map(convert_action),
                on_daemon_run: s.actions.on_daemon_run.as_ref().map(convert_action),
                on_daemon_health_check: s
                    .actions
                    .on_daemon_health_check
                    .as_ref()
                    .map(convert_action),
                on_wrap_daemon_run: s.actions.on_wrap_daemon_run.as_ref().map(convert_action),
                on_wrap_daemon_health_check: s
                    .actions
                    .on_wrap_daemon_health_check
                    .as_ref()
                    .map(convert_action),
            },
            embedded_files: s
                .embedded_files
                .as_ref()
                .map(|files| files.iter().map(convert_embedded_file).collect()),
        }),
        variables: env.variables.clone(),
        ports: env.ports.clone(),
        health_check: env.health_check.clone(),
        restart_policy: env.restart_policy.clone(),
        resolved_symtab: crate::job::empty_symbol_table(),
    };
    match symtab {
        Some(st) => {
            let filtered = filter_symtab_for_environment(&converted, st);
            job::Environment {
                resolved_symtab: openjd_expr::SerializedSymbolTable::from_symtab(&filtered),
                ..converted
            }
        }
        None => converted,
    }
}

/// Evaluate let bindings and return a new symbol table with bound values.
///
/// `memory_limit` / `operation_limit` bound each binding's expression
/// evaluation (the Expression Language spec's "Memory-bounded evaluation"
/// budgets — `CallerLimits::max_eval_memory_bytes` /
/// `max_eval_operations`); `None` uses the spec-recommended defaults.
pub fn evaluate_let_bindings(
    bindings: &[String],
    symtab: &SymbolTable,
    library: Option<&openjd_expr::function_library::FunctionLibrary>,
    path_format: PathFormat,
    memory_limit: Option<usize>,
    operation_limit: Option<usize>,
) -> Result<SymbolTable, ModelError> {
    let mut result = symtab.clone();
    for binding in bindings {
        let eq_pos = binding.find('=').ok_or_else(|| {
            ModelError::Expression(ExpressionError::new(format!(
                "Missing '=' in let binding: {binding}"
            )))
        })?;
        let name = binding[..eq_pos].trim();
        let expr = binding[eq_pos + 1..].trim();
        let prefix = &binding
            [..eq_pos + 1 + binding[eq_pos + 1..].len() - binding[eq_pos + 1..].trim_start().len()];
        let parsed = openjd_expr::ParsedExpression::new(expr).map_err(|e| {
            ModelError::Expression(ExpressionError::new(format!(
                "Error evaluating let binding '{name}': {}",
                e.message_with_expr_prefix(prefix)
            )))
        })?;
        let mut builder = parsed.with_path_format(path_format);
        if let Some(lib) = library {
            builder = builder.with_library(lib);
        }
        if let Some(m) = memory_limit {
            builder = builder.with_memory_limit(m);
        }
        if let Some(o) = operation_limit {
            builder = builder.with_operation_limit(o);
        }
        let value = builder.evaluate(&[&result as &SymbolTable]).map_err(|e| {
            ModelError::Expression(ExpressionError::new(format!(
                "Error evaluating let binding '{name}': {}",
                e.message_with_expr_prefix(prefix)
            )))
        })?;
        result.set(name, value).map_err(|e| {
            ModelError::Expression(ExpressionError::new(format!(
                "Error setting let binding '{name}': {e}"
            )))
        })?;
    }
    Ok(result)
}

// ── Host-context symbol table filtering ─────────────────────────────
//
// `resolved_symtab` is transported to the worker host that runs the job.
// The host evaluates the format strings that remain unresolved after job
// creation, so we filter the full symbol table down to exactly the symbols
// those format strings reference. Most of these are host-context
// (SESSION/TASK scope); action `timeout`/`notifyPeriodInSeconds` are
// template scope (validation restricts them to job-creation-stage symbols)
// but also resolve on the worker, so their references are included too.
//
// Step and Environment have different sets of these format strings:
//   Step  — step-level let bindings, script (actions, embedded files,
//           script-level let bindings), and step-scoped environments
//           (the same fields as Env below).
//   Env   — variables, script (actions, embedded files, script-level
//           let bindings).
//
// Both apply the RawParam fallback uniformly: for PATH-typed parameters,
// `Param.X` is absent from the template-scope symtab, so when a format
// string references `Param.X` we include `RawParam.X` instead, allowing
// the session to construct `Param.X` with path mapping at runtime.

fn filter_symtab_for_step(
    full: &SymbolTable,
    script: Option<&job::StepScript>,
    step_environments: &Option<Vec<job::Environment>>,
    step_let_bindings: Option<&[String]>,
) -> SymbolTable {
    let mut filtered = SymbolTable::new();

    if let Some(bindings) = step_let_bindings {
        collect_let_binding_refs(bindings, full, &mut filtered);
    }

    if let Some(s) = script {
        s.actions
            .on_run
            .command
            .copy_used_symtab_values(full, &mut filtered);
        if let Some(args) = &s.actions.on_run.args {
            for a in args {
                a.copy_used_symtab_values(full, &mut filtered);
            }
        }
        if let Some(t) = &s.actions.on_run.timeout {
            t.copy_used_symtab_values(full, &mut filtered);
        }
        match &s.actions.on_run.cancelation {
            Some(job::CancelationMode::NotifyThenTerminate {
                notify_period_in_seconds: Some(n),
            }) => n.copy_used_symtab_values(full, &mut filtered),
            Some(job::CancelationMode::DeferredMode {
                mode,
                notify_period_in_seconds,
            }) => {
                mode.copy_used_symtab_values(full, &mut filtered);
                if let Some(n) = notify_period_in_seconds {
                    n.copy_used_symtab_values(full, &mut filtered);
                }
            }
            _ => {}
        }
        if let Some(files) = &s.embedded_files {
            for f in files {
                if let Some(d) = &f.data {
                    d.copy_used_symtab_values(full, &mut filtered);
                }
            }
        }
        if let Some(bindings) = &s.let_bindings {
            collect_let_binding_refs(bindings, full, &mut filtered);
        }
    }

    if let Some(envs) = step_environments {
        for env in envs {
            copy_env_refs(env, full, &mut filtered);
        }
    }

    // For PATH/LIST[PATH] params, Param.X is excluded from the template-scope symtab
    // (host-context only). When a format string references Param.X and it's missing from
    // full, include RawParam.X so the session can construct Param.X with path mapping.
    let all_symbols = collect_all_accessed_symbols(script, step_environments, step_let_bindings);
    include_raw_param_fallbacks(&all_symbols, full, &mut filtered);

    filtered
}

/// For PATH/LIST[PATH] params, `Param.X` is excluded from the template-scope symtab
/// (host-context only). When a format string references `Param.X` and it's missing from
/// `full`, include `RawParam.X` so the session can construct `Param.X` with path mapping.
pub(super) fn include_raw_param_fallbacks(
    symbols: &std::collections::HashSet<String>,
    full: &SymbolTable,
    filtered: &mut SymbolTable,
) {
    for symbol in symbols {
        if let Some(rest) = symbol.strip_prefix("Param.") {
            // Extract just the parameter name (first component), ignoring
            // property/method access like Param.X.name or Param.X.upper().
            let param_name = rest.split('.').next().unwrap_or(rest);
            let param_key = format!("Param.{param_name}");
            if full.get_value(&param_key).is_none() {
                let raw_key = format!("RawParam.{param_name}");
                copy_symbol_value(&raw_key, full, filtered);
            }
        }
    }
}

/// Collect all symbol names accessed by format strings in a step's script,
/// step environments, and let bindings.
fn collect_all_accessed_symbols(
    script: Option<&job::StepScript>,
    step_environments: &Option<Vec<job::Environment>>,
    step_let_bindings: Option<&[String]>,
) -> std::collections::HashSet<String> {
    let mut symbols = std::collections::HashSet::new();

    fn collect_from_fs(
        fs: &openjd_expr::FormatString,
        out: &mut std::collections::HashSet<String>,
    ) {
        out.extend(fs.accessed_symbols());
    }

    fn collect_from_action(a: &job::Action, out: &mut std::collections::HashSet<String>) {
        collect_from_fs(&a.command, out);
        if let Some(args) = &a.args {
            for fs in args {
                collect_from_fs(fs, out);
            }
        }
        if let Some(t) = &a.timeout {
            collect_from_fs(t, out);
        }
        match &a.cancelation {
            Some(job::CancelationMode::NotifyThenTerminate {
                notify_period_in_seconds: Some(n),
            }) => collect_from_fs(n, out),
            Some(job::CancelationMode::DeferredMode {
                mode,
                notify_period_in_seconds,
            }) => {
                collect_from_fs(mode, out);
                if let Some(n) = notify_period_in_seconds {
                    collect_from_fs(n, out);
                }
            }
            _ => {}
        }
    }

    if let Some(bindings) = step_let_bindings {
        symbols.extend(let_binding_accessed_symbols(bindings));
    }

    if let Some(s) = script {
        collect_from_action(&s.actions.on_run, &mut symbols);
        if let Some(files) = &s.embedded_files {
            for f in files {
                if let Some(d) = &f.data {
                    collect_from_fs(d, &mut symbols);
                }
            }
        }
        if let Some(bindings) = &s.let_bindings {
            symbols.extend(let_binding_accessed_symbols(bindings));
        }
    }

    if let Some(envs) = step_environments {
        for env in envs {
            symbols.extend(collect_env_accessed_symbols(env));
        }
    }

    symbols
}

/// The symbols the right-hand sides of `name = expr` let bindings access.
///
/// Bindings have already been validated by this point. They are parsed here
/// only to discover referenced symbols for the filtered symtab, so a parse
/// failure is unreachable but harmless: its symbols just don't appear.
/// A reference to an earlier binding in the same `let` is returned like any
/// other name. The caller looks each name up in the job-creation symtab, and
/// a name that isn't there is skipped.
fn let_binding_accessed_symbols(bindings: &[String]) -> std::collections::HashSet<String> {
    let mut symbols = std::collections::HashSet::new();
    for binding in bindings {
        if let Some(eq_pos) = binding.find('=') {
            let expr = binding[eq_pos + 1..].trim();
            if let Ok(parsed) = openjd_expr::eval::ParsedExpression::new(expr) {
                symbols.extend(parsed.accessed_symbols().iter().cloned());
            }
        }
    }
    symbols
}

fn collect_let_binding_refs(bindings: &[String], full: &SymbolTable, filtered: &mut SymbolTable) {
    for symbol in let_binding_accessed_symbols(bindings) {
        copy_symbol_value(&symbol, full, filtered);
    }
}

fn collect_env_action_refs(
    actions: &job::EnvironmentActions,
    full: &SymbolTable,
    filtered: &mut SymbolTable,
) {
    for action in actions.iter_actions() {
        action.command.copy_used_symtab_values(full, filtered);
        if let Some(args) = &action.args {
            for a in args {
                a.copy_used_symtab_values(full, filtered);
            }
        }
        if let Some(t) = &action.timeout {
            t.copy_used_symtab_values(full, filtered);
        }
        match &action.cancelation {
            Some(job::CancelationMode::NotifyThenTerminate {
                notify_period_in_seconds: Some(n),
            }) => n.copy_used_symtab_values(full, filtered),
            // A deferred (format-string) cancelation mode and its period are
            // resolved at run time; their referenced symbols must survive the
            // filter or resolution fails with "Undefined variable". Keep in
            // sync with collect_env_accessed_symbols below, which collects
            // the same fields for the RawParam.* fallback pass.
            Some(job::CancelationMode::DeferredMode {
                mode,
                notify_period_in_seconds,
            }) => {
                mode.copy_used_symtab_values(full, filtered);
                if let Some(n) = notify_period_in_seconds {
                    n.copy_used_symtab_values(full, filtered);
                }
            }
            _ => {}
        }
    }
}

/// Copy into `filtered` the symbols of `full` that an environment's
/// worker-resolved format strings and script `let` bindings reference.
/// Shared by Environments of the Job ([`filter_symtab_for_environment`]) and step
/// environments ([`filter_symtab_for_step`]); its `RawParam.*` counterpart
/// is [`collect_env_accessed_symbols`].
fn copy_env_refs(env: &job::Environment, full: &SymbolTable, filtered: &mut SymbolTable) {
    if let Some(vars) = &env.variables {
        for fs in vars.values() {
            fs.copy_used_symtab_values(full, filtered);
        }
    }
    if let Some(es) = &env.script {
        collect_env_action_refs(&es.actions, full, filtered);
        if let Some(files) = &es.embedded_files {
            for f in files {
                if let Some(d) = &f.data {
                    d.copy_used_symtab_values(full, filtered);
                }
            }
        }
        if let Some(bindings) = &es.let_bindings {
            collect_let_binding_refs(bindings, full, filtered);
        }
    }
    // RFC 0014: the daemon's numbers resolve on the worker too, in the
    // template scope of the action `timeout`s, which has no PATH `Param.*`
    // for them to read (pass 8's validate_daemon_numbers_fs rejects one,
    // pinned by test_env_daemon's daemon_numbers_cannot_read_path_parameters),
    // so they need no `RawParam.*` fallback and
    // collect_env_accessed_symbols leaves them out.
    for (_, fs) in env.daemon_numeric_fields() {
        fs.copy_used_symtab_values(full, filtered);
    }
}

fn filter_symtab_for_environment(env: &job::Environment, full: &SymbolTable) -> SymbolTable {
    let mut filtered = SymbolTable::new();
    copy_env_refs(env, full, &mut filtered);
    let symbols = collect_env_accessed_symbols(env);
    include_raw_param_fallbacks(&symbols, full, &mut filtered);
    filtered
}

/// The symbols the format strings and `let` bindings of `env` that job
/// creation carries forward read ([`collect_env_accessed_symbols`]), and
/// those its daemon's numbers read. The daemon's numbers are outside
/// `collect_env_accessed_symbols` (see [`copy_env_refs`]) but are checked
/// with the rest.
pub(super) fn carried_forward_symbols(
    env: &template::Environment,
) -> std::collections::HashSet<String> {
    let env = convert_environment(env);
    let mut symbols = collect_env_accessed_symbols(&env);
    for (_, fs) in env.daemon_numeric_fields() {
        symbols.extend(fs.accessed_symbols());
    }
    symbols
}

/// The Service counterpart of [`filter_symtab_for_environment`]: the
/// symbols the Service Session's host-resolved format strings reference —
/// `variables`, every action of the script (command, args, timeout,
/// cancelation), embedded-file `data`, and the `<ServiceScript>.let`
/// bindings — copied out of the Service's job-creation table (which holds
/// the resolved `<Service>.let` values), with the `RawParam.*` fallback for
/// PATH parameters.
fn filter_symtab_for_service(svc: &job::Service, full: &SymbolTable) -> SymbolTable {
    let mut filtered = SymbolTable::new();
    let mut symbols = std::collections::HashSet::new();
    if let Some(vars) = &svc.variables {
        for fs in vars.values() {
            fs.copy_used_symtab_values(full, &mut filtered);
            symbols.extend(fs.accessed_symbols());
        }
    }
    for action in svc.script.actions.iter_actions() {
        copy_action_refs(action, full, &mut filtered);
        collect_action_symbols(action, &mut symbols);
    }
    if let Some(files) = &svc.script.embedded_files {
        for f in files {
            if let Some(d) = &f.data {
                d.copy_used_symtab_values(full, &mut filtered);
                symbols.extend(d.accessed_symbols());
            }
        }
    }
    if let Some(bindings) = &svc.script.let_bindings {
        collect_let_binding_refs(bindings, full, &mut filtered);
        symbols.extend(let_binding_accessed_symbols(bindings));
    }
    include_raw_param_fallbacks(&symbols, full, &mut filtered);
    filtered
}

/// Copy the symbols one action's worker-resolved fields (command, args,
/// timeout, cancelation) reference from `full` into `filtered`.
fn copy_action_refs(action: &job::Action, full: &SymbolTable, filtered: &mut SymbolTable) {
    action.command.copy_used_symtab_values(full, filtered);
    if let Some(args) = &action.args {
        for a in args {
            a.copy_used_symtab_values(full, filtered);
        }
    }
    if let Some(t) = &action.timeout {
        t.copy_used_symtab_values(full, filtered);
    }
    match &action.cancelation {
        Some(job::CancelationMode::NotifyThenTerminate {
            notify_period_in_seconds: Some(n),
        }) => n.copy_used_symtab_values(full, filtered),
        Some(job::CancelationMode::DeferredMode {
            mode,
            notify_period_in_seconds,
        }) => {
            mode.copy_used_symtab_values(full, filtered);
            if let Some(n) = notify_period_in_seconds {
                n.copy_used_symtab_values(full, filtered);
            }
        }
        _ => {}
    }
}

/// The symbol names one action's worker-resolved fields access.
fn collect_action_symbols(action: &job::Action, out: &mut std::collections::HashSet<String>) {
    out.extend(action.command.accessed_symbols());
    if let Some(args) = &action.args {
        for fs in args {
            out.extend(fs.accessed_symbols());
        }
    }
    if let Some(t) = &action.timeout {
        out.extend(t.accessed_symbols());
    }
    match &action.cancelation {
        Some(job::CancelationMode::NotifyThenTerminate {
            notify_period_in_seconds: Some(n),
        }) => out.extend(n.accessed_symbols()),
        Some(job::CancelationMode::DeferredMode {
            mode,
            notify_period_in_seconds,
        }) => {
            out.extend(mode.accessed_symbols());
            if let Some(n) = notify_period_in_seconds {
                out.extend(n.accessed_symbols());
            }
        }
        _ => {}
    }
}

/// Collect all symbol names accessed by an environment's worker-resolved
/// format strings (host-context fields plus template-scope timeouts) and
/// script `let` bindings. Covers the same fields as [`copy_env_refs`].
fn collect_env_accessed_symbols(env: &job::Environment) -> std::collections::HashSet<String> {
    let mut symbols = std::collections::HashSet::new();
    if let Some(vars) = &env.variables {
        for fs in vars.values() {
            symbols.extend(fs.accessed_symbols());
        }
    }
    if let Some(es) = &env.script {
        for action in es.actions.iter_actions() {
            symbols.extend(action.command.accessed_symbols());
            if let Some(args) = &action.args {
                for fs in args {
                    symbols.extend(fs.accessed_symbols());
                }
            }
            if let Some(t) = &action.timeout {
                symbols.extend(t.accessed_symbols());
            }
            match &action.cancelation {
                Some(job::CancelationMode::NotifyThenTerminate {
                    notify_period_in_seconds: Some(n),
                }) => symbols.extend(n.accessed_symbols()),
                // Deferred (format-string) cancelation fields resolve at run
                // time; their symbols feed include_raw_param_fallbacks so a
                // PATH/LIST[PATH] Param.* referenced only here still gets its
                // RawParam.* fallback in the filtered symtab. Keep in sync
                // with collect_env_action_refs above.
                Some(job::CancelationMode::DeferredMode {
                    mode,
                    notify_period_in_seconds,
                }) => {
                    symbols.extend(mode.accessed_symbols());
                    if let Some(n) = notify_period_in_seconds {
                        symbols.extend(n.accessed_symbols());
                    }
                }
                _ => {}
            }
        }
        if let Some(files) = &es.embedded_files {
            for f in files {
                if let Some(d) = &f.data {
                    symbols.extend(d.accessed_symbols());
                }
            }
        }
        if let Some(bindings) = &es.let_bindings {
            symbols.extend(let_binding_accessed_symbols(bindings));
        }
    }
    symbols
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Job creation's check scope for a step script types each task
    /// parameter's `Task.Param.*` and `Task.RawParam.*` by
    /// `TaskParameterType::expr_type` and `raw_expr_type`, as template validation's task scope does (see
    /// `format_strings::scope`' test).
    #[test]
    fn task_check_scope_types_task_parameters_by_their_type() {
        let jt = crate::template::test_support::template_with_every_task_parameter_type();
        let st = &jt.steps[0];
        let script = st.resolve_syntax_sugar().unwrap();
        let mut errors = ValidationErrors::default();
        let symtab = build_task_check_symtab(
            st,
            &script,
            &SymbolTable::new(),
            true,
            &jt.default_validation_context(),
            &[],
            &mut errors,
            std::iter::empty(),
            std::iter::empty(),
        )
        .unwrap();
        assert!(errors.is_empty());
        let defs = &st
            .parameter_space
            .as_ref()
            .unwrap()
            .task_parameter_definitions;
        assert_eq!(defs.len(), 5);
        for tp in defs {
            let t = tp.task_param_type();
            for (key, want) in [
                (format!("Task.Param.{}", tp.name()), t.expr_type()),
                (format!("Task.RawParam.{}", tp.name()), t.raw_expr_type()),
            ] {
                assert_eq!(
                    symtab.get_value(&key),
                    Some(&openjd_expr::ExprValue::Unresolved(want)),
                    "{key}"
                );
            }
        }
    }
}
