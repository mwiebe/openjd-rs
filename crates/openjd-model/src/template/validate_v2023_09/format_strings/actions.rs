// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

use openjd_expr::symbol_table::SymbolTable;

use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::*;

use openjd_expr::FormatString;

use super::constraints::{
    ResolvedConstraint, NOTIFY_PERIOD_CONSTRAINT, SERVICE_MAX_RESTARTS_CONSTRAINT,
    SERVICE_SECONDS_CONSTRAINT, TIMEOUT_CONSTRAINT,
};
use super::eval::{validate_fs_with, FsEval};
use super::lets::let_names;
use super::scope::{add_wrap_hook_scope, add_wrapped_action_scope, FsCtx};

/// Pass-8 checks for one step script (§3.5), rooted at `script_path`:
/// script-level `let` bindings (evaluated into `task_symtab`, the Step's
/// task scope), the body ([`validate_step_script_body`]), and
/// comprehension-variable rules against the Step and script `let` names.
/// `step_lets` are the Step's `let` bindings and `step_template_symtab` its
/// template scope. The names are taken from the bindings where they are
/// needed and dropped, so they are not held while the body is checked.
///
/// Shared by the authored `script` field and the desugared SimpleAction
/// forms (§8); the latter run it into a scratch collection rooted at `[]`
/// and re-root the paths onto the sugar field via
/// [`SimpleActionKind::remap_desugared_path`].
pub(super) fn validate_step_script(
    f: &FsCtx<'_>,
    script: &StepScript,
    script_path: &[PathElement],
    step_lets: Option<&[String]>,
    task_symtab: &mut SymbolTable,
    step_template_symtab: &SymbolTable,
    errors: &mut ValidationErrors,
) {
    // Script-level `let` bindings are in task scope. `Task.File.*` is in
    // it: a Session allocates the files before it evaluates `let`. The
    // enclosing names are collected only when there are bindings to check.
    if let Some(bindings) = &script.let_bindings {
        f.validate_lets(
            Some(bindings),
            &path_field(script_path, "let"),
            &let_names(step_lets),
            task_symtab,
            &f.host,
            errors,
        );
    }
    validate_step_script_body(
        f,
        script,
        task_symtab,
        step_template_symtab,
        script_path,
        errors,
    );
    if !f.expr {
        return;
    }
    let action_path = path_field(&path_field(script_path, "actions"), "onRun");
    let mut all_let_names = let_names(step_lets);
    all_let_names.extend(let_names(script.let_bindings.as_deref()));
    if all_let_names.is_empty() {
        return;
    }
    let action = &script.actions.on_run;
    if let Err(e) = action.command.validate_comprehension_vars(&all_let_names) {
        errors.add(&path_field(&action_path, "command"), e.to_string());
    }
    let args_path = path_field(&action_path, "args");
    for (j, arg) in action.args.iter().flatten().enumerate() {
        if let Err(e) = arg.validate_comprehension_vars(&all_let_names) {
            errors.add(&path_index(&args_path, j), e.to_string());
        }
    }
    // Embedded-file `data` sees the same `let` names as `args` (a
    // SimpleAction's `script` desugars to it).
    let files_path = path_field(script_path, "embeddedFiles");
    for (j, file) in script.embedded_files.iter().flatten().enumerate() {
        if let Some(data) = &file.data {
            if let Err(e) = data.validate_comprehension_vars(&all_let_names) {
                errors.add(
                    &path_field(&path_index(&files_path, j), "data"),
                    e.to_string(),
                );
            }
        }
    }
}

