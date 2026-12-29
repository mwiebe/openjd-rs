// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Validate or reject `ENV_DAEMON` features (RFC 0014, Template Schemas
//! §4.6): an Environment's daemon.
//!
//! Without the extension, each of an Environment's `ports`, `healthCheck`
//! and `restartPolicy`, and its script's `onDaemonRun` and
//! `onDaemonHealthCheck`, is an error ([`gate_environment`]); the
//! `onWrapDaemon*` hooks are gated with the other wrap hooks, in
//! [`super::wrap_actions`]. With it, each Environment is checked against
//! §4.6 constraints 2 to 5 ([`validate_environment`]): the daemon's fields
//! only with `onDaemonRun`, which needs a `healthCheck`; its `ports`; its
//! health check against its ports; and a literal `maxRestarts`. The
//! `Env.Port.*` scope (constraint 6) and the format strings of the numeric
//! fields are pass 8's ([`super::format_strings`]). The rules of §4.6.3
//! on wrapped daemons (constraint 8) are checked by [`WrappedDaemonCheck`],
//! here for what template validation knows, and over the combined Job when
//! the Job is created.

use super::format_strings::KnownEnableIfs;
use super::helpers::validate_identifier;
use super::service::{
    check_declared_health_check, check_literal_int, duplicate_port_name, repeated_names,
    shortened_name, CappedReports, MAX_PORTS,
};
use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::{
    Entrance, Entrances, Environment, EnvironmentDaemonPort, EnvironmentTemplate, JobTemplate,
    ServiceHealthCheck, ServicePortProtocol,
};
use crate::types::{ModelExtension, ValidationContext};
use std::collections::HashSet;

/// §4.6 constraint 3 (§4 item 12): a daemon's `ports`, given as `ports` at
/// `ports_path`, has 1 to [`MAX_PORTS`] entries, each named by an
/// `<Identifier>` within the identifier length limit, no two by the same
/// name. Its errors go to `report` one finding at a time, in this order:
///
/// 1. an empty list: `if provided, must not be empty.` at the list;
/// 2. a list over [`MAX_PORTS`]: the count error at the list, and its
///    entries are not checked one by one, so the errors stay bounded
///    whatever its length (Q14);
/// 3. otherwise, for each entry in turn, its errors: a name an earlier
///    entry has (`duplicate port name '<name>'.` at the entry, the name
///    shortened to 64 characters: the Service rule's [`repeated_names`] and
///    [`duplicate_port_name`]), then the name's own errors at its `name`.
///
/// The empty list's message is not the Service rule's
/// (`service::EMPTY_PORTS_MESSAGE`, `must not be empty.`): a daemon's
/// `ports` is optional, and an optional list says `if provided`, as a
/// `TCP_CONNECT` check's `ports` does.
///
/// Template validation (pass 13, [`validate_environment`]) reports every
/// finding. Job creation and `check_environment_templates` check the list
/// again, since a template edited after it was decoded can still break the
/// rule, and cap the findings (`report_invalid_daemon_port_names` in
/// `job/create_job/services.rs`).
pub(crate) fn check_daemon_ports(
    ports: &[EnvironmentDaemonPort],
    ports_path: &[PathElement],
    limits: &super::EffectiveLimits,
    report: &mut dyn FnMut(ValidationErrors),
) {
    let single = |message: String| {
        let mut found = ValidationErrors::default();
        found.add(ports_path, message);
        found
    };
    if ports.is_empty() {
        report(single("if provided, must not be empty.".to_string()));
        return;
    }
    if ports.len() > MAX_PORTS {
        report(single(format!(
            "must not contain more than {MAX_PORTS} elements."
        )));
        return;
    }
    let repeats = repeated_names(ports.iter().map(|p| p.name.as_str()));
    for ((i, port), repeat) in ports.iter().enumerate().zip(repeats) {
        let port_path = path_index(ports_path, i);
        let mut found = ValidationErrors::default();
        if repeat {
            found.add(&port_path, duplicate_port_name(&port.name));
        }
        validate_identifier(
            &port.name,
            "port name",
            &path_field(&port_path, "name"),
            limits,
            &mut found,
        );
        if !found.is_empty() {
            report(found);
        }
    }
}

