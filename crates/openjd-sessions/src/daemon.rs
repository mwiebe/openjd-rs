// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Environment daemons — RFC 0014, the `ENV_DAEMON` extension (Template
//! Schemas §4.6, How Jobs Are Run "Daemons").
//!
//! An Environment whose script defines `onDaemonRun` runs a daemon in each
//! Session that enters it. The [`Session`](crate::Session) resolves the
//! daemon when it enters the Environment ([`DaemonSpec`]) and hands it to a
//! supervisor, a tokio task of its own ([`spawn_supervisor`]), which
//! launches `onDaemonRun` (or the wrapping Environment's `onWrapDaemonRun`)
//! with the onRun driver of [`crate::supervised`], probes it with the
//! Environment's `healthCheck`, publishes its state ([`Supervision`]), and
//! relaunches it in place after a failure while restarts remain. The
//! Session reads the published states to hold the next Environment and the
//! next Task until every daemon is READY, to re-enter an Environment whose
//! daemon failed before it was READY, and to fail once a daemon has no
//! restarts left. The pieces that need the Session itself — the re-entry,
//! which runs `onExit` and `onEnter`, and the exit, which runs `onExit` once
//! the daemon has stopped — stay in `session.rs`.
//!
//! See `specs/sessions/daemons.md`.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use openjd_expr::function_library::FunctionLibrary;
use openjd_model::job::Action;
use openjd_model::symbol_table::SymbolTable;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::action::ActionState;
use crate::action_filter::LiveRedactions;
use crate::error::SessionError;
use crate::logging::{LogContent, LogTag};
use crate::service_session::{
    format_exit_code, CheckDriverInputs, HealthPlan, ServiceHealth, ServiceRunExit,
    SERVICE_DEFAULT_NOTIFY_PERIOD,
};
use crate::session::{ActionStatusFields, DetachedRunnerFactory, SessionCancelHandle};
use crate::subprocess::{terminate_recorded, PidSlot};
use crate::supervised::{drive_run, RunDriverInputs};
use crate::{session_log, session_tagged_log};

/// Why an environment-variable message from a daemon is ignored, for its
/// log line (Template Schemas §4.6 item 7).
const DAEMON_ENV_MESSAGE_NOTE: &str = "a daemon's environment variable messages are not honored";

/// The state of an Environment's daemon in a Session, as
/// [`Session::daemon_state`](crate::Session::daemon_state) reports it.
///
/// ```
/// use openjd_sessions::DaemonState;
///
/// assert_eq!(DaemonState::Ready.to_string(), "READY");
/// assert_eq!(DaemonState::Unready.to_string(), "UNREADY");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// Not READY: waiting to be launched or relaunched, launched and not
    /// yet READY, or failed with a restart remaining (Template Schemas §4.6
    /// items 2 and 4). The Session starts no later Environment and no Task
    /// while a daemon is in this state.
    Unready,
    /// A probe succeeded and the instance has not failed since.
    Ready,
    /// The daemon failed with no restarts left (§4.6 item 5): the
    /// Environment has failed, and so has the Session.
    Failed {
        /// Why the last instance failed, and how many restarts it used.
        reason: String,
    },
    /// The daemon is no longer supervised, and nothing it does is a
    /// failure: the Session has begun to exit the Environment (§4.6 item
    /// 6), or a daemon of an Environment entered before this one is FAILED,
    /// which fails the Session, and this daemon's pending launch or
    /// relaunch was dropped.
    Stopping,
}

impl std::fmt::Display for DaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unready => write!(f, "UNREADY"),
            Self::Ready => write!(f, "READY"),
            Self::Failed { .. } => write!(f, "FAILED"),
            Self::Stopping => write!(f, "STOPPING"),
        }
    }
}

/// What a daemon's supervisor publishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Supervision {
    /// Not READY, and the supervisor is on it: waiting to launch or relaunch
    /// the daemon, or waiting for an instance to become READY.
    Unready,
    /// The current instance is READY.
    Ready,
    /// The daemon failed before it was READY since the Session entered its
    /// Environment, `onDaemonRun` exited, the Environment declares ports,
    /// and a restart remains: the Session exits and enters the Environment
    /// again with new port numbers (Template Schemas §4.6 item 4). The
    /// supervisor has ended.
    Reenter {
        /// Restarts used so far, this one included.
        restarts_used: u64,
        /// Why the instance failed.
        reason: String,
    },
    /// No restarts left (§4.6 item 5). The supervisor has ended.
    Failed {
        /// Why the last instance failed, and how many restarts it used.
        reason: String,
    },
    /// The Session has begun to exit the Environment (§4.6 item 6). The
    /// supervisor runs until the instance has exited, then ends.
    Stopping,
}

impl Supervision {
    /// Whether a daemon in this state holds back what §4.6 item 2 lists:
    /// a later Environment, a later daemon's launch, and a Task.
    pub(crate) fn holds_the_session(&self) -> bool {
        matches!(self, Self::Unready | Self::Reenter { .. })
    }

