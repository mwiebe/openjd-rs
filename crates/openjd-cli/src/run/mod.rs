// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `openjd run` command — run a job template locally.

mod execution;
mod params;
mod rerun_plan;
mod result;
mod run_failure;
mod service_ports;
mod services;

pub use params::{float_parameter_names, parse_cli_parameters};

use clap::Args;
use openjd_expr::SerializedSymbolTable;
use openjd_model::job::service_symbols::build_service_symbol_table;
use openjd_model::job::RequirementBinding;
use openjd_model::job::{
    Document, Environment, EnvironmentParameterValues, Job, ServiceScope, Step,
};
use openjd_model::template::parse;
use openjd_model::types::{JobParameterValues, ModelProfile, TaskParameterSet};
use openjd_model::StepDependencyGraph;
use openjd_sessions::action::ActionState;
use openjd_sessions::path_mapping::PathMappingRule;
use openjd_sessions::session::Session;
use openjd_sessions::DaemonWait;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use params::*;
use result::RunResult;
use services::{ServiceFailure, ServiceManager, TaskSessionHolder, Visibility};

type RunError = Box<dyn std::error::Error>;
type EnvSymtab = SerializedSymbolTable;

struct PreparedRun {
    /// The combined Job: job creation with the `--environment` templates
    /// attached has placed their Services before the Job Template's
    /// `services` and their Environments before its `jobEnvironments`, and
    /// each Step's `environment_parameters` covers them.
    job: Job,
    /// The document of each entry of `job.job_environments`, index for
    /// index: the attached Environments carry their template, the Job
    /// Template's own `Document::JobTemplate`. Decides which document's
    /// `Service.*` symbols each Job Environment sees, and (through
    /// [`profile_for`](Self::profile_for)) which document's extension
    /// profile its format strings are evaluated with.
    environment_documents: Vec<Document>,
    /// The attached Service each `externalServices` entry of the Job
    /// Template was bound to at submission (Template Schemas §1.2.2 item
    /// 2).
    requirement_bindings: Vec<RequirementBinding>,
    param_values: JobParameterValues,
    path_rules: Vec<PathMappingRule>,
    /// The Job Template's revision + extensions profile: the Task Session's
    /// profile, and that of every entity the Job Template declares.
    revision_profile: ModelProfile,
    /// The profile of each `--environment` template, by attachment index
    /// (the index in `Document::EnvironmentTemplate`). An extension applies
    /// to the document that lists it (Template Schemas §1.2 item 3), so an
    /// attached Environment's strings — and an external Service's — are
    /// evaluated under their own template's profile, not the Job's.
    attached_profiles: Vec<ModelProfile>,
}

impl PreparedRun {
    /// The extension profile of the document `document`: the Job Template's
    /// for [`Document::JobTemplate`], the attached template's for an
    /// [`Document::EnvironmentTemplate`].
    fn profile_for(&self, document: &Document) -> &ModelProfile {
        profile_for(&self.revision_profile, &self.attached_profiles, document)
    }
}

/// The profile of `document` given the Job Template's `job_profile` and the
/// attachments' `attached_profiles` (by attachment index). Shared by the
/// Task Session side ([`PreparedRun`]) and the Service side
/// (`ServiceRunConfig`).
fn profile_for<'a>(
    job_profile: &'a ModelProfile,
    attached_profiles: &'a [ModelProfile],
    document: &Document,
) -> &'a ModelProfile {
    match document {
        Document::JobTemplate => job_profile,
        Document::EnvironmentTemplate { index, .. } => {
            attached_profiles.get(*index).unwrap_or(job_profile)
        }
    }
}

struct RunSelection {
    selected_step_idx: Option<usize>,
    explicit_task_params: Option<Vec<HashMap<String, String>>>,
    steps_to_run: Vec<usize>,
}

#[derive(Clone)]
struct EnteredEnvironment {
    identifier: String,
    /// The Environment as entered, so it can be re-entered when the
    /// `Service.*` endpoints it may reference change.
    env: Environment,
    /// The document that declares the Environment: the only document whose
    /// Services it may reference (plus the bound required Services, for the
    /// Job Template's).
    document: Document,
    /// The Step whose `stepEnvironments` this is, if any: its Task Session
    /// sees the inline Services whose scope includes the Step, and it lists
    /// the Services its Step lists (Template Schemas §9: a Step's Step
    /// Environments share the Step's list).
    step: Option<StepRef>,
    /// That document's extension profile when it is not the Job Template's
    /// (see `RunContext::enter_environment`), kept for re-entry.
    profile: Option<ModelProfile>,
    /// The symbol table the caller supplied (before `Service.*` symbols were
    /// layered on), the input to a re-entry.
    symtab: EnvSymtab,
    /// Its Environment parameter values (`ENV_PARAMS`), kept for re-entry.
    values: Option<EnvironmentParameterValues>,
    /// The symbol table the Environment was entered with — `symtab` with the
    /// `Service.*` symbols of its document's READY Services layered on, and
    /// its Environment parameter values as `Env.RawParam.*` / `Env.Param.*`
    /// — so its `onExit` resolves the same `Service.*` values its `onEnter`
    /// and `variables` did (the Session ignores the `Env.*Param.*` entries
    /// at exit and binds the ones it stored at enter).
    resolved: EnvSymtab,
    /// Its index in the combined Job's `job_environments`, which names the
    /// Environment by `(document, name)`; `None` for a Step Environment.
    job_index: Option<usize>,
}

/// A Step as a Step Environment it enters sees it: its name, and the
/// Services it lists with the `service` key, by name.
#[derive(Clone)]
struct StepRef {
    name: String,
    services: Vec<String>,
}

impl StepRef {
    fn of(step: &Step) -> Self {
        Self {
            name: step.name.clone(),
            services: step
                .dependencies
                .iter()
                .flatten()
                .filter_map(|d| d.service())
                .map(str::to_string)
                .collect(),
        }
    }
}

impl EnteredEnvironment {
    /// Whether it lists the Service named `name` in its document: a Job
    /// Environment in its own `dependencies`, a Step Environment in its
    /// Step's.
    fn lists(&self, name: &str) -> bool {
        match &self.step {
            Some(step) => step.services.iter().any(|s| s == name),
            None => self.env.depends_on_service(name),
        }
    }

    /// Whether a Step that enters `target` can keep this entry (How Jobs
    /// Are Run, Environment Parameters; Template Schemas §3.2.2 defines
    /// equality): the same Job Environment, entered with values equal
    /// to the Step's ([`EnvironmentParameterValues::values_equal`]), or
    /// without values on both sides.
    fn matches(&self, target: &JobEnvironmentTarget<'_>) -> bool {
        self.job_index == Some(target.job_environment_index)
            && match (&self.values, target.values) {
                (None, None) => true,
                (Some(entered), Some(wanted)) => entered.values_equal(wanted),
                _ => false,
            }
    }
}

/// A Job Environment a Step enters, with the Step's values for it.
struct JobEnvironmentTarget<'a> {
    /// Index into the combined Job's `job_environments`.
    job_environment_index: usize,
    env: &'a Environment,
    /// The document that declares it.
    document: &'a Document,
    /// That document's extension profile when it is not the Job
    /// Template's (see [`RunContext::enter_environment`]).
    profile: Option<&'a ModelProfile>,
    values: Option<&'a EnvironmentParameterValues>,
}

/// How one Task ended, from the run loop's point of view.
enum TaskRun {
    /// The Task ran to an exit; the duration is in seconds.
    Completed(f64),
    /// The Task did not run, or was canceled (not a Task failure): the Step
    /// waits for the requeue of the pending `RERUN`
    /// ([`ServiceManager::apply_rerun_plan`]).
    Rerun,
    /// The run is stopping (a Service failed, or an interruption); no Task
    /// ran.
    Aborted,
}

/// An entry's error, and whether an action ran for it: a FAILED daemon
/// refuses an entry before any action runs (Template Schemas §4.6 item 5),
/// so the Session's last action status is then an earlier action's, and the
/// run prints no exit code for it.
/// What the Task future of [`RunContext::run_task`] ended with.
enum TaskAttempt {
    /// The Task ran, with this result (canceled at once after a canceled
    /// daemon wait).
    Ran(openjd_sessions::action::ActionResult),
    /// The daemon wait ended otherwise than clear or canceled, and the Task
    /// did not run.
    Held(DaemonWait),
}

enum EntryError {
    /// Refused before any action ran.
    Refused(openjd_sessions::SessionError),
    /// The error of an action: the entry's, or a re-entry's (§4.6 item 4)
    /// in the daemon wait.
    Action(openjd_sessions::SessionError),
}