/// Each of `env`'s daemon `ports` (none when it gives no `ports`), as its
/// name and protocol, in written order: what a health check is checked
/// against ([`check_declared_health_check`],
/// [`check_tcp_connect_ports`](super::service::check_tcp_connect_ports)).
fn daemon_port_protocols(env: &Environment) -> Vec<(&str, ServicePortProtocol)> {
    env.ports
        .iter()
        .flatten()
        .map(|p| (p.name.as_str(), p.protocol))
        .collect()
}

/// Template Schemas §4 item 13 constraint 1 (`ENV_DAEMON`): a daemon's
/// `TCP_CONNECT` health check, `health` at `hc_path`, needs a port with
/// protocol TCP among `env`'s `ports`. Unlike a Service's
/// (`service::check_tcp_connect_has_tcp_port`), a daemon's `ports` may be
/// omitted and its health check has no default, so this is reported
/// whenever the check is `TCP_CONNECT` and no port is TCP, with a message of
/// its own.
fn check_daemon_tcp_connect_has_tcp_port(
    env: &Environment,
    health: &ServiceHealthCheck,
    hc_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if matches!(health, ServiceHealthCheck::TcpConnect { .. })
        && env.daemon_tcp_port_names().next().is_none()
    {
        errors.add(
            hc_path,
            "a TCP_CONNECT health check has no TCP port to probe: the Environment declares \
             no port with protocol TCP, so a healthCheck of type STDOUT or COMMAND is \
             required (Template Schemas §4 item 13 constraint 1).",
        );
    }
}

/// The health-check rules of §4.6 constraints 2 and 4 for `env`'s daemon,
/// at `env_path`, in this order:
///
/// 1. constraint 2: a `healthCheck` is given, else `must be provided …` at
///    `healthCheck`, and nothing more is checked;
/// 2. §4 item 13 constraint 1: a `TCP_CONNECT` check has a TCP port to
///    probe;
/// 3. constraint 4 with §9.4 items 2 to 6, through the Service rule's
///    [`check_declared_health_check`]: each literal number a
///    `<posinteger>`, a `TCP_CONNECT` check's own `ports`, and a `STDOUT`
///    `failureThreshold` only beside `healthIntervalSeconds`.
///
/// Nothing for an Environment that defines no daemon: pass 13 reports its
/// daemon fields under constraint 2 instead (or, in a document that does
/// not list `ENV_DAEMON`, as fields that need the extension), which job
/// creation does not recheck. The one implementation of these rules:
/// template validation ([`validate_environment`]) reports every finding,
/// and job creation and `check_environment_templates` check them again,
/// since a template edited after it was decoded can still break them, and
/// cap the findings, each daemon's one finding
/// (`report_invalid_daemon_port_names` in `job/create_job/services.rs`).
pub(crate) fn daemon_health_check_errors(
    env: &Environment,
    env_path: &[PathElement],
) -> ValidationErrors {
    let mut found = ValidationErrors::default();
    if !env.defines_daemon() {
        return found;
    }
    let hc_path = path_field(env_path, "healthCheck");
    let Some(health) = &env.health_check else {
        found.add(
            &hc_path,
            "must be provided on an Environment whose script defines onDaemonRun; a \
             daemon's health check has no default (Template Schemas §4 item 13, §4.6 \
             constraint 2).",
        );
        return found;
    };
    check_daemon_tcp_connect_has_tcp_port(env, health, &hc_path, &mut found);
    check_declared_health_check(health, &daemon_port_protocols(env), &hc_path, &mut found);
    found
}