    /// The public form.
    pub(crate) fn public(&self) -> DaemonState {
        match self {
            Self::Unready | Self::Reenter { .. } => DaemonState::Unready,
            Self::Ready => DaemonState::Ready,
            Self::Failed { reason } => DaemonState::Failed {
                reason: reason.clone(),
            },
            Self::Stopping => DaemonState::Stopping,
        }
    }
}

/// One of the daemon's two actions, resolved when the Session entered the
/// Environment and run as resolved by every instance: the Environment's own
/// `onDaemonRun` / `onDaemonHealthCheck` in its own scope, or the wrapping
/// Environment's `onWrapDaemonRun` / `onWrapDaemonHealthCheck` in the hook's
/// scope.
pub(crate) struct ResolvedDaemonAction {
    /// The name of the action that runs.
    pub(crate) name: &'static str,
    pub(crate) action: Action,
    pub(crate) symtab: Box<SymbolTable>,
    pub(crate) library: Arc<FunctionLibrary>,
}

/// Everything a daemon's instances share: fixed when the Session enters the
/// Environment, kept across relaunches (Template Schemas §4.6 item 4: the
/// same ports and process environment).
pub(crate) struct DaemonSpec {
    /// The Environment's name.
    pub(crate) environment: String,
    pub(crate) run: ResolvedDaemonAction,
    /// The health-check action, for a `COMMAND` health check.
    pub(crate) check: Option<ResolvedDaemonAction>,
    /// The process environment of both actions (§4.6 item 1).
    pub(crate) env_vars: HashMap<String, Option<String>>,
    /// The health check, with its `TCP_CONNECT` targets on `127.0.0.1`.
    pub(crate) plan: HealthPlan,
    /// The resolved `restartPolicy.maxRestarts`.
    pub(crate) max_restarts: u64,
    /// Whether the Environment declares `ports`, which makes a failure
    /// before the first READY a re-entry (§4.6 item 4).
    pub(crate) declares_ports: bool,
}

impl DaemonSpec {
    /// How the log names the daemon.
    pub(crate) fn subject(&self) -> String {
        daemon_subject(&self.environment)
    }
}

/// How the log names the daemon of `environment`.
pub(crate) fn daemon_subject(environment: &str) -> String {
    format!("Environment '{environment}' daemon")
}

/// The tag of every line of one of a daemon's actions (Template Schemas
/// §4.6 item 8): the Environment's name and the action.
pub(crate) fn daemon_action_tag(environment: &str, action: &str) -> String {
    format!("{environment} {action}")
}

/// The Session's handle on one daemon's supervisor.
pub(crate) struct DaemonHandle {
    /// The Environment's identifier in the Session.
    pub(crate) identifier: String,
    /// The Environment's name.
    pub(crate) environment: String,
    pub(crate) state_rx: watch::Receiver<Supervision>,
    /// Fired when the Session begins to exit the Environment.
    pub(crate) exiting: CancellationToken,
    /// Fired to cancel the running instance now (after `exiting`).
    pub(crate) stop: CancellationToken,
    pub(crate) join: Option<tokio::task::JoinHandle<()>>,
    /// The `os_env_vars` the Environment was entered with, for a re-entry.
    pub(crate) os_env_vars: Option<HashMap<String, String>>,
    /// The process ids of the running instance and of its health check's
    /// invocation, so a Session dropped or cleaned up without exiting the
    /// Environment can kill them at once, without the runtime.
    run_pid: PidSlot,
    check_pid: PidSlot,
}

impl DaemonHandle {
    /// The published state, or [`Supervision::Stopping`] from the moment
    /// the Session began to exit the Environment, before the supervisor has
    /// published it, unless the daemon had already FAILED.
    pub(crate) fn supervision(&self) -> Supervision {
        let state = self.state_rx.borrow().clone();
        match state {
            Supervision::Failed { .. } => state,
            _ if self.exiting.is_cancelled() => Supervision::Stopping,
            _ => state,
        }
    }

    /// Begin the exit (§4.6 item 6): the daemon is no longer supervised,
    /// and an instance that is not READY is canceled at once.
    pub(crate) fn begin_exit(&self) {
        self.exiting.cancel();
    }

    /// Cancel the instance, if one runs, and wait for the supervisor to end.
    pub(crate) async fn stop_and_wait(&mut self) {
        self.exiting.cancel();
        self.stop.cancel();
        if let Some(join) = self.join.take() {
            if let Err(e) = join.await {
                log::error!(
                    target: "openjd.sessions",
                    "{} supervisor task failed: {e}",
                    daemon_subject(&self.environment)
                );
            }
        }
    }

    /// Kill the instance's and the health check's process trees now, without
    /// their cancelation method or the runtime: for a Session cleaned up or
    /// dropped without exiting the Environment.
    pub(crate) fn kill_now(&self) {
        self.killer().kill_now();
    }

    /// What [`DaemonHandle::kill_now`] needs, apart from the handle: for a
    /// caller that kills the daemon while it waits in
    /// [`DaemonHandle::stop_and_wait`] (an urgent cancel of the exit).
    pub(crate) fn killer(&self) -> DaemonKiller {
        DaemonKiller {
            exiting: self.exiting.clone(),
            stop: self.stop.clone(),
            run_pid: self.run_pid.clone(),
            check_pid: self.check_pid.clone(),
        }
    }
}