struct RunContext {
    session: Session,
    entered_envs: Vec<EnteredEnvironment>,
    interrupted: Arc<AtomicBool>,
    started_at: Instant,
    tasks_run: usize,
    /// Set only through [`fail_run`](Self::fail_run).
    session_failed: run_failure::RunFailure,
    services: ServiceManager,
    failed_services: Vec<ServiceFailure>,
    /// How a Task Session of the run is created, for the one that replaces
    /// the current Session.
    session_settings: execution::SessionSettings,
    /// The working directories of the Task Sessions that have ended with
    /// `--preserve`, in order: the run's Session, and each one a RERUN
    /// replaced (RFC 0009), reported with the result.
    preserved_working_dirs: Vec<PathBuf>,
    /// The Steps of which a Task has started since the run began or the last
    /// requeue that returned them: those with something to return, for the
    /// requeue's log line
    /// ([`RerunPlan::announced`](rerun_plan::RerunPlan::announced)).
    begun_steps: BTreeSet<String>,
    /// The Task walks of the Steps that waited for a requeue part-way
    /// through, by Step name ([`RunContext::gate_services_for_step`]): such
    /// a Step resumes at its first Task that has not completed, unless the
    /// requeue returns it, which drops its walk.
    step_walks: HashMap<String, execution::TaskWalk>,
}

impl RunContext {
    fn timestamp(&self) -> String {
        crate::format_log_timestamp()
    }

    fn print_action_banner(&self, label: &str) {
        println!("{}\t", self.timestamp());
        self.print_banner(label);
    }

    fn print_banner(&self, label: &str) {
        print_banner(label);
    }

    fn is_stopping(&self) -> bool {
        self.session_failed.is_set() || self.interrupted.load(Ordering::SeqCst)
    }

    /// End the current Task Session with [`Session::cleanup`], which keeps
    /// its working directory when `preserve` (the Session's
    /// `retain_working_dir`) and removes it otherwise. A kept directory is
    /// recorded for the result.
    fn end_session(&mut self, preserve: bool) {
        if preserve {
            self.preserved_working_dirs
                .push(self.session.working_directory().to_path_buf());
        }
        self.session.cleanup();
    }

    /// Exit the entered Job Environments down to the first one that lists a
    /// Service whose scope completes once no Step of `remaining` is left
    /// ([`ServiceManager::lists_completing`]), so that each such
    /// Environment's `onExit` runs while the Service is still up
    /// (constraint 6). No Step still to run enters one of them, since an
    /// Environment that lists a Service puts every Step that enters it in
    /// the Service's scope.
    async fn exit_environments_of_completing_scopes(&mut self, remaining: &BTreeSet<String>) {
        if let Some(i) = self.entered_envs.iter().position(|e| {
            e.job_index.is_some()
                && self
                    .services
                    .lists_completing(&e.document, &e.env, remaining)
        }) {
            self.exit_environments_down_to(i).await;
        }
    }