/// §4.6 constraint 4 for `env`'s daemon, at `env_path`: its script defines
/// `onDaemonHealthCheck` exactly when its health check is `COMMAND`.
/// Nothing for an Environment that defines no daemon or gives no health
/// check, which [`daemon_health_check_errors`] reports. The one
/// implementation of the rule, which template validation
/// ([`validate_environment`]) and, for a template edited after it was
/// decoded, job creation and `check_environment_templates`
/// (`report_invalid_daemon_port_names`) call.
pub(crate) fn daemon_probe_action_errors(
    env: &Environment,
    env_path: &[PathElement],
) -> ValidationErrors {
    let mut found = ValidationErrors::default();
    let Some(health) = env.health_check.as_ref().filter(|_| env.defines_daemon()) else {
        return found;
    };
    let actions_path = path_field(&path_field(env_path, "script"), "actions");
    let is_command = matches!(health, ServiceHealthCheck::Command { .. });
    let probe = env
        .script
        .as_ref()
        .and_then(|s| s.actions.on_daemon_health_check.as_ref());
    match (probe, is_command) {
        (None, true) => found.add(
            &actions_path,
            "onDaemonHealthCheck must be defined when healthCheck.type is COMMAND \
             (Template Schemas §4.6 constraint 4).",
        ),
        (Some(_), false) => found.add(
            &path_field(&actions_path, "onDaemonHealthCheck"),
            format!(
                "onDaemonHealthCheck must not be defined when healthCheck.type is {} \
                 (Template Schemas §4.6 constraint 4).",
                health.type_name()
            ),
        ),
        _ => {}
    }
    found
}

/// §4.6 constraint 1 (§1.1 item 3, §1.2 item 3): a document that lists
/// `ENV_DAEMON` also lists `EXPR`. Reports the error and returns `false`
/// when it does not; every `ENV_DAEMON` rule assumes `EXPR`, so the
/// document is then rejected with this error alone.
pub(super) fn check_expr_prerequisite(
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) -> bool {
    if !ctx.profile.has_extension(ModelExtension::EnvDaemon)
        || ctx.profile.has_extension(ModelExtension::Expr)
    {
        return true;
    }
    errors.add(
        &path_field(&[], "extensions"),
        "ENV_DAEMON requires EXPR; both must be listed in the template's `extensions` \
         (Template Schemas §4.6 constraint 1, RFC 0014).",
    );
    false
}

/// The `ENV_DAEMON` fields of `env` that are written, each with its path
/// relative to `env_path`, in schema order.
fn written_daemon_fields(
    env: &Environment,
    env_path: &[PathElement],
) -> Vec<(&'static str, Vec<PathElement>)> {
    let mut out = Vec::new();
    for (name, present) in [
        ("ports", env.ports.is_some()),
        ("healthCheck", env.health_check.is_some()),
        ("restartPolicy", env.restart_policy.is_some()),
    ] {
        if present {
            out.push((name, path_field(env_path, name)));
        }
    }
    if let Some(script) = &env.script {
        let actions_path = path_field(&path_field(env_path, "script"), "actions");
        for (name, present) in [
            ("onDaemonRun", script.actions.on_daemon_run.is_some()),
            (
                "onDaemonHealthCheck",
                script.actions.on_daemon_health_check.is_some(),
            ),
        ] {
            if present {
                out.push((name, path_field(&actions_path, name)));
            }
        }
    }
    out
}

/// Without `ENV_DAEMON`: each written daemon field of `env` is an error
/// (Template Schemas §4 items 12 to 14, §4.3 items 7 and 8). An Environment
/// Template that defines a daemon must list the extension itself (§1.2
/// item 3), so this applies to its `environment` too.
fn gate_environment(env: &Environment, env_path: &[PathElement], errors: &mut ValidationErrors) {
    for (name, path) in written_daemon_fields(env, env_path) {
        errors.add(&path, format!("{name} requires the ENV_DAEMON extension."));
    }
}