/// Kills a daemon's instance and health check at once (see
/// [`DaemonHandle::killer`]).
pub(crate) struct DaemonKiller {
    exiting: CancellationToken,
    stop: CancellationToken,
    run_pid: PidSlot,
    check_pid: PidSlot,
}

impl DaemonKiller {
    /// As [`DaemonHandle::kill_now`].
    pub(crate) fn kill_now(&self) {
        self.exiting.cancel();
        self.stop.cancel();
        terminate_recorded(&self.run_pid);
        terminate_recorded(&self.check_pid);
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        // A Session dropped, or cleaned up, without exiting the Environment:
        // kill the instance and its health check at once, since the runtime
        // that would cancel them with their cancelation method may be gone
        // next. After a normal stop both slots are empty.
        self.kill_now();
    }
}

/// What the supervisor needs besides the [`DaemonSpec`].
pub(crate) struct SupervisorContext {
    pub(crate) session_id: String,
    pub(crate) session_tag: Option<String>,
    /// Builds the runner of each instance, and of each instance's health
    /// check, with its own cancel slot and cross-user helper.
    pub(crate) runners: DetachedRunnerFactory,
    /// The Session-wide cancel token, if the caller gave one: every action
    /// token is its child, and its cancelation stops the daemon.
    pub(crate) parent_token: Option<CancellationToken>,
    /// The states of the daemons of the Environments the Session entered
    /// before this one, in entry order: a launch waits until each is READY
    /// (§4.6 item 2).
    pub(crate) earlier: Vec<watch::Receiver<Supervision>>,
    /// Bumped on every change of this daemon's state, so the Session can
    /// wait for a change of any daemon's.
    pub(crate) changes: Arc<watch::Sender<u64>>,
    /// The Session's record of the first daemon that became FAILED,
    /// `(Environment, reason)`, which a Service Session's `onRun` driver
    /// watches (§4.6 item 11).
    pub(crate) failed: Arc<watch::Sender<Option<(String, String)>>>,
    /// The Session's main cancel slot, to cancel the running Task or
    /// `onEnter` when the daemon becomes FAILED (§4.6 item 5).
    pub(crate) main_cancel: SessionCancelHandle,
    /// Restarts used before this supervisor began, by re-entries of the
    /// same entry of the Environment.
    pub(crate) restarts_used: u64,
    /// Where each instance's process id, and each health-check
    /// invocation's, is recorded (see [`DaemonHandle::kill_now`]).
    pub(crate) run_pid: PidSlot,
    pub(crate) check_pid: PidSlot,
    /// The Session's list of values to redact (§4.6 item 7), which every
    /// action of the Session reads as it filters each line of its output:
    /// a value the daemon reads is redacted from the next line of every
    /// action, a running Task's included.
    pub(crate) redactions: LiveRedactions,
}

/// Start supervising a daemon. The first launch waits until every earlier
/// daemon is READY.
pub(crate) fn spawn_supervisor(
    identifier: String,
    spec: DaemonSpec,
    ctx: SupervisorContext,
    os_env_vars: Option<HashMap<String, String>>,
) -> DaemonHandle {
    let (state_tx, state_rx) = watch::channel(Supervision::Unready);
    let exiting = CancellationToken::new();
    let stop = CancellationToken::new();
    let redacted_values = ctx.redactions.clone();
    let environment = spec.environment.clone();
    let (run_pid, check_pid) = (ctx.run_pid.clone(), ctx.check_pid.clone());
    let join = tokio::spawn(supervise(
        spec,
        ctx,
        state_tx,
        exiting.clone(),
        stop.clone(),
        redacted_values.clone(),
    ));
    DaemonHandle {
        identifier,
        environment,
        state_rx,
        exiting,
        stop,
        join: Some(join),
        os_env_vars,
        run_pid,
        check_pid,
    }
}

/// How one instance ended, as the supervisor decides on it.
enum InstanceEnd {
    /// The Session began to exit the Environment (or was canceled): not a
    /// failure, and the supervisor ends.
    Exiting,
    /// A failure (§4.6 item 3).
    Failed {
        reason: String,
        /// The instance's `onDaemonRun` exited before it was READY, rather
        /// than being canceled for a timeout, an `openjd_fail` line or a
        /// failed health check: a candidate for re-entry (item 4).
        exited_before_ready: bool,
        /// The instance was READY at some point.
        was_ready: bool,
        /// The task draining what the instance's output still carries after
        /// its exit (`SubprocessConfig::after_exit_drain`), which a relaunch
        /// or re-entry waits for, so the instances' lines do not interleave.
        drain: Option<tokio::task::JoinHandle<()>>,
    },
}

/// Publish `state` and bump the change counter.
fn publish(
    state_tx: &watch::Sender<Supervision>,
    changes: &watch::Sender<u64>,
    state: Supervision,
) {
    state_tx.send_if_modified(|current| {
        if *current == state {
            false
        } else {
            *current = state;
            true
        }
    });
    changes.send_modify(|n| *n = n.wrapping_add(1));
}