/// The format strings of a step script's body at `script_path`: the
/// `onRun` action's `command` and `args` in `symtab`, its task scope, its
/// `timeout` and `cancelation` in `template_symtab`, the Step's template
/// scope, and each embedded file's `data` in `symtab`. Pass 8 and job
/// creation's re-check ([`check_carried_forward_step_script`](super::carried_forward::check_carried_forward_step_script)) both run it.
pub(super) fn validate_step_script_body(
    f: &FsCtx<'_>,
    script: &StepScript,
    symtab: &SymbolTable,
    template_symtab: &SymbolTable,
    script_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let action_path = path_field(&path_field(script_path, "actions"), "onRun");
    let action = &script.actions.on_run;
    let max_arg_len = f.ctx.caller_limits.max_resolved_arg_len;
    validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
    // `timeout` and `notifyPeriodInSeconds` are plain `@fmtstring`, resolved
    // at job creation before any Session exists, so they are in template
    // scope: no `Session.*`, `Task.*`, `Env.File.*`, or host functions.
    validate_action_timing_fs(action, template_symtab, &f.template, &action_path, errors);
    check_embedded_files_data(
        f,
        script.embedded_files.as_deref(),
        symtab,
        script_path,
        errors,
    );
}

/// Validate an action's template-scope numeric/enum fields: `timeout`
/// against [`TIMEOUT_CONSTRAINT`], and the cancelation's deferred `mode`
/// ([`ResolvedConstraint::CancelationMode`]) and `notifyPeriodInSeconds`
/// ([`NOTIFY_PERIOD_CONSTRAINT`]) — the latter two reported at the
/// `cancelation` path. `symtab`/`ev` are the template scope (plus the
/// unresolved `WrappedAction.*` scope for an RFC 0008 wrap hook).
///
/// Shared by pass 8 and the job-creation re-check, so the constraints,
/// target types, paths, and messages cannot drift between the stages.
fn validate_action_timing_fs(
    action: &Action,
    symtab: &SymbolTable,
    ev: &FsEval,
    action_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if let Some(timeout) = &action.timeout {
        validate_fs_with(
            timeout,
            symtab,
            ev,
            &path_field(action_path, "timeout"),
            Some(&TIMEOUT_CONSTRAINT),
            errors,
        );
    }
    let (mode_fs, notify_fs) = match &action.cancelation {
        Some(CancelationMode::NotifyThenTerminate {
            notify_period_in_seconds,
        }) => (None, notify_period_in_seconds.as_ref()),
        Some(CancelationMode::DeferredMode {
            mode,
            notify_period_in_seconds,
        }) => (Some(mode), notify_period_in_seconds.as_ref()),
        _ => (None, None),
    };
    if let Some(mode) = mode_fs {
        validate_fs_with(
            mode,
            symtab,
            ev,
            &path_field(action_path, "cancelation"),
            Some(&ResolvedConstraint::CancelationMode),
            errors,
        );
    }
    if let Some(notify) = notify_fs {
        validate_fs_with(
            notify,
            symtab,
            ev,
            &path_field(action_path, "cancelation"),
            Some(&NOTIFY_PERIOD_CONSTRAINT),
            errors,
        );
    }
}

/// [`validate_action_timing_fs`] for every action of an environment
/// script. On the plain lifecycle actions (`onEnter`/`onExit`) these
/// fields resolve at job creation, before any session exists, so they
/// validate against the template-scope `template_symtab`. On the RFC 0008
/// wrap hooks they resolve at run time with the `WrappedAction.*`
/// variables seeded — that is what makes round-trip forwarding
/// (`timeout: "{{WrappedAction.Timeout}}"`,
/// `mode: "{{WrappedAction.Cancelation.Mode}}"`) possible — so they see
/// that scope too, unresolved, with the hook's companion group
/// (`WrappedEnv.Name`, `WrappedStep.Name`, or the RFC 0009
/// `WrappedService.*`): the runtime resolves a hook's timing fields
/// against the same symbol table as its command and args, so the two
/// scopes must agree.
fn validate_env_actions_timing_fs(
    script: &EnvironmentScript,
    template_symtab: &SymbolTable,
    template_ev: &FsEval,
    actions_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let wrap_hook_scopes: Vec<(&str, WrapHookScope)> = script
        .actions
        .wrap_hooks()
        .iter()
        .map(|(name, _, extra)| (*name, *extra))
        .collect();
    for (name, action) in script.actions.iter_named() {
        let action_path = path_field(actions_path, name);
        let scoped_symtab: SymbolTable;
        let field_symtab: &SymbolTable =
            if let Some((_, extra)) = wrap_hook_scopes.iter().find(|(hook, _)| *hook == name) {
                let mut st = template_symtab.clone();
                add_wrapped_action_scope(&mut st);
                add_wrap_hook_scope(&mut st, *extra);
                scoped_symtab = st;
                &scoped_symtab
            } else {
                template_symtab
            };
        validate_action_timing_fs(action, field_symtab, template_ev, &action_path, errors);
    }
}