/// With `ENV_DAEMON`: Template Schemas §4.6 constraints 2 to 5 for `env`
/// at `env_path`.
fn validate_environment(
    env: &Environment,
    env_path: &[PathElement],
    limits: &super::EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    // Constraint 2: the daemon's fields only with onDaemonRun.
    if !env.defines_daemon() {
        for (name, path) in written_daemon_fields(env, env_path) {
            errors.add(
                &path,
                format!(
                    "{name} is permitted only on an Environment whose script defines \
                     onDaemonRun (Template Schemas §4.6 constraint 2)."
                ),
            );
        }
        return;
    }

    // Constraint 3 (§4 item 12): 1 to 10 ports, distinct identifier names.
    if let Some(ports) = &env.ports {
        check_daemon_ports(
            ports,
            &path_field(env_path, "ports"),
            limits,
            &mut |found| errors.errors.extend(found.errors),
        );
    }

    // Constraints 2 and 4: the health check, given (§4 item 13: it has no
    // default) and against the ports, then the action it probes with.
    errors
        .errors
        .extend(daemon_health_check_errors(env, env_path).errors);
    if env.health_check.is_none() {
        return;
    }
    errors
        .errors
        .extend(daemon_probe_action_errors(env, env_path).errors);

    // Constraint 5 (§4.6.2): a literal maxRestarts is 0 or greater; a
    // format string is checked when it is resolved, at job creation.
    if let Some(attempts) = env
        .restart_policy
        .as_ref()
        .and_then(|p| p.max_restarts.as_ref())
    {
        check_literal_int(
            attempts,
            &path_field(&path_field(env_path, "restartPolicy"), "maxRestarts"),
            0..=i64::MAX,
            "must be >= 0.",
            errors,
        );
    }
}

/// [`gate_environment`] or [`validate_environment`] for `env`, by whether
/// the document lists `ENV_DAEMON`.
fn check_environment(
    env: &Environment,
    env_path: &[PathElement],
    ctx: &ValidationContext,
    limits: &super::EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    if ctx.profile.has_extension(ModelExtension::EnvDaemon) {
        validate_environment(env, env_path, limits, errors);
    } else {
        gate_environment(env, env_path, errors);
    }
}

/// Validate or reject the `ENV_DAEMON` fields of every Environment of `jt`
/// (§4.6 constraints 2 to 5), then, with the extension, the rules of
/// §4.6.3 for what template validation knows ([`check_wrapped_daemons`]).
pub(super) fn validate_env_daemon_job_template(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    limits: &super::EffectiveLimits,
    known: &KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    let job_envs = jt.job_environments.as_deref().unwrap_or(&[]);
    let envs_path = path_field(&[], "jobEnvironments");
    for (k, env) in job_envs.iter().enumerate() {
        check_environment(env, &path_index(&envs_path, k), ctx, limits, errors);
    }
    for (i, step) in jt.steps.iter().enumerate() {
        let step_envs_path = path_field(
            &path_index(&path_field(&[], "steps"), i),
            "stepEnvironments",
        );
        for (j, env) in step.step_environments.iter().flatten().enumerate() {
            check_environment(env, &path_index(&step_envs_path, j), ctx, limits, errors);
        }
    }
    if ctx.profile.has_extension(ModelExtension::EnvDaemon) {
        check_wrapped_daemons(jt, known, errors);
    }
}

/// [`validate_env_daemon_job_template`] for an Environment Template: its
/// `environment`. Which Sessions enter it, and what they enter after it,
/// is known only in the combined Job, so §4.6.3 is checked when the Job is
/// created.
pub(super) fn validate_env_daemon_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
    limits: &super::EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    if let Some(env) = &et.environment {
        check_environment(env, &path_field(&[], "environment"), ctx, limits, errors);
    }
}

/// One Environment that the Sessions of an entity enter, in the order they
/// enter them, for the §4.6.3 check ([`WrappedDaemonCheck`]): the
/// Environment, its path, how messages name it (`'W', defined by the Job
/// Template`, `'D' (stepEnvironments of Step 'S')`), whether its document
/// declares `ENV_DAEMON`, and a key that identifies it among the
/// Environments of the Job.
pub(crate) struct EnteredEnvironment<'a, K> {
    pub(crate) env: &'a Environment,
    pub(crate) path: Vec<PathElement>,
    pub(crate) label: String,
    pub(crate) declares_env_daemon: bool,
    pub(crate) key: K,
}