/// The supervisor of one daemon: launches it once the earlier daemons are
/// READY, publishes READY, relaunches it in place after a failure while
/// restarts remain, and ends when the Session begins to exit the
/// Environment, when it must be re-entered, or when it has FAILED.
async fn supervise(
    spec: DaemonSpec,
    mut ctx: SupervisorContext,
    state_tx: watch::Sender<Supervision>,
    exiting: CancellationToken,
    stop: CancellationToken,
    redacted_values: crate::action_filter::LiveRedactions,
) {
    let subject = spec.subject();
    let tag_text = daemon_action_tag(&spec.environment, spec.run.name);
    let session_id = ctx.session_id.clone();
    let parent = ctx.parent_token.clone().unwrap_or_default();
    let mut restarts_used = ctx.restarts_used;
    let mut launches: u64 = 0;
    // READY since the Session entered the Environment (§4.6 item 4): a
    // re-entry is a new entry, and a new supervisor.
    let mut ready_since_entry = false;
    loop {
        if exiting.is_cancelled() || parent.is_cancelled() {
            publish(&state_tx, &ctx.changes, Supervision::Stopping);
            return;
        }
        publish(&state_tx, &ctx.changes, Supervision::Unready);
        if !wait_for_earlier(&mut ctx.earlier, &subject, &session_id, &exiting, &parent).await {
            publish(&state_tx, &ctx.changes, Supervision::Stopping);
            return;
        }
        launches += 1;
        let (end, check) = run_instance(
            &spec,
            &ctx,
            &state_tx,
            &exiting,
            &stop,
            &parent,
            &redacted_values,
            launches,
        )
        .await;
        // Everything the exit decides is decided here, before any wait.
        // The in-flight health check's cancel only orders what follows: it
        // ends before the supervisor does (and so before the Environment's
        // onExit, item 6) and before a relaunch or re-entry (item 8).
        let (reason, exited_before_ready, drain) = match end {
            InstanceEnd::Exiting => {
                publish(&state_tx, &ctx.changes, Supervision::Stopping);
                finish_check(check, &session_id, &subject, &redacted_values).await;
                return;
            }
            InstanceEnd::Failed {
                reason,
                exited_before_ready,
                was_ready,
                drain,
            } => {
                ready_since_entry |= was_ready;
                (reason, exited_before_ready, drain)
            }
        };
        if restarts_used >= spec.max_restarts {
            declare_failed(&spec, &ctx, &state_tx, &reason, restarts_used);
            finish_check(check, &session_id, &subject, &redacted_values).await;
            return;
        }
        restarts_used += 1;
        finish_check(check, &session_id, &subject, &redacted_values).await;
        // The old instance's remaining output is drained before anything is
        // launched again (at most STDOUT_DRAIN_AFTER_KILL); the start of the
        // exit, or the Session's cancel, ends the wait.
        if let Some(drain) = drain {
            tokio::select! {
                _ = drain => {}
                () = exiting.cancelled() => {}
                () = parent.cancelled() => {}
            }
            if exiting.is_cancelled() || parent.is_cancelled() {
                publish(&state_tx, &ctx.changes, Supervision::Stopping);
                return;
            }
        }
        if exited_before_ready && !ready_since_entry && spec.declares_ports {
            session_log!(
                info,
                &session_id,
                LogContent::PROCESS_CONTROL,
                "{subject} exited before it was READY ({reason}); the Session enters its \
                 Environment again with new port numbers (restart {restarts_used} of {})",
                spec.max_restarts
            );
            publish(
                &state_tx,
                &ctx.changes,
                Supervision::Reenter {
                    restarts_used,
                    reason,
                },
            );
            return;
        }
        session_tagged_log!(
            info,
            &session_id,
            LogTag {
                session: ctx.session_tag.as_deref(),
                action: Some(&tag_text),
            },
            LogContent::PROCESS_CONTROL,
            "Relaunching {subject} in place (restart {restarts_used} of {}): {reason}",
            spec.max_restarts
        );
        // §4.6 item 4 lets a runtime wait a short time before a relaunch;
        // the pause bounds how fast a daemon that exits at once is
        // relaunched. readinessTimeoutSeconds is measured from the launch,
        // so it does not count. The start of the exit ends the wait.
        tokio::select! {
            () = tokio::time::sleep(RELAUNCH_DELAY) => {}
            () = exiting.cancelled() => {}
            () = parent.cancelled() => {}
        }
    }
}

/// The pause before a daemon is relaunched in place.
const RELAUNCH_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Wait until no earlier daemon holds back this one's launch (§4.6 item 2).
/// `false` when the Session began to exit the Environment, or was canceled,
/// first: the pending launch is dropped.
async fn wait_for_earlier(
    earlier: &mut [watch::Receiver<Supervision>],
    subject: &str,
    session_id: &str,
    exiting: &CancellationToken,
    parent: &CancellationToken,
) -> bool {
    // A supervisor that has ended has published its last state; a closed
    // channel is skipped rather than waited on.
    let mut closed = vec![false; earlier.len()];
    let mut logged = false;
    loop {
        if exiting.is_cancelled() || parent.is_cancelled() {
            return false;
        }
        // One reading of every state decides this pass, so a change between
        // two readings cannot be missed.
        let states: Vec<Supervision> = earlier
            .iter_mut()
            .map(|rx| rx.borrow_and_update().clone())
            .collect();
        // An earlier daemon that FAILED fails the Session: nothing more
        // launches.
        if states
            .iter()
            .any(|state| matches!(state, Supervision::Failed { .. }))
        {
            return false;
        }
        let holding = states
            .iter()
            .enumerate()
            .find_map(|(i, state)| (!closed[i] && state.holds_the_session()).then_some(i));
        let Some(i) = holding else {
            return true;
        };
        if !logged {
            logged = true;
            session_log!(
                info,
                session_id,
                LogContent::PROCESS_CONTROL,
                "{subject} waits for the daemon of an earlier Environment to be READY"
            );
        }
        tokio::select! {
            r = earlier[i].changed() => {
                if r.is_err() {
                    closed[i] = true;
                }
            }
            () = exiting.cancelled() => return false,
            () = parent.cancelled() => return false,
        }
    }
}