/// Validate a format string in an action (command + args). When the
/// caller opted into `CallerLimits::max_resolved_arg_len`, the resolved
/// command string and each argv entry the args produce are bounded by it
/// (§5.1/§5.2 set no spec maximum — see the `ResolvedString` /
/// `ArgListItem` constraint docs).
fn validate_action_fs(
    action: &Action,
    symtab: &SymbolTable,
    ev: &FsEval,
    action_path: &[PathElement],
    max_resolved_arg_len: Option<usize>,
    errors: &mut ValidationErrors,
) {
    let command_constraint =
        max_resolved_arg_len.map(|max_len| ResolvedConstraint::ResolvedString { max_len });
    let arg_constraint =
        max_resolved_arg_len.map(|max_len| ResolvedConstraint::ArgListItem { max_len });
    validate_fs_with(
        &action.command,
        symtab,
        ev,
        &path_field(action_path, "command"),
        command_constraint.as_ref(),
        errors,
    );
    if let Some(args) = &action.args {
        let args_path = path_field(action_path, "args");
        for (j, arg) in args.iter().enumerate() {
            validate_fs_with(
                arg,
                symtab,
                ev,
                &path_index(&args_path, j),
                arg_constraint.as_ref(),
                errors,
            );
        }
    }
}

/// Each embedded file's `data` in `symtab` against the opt-in
/// `CallerLimits::max_resolved_data_len` cap (`filename` is a plain string
/// per the 2023-09 schema: no format-string check).
fn check_embedded_files_data(
    f: &FsCtx<'_>,
    files: Option<&[EmbeddedFile]>,
    symtab: &SymbolTable,
    script_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let files_path = path_field(script_path, "embeddedFiles");
    let data_constraint = f
        .ctx
        .caller_limits
        .max_resolved_data_len
        .map(|max_len| ResolvedConstraint::ResolvedString { max_len });
    for (j, file) in files.into_iter().flatten().enumerate() {
        let Some(data) = &file.data else { continue };
        let data_path = path_field(&path_index(&files_path, j), "data");
        validate_fs_with(
            data,
            symtab,
            &f.host,
            &data_path,
            data_constraint.as_ref(),
            errors,
        );
    }
}