/// Template Schemas §4.6.3, the one implementation for template validation
/// ([`check_wrapped_daemons`] here) and for the combined Job at job
/// creation (`check_wrapped_daemons` in `job/create_job/services.rs`):
/// fed the Environments each entity's Sessions enter, in order, it reports
/// a wrapping Environment that comes before one that defines
/// `onDaemonRun` and lacks either daemon hook (§4.3 WRAP_ACTIONS
/// constraint 6), with a remedy when the wrapper's document does not
/// declare `ENV_DAEMON`, and a wrapped daemon whose health check is
/// `TCP_CONNECT`. Each error names the first entity that has the pair and
/// is reported once for each pair of Environments; of one wrapper's hooks
/// errors, the first ten are reported and the rest counted in one error at
/// its `actions` ([`Self::finish`]), so a wrapper entered before many
/// daemons gives a bounded output (Q14). The labels name each Environment,
/// and the entity names each Step and Service, with its name shortened
/// (`shortened_name`), as SERVICE's §4.3 WRAP_ACTIONS constraint 6 messages
/// do (`specs/model/validation.md` "Echoed names" case 2), since a
/// wrapper's and an entity's labels are repeated in each of their errors.
///
/// Only a Session with exactly one wrapping Environment is checked: one
/// with more already breaks the single-layer rule (§4.3 WRAP_ACTIONS
/// constraint 2), which both stages report over the same Environments, so
/// which of its wrappers would wrap a daemon has no answer. A sequence of
/// Environments already checked is not checked again, so many entities
/// with the same Environments cost one check.
pub(crate) struct WrappedDaemonCheck<K> {
    reported_hooks: HashSet<(K, K)>,
    reported_tcp: HashSet<K>,
    checked: HashSet<Vec<K>>,
    /// Per wrapper, in the order first reported: its key, the path of its
    /// `actions` and its label, and the count of its hooks errors, which
    /// [`Self::finish`] reports past the cap.
    hooks_counts: Vec<(K, Vec<PathElement>, String, CappedReports)>,
}

impl<K: Copy + Eq + std::hash::Hash> WrappedDaemonCheck<K> {
    pub(crate) fn new() -> Self {
        Self {
            reported_hooks: HashSet::new(),
            reported_tcp: HashSet::new(),
            checked: HashSet::new(),
            hooks_counts: Vec::new(),
        }
    }

    /// Report, for each wrapper with more hooks errors than the cap, the
    /// rest in one error at its `actions` (Q14). Call once, after every
    /// [`Self::check`].
    pub(crate) fn finish(self, errors: &mut ValidationErrors) {
        for (_, path, label, counts) in self.hooks_counts {
            counts.finish(
                errors,
                &path,
                &format!(
                    "Environments that define onDaemonRun and are entered after wrapping \
                     Environment {label}"
                ),
            );
        }
    }