/// Launch one instance and observe it until it exits.
#[allow(clippy::too_many_arguments)]
async fn run_instance(
    spec: &DaemonSpec,
    ctx: &SupervisorContext,
    state_tx: &watch::Sender<Supervision>,
    exiting: &CancellationToken,
    stop: &CancellationToken,
    parent: &CancellationToken,
    redacted_values: &crate::action_filter::LiveRedactions,
    launch: u64,
) -> (InstanceEnd, Option<CheckJoin>) {
    let subject = spec.subject();
    let run_tag = daemon_action_tag(&spec.environment, spec.run.name);
    let session_id = ctx.session_id.clone();
    let log_tag = LogTag {
        session: ctx.session_tag.as_deref(),
        action: Some(&run_tag),
    };
    session_tagged_log!(
        info,
        &session_id,
        log_tag,
        LogContent::PROCESS_CONTROL,
        "Launching {} (launch {launch}). {}",
        spec.run.name,
        spec.plan.describe()
    );

    // The instance's own action slot, cancel token and runner.
    let token = match &ctx.parent_token {
        Some(p) => p.child_token(),
        None => CancellationToken::new(),
    };
    let (cancel_tx, cancel_rx) = watch::channel(None);
    let (mut runner, slot, route) = match ctx.runners.make(token.clone(), cancel_rx) {
        Ok(made) => made,
        Err(e) => {
            return (
                launch_failure(&subject, &session_id, spec.run.name, &e),
                None,
            )
        }
    };
    let run_gate = slot.set_action(token.clone(), cancel_tx);
    slot.set_cancel_method(
        crate::runner::cancel_method_for_action(
            &spec.run.action.cancelation,
            &spec.run.symtab,
            Some(&spec.run.library),
            &runner.limits,
            SERVICE_DEFAULT_NOTIFY_PERIOD,
        )
        .ok(),
    );
    runner.cancel_token = token;
    if runner.helper.is_some() {
        runner.helper_run_gate = Some(run_gate);
    }
    runner.action_tag = Some(run_tag.clone());
    // §4.6 item 8: the daemon is told of a cancel only by the signal.
    runner.write_cancel_info = false;
    // A daemon's output is never read back, and runs for as long as the
    // Session: it is not collected, whatever the Session's setting.
    runner.debug_collect_stdout = false;
    runner.pid_slot = Some(ctx.run_pid.clone());
    // A daemon may redirect its output and go on running.
    runner.daemon_process = true;
    // The run returns at the instance's exit; what a child still writes to
    // its output is drained by a task left here.
    let drain_slot = crate::subprocess::DrainSlot::default();
    runner.after_exit_drain = Some(drain_slot.clone());
    let (route_writer, route_token) = match route {
        Some((w, t)) => (Some(w), Some(t)),
        None => (None, None),
    };
    // Two handles on the instance's slot: the driver's, which cancels on
    // UNHEALTHY and `openjd_fail`, and the supervisor's.
    let driver_cancel_handle = slot.handle(route_writer.clone(), route_token.clone());
    let cancel_handle = slot.handle(route_writer, route_token);

    let check = match &spec.check {
        Some(check) => match prepare_check(spec, ctx, check, redacted_values) {
            Ok(inputs) => Some(inputs),
            Err(e) => return (launch_failure(&subject, &session_id, check.name, &e), None),
        },
        None => None,
    };

    let (message_tx, message_rx) = mpsc::unbounded_channel();
    let (health_tx, mut health_rx) = watch::channel(ServiceHealth::Pending);
    let (exit_tx, exit_rx) = watch::channel(None);
    let probe_stop = CancellationToken::new();
    let inputs = RunDriverInputs {
        session_id: session_id.clone(),
        subject: subject.clone(),
        probe_tag: Some(run_tag.clone()),
        honor_status_messages: false,
        env_message_note: DAEMON_ENV_MESSAGE_NOTE,
        session_tag: ctx.session_tag.clone(),
        runner,
        action_name: spec.run.name,
        action: spec.run.action.clone(),
        symtab: spec.run.symtab.clone(),
        library: spec.run.library.clone(),
        env_vars: spec.env_vars.clone(),
        plan: spec.plan.clone(),
        status: Arc::new(Mutex::new(ActionStatusFields::new())),
        callback: None,
        health_tx,
        exit_tx,
        message_tx,
        message_rx,
        cancel_requested: Arc::new(AtomicBool::new(false)),
        cancel_handle: driver_cancel_handle,
        check,
        check_stop: CancellationToken::new(),
        probe_stop: probe_stop.clone(),
        daemon_failure: None,
        redaction_sink: Some(redacted_values.clone()),
        defer_check_join: true,
    };
    let run = drive_run(inputs);
    tokio::pin!(run);

    let mut exit_began = false;
    let mut canceled_now = false;
    let mut was_ready = false;
    let mut health_closed = false;
    // The instance's process had exited when the exit began: asked of the
    // kernel, since the two can be ready at one poll.
    let mut exited_first = false;
    let output = loop {
        tokio::select! {
            // `run` is polled last: it reads the daemon's output, and an
            // output that floods spends the task's cooperative budget, which
            // the branches before it then have had first (a health change,
            // the exit beginning), so they are never starved of a turn.
            biased;
            () = stop.cancelled(), if !canceled_now && !exited_first => {
                if crate::subprocess::recorded_process_has_exited(&ctx.run_pid) {
                    // The instance exited before its Environment's exit
                    // began (§4.6 items 3 and 6): a failure, which its run's
                    // end, following at once, reports.
                    exited_first = true;
                    continue;
                }
                canceled_now = true;
                exit_began = true;
                probe_stop.cancel();
                cancel_handle.cancel(None, false);
            }
            () = parent.cancelled(), if !canceled_now => {
                // The Session is canceled: the action tokens are children
                // of the canceled one, so the instance is being canceled
                // already. Not a failure.
                canceled_now = true;
                exit_began = true;
                probe_stop.cancel();
                cancel_handle.cancel(None, false);
            }
            () = exiting.cancelled(), if !exit_began && !exited_first => {
                if crate::subprocess::recorded_process_has_exited(&ctx.run_pid) {
                    // As for `stop`: the exit came first.
                    exited_first = true;
                    continue;
                }
                // §4.6 item 6: no longer supervised; an instance that is
                // not READY is canceled at once, and a READY one runs on
                // until its Environment is exited.
                exit_began = true;
                probe_stop.cancel();
                publish(state_tx, &ctx.changes, Supervision::Stopping);
                if !health_rx.borrow().is_ready() {
                    canceled_now = true;
                    cancel_handle.cancel(None, false);
                }
            }
            r = health_rx.changed(), if !health_closed => {
                if r.is_err() {
                    health_closed = true;
                    continue;
                }
                if exit_began {
                    continue;
                }
                let health = health_rx.borrow_and_update().clone();
                match health {
                    ServiceHealth::Ready { .. } => {
                        if !was_ready {
                            was_ready = true;
                            publish(state_tx, &ctx.changes, Supervision::Ready);
                        }
                    }
                    ServiceHealth::TimedOut => {
                        // A failure (item 3): cancel the instance and wait
                        // for it to exit (item 4).
                        publish(state_tx, &ctx.changes, Supervision::Unready);
                        cancel_handle.cancel(None, false);
                    }
                    ServiceHealth::Unhealthy(_)
                    | ServiceHealth::Failed { .. }
                    | ServiceHealth::DaemonFailed { .. } => {
                        // The driver has canceled the instance; the gate
                        // holds again at once.
                        publish(state_tx, &ctx.changes, Supervision::Unready);
                    }
                    ServiceHealth::Pending | ServiceHealth::ExitedBeforeReady => {}
                }
            }
            out = &mut run => break out,
        }
    };
    let mut output = output;
    let check = output.check_join.take();
    redacted_values
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .extend(std::mem::take(&mut output.redacted_values));
    // The instance's own cross-user helper is done: shut it down cleanly
    // rather than leaving it to `Drop`'s kill. The shutdown waits for the
    // helper process, so it runs on a blocking thread, apart from the
    // decisions on the exit.
    if let Some(mut helper) = output.runner.helper.take() {
        tokio::task::spawn_blocking(move || helper.shutdown());
    }
    if !exit_began && !parent.is_cancelled() {
        // The instance has exited: the gate holds until a relaunch is READY.
        publish(state_tx, &ctx.changes, Supervision::Unready);
    }
    if exit_began || parent.is_cancelled() {
        return (InstanceEnd::Exiting, check);
    }
    let health = health_rx.borrow().clone();
    let exit = exit_rx.borrow().clone();
    let drain = drain_slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    let end = InstanceEnd::Failed {
        reason: describe_failure(spec.run.name, &health, exit.as_ref(), &spec.plan),
        exited_before_ready: matches!(health, ServiceHealth::ExitedBeforeReady),
        was_ready,
        drain,
    };
    (end, check)
}