/// The format strings of an Environment's body at `path`: its `variables`
/// values and every action's `command` and `args` in `symtab`, its session
/// scope; every action's `timeout` and `cancelation` in `template_symtab`
/// (the wrap hooks with their `WrappedAction.*` scope); each embedded
/// file's `data` in `symtab`; and the numbers of a daemon's `healthCheck`
/// and `restartPolicy` in `template_symtab` (RFC 0014), then, when
/// [`FsCtx::resolved_value_rules`] is set, the daemon's `STDOUT`
/// `failureThreshold` rule over their resolved values
/// ([`check_daemon_stdout_threshold`](super::carried_forward::check_daemon_stdout_threshold)).
/// Pass 8, `check_environment_templates`' re-run of it, and job
/// creation's re-check
/// ([`check_carried_forward_environment`](super::carried_forward::check_carried_forward_environment)) both run it.
pub(super) fn validate_env_body(
    f: &FsCtx<'_>,
    env: &Environment,
    symtab: &SymbolTable,
    template_symtab: &SymbolTable,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let vars_path = path_field(path, "variables");
    for (name, value) in env.variables.iter().flatten() {
        let var_path = path_field(&vars_path, name);
        // §4.4.2: an environment variable value is at most
        // `max_env_var_value_len` (2048) characters. The value is
        // `@fmtstring[host]`, so the limit describes the resolved value; the
        // raw-text pass checks literal values against the same limit.
        validate_fs_with(
            value,
            symtab,
            &f.host,
            &var_path,
            Some(&ResolvedConstraint::Text {
                max_len: f.limits.max_env_var_value_len,
                forbid_control_chars: false,
                forbid_empty: false,
            }),
            errors,
        );
    }
    let Some(script) = &env.script else { return };
    let script_path = path_field(path, "script");
    let actions_path = path_field(&script_path, "actions");
    let max_arg_len = f.ctx.caller_limits.max_resolved_arg_len;
    if let Some(action) = &script.actions.on_enter {
        let action_path = path_field(&actions_path, "onEnter");
        validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
    }
    // RFC 0008: every wrap hook sees `WrappedAction.*`. `onWrapEnvEnter`
    // and `onWrapEnvExit` also see `WrappedEnv.Name`, `onWrapTaskRun`
    // `WrappedStep.Name`, and the four RFC 0009 `onWrapService*` hooks
    // `WrappedService.*`. A reference outside the hooks that have it is an
    // undefined variable.
    for (hook_name, action_opt, extra) in script.actions.wrap_hooks() {
        if let Some(action) = action_opt {
            let mut st = symtab.clone();
            add_wrapped_action_scope(&mut st);
            add_wrap_hook_scope(&mut st, extra);
            let action_path = path_field(&actions_path, hook_name);
            validate_action_fs(action, &st, &f.host, &action_path, max_arg_len, errors);
        }
    }
    if let Some(action) = &script.actions.on_exit {
        let action_path = path_field(&actions_path, "onExit");
        validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
    }
    // RFC 0014: the daemon and its probe run with the Environment active,
    // in its session scope (Template Schemas §4.6 item 1).
    for (name, action) in [
        ("onDaemonRun", &script.actions.on_daemon_run),
        (
            "onDaemonHealthCheck",
            &script.actions.on_daemon_health_check,
        ),
    ] {
        if let Some(action) = action {
            let action_path = path_field(&actions_path, name);
            validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
        }
    }
    validate_env_actions_timing_fs(script, template_symtab, &f.template, &actions_path, errors);
    validate_daemon_numbers_fs(f, env, template_symtab, path, errors);
    check_embedded_files_data(
        f,
        script.embedded_files.as_deref(),
        symtab,
        &script_path,
        errors,
    );
    if f.resolved_value_rules {
        super::carried_forward::check_daemon_stdout_threshold(
            f,
            env,
            template_symtab,
            path,
            errors,
        );
    }
}

/// The numeric `@fmtstring` fields of `env`'s daemon (RFC 0014), in
/// `template_symtab`, the scope of the Environment's action `timeout`s,
/// since they are resolved when the Job is created, as a Service's are
/// (Template Schemas §4.6.2, §9.5.1). So `Env.Port.*`, which is bound only
/// when a Session enters the Environment, is an undefined variable there.
/// Pass 8 and job creation's re-check both run it, through
/// [`validate_env_body`].
fn validate_daemon_numbers_fs(
    f: &FsCtx<'_>,
    env: &Environment,
    template_symtab: &SymbolTable,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    validate_health_and_restart_numbers_fs(
        f,
        env.health_check.as_ref(),
        env.restart_policy
            .as_ref()
            .and_then(|p| p.max_restarts.as_ref()),
        template_symtab,
        path,
        errors,
    );
}

