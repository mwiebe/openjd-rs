// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Validate or reject `WRAP_ACTIONS` features (RFC 0008), including the
//! RFC 0009 Service hooks.
//!
//! Seven fields on `<EnvironmentActions>` are gated by the `WRAP_ACTIONS`
//! extension:
//! - `onWrapEnvEnter`, `onWrapTaskRun`, `onWrapEnvExit` (RFC 0008)
//! - `onWrapServiceEnter`, `onWrapServiceRun`, `onWrapServiceHealthCheck`,
//!   `onWrapServiceExit` (RFC 0009) — these additionally require `SERVICE`.
//!
//! When the extension is not enabled, using any of these fields is a
//! validation error. When it is enabled, we additionally enforce the
//! constraints from RFC 0008 and RFC 0009 (Template Schemas §4.3,
//! "WRAP_ACTIONS extension constraints"):
//!
//! - **All-or-nothing** (constraint 1; without `SERVICE`). An environment
//!   that defines any of the three RFC 0008 wrap hooks must define all
//!   three.
//! - **Every action inside a wrapper is wrapped** (Template Schemas §4.3
//!   WRAP_ACTIONS constraint 6; with `SERVICE`, replacing the all-or-nothing
//!   rule). A wrapping environment — one that defines any wrap hook — must
//!   define the hook for every kind of action a kind of Session entering it
//!   may run inside it: `onWrapEnvEnter`, `onWrapTaskRun`, and `onWrapEnvExit`
//!   if any Task Session enters it, and `onWrapEnvEnter`, `onWrapEnvExit`, and
//!   the four `onWrapService*` hooks if any Service Session enters it. A hook
//!   for a kind of action that never runs inside it is permitted. The check is
//!   made here for a kind of Session known to enter the wrapper ([`Entrances`]
//!   for a `jobEnvironments` entry; its Step, for a Step Environment whose
//!   `enableIf` is known to be `true`), and otherwise when the Job is created;
//!   an Environment Template's wrapper is checked when the Job is created,
//!   against the Sessions that enter it in the combined Job.
//! - **Single-layer** (constraint 2). At most one environment in the session
//!   stack (the `jobEnvironments` entries and each step's step environments;
//!   in a Job Template that lists `ENV_PARAMS`, each step's Environment set:
//!   the `jobEnvironments` entries its sessions enter, by `activation` and
//!   its `environment:` entries, plus its step environments, less any whose
//!   `enableIf` is `false`; each Service's: the `jobEnvironments` entries its
//!   Sessions enter) may define any wrap hook. Template validation of a Job
//!   Template that lists `ENV_PARAMS` counts only the Environments certainly
//!   entered, and job creation checks each step's final set over the
//!   Environments of the Job, attached ones included;
//!   `check_environment_templates` counts the Environments of the Job
//!   certainly entered with the attachments known. All three decide each
//!   Environment's status with [`decide_job_environments`] and build a Step's
//!   layers from it with [`wrap_layers`], and report it with
//!   [`report_wrap_layers`] (for Services, [`report_service_wrap_layers`]),
//!   once for Steps or Services with the same layers.
//! - **EXPR prerequisite** (constraint 3). A template that lists
//!   `WRAP_ACTIONS` in `extensions:` must also list `EXPR`.

use super::env_params::{enable_if_reads, known_enable_if_for_step, RequesterKind};
use super::format_strings::KnownEnableIfs;
use super::helpers::{name_list, steps_phrase, ByValues};
use super::service::EchoedName;
use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::job::EnvironmentStatus;
use crate::template::actions::EnvironmentActions;
use crate::template::{
    decide_job_environments, Entrance, Entrances, Environment, EnvironmentParameterDefinition,
    EnvironmentTemplate, JobTemplate, KnownEntry, KnownStatus, StepTemplate, WrapHookScope,
};
use crate::types::{ModelExtension, ValidationContext};

/// Which extensions govern the wrap hooks, computed once per template.
#[derive(Debug, Clone, Copy)]
struct WrapGating {
    /// `WRAP_ACTIONS` is declared.
    wrap_active: bool,
    /// `SERVICE` is declared.
    service_active: bool,
    /// `ENV_DAEMON` is declared (RFC 0014).
    env_daemon_active: bool,
}

impl WrapGating {
    /// §4.3 WRAP_ACTIONS constraint 6 replaces the all-or-nothing rule:
    /// the document declares `SERVICE` or `ENV_DAEMON`.
    fn every_action_rule(self) -> bool {
        self.service_active || self.env_daemon_active
    }
}