/// The health check driver of an instance that has exited, handed back by
/// its onRun driver (`RunDriverInputs::defer_check_join`).
type CheckJoin = tokio::task::JoinHandle<crate::service_session::CheckDriverOutput>;

/// Wait for an exited instance's health check driver to end: it has been
/// told to stop, and an invocation in flight is being canceled with its own
/// cancelation method. Its redacted values join the Session's.
async fn finish_check(
    check: Option<CheckJoin>,
    session_id: &str,
    subject: &str,
    redacted_values: &crate::action_filter::LiveRedactions,
) {
    let Some(join) = check else {
        return;
    };
    match join.await {
        Ok(out) => redacted_values
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(out.redacted_values),
        Err(e) => session_log!(
            error,
            session_id,
            LogContent::EXCEPTION_INFO,
            "{subject} onDaemonHealthCheck driver task failed: {e}"
        ),
    }
}

/// The daemon has failed with no restarts left (§4.6 item 5): record the
/// Session's first daemon failure, publish FAILED, and cancel the running
/// Task or onEnter (an onExit runs to completion). Called by `supervise`
/// when the instance's run has returned, which for a same-user daemon is
/// its exit (`run_subprocess` returns then, and the onRun driver does not
/// wait for the health check), before any wait.
fn declare_failed(
    spec: &DaemonSpec,
    ctx: &SupervisorContext,
    state_tx: &watch::Sender<Supervision>,
    reason: &str,
    restarts_used: u64,
) {
    let subject = spec.subject();
    let session_id = &ctx.session_id;
    let reason = format!(
        "{reason}; {restarts_used} of {} restart(s) used (restartPolicy.maxRestarts)",
        spec.max_restarts
    );
    session_log!(
        error,
        session_id,
        LogContent::PROCESS_CONTROL,
        "{subject} is FAILED: {reason}"
    );
    ctx.failed.send_if_modified(|first| {
        if first.is_some() {
            return false;
        }
        *first = Some((spec.environment.clone(), reason.clone()));
        true
    });
    publish(
        state_tx,
        &ctx.changes,
        Supervision::Failed {
            reason: reason.clone(),
        },
    );
    if ctx.main_cancel.cancel_for_daemon_failure() {
        session_log!(
            info,
            session_id,
            LogContent::PROCESS_CONTROL,
            "Canceling the running action: {subject} is FAILED"
        );
    }
}