/// The numeric `@fmtstring` fields of a `<ServiceHealthCheck>` and of a
/// restart policy's `maxRestarts`, of a Service (§9.5.1) or of an
/// Environment's daemon (§4.6.2), at `path` (the owner's): each health
/// check number a `<posinteger>`, `maxRestarts` 0 or greater, in `symtab`,
/// the owner's job-creation scope, with the template library.
pub(super) fn validate_health_and_restart_numbers_fs(
    f: &FsCtx<'_>,
    health_check: Option<&ServiceHealthCheck>,
    max_restarts: Option<&FormatString>,
    symtab: &SymbolTable,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if let Some(declared) = health_check {
        let hc_path = path_field(path, "healthCheck");
        for (name, value) in declared.numeric_fields() {
            if let Some(value) = value {
                validate_fs_with(
                    value,
                    symtab,
                    &f.template,
                    &path_field(&hc_path, name),
                    Some(&SERVICE_SECONDS_CONSTRAINT),
                    errors,
                );
            }
        }
    }
    if let Some(attempts) = max_restarts {
        validate_fs_with(
            attempts,
            symtab,
            &f.template,
            &path_field(&path_field(path, "restartPolicy"), "maxRestarts"),
            Some(&SERVICE_MAX_RESTARTS_CONSTRAINT),
            errors,
        );
    }
}

/// The format strings of a Service's body at `path`: its `variables`
/// values and every action's `command` and `args` in `symtab`, its
/// service-execution scope; every action's `timeout` and `cancelation` in
/// `template_symtab`, its job-creation scope; each embedded file's `data`
/// in `symtab`. Pass 8 and job creation's re-check
/// ([`check_carried_forward_service`](super::carried_forward::check_carried_forward_service)) both run it.
pub(super) fn validate_service_body(
    f: &FsCtx<'_>,
    svc: &Service,
    symtab: &SymbolTable,
    template_symtab: &SymbolTable,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let vars_path = path_field(path, "variables");
    for (name, value) in svc.variables.iter().flatten() {
        let var_path = path_field(&vars_path, name);
        // §4.4.2 applies through §9 item 9 (same schema as
        // `<Environment>.variables`).
        validate_fs_with(
            value,
            symtab,
            &f.host,
            &var_path,
            Some(&ResolvedConstraint::Text {
                max_len: f.limits.max_env_var_value_len,
                forbid_control_chars: false,
                forbid_empty: false,
            }),
            errors,
        );
    }
    let script_path = path_field(path, "script");
    let actions_path = path_field(&script_path, "actions");
    let max_arg_len = f.ctx.caller_limits.max_resolved_arg_len;
    for (name, action) in svc.script.actions.iter_named() {
        let action_path = path_field(&actions_path, name);
        validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
        // `timeout` and the cancelation fields are plain @fmtstring:
        // resolved at job creation in the <Service>.let scope.
        validate_action_timing_fs(action, template_symtab, &f.template, &action_path, errors);
    }
    check_embedded_files_data(
        f,
        svc.script.embedded_files.as_deref(),
        symtab,
        &script_path,
        errors,
    );
}

/// The comprehension-variable rules for an Environment's script against
/// its `let` names.
pub(super) fn validate_env_comprehensions(env: &Environment, errors: &mut ValidationErrors) {
    let Some(script) = &env.script else { return };
    let env_let_names = let_names(script.let_bindings.as_deref());
    if env_let_names.is_empty() {
        return;
    }
    let path: Vec<PathElement> = vec![];
    for action in script.actions.iter_actions() {
        if let Err(e) = action.command.validate_comprehension_vars(&env_let_names) {
            errors.add(&path, e.to_string());
        }
        for arg in action.args.iter().flatten() {
            if let Err(e) = arg.validate_comprehension_vars(&env_let_names) {
                errors.add(&path, e.to_string());
            }
        }
    }
}