/// The entities known at template validation to enter a wrapping
/// environment, one of each kind of Session, as messages name them
/// (`Step 'S'`, `Service 'C'`): §4.3 WRAP_ACTIONS constraint 6 is checked
/// here for each kind that has one.
#[derive(Default)]
struct KnownEntrants {
    task: Option<String>,
    service: Option<String>,
}

/// Check one environment's `<EnvironmentActions>` for wrap hook usage.
///
/// Reports every offending field individually so users see a complete list
/// rather than having to fix them one at a time. Also enforces the
/// all-or-nothing rule (RFC 0008) or, when `SERVICE` is declared, §4.3
/// WRAP_ACTIONS constraint 6 (RFC 0009) that replaces it, for the kinds of
/// Session `entrants` knows to enter the environment.
fn check_environment_actions(
    actions: &EnvironmentActions,
    actions_path: &[PathElement],
    entrants: &KnownEntrants,
    gating: WrapGating,
    errors: &mut ValidationErrors,
) {
    let wrap_hooks = actions.wrap_hooks();
    for (name, slot, scope) in wrap_hooks {
        if slot.is_none() {
            continue;
        }
        // The RFC 0009 hooks also need SERVICE, and the RFC 0014 hooks
        // ENV_DAEMON (Template Schemas §4.6 constraint 7).
        let other = match scope {
            WrapHookScope::Service => (!gating.service_active).then_some("SERVICE"),
            WrapHookScope::Daemon => (!gating.env_daemon_active).then_some("ENV_DAEMON"),
            WrapHookScope::EnvName | WrapHookScope::StepName => None,
        };
        let missing: String = match (gating.wrap_active, other) {
            (true, None) => continue,
            (false, None) => "the WRAP_ACTIONS extension".to_string(),
            (true, Some(other)) => format!("the {other} extension"),
            (false, Some(other)) => format!("the WRAP_ACTIONS and {other} extensions"),
        };
        errors.add(
            &path_field(actions_path, name),
            format!("{name} requires {missing}."),
        );
    }

    // The completeness rules are only enforced when WRAP_ACTIONS is active —
    // otherwise the per-hook errors above already cover it.
    if !gating.wrap_active {
        return;
    }

    // §4.6 constraint 7: the two daemon hooks are defined together or not
    // at all.
    if gating.env_daemon_active {
        let [(_, run), (_, probe)] = actions.daemon_wrap_hooks();
        if run.is_some() != probe.is_some() {
            errors.add(
                actions_path,
                "an environment that defines either of onWrapDaemonRun or \
                 onWrapDaemonHealthCheck must define both (Template Schemas §4.6 constraint 7).",
            );
        }
    }

    if gating.every_action_rule() {
        let defined = defined_wrap_hooks(&wrap_hooks);
        if let Some(message) = wrap_hook_rule_1(&defined, entrants.task.as_deref(), true) {
            errors.add(actions_path, message);
        }
        if let Some(message) = wrap_hook_rule_1(&defined, entrants.service.as_deref(), false) {
            errors.add(actions_path, message);
        }
        return;
    }

    // All-or-nothing rule (RFC 0008, without SERVICE or ENV_DAEMON): an
    // env that defines any of the three RFC 0008 wrap hooks must define all
    // three. The RFC 0009 Service hooks and the RFC 0014 daemon hooks are
    // not part of this count; each of them has already been rejected above
    // for lacking its extension.
    let rfc0008_hooks: Vec<_> = wrap_hooks
        .iter()
        .filter(|(_, _, scope)| !matches!(scope, WrapHookScope::Service | WrapHookScope::Daemon))
        .collect();
    let defined = rfc0008_hooks
        .iter()
        .filter(|(_, slot, _)| slot.is_some())
        .count();
    if defined > 0 && defined < rfc0008_hooks.len() {
        errors.add(
            actions_path,
            "an environment that defines any of onWrapEnvEnter, onWrapTaskRun, or onWrapEnvExit must define all three (RFC 0008).",
        );
    }
}