/// The health-check driver's inputs for one instance: its own runner,
/// action slot and cross-user helper.
fn prepare_check(
    spec: &DaemonSpec,
    ctx: &SupervisorContext,
    check: &ResolvedDaemonAction,
    redacted_values: &crate::action_filter::LiveRedactions,
) -> Result<CheckDriverInputs, SessionError> {
    let parent_token = match &ctx.parent_token {
        Some(p) => p.child_token(),
        None => CancellationToken::new(),
    };
    let (_placeholder_tx, placeholder_rx) = watch::channel(None);
    let (mut runner, slot, handle_route) = ctx
        .runners
        .make(parent_token.child_token(), placeholder_rx)?;
    runner.action_tag = Some(daemon_action_tag(&spec.environment, check.name));
    runner.write_cancel_info = false;
    runner.debug_collect_stdout = false;
    runner.pid_slot = Some(ctx.check_pid.clone());
    runner.daemon_process = true;
    Ok(CheckDriverInputs {
        session_id: ctx.session_id.clone(),
        subject: spec.subject(),
        session_tag: ctx.session_tag.clone(),
        runner,
        action_name: check.name,
        action: check.action.clone(),
        symtab: check.symtab.clone(),
        library: check.library.clone(),
        env_vars: spec.env_vars.clone(),
        slot,
        handle_route,
        parent_token,
        redaction_sink: Some(redacted_values.clone()),
    })
}

/// An instance that could not be started, because its runner (its
/// cross-user helper) could not be made: a failure of the daemon.
fn launch_failure(
    subject: &str,
    session_id: &str,
    action_name: &str,
    e: &SessionError,
) -> InstanceEnd {
    session_log!(
        error,
        session_id,
        LogContent::EXCEPTION_INFO,
        "{subject} {action_name} could not be started: {e}"
    );
    InstanceEnd::Failed {
        reason: format!("{action_name} could not be started: {e}"),
        exited_before_ready: false,
        was_ready: false,
        drain: None,
    }
}