    /// Check the Sessions of `entity` (`Step 'S'`, `Service 'C'`), which
    /// enter `entered` in order.
    pub(crate) fn check(
        &mut self,
        entity: &str,
        entered: &[EnteredEnvironment<'_, K>],
        errors: &mut ValidationErrors,
    ) {
        let mut wrappers = entered
            .iter()
            .enumerate()
            .filter(|(_, e)| e.env.defines_wrap_hooks());
        let (Some((w, wrapper)), None) = (wrappers.next(), wrappers.next()) else {
            return;
        };
        if !self.checked.insert(entered.iter().map(|e| e.key).collect()) {
            return;
        }
        let missing: Vec<&str> = wrapper
            .env
            .script
            .iter()
            .flat_map(|s| s.actions.daemon_wrap_hooks())
            .filter(|(_, slot)| slot.is_none())
            .map(|(name, _)| name)
            .collect();
        for daemon in entered[w + 1..].iter().filter(|e| e.env.defines_daemon()) {
            if !missing.is_empty() && self.reported_hooks.insert((wrapper.key, daemon.key)) {
                let actions_path = path_field(&path_field(&wrapper.path, "script"), "actions");
                let w = match self
                    .hooks_counts
                    .iter()
                    .position(|(k, ..)| *k == wrapper.key)
                {
                    Some(w) => w,
                    None => {
                        self.hooks_counts.push((
                            wrapper.key,
                            actions_path.clone(),
                            wrapper.label.clone(),
                            CappedReports::default(),
                        ));
                        self.hooks_counts.len() - 1
                    }
                };
                let note = if wrapper.declares_env_daemon {
                    ""
                } else {
                    " Its document does not declare the ENV_DAEMON extension, so it cannot \
                     define them: declare ENV_DAEMON and define them, or have the daemon's \
                     Environment entered before the wrapper, or, with ENV_PARAMS, let the Steps \
                     that enter the wrapper leave the daemon's Environment out."
                };
                self.hooks_counts[w].3.add(errors, &actions_path, || {
                    format!(
                        "the Sessions of {entity} enter wrapping Environment {}, and then the \
                         Environment {}, which defines onDaemonRun, so the wrapper must define \
                         onWrapDaemonRun and onWrapDaemonHealthCheck; missing: {} (Template \
                         Schemas §4.3 WRAP_ACTIONS constraint 6, §4.6.3).{note}",
                        wrapper.label,
                        daemon.label,
                        missing.join(", ")
                    )
                });
            }
            if matches!(
                daemon.env.health_check,
                Some(ServiceHealthCheck::TcpConnect { .. })
            ) && self.reported_tcp.insert(daemon.key)
            {
                errors.add(
                    &path_field(&daemon.path, "healthCheck"),
                    format!(
                        "the Sessions of {entity} enter the wrapping Environment {}, before the \
                         Environment {}, so its daemon is wrapped and may not have a TCP_CONNECT \
                         health check, which connects from the Worker Host; use STDOUT or \
                         COMMAND, whose probe runs through onWrapDaemonHealthCheck (Template \
                         Schemas §4.6.3).",
                        wrapper.label, daemon.label
                    ),
                );
            }
        }
    }
}

/// [`WrappedDaemonCheck`] at template validation: for the Sessions of each
/// Step, and of each Service, the Environments of the Job Template they are
/// known to enter, in order (the Job Environments that [`Entrances`] knows
/// them to enter, then, for a Step, its Step Environments whose `enableIf`
/// is known to be `true`). A case that depends on an Environment no Session
/// is known to enter here, or on an attached Environment Template, is
/// checked when the Job is created.
fn check_wrapped_daemons(jt: &JobTemplate, known: &KnownEnableIfs, errors: &mut ValidationErrors) {
    // `(None, k)` for `jobEnvironments[k]`, `(Some(i), j)` for `steps[i] ->
    // stepEnvironments[j]`.
    type Key = (Option<usize>, usize);
    let job_envs = jt.job_environments.as_deref().unwrap_or(&[]);
    let job_envs_path = path_field(&[], "jobEnvironments");
    let entrances = Entrances::from_known_enable_ifs(jt, known);
    let job_entered = |row: &[Entrance]| -> Vec<EnteredEnvironment<'_, Key>> {
        job_envs
            .iter()
            .zip(row)
            .enumerate()
            .filter(|(_, (_, e))| **e == Entrance::Enters)
            .map(|(k, (env, _))| EnteredEnvironment {
                env,
                path: path_index(&job_envs_path, k),
                label: format!(
                    "'{}', defined by the Job Template",
                    shortened_name(&env.name)
                ),
                // The Job Template lists ENV_DAEMON: this runs only then.
                declares_env_daemon: true,
                key: (None, k),
            })
            .collect()
    };
    let mut check = WrappedDaemonCheck::new();
    for (i, step) in jt.steps.iter().enumerate() {
        let mut entered = job_entered(&entrances.steps[i]);
        let step_envs_path = path_field(
            &path_index(&path_field(&[], "steps"), i),
            "stepEnvironments",
        );
        for (j, env) in step.step_environments.iter().flatten().enumerate() {
            if known.step_environment(i, j) == Some(true) {
                entered.push(EnteredEnvironment {
                    env,
                    path: path_index(&step_envs_path, j),
                    label: format!(
                        "'{}' (stepEnvironments of Step '{}')",
                        shortened_name(&env.name),
                        shortened_name(&step.name)
                    ),
                    declares_env_daemon: true,
                    key: (Some(i), j),
                });
            }
        }
        check.check(
            &format!("Step '{}'", shortened_name(&step.name)),
            &entered,
            errors,
        );
    }
    for (k, svc) in jt.services().iter().enumerate() {
        // Named as SERVICE messages other than a cycle's name a Service
        // (`shortened_name`), and as job creation's check names its
        // requester.
        check.check(
            &format!("Service '{}'", shortened_name(&svc.name)),
            &job_entered(&entrances.services[k]),
            errors,
        );
    }
    check.finish(errors);
}