/// Template Schemas §4.3 WRAP_ACTIONS constraint 6 for one kind of Session:
/// the hooks a wrapping environment with the hooks `defined` (each name and
/// whether it is defined) must define for the actions that kind of Session
/// runs inside it — `onWrapEnvEnter`, `onWrapTaskRun`, and `onWrapEnvExit`
/// for a Task Session (`task`), and `onWrapEnvEnter`, `onWrapEnvExit`, and
/// the four `onWrapService*` hooks for a Service Session — and those of
/// them it lacks. `None` when nothing is missing or the environment defines
/// no wrap hook.
pub(crate) fn missing_wrap_hooks(
    defined: &[(&'static str, bool)],
    task: bool,
) -> Option<(Vec<&'static str>, Vec<&'static str>)> {
    if !defined.iter().any(|(_, d)| *d) {
        return None;
    }
    let is_defined = |name: &str| defined.iter().any(|(n, d)| *n == name && *d);
    let mut required: Vec<&'static str> = vec!["onWrapEnvEnter"];
    if task {
        required.push("onWrapTaskRun");
    }
    required.push("onWrapEnvExit");
    if !task {
        required.extend([
            "onWrapServiceEnter",
            "onWrapServiceRun",
            "onWrapServiceHealthCheck",
            "onWrapServiceExit",
        ]);
    }
    let missing: Vec<&'static str> = required
        .iter()
        .copied()
        .filter(|n| !is_defined(n))
        .collect();
    (!missing.is_empty()).then_some((required, missing))
}

/// `a`, `a and b`, or `a, b, and c`, for hook names in messages.
pub(crate) fn join_hook_names(names: &[&str]) -> String {
    join_names(names)
}

/// Template Schemas §4.3 WRAP_ACTIONS constraint 6 at template validation:
/// the message for a wrapping environment that the Sessions of `entrant`
/// (`Step 'S'`, `Service 'C'`) are known to enter, when it lacks hooks for
/// them; see [`missing_wrap_hooks`].
fn wrap_hook_rule_1(
    defined: &[(&'static str, bool)],
    entrant: Option<&str>,
    task: bool,
) -> Option<String> {
    let entrant = entrant?;
    let (required, missing) = missing_wrap_hooks(defined, task)?;
    Some(format!(
        "the Sessions of {entrant} enter this wrapping environment, which therefore must define \
         {}; missing: {} (Template Schemas §4.3 WRAP_ACTIONS constraint 6).",
        join_names(&required),
        missing.join(", ")
    ))
}

/// Each wrap hook's name and whether it is defined, from an
/// `<EnvironmentActions>`' `wrap_hooks()`, template or job side.
pub(crate) fn defined_wrap_hooks<A>(
    hooks: &[(&'static str, &Option<A>, WrapHookScope)],
) -> Vec<(&'static str, bool)> {
    hooks.iter().map(|(n, s, _)| (*n, s.is_some())).collect()
}

/// `a`, `a and b`, or `a, b, and c`.
fn join_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_string(),
        [a, b] => format!("{a} and {b}"),
        [init @ .., last] => format!("{}, and {last}", init.join(", ")),
    }
}

/// Walk one environment for WRAP_ACTIONS gating. `entrants` are the
/// entities known to enter it, for §4.3 WRAP_ACTIONS constraint 6.
fn check_env(
    env: &Environment,
    path: &[PathElement],
    entrants: KnownEntrants,
    gating: WrapGating,
    errors: &mut ValidationErrors,
) {
    if let Some(script) = &env.script {
        let actions_path = path_field(&path_field(path, "script"), "actions");
        check_environment_actions(&script.actions, &actions_path, &entrants, gating, errors);
    }
}

/// Enforce the EXPR prerequisite: when `WRAP_ACTIONS` is listed in a
/// template's `extensions:`, `EXPR` must also be listed (RFC 0008).
pub(super) fn check_expr_prerequisite(ctx: &ValidationContext, errors: &mut ValidationErrors) {
    let has_wrap = ctx.profile.has_extension(ModelExtension::WrapActions);
    let has_expr = ctx.profile.has_extension(ModelExtension::Expr);
    if has_wrap && !has_expr {
        errors.add(
            &path_field(&[], "extensions"),
            "WRAP_ACTIONS requires EXPR; both must be listed in the template's `extensions` (RFC 0008).",
        );
    }
}

fn gating_for(ctx: &ValidationContext) -> WrapGating {
    WrapGating {
        wrap_active: ctx.profile.has_extension(ModelExtension::WrapActions),
        service_active: ctx.profile.has_extension(ModelExtension::Service),
        env_daemon_active: ctx.profile.has_extension(ModelExtension::EnvDaemon),
    }
}

/// Validate RFC 0008 (and RFC 0009 Service hook) constraints for a job
/// template.
///
/// This runs regardless of whether `WRAP_ACTIONS` is enabled:
/// - When disabled, it rejects templates that attempt to use any of the
///   new fields.
/// - When enabled, it additionally enforces the EXPR prerequisite, the
///   all-or-nothing rule (or, with `SERVICE`, §4.3 WRAP_ACTIONS constraint
///   6 for the kinds of Session known to enter each wrapper), and the
///   single-wrap-layer rule per session.
pub(crate) fn validate_wrap_actions_job_template(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    let gating = gating_for(ctx);
    let active = gating.wrap_active;
    check_expr_prerequisite(ctx, errors);
    // Which entities are known to enter each Job Environment (Template
    // Schemas §4 item 8), for §4.3 WRAP_ACTIONS constraint 6 and the
    // Service Sessions' single-layer rule. Both apply only with
    // `WRAP_ACTIONS` and `SERVICE` or `ENV_DAEMON`: without either the
    // all-or-nothing rule replaces constraint 6, and without `SERVICE`
    // `services` is itself the error, so its consequences go unreported.
    // The table has an entry for every entity and Job Environment, so it is
    // not built otherwise.
    let entrances = (gating.wrap_active && gating.every_action_rule())
        .then(|| Entrances::from_known_enable_ifs(jt, known));
    let first_known = |of: fn(&Entrances) -> &[Vec<Entrance>], e: usize| {
        entrances
            .as_ref()
            .and_then(|t| of(t).iter().position(|row| row[e] == Entrance::Enters))
    };

    // Gate the hooks of every Environment, whatever is known about it.
    let job_envs = jt.job_environments.as_deref().unwrap_or(&[]);
    for (k, env) in job_envs.iter().enumerate() {
        let path = path_index(&path_field(&[], "jobEnvironments"), k);
        let entrants = KnownEntrants {
            task: first_known(|t| &t.steps, k).map(|s| {
                format!(
                    "Step '{}'",
                    super::service::shortened_name(&jt.steps[s].name)
                )
            }),
            service: first_known(|t| &t.services, k).map(|s| {
                format!(
                    "Service '{}'",
                    super::service::shortened_name(&jt.services()[s].name)
                )
            }),
        };
        check_env(env, &path, entrants, gating, errors);
    }
    // Single-wrap-layer enforcement (RFC 0008). A Session enters the
    // `jobEnvironments` entries and one Step's Step Environments, so each
    // Step's layers are the `jobEnvironments` entries and its own Step
    // Environments that define a wrap hook. Without ENV_PARAMS every Step's
    // Sessions enter the `jobEnvironments` entries, so their layers are named
    // once, and each Step adds only its own Step Environments'. With
    // ENV_PARAMS which `jobEnvironments` entries a Step's Sessions certainly
    // enter depends on the Step (§4, after item 10): [`known_step_statuses`]
    // decides them as job creation does, from what is known (§7.6 rule 5).
    // Anything not known is decided at job creation, which checks the final
    // set, so only a violation that holds whatever the expressions resolve
    // to is reported here. A Service's Sessions are held to the same rule
    // over the `jobEnvironments` entries they certainly enter (Template
    // Schemas §4 item 8).
    let env_params = ctx.profile.has_extension(ModelExtension::EnvParams);
    let job_layers: Vec<String> = if env_params {
        Vec::new()
    } else {
        job_envs
            .iter()
            .filter(|env| env.defines_wrap_hooks())
            .map(|env| format!("'{}'", env.name))
            .collect()
    };
    let reads = if env_params {
        job_environment_reads(jt, ctx)
    } else {
        Vec::new()
    };
    let mut steps = Vec::new();
    for (i, step) in jt.steps.iter().enumerate() {
        let base = path_index(&path_field(&[], "steps"), i);
        let envs_path = path_field(&base, "stepEnvironments");
        for (j, env) in step.step_environments.iter().flatten().enumerate() {
            // A Step Environment is entered only by its Step's Task
            // Sessions; they are known to enter it when its `enableIf` is
            // known to be `true` (§7.6 rule 5).
            let entrants = KnownEntrants {
                task: (known.step_environment(i, j) == Some(true))
                    .then(|| format!("Step '{}'", super::service::shortened_name(&step.name))),
                service: None,
            };
            check_env(env, &path_index(&envs_path, j), entrants, gating, errors);
        }
        if !active {
            continue;
        }
        let step_envs = step.step_environments.iter().flatten();
        let (job, own) = if env_params {
            known_step_statuses(jt, &reads, known, i, step)
        } else {
            (
                Vec::new(),
                vec![KnownStatus::Known(EnvironmentStatus::Entered); step_envs.clone().count()],
            )
        };
        let own = wrap_layers(job_envs.iter().zip(job), step_envs.zip(own));
        steps.push((i, step.name.as_str(), own));
    }
    report_wrap_layers(&job_layers, steps, |i, message| {
        errors.add(&path_index(&path_field(&[], "steps"), i), message);
    });
    let Some(entrances) = &entrances else {
        return;
    };
    // The Service Sessions' stacks: the Job Environments `entrances` knows
    // each Service's Sessions to enter.
    let services = jt
        .services()
        .iter()
        .zip(&entrances.services)
        .enumerate()
        .map(|(k, (svc, row))| {
            let entered = job_envs
                .iter()
                .zip(row)
                .enumerate()
                .map(|(e, (env, entrance))| {
                    let status = if *entrance == Entrance::Enters {
                        KnownStatus::Known(EnvironmentStatus::Entered)
                    } else {
                        KnownStatus::NotConsidered
                    };
                    (e, env, None, status)
                });
            (
                k,
                svc.name.as_str(),
                service_wrap_layers_of_documents(entered),
            )
        });
    report_service_wrap_layers(services, |k, message| {
        errors.add(&path_index(&path_field(&[], "services"), k), message);
    });
}

/// What template validation knows of `steps[i]` (`step`)'s Environments
/// before the Job is created (§4, after item 10; §7.6 rule 5), by §7.4.1
/// steps 4 and 6 as job creation takes them ([`decide_job_environments`]):
/// each `jobEnvironments` entry's status from its `activation`, own `enableIf` (as
/// [`known_enable_if_for_step`] knows it for the Step), the Step's entry
/// for it and its `exclusiveGroup`, as far as each is known, and each Step
/// Environment's from its `enableIf`. The Environment Templates to be
/// attached are not known, and one of them may come first in a group and
/// take it (§4 item 7), so a grouped `jobEnvironments` entry is never certainly
/// entered or disabled; it is certainly superseded where an earlier one of
/// its group would certainly be entered by itself. `reads` holds, per
/// `jobEnvironments` entry, the definitions its own `enableIf` reads
/// ([`job_environment_reads`]), found once for every Step.
pub(crate) fn known_step_statuses(
    jt: &JobTemplate,
    reads: &[Vec<&EnvironmentParameterDefinition>],
    known: &KnownEnableIfs,
    i: usize,
    step: &StepTemplate,
) -> (Vec<KnownStatus>, Vec<KnownStatus>) {
    let job_envs = jt.job_environments.as_deref().unwrap_or(&[]);
    let entries: Vec<KnownEntry> = job_envs
        .iter()
        .map(|env| known.entry_in_step(i, step, &env.name))
        .collect();
    let enabled = |k: usize| {
        let env = &job_envs[k];
        // The Step's first entry naming it supplies its values (§3.2
        // constraint 3 forbids a second).
        let supplied = step
            .dependencies
            .iter()
            .flatten()
            .find(|d| d.environment() == Some(env.name.as_str()))
            .and_then(|d| d.parameters.as_ref())
            .map(|p| &p.0)
            .filter(|_| entries[k] == KnownEntry::Enabled);
        known_enable_if_for_step(known.job_environment(k), &reads[k], supplied)
    };
    let job = decide_job_environments(
        job_envs
            .iter()
            .zip(&entries)
            .map(|(env, &entry)| (env, true, entry, true)),
        false,
        enabled,
        |_| {},
    )
    .into_iter()
    .map(|d| d.status)
    .collect();
    let step_envs = (0..step.step_environments.iter().flatten().count())
        .map(|j| KnownStatus::from_enable_if(known.step_environment(i, j)))
        .collect();
    (job, step_envs)
}

/// Per `jobEnvironments` entry of `jt`, the definitions its own `enableIf`
/// reads ([`enable_if_reads`]), for [`known_step_statuses`].
pub(crate) fn job_environment_reads<'a>(
    jt: &'a JobTemplate,
    ctx: &ValidationContext,
) -> Vec<Vec<&'a EnvironmentParameterDefinition>> {
    jt.job_environments
        .iter()
        .flatten()
        .map(|env| enable_if_reads(env, ctx))
        .collect()
}

/// One Step's layers for the single-layer rule (RFC 0008), the rule
/// template validation and job creation share: each of
/// `job_environments`, then each of `step_environments`, each with its
/// status for the Step, that defines a wrap hook and is certainly entered
/// ([`KnownStatus::certainly_entered`]), in that order, named for
/// [`report_wrap_layers`]. The Job Template's own Environments are
/// [`wrap_layers_of_documents`]' with no document named.
pub(crate) fn wrap_layers<'e>(
    job_environments: impl IntoIterator<Item = (&'e Environment, KnownStatus)>,
    step_environments: impl IntoIterator<Item = (&'e Environment, KnownStatus)>,
) -> Vec<String> {
    wrap_layers_of_documents(
        job_environments
            .into_iter()
            .map(|(env, status)| (env, None, status)),
        step_environments,
    )
}

/// [`wrap_layers`] over Environments of the Job from several documents:
/// each of `job_environments` has the document that declares it, `None`
/// for the Job Template, and an attached one's layer names its document,
/// `'E' (conda.yaml)`.
pub(crate) fn wrap_layers_of_documents<'e>(
    job_environments: impl IntoIterator<
        Item = (
            &'e Environment,
            Option<&'e crate::job::Document>,
            KnownStatus,
        ),
    >,
    step_environments: impl IntoIterator<Item = (&'e Environment, KnownStatus)>,
) -> Vec<String> {
    layers_of_documents(
        job_environments
            .into_iter()
            .map(|(env, document, status)| ((), env, document, status)),
        step_environments
            .into_iter()
            .map(|(env, status)| ((), env, status)),
        EchoedName::Whole,
    )
    .into_iter()
    .map(|((), layer)| layer)
    .collect()
}

/// [`wrap_layers_of_documents`] for a Service (RFC 0009), which has no Step
/// Environments: each of `job_environments` has an index that tells it
/// apart from the others, and each layer is that index with the layer's
/// name, which echoes the Environment's name shortened, as every `SERVICE`
/// message does ([`shortened_name`](super::service::shortened_name)).
/// [`report_service_wrap_layers`] groups Services by the indices, so two
/// whose Environments differ only past the shown part of a name are not
/// reported as one.
pub(crate) fn service_wrap_layers_of_documents<'e>(
    job_environments: impl IntoIterator<
        Item = (
            usize,
            &'e Environment,
            Option<&'e crate::job::Document>,
            KnownStatus,
        ),
    >,
) -> Vec<(usize, String)> {
    layers_of_documents(job_environments, std::iter::empty(), EchoedName::Shortened)
}

/// The layers [`wrap_layers_of_documents`] describes, each with the `id`
/// its Environment came with and its Environment's name echoed as `echo`
/// says: the one filter for which Environments are layers.
fn layers_of_documents<'e, I>(
    job_environments: impl IntoIterator<
        Item = (
            I,
            &'e Environment,
            Option<&'e crate::job::Document>,
            KnownStatus,
        ),
    >,
    step_environments: impl IntoIterator<Item = (I, &'e Environment, KnownStatus)>,
    echo: EchoedName,
) -> Vec<(I, String)> {
    let layer = |env: &Environment, status: KnownStatus| {
        status.certainly_entered() && env.defines_wrap_hooks()
    };
    job_environments
        .into_iter()
        .filter(|(_, env, _, status)| layer(env, *status))
        .map(|(id, env, document, _)| match document {
            None => (id, format!("'{}'", echo.shown(&env.name))),
            Some(document) => (id, format!("'{}' ({document})", echo.shown(&env.name))),
        })
        .chain(
            step_environments
                .into_iter()
                .filter(|(_, env, status)| layer(env, *status))
                .map(|(id, env, _)| {
                    (
                        id,
                        format!("'{}' (stepEnvironments)", echo.shown(&env.name)),
                    )
                }),
        )
        .collect()
}

/// The `WRAP_ACTIONS` single-layer rule (RFC 0008) over `steps`. Each Step
/// enters the `shared` layers (named once for all of them), then its own:
/// each Step's index, name and own layers. A layer names an Environment
/// that defines a wrap hook, in the order a Session enters them (the `jobEnvironments`
/// entries, then the Step's `stepEnvironments`). Two or more in all is
/// an error. Steps with the same own layers get one, naming them, which
/// goes to `report` with the index of the first. Memory is bounded by the
/// names given, not by the Steps times the shared layers: Steps are grouped
/// by their own layers, and a message lists at most what
/// [`capped_name_list`](super::helpers::capped_name_list) shows.
pub(crate) fn report_wrap_layers<'s>(
    shared: &[String],
    steps: impl IntoIterator<Item = (usize, &'s str, Vec<String>)>,
    report: impl FnMut(usize, String),
) {
    let steps = steps
        .into_iter()
        .map(|(index, name, own)| (index, name, format!("{own:?}"), own));
    report_layers(RequesterKind::Step, shared, steps, report);
}

/// [`report_wrap_layers`] for Services (RFC 0009): each Service's index,
/// name and all the wrapping Environments its Service Sessions enter (no
/// layer is shared: which Job Environments a Service's Sessions enter
/// depends on the Service), as [`service_wrap_layers_of_documents`] gives
/// them. Services are grouped by the Environments' indices, not by the
/// shown names. The message names the hooks a Service Session runs inside
/// a wrapper.
pub(crate) fn report_service_wrap_layers<'s>(
    services: impl IntoIterator<Item = (usize, &'s str, Vec<(usize, String)>)>,
    report: impl FnMut(usize, String),
) {
    let services = services.into_iter().map(|(index, name, layers)| {
        let (ids, shown): (Vec<usize>, Vec<String>) = layers.into_iter().unzip();
        (index, name, format!("{ids:?}"), shown)
    });
    report_layers(RequesterKind::Service, &[], services, report);
}

/// The single-layer rule over the Steps or Services `entities`, as
/// [`report_wrap_layers`] describes: each entity's index, name, the key its
/// own layers are grouped by, and the layers as the message names them.
fn report_layers<'s>(
    kind: RequesterKind,
    shared: &[String],
    entities: impl IntoIterator<Item = (usize, &'s str, String, Vec<String>)>,
    mut report: impl FnMut(usize, String),
) {
    let mut groups: ByValues<(usize, Vec<String>), &str> = ByValues::default();
    for (index, name, key, own) in entities {
        if shared.len() + own.len() > 1 {
            groups.add(key, name, || (index, own));
        }
    }
    let hooks = match kind {
        RequesterKind::Step => "onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit",
        RequesterKind::Service => "onWrapEnvEnter, onWrapEnvExit, onWrapService*",
    };
    for ((first, own), names) in groups.groups() {
        let whose = match (names.as_slice(), kind) {
            ([_], _) => "its Sessions".to_string(),
            (_, RequesterKind::Step) => format!("the Sessions of {}", steps_phrase(names)),
            (_, RequesterKind::Service) => {
                let quoted: Vec<String> = names
                    .iter()
                    .map(|n| format!("'{}'", super::service::shortened_name(n)))
                    .collect();
                format!(
                    "the Sessions of Services {}",
                    name_list(&quoted.iter().map(String::as_str).collect::<Vec<_>>())
                )
            }
        };
        let total = shared.len() + own.len();
        let layers = shared.iter().chain(own).map(String::as_str);
        report(
            *first,
            format!(
                "{whose} would enter {total} Environments that define wrap hooks ({hooks}): {}. A \
                 Session may have at most one Environment defining wrap hooks (RFC 0008).",
                super::helpers::capped_name_list(layers, total)
            ),
        );
    }
}

/// Validate RFC 0008 (and RFC 0009 Service hook) constraints for an
/// environment template.
///
/// An environment template defines at most one environment, so the
/// single-layer rule is trivially satisfied. We gate the new fields on the
/// extensions being enabled, enforce the EXPR prerequisite, and, without
/// `SERVICE`, the all-or-nothing rule via `check_env`. With `SERVICE`, no
/// kind of Session is known to enter the environment before the Job is
/// created, so §4.3 WRAP_ACTIONS constraint 6 is checked then.
pub fn validate_wrap_actions_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    let gating = gating_for(ctx);
    check_expr_prerequisite(ctx, errors);
    if let Some(env) = &et.environment {
        let env_path = path_field(&[], "environment");
        check_env(env, &env_path, KnownEntrants::default(), gating, errors);
    }
}

#[cfg(test)]
mod tests {
    //! Integration tests in `tests/integration/test_wrap_actions.rs` and
    //! `tests/integration/test_service.rs` exercise the full decode +
    //! validate pipeline against real templates.
    use super::{join_names, report_service_wrap_layers, report_wrap_layers};

    #[test]
    fn join_names_english_list() {
        assert_eq!(join_names(&[]), "");
        assert_eq!(join_names(&["a"]), "a");
        assert_eq!(join_names(&["a", "b"]), "a and b");
        assert_eq!(join_names(&["a", "b", "c"]), "a, b, and c");
    }

    /// The errors `report_wrap_layers` gives for `steps`, each with the
    /// index of the Step it is reported at.
    fn reported(steps: Vec<(usize, &str, Vec<String>)>) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        report_wrap_layers(&[], steps, |i, m| out.push((i, m)));
        out
    }

    fn layers(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("'E{i}'")).collect()
    }

    #[test]
    fn two_or_more_layers_are_an_error_naming_them() {
        assert_eq!(reported(vec![(0, "A", layers(0)), (1, "B", layers(1))]), []);
        assert_eq!(
            reported(vec![(3, "A", layers(2))]),
            [(
                3,
                "its Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, \
                 onWrapTaskRun, onWrapEnvExit): 'E0', 'E1'. A Session may have at most one \
                 Environment defining wrap hooks (RFC 0008)."
                    .to_string()
            )]
        );
        // The list is capped.
        let many = reported(vec![(0, "A", layers(60))]).remove(0).1;
        assert!(many.starts_with("its Sessions would enter 60 Environments"));
        assert!(many.contains("and 10 more"), "{many}");
    }

    /// Steps with the same layers get one error naming them, at the first;
    /// different layers get their own, in the order of their first Step.
    #[test]
    fn steps_with_the_same_layers_get_one_error() {
        let other = vec!["'E1'".to_string(), "'E0'".to_string()];
        let got = reported(vec![
            (0, "A", layers(2)),
            (1, "B", other.clone()),
            (2, "C", layers(1)),
            (3, "D", layers(2)),
            (4, "E", layers(2)),
        ]);
        let tail = "Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, \
                    onWrapEnvExit)";
        assert_eq!(
            got,
            [
                (
                    0,
                    format!(
                        "the Sessions of Steps 'A', 'D', 'E' would enter 2 {tail}: 'E0', 'E1'. \
                         A Session may have at most one Environment defining wrap hooks \
                         (RFC 0008)."
                    )
                ),
                (
                    1,
                    format!(
                        "its Sessions would enter 2 {tail}: 'E1', 'E0'. A Session may have at \
                         most one Environment defining wrap hooks (RFC 0008)."
                    )
                ),
            ]
        );
        // Two Steps are named with "and"; many are capped.
        let two = reported(vec![(0, "A", layers(2)), (1, "B", layers(2))]);
        assert!(
            two[0]
                .1
                .starts_with("the Sessions of Steps 'A' and 'B' would"),
            "{two:?}"
        );
        let names: Vec<String> = (0..1000).map(|i| format!("S{i}")).collect();
        let many = reported(
            names
                .iter()
                .enumerate()
                .map(|(i, n)| (i, n.as_str(), layers(2)))
                .collect(),
        );
        assert_eq!(many.len(), 1);
        assert!(
            many[0].1.contains("'S49', and 950 more would enter 2"),
            "{}",
            many[0].1
        );
    }

    /// The shared layers come first and count for every Step; a Step's own
    /// layers follow them, and Steps are grouped by their own.
    #[test]
    fn shared_layers_count_for_every_step() {
        let shared = layers(2);
        let mut out = Vec::new();
        report_wrap_layers(
            &shared,
            vec![
                (0, "A", vec![]),
                (1, "B", vec!["'X' (stepEnvironments)".to_string()]),
                (2, "C", vec![]),
            ],
            |i, m| out.push((i, m)),
        );
        let tail = "Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, \
                    onWrapEnvExit)";
        let rule = "A Session may have at most one Environment defining wrap hooks (RFC 0008).";
        assert_eq!(
            out,
            [
                (
                    0,
                    format!("the Sessions of Steps 'A' and 'C' would enter 2 {tail}: 'E0', 'E1'. {rule}")
                ),
                (
                    1,
                    format!(
                        "its Sessions would enter 3 {tail}: 'E0', 'E1', 'X' (stepEnvironments). {rule}"
                    )
                ),
            ]
        );
        // One shared layer and none of a Step's own is no error.
        let mut out = Vec::new();
        report_wrap_layers(&layers(1), vec![(0, "A", vec![])], |i, m| out.push((i, m)));
        assert_eq!(out, []);
    }

    /// Services get the Service Sessions' hooks in the message, and Services
    /// with the same layers are named as Services.
    #[test]
    fn services_with_the_same_layers_get_one_error_naming_them() {
        let mut out = Vec::new();
        let ided = |n: usize| layers(n).into_iter().enumerate().collect::<Vec<_>>();
        report_service_wrap_layers(
            vec![(0, "A", ided(2)), (1, "B", ided(2)), (2, "C", ided(1))],
            |i, m| out.push((i, m)),
        );
        assert_eq!(
            out,
            [(
                0,
                "the Sessions of Services 'A' and 'B' would enter 2 Environments that define \
                 wrap hooks (onWrapEnvEnter, onWrapEnvExit, onWrapService*): 'E0', 'E1'. A \
                 Session may have at most one Environment defining wrap hooks (RFC 0008)."
                    .to_string()
            )]
        );
        let mut one = Vec::new();
        report_service_wrap_layers(vec![(3, "A", ided(2))], |i, m| one.push((i, m)));
        assert!(
            one[0].1.starts_with("its Sessions would enter 2"),
            "{one:?}"
        );
    }
}