/// The reason a failed instance failed, for the log and for
/// [`DaemonState::Failed`].
fn describe_failure(
    action_name: &str,
    health: &ServiceHealth,
    exit: Option<&ServiceRunExit>,
    plan: &HealthPlan,
) -> String {
    match health {
        ServiceHealth::Unhealthy(u) => format!("it became UNHEALTHY: {u}"),
        ServiceHealth::Failed { message } => {
            format!("{action_name} reported openjd_fail: {message}")
        }
        // A daemon's own driver is never given a daemon failure to watch.
        ServiceHealth::DaemonFailed {
            environment,
            reason,
        } => format!("the daemon of Environment '{environment}' is FAILED: {reason}"),
        ServiceHealth::TimedOut => format!(
            "it was not READY within readinessTimeoutSeconds ({}s)",
            plan.readiness_timeout.as_secs()
        ),
        ServiceHealth::Pending | ServiceHealth::Ready { .. } | ServiceHealth::ExitedBeforeReady => {
            let when = if matches!(health, ServiceHealth::ExitedBeforeReady) {
                " before it was READY"
            } else {
                ""
            };
            match exit {
                Some(e) if e.state == ActionState::Timeout => {
                    format!("{action_name} exceeded its timeout")
                }
                Some(e) if e.exit_code.is_none() && e.fail_message.is_some() => format!(
                    "{action_name} failed to run: {}",
                    e.fail_message.as_deref().unwrap_or_default()
                ),
                Some(e) => format!(
                    "{action_name} exited{when} ({})",
                    format_exit_code(e.exit_code)
                ),
                None => format!("{action_name} ended without reporting an exit"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_session::ProbePlan;
    use std::time::Duration;

    fn plan() -> HealthPlan {
        HealthPlan {
            probe: ProbePlan::Stdout,
            readiness_timeout: Duration::from_secs(7),
            health_interval: None,
            failure_threshold: 3,
        }
    }

    fn exit(state: ActionState, code: Option<i32>, fail: Option<&str>) -> ServiceRunExit {
        ServiceRunExit {
            state,
            exit_code: code,
            canceled: false,
            unhealthy: None,
            reported_failure: None,
            fail_message: fail.map(str::to_string),
            stdout: String::new(),
        }
    }

    #[test]
    fn failure_reasons_name_what_happened() {
        let p = plan();
        assert_eq!(
            describe_failure(
                "onDaemonRun",
                &ServiceHealth::ExitedBeforeReady,
                Some(&exit(ActionState::Failed, Some(3), None)),
                &p
            ),
            "onDaemonRun exited before it was READY (exit code: 3)"
        );
        assert_eq!(
            describe_failure(
                "onDaemonRun",
                &ServiceHealth::Ready {
                    message: None,
                    failed_probes: 0
                },
                Some(&exit(ActionState::Success, Some(0), None)),
                &p
            ),
            "onDaemonRun exited (exit code: 0)"
        );
        assert_eq!(
            describe_failure(
                "onWrapDaemonRun",
                &ServiceHealth::Pending,
                Some(&exit(ActionState::Timeout, None, None)),
                &p
            ),
            "onWrapDaemonRun exceeded its timeout"
        );
        assert_eq!(
            describe_failure(
                "onDaemonRun",
                &ServiceHealth::ExitedBeforeReady,
                Some(&exit(ActionState::Failed, None, Some("no such file"))),
                &p
            ),
            "onDaemonRun failed to run: no such file"
        );
        assert_eq!(
            describe_failure("onDaemonRun", &ServiceHealth::TimedOut, None, &p),
            "it was not READY within readinessTimeoutSeconds (7s)"
        );
        assert_eq!(
            describe_failure(
                "onDaemonRun",
                &ServiceHealth::Failed {
                    message: "bad config".into()
                },
                None,
                &p
            ),
            "onDaemonRun reported openjd_fail: bad config"
        );
        assert_eq!(
            describe_failure(
                "onDaemonRun",
                &ServiceHealth::Unhealthy(crate::service_session::ServiceUnhealthy {
                    failed_probes: 3,
                    failure_threshold: 3,
                    last_failure: "x".into(),
                }),
                None,
                &p
            ),
            "it became UNHEALTHY: 3 consecutive health probes failed (failureThreshold: 3); \
             last probe: x"
        );
        assert_eq!(
            describe_failure("onDaemonRun", &ServiceHealth::Pending, None, &p),
            "onDaemonRun ended without reporting an exit"
        );
        // A fail message with an exit code is an ordinary exit; one with
        // neither is an exit with no code.
        assert_eq!(
            describe_failure(
                "onDaemonRun",
                &ServiceHealth::Pending,
                Some(&exit(ActionState::Failed, Some(1), Some("boom"))),
                &p
            ),
            "onDaemonRun exited (exit code: 1)"
        );
        assert_eq!(
            describe_failure(
                "onDaemonRun",
                &ServiceHealth::Pending,
                Some(&exit(ActionState::Failed, None, None)),
                &p
            ),
            "onDaemonRun exited (exit code: N/A)"
        );
    }

    #[test]
    fn states_hold_the_session_until_ready() {
        assert!(Supervision::Unready.holds_the_session());
        assert!(Supervision::Reenter {
            restarts_used: 1,
            reason: String::new()
        }
        .holds_the_session());
        assert!(!Supervision::Ready.holds_the_session());
        assert!(!Supervision::Stopping.holds_the_session());
        assert!(!Supervision::Failed {
            reason: String::new()
        }
        .holds_the_session());
        assert_eq!(
            Supervision::Reenter {
                restarts_used: 1,
                reason: String::new()
            }
            .public(),
            DaemonState::Unready
        );
        assert_eq!(
            Supervision::Failed { reason: "r".into() }.public(),
            DaemonState::Failed { reason: "r".into() }
        );
        assert_eq!(Supervision::Stopping.public(), DaemonState::Stopping);
        assert_eq!(Supervision::Ready.public(), DaemonState::Ready);
        assert_eq!(
            DaemonState::Failed { reason: "r".into() }.to_string(),
            "FAILED"
        );
        assert_eq!(DaemonState::Stopping.to_string(), "STOPPING");
    }

    #[test]
    fn subjects_and_tags() {
        assert_eq!(daemon_subject("Cache"), "Environment 'Cache' daemon");
        assert_eq!(
            daemon_action_tag("Cache", "onDaemonRun"),
            "Cache onDaemonRun"
        );
    }
}