    /// The exits of [`move_to_job_environments`](Self::move_to_job_environments):
    /// exit entered Environments, from the most recently entered, until what
    /// remains is a prefix of `targets` whose every entry matches. A caller
    /// that must act between the exits and the enters calls this first; the
    /// move then has nothing left to exit.
    async fn exit_job_environments_not_in(&mut self, targets: &[JobEnvironmentTarget<'_>]) {
        let kept = self
            .entered_envs
            .iter()
            .zip(targets)
            .take_while(|(entered, target)| entered.matches(target))
            .count();
        self.exit_environments_down_to(kept).await;
    }

    /// Print each preserved working directory, for a run that ends with an
    /// error before its result is reported, so the directories of the
    /// Sessions that already ran are not lost.
    fn print_preserved_dirs(&self) {
        for dir in &self.preserved_working_dirs {
            println!("Working directory preserved at: {}", dir.display());
        }
    }

    /// Move the Task Session's entered Job Environments to `targets`, in
    /// order (How Jobs Are Run, Environment Parameters): exit entered
    /// Environments, from the most recently entered, until what remains is a
    /// prefix of `targets` whose every entry
    /// [`matches`](EnteredEnvironment::matches), then enter the rest of
    /// `targets` in order. Entering stops at the first failure or an
    /// interruption ([`is_stopping`](Self::is_stopping)), so the entered set
    /// then falls short of `targets` and the caller must
    /// not run the Step. Called between Steps, when no Step Environment is
    /// entered. Exits go through
    /// [`exit_environments_down_to`](Self::exit_environments_down_to), so
    /// an Environment entered under a wrapper is exited through its
    /// `onWrapEnvExit` while the wrapper is still entered.
    ///
    /// Before it enters a target whose listed Services call for a gate
    /// ([`ServiceManager::listed_readiness`](services::ServiceManager::listed_readiness),
    /// [`gate_before_enter`]), it stops and returns that target's index, so
    /// the caller runs a gate first (invariant W,
    /// specs/sessions/service-session.md), then calls it again with that
    /// index as `gated`: the target is then checked again, and only a start
    /// under way no longer calls for a gate, so a gate that cannot make a
    /// Service READY is not run again for it, while a published failure
    /// always gets one.
    /// `None` once every target is entered or entering stopped.
    async fn move_to_job_environments(
        &mut self,
        targets: &[JobEnvironmentTarget<'_>],
        gated: Option<usize>,
    ) -> Option<usize> {
        self.exit_job_environments_not_in(targets).await;
        let kept = self.entered_envs.len();
        for (i, target) in targets.iter().enumerate().skip(kept) {
            if self.is_stopping() {
                break;
            }
            let readiness = self
                .services
                .listed_readiness(target.document, &|name| target.env.depends_on_service(name));
            if gate_before_enter(readiness, gated == Some(i)) {
                return Some(i);
            }
            // The Environment's own symbol table carries the symbols job
            // creation resolved for it (`Job.Name`, `Job.EnvNames`, and an
            // attached Environment's own `Param.*`). The Session builds
            // none of them, so it is passed, and kept for the exit, so
            // the enter and the exit name the same symbol table.
            self.enter_environment(
                target.env,
                target.env.resolved_symtab.clone(),
                target.document.clone(),
                target.profile,
                None,
                target.values,
                Some(target.job_environment_index),
            )
            .await;
        }
        None
    }

    /// The symbol table a Task Session action resolves against: `base` with the
    /// `Service.<name>.<port>.port` / `.connectAddress` of every READY
    /// Service the entity may see layered on (Template Schemas §9 scope
    /// list; §1.2.2 items 2–3): for a Task or Step Environment
    /// ([`Visibility::Step`]) the Job Template's inline Services whose scope
    /// includes the Step and the attached Services bound to its
    /// `externalServices`; for a Job Environment
    /// ([`Visibility::Environment`]) the Services of `document` — and, for
    /// the Job Template's own, the bound requirements — it lists in its
    /// `dependencies`. Without Services in scope, `base` unchanged — the
    /// pre-RFC-0009 behavior.
    fn task_symtab(
        &self,
        base: &SerializedSymbolTable,
        document: &Document,
        visibility: Visibility<'_>,
    ) -> Result<EnvSymtab, RunError> {
        let in_scope = self.services.task_scope_endpoints(document, visibility);
        if in_scope.is_empty() {
            return Ok(base.clone());
        }
        let service_table = build_service_symbol_table(&in_scope, None)
            .map_err(|e| format!("Failed to build the Service.* symbol table: {e}"))?;
        let service_entries = SerializedSymbolTable::from_symtab(&service_table)
            .as_value()
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut entries = base.as_value().as_array().cloned().unwrap_or_default();
        entries.extend(service_entries);
        Ok(SerializedSymbolTable::from_value(serde_json::Value::Array(
            entries,
        )))
    }

    /// Enter `env`, declared by `document`, in the Task Session,
    /// layering the `Service.*` symbols in scope (see
    /// [`task_symtab`](Self::task_symtab); `step` names the Step for a Step
    /// Environment, which follows the Step's `dependencies` — a Job
    /// Environment, `step` `None`, follows its own) onto `symtab` (or the
    /// Environment's own `resolved_symtab`). `profile` is that document's
    /// extension profile:
    /// `Some` for an attached Environment Template, whose strings are then
    /// evaluated under its own extensions rather than the Job Template's
    /// (the Task Session's profile); `None` for the Job Template's own
    /// Environments.
    ///
    /// `values` are its Environment parameter values (`ENV_PARAMS`) when
    /// it declares parameters; they are printed after the banner, as given
    /// (before path mapping), travel to the Session in the symbol table it
    /// enters with ([`EnvironmentParameterValues::environment_symbol_table`]
    /// on that symbol table), and are kept for re-entry. `job_index` is the
    /// Environment's index in the combined Job's `job_environments`, or
    /// `None` for a Step Environment.
    #[allow(clippy::too_many_arguments)]
    async fn enter_environment(
        &mut self,
        env: &Environment,
        symtab: EnvSymtab,
        document: Document,
        profile: Option<&ModelProfile>,
        step: Option<&StepRef>,
        values: Option<&EnvironmentParameterValues>,
        job_index: Option<usize>,
    ) {
        let visibility = step.map_or(Visibility::Environment(env), |s| Visibility::Step(&s.name));
        let resolved = match self.task_symtab(&symtab, &document, visibility) {
            Ok(resolved) => resolved,
            Err(e) => {
                eprintln!("ERROR: Environment setup failed: {e}");
                self.fail_run();
                return;
            }
        };
        // RFC 0014 (Template Schemas §4.6 item 2): the entry waits for the
        // daemons of the Environments entered before it to be READY; the
        // banner follows that wait. The Services are watched during it
        // (invariant W), and a Service that becomes FAILED during it, in any
        // scope, fails the run and stops the daemon gate, so a failed run
        // waits for no daemon and enters no Environment again (§4.6 item
        // 4). How the wait ended decides what is reported and whether the
        // Environment is entered (specs/cli/run.md, "How the wait before an
        // entry or a Task ends").
        let (waited, service_failed) = {
            let Self {
                session,
                services,
                session_failed,
                ..
            } = self;
            let cancel = session.cancel_handle();
            let mut wait = Box::pin(session.wait_for_daemon_gate());
            watch_services_while(&mut wait, services, session_failed, Some(&cancel)).await
        };
        self.forget_environments_the_session_exited();
        if service_failed {
            self.collect_finished_service_failures().await;
        }
        let waited = match waited {
            // A Service FAILED, or an interruption, during a wait that
            // ended clear: the run has stopped, and, as when either comes
            // while an earlier Environment is entered, this one is not
            // entered (invariant W).
            Ok(DaemonWait::Clear) if self.is_stopping() => return,
            Ok(DaemonWait::Clear) => Ok(()),
            // The stop, or a cancel: the run has stopped, and the wait's
            // end is not an error of the entry.
            Ok(DaemonWait::Stopped | DaemonWait::Canceled) => {
                self.fail_run();
                return;
            }
            // A re-entry's action that a cancel or the stop ended is no
            // error of the entry either.
            Ok(DaemonWait::ReentryFailed { canceled: true, .. }) => {
                self.fail_run();
                return;
            }
            // A re-entry's action that failed on its own is the entry's
            // error, with that action's exit code.
            Ok(DaemonWait::ReentryFailed {
                error,
                canceled: false,
            }) => Err(EntryError::Action(error)),
            // A FAILED daemon refused the entry before any action ran.
            Err(e) => Err(EntryError::Refused(e)),
        };
        let (entered, resolved, service_failed) = if let Err(e) = waited {
            (Err(e), resolved, false)
        } else {
            self.print_action_banner(&format!("Entering Environment: {}", env.name));
            // The values travel to the Session in the symbol table it enters
            // with ([`EnvironmentParameterValues::environment_symbol_table`]),
            // written onto `resolved`.
            let resolved = match values {
                None => resolved,
                Some(values) => {
                    println!("{}\tEnvironment parameter values:", self.timestamp());
                    for (name, ty, value) in crate::common::environment_parameter_entries(values) {
                        println!("{}\t{name}({ty}) = {value}", self.timestamp());
                    }
                    match values.environment_symbol_table(&resolved) {
                        Ok(table) => table,
                        Err(e) => {
                            // `run` gets its Job only from `create_job`, whose
                            // values always give a symbol table (the fuzz crate's model
                            // target checks this on every Job it creates), so
                            // this is not reached; it fails the run rather than
                            // enter without the values.
                            eprintln!("ERROR: Environment setup failed: {e}");
                            self.fail_run();
                            return;
                        }
                    }
                }
            };
            // The Services stay watched while the Environment is entered
            // (invariant W): one that fails now is handled as during an exit,
            // and the next Environment that lists it is not entered before a
            // gate has run.
            let (entered, service_failed) = {
                let Self {
                    session,
                    services,
                    session_failed,
                    ..
                } = self;
                let mut enter = Box::pin(
                    session.enter_environment_with_profile(env, &resolved, None, None, profile),
                );
                let (entered, service_failed) =
                    watch_services_while(&mut enter, services, session_failed, None).await;
                (entered.map_err(EntryError::Action), service_failed)
            };
            (entered, resolved, service_failed)
        };
        if service_failed {
            self.collect_finished_service_failures().await;
        }
        match entered {
            Ok((identifier, _stdout)) => self.entered_envs.push(EnteredEnvironment {
                identifier,
                env: env.clone(),
                document,
                step: step.cloned(),
                profile: profile.cloned(),
                symtab,
                values: values.cloned(),
                resolved,
                job_index,
            }),
            Err(e) => {
                let (e, ran) = match e {
                    EntryError::Refused(e) => (e, false),
                    EntryError::Action(e) => (e, true),
                };
                eprintln!("ERROR: Environment setup failed: {e}");
                // A FAILED daemon refuses the entry before any action runs
                // (§4.6 item 5), in the wait or in the entry's own, so the
                // Session's last action status is an earlier action's and
                // has no exit code line here; a re-entry's onEnter or onExit
                // that failed in the wait has its own.
                let refused = !ran
                    || matches!(
                        e,
                        openjd_sessions::SessionError::EnvironmentDaemonFailed { .. }
                    );
                if let Some(code) = self
                    .session
                    .action_status()
                    .and_then(|s| s.exit_code)
                    .filter(|_| !refused)
                {
                    println!("{}\tProcess exited with code: {code}", self.timestamp());
                }

                // Failed enter actions remain on the Session stack and must
                // still be exited. Rejections before entry do not.
                if let Some(identifier) = self.session.environments_entered().last() {
                    if !self
                        .entered_envs
                        .iter()
                        .any(|entered| &entered.identifier == identifier)
                    {
                        self.entered_envs.push(EnteredEnvironment {
                            identifier: identifier.clone(),
                            env: env.clone(),
                            document,
                            step: step.cloned(),
                            profile: profile.cloned(),
                            symtab,
                            values: values.cloned(),
                            resolved,
                            job_index,
                        });
                    }
                }
                self.fail_run();
            }
        }
    }

    /// Drop from `entered_envs` every Environment the Session no longer
    /// lists. The daemon gate's wait can exit one: a §4.6 item 4 re-entry
    /// whose `onExit` fails takes the innermost Environment off the
    /// Session's stack before its `onEnter` would run again, and it must
    /// not be exited a second time at teardown.
    fn forget_environments_the_session_exited(&mut self) {
        let listed = self.session.environments_entered();
        self.entered_envs
            .retain(|entered| listed.contains(&entered.identifier));
    }

    async fn exit_environments_down_to(&mut self, baseline: usize) {
        // RFC 0014 (Template Schemas §4.6 item 6): the Session has begun to
        // exit every Environment from `baseline` on, so none of their
        // daemons is supervised while the later ones exit.
        if let Some(first) = self.entered_envs.get(baseline) {
            if let Err(e) = self.session.begin_environment_exit(&first.identifier) {
                eprintln!("ERROR: Environment teardown failed: {e}");
                self.fail_run();
            }
        }
        while self.entered_envs.len() > baseline {
            let entered = self
                .entered_envs
                .pop()
                .expect("environment count checked by loop guard");
            self.print_action_banner(&format!("Exiting Environment: {}", entered.env.name));
            // The Services stay watched while the Environment exits, as
            // while a Task runs: a Service that fails now is handled at
            // once, and one that becomes FAILED fails the run at once, so
            // every Service's end is decided while this onExit (or the next
            // Environment's) may still reach it (lifecycle constraint 6).
            let (result, service_failed) = {
                let Self {
                    session,
                    services,
                    session_failed,
                    ..
                } = self;
                let mut exit = Box::pin(session.exit_environment(
                    &entered.identifier,
                    Some(&entered.resolved),
                    true,
                    None,
                ));
                watch_services_while(&mut exit, services, session_failed, None).await
            };
            if service_failed {
                self.collect_finished_service_failures().await;
            }
            if let Err(e) = result {
                eprintln!("ERROR: Environment teardown failed: {e}");
                self.fail_run();
            }
        }
    }

    /// How Jobs Are Run "Service lifecycle" constraint 3, the readiness
    /// gate: start every active Service that is not yet READY and wait for
    /// it. Records a FAILED Service as a failed run, and ends the Task
    /// Session when a Service began a new Service Session and the Session
    /// holds its old endpoint ([`end_session_for_new_service_sessions`](Self::end_session_for_new_service_sessions)).
    /// While a `RERUN` is pending, observed by this gate or before it, its
    /// completed Tasks are returned before the relaunch ("Service failure and
    /// restart" step 3), so the gate starts or relaunches no Service, first
    /// time or again, while a Step it lists is among those being returned
    /// ([`ServiceManager::gate`](services::ServiceManager::gate)). The gate
    /// for the requeue is this one too.
    async fn gate_services(&mut self) -> Result<(), RunError> {
        self.gate_services_for(None).await.map(|_| ())
    }

    /// The readiness gate before `step` is entered, and before each of its
    /// Tasks, as [`gate_services`](Self::gate_services). Returns whether
    /// `step` waits for the requeue of a pending `RERUN`. It does when the
    /// `RERUN` returns it
    /// ([`ServiceManager::rerun_returns`](services::ServiceManager::rerun_returns)):
    /// a Task it started now would only run again. It does too when the gate
    /// holds a Service in whose
    /// scope `step` falls until a Step being returned has completed again
    /// ([`ServiceManager::held_for_step`](services::ServiceManager::held_for_step)):
    /// no Task of `step` can run before that Service is READY (lifecycle
    /// constraint 3), which is after the requeue, and none of its
    /// Environments is entered before then (constraint 2). Unless the
    /// requeue returns it, it resumes after the
    /// requeue at its first Task that has not completed
    /// (`execution::TaskWalk`). The Task Session is then not ended here
    /// for the Services that began a new Service Session, nor replaced if
    /// the gate exited its Environments for a deferred stop: the Step
    /// unwinds, and the requeue exits every Environment and replaces the
    /// Session.
    async fn gate_services_for_step(&mut self, step: &str) -> Result<bool, RunError> {
        self.gate_services_for(Some(step)).await
    }

    /// The gate of [`gate_services`](Self::gate_services) and
    /// [`gate_services_for_step`](Self::gate_services_for_step).
    ///
    /// A gate that ends the Task Session enters its Environments again in a
    /// new one ([`reenter_environments`](Self::reenter_environments)). When
    /// a Service an Environment still to enter lists fails while they are
    /// entered (invariant W), entering stops before that Environment and
    /// the gate runs again, then enters the rest, the first without the
    /// check: one gate per Environment.
    async fn gate_services_for(&mut self, step: Option<&str>) -> Result<bool, RunError> {
        if !self.services.any_registered() {
            return Ok(false);
        }
        // The Environments still to enter again in the new Task Session.
        let mut reenter: Vec<EnteredEnvironment> = Vec::new();
        loop {
            let holders = self.task_session_holders();
            let mut outcome = self.services.gate(&holders).await?;
            // Lifecycle constraint 6: the gate stopped before stopping a
            // Service that an Environment the Task Session is inside lists.
            // Exit the Task Session's Environments first, so that
            // Environment's onExit still reaches it, then let the gate stop
            // it.
            let mut exited = None;
            if !outcome.deferred_stops.is_empty() {
                let stopping = std::mem::take(&mut outcome.deferred_stops);
                let Some(environments) = self.exit_task_session_before_stopping(&stopping).await
                else {
                    // The run is stopping: nothing more is started.
                    return Ok(false);
                };
                exited = Some(environments);
                let later = self.services.gate(&[]).await?;
                outcome.absorb(later);
            }
            self.collect_service_teardown_errors();
            if !outcome.failure.is_empty() {
                for failure in outcome.failure {
                    self.record_service_failure(failure);
                }
                return Ok(false);
            }
            // An exited Task Session is replaced by the requeue.
            if let Some(step) = step.filter(|_| self.services.rerun_is_pending()) {
                if let Some(held) = self.services.held_for_step(step) {
                    println!(
                        "{}\tStep '{step}' waits for the requeue: {held}",
                        self.timestamp()
                    );
                    return Ok(true);
                }
                if self.services.rerun_returns(step) {
                    return Ok(true);
                }
            }
            let ended = match exited {
                Some(_) if self.is_stopping() => return Ok(false),
                Some(environments) => Some(environments),
                None => {
                    self.end_session_for_new_service_sessions(&outcome.new_sessions)
                        .await
                }
            };
            let gated = match ended {
                Some(mut environments) => {
                    if self.is_stopping() {
                        return Ok(false);
                    }
                    self.replace_task_session_for_remaining_tasks()?;
                    environments.append(&mut reenter);
                    reenter = environments;
                    false
                }
                // This pass ran because entering stopped before
                // `reenter[0]`: it is checked now as gated (`gate_before_enter`).
                None => !reenter.is_empty(),
            };
            if reenter.is_empty() || self.is_stopping() {
                return Ok(false);
            }
            reenter = self.reenter_environments(reenter, gated).await;
            if reenter.is_empty() || self.is_stopping() {
                return Ok(false);
            }
        }
    }

    /// The Environments the Task Session is inside, each with the names of
    /// the Services it lists, for the readiness gate
    /// ([`ServiceManager::gate`](services::ServiceManager::gate)).
    fn task_session_holders(&self) -> Vec<TaskSessionHolder> {
        self.entered_envs
            .iter()
            .map(|e| TaskSessionHolder {
                document: e.document.clone(),
                names: self.services.listed_names(&|name| e.lists(name)),
            })
            .filter(|h| !h.names.is_empty())
            .collect()
    }

    /// Lifecycle constraint 6 for a stop under How Jobs Are Run "Service
    /// failure and restart" step 8: the gate is about to stop `stopping`
    /// (Services that will begin a new Service Session), and the Task
    /// Session is inside an Environment that lists one of them. Exit every
    /// Environment the Task Session entered, in reverse order, while those
    /// Services still run; the Session runs no further Tasks. Returns the
    /// Environments it had entered, for the caller to enter again in a new
    /// Task Session once the gate has finished, or `None` when the run is
    /// stopping.
    async fn exit_task_session_before_stopping(
        &mut self,
        stopping: &[services::ServiceKey],
    ) -> Option<Vec<EnteredEnvironment>> {
        let holders: Vec<String> = self
            .entered_envs
            .iter()
            .filter(|e| {
                self.services
                    .lists_one_of(&e.document, &|name| e.lists(name), stopping)
            })
            .map(|e| format!("'{}'", e.env.name))
            .collect();
        let services: Vec<String> = stopping.iter().map(ToString::to_string).collect();
        let (environments, list) = if holders.len() == 1 {
            ("Environment", "lists")
        } else {
            ("Environments", "list")
        };
        let which = if services.len() == 1 {
            "it"
        } else {
            "one of them"
        };
        let exits = if holders.len() == 1 { "it" } else { "them" };
        let runs = if services.len() == 1 {
            "it still runs"
        } else {
            "they still run"
        };
        println!(
            "{}\tEnding the Task Session before stopping {}: the Session entered {environments} {}, \
             which {list} {which}, and exits {exits} while {runs}; the remaining Tasks run in a new \
             Task Session",
            self.timestamp(),
            services.join(", "),
            holders.join(", "),
        );
        self.exit_task_session_environments().await
    }

    /// Exit every Environment the Task Session entered, in reverse order.
    /// Returns the Environments it had entered, to enter again in a new
    /// Session, or `None` when the run is stopping.
    async fn exit_task_session_environments(&mut self) -> Option<Vec<EnteredEnvironment>> {
        let to_reenter: Vec<EnteredEnvironment> = self.entered_envs.clone();
        self.exit_environments_down_to(0).await;
        if self.is_stopping() {
            return None;
        }
        Some(to_reenter)
    }

    /// Replace the Task Session, whose Environments have been exited, with a
    /// new one for the remaining Tasks.
    fn replace_task_session_for_remaining_tasks(&mut self) -> Result<(), RunError> {
        let replacement = self.session_settings.create()?;
        self.replace_task_session(replacement, "the remaining Tasks");
        Ok(())
    }

    /// Enter `environments` again, in order, in the new Task Session, with
    /// the current endpoints of the Services they list. Stops before one
    /// that lists a Service that is not READY to be relied on
    /// ([`gate_before_enter`];
    /// the first is checked as gated when `gated`, a gate having just run
    /// for it) and returns it with the rest, for the caller to run
    /// a gate first (invariant W). Empty once every one is entered or the
    /// run is stopping.
    async fn reenter_environments(
        &mut self,
        environments: Vec<EnteredEnvironment>,
        gated: bool,
    ) -> Vec<EnteredEnvironment> {
        let mut rest = environments.into_iter();
        let mut first = true;
        while let Some(e) = rest.next() {
            if self.is_stopping() {
                return Vec::new();
            }
            let readiness = self
                .services
                .listed_readiness(&e.document, &|name| e.lists(name));
            if gate_before_enter(readiness, first && gated) {
                return std::iter::once(e).chain(rest).collect();
            }
            first = false;
            self.enter_environment(
                &e.env,
                e.symtab,
                e.document,
                e.profile.as_ref(),
                e.step.as_ref(),
                e.values.as_ref(),
                e.job_index,
            )
            .await;
        }
        Vec::new()
    }

    /// How Jobs Are Run "Service failure and restart" step 7, at the
    /// requeue: apply the pending `RERUN` plan to the Services
    /// ([`ServiceManager::apply_rerun_plan`](services::ServiceManager::apply_rerun_plan)),
    /// and end a Task Session that holds a stopped one's endpoint, as for
    /// any new Service Session. Returns the plan, whose Steps the caller
    /// returns to the queue.
    async fn apply_rerun_plan(&mut self) -> Result<rerun_plan::RerunPlan, RunError> {
        let (outcome, plan) = self.services.apply_rerun_plan().await;
        self.collect_service_teardown_errors();
        // The requeue runs after every Environment has exited, so the Task
        // Session holds no endpoint and nothing is ended here.
        debug_assert!(self.entered_envs.is_empty());
        if let Some(environments) = self
            .end_session_for_new_service_sessions(&outcome.new_sessions)
            .await
        {
            self.replace_task_session_for_remaining_tasks()?;
            let _ = self.reenter_environments(environments, true).await;
        }
        Ok(plan)
    }

    /// How Jobs Are Run "Service failure and restart" step 8: when a
    /// Service begins a new Service Session (`new_sessions`), a Task
    /// Session that entered an Environment that lists it holds its old
    /// endpoint in that Environment's `variables` and actions, so it runs no
    /// further Tasks. It is ended, exiting its Environments in the reverse
    /// of the order it entered them, as at the end of any Session, and the
    /// remaining Tasks run in a new Task Session, which enters the same
    /// Environments with the current endpoints. The gate has made every
    /// such Service READY first. A Session that entered no such Environment
    /// is kept: a Task reads `Service.*` afresh when it runs.
    ///
    /// Exits the Session's Environments and returns them, for the caller to
    /// replace the Session and enter them again; `None` when the Session is
    /// kept or the run is stopping.
    async fn end_session_for_new_service_sessions(
        &mut self,
        new_sessions: &[services::ServiceKey],
    ) -> Option<Vec<EnteredEnvironment>> {
        let holders: Vec<String> = self
            .entered_envs
            .iter()
            .filter(|e| {
                self.services
                    .lists_one_of(&e.document, &|name| e.lists(name), new_sessions)
            })
            .map(|e| format!("'{}'", e.env.name))
            .collect();
        if holders.is_empty() {
            return None;
        }
        let services: Vec<String> = new_sessions.iter().map(ToString::to_string).collect();
        let (environments, list) = if holders.len() == 1 {
            ("Environment", "lists")
        } else {
            ("Environments", "list")
        };
        let which = if services.len() == 1 {
            "it"
        } else {
            "one of them"
        };
        println!(
            "{}\tEnding the Task Session: {} began a new Service Session, and the Session entered \
             {environments} {}, which {list} {which}; the remaining Tasks run in a new Task Session",
            self.timestamp(),
            services.join(", "),
            holders.join(", "),
        );
        self.exit_task_session_environments().await
    }

    /// Replace the Task Session, every Environment of which has been
    /// exited, with `replacement`, which runs `tasks` (for the log): after
    /// a `RERUN`, whose canceled Task left the Session ending-only, and
    /// after a Service the Session's Environments list began a new Service
    /// Session ([`end_session_for_new_service_sessions`](Self::end_session_for_new_service_sessions)).
    /// The old Session ends as every Task Session does, through
    /// [`end_session`](Self::end_session): by [`Session::cleanup`], which
    /// keeps its working directory when the run preserves working
    /// directories, recording it for the result.
    fn replace_task_session(&mut self, replacement: Session, tasks: &str) {
        debug_assert!(self.entered_envs.is_empty());
        self.end_session(self.session_settings.preserve);
        self.session = replacement;
        println!(
            "{}\tNew Task Session for {tasks}: {}",
            self.timestamp(),
            self.session.working_directory().display()
        );
    }

    /// The run has failed: it runs no further Task, so every Service's
    /// scope is complete, and every Service's end is decided now, before
    /// any Environment that lists one exits ([`run_failure::RunFailure`]).
    /// The only way to set the flag.
    fn fail_run(&mut self) {
        self.session_failed.set(&mut self.services);
    }

    /// Record every background start or relaunch that has reached a FAILED
    /// verdict and fail the run with it ([`ServiceManager::take_finished_failures`]):
    /// called before a Step's Environments exit, so a failure observed while
    /// the Step ran, or reached as its last Task returned, decides every
    /// Service before an Environment that lists one exits, and the Results
    /// name the Service that failed.
    async fn collect_finished_service_failures(&mut self) {
        for failure in self.services.take_finished_failures().await {
            self.record_service_failure(failure);
        }
        self.collect_service_teardown_errors();
    }

    /// Fail the run when a Service Session's teardown has failed since the
    /// last call ([`ServiceManager::take_teardown_errors`]; the error was
    /// logged when it happened). A failed `onExit`, or a failed exit of an
    /// Environment the Service Session entered, is a failed action, so the
    /// run fails (specs/cli/run.md "Error Handling"), though it is not a
    /// failure of the Service: no Service becomes FAILED and none is named
    /// in the Results.
    fn collect_service_teardown_errors(&mut self) {
        if !self.services.take_teardown_errors().is_empty() {
            self.fail_run();
        }
    }

    /// Record the result of stopping every Service at the end of the run
    /// ([`ServiceManager::stop_all`]): each FAILED verdict it returns, and
    /// an internal error, which is logged and fails the run, as does a
    /// teardown that failed.
    fn record_stop_all(&mut self, stopped: Result<Vec<ServiceFailure>, RunError>) {
        match stopped {
            Ok(failures) => {
                for failure in failures {
                    self.record_service_failure(failure);
                }
            }
            Err(e) => {
                eprintln!("ERROR: {e}");
                self.fail_run();
            }
        }
        self.collect_service_teardown_errors();
    }

    fn record_service_failure(&mut self, failure: ServiceFailure) {
        self.failed_services.push(failure);
        self.fail_run();
    }

    /// Run one Task of `step` after the readiness gate, watching the READY
    /// Services' `onRun` for an exit while it runs (How Jobs Are Run
    /// "Service failure and restart" step 1): under `RERUN` the Task is
    /// canceled and requeued; under `KEEP` it continues while the Service
    /// relaunches, unless the Service lists a Step a pending `RERUN`
    /// returns, which holds the relaunch until that Step has completed
    /// again. The failure is handled with every other failure a poll then
    /// observes ([`ServiceManager::failures_observed_with`](services::ServiceManager::failures_observed_with)),
    /// in one [`ServiceManager::begin_recovery`](services::ServiceManager::begin_recovery)
    /// call, so a `RERUN` among them holds the
    /// others' relaunches too. A `RERUN` that returns the Step without its
    /// falling in the failed Service's scope lets the Task finish, and no
    /// further Task of the Step starts before the requeue
    /// ([`gate_services_for_step`](Self::gate_services_for_step)). When a
    /// Service in whose scope the Step
    /// falls becomes FAILED while the Task runs, the Task is canceled and
    /// fails (step 4); it is not requeued.
    ///
    /// `param_lines` are printed under the "Running Task" banner (one
    /// `name = value` line per Task parameter).
    async fn run_task(
        &mut self,
        step: &Step,
        task_values: Option<&TaskParameterSet>,
        param_lines: &[String],
    ) -> Result<TaskRun, RunError> {
        if self.gate_services_for_step(&step.name).await? {
            return Ok(TaskRun::Rerun);
        }
        if self.is_stopping() {
            return Ok(TaskRun::Aborted);
        }
        // A Task belongs to the Job Template: it sees the inline Services
        // whose scope includes its Step and the bound required Services.
        let symtab = self.task_symtab(
            &step.resolved_symtab,
            &Document::JobTemplate,
            Visibility::Step(&step.name),
        )?;
        self.begun_steps.insert(step.name.clone());
        let cancel = self.session.cancel_handle();
        let task_start = Instant::now();
        let mut rerun = false;
        let mut failed_by_service = false;
        let mut failed_out_of_scope = false;
        // Whether the Task has passed the daemon wait: a Service FAILED
        // outside the Step's scope stops the wait, but lets a Task that has
        // begun finish.
        let past_the_wait = std::cell::Cell::new(false);
        let result = {
            let Self {
                session, services, ..
            } = self;
            // RFC 0014 (Template Schemas §4.6 item 2): the Task waits for
            // the daemons to be READY, and the banner follows that wait.
            // Both are inside the one future the Services are watched over,
            // so a Service event during the wait is handled as during the
            // Task. How the wait ended decides what follows
            // (specs/cli/run.md, "How the wait before an entry or a Task
            // ends"): a wait that ended clear or canceled goes on to the
            // Task, which a canceled wait ends canceled at once; any other
            // end is returned, and the Task does not run.
            let mut task = Box::pin(async {
                match session.wait_for_daemon_gate().await? {
                    DaemonWait::Clear | DaemonWait::Canceled => {}
                    held => return Ok(TaskAttempt::Held(held)),
                }
                past_the_wait.set(true);
                print_banner("Running Task");
                if !param_lines.is_empty() {
                    println!("{}\tParameter values:", crate::format_log_timestamp());
                    for line in param_lines {
                        println!("{}\t{line}", crate::format_log_timestamp());
                    }
                }
                session
                    .run_task(&step.name, &step.script, task_values, &symtab, None)
                    .await
                    .map(TaskAttempt::Ran)
            });
            loop {
                let event =
                    match task_or_service_event(&mut task, services.wait_in_task_event()).await {
                        TaskOrService::Task(r) => break r,
                        TaskOrService::Service(e) => e,
                    };
                let detected = match event {
                    services::InTaskEvent::Instance(d) => d,
                    services::InTaskEvent::Failed(scope) => {
                        if !scope.contains(&step.name) {
                            // A Service outside this Step's scope is FAILED:
                            // a Task that has begun finishes ("Service
                            // failure and restart" step 4 fails only the
                            // Tasks in the scope), and the run fails when it
                            // returns, before this Step starts another Task
                            // or its Environments exit. A Task still in the
                            // daemon wait does not begin: the wait is
                            // stopped, as before an entry.
                            failed_out_of_scope = true;
                            if !past_the_wait.get() {
                                cancel.stop_daemon_gate();
                            }
                            continue;
                        }
                        println!(
                            "{}\tCanceling the running Task of Step '{}': a Service in whose \
                             scope it falls is FAILED; the Task fails and is not retried",
                            crate::format_log_timestamp(),
                            step.name
                        );
                        // The stop cancels the Task, or its daemon wait or a
                        // re-entry's onEnter there, and lets a re-entry's
                        // onExit finish; it is kept, so it is not lost when
                        // it comes as the wait is woken for another reason.
                        cancel.stop_daemon_gate();
                        failed_by_service = true;
                        break task.await;
                    }
                };
                // Every failure a poll observes with this one is handled
                // with it, so the Steps their `RERUN`s return are decided
                // before any of their relaunches begins.
                let detected = services.failures_observed_with(detected);
                let rerun_scopes = services.begin_recovery(detected).await;
                if !rerun_scopes.iter().any(|s| s.contains(&step.name)) {
                    // Only the Tasks in the Service's scope are canceled
                    // ("Service failure and restart" step 1): this one
                    // continues, and the plan's Steps are returned once its
                    // Step completes or reaches its next gate.
                    continue;
                }
                println!(
                    "{}\tCanceling the running Task of Step '{}': a Service with \
                     completedTasks: RERUN is UNREADY; the Task returns to the queue",
                    crate::format_log_timestamp(),
                    step.name
                );
                cancel.cancel(None, false);
                rerun = true;
                break task.await;
            }
        };
        self.forget_environments_the_session_exited();
        if failed_out_of_scope {
            self.collect_finished_service_failures().await;
        }
        let result = match result.map_err(|e| format!("Step '{}': {e}", step.name))? {
            TaskAttempt::Ran(result) => result,
            // A re-entry's action (§4.6 item 4) that failed on its own is the
            // Task's error, as before the Task runs; so is one a `RERUN`'s
            // cancel ended, since the Session, now ending-only, cannot run
            // the returned Task.
            TaskAttempt::Held(DaemonWait::ReentryFailed { error, canceled })
                if !canceled || rerun =>
            {
                return Err(format!("Step '{}': {error}", step.name).into());
            }
            // The stop (a Service FAILED, in any scope) or a cancel ended the
            // wait, or a re-entry's action in it: the run has failed, the
            // Task did not run, and the wait's end is not its error.
            TaskAttempt::Held(_) => {
                self.fail_run();
                return Ok(TaskRun::Aborted);
            }
        };
        let task_duration = task_start.elapsed().as_secs_f64();
        if failed_by_service {
            println!(
                "{}\tTask canceled; it fails with its Service's scope",
                self.timestamp()
            );
            // The Service's failure itself is recorded when the next gate
            // or scope stop collects its FAILED outcome
            // (`record_service_failure`). Setting the flag now stops the run
            // at once (`is_stopping`), before this Step starts another Task
            // or the next Step enters its Step Environments.
            self.fail_run();
            return Ok(TaskRun::Completed(task_duration));
        }

        if rerun {
            println!(
                "{}\tTask canceled; it returns to the queue (not a Task failure)",
                self.timestamp()
            );
            return Ok(TaskRun::Rerun);
        }
        println!(
            "{}\tProcess exited with code: {}",
            self.timestamp(),
            result.exit_code.unwrap_or(-1)
        );
        self.tasks_run += 1;
        if result.state != ActionState::Success {
            self.fail_run();
            // RFC 0014 §4.6 item 5: a daemon that became FAILED canceled
            // the Task; say which daemon and why, as a daemon that fails
            // before a Task is reported. Taken from the Session's state,
            // not the Task's message, which the Task itself may have set.
            for entered in &self.entered_envs {
                if let Some(openjd_sessions::DaemonState::Failed { reason }) =
                    self.session.daemon_state(&entered.identifier)
                {
                    eprintln!(
                        "ERROR: Step '{}': The daemon of Environment '{}' is FAILED: {reason}",
                        step.name, entered.env.name
                    );
                }
            }
        }
        Ok(TaskRun::Completed(task_duration))
    }

    fn record_interruption(&mut self) {
        if self.interrupted.load(Ordering::SeqCst) {
            println!("{}\tInterruption signal received.", self.timestamp());
            self.fail_run();
        }
    }
}

/// Print a section banner of the run's log.
fn print_banner(label: &str) {
    let timestamp = crate::format_log_timestamp;
    println!(
        "{}\t==============================================",
        timestamp()
    );
    println!("{}\t--------- {label}", timestamp());
    println!(
        "{}\t==============================================",
        timestamp()
    );
}

/// Whether an Environment whose listed Services are `readiness` is entered
/// only after a gate (invariant W): always when one has a published failure,
/// which a gate always handles; when one is starting or idle to start, unless
/// a gate has just run for this Environment (`gated`), so a gate that cannot
/// make it READY is not run again for it.
fn gate_before_enter(readiness: services::ListedReadiness, gated: bool) -> bool {
    match readiness {
        services::ListedReadiness::Failed => true,
        services::ListedReadiness::Pending => !gated,
        services::ListedReadiness::Ready => false,
    }
}

/// Run `action`, a Task Session Environment's enter or exit or the daemon
/// wait before an entry, while watching
/// the Services (invariant W, specs/sessions/service-session.md): a FAILED
/// fails the run at once ([`RunFailure::set`](run_failure::RunFailure::set),
/// the flag [`RunContext::fail_run`] sets), so every Service's end is decided
/// before any Environment that lists it exits or enters; an instance failure
/// that uses the Service's last attempt goes to its recovery, whose FAILED is
/// reported on a later pass; any other instance failure is left to the next
/// gate ([`ServiceManager::defer_failure`](services::ServiceManager::defer_failure)),
/// which applies its restart policy, and the
/// watchers skip that instance from then on and go on watching the others.
/// With `cancel_on_failure`, a FAILED also stops the daemon gate through that
/// handle ([`SessionCancelHandle::stop_daemon_gate`](openjd_sessions::SessionCancelHandle::stop_daemon_gate)),
/// as for the daemon wait, after which the failed run runs nothing.
/// Returns the action's output, and whether a FAILED was seen, for the caller
/// to collect ([`RunContext::collect_finished_service_failures`]) so the
/// Results name it.
async fn watch_services_while<F>(
    action: &mut F,
    services: &mut ServiceManager,
    session_failed: &mut run_failure::RunFailure,
    cancel_on_failure: Option<&openjd_sessions::SessionCancelHandle>,
) -> (F::Output, bool)
where
    F: std::future::Future + Unpin,
{
    let mut service_failed = false;
    loop {
        let event = match task_or_service_event(action, services.wait_in_task_event()).await {
            TaskOrService::Task(r) => return (r, service_failed),
            TaskOrService::Service(e) => e,
        };
        match event {
            services::InTaskEvent::Failed(_) => {
                service_failed = true;
                session_failed.set(services);
                if let Some(cancel) = cancel_on_failure {
                    // The stop ends the daemon wait, or a re-entry's owner
                    // wait or onEnter, and lets a re-entry's onExit run to
                    // completion; it is kept, so the wait ends at its next
                    // pass whatever woke it.
                    cancel.stop_daemon_gate();
                }
            }
            services::InTaskEvent::Instance(d) if services.uses_last_attempt(&d) => {
                services.begin_recovery(vec![d]).await;
            }
            services::InTaskEvent::Instance(d) => services.defer_failure(&d),
        }
    }
}

/// Which of a running Task and the Services' in-Task watcher
/// [`task_or_service_event`] found ready first.
enum TaskOrService<R, E> {
    /// The Task ended, with this result.
    Task(R),
    /// The Services' watcher reported this event while the Task runs.
    Service(E),
}

/// Poll the running `task`, then the Services' in-Task watcher `service`
/// ([`ServiceManager::wait_in_task_event`]), and return the first that is
/// ready.
///
/// The Task is polled first, so when the Task ends in the same poll as a
/// Service event is reported, the Task's end decides. How Jobs Are Run
/// "Service failure and restart" cancels a running Task (step 1, under
/// `RERUN`) or fails it (step 4, when the Service is FAILED); a Task that
/// has completed is not running, and the rest of the restart decision
/// applies to it as to the scope's other completed Tasks.
///
/// The watcher is polled inside [`tokio::task::unconstrained`]. A Task that
/// floods its output spends the cooperative budget on every poll (its
/// subprocess reader charges each line), after which every budget-aware
/// future polled in the same poll, such as the watch channels and
/// `JoinHandle`s the watcher awaits, returns `Pending` though its state has
/// changed. Unconstrained, the watcher still sees a Service's failure while
/// the Task floods. It does not spin there: between events
/// `wait_ready_instance_failure` waits on the Services' exit and health
/// watches and on `Shared::settled`, and each pass of
/// `ServiceManager::wait_in_task_event` that reports no event consumes the
/// one `settled` permit a finished background task stores
/// (`Shared::spawn_background`).
async fn task_or_service_event<T, S>(
    task: &mut T,
    service: S,
) -> TaskOrService<T::Output, S::Output>
where
    T: std::future::Future + Unpin,
    S: std::future::Future,
{
    tokio::select! {
        biased;
        r = task => TaskOrService::Task(r),
        e = tokio::task::unconstrained(service) => TaskOrService::Service(e),
    }
}

/// Strip the `\\?\` extended-length path prefix that Rust's `canonicalize()` and
/// `current_dir()` add on Windows. Most tools (bash, Python, etc.) don't understand it.
pub fn strip_extended_prefix(path: &std::path::Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

#[derive(Args)]
#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub struct RunArgs {
    /// Path to the job template file
    pub path: PathBuf,

    /// The name of the Step to run (if omitted, runs all steps; auto-selects if only one step)
    #[arg(long)]
    pub step: Option<String>,

    /// Job parameters (Key=Value, file://path, or inline JSON '{"Key": "Value"}')
    #[arg(short = 'p', long = "job-param", alias = "parameter")]
    pub parameters: Vec<String>,

    /// Run a single task with explicit parameter values (PARAM=VALUE, repeatable).
    /// Mutually exclusive with --tasks and --maximum-tasks.
    #[arg(long = "task-param", short = 't', action = clap::ArgAction::Append, conflicts_with_all = ["tasks", "maximum_tasks"])]
    pub task_params: Vec<String>,

    /// Run specific tasks from a JSON/YAML file (file://path) or inline JSON array.
    /// Mutually exclusive with --task-param and --maximum-tasks.
    #[arg(long = "tasks", conflicts_with_all = ["task_params", "maximum_tasks"])]
    pub tasks: Option<String>,

    /// Environment Template files, attached in the order given, as a queue
    /// would: their Environments are entered before the Job's own, and
    /// (SERVICE extension) their Services are added to the Job (repeatable)
    #[arg(long = "environment", alias = "env")]
    pub environments: Vec<PathBuf>,

    /// Path mapping rules (file://path or inline JSON). Must have version 'pathmapping-1.0'.
    #[arg(long = "path-mapping-rules")]
    pub path_mapping_rules: Option<String>,

    /// Run dependency steps before the target step
    #[arg(long = "run-dependencies")]
    pub run_dependencies: bool,

    /// Do not run dependency steps (default)
    #[arg(long = "no-run-dependencies")]
    pub no_run_dependencies: bool,

    /// Maximum number of tasks to run (-1 for all).
    /// Mutually exclusive with --task-param and --tasks.
    #[arg(long = "maximum-tasks", default_value = "-1")]
    pub maximum_tasks: i64,

    /// Extensions to support (comma-separated or repeated). Empty string disables all.
    #[arg(long = "extensions")]
    pub extensions: Option<String>,

    /// Preserve the Session working directories (the Task Session's and each
    /// Service Session's) after completion
    #[arg(long)]
    pub preserve: bool,

    /// Enable verbose logging while running the Session, including every
    /// Service health-probe result
    #[arg(long)]
    pub verbose: bool,

    /// How to format log output timestamps
    #[arg(long = "timestamp-format", value_parser = ["relative", "local", "utc"], default_value = "relative")]
    pub timestamp_format: String,

    /// How to format the command's output
    #[arg(long = "output", value_parser = ["human-readable", "json", "yaml"], default_value = "human-readable")]
    pub output: String,
}

#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub async fn execute(args: RunArgs) -> Result<(), RunError> {
    execution::execute(args).await
}

/// The Job with each Service's Step `dependencies` folded into its Steps'
/// (Template Schemas §9 item 4): a Step in the scope of a Service that
/// depends on Step `D` cannot run before `D` has completed, since its Tasks
/// wait for the Service and the Service waits for `D`. A Service's scope
/// already includes the Steps that reach it through other Services (§9.1
/// rule 2), so a chain `Use -> Service Front -> Service Back -> Prepare`
/// folds `Prepare` into `Use` through Back's scope. The result orders the
/// run so the implied edges hold; the Job's own `steps` are not changed
/// otherwise. A Service whose scope is every Step lists no Step (validation
/// rejects it), so nothing is folded for it; `service` entries are the
/// Service gate's concern and are not folded.
fn with_implied_step_dependencies(job: &Job) -> Job {
    let mut ordered = job.clone();
    for service in job.services.iter().flatten() {
        let Some(scope) = service.scope.step_names() else {
            continue;
        };
        let step_deps: Vec<&str> = service.depends_on_steps().collect();
        if step_deps.is_empty() {
            continue;
        }
        for step in ordered.steps.iter_mut().filter(|s| scope.contains(&s.name)) {
            let existing = step.dependencies.get_or_insert_with(Vec::new);
            for dep in &step_deps {
                if *dep != step.name && !existing.iter().any(|d| d.step() == Some(dep)) {
                    existing.push(openjd_model::job::StepDependency::on_step(*dep));
                }
            }
        }
    }
    ordered
}

/// Resolve step dependencies transitively, returning indices in execution
/// order. A `service` entry (RFC 0009) names a Service, not a Step, and is
/// skipped.
fn resolve_step_dependencies(job: &openjd_model::job::Job, target_idx: usize) -> Vec<usize> {
    let step_name_to_idx: HashMap<String, usize> = job
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.clone(), i))
        .collect();
    let mut visited = std::collections::HashSet::new();
    let mut order = Vec::new();
    fn visit(
        job: &openjd_model::job::Job,
        idx: usize,
        name_to_idx: &HashMap<String, usize>,
        visited: &mut std::collections::HashSet<usize>,
        order: &mut Vec<usize>,
    ) {
        if !visited.insert(idx) {
            return;
        }
        if let Some(deps) = &job.steps[idx].dependencies {
            for dep in deps {
                let Some(step) = dep.step() else {
                    continue;
                };
                if let Some(&dep_idx) = name_to_idx.get(step) {
                    visit(job, dep_idx, name_to_idx, visited, order);
                }
            }
        }
        order.push(idx);
    }
    visit(job, target_idx, &step_name_to_idx, &mut visited, &mut order);
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `RunContext` with a Task Session under `root` and no Service, and
    /// its interruption flag.
    fn test_context(root: &std::path::Path) -> (RunContext, Arc<AtomicBool>) {
        test_context_preserving(root, false)
    }

    /// [`test_context`], with the run's `--preserve` set to `preserve`.
    fn test_context_preserving(
        root: &std::path::Path,
        preserve: bool,
    ) -> (RunContext, Arc<AtomicBool>) {
        let session = Session::with_config(openjd_sessions::session::SessionConfig {
            session_id: "interrupt-test".to_string(),
            job_parameter_values: HashMap::new(),
            path_mapping_rules: None,
            retain_working_dir: preserve,
            callback: None,
            os_env_vars: None,
            session_root_directory: Some(root.to_path_buf()),
            user: None,
            profile: None,
            cancel_token: None,
            sticky_bit_policy: Default::default(),
            debug_collect_stdout: false,
            echo_openjd_directives: true,
            log_tag: None,
            limits: Default::default(),
        })
        .unwrap();
        let interrupted = Arc::new(AtomicBool::new(false));
        let ctx = RunContext {
            session,
            entered_envs: Vec::new(),
            interrupted: interrupted.clone(),
            started_at: Instant::now(),
            tasks_run: 0,
            session_failed: Default::default(),
            services: ServiceManager::new(services::ServiceRunConfig {
                job_parameter_values: HashMap::new(),
                path_mapping_rules: None,
                retain_working_dir: preserve,
                profile: openjd_model::ModelProfile::default(),
                attached_profiles: Vec::new(),
                requirement_bindings: Vec::new(),
                host_ports: openjd_sessions::HostPorts::new(),
                cancel_token: CancellationToken::new(),
                teardown_cancel_token: CancellationToken::new(),
                limits: Default::default(),
            }),
            failed_services: Vec::new(),
            session_settings: execution::SessionSettings {
                param_values: HashMap::new(),
                path_rules: Vec::new(),
                preserve,
                profile: openjd_model::ModelProfile::default(),
                cancel_token: CancellationToken::new(),
                host_ports: openjd_sessions::HostPorts::new(),
            },
            preserved_working_dirs: Vec::new(),
            begun_steps: BTreeSet::new(),
            step_walks: HashMap::new(),
        };
        (ctx, interrupted)
    }

    #[test]
    fn observed_interruption_marks_run_failed() {
        let root = tempfile::tempdir().unwrap();
        let (mut ctx, interrupted) = test_context(root.path());
        ctx.record_interruption();
        assert!(!ctx.session_failed.is_set());

        interrupted.store(true, Ordering::SeqCst);
        ctx.record_interruption();
        assert!(ctx.session_failed.is_set());
        ctx.session.cleanup();
    }

    /// `end_session` ends the Session through `cleanup()` in both modes,
    /// and with `preserve` records the directory that cleanup kept.
    #[test]
    fn end_session_cleans_up_and_keeps_a_preserved_dir() {
        for preserve in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let (mut ctx, _) = test_context_preserving(root.path(), preserve);
            let dir = ctx.session.working_directory().to_path_buf();

            ctx.end_session(preserve);

            assert_eq!(
                ctx.session.state(),
                openjd_sessions::session::SessionState::Ended,
                "preserve={preserve}"
            );
            assert_eq!(dir.is_dir(), preserve, "preserve={preserve}");
            let expected: Vec<&std::path::Path> =
                preserve.then_some(dir.as_path()).into_iter().collect();
            assert_eq!(
                ctx.preserved_working_dirs
                    .iter()
                    .map(|d| d.as_path())
                    .collect::<Vec<_>>(),
                expected,
                "preserve={preserve}"
            );
        }
    }

    /// `replace_task_session` ends the old Session as `end_session` does,
    /// through `cleanup()` (so its drop logs no "dropped without calling
    /// cleanup()" warning), keeping and recording its directory with
    /// `--preserve`, and makes the replacement the current Session.
    #[test]
    fn replace_task_session_ends_the_old_session_through_end_session() {
        testing_logger::setup();
        for preserve in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let (mut ctx, _) = test_context_preserving(root.path(), preserve);
            let old_dir = ctx.session.working_directory().to_path_buf();
            let replacement = test_context_preserving(root.path(), preserve).0.session;
            let new_dir = replacement.working_directory().to_path_buf();

            ctx.replace_task_session(replacement, "the test's Tasks");

            assert_eq!(
                ctx.session.working_directory(),
                new_dir,
                "preserve={preserve}"
            );
            assert_eq!(old_dir.is_dir(), preserve, "preserve={preserve}");
            let expected: Vec<&std::path::Path> =
                preserve.then_some(old_dir.as_path()).into_iter().collect();
            assert_eq!(
                ctx.preserved_working_dirs
                    .iter()
                    .map(|d| d.as_path())
                    .collect::<Vec<_>>(),
                expected,
                "preserve={preserve}"
            );
            ctx.end_session(preserve);
        }
        testing_logger::validate(|logs| {
            let dropped: Vec<&str> = logs
                .iter()
                .map(|l| l.body.as_str())
                .filter(|b| b.contains("dropped without calling cleanup()"))
                .collect();
            assert!(dropped.is_empty(), "{dropped:?}");
        });
    }

    /// An internal error from stopping the Services at the end of the run
    /// (`stop_all`, a background task that panicked) fails the run; it
    /// names no Service.
    #[test]
    fn an_error_stopping_the_services_fails_the_run() {
        let root = tempfile::tempdir().unwrap();
        let (mut ctx, _) = test_context(root.path());
        ctx.record_stop_all(Ok(Vec::new()));
        assert!(!ctx.session_failed.is_set());
        ctx.record_stop_all(Err("S: background task failed: panicked".into()));
        assert!(ctx.session_failed.is_set());
        assert!(ctx.failed_services.is_empty());
        ctx.session.cleanup();
    }

    /// Poll `task_or_service_event` exactly once, as the Task loop of
    /// `run_task` does on each wake.
    async fn poll_once<T, S>(
        task: &mut T,
        service: S,
    ) -> std::task::Poll<TaskOrService<T::Output, S::Output>>
    where
        T: std::future::Future + Unpin,
        S: std::future::Future,
    {
        let mut event = std::pin::pin!(task_or_service_event(task, service));
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(event.as_mut(), cx))
        })
        .await
    }

    /// A stand-in for a Task that floods its output: each poll spends the
    /// whole cooperative budget, as its subprocess reader does charging a
    /// line at a time, and it never ends.
    fn flooding_task() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async {
            loop {
                tokio::task::consume_budget().await;
            }
        })
    }

    /// The tie: a Task that ends in the same poll as the Services' watcher
    /// reports an event decides, because it has completed ("Service failure
    /// and restart" steps 1 and 4 cancel and fail only running Tasks).
    /// Polled many times, because an unbiased `select!` starts at a random
    /// branch and would pass a single poll by chance.
    #[tokio::test]
    async fn a_task_that_ends_in_the_same_poll_as_a_service_event_decides() {
        for _ in 0..64 {
            let mut task = std::future::ready("task ended");
            let polled = poll_once(&mut task, std::future::ready("service failed")).await;
            assert!(
                matches!(
                    polled,
                    std::task::Poll::Ready(TaskOrService::Task("task ended"))
                ),
                "the Task's end must decide the tie"
            );
        }
    }

    /// A Service failure published on a watch channel, as a Service
    /// Session's exit and health watches publish it, is seen in the same
    /// poll in which a flooding Task spends the cooperative budget. Polled
    /// within that budget, the watch would report nothing until the Task
    /// ended.
    #[tokio::test]
    async fn a_watch_change_is_seen_while_the_task_spends_the_budget() {
        let (tx, mut rx) = tokio::sync::watch::channel(0);
        tx.send(1).unwrap();
        let service = async move {
            rx.changed().await.unwrap();
            *rx.borrow()
        };
        let mut task = flooding_task();
        let polled = poll_once(&mut task, service).await;
        assert!(
            matches!(polled, std::task::Poll::Ready(TaskOrService::Service(1))),
            "the watch change must be seen while the Task floods"
        );
    }

    /// The same for a background start or relaunch that has finished
    /// (`promote_finished_relaunches` awaits its `JoinHandle`, which is how
    /// a relaunch's FAILED verdict reaches the running Task).
    #[tokio::test]
    async fn a_finished_join_handle_is_seen_while_the_task_spends_the_budget() {
        let handle = tokio::spawn(async { "relaunch FAILED" });
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
        let mut task = flooding_task();
        let polled = poll_once(&mut task, handle).await;
        assert!(
            matches!(
                polled,
                std::task::Poll::Ready(TaskOrService::Service(Ok("relaunch FAILED")))
            ),
            "the finished JoinHandle must be seen while the Task floods"
        );
    }
}
