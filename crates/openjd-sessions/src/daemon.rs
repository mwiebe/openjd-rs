// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Environment daemons — RFC 0014, the `ENV_DAEMON` extension (Template
//! Schemas §4.6, How Jobs Are Run "Daemons").
//!
//! An Environment whose script defines `onDaemonRun` runs a daemon in each
//! Session that enters it. The [`Session`](crate::Session) resolves the
//! daemon when it enters the Environment ([`DaemonSpec`]) and hands it to
//! its owner, a tokio task of its own ([`spawn_supervisor`]). The owner
//! launches `onDaemonRun` (or the wrapping Environment's `onWrapDaemonRun`)
//! through a reader task that runs and reaps the process, probes it with
//! the Environment's `healthCheck`, relaunches it in place after a failure
//! while restarts remain, and publishes a [`DaemonSnapshot`] after each
//! step. Before every event it asks the kernel whether the instance's
//! process has exited, and every decision is made by one state machine,
//! [`Core`]. The Session, a later daemon's owner, a Service Session and
//! `openjd run` read a daemon's state only through [`effective`], which
//! runs the same machine on the snapshot with the reader's own kernel
//! check. The pieces that need the Session itself — the re-entry, which
//! runs `onExit` and `onEnter`, and the exit, which runs `onExit` once the
//! daemon has stopped — stay in `session.rs`.
//!
//! See `specs/sessions/daemons.md`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use openjd_expr::function_library::FunctionLibrary;
use openjd_model::job::Action;
use openjd_model::symbol_table::SymbolTable;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::action::ActionMessage;
use crate::error::SessionError;
use crate::logging::{LogContent, LogTag};
use crate::service_session::{
    drive_health_check, start_probe, Applied, CheckDriverInputs, CheckDriverOutput, HealthPhase,
    HealthPlan, HealthTracker, ProbeFuture, ProbePlan, ProbeRequest, ProbeResult, ServiceHealth,
    SERVICE_DEFAULT_NOTIFY_PERIOD,
};
use crate::session::{ActionStatusFields, DetachedRunnerFactory, SessionCancelHandle};
use crate::session_tagged_log;
use crate::subprocess::{recorded_exit, terminate_recorded, PidSlot};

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

/// How a wait for the daemons of a Session's entered Environments ended
/// (Template Schemas §4.6 items 2 and 4), as
/// [`Session::wait_for_daemon_gate`](crate::Session::wait_for_daemon_gate)
/// returns it. A FAILED daemon, which refuses the call before any action
/// runs, is an `Err(SessionError::EnvironmentDaemonFailed)` instead.
#[derive(Debug)]
pub enum DaemonWait {
    /// No daemon holds back the next `enter_environment` or `run_task`:
    /// each is READY, or its exit has begun.
    Clear,
    /// The wait was canceled, through the Session's cancel slot, a
    /// [`SessionCancelHandle`], or the Session-wide cancel token. The next
    /// `enter_environment` or `run_task` ends as one canceled in its own
    /// wait.
    Canceled,
    /// The daemon gate was stopped
    /// ([`SessionCancelHandle::stop_daemon_gate`]), before this wait or
    /// during it. Every later wait ends so too.
    Stopped,
    /// A re-entry (§4.6 item 4) that the wait ran failed: its `onExit` or
    /// its `onEnter` ended other than `Success`, or could not start. The
    /// Session is then ending-only, with the action's status, exit code
    /// included, in [`Session::action_status`](crate::Session::action_status).
    ReentryFailed {
        /// The action's error, as from `exit_environment` or
        /// `enter_environment`.
        error: SessionError,
        /// Whether a cancel or the stop ended the action, rather than the
        /// action itself: a cancel or stop through a `SessionCancelHandle`
        /// reached it, the Session-wide cancel token was canceled, or the
        /// re-entry's `onEnter` was canceled or stopped in its own wait. A
        /// daemon's FAILED that canceled an `onEnter` is not such a cancel
        /// (§4.6 item 5): the action failed with the Session.
        canceled: bool,
    },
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

/// A daemon's state as its owner publishes it ([`Core::state`]), and as a
/// reader acts on it ([`effective`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Supervision {
    /// Not READY, and the owner is on it: waiting to launch or relaunch
    /// the daemon, or waiting for an instance to become READY.
    Unready,
    /// The current instance is READY.
    Ready,
    /// The daemon failed before it was READY since the Session entered its
    /// Environment, `onDaemonRun` exited, the Environment declares ports,
    /// and a restart remains: the Session exits and enters the Environment
    /// again with new port numbers (Template Schemas §4.6 item 4). The
    /// owner ends once the old instance's reader, check and drain have.
    Reenter {
        /// Restarts used so far, this one included.
        restarts_used: u64,
        /// Why the instance failed.
        reason: String,
    },
    /// No restarts left (§4.6 item 5). Never replaced.
    Failed {
        /// Why the last instance failed, and how many restarts it used.
        reason: String,
    },
    /// The Session has begun to exit the Environment (§4.6 item 6). The
    /// owner runs until the instance has exited, then ends.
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

/// Where a daemon's owner stands (see [`Core`]). Published through
/// [`DaemonSnapshot`]; its public form is [`Supervision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// No instance: waiting for the daemons of earlier Environments
    /// (Template Schemas §4.6 item 2), before every launch and relaunch.
    Pending,
    /// The instance's reader has been spawned; its process is not yet known
    /// to run.
    Launching,
    /// The instance runs and is not READY.
    Probing,
    /// The instance runs and is READY.
    Ready,
    /// A failure was decided while the instance runs, with a restart left:
    /// the owner has canceled it and waits for its exit.
    Failing,
    /// The instance has exited; the owner waits for its reader, health
    /// check and output drain to end (item 8: no interleaved lines).
    Draining,
    /// The pause before a relaunch (item 4).
    Paused,
    /// No restarts left (item 5). Never left; the owner ends once what
    /// still runs has ended.
    Failed,
    /// The Session must enter the Environment again (item 4); the owner
    /// ends once the old instance's reader, check and drain have ended.
    Reenter,
    /// The exit began, or the Session was canceled, before a failure was
    /// counted (item 6); the owner ends once what still runs has ended.
    Stopping,
}

/// What a daemon's owner acts on: an event of the instance, a timer, or a
/// control request. [`Core::step`] takes one per step, after the kernel's
/// answer on the instance's process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    /// Nothing but the kernel check (a timer that only schedules work, an
    /// earlier daemon's change, or a reader's [`effective`] question).
    Nothing,
    /// `Pending`'s launch test passed and the runner was made: launch an
    /// instance. `has_pid` is whether the kernel may be asked of its exit
    /// (the owner always passes `true`: on the cross-user helper path no
    /// process id reaches the slot, so the kernel is never asked, and the
    /// reader's end is the exit); `has_check` whether a `COMMAND` check
    /// driver runs beside it.
    Launch { has_pid: bool, has_check: bool },
    /// `Pending`'s launch test passed, but the runner or the check could not
    /// be made: a failure with no instance (never a re-entry).
    LaunchFailed(String),
    /// `Pending`'s launch test found an earlier daemon FAILED: nothing more
    /// launches (item 2).
    EarlierFailed,
    /// The reader has started the process.
    Spawned,
    /// A probe succeeded, or a ready line with a `STDOUT` check, while not
    /// READY.
    BecameReady,
    /// A ready line with a `STDOUT` check, or a probe success, that does
    /// not make the daemon READY because its instance has failed or exited
    /// (read while it is canceled, or with its exit). It still counts as the
    /// daemon's having been READY for item 4's re-entry test.
    ReadySignal,
    /// The health check reached UNHEALTHY after READY; the text says why.
    Unhealthy(String),
    /// An `openjd_fail` line, with its message.
    FailLine(String),
    /// `readinessTimeoutSeconds` passed; the text is the failure's reason.
    ReadinessDeadline(String),
    /// `onDaemonRun`'s own `timeout` passed.
    RunTimeout,
    /// The reader ended: the run's exit code, or why it could not run.
    ReaderEnded(ReaderEnd),
    /// The `COMMAND` check driver of the current instance ended.
    CheckEnded,
    /// The drain of the current instance's output ended (or there was none).
    DrainEnded,
    /// The pause before a relaunch ended.
    PauseEnded,
    /// The Session began to exit the Environment (item 6).
    BeginExit,
    /// The Session stops the daemon before the Environment's `onExit`.
    Stop,
    /// A cancel's time limit reached the stop: the owner kills the process
    /// trees when it passes.
    Kill,
    /// The time limit of [`Event::Kill`] passed.
    KillDeadline,
    /// The Session-wide cancel token fired.
    SessionCancel,
}

/// How the reader of an instance ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReaderEnd {
    /// The process's exit code (`None` when ended by a signal).
    pub(crate) exit_code: Option<i32>,
    /// Why the action could not be run, when it could not.
    pub(crate) failed_to_run: Option<String>,
}

/// What a step asks the owner to do once its decision is published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Act {
    /// Spawn the reader of the instance just launched, and arm its
    /// readiness deadline and `timeout`.
    SpawnReader,
    /// Start probing: the first probe of a `TCP_CONNECT` or `COMMAND` check.
    StartProbing,
    /// Stop probing: stop the check driver (an invocation in flight is
    /// canceled with its own cancelation method) and drop the probe timers.
    /// A probe whose result is already waiting is taken by the step that
    /// follows instead of being dropped.
    StopProbing,
    /// Cancel `onDaemonRun` with its cancelation method.
    CancelInstance,
    /// End the reading past case 2's minimum of the instance's own output at
    /// its exit (`subprocess::ExitRead::end`): `onDaemonRun`'s timeout came
    /// due during the read.
    EndExitRead,
    /// Record the Session's first daemon failure and cancel the running
    /// Task or `onEnter` (item 5), with this reason.
    DeclareFailed(String),
    /// Log the relaunch in place that follows, with its reason.
    LogRelaunch(String),
    /// Log the re-entry that follows, with its reason.
    LogReenter(String),
    /// Start the pause before a relaunch.
    StartPause,
    /// Arm the kill deadline of the latest [`Event::Kill`].
    ArmKillDeadline,
    /// Kill the process trees of the instance and of its check now.
    Terminate,
    /// The owner's work is done: end its task.
    Finished,
}

/// The decisions of one daemon's owner, without processes, tasks or
/// timers: the phase table and rules of `specs/sessions/daemons.md`
/// "The owner". [`DaemonOwner`] feeds it the events it sees and does
/// what it returns; [`effective`] runs a copy of it for a reader. Every
/// decision on a daemon is made here, so the owner and every reader decide
/// alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Core {
    pub(crate) phase: Phase,
    /// The name of the action that runs (`onDaemonRun` or
    /// `onWrapDaemonRun`), for reasons.
    pub(crate) action_name: &'static str,
    pub(crate) max_restarts: u64,
    /// The Environment declares `ports` (a failure before READY may be a
    /// re-entry, item 4).
    pub(crate) declares_ports: bool,
    pub(crate) restarts_used: u64,
    /// Instances launched since the owner began.
    pub(crate) launches: u64,
    /// READY since the Session entered the Environment.
    pub(crate) ready_since_entry: bool,
    /// The current instance has been READY.
    pub(crate) was_ready: bool,
    /// The owner canceled the current instance.
    pub(crate) signaled: bool,
    /// The start of the exit has been acted on.
    pub(crate) exit_began: bool,
    /// `cleanup` or `Drop` killed the daemon ([`DaemonHandle::kill_now`]).
    pub(crate) killed: bool,
    /// The current instance's process id is recorded, so the kernel can be
    /// asked of its exit.
    pub(crate) has_pid: bool,
    /// The current instance may still run: launched, and its exit not yet
    /// taken.
    pub(crate) instance: bool,
    /// The current instance's exit has been taken.
    pub(crate) exit_taken: bool,
    /// That exit was an unasked-for failure (item 3).
    pub(crate) exit_failed: bool,
    /// The current instance's exit code, once known.
    pub(crate) exit_code: Option<Option<i32>>,
    /// The failure decided while the instance ran (rule F), or why it
    /// could not run.
    pub(crate) cause: Option<String>,
    /// The first `openjd_fail` read with an unasked-for exit, which is then
    /// the reason.
    pub(crate) fail_line: Option<String>,
    /// `onDaemonRun`'s own `timeout` came due during the read of the
    /// current instance's own output at its exit (Template Schemas §4.6
    /// item 4): the owner passes `Event::RunTimeout` after the exit is taken
    /// only for such a timeout (`DaemonOwner::run_timeout_applies`). It is
    /// no second failure and decides nothing (lifecycle constraint 10): when
    /// the exit was an unasked-for failure it is the reason unless an
    /// `openjd_fail` gives one, and the re-entry is decided as for any exit.
    pub(crate) timed_out_at_exit: bool,
    pub(crate) reader_ended: bool,
    pub(crate) check_ended: bool,
    pub(crate) drain_ended: bool,
    /// The reason published with `Failed`, with the restarts used.
    pub(crate) failed_reason: Option<String>,
    /// The reason published with `Reenter`.
    pub(crate) reenter_reason: Option<String>,
    /// An exit before READY that may be a re-entry, decided once the lines
    /// read with the exit have been taken (a ready line among them makes it
    /// a relaunch in place, item 4).
    pub(crate) reenter_pending: Option<String>,
    /// The owner's task has nothing left to wait for.
    pub(crate) finished: bool,
}

impl Core {
    /// A daemon before its first launch, with `restarts_used` restarts
    /// already used by re-entries of the same entry of its Environment.
    pub(crate) fn new(
        action_name: &'static str,
        max_restarts: u64,
        declares_ports: bool,
        restarts_used: u64,
    ) -> Self {
        Self {
            phase: Phase::Pending,
            action_name,
            max_restarts,
            declares_ports,
            restarts_used,
            launches: 0,
            ready_since_entry: false,
            was_ready: false,
            signaled: false,
            exit_began: false,
            killed: false,
            has_pid: false,
            instance: false,
            exit_taken: false,
            exit_failed: false,
            exit_code: None,
            cause: None,
            fail_line: None,
            timed_out_at_exit: false,
            reader_ended: true,
            check_ended: true,
            drain_ended: true,
            failed_reason: None,
            reenter_reason: None,
            reenter_pending: None,
            finished: false,
        }
    }

    /// The published form of the phase.
    pub(crate) fn state(&self) -> Supervision {
        match self.phase {
            Phase::Ready => Supervision::Ready,
            Phase::Failed => Supervision::Failed {
                reason: self.failed_reason.clone().unwrap_or_default(),
            },
            Phase::Reenter => Supervision::Reenter {
                restarts_used: self.restarts_used,
                reason: self.reenter_reason.clone().unwrap_or_default(),
            },
            Phase::Stopping => Supervision::Stopping,
            Phase::Pending
            | Phase::Launching
            | Phase::Probing
            | Phase::Failing
            | Phase::Draining
            | Phase::Paused => Supervision::Unready,
        }
    }

    /// One step: first the kernel's answer on the current instance's process
    /// (`exit`: `Some(code)` once it has exited), then `event`, then the
    /// waiting conditions. Returns what the owner must do, in order.
    pub(crate) fn step(&mut self, event: Event, exit: Option<Option<i32>>) -> Vec<Act> {
        let mut acts = Vec::new();
        if let (Some(code), true) = (exit, self.has_pid) {
            self.take_exit(code, &mut acts);
        }
        if self.killed && !matches!(self.phase, Phase::Failed | Phase::Stopping) {
            // `kill_now` also asks for the stop: take it before anything
            // else, so nothing after the kill is a failure.
            self.apply(Event::Stop, &mut acts);
        }
        self.apply(event, &mut acts);
        self.settle(&mut acts);
        acts
    }

    /// Whether the current instance's reader, check and drain have all
    /// ended (true when no instance was launched).
    fn all_ended(&self) -> bool {
        self.reader_ended && self.check_ended && self.drain_ended
    }

    /// The reason of an exit taken now: the cause decided before it, else the
    /// first `openjd_fail` read with it, else `onDaemonRun`'s timeout when it
    /// came due during the read at the exit, else the exit itself.
    fn exit_reason(&self) -> String {
        if let Some(cause) = self.cause.as_ref().or(self.fail_line.as_ref()) {
            return cause.clone();
        }
        let code = self.exit_code.flatten();
        if self.timed_out_at_exit && self.exit_failed {
            return format!(
                "{} exceeded its timeout while its output was read after it exited ({})",
                self.action_name,
                crate::service_session::format_exit_code(code)
            );
        }
        let when = if self.was_ready {
            ""
        } else {
            " before it was READY"
        };
        format!(
            "{} exited{when} ({})",
            self.action_name,
            crate::service_session::format_exit_code(code)
        )
    }

    /// Exit rule E: the kernel says the current instance has exited.
    fn take_exit(&mut self, code: Option<i32>, acts: &mut Vec<Act>) {
        if !self.instance || self.exit_taken {
            return;
        }
        self.exit_taken = true;
        self.instance = false;
        self.exit_code = Some(code);
        acts.push(Act::StopProbing);
        match self.phase {
            Phase::Failing => {
                // The end of the failure already decided, not a second one.
                self.phase = Phase::Draining;
                acts.push(Act::LogRelaunch(self.exit_reason()));
            }
            Phase::Launching | Phase::Probing | Phase::Ready => {
                if self.killed {
                    self.phase = Phase::Stopping;
                    return;
                }
                self.exit_failed = true;
                let reason = self.exit_reason();
                // A process that could not be started had no port to
                // conflict on: never a re-entry (item 4).
                let may_reenter = self.cause.is_none();
                self.fail_or_restart(reason, true, may_reenter, acts);
            }
            // Pending and Paused have no instance; Failed, Reenter and
            // Stopping take no failure from it (item 6).
            _ => {}
        }
    }

    /// Count a failure with `reason`: FAILED with no restarts left, else a
    /// restart. `exited` is whether the instance has already exited (exit
    /// rule E, or a launch that started nothing), else it is canceled and
    /// its exit awaited (`Failing`, rule F). `may_reenter` is whether an
    /// exit before READY may make it a re-entry (item 4): not for a launch
    /// whose runner could not be made, which started no process.
    fn fail_or_restart(
        &mut self,
        reason: String,
        exited: bool,
        may_reenter: bool,
        acts: &mut Vec<Act>,
    ) {
        if self.restarts_used >= self.max_restarts {
            let full = format!(
                "{reason}; {} of {} restart(s) used (restartPolicy.maxRestarts)",
                self.restarts_used, self.max_restarts
            );
            self.failed_reason = Some(full.clone());
            self.phase = Phase::Failed;
            acts.push(Act::DeclareFailed(full));
            return;
        }
        self.restarts_used += 1;
        if !exited {
            self.phase = Phase::Failing;
        } else if may_reenter && self.declares_ports && !self.was_ready && !self.ready_since_entry {
            // A re-entry, unless a ready line read with the exit shows the
            // instance was READY: decided once the reader has ended.
            self.reenter_pending = Some(reason);
            self.phase = Phase::Draining;
        } else {
            self.phase = Phase::Draining;
            acts.push(Act::LogRelaunch(reason));
        }
    }

    /// Failure rule F: a failure decided while the instance runs.
    fn fail_running(&mut self, cause: String, acts: &mut Vec<Act>) {
        self.cause = Some(cause.clone());
        self.cancel_instance(acts);
        self.fail_or_restart(cause, false, false, acts);
    }

    /// Cancel the current instance, if it runs and the owner has not.
    fn cancel_instance(&mut self, acts: &mut Vec<Act>) {
        if self.instance && !self.signaled {
            self.signaled = true;
            acts.push(Act::CancelInstance);
        }
        acts.push(Act::StopProbing);
    }

    fn apply(&mut self, event: Event, acts: &mut Vec<Act>) {
        use Phase as P;
        let running = matches!(self.phase, P::Launching | P::Probing | P::Ready);
        match event {
            Event::Nothing => {}
            Event::Launch { has_pid, has_check } => {
                if self.phase != P::Pending {
                    return;
                }
                self.launches += 1;
                self.phase = P::Launching;
                self.has_pid = has_pid;
                self.instance = true;
                self.was_ready = false;
                self.signaled = false;
                self.exit_taken = false;
                self.exit_failed = false;
                self.exit_code = None;
                self.cause = None;
                self.fail_line = None;
                self.timed_out_at_exit = false;
                self.reenter_pending = None;
                self.reader_ended = false;
                self.check_ended = !has_check;
                self.drain_ended = false;
                acts.push(Act::SpawnReader);
            }
            Event::LaunchFailed(reason) => {
                if self.phase != P::Pending {
                    return;
                }
                self.launches += 1;
                self.instance = false;
                self.was_ready = false;
                self.exit_taken = false;
                self.exit_failed = false;
                self.cause = Some(reason.clone());
                self.fail_line = None;
                self.timed_out_at_exit = false;
                self.reader_ended = true;
                self.check_ended = true;
                self.drain_ended = true;
                self.fail_or_restart(reason, true, false, acts);
            }
            Event::EarlierFailed => {
                if self.phase == P::Pending {
                    self.phase = P::Stopping;
                }
            }
            Event::Spawned => {
                if self.phase == P::Launching {
                    self.phase = P::Probing;
                    acts.push(Act::StartProbing);
                }
            }
            Event::BecameReady => {
                if self.phase == P::Probing {
                    self.phase = P::Ready;
                    self.was_ready = true;
                    self.ready_since_entry = true;
                }
            }
            Event::ReadySignal => {
                // Item 4: any ready line the runtime reads from an instance,
                // and any probe success, counts as the daemon's having been
                // READY since entry, whatever the instance's phase when it is
                // read, so the re-entry test does not depend on when the
                // runtime read it. Read with the exit, it is also this
                // instance's (for the reason's "before it was READY").
                if self.launches > 0 {
                    self.ready_since_entry = true;
                    if self.phase == P::Draining {
                        self.was_ready = true;
                    }
                }
            }
            Event::Unhealthy(why) => {
                if self.phase == P::Ready {
                    self.fail_running(format!("it became UNHEALTHY: {why}"), acts);
                }
            }
            Event::FailLine(message) => {
                let reason = format!("{} reported openjd_fail: {message}", self.action_name);
                if matches!(self.phase, P::Probing | P::Ready) && self.instance {
                    self.fail_running(reason, acts);
                } else if self.exit_failed && self.cause.is_none() && self.fail_line.is_none() {
                    // Read with an unasked-for exit: written before it, so
                    // it is the reason (rule 5).
                    self.fail_line = Some(reason);
                    self.refresh_reason();
                }
            }
            Event::ReadinessDeadline(reason) => {
                if matches!(self.phase, P::Launching | P::Probing) {
                    self.fail_running(reason, acts);
                }
            }
            Event::RunTimeout => {
                if running {
                    self.fail_running(format!("{} exceeded its timeout", self.action_name), acts);
                } else if self.exit_taken && !self.reader_ended {
                    // Item 4, as lifecycle constraint 10 has it for `onRun`:
                    // the timeout stays in force while the instance's own
                    // output is read at its exit, and one that comes due then
                    // ends the reading past case 2's minimum. It is no second
                    // failure and changes no decision; when the exit was the
                    // failure, it is the reason unless an `openjd_fail` gives
                    // one.
                    if !self.timed_out_at_exit {
                        self.timed_out_at_exit = true;
                        acts.push(Act::EndExitRead);
                        self.refresh_reason();
                    }
                } else if self.phase == P::Stopping {
                    // No failure once the exit began (item 6).
                    self.cancel_instance(acts);
                }
            }
            Event::ReaderEnded(end) => {
                self.reader_ended = true;
                if let Some(why) = &end.failed_to_run {
                    if self.cause.is_none() {
                        self.cause = Some(format!("{} failed to run: {why}", self.action_name));
                    }
                }
                if self.instance {
                    // The reader's end is the exit, if the kernel check has
                    // not taken it already: the only sign of it with no pid
                    // to ask of (the cross-user path) or no process at all.
                    self.take_exit(end.exit_code, acts);
                } else if self.exit_failed && self.exit_code == Some(None) {
                    self.exit_code = Some(end.exit_code);
                    self.refresh_reason();
                }
                self.instance = false;
            }
            Event::CheckEnded => self.check_ended = true,
            Event::DrainEnded => self.drain_ended = true,
            Event::PauseEnded => {
                if self.phase == P::Paused {
                    self.phase = P::Pending;
                }
            }
            Event::BeginExit => {
                self.exit_began = true;
                match self.phase {
                    P::Launching | P::Probing => {
                        // Item 6: an instance that is not READY is canceled.
                        self.cancel_instance(acts);
                        self.phase = P::Stopping;
                    }
                    P::Ready => {
                        // Probing stops; the instance runs on until `Stop`.
                        acts.push(Act::StopProbing);
                        self.phase = P::Stopping;
                    }
                    P::Pending | P::Failing | P::Draining | P::Paused | P::Reenter => {
                        self.phase = P::Stopping;
                    }
                    P::Failed | P::Stopping => {}
                }
            }
            Event::Stop | Event::SessionCancel => {
                self.exit_began = true;
                if self.phase != P::Failed {
                    self.cancel_instance(acts);
                    self.phase = P::Stopping;
                }
            }
            Event::Kill => {
                acts.push(Act::ArmKillDeadline);
                if self.phase == P::Reenter || self.phase == P::Failed {
                    return;
                }
                self.exit_began = true;
                self.cancel_instance(acts);
                self.phase = P::Stopping;
            }
            Event::KillDeadline => acts.push(Act::Terminate),
        }
    }

    /// The reason of a FAILED or re-entered daemon, once a later line or the
    /// reader's end refines it ("State and reason": they are
    /// published apart).
    fn refresh_reason(&mut self) {
        let reason = self.exit_reason();
        // A re-entry is decided only once the reader has ended, with the
        // reason as it is then.
        if self.phase == Phase::Failed {
            self.failed_reason = Some(format!(
                "{reason}; {} of {} restart(s) used (restartPolicy.maxRestarts)",
                self.restarts_used, self.max_restarts
            ));
        }
    }

    /// Move on while the phase's waiting condition holds (rules 1 and 6).
    fn settle(&mut self, acts: &mut Vec<Act>) {
        if self.phase == Phase::Draining && self.all_ended() {
            // Item 4: a re-entry only for an exit without `openjd_fail`
            // (read with the exit or before it) and with no READY.
            match self.reenter_pending.take() {
                Some(_)
                    if !self.was_ready && !self.ready_since_entry && self.fail_line.is_none() =>
                {
                    let reason = self.exit_reason();
                    self.reenter_reason = Some(reason.clone());
                    self.phase = Phase::Reenter;
                    acts.push(Act::LogReenter(reason));
                }
                pending => {
                    if pending.is_some() {
                        acts.push(Act::LogRelaunch(self.exit_reason()));
                    }
                    self.phase = Phase::Paused;
                    acts.push(Act::StartPause);
                }
            }
        }
        // Failed and Stopping wait for the reader and the check, not for
        // the drain of what a child still writes (no instance follows
        // whose lines it could interleave with). Reenter is entered only
        // from Draining once all three have ended, since the re-entered
        // Environment's instance follows.
        let ended = self.reader_ended && self.check_ended;
        if matches!(self.phase, Phase::Failed | Phase::Reenter | Phase::Stopping)
            && !self.instance
            && ended
            && !self.finished
        {
            self.finished = true;
            acts.push(Act::Finished);
        }
    }
}

/// What a daemon's owner publishes after each step.
#[derive(Debug, Clone)]
pub(crate) struct DaemonSnapshot {
    /// Steps that changed something.
    pub(crate) epoch: u64,
    pub(crate) core: Core,
    /// The current instance's process id slot, for a reader's own kernel
    /// check.
    pub(crate) pid: Option<PidSlot>,
}

impl DaemonSnapshot {
    /// The published state.
    pub(crate) fn state(&self) -> Supervision {
        self.core.state()
    }
}

/// The state a reader acts on: the published one, unless the kernel says
/// the current instance has exited (`exit`) or the Session has asked for
/// the start of the exit (`begin_exit`) and the owner has not yet taken
/// it, when it is the state the owner's next step decides. `killed` is the
/// shared flag of [`DaemonHandle::kill_now`]. The owner decides with the
/// same [`Core`], so a reader never sees READY for an instance the kernel
/// says has exited, nor a FAILED the owner will not publish.
pub(crate) fn effective(
    snap: &DaemonSnapshot,
    killed: bool,
    begin_exit: bool,
    exit: Option<Option<i32>>,
) -> Supervision {
    let mut core = snap.core.clone();
    core.killed |= killed;
    let event = if begin_exit && !core.exit_began {
        Event::BeginExit
    } else {
        Event::Nothing
    };
    let _ = core.step(event, exit);
    core.state()
}

/// [`effective`] for a reader of `rx`: the kernel check is made while the
/// snapshot is borrowed, and nothing is held across an `.await`.
pub(crate) fn effective_of(
    rx: &watch::Receiver<DaemonSnapshot>,
    killed: &AtomicBool,
    begin_exit: bool,
) -> Supervision {
    let snap = rx.borrow();
    let exit = snap.pid.as_ref().and_then(recorded_exit);
    effective(&snap, killed.load(Ordering::Acquire), begin_exit, exit)
}

/// The process id slots of a daemon's current instance and of its health
/// check's invocations, which the owner replaces at each launch, and the
/// mark that [`DaemonHandle::kill_now`] left. Swapped and marked under one
/// mutex, so a launch that races `kill_now` records its process into a
/// killed slot, which kills it at once.
#[derive(Debug, Default)]
pub(crate) struct DaemonSlots {
    killed: bool,
    run: PidSlot,
    check: PidSlot,
}

impl DaemonSlots {
    /// New slots for an instance, killed already if `kill_now` has run.
    fn replace(&mut self) -> (PidSlot, PidSlot) {
        let fresh = || {
            let slot = PidSlot::default();
            if self.killed {
                terminate_recorded(&slot);
            }
            slot
        };
        self.run = fresh();
        self.check = fresh();
        (self.run.clone(), self.check.clone())
    }
}

/// The Session's handle on one daemon's owner.
pub(crate) struct DaemonHandle {
    /// The Environment's identifier in the Session.
    pub(crate) identifier: String,
    /// The Environment's name.
    pub(crate) environment: String,
    /// What the owner publishes; read through [`DaemonHandle::supervision`].
    pub(crate) state_rx: watch::Receiver<DaemonSnapshot>,
    /// Fired when the Session begins to exit the Environment.
    exiting: CancellationToken,
    /// Fired to stop the daemon before the Environment's `onExit`.
    stop: CancellationToken,
    /// A cancel's time limit for the stop ([`Event::Kill`]).
    kill_tx: mpsc::UnboundedSender<Duration>,
    pub(crate) join: Option<tokio::task::JoinHandle<()>>,
    /// The `os_env_vars` the Environment was entered with, for a re-entry.
    pub(crate) os_env_vars: Option<HashMap<String, String>>,
    slots: Arc<Mutex<DaemonSlots>>,
    killed: Arc<AtomicBool>,
}

impl DaemonHandle {
    /// The state to act on, through [`effective`].
    pub(crate) fn supervision(&self) -> Supervision {
        effective_of(&self.state_rx, &self.killed, self.exiting.is_cancelled())
    }

    /// The state the owner last published.
    pub(crate) fn published(&self) -> Supervision {
        self.state_rx.borrow().state()
    }

    /// What [`DaemonHandle::supervision`] needs, for a later daemon's owner
    /// that waits for this one (§4.6 item 2).
    pub(crate) fn watcher(&self) -> DaemonWatch {
        DaemonWatch {
            rx: self.state_rx.clone(),
            killed: self.killed.clone(),
            exiting: self.exiting.clone(),
        }
    }

    /// Begin the exit (§4.6 item 6).
    pub(crate) fn begin_exit(&self) {
        self.exiting.cancel();
    }

    /// Stop the daemon: its instance, if one runs, is canceled with its
    /// cancelation method.
    pub(crate) fn stop(&self) {
        self.exiting.cancel();
        self.stop.cancel();
    }

    /// A cancel's time limit for the stop: the process trees are killed
    /// once it passes (at once for zero).
    pub(crate) fn kill_after(&self, limit: Duration) {
        let _ = self.kill_tx.send(limit);
    }

    /// Kill the instance's and the health check's process trees now, without
    /// their cancelation method or the runtime: for a Session cleaned up or
    /// dropped without exiting the Environment. The owner, if it still
    /// runs, reads the mark and stops without counting a failure.
    pub(crate) fn kill_now(&self) {
        let slots = {
            let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            slots.killed = true;
            self.killed.store(true, Ordering::Release);
            (slots.run.clone(), slots.check.clone())
        };
        self.exiting.cancel();
        self.stop.cancel();
        terminate_recorded(&slots.0);
        terminate_recorded(&slots.1);
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        // A Session dropped, or cleaned up, without exiting the Environment:
        // kill the instance and its health check at once, since the runtime
        // that would cancel them with their cancelation method may be gone
        // next. After a normal stop both slots hold no running process.
        self.kill_now();
    }
}

/// A later daemon's view of an earlier one (§4.6 item 2).
#[derive(Clone)]
pub(crate) struct DaemonWatch {
    rx: watch::Receiver<DaemonSnapshot>,
    killed: Arc<AtomicBool>,
    exiting: CancellationToken,
}

impl DaemonWatch {
    fn supervision(&self) -> Supervision {
        effective_of(&self.rx, &self.killed, self.exiting.is_cancelled())
    }
}

/// What the owner needs besides the [`DaemonSpec`].
pub(crate) struct SupervisorContext {
    pub(crate) session_id: String,
    pub(crate) session_tag: Option<String>,
    /// Builds the runner of each instance, and of each instance's health
    /// check, with its own cancel slot and cross-user helper.
    pub(crate) runners: DetachedRunnerFactory,
    /// The Session-wide cancel token, if the caller gave one. The owner
    /// watches it ([`Event::SessionCancel`]); the instance's own tokens are
    /// not its children, so the owner alone cancels the instance.
    pub(crate) parent_token: Option<CancellationToken>,
    /// The daemons of the Environments the Session entered before this one,
    /// in entry order: a launch waits until each is READY (§4.6 item 2).
    pub(crate) earlier: Vec<DaemonWatch>,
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
    /// Restarts used before this owner began, by re-entries of the same
    /// entry of the Environment.
    pub(crate) restarts_used: u64,
    /// When given, canceling it begins the exit of the daemon's
    /// Environment (§4.6 item 6), as [`DaemonHandle::begin_exit`] does:
    /// a Service Session's end decision (item 11). The daemon's own start
    /// of the exit is a child of it.
    pub(crate) exit_on: Option<CancellationToken>,
}

/// Start a daemon's owner. The first launch waits until every earlier
/// daemon is READY.
pub(crate) fn spawn_supervisor(
    identifier: String,
    spec: DaemonSpec,
    ctx: SupervisorContext,
    os_env_vars: Option<HashMap<String, String>>,
) -> DaemonHandle {
    let core = Core::new(
        spec.run.name,
        spec.max_restarts,
        spec.declares_ports,
        ctx.restarts_used,
    );
    let (state_tx, state_rx) = watch::channel(DaemonSnapshot {
        epoch: 0,
        core: core.clone(),
        pid: None,
    });
    let exiting = ctx
        .exit_on
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let stop = CancellationToken::new();
    let (kill_tx, kill_rx) = mpsc::unbounded_channel();
    let slots = Arc::new(Mutex::new(DaemonSlots::default()));
    let killed = Arc::new(AtomicBool::new(false));
    let environment = spec.environment.clone();
    let parent = ctx.parent_token.clone().unwrap_or_default();
    let owner = DaemonOwner::new(
        spec,
        ctx,
        core,
        Controls {
            exiting: exiting.clone(),
            stop: stop.clone(),
            parent,
            kill_rx,
        },
        slots.clone(),
        killed.clone(),
    );
    let join = tokio::spawn(owner.run(state_tx));
    DaemonHandle {
        identifier,
        environment,
        state_rx,
        exiting,
        stop,
        kill_tx,
        join: Some(join),
        os_env_vars,
        slots,
        killed,
    }
}

/// The pause before a daemon is relaunched in place.
const RELAUNCH_DELAY: Duration = Duration::from_millis(250);

/// The control requests an owner watches.
struct Controls {
    exiting: CancellationToken,
    stop: CancellationToken,
    parent: CancellationToken,
    kill_rx: mpsc::UnboundedReceiver<Duration>,
}

/// What an instance's reader task sends its owner, in the order it
/// happened.
enum ReaderEvent {
    /// The process has been started (the run's first poll spawns it).
    Spawned,
    /// An `openjd_*` message of `onDaemonRun`.
    Message(ActionMessage),
    /// The run has returned: the exit, or why it could not run.
    Ended(ReaderEnd),
}

/// A sleep that may be armed.
type Timer = Option<std::pin::Pin<Box<tokio::time::Sleep>>>;

async fn fire(timer: &mut Timer) {
    match timer.as_mut() {
        Some(t) => t.as_mut().await,
        None => std::future::pending().await,
    }
}

/// The one task that owns a daemon (Template Schemas §4.6): it launches each
/// instance, takes every event of it in one loop, asks the kernel whether the
/// instance's process has exited before each event, decides through its
/// [`Core`], publishes a [`DaemonSnapshot`] after each step, and is the only
/// party that cancels the instance while the runtime runs. The instance's
/// reader, a task of its own, reads, filters, logs and forwards the output,
/// and reaps the process; it decides nothing.
struct DaemonOwner {
    spec: DaemonSpec,
    ctx: SupervisorContext,
    core: Core,
    ctl: Controls,
    begin_seen: bool,
    stop_seen: bool,
    parent_seen: bool,
    slots: Arc<Mutex<DaemonSlots>>,
    killed: Arc<AtomicBool>,
    epoch: u64,
    subject: String,
    run_tag: String,
    // The current instance.
    run_pid: Option<PidSlot>,
    events: Option<mpsc::Receiver<ReaderEvent>>,
    /// A reader event taken while collecting a batch of messages, which the
    /// next wait returns first.
    held_event: Option<ReaderEvent>,
    cancel: Option<SessionCancelHandle>,
    /// The current instance's read at its exit (`SubprocessConfig::exit_read`).
    exit_read: Arc<crate::subprocess::ExitRead>,
    /// When the owner learned of the current instance's exit: the step whose
    /// kernel check, or whose reader's end, took it.
    exit_learned_at: Option<tokio::time::Instant>,
    check_stop: CancellationToken,
    check_join: Option<tokio::task::JoinHandle<CheckDriverOutput>>,
    request_tx: Option<mpsc::UnboundedSender<ProbeRequest>>,
    drain_slot: crate::subprocess::DrainSlot,
    drain: Option<tokio::task::JoinHandle<()>>,
    probe: Option<ProbeFuture>,
    next_probe: Timer,
    heartbeat: Timer,
    deadline: Timer,
    run_timeout: Timer,
    pause: Timer,
    kill_at: Timer,
    kill_deadline: Option<tokio::time::Instant>,
    /// A launch prepared before the step that decides it (rule 1): the
    /// reader's inputs, or why they could not be made.
    prepared: Option<Result<Prepared, String>>,
    health: HealthPhase,
    health_tx: watch::Sender<ServiceHealth>,
    status: Arc<Mutex<ActionStatusFields>>,
    earlier_closed: Vec<bool>,
    waiting_logged: bool,
    /// The reader ended with no drain: the drain's end is the next event.
    drain_ended_due: bool,
    /// Reader events taken in a row (see [`READER_STREAK`]).
    reader_streak: u32,
    /// The result of a probe that had completed when probing stopped,
    /// taken by the next step (see [`Act::StopProbing`]).
    stopped_probe: Option<ProbeResult>,
}

/// A probe of the owner's: `start_probe`'s, with a `TCP_CONNECT` probe run
/// on a task of its own, which the returned future aborts when it is
/// dropped. A `COMMAND` probe's work already runs on the check driver
/// (`start_probe` sends its request at once). So polling any probe the owner
/// holds only reads a result, and starts no work: [`take_ready_probe`] may
/// look at a probe that was never polled, or one with targets left, when
/// probing stops, without connecting to the daemon after that.
fn owner_probe(
    plan: &HealthPlan,
    ready: bool,
    request_tx: Option<&mpsc::UnboundedSender<ProbeRequest>>,
) -> ProbeFuture {
    #[cfg(test)]
    LAST_OWNER_PROBE_READY.set(Some(ready));
    let probe = start_probe(plan, ready, request_tx);
    if !matches!(plan.probe, ProbePlan::TcpConnect { .. }) {
        return probe;
    }
    let task = AbortOnDrop(tokio::spawn(probe));
    Box::pin(async move {
        let mut task = task;
        (&mut task.0).await.unwrap_or_else(|e| {
            ProbeResult::Failed(format!("the probe task ended without a result: {e}"))
        })
    })
}

#[cfg(test)]
thread_local! {
    /// The phase (`ready`) the last [`owner_probe`] on this thread was
    /// started with, for the tests.
    static LAST_OWNER_PROBE_READY: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// A task that is aborted when its handle is dropped.
struct AbortOnDrop(tokio::task::JoinHandle<ProbeResult>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The probe's result if it is ready now, taking the probe; `None`, and the
/// probe left in place, if it is still running. The probe is polled outside
/// the owner task's cooperative budget: a `COMMAND` probe's `oneshot` and a
/// `TCP_CONNECT` probe's connect return `Pending` once the budget is spent,
/// even when they have completed, and the owner may have spent it on a run
/// of reader events in the same poll (as `next_raw` polls the probe inside
/// `unconstrained` too). Used where the owner looks at a probe outside
/// `next_raw`: before a readiness or heartbeat deadline, and when it stops
/// probing ([`Act::StopProbing`]).
fn take_ready_probe(probe: &mut Option<ProbeFuture>) -> Option<ProbeResult> {
    let outcome = tokio::task::unconstrained(probe.as_mut()?).now_or_never()?;
    *probe = None;
    Some(outcome)
}

/// An instance made before the step that launches it.
struct Prepared {
    runner: crate::runner::ScriptRunnerBase,
    cancel: SessionCancelHandle,
    exit_read: Arc<crate::subprocess::ExitRead>,
    run_pid: PidSlot,
    check: Option<CheckDriverInputs>,
    timeout: Option<Duration>,
    drain_slot: crate::subprocess::DrainSlot,
}

impl DaemonOwner {
    fn new(
        spec: DaemonSpec,
        ctx: SupervisorContext,
        core: Core,
        ctl: Controls,
        slots: Arc<Mutex<DaemonSlots>>,
        killed: Arc<AtomicBool>,
    ) -> Self {
        let subject = spec.subject();
        let run_tag = daemon_action_tag(&spec.environment, spec.run.name);
        let earlier_closed = vec![false; ctx.earlier.len()];
        Self {
            spec,
            ctx,
            core,
            ctl,
            begin_seen: false,
            stop_seen: false,
            parent_seen: false,
            slots,
            killed,
            epoch: 0,
            subject,
            run_tag,
            run_pid: None,
            events: None,
            cancel: None,
            exit_read: Arc::default(),
            exit_learned_at: None,
            check_stop: CancellationToken::new(),
            check_join: None,
            request_tx: None,
            drain_slot: crate::subprocess::DrainSlot::default(),
            drain: None,
            probe: None,
            next_probe: None,
            heartbeat: None,
            deadline: None,
            run_timeout: None,
            pause: None,
            kill_at: None,
            kill_deadline: None,
            prepared: None,
            health: HealthPhase::Pending,
            health_tx: watch::channel(ServiceHealth::Pending).0,
            status: Arc::new(Mutex::new(ActionStatusFields::new())),
            earlier_closed,
            waiting_logged: false,
            drain_ended_due: false,
            reader_streak: 0,
            held_event: None,
            stopped_probe: None,
        }
    }

    /// Whether a probe started now is a health probe: once the health check
    /// has made the instance READY, whatever the count of failed probes
    /// below `failureThreshold`, and not before. It picks a `TCP_CONNECT`
    /// probe's bound, the daemon's `healthIntervalSeconds` or
    /// `readinessIntervalSeconds` (Template Schemas §9.4 item 1), as
    /// `tracker.is_ready()` does for a Service's probe.
    fn probe_ready(&self) -> bool {
        matches!(self.health, HealthPhase::Ready { .. })
    }

    /// Start a probe of the current instance ([`owner_probe`]) in the phase
    /// [`Self::probe_ready`] gives.
    fn start_probe(&self) -> ProbeFuture {
        owner_probe(
            &self.spec.plan,
            self.probe_ready(),
            self.request_tx.as_ref(),
        )
    }

    fn log_tag(&self) -> LogTag<'_> {
        LogTag {
            session: self.ctx.session_tag.as_deref(),
            action: Some(&self.run_tag),
        }
    }

    /// The owner's loop: one event per step, until the core has nothing left
    /// to wait for.
    async fn run(mut self, tx: watch::Sender<DaemonSnapshot>) {
        loop {
            if self.core.finished {
                return;
            }
            if self.core.phase == Phase::Pending {
                if let Some(event) = self.launch_test() {
                    self.step(&tx, Raw::Event(event));
                    continue;
                }
            }
            let raw = self.next_raw().await;
            if matches!(raw, Raw::Deadline | Raw::HeartbeatDue) {
                // A line written, or a probe that succeeded, before the
                // deadline wins over it (§9.4): let the reader and the check
                // driver, woken with the timer, forward what is waiting, and
                // take it first.
                // At most what the reader has forwarded so far, a bounded
                // number of batches; a control request comes first (rule 7).
                tokio::task::yield_now().await;
                for _ in 0..READER_STREAK {
                    let ev = self
                        .held_event
                        .take()
                        .or_else(|| self.events.as_mut().and_then(|rx| rx.try_recv().ok()));
                    let Some(ev) = ev else { break };
                    let raw = self.reader_raw(ev);
                    self.step(&tx, raw);
                }
                if let Some(outcome) = take_ready_probe(&mut self.probe) {
                    self.step(&tx, Raw::Probe(outcome));
                }
                self.take_controls(&tx);
            }
            self.step(&tx, raw);
        }
    }

    /// The first control request that has fired and not yet been taken:
    /// the start of the exit, the stop or the Session-wide cancel.
    fn fired_control(&mut self) -> Option<Raw> {
        if !self.begin_seen && self.ctl.exiting.is_cancelled() {
            self.begin_seen = true;
            return Some(Raw::Event(Event::BeginExit));
        }
        if !self.stop_seen && self.ctl.stop.is_cancelled() {
            self.stop_seen = true;
            return Some(Raw::Event(Event::Stop));
        }
        if !self.parent_seen && self.ctl.parent.is_cancelled() {
            self.parent_seen = true;
            return Some(Raw::Event(Event::SessionCancel));
        }
        None
    }

    /// Step every control request that has fired and not yet been taken.
    fn take_controls(&mut self, tx: &watch::Sender<DaemonSnapshot>) {
        while let Some(raw) = self.fired_control() {
            self.step(tx, raw);
        }
    }

    /// `Pending`'s launch test, read before the step that decides it: the
    /// control tokens and the earlier daemons, through [`effective`]; and,
    /// when it may launch, the runner and the check made before the step decides it (rule 1). `None`
    /// to keep waiting.
    fn launch_test(&mut self) -> Option<Event> {
        if self.ctl.exiting.is_cancelled()
            || self.ctl.stop.is_cancelled()
            || self.ctl.parent.is_cancelled()
        {
            // Taken by the control branch of the next step.
            return None;
        }
        // Each reading marks the earlier daemon's change seen, so the wait in
        // `next_raw` wakes only on a later one.
        let states: Vec<Supervision> = self
            .ctx
            .earlier
            .iter_mut()
            .map(|w| {
                w.rx.borrow_and_update();
                w.supervision()
            })
            .collect();
        if states
            .iter()
            .any(|s| matches!(s, Supervision::Failed { .. }))
        {
            return Some(Event::EarlierFailed);
        }
        let holding = states
            .iter()
            .enumerate()
            .any(|(i, s)| !self.earlier_closed[i] && s.holds_the_session());
        if holding {
            if !self.waiting_logged {
                self.waiting_logged = true;
                session_tagged_log!(
                    info,
                    &self.ctx.session_id,
                    self.log_tag(),
                    LogContent::PROCESS_CONTROL,
                    "{} waits for the daemon of an earlier Environment to be READY",
                    self.subject
                );
            }
            return None;
        }
        let prepared = self.prepare();
        let event = match &prepared {
            Ok(p) => {
                // The new instance's slot, published with `Launching`, so
                // no kernel check reads the old instance's exit as its.
                self.run_pid = Some(p.run_pid.clone());
                Event::Launch {
                    has_pid: true,
                    has_check: p.check.is_some(),
                }
            }
            Err(reason) => Event::LaunchFailed(reason.clone()),
        };
        self.prepared = Some(prepared);
        Some(event)
    }

    /// Make the next instance's runner, cancel slot and check.
    fn prepare(&mut self) -> Result<Prepared, String> {
        let spec = &self.spec;
        let (run_pid, check_pid) = self
            .slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace();
        let token = CancellationToken::new();
        let (cancel_tx, cancel_rx) = watch::channel(None);
        let (mut runner, slot, route) = self
            .ctx
            .runners
            .make(token.clone(), cancel_rx)
            .map_err(|e| self.launch_failure(spec.run.name, &e))?;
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
        // `onDaemonRun`'s own `timeout` is the owner's to enforce
        // ([`Event::RunTimeout`]), so its cancel goes through the owner.
        let timeout = crate::runner::resolve_action_timeout(
            &spec.run.action,
            &spec.run.symtab,
            Some(&spec.run.library),
            &runner.limits,
            None,
        )
        .map_err(|e| self.launch_failure(spec.run.name, &e))?;
        runner.cancel_token = token;
        if runner.helper.is_some() {
            runner.helper_run_gate = Some(run_gate);
        }
        runner.action_tag = Some(self.run_tag.clone());
        // §4.6 item 8: the daemon is told of a cancel only by the signal.
        runner.write_cancel_info = false;
        // A daemon's output is never read back, and runs for as long as the
        // Session: it is not collected, whatever the Session's setting.
        runner.debug_collect_stdout = false;
        runner.pid_slot = Some(run_pid.clone());
        // A daemon may redirect its output and go on running.
        runner.daemon_process = true;
        let drain_slot = crate::subprocess::DrainSlot::default();
        runner.after_exit_drain = Some(drain_slot.clone());
        let exit_read = Arc::new(crate::subprocess::ExitRead::default());
        runner.exit_read = Some(exit_read.clone());
        let (route_writer, route_token) = match route {
            Some((w, t)) => (Some(w), Some(t)),
            None => (None, None),
        };
        let cancel = slot.handle(route_writer, route_token);
        let check = match &spec.check {
            Some(check) => Some(
                prepare_check(spec, &self.ctx, check, check_pid)
                    .map_err(|e| self.launch_failure(check.name, &e))?,
            ),
            None => None,
        };
        Ok(Prepared {
            runner,
            cancel,
            exit_read,
            run_pid,
            check,
            timeout,
            drain_slot,
        })
    }

    /// Log a launch that could not be made, and return its reason.
    fn launch_failure(&self, action_name: &str, e: &SessionError) -> String {
        session_tagged_log!(
            error,
            &self.ctx.session_id,
            self.log_tag(),
            LogContent::EXCEPTION_INFO,
            "{} {action_name} could not be started: {e}",
            self.subject
        );
        format!("{action_name} could not be started: {e}")
    }

    /// Wait for the next event (rule 7): the control branches first, then
    /// the reader's channel, then the probe result and the timers, then the
    /// ends of the check and the drain, and, in `Pending`, a change of an
    /// earlier daemon. The control branches and the timers are polled inside
    /// `unconstrained`, so a flood of messages on the reader's channel cannot
    /// starve them.
    async fn next_raw(&mut self) -> Raw {
        // The control requests first (rule 7), even before an event this
        // owner already holds.
        if let Some(raw) = self.fired_control() {
            return raw;
        }
        if std::mem::take(&mut self.drain_ended_due) {
            return Raw::Event(Event::DrainEnded);
        }
        if let Some(ev) = self.held_event.take() {
            return self.reader_raw(ev);
        }
        let pending = self.core.phase == Phase::Pending;
        let earlier: Vec<(usize, watch::Receiver<DaemonSnapshot>)> = if pending {
            self.ctx
                .earlier
                .iter()
                .enumerate()
                .filter(|(i, _)| !self.earlier_closed[*i])
                .map(|(i, w)| (i, w.rx.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let earlier_changed = async move {
            if earlier.is_empty() {
                return std::future::pending().await;
            }
            let futures: Vec<_> = earlier
                .into_iter()
                .map(|(i, mut rx)| {
                    Box::pin(async move {
                        let r = rx.changed().await;
                        (i, r.is_err())
                    })
                })
                .collect();
            futures_util::future::select_all(futures).await.0
        };
        // After a run of reader events, the timers and the probe are looked
        // at before the next one: a reader that keeps the channel full
        // (a flood of forwarded lines, on another worker) must not keep
        // them waiting, whatever the cooperative budget does.
        let look_around = self.reader_streak >= READER_STREAK;
        let ctl = &mut self.ctl;
        let probe = &mut self.probe;
        let events = &mut self.events;
        let check_join = &mut self.check_join;
        let drain = &mut self.drain;
        let which = tokio::select! {
            biased;
            () = tokio::task::unconstrained(ctl.exiting.cancelled()), if !self.begin_seen => Which::BeginExit,
            () = tokio::task::unconstrained(ctl.stop.cancelled()), if !self.stop_seen => Which::Stop,
            Some(limit) = tokio::task::unconstrained(ctl.kill_rx.recv()) => Which::Kill(limit),
            () = tokio::task::unconstrained(fire(&mut self.kill_at)), if self.kill_at.is_some() => Which::KillDeadline,
            () = tokio::task::unconstrained(ctl.parent.cancelled()), if !self.parent_seen => Which::SessionCancel,
            ev = async { events.as_mut().expect("guarded").recv().await }, if events.is_some() && !look_around => Which::Reader(ev),
            outcome = tokio::task::unconstrained(async { probe.as_mut().expect("guarded").await }), if probe.is_some() => Which::Probe(outcome),
            () = tokio::task::unconstrained(fire(&mut self.next_probe)), if self.next_probe.is_some() => Which::ProbeDue,
            () = tokio::task::unconstrained(fire(&mut self.heartbeat)), if self.heartbeat.is_some() => Which::HeartbeatDue,
            () = tokio::task::unconstrained(fire(&mut self.deadline)), if self.deadline.is_some() => Which::Deadline,
            () = tokio::task::unconstrained(fire(&mut self.run_timeout)), if self.run_timeout.is_some() => Which::RunTimeout,
            () = tokio::task::unconstrained(fire(&mut self.pause)), if self.pause.is_some() => Which::PauseEnded,
            out = async { check_join.as_mut().expect("guarded").await }, if check_join.is_some() => Which::CheckEnded(out),
            _ = async { drain.as_mut().expect("guarded").await }, if drain.is_some() => Which::DrainEnded,
            (i, closed) = earlier_changed => Which::Earlier(i, closed),
            () = std::future::ready(()), if look_around => Which::LookedAround,
        };
        if matches!(which, Which::Reader(_)) {
            self.reader_streak += 1;
        } else {
            self.reader_streak = 0;
        }
        match which {
            Which::BeginExit => {
                self.begin_seen = true;
                Raw::Event(Event::BeginExit)
            }
            Which::Stop => {
                self.stop_seen = true;
                Raw::Event(Event::Stop)
            }
            Which::Kill(limit) => Raw::Kill(limit),
            Which::KillDeadline => {
                self.kill_at = None;
                Raw::Event(Event::KillDeadline)
            }
            Which::SessionCancel => {
                self.parent_seen = true;
                Raw::Event(Event::SessionCancel)
            }
            // The reader always ends with `Ended`; a closed channel without
            // it is a reader that panicked.
            Which::Reader(ev) => self.reader_raw(ev.unwrap_or_else(|| {
                ReaderEvent::Ended(ReaderEnd {
                    exit_code: None,
                    failed_to_run: Some("its reader task ended without a result".into()),
                })
            })),
            Which::Probe(outcome) => {
                self.probe = None;
                Raw::Probe(outcome)
            }
            Which::ProbeDue => {
                self.next_probe = None;
                Raw::ProbeDue
            }
            Which::HeartbeatDue => {
                self.heartbeat = None;
                Raw::HeartbeatDue
            }
            Which::Deadline => {
                self.deadline = None;
                Raw::Deadline
            }
            Which::RunTimeout => match self.run_timeout.take() {
                Some(timer) => Raw::RunTimeout(timer.deadline()),
                None => Raw::Event(Event::Nothing),
            },
            Which::PauseEnded => {
                self.pause = None;
                Raw::Event(Event::PauseEnded)
            }
            Which::CheckEnded(out) => {
                self.check_join = None;
                match out {
                    // The check's filter has registered the values of its
                    // `openjd_redacted_env` lines in the Session's shared
                    // redaction set as it filtered them.
                    Ok(_) => {}
                    Err(e) => session_tagged_log!(
                        error,
                        &self.ctx.session_id,
                        self.log_tag(),
                        LogContent::EXCEPTION_INFO,
                        "{} onDaemonHealthCheck driver task failed: {e}",
                        self.subject
                    ),
                }
                Raw::Event(Event::CheckEnded)
            }
            Which::DrainEnded => {
                self.drain = None;
                Raw::Event(Event::DrainEnded)
            }
            Which::Earlier(i, closed) => {
                if closed {
                    self.earlier_closed[i] = true;
                }
                Raw::Event(Event::Nothing)
            }
            Which::LookedAround => Raw::Event(Event::Nothing),
        }
    }

    /// A reader event as the step's raw event: a message together with the
    /// messages already waiting behind it, up to [`MESSAGE_BATCH`], so one
    /// kernel check and one publication serve them all. A non-message
    /// event met while collecting is held for the next wait.
    fn reader_raw(&mut self, ev: ReaderEvent) -> Raw {
        let ReaderEvent::Message(first) = ev else {
            return Raw::Reader(ev);
        };
        let mut batch = vec![first];
        while batch.len() < MESSAGE_BATCH {
            match self.events.as_mut().and_then(|rx| rx.try_recv().ok()) {
                Some(ReaderEvent::Message(m)) => batch.push(m),
                Some(other) => {
                    self.held_event = Some(other);
                    break;
                }
                None => break,
            }
        }
        Raw::Messages(batch)
    }

    /// One step (rule 1): the kernel check, the translation of the raw
    /// event by the phase that check leaves, the core's decision and the
    /// publication, under the snapshot's lock; then what the step asks for.
    fn step(&mut self, tx: &watch::Sender<DaemonSnapshot>, raw: Raw) {
        let mut acts = Vec::new();
        let mut epoch = self.epoch;
        tx.send_if_modified(|snap| {
            self.core.killed = self.killed.load(Ordering::Acquire);
            let exit = self.run_pid.as_ref().and_then(recorded_exit);
            let now = tokio::time::Instant::now();
            if !self.core.exit_taken {
                // A new instance, or none yet: no exit learned.
                self.exit_learned_at = None;
            }
            // The exit first, whatever the event (rule 1).
            acts = self.core.step(Event::Nothing, exit);
            if self.core.exit_taken && self.exit_learned_at.is_none() {
                self.exit_learned_at = Some(now);
            }
            match raw {
                Raw::Messages(batch) => {
                    for msg in batch {
                        let event = self.message(msg);
                        acts.extend(self.core.step(event, None));
                    }
                }
                raw => {
                    let event = self.translate(raw);
                    acts.extend(self.core.step(event, None));
                }
            }
            // The reader's end takes the exit where no pid is recorded.
            if self.core.exit_taken && self.exit_learned_at.is_none() {
                self.exit_learned_at = Some(now);
            }
            if snap.core == self.core {
                return false;
            }
            epoch += 1;
            snap.epoch = epoch;
            snap.core = self.core.clone();
            snap.pid = self.run_pid.clone();
            true
        });
        if epoch != self.epoch {
            self.epoch = epoch;
            self.ctx.changes.send_modify(|n| *n = n.wrapping_add(1));
        }
        for act in acts {
            self.act(act);
        }
        // A probe that had completed when this step stopped probing is
        // taken now, before any other event: a success still counts for
        // item 4's re-entry test, whatever else this step took.
        if let Some(outcome) = self.stopped_probe.take() {
            self.step(tx, Raw::Probe(outcome));
        }
    }

    /// Whether a `timeout` of `onDaemonRun` that came due at `due` applies
    /// (Template Schemas §4.6 item 4): always while the instance runs; once
    /// its exit is known, only if `due` falls during the read of its own
    /// output at the exit, after the runtime learned of the exit (the first
    /// of the owner's taking it and the reader's collecting it) and no later
    /// than the read's end. Decided by these instants, not by the order in
    /// which the owner's wait hands it the timer and other events.
    fn run_timeout_applies(&self, due: tokio::time::Instant) -> bool {
        let learned = self
            .exit_learned_at
            .into_iter()
            .chain(self.exit_read.collected_at.get().copied())
            .min();
        if learned.is_some_and(|learned| due <= learned) {
            return false;
        }
        !self.exit_read.over_at.get().is_some_and(|over| due > *over)
    }

    /// Turn a raw event into the core's, through the health check where it
    /// decides (the probe results, the ready lines and the heartbeat).
    fn translate(&mut self, raw: Raw) -> Event {
        match raw {
            Raw::Event(e) => e,
            Raw::RunTimeout(due) => {
                if self.run_timeout_applies(due) {
                    Event::RunTimeout
                } else {
                    Event::Nothing
                }
            }
            Raw::Kill(limit) => {
                let at = tokio::time::Instant::now() + limit;
                if self.kill_deadline.is_none_or(|d| at < d) {
                    self.kill_deadline = Some(at);
                }
                Event::Kill
            }
            Raw::Reader(ReaderEvent::Spawned) => Event::Spawned,
            Raw::Reader(ReaderEvent::Ended(end)) => {
                // The reader's work is done; its drain, if any, follows.
                self.events = None;
                self.drain = self
                    .drain_slot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take();
                // With no drain, its end is the next event.
                self.drain_ended_due = self.drain.is_none();
                session_tagged_log!(
                    info,
                    &self.ctx.session_id,
                    self.log_tag(),
                    LogContent::PROCESS_CONTROL,
                    "{} {} exited ({})",
                    self.subject,
                    self.spec.run.name,
                    crate::service_session::format_exit_code(end.exit_code)
                );
                Event::ReaderEnded(end)
            }
            Raw::Reader(ReaderEvent::Message(msg)) => self.message(msg),
            Raw::Messages(_) => unreachable!("a batch is taken by `step`"),
            Raw::Probe(outcome) => self.probe_result(outcome),
            Raw::ProbeDue => {
                if matches!(self.core.phase, Phase::Probing | Phase::Ready) {
                    self.probe = Some(self.start_probe());
                }
                Event::Nothing
            }
            Raw::Deadline => {
                if !matches!(self.core.phase, Phase::Launching | Phase::Probing) {
                    return Event::Nothing;
                }
                let timeout = self.spec.plan.readiness_timeout;
                self.with_tracker(|t| t.set_timed_out(timeout));
                Event::ReadinessDeadline(format!(
                    "it was not READY within readinessTimeoutSeconds ({}s)",
                    timeout.as_secs()
                ))
            }
            Raw::HeartbeatDue => {
                if self.core.phase != Phase::Ready
                    || !matches!(self.health, HealthPhase::Ready { .. })
                {
                    return Event::Nothing;
                }
                let interval = self
                    .spec
                    .plan
                    .health_interval
                    .expect("a heartbeat implies an interval");
                let missed = ProbeResult::Failed(format!(
                    "no openjd_service_ready line within {}s",
                    interval.as_secs()
                ));
                match self.with_tracker(|t| t.apply_health_probe(missed)) {
                    Some(u) => Event::Unhealthy(u.to_string()),
                    None => {
                        self.heartbeat = Some(Box::pin(tokio::time::sleep(interval)));
                        Event::Nothing
                    }
                }
            }
        }
    }

    /// Apply `f` to a [`HealthTracker`] for the current instance, with the
    /// owner's health phase.
    fn with_tracker<R>(&mut self, f: impl FnOnce(&mut HealthTracker<'_>) -> R) -> R {
        let tag = LogTag {
            session: self.ctx.session_tag.as_deref(),
            action: Some(&self.run_tag),
        };
        let plan = &self.spec.plan;
        let mut tracker = HealthTracker {
            session_id: &self.ctx.session_id,
            subject: &self.subject,
            tag,
            action_name: self.spec.run.name,
            check_type: plan.type_name(),
            stdout_check: matches!(plan.probe, ProbePlan::Stdout),
            honor_status_messages: false,
            env_message_note: DAEMON_ENV_MESSAGE_NOTE,
            failure_threshold: plan.failure_threshold,
            status: &self.status,
            callback: None,
            health_tx: &self.health_tx,
            phase: self.health.clone(),
            redacted_values: Vec::new(),
        };
        let r = f(&mut tracker);
        self.health = tracker.phase;
        r
    }

    /// A message of `onDaemonRun`, by the phase.
    fn message(&mut self, msg: ActionMessage) -> Event {
        let phase = self.core.phase;
        let running = matches!(phase, Phase::Probing | Phase::Ready);
        if !running {
            // Rule 5: after the exit was taken, or once the instance is
            // canceled, a line changes no state (its filter has already
            // registered a value to redact), and an `openjd_fail` may still
            // be the reason of an unasked-for exit.
            return match msg {
                ActionMessage::Fail(message) => Event::FailLine(message),
                ActionMessage::ServiceReady(_)
                    if matches!(self.spec.plan.probe, ProbePlan::Stdout) =>
                {
                    Event::ReadySignal
                }
                _ => Event::Nothing,
            };
        }
        let was_pending = phase == Phase::Probing;
        match self.with_tracker(|t| t.apply(msg, true)) {
            Applied::Nothing => Event::Nothing,
            Applied::Heartbeat => {
                // A STDOUT probe: READY on the first line, a heartbeat after.
                if let Some(interval) = self.spec.plan.health_interval {
                    self.heartbeat = Some(Box::pin(tokio::time::sleep(interval)));
                } else if was_pending {
                    // No heartbeat: not monitored after READY.
                    self.health = HealthPhase::Stopped;
                }
                if was_pending {
                    self.deadline = None;
                    Event::BecameReady
                } else {
                    Event::Nothing
                }
            }
            Applied::ReportedFailure(message) => Event::FailLine(message),
        }
    }

    /// A probe result, by the phase.
    fn probe_result(&mut self, outcome: ProbeResult) -> Event {
        let plan = &self.spec.plan;
        match self.core.phase {
            Phase::Probing => match outcome {
                ProbeResult::Ok => {
                    self.deadline = None;
                    self.with_tracker(|t| t.set_ready(None));
                    match self.spec.plan.health_interval {
                        Some(i) => self.next_probe = Some(Box::pin(tokio::time::sleep(i))),
                        None => self.health = HealthPhase::Stopped,
                    }
                    Event::BecameReady
                }
                ProbeResult::Failed(detail) => {
                    session_tagged_log!(
                        info,
                        &self.ctx.session_id,
                        self.log_tag(),
                        LogContent::PROCESS_CONTROL,
                        "{} is not yet READY: {detail}",
                        self.subject
                    );
                    let i = plan.readiness_interval().expect("TCP_CONNECT or COMMAND");
                    self.next_probe = Some(Box::pin(tokio::time::sleep(i)));
                    Event::Nothing
                }
            },
            Phase::Ready if matches!(self.health, HealthPhase::Ready { .. }) => {
                match self.with_tracker(|t| t.apply_health_probe(outcome)) {
                    Some(u) => Event::Unhealthy(u.to_string()),
                    None => {
                        let i = self
                            .spec
                            .plan
                            .health_interval
                            .expect("phase 2 implies an interval");
                        self.next_probe = Some(Box::pin(tokio::time::sleep(i)));
                        Event::Nothing
                    }
                }
            }
            // A result taken outside Probing and Ready decides nothing; a
            // success still counts for item 4's re-entry test, also one
            // that had completed when probing stopped (`Act::StopProbing`).
            _ if outcome == ProbeResult::Ok => Event::ReadySignal,
            _ => Event::Nothing,
        }
    }

    /// Do what a step asked, after its publication.
    fn act(&mut self, act: Act) {
        match act {
            Act::SpawnReader => self.spawn_reader(),
            Act::StartProbing => {
                if !matches!(self.spec.plan.probe, ProbePlan::Stdout) {
                    self.probe = Some(self.start_probe());
                }
            }
            Act::StopProbing => {
                // A probe that has already completed is not dropped with
                // the rest: its result is taken by the step that follows,
                // so a success counts for item 4's re-entry test though the
                // exit or an `openjd_fail` was taken before it. Looking
                // starts no work (`owner_probe`). One still running is
                // dropped: a `TCP_CONNECT` probe's task is aborted, and a
                // `COMMAND` invocation canceled with the check driver.
                // One step may stop probing twice (an exit and a stop, or
                // a stop after `kill_now`): keep the result the first took.
                if let Some(outcome) = take_ready_probe(&mut self.probe) {
                    self.stopped_probe = Some(outcome);
                }
                self.probe = None;
                self.check_stop.cancel();
                self.next_probe = None;
                self.heartbeat = None;
                self.deadline = None;
                self.health = HealthPhase::Stopped;
            }
            Act::CancelInstance => {
                self.run_timeout = None;
                if let Some(cancel) = &self.cancel {
                    cancel.cancel(None, false);
                }
            }
            Act::EndExitRead => {
                session_tagged_log!(
                    info,
                    &self.ctx.session_id,
                    self.log_tag(),
                    LogContent::PROCESS_CONTROL,
                    "{} {} timed out while its output was read after it exited; nothing past the minimum is its own output",
                    self.subject,
                    self.spec.run.name
                );
                self.exit_read.end.cancel();
            }
            Act::DeclareFailed(reason) => declare_failed(&self.spec, &self.ctx, &reason),
            Act::LogRelaunch(reason) => {
                session_tagged_log!(
                    info,
                    &self.ctx.session_id,
                    self.log_tag(),
                    LogContent::PROCESS_CONTROL,
                    "Relaunching {} in place (restart {} of {}): {reason}",
                    self.subject,
                    self.core.restarts_used,
                    self.spec.max_restarts
                );
            }
            Act::LogReenter(reason) => {
                session_tagged_log!(
                    info,
                    &self.ctx.session_id,
                    self.log_tag(),
                    LogContent::PROCESS_CONTROL,
                    "{} exited before it was READY ({reason}); the Session enters its \
                     Environment again with new port numbers (restart {} of {})",
                    self.subject,
                    self.core.restarts_used,
                    self.spec.max_restarts
                );
            }
            Act::StartPause => {
                // §4.6 item 4 lets a runtime wait a short time before a
                // relaunch; the pause bounds how fast a daemon that exits at
                // once is relaunched.
                self.pause = Some(Box::pin(tokio::time::sleep(RELAUNCH_DELAY)));
            }
            Act::ArmKillDeadline => {
                if let Some(at) = self.kill_deadline {
                    if at <= tokio::time::Instant::now() {
                        self.terminate();
                    } else {
                        self.kill_at = Some(Box::pin(tokio::time::sleep_until(at)));
                    }
                }
            }
            Act::Terminate => self.terminate(),
            Act::Finished => {}
        }
    }

    /// Kill the process trees of the instance and of its check.
    fn terminate(&mut self) {
        let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        terminate_recorded(&slots.run);
        terminate_recorded(&slots.check);
    }

    /// Launch the prepared instance: spawn its reader and its check driver,
    /// and arm its readiness deadline and `timeout`.
    fn spawn_reader(&mut self) {
        let Some(Ok(prepared)) = self.prepared.take() else {
            return;
        };
        let Prepared {
            runner,
            cancel,
            exit_read,
            run_pid,
            check,
            timeout,
            drain_slot,
        } = prepared;
        session_tagged_log!(
            info,
            &self.ctx.session_id,
            self.log_tag(),
            LogContent::PROCESS_CONTROL,
            "Launching {} (launch {}). {}",
            self.spec.run.name,
            self.core.launches,
            self.spec.plan.describe()
        );
        self.run_pid = Some(run_pid);
        self.cancel = Some(cancel);
        self.exit_read = exit_read;
        self.exit_learned_at = None;
        self.drain_slot = drain_slot;
        self.drain = None;
        self.health = HealthPhase::Pending;
        self.check_stop = CancellationToken::new();
        self.request_tx = None;
        self.check_join = check.map(|inputs| {
            let (request_tx, request_rx) = mpsc::unbounded_channel::<ProbeRequest>();
            self.request_tx = Some(request_tx);
            tokio::spawn(drive_health_check(
                inputs,
                self.check_stop.clone(),
                request_rx,
            ))
        });
        // The ready timeout is measured from launch (§9.4 item 4).
        self.deadline = Some(Box::pin(tokio::time::sleep(
            self.spec.plan.readiness_timeout,
        )));
        self.run_timeout = timeout.map(|t| Box::pin(tokio::time::sleep(t)));
        if let Some(timer) = &self.run_timeout {
            let _ = self.exit_read.due.set(timer.deadline());
        }
        let (tx, rx) = mpsc::channel(READER_CHANNEL);
        self.events = Some(rx);
        let mut action = self.spec.run.action.clone();
        action.timeout = None;
        tokio::spawn(read_instance(
            runner,
            action,
            self.spec.run.symtab.clone(),
            self.spec.run.library.clone(),
            self.spec.env_vars.clone(),
            tx,
        ));
    }
}

/// One raw event of the owner's loop, before [`DaemonOwner::translate`].
enum Raw {
    Event(Event),
    /// `onDaemonRun`'s `timeout` timer fired; its deadline.
    RunTimeout(tokio::time::Instant),
    /// Messages of `onDaemonRun`, in order (see [`DaemonOwner::reader_raw`]).
    Messages(Vec<ActionMessage>),
    Kill(Duration),
    Reader(ReaderEvent),
    Probe(ProbeResult),
    ProbeDue,
    HeartbeatDue,
    Deadline,
}

/// Which branch of [`DaemonOwner::next_raw`]'s `select!` fired.
enum Which {
    BeginExit,
    Stop,
    Kill(Duration),
    KillDeadline,
    SessionCancel,
    Reader(Option<ReaderEvent>),
    Probe(ProbeResult),
    ProbeDue,
    HeartbeatDue,
    Deadline,
    RunTimeout,
    PauseEnded,
    CheckEnded(Result<CheckDriverOutput, tokio::task::JoinError>),
    DrainEnded,
    Earlier(usize, bool),
    LookedAround,
}

/// How many reader events in a row [`DaemonOwner::next_raw`] takes before it
/// looks at the timers and the probe again.
const READER_STREAK: u32 = 64;

/// The capacity of the channel from an instance's reader to its owner.
const READER_CHANNEL: usize = 1024;

/// The most messages one step of the owner takes, after one kernel check.
const MESSAGE_BATCH: usize = 256;

/// An instance's reader: runs `onDaemonRun` with `run_subprocess`'s daemon
/// mode, forwards `Spawned`, each message and the run's end to the owner in
/// that order, and shuts its cross-user helper down. It decides nothing.
async fn read_instance(
    mut runner: crate::runner::ScriptRunnerBase,
    action: Action,
    symtab: Box<SymbolTable>,
    library: Arc<FunctionLibrary>,
    env_vars: HashMap<String, Option<String>>,
    tx: mpsc::Sender<ReaderEvent>,
) {
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let result = {
        let run = runner.run_action(
            &action,
            &symtab,
            Some(&library),
            &env_vars,
            msg_tx,
            None,
            SERVICE_DEFAULT_NOTIFY_PERIOD,
        );
        tokio::pin!(run);
        // The run's first poll spawns the process (or fails to), before it
        // reads anything, so `Spawned` precedes every message.
        let mut result = match futures_util::poll!(run.as_mut()) {
            std::task::Poll::Ready(r) => Some(r),
            std::task::Poll::Pending => None,
        };
        let _ = tx.send(ReaderEvent::Spawned).await;
        // Each message is forwarded before the run is polled again, and the
        // channel to the owner is bounded, so a daemon whose output floods
        // faster than the owner takes it is held back by its own pipe, as
        // any action whose output is not read: the owner falls behind the
        // output by at most the channel's capacity and what one poll of the
        // run reads.
        loop {
            while let Ok(msg) = msg_rx.try_recv() {
                let _ = tx.send(ReaderEvent::Message(msg)).await;
            }
            if result.is_some() {
                break;
            }
            // Poll the run; when it returns Pending having read messages,
            // forward them in the same turn of this task, so the owner sees
            // a line as soon as the reader has run once after it was
            // written.
            result = std::future::poll_fn(|cx| match std::future::Future::poll(run.as_mut(), cx) {
                std::task::Poll::Ready(r) => std::task::Poll::Ready(Some(r)),
                std::task::Poll::Pending if !msg_rx.is_empty() => std::task::Poll::Ready(None),
                std::task::Poll::Pending => std::task::Poll::Pending,
            })
            .await;
        }
        result.expect("the run has returned")
    };
    // Where the run did not stamp the read at the exit (the cross-user
    // helper, which reads it itself, or a run that could not start), the
    // read is over now, before the owner can take the end.
    if let Some(exit_read) = &runner.exit_read {
        exit_read.run_returned();
    }
    while let Ok(msg) = msg_rx.try_recv() {
        let _ = tx.send(ReaderEvent::Message(msg)).await;
    }
    let end = match result {
        Ok(r) => ReaderEnd {
            exit_code: r.exit_code,
            failed_to_run: None,
        },
        Err(e) => ReaderEnd {
            exit_code: None,
            failed_to_run: Some(e.to_string()),
        },
    };
    let _ = tx.send(ReaderEvent::Ended(end)).await;
    // The instance's own cross-user helper is done: shut it down cleanly
    // rather than leaving it to `Drop`'s kill, on a blocking thread, since
    // the shutdown waits for the helper process.
    if let Some(mut helper) = runner.helper.take() {
        tokio::task::spawn_blocking(move || helper.shutdown());
    }
}

/// The daemon has failed with no restarts left (§4.6 item 5): record the
/// Session's first daemon failure and cancel the running Task or onEnter
/// (an onExit runs to completion). The owner calls it after it has
/// published FAILED, in the step that decided it.
fn declare_failed(spec: &DaemonSpec, ctx: &SupervisorContext, reason: &str) {
    let subject = spec.subject();
    let session_id = &ctx.session_id;
    let run_tag = daemon_action_tag(&spec.environment, spec.run.name);
    let tag = LogTag {
        session: ctx.session_tag.as_deref(),
        action: Some(&run_tag),
    };
    session_tagged_log!(
        error,
        session_id,
        tag,
        LogContent::PROCESS_CONTROL,
        "{subject} is FAILED: {reason}"
    );
    ctx.failed.send_if_modified(|first| {
        if first.is_some() {
            return false;
        }
        *first = Some((spec.environment.clone(), reason.to_string()));
        true
    });
    if ctx.main_cancel.cancel_for_daemon_failure() {
        session_tagged_log!(
            info,
            session_id,
            tag,
            LogContent::PROCESS_CONTROL,
            "Canceling the running action: {subject} is FAILED"
        );
    }
}

/// The health-check driver's inputs for one instance: its own runner,
/// action slot and cross-user helper, and the instance's check slot.
fn prepare_check(
    spec: &DaemonSpec,
    ctx: &SupervisorContext,
    check: &ResolvedDaemonAction,
    check_pid: PidSlot,
) -> Result<CheckDriverInputs, SessionError> {
    // Not a child of the Session-wide token: the owner stops the check.
    let parent_token = CancellationToken::new();
    let (_placeholder_tx, placeholder_rx) = watch::channel(None);
    let (mut runner, slot, handle_route) = ctx
        .runners
        .make(parent_token.child_token(), placeholder_rx)?;
    runner.action_tag = Some(daemon_action_tag(&spec.environment, check.name));
    runner.write_cancel_info = false;
    runner.debug_collect_stdout = false;
    runner.pid_slot = Some(check_pid);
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    // ── The owner's state machine, without processes ────────────────

    const RUN: &str = "onDaemonRun";

    fn launched(max_restarts: u64, declares_ports: bool) -> Core {
        let mut c = Core::new(RUN, max_restarts, declares_ports, 0);
        c.step(
            Event::Launch {
                has_pid: true,
                has_check: false,
            },
            None,
        );
        c
    }

    fn end_reader(c: &mut Core, code: Option<i32>) -> Vec<Act> {
        let mut acts = c.step(
            Event::ReaderEnded(ReaderEnd {
                exit_code: code,
                failed_to_run: None,
            }),
            None,
        );
        acts.extend(c.step(Event::DrainEnded, None));
        acts
    }

    #[test]
    fn a_launch_probes_after_the_spawn_and_is_ready_on_a_probe() {
        let mut c = Core::new(RUN, 0, false, 0);
        c.step(Event::LaunchFailed("no helper".into()), None);
        assert_eq!(c.launches, 1);
        let mut c = launched(0, false);
        assert_eq!(c.launches, 1);
        assert_eq!(c.phase, Phase::Launching);
        assert_eq!(c.state(), Supervision::Unready);
        assert_eq!(c.step(Event::Spawned, None), vec![Act::StartProbing]);
        assert_eq!(c.phase, Phase::Probing);
        c.step(Event::BecameReady, None);
        assert_eq!(c.state(), Supervision::Ready);
        assert!(c.ready_since_entry && c.was_ready);
    }

    /// Exit rule E: the kernel's exit is taken before the step's event, so a
    /// probe success taken with it does not make the daemon READY.
    #[test]
    fn the_exit_is_taken_before_the_event_of_its_step() {
        let mut c = launched(1, false);
        c.step(Event::Spawned, None);
        let acts = c.step(Event::BecameReady, Some(Some(3)));
        assert_eq!(c.phase, Phase::Draining);
        assert!(!c.was_ready);
        assert!(acts.contains(&Act::StopProbing));
        assert!(acts.contains(&Act::LogRelaunch(
            "onDaemonRun exited before it was READY (exit code: 3)".into()
        )));
        assert_eq!(c.restarts_used, 1);
        // The exit is taken once.
        assert!(c.step(Event::Nothing, Some(Some(3))).is_empty());
        assert_eq!(c.restarts_used, 1);
        let acts = end_reader(&mut c, Some(3));
        assert_eq!(c.phase, Phase::Paused);
        assert!(acts.contains(&Act::StartPause));
        c.step(Event::PauseEnded, None);
        assert_eq!(c.phase, Phase::Pending);
    }

    #[test]
    fn an_exit_with_no_restarts_left_is_failed_at_once() {
        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        c.step(Event::BecameReady, None);
        let acts = c.step(Event::Nothing, Some(Some(1)));
        let reason = "onDaemonRun exited (exit code: 1); 0 of 0 restart(s) used \
                      (restartPolicy.maxRestarts)";
        assert_eq!(
            c.state(),
            Supervision::Failed {
                reason: reason.into()
            }
        );
        assert!(acts.contains(&Act::DeclareFailed(reason.into())));
        // Failed is never left.
        for e in [
            Event::BeginExit,
            Event::Stop,
            Event::PauseEnded,
            Event::SessionCancel,
        ] {
            c.step(e, Some(Some(1)));
            assert_eq!(c.phase, Phase::Failed);
        }
        assert!(!c.finished);
        end_reader(&mut c, Some(1));
        assert!(c.finished);
    }

    /// Item 4: an exit before READY with ports is a re-entry, decided once
    /// the lines read with the exit are taken; a ready line among them makes
    /// it a relaunch in place.
    #[test]
    fn a_ready_line_read_with_the_exit_makes_it_a_relaunch() {
        for ready_line in [false, true] {
            let mut c = launched(1, true);
            c.step(Event::Spawned, None);
            c.step(Event::Nothing, Some(Some(2)));
            assert_eq!(c.state(), Supervision::Unready);
            if ready_line {
                c.step(Event::ReadySignal, None);
            }
            end_reader(&mut c, Some(2));
            if ready_line {
                assert_eq!(c.phase, Phase::Paused);
            } else {
                assert_eq!(
                    c.state(),
                    Supervision::Reenter {
                        restarts_used: 1,
                        reason: "onDaemonRun exited before it was READY (exit code: 2)".into()
                    }
                );
                assert!(c.finished);
            }
        }
    }

    /// Item 4, as lifecycle constraint 10 has it for `onRun`: a timeout
    /// that comes due after the owner took an exit before READY, and before
    /// the reader ended (the read of the instance's own output at its exit),
    /// ends the reading past the minimum and becomes the reason, but is no
    /// second failure and changes no decision: the exit is re-entered with
    /// or without it, and with a ready line read with the exit it is
    /// relaunched in place with or without it. The steps carry no timing.
    #[test]
    fn a_timeout_during_the_read_at_the_exit_gives_the_reason_and_decides_nothing() {
        for ready_line in [false, true] {
            for timeout in [false, true] {
                let mut c = launched(1, true);
                c.step(Event::Spawned, None);
                c.step(Event::Nothing, Some(Some(2)));
                assert_eq!(c.phase, Phase::Draining);
                if ready_line {
                    c.step(Event::ReadySignal, None);
                }
                if timeout {
                    assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
                    // A second one, if the timer fired again, changes nothing.
                    assert!(c.step(Event::RunTimeout, None).is_empty());
                }
                let reason = if timeout {
                    "onDaemonRun exceeded its timeout while its output was read after it \
                     exited (exit code: 2)"
                } else if ready_line {
                    "onDaemonRun exited (exit code: 2)"
                } else {
                    "onDaemonRun exited before it was READY (exit code: 2)"
                };
                end_reader(&mut c, Some(2));
                if ready_line {
                    assert_eq!(c.phase, Phase::Paused, "timeout {timeout}");
                } else {
                    assert_eq!(
                        c.state(),
                        Supervision::Reenter {
                            restarts_used: 1,
                            reason: reason.into()
                        },
                        "timeout {timeout}"
                    );
                }
                assert_eq!(
                    c.exit_reason(),
                    reason,
                    "ready {ready_line} timeout {timeout}"
                );
            }
        }
    }

    /// Item 4: a timeout during one instance's read at its exit does not
    /// carry to the next: the next instance's exit has its own reason, and a
    /// timeout during its read ends that read too.
    #[test]
    fn a_timeout_at_one_exit_does_not_carry_to_the_next_instance() {
        let mut c = launched(2, false);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(2)));
        assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
        end_reader(&mut c, Some(2));
        c.step(Event::PauseEnded, None);
        c.step(
            Event::Launch {
                has_pid: true,
                has_check: false,
            },
            None,
        );
        assert!(!c.timed_out_at_exit);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(3)));
        assert_eq!(
            c.exit_reason(),
            "onDaemonRun exited before it was READY (exit code: 3)"
        );
        assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
    }

    /// Item 4: a timeout the owner passes once the reader has ended, when the
    /// read at the exit is over, does not apply, and the exit before READY is
    /// re-entered. (Whether a timer that fired applies by when it came due is
    /// the owner's to decide, `run_timeout_applies`; the core is told only of
    /// one that does.)
    #[test]
    fn a_timeout_after_the_read_at_the_exit_does_not_apply() {
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(2)));
        c.step(
            Event::ReaderEnded(ReaderEnd {
                exit_code: Some(2),
                failed_to_run: None,
            }),
            None,
        );
        assert_eq!(c.phase, Phase::Draining);
        assert!(c.step(Event::RunTimeout, None).is_empty());
        c.step(Event::DrainEnded, None);
        assert!(matches!(c.state(), Supervision::Reenter { .. }));
    }

    /// Item 4: with no restarts left the daemon is FAILED at the exit; a
    /// timeout during the read at the exit ends the read and becomes the
    /// reason. An `openjd_fail` read before it stays the reason (as
    /// constraint 10 lets a timeout give the reason only when no
    /// `openjd_fail` line gives one), and the relaunch is in place, for the
    /// `openjd_fail`.
    #[test]
    fn a_timeout_during_the_read_at_the_exit_gives_the_reason_unless_an_openjd_fail_does() {
        let mut c = launched(0, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        assert_eq!(c.phase, Phase::Failed);
        assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
        assert_eq!(
            c.state(),
            Supervision::Failed {
                reason: "onDaemonRun exceeded its timeout while its output was read after it \
                         exited (exit code: 1); 0 of 0 restart(s) used \
                         (restartPolicy.maxRestarts)"
                    .into()
            }
        );

        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        c.step(Event::FailLine("bad config".into()), None);
        assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
        let acts = end_reader(&mut c, Some(1));
        assert_eq!(c.phase, Phase::Paused);
        assert!(acts.contains(&Act::LogRelaunch(
            "onDaemonRun reported openjd_fail: bad config".into()
        )));
    }

    /// Item 4: a timeout during the read at an exit that is not a failure
    /// (the exit after the start of the exit, for a READY daemon, and after
    /// an exit that began during the drain) or that ends a failure already
    /// decided (an `openjd_fail` while the instance ran) ends the read and
    /// changes nothing else: no failure, no restart, the same decision.
    #[test]
    fn a_timeout_during_the_read_at_an_exit_that_is_not_the_failure_only_ends_the_read() {
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::BecameReady, None);
        c.step(Event::BeginExit, None);
        c.step(Event::Nothing, Some(Some(0)));
        assert_eq!(c.phase, Phase::Stopping);
        assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
        assert_eq!((c.phase, c.restarts_used), (Phase::Stopping, 0));

        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(2)));
        c.step(Event::BeginExit, None);
        assert_eq!(c.phase, Phase::Stopping);
        assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
        assert_eq!(c.phase, Phase::Stopping);

        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::FailLine("bad".into()), None);
        c.step(Event::Nothing, Some(Some(1)));
        assert_eq!(c.phase, Phase::Draining);
        assert_eq!(c.step(Event::RunTimeout, None), vec![Act::EndExitRead]);
        let acts = end_reader(&mut c, Some(1));
        assert_eq!((c.phase, c.restarts_used), (Phase::Paused, 1));
        assert!(!acts.iter().any(|a| matches!(a, Act::LogReenter(_))));
        assert_eq!(c.exit_reason(), "onDaemonRun reported openjd_fail: bad");
    }

    /// Item 4: an exit before READY whose `openjd_fail` is read with it is
    /// relaunched in place, with the line as the reason, not re-entered.
    #[test]
    fn an_openjd_fail_read_with_the_exit_makes_it_a_relaunch() {
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        c.step(Event::FailLine("bad config".into()), None);
        let acts = end_reader(&mut c, Some(1));
        assert_eq!(c.phase, Phase::Paused);
        assert!(acts.contains(&Act::LogRelaunch(
            "onDaemonRun reported openjd_fail: bad config".into()
        )));
    }

    /// Item 4: a ready line counts for the re-entry test in every phase it
    /// can be read in: while the instance is canceled for a failure, with
    /// its exit, or with an exit before READY. The decision on a later
    /// instance's exit before READY is the same in every case.
    #[test]
    fn a_ready_line_counts_whenever_it_is_read() {
        for failure in [
            None,
            Some(Event::ReadinessDeadline("slow".into())),
            Some(Event::FailLine("broken".into())),
            Some(Event::RunTimeout),
        ] {
            for before_exit in [false, true] {
                if failure.is_none() && before_exit {
                    // With no failure decided, a line before the exit
                    // makes the instance READY: covered elsewhere.
                    continue;
                }
                let mut c = launched(3, true);
                c.step(Event::Spawned, None);
                if let Some(f) = &failure {
                    c.step(f.clone(), None);
                    assert_eq!(c.phase, Phase::Failing);
                }
                if before_exit {
                    c.step(Event::ReadySignal, None);
                }
                c.step(Event::Nothing, Some(None));
                if !before_exit {
                    c.step(Event::ReadySignal, None);
                }
                end_reader(&mut c, None);
                assert_eq!(c.phase, Phase::Paused, "{failure:?} {before_exit}");
                c.step(Event::PauseEnded, None);
                c.step(
                    Event::Launch {
                        has_pid: true,
                        has_check: false,
                    },
                    None,
                );
                c.step(Event::Spawned, None);
                c.step(Event::Nothing, Some(Some(1)));
                end_reader(&mut c, Some(1));
                assert_eq!(
                    c.phase,
                    Phase::Paused,
                    "{failure:?}, line before the exit {before_exit}: relaunched in place"
                );
            }
        }
        // A probe success that raced the stop counts too.
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::ReadinessDeadline("slow".into()), None);
        c.step(Event::ReadySignal, None);
        assert!(c.ready_since_entry);
    }

    /// A ready line read with the exit of an instance canceled for a failure
    /// (rule F) counts as READY since entry too.
    #[test]
    fn a_ready_line_at_a_canceled_exit_counts_for_the_later_instances() {
        for failure in [
            Event::ReadinessDeadline("slow".into()),
            Event::FailLine("broken".into()),
            Event::RunTimeout,
        ] {
            let mut c = launched(2, true);
            c.step(Event::Spawned, None);
            c.step(failure.clone(), None);
            assert_eq!(c.phase, Phase::Failing);
            c.step(Event::Nothing, Some(None));
            c.step(Event::ReadySignal, None);
            end_reader(&mut c, None);
            c.step(Event::PauseEnded, None);
            c.step(
                Event::Launch {
                    has_pid: true,
                    has_check: false,
                },
                None,
            );
            c.step(Event::Spawned, None);
            c.step(Event::Nothing, Some(Some(1)));
            end_reader(&mut c, Some(1));
            assert_eq!(c.phase, Phase::Paused, "{failure:?}: relaunched in place");
        }
    }

    /// Item 4: a ready line read with an instance's exit makes the daemon one
    /// that has been READY since entry, so a later instance's exit before
    /// READY is relaunched in place too.
    #[test]
    fn a_ready_line_at_one_exit_counts_for_the_later_instances() {
        let mut c = launched(2, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        c.step(Event::ReadySignal, None);
        end_reader(&mut c, Some(1));
        assert_eq!(c.phase, Phase::Paused);
        c.step(Event::PauseEnded, None);
        c.step(
            Event::Launch {
                has_pid: true,
                has_check: false,
            },
            None,
        );
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        end_reader(&mut c, Some(1));
        assert_eq!(
            c.phase,
            Phase::Paused,
            "relaunched in place, not re-entered"
        );
    }

    #[test]
    fn an_openjd_fail_read_with_the_exit_is_the_reason() {
        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(3)));
        c.step(Event::FailLine("broken".into()), None);
        // A second one is not.
        c.step(Event::FailLine("later".into()), None);
        assert_eq!(
            c.state(),
            Supervision::Failed {
                reason: "onDaemonRun reported openjd_fail: broken; 0 of 0 restart(s) used \
                         (restartPolicy.maxRestarts)"
                    .into()
            }
        );
    }

    /// Rule F: a failure decided while the instance runs keeps its cause,
    /// and the exit that follows is its end, not a second failure.
    #[test]
    fn a_failure_while_running_keeps_its_cause() {
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        let acts = c.step(Event::ReadinessDeadline("too slow".into()), None);
        assert!(acts.contains(&Act::CancelInstance));
        assert_eq!(c.phase, Phase::Failing);
        c.step(Event::FailLine("printed when canceled".into()), None);
        let acts = c.step(Event::Nothing, Some(None));
        assert_eq!(c.phase, Phase::Draining);
        assert!(acts.contains(&Act::LogRelaunch("too slow".into())));
        assert_eq!(c.restarts_used, 1);
    }

    #[test]
    fn the_start_of_the_exit_cancels_an_instance_that_is_not_ready() {
        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        let acts = c.step(Event::BeginExit, None);
        assert!(acts.contains(&Act::CancelInstance));
        assert_eq!(c.state(), Supervision::Stopping);
        // Its exit is no failure.
        c.step(Event::Nothing, Some(None));
        assert_eq!(c.state(), Supervision::Stopping);

        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        c.step(Event::BecameReady, None);
        let acts = c.step(Event::BeginExit, None);
        assert!(!acts.contains(&Act::CancelInstance));
        assert_eq!(c.state(), Supervision::Stopping);
        assert!(c.step(Event::Stop, None).contains(&Act::CancelInstance));
    }

    /// An exit taken in the same step as the start of the exit happened
    /// before it was acted on: a failure (items 3 and 6).
    #[test]
    fn an_exit_seen_with_the_start_of_the_exit_is_a_failure() {
        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        c.step(Event::BecameReady, None);
        c.step(Event::BeginExit, Some(Some(1)));
        assert!(matches!(c.state(), Supervision::Failed { .. }));
    }

    #[test]
    fn a_killed_daemon_stops_without_a_failure() {
        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        c.killed = true;
        c.step(Event::Nothing, Some(None));
        assert_eq!(c.state(), Supervision::Stopping);
    }

    #[test]
    fn a_launch_that_could_not_be_made_is_relaunched_not_reentered() {
        let mut c = Core::new(RUN, 1, true, 0);
        let acts = c.step(Event::LaunchFailed("no helper".into()), None);
        assert_eq!(c.phase, Phase::Paused);
        assert!(acts.contains(&Act::LogRelaunch("no helper".into())));
        c.step(Event::PauseEnded, None);
        c.step(Event::LaunchFailed("no helper".into()), None);
        assert!(matches!(c.state(), Supervision::Failed { .. }));

        // An earlier instance's exit, still in its slot, is not the exit of
        // a launch that started nothing.
        let mut c = launched(2, false);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        end_reader(&mut c, Some(1));
        c.step(Event::PauseEnded, None);
        c.step(Event::LaunchFailed("no helper".into()), None);
        assert_eq!(c.phase, Phase::Paused);
        assert!(c.step(Event::Nothing, Some(Some(1))).is_empty());
    }

    #[test]
    fn a_kill_in_reenter_arms_the_deadline_and_keeps_the_phase() {
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        c.step(
            Event::ReaderEnded(ReaderEnd {
                exit_code: Some(1),
                failed_to_run: None,
            }),
            None,
        );
        c.step(Event::DrainEnded, None);
        assert_eq!(c.phase, Phase::Reenter);
        assert_eq!(c.step(Event::Kill, None), vec![Act::ArmKillDeadline]);
        assert_eq!(c.phase, Phase::Reenter);
        // Before the re-entry is decided, a kill stops it.
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        c.step(Event::Kill, None);
        assert_eq!(c.phase, Phase::Stopping);
    }

    /// A process that could not be started is relaunched in place, never
    /// re-entered.
    #[test]
    fn a_run_that_could_not_start_is_relaunched_in_place() {
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        let acts = c.step(
            Event::ReaderEnded(ReaderEnd {
                exit_code: None,
                failed_to_run: Some("no such file".into()),
            }),
            None,
        );
        assert!(acts.contains(&Act::LogRelaunch(
            "onDaemonRun failed to run: no such file".into()
        )));
        c.step(Event::DrainEnded, None);
        assert_eq!(c.phase, Phase::Paused);
    }

    /// The cross-user path records no pid: the reader's end is the exit.
    #[test]
    fn without_a_pid_the_readers_end_is_the_exit() {
        let mut c = Core::new(RUN, 0, false, 0);
        c.step(
            Event::Launch {
                has_pid: false,
                has_check: false,
            },
            None,
        );
        c.step(Event::Spawned, None);
        // A kernel answer is ignored without a pid.
        c.step(Event::Nothing, Some(Some(1)));
        assert_eq!(c.phase, Phase::Probing);
        end_reader(&mut c, Some(1));
        assert!(matches!(c.state(), Supervision::Failed { .. }));
    }

    /// Rule 6: `Draining` waits for the reader, the check and the drain.
    #[test]
    fn draining_waits_for_the_reader_the_check_and_the_drain() {
        let mut c = Core::new(RUN, 1, false, 0);
        c.step(
            Event::Launch {
                has_pid: true,
                has_check: true,
            },
            None,
        );
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(Some(1)));
        for e in [
            Event::ReaderEnded(ReaderEnd {
                exit_code: Some(1),
                failed_to_run: None,
            }),
            Event::DrainEnded,
        ] {
            c.step(e, None);
            assert_eq!(c.phase, Phase::Draining);
        }
        c.step(Event::CheckEnded, None);
        assert_eq!(c.phase, Phase::Paused);
    }

    /// The owner cancels an instance once, and never one that has exited.
    #[test]
    fn an_instance_is_canceled_once_and_not_after_its_exit() {
        let mut c = launched(1, false);
        c.step(Event::Spawned, None);
        assert!(c
            .step(Event::RunTimeout, None)
            .contains(&Act::CancelInstance));
        assert!(!c.step(Event::Stop, None).contains(&Act::CancelInstance));
        let mut c = launched(1, false);
        c.step(Event::Spawned, None);
        c.step(Event::BecameReady, None);
        c.step(Event::BeginExit, None);
        // In Stopping, the instance's own timeout cancels it; no failure.
        assert!(c
            .step(Event::RunTimeout, None)
            .contains(&Act::CancelInstance));
        assert_eq!(c.phase, Phase::Stopping);
        let mut c = launched(1, false);
        c.step(Event::Spawned, None);
        c.step(Event::BeginExit, Some(None));
        assert!(!c.step(Event::Stop, None).contains(&Act::CancelInstance));
        // A timeout in a phase with no instance cancels nothing.
        let mut c = Core::new(RUN, 1, false, 0);
        assert!(!c
            .step(Event::RunTimeout, None)
            .contains(&Act::CancelInstance));
    }

    /// An exit code the kernel could not give (a child reaped before it was
    /// asked) is taken from the reader's end.
    #[test]
    fn the_readers_end_gives_an_unknown_exit_code() {
        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(None));
        end_reader(&mut c, Some(3));
        assert_eq!(
            c.state(),
            Supervision::Failed {
                reason: "onDaemonRun exited before it was READY (exit code: 3); 0 of 0 \
                         restart(s) used (restartPolicy.maxRestarts)"
                    .into()
            }
        );
        let mut c = launched(1, true);
        c.step(Event::Spawned, None);
        c.step(Event::Nothing, Some(None));
        end_reader(&mut c, Some(4));
        assert_eq!(
            c.state(),
            Supervision::Reenter {
                restarts_used: 1,
                reason: "onDaemonRun exited before it was READY (exit code: 4)".into()
            }
        );
    }

    /// A reader's `effective` answer agrees with the owner's next step.
    #[test]
    fn effective_takes_an_unseen_exit_and_a_requested_start_of_the_exit() {
        let mut c = launched(0, false);
        c.step(Event::Spawned, None);
        c.step(Event::BecameReady, None);
        let snap = DaemonSnapshot {
            epoch: 1,
            core: c.clone(),
            pid: None,
        };
        assert_eq!(effective(&snap, false, false, None), Supervision::Ready);
        assert!(matches!(
            effective(&snap, false, false, Some(Some(1))),
            Supervision::Failed { .. }
        ));
        assert_eq!(
            effective(&snap, true, false, Some(Some(1))),
            Supervision::Stopping
        );
        assert_eq!(effective(&snap, false, true, None), Supervision::Stopping);
    }

    /// The owner itself, stepped by hand with no process behind it and
    /// nothing blocking the runtime: a probe that has completed but not yet
    /// been taken when the owner takes the exit, or an `openjd_fail`, in the
    /// same poll (the reader's branch of `next_raw` is polled before the
    /// probe's). Item 4: its success still counts for the re-entry test.
    mod owner {
        use super::*;
        use openjd_model::FormatString;
        use proptest::prelude::*;

        /// An owner of a daemon with a port, a `COMMAND` check and
        /// `max_restarts` restarts, whose instance has been launched with no
        /// process id (so the reader's end is its exit) and has spawned. The
        /// Session lends its runner factory and cancel slot, and must outlive
        /// the owner.
        fn probing_owner(
            session: &crate::Session,
            max_restarts: u64,
        ) -> (DaemonOwner, watch::Sender<DaemonSnapshot>) {
            probing_owner_with(
                session,
                max_restarts,
                ProbePlan::Command {
                    readiness_interval: Duration::from_secs(1),
                },
            )
        }

        /// [`probing_owner`] with the probe mechanism `probe`.
        fn probing_owner_with(
            session: &crate::Session,
            max_restarts: u64,
            probe: ProbePlan,
        ) -> (DaemonOwner, watch::Sender<DaemonSnapshot>) {
            let spec = DaemonSpec {
                environment: "Cache".into(),
                run: ResolvedDaemonAction {
                    name: RUN,
                    action: Action {
                        command: FormatString::new("true").unwrap(),
                        args: None,
                        timeout: None,
                        cancelation: None,
                    },
                    symtab: Box::new(SymbolTable::new()),
                    library: Arc::new(FunctionLibrary::new()),
                },
                check: None,
                env_vars: HashMap::new(),
                plan: HealthPlan {
                    probe,
                    readiness_timeout: Duration::from_secs(30),
                    health_interval: None,
                    failure_threshold: 1,
                },
                max_restarts,
                declares_ports: true,
            };
            let ctx = SupervisorContext {
                session_id: "owner".into(),
                session_tag: None,
                runners: session.detached_runner_factory(),
                parent_token: None,
                earlier: Vec::new(),
                changes: Arc::new(watch::channel(0).0),
                failed: Arc::new(watch::channel(None).0),
                main_cancel: session.cancel_handle(),
                restarts_used: 0,
                exit_on: None,
            };
            let core = Core::new(RUN, max_restarts, true, 0);
            let (tx, _) = watch::channel(DaemonSnapshot {
                epoch: 0,
                core: core.clone(),
                pid: None,
            });
            let (_kill_tx, kill_rx) = mpsc::unbounded_channel();
            let mut owner = DaemonOwner::new(
                spec,
                ctx,
                core,
                Controls {
                    exiting: CancellationToken::new(),
                    stop: CancellationToken::new(),
                    parent: CancellationToken::new(),
                    kill_rx,
                },
                Arc::new(Mutex::new(DaemonSlots::default())),
                Arc::new(AtomicBool::new(false)),
            );
            launch_by_hand(&mut owner);
            (owner, tx)
        }

        /// Launch the next instance in the core only (the owner's
        /// `SpawnReader` would start a process), and let it spawn.
        fn launch_by_hand(owner: &mut DaemonOwner) {
            assert_eq!(owner.core.phase, Phase::Pending);
            owner.core.step(
                Event::Launch {
                    has_pid: false,
                    has_check: true,
                },
                None,
            );
            owner.core.step(Event::Spawned, None);
            assert_eq!(owner.core.phase, Phase::Probing);
        }

        /// A probe of the current instance that has succeeded and waits to
        /// be taken.
        fn completed_probe(owner: &mut DaemonOwner) {
            owner.probe = Some(Box::pin(std::future::ready(ProbeResult::Ok)));
        }

        /// The reader's end with `code`, then the ends of the check and the
        /// drain: the instance is then re-entered or paused for a relaunch.
        fn exit(owner: &mut DaemonOwner, tx: &watch::Sender<DaemonSnapshot>, code: i32) -> Phase {
            owner.step(
                tx,
                Raw::Reader(ReaderEvent::Ended(ReaderEnd {
                    exit_code: Some(code),
                    failed_to_run: None,
                })),
            );
            owner.step(tx, Raw::Event(Event::CheckEnded));
            owner.step(tx, Raw::Event(Event::DrainEnded));
            owner.core.phase
        }

        /// Item 4 through the owner's steps, by the instants the owner has: a
        /// `timeout` that came due before the runtime learned of the exit (the
        /// first of the owner's taking it and the reader's collecting it), or
        /// after the read at the exit was over, does not apply; one that came
        /// due between them ends the reading past the minimum
        /// (`ExitRead::end`) and is the reason. The order in which the owner
        /// takes the timer and the exit does not decide: in the first row the
        /// timer is taken after the step that took the exit.
        #[tokio::test(start_paused = true)]
        async fn a_timeout_at_the_exit_applies_by_when_it_came_due() {
            let ms = Duration::from_millis;
            // (case, reader collected, owner took the exit, read over, due, applies)
            for (case, collected, learned, over, due, applies) in [
                (
                    "due before the owner took the exit",
                    None,
                    10,
                    None,
                    1,
                    false,
                ),
                (
                    "due once the exit was taken, during the read",
                    None,
                    0,
                    None,
                    5,
                    true,
                ),
                ("due after the read was over", None, 0, Some(2), 5, false),
                (
                    "due after the reader collected the exit",
                    Some(0),
                    10,
                    Some(20),
                    5,
                    true,
                ),
                (
                    "due before the reader collected the exit",
                    Some(3),
                    10,
                    Some(20),
                    1,
                    false,
                ),
                ("due at the read's end", Some(0), 10, Some(5), 5, true),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let session = crate::Session::new_for_test(dir.path().to_path_buf());
                let (mut owner, tx) = probing_owner(&session, 1);
                owner.core.has_pid = true;
                owner.run_pid = Some(PidSlot::exited_for_test(Some(2)));
                let t0 = tokio::time::Instant::now();
                if let Some(c) = collected {
                    owner.exit_read.collected_at.set(t0 + ms(c)).unwrap();
                }
                if let Some(o) = over {
                    owner.exit_read.over_at.set(t0 + ms(o)).unwrap();
                }
                tokio::time::advance(ms(learned)).await;
                owner.step(&tx, Raw::Event(Event::Nothing));
                assert_eq!(owner.core.phase, Phase::Draining, "{case}");
                owner.step(&tx, Raw::RunTimeout(t0 + ms(due)));
                assert_eq!(owner.exit_read.end.is_cancelled(), applies, "{case}");
                // The timeout decides nothing: the exit before READY is
                // re-entered either way, with the timeout as its reason when
                // it applied.
                assert_eq!(exit(&mut owner, &tx, 2), Phase::Reenter, "{case}");
                assert_eq!(owner.core.timed_out_at_exit, applies, "{case}");
            }
        }

        /// The instant the owner learned of the exit is that of the step that
        /// took it, not of an earlier step while the instance ran: a timer due
        /// between the two came due before the exit was learned.
        #[tokio::test(start_paused = true)]
        async fn the_exit_is_learned_at_the_step_that_takes_it() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            owner.core.has_pid = true;
            let t0 = tokio::time::Instant::now();
            owner.step(&tx, Raw::Event(Event::Nothing));
            assert_eq!(owner.exit_learned_at, None);
            owner.run_pid = Some(PidSlot::exited_for_test(Some(2)));
            tokio::time::advance(Duration::from_millis(10)).await;
            owner.step(&tx, Raw::Event(Event::Nothing));
            assert_eq!(owner.exit_learned_at, Some(t0 + Duration::from_millis(10)));
            owner.step(&tx, Raw::RunTimeout(t0 + Duration::from_millis(5)));
            assert!(!owner.core.timed_out_at_exit);
        }

        /// The owner's wait hands it the timer after a reader message whose
        /// step takes the exit, though the timer came due first: the
        /// `RunTimeout` it builds carries the timer's deadline, which comes
        /// before the exit was learned, so the timeout does not apply: the
        /// read is not ended and the reason is the exit's.
        #[tokio::test(start_paused = true)]
        async fn a_timer_taken_after_the_exit_s_step_keeps_its_deadline() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            owner.core.has_pid = true;
            owner.run_pid = Some(PidSlot::exited_for_test(Some(2)));
            owner.run_timeout = Some(Box::pin(tokio::time::sleep(Duration::from_millis(1))));
            let (events_tx, events_rx) = mpsc::channel(8);
            owner.events = Some(events_rx);
            events_tx
                .send(ReaderEvent::Message(ActionMessage::Progress(1.0)))
                .await
                .unwrap();
            tokio::time::advance(Duration::from_millis(10)).await;
            let first = owner.next_raw().await;
            assert!(matches!(first, Raw::Messages(_)));
            owner.step(&tx, first);
            assert_eq!(owner.core.phase, Phase::Draining);
            let second = owner.next_raw().await;
            assert!(matches!(second, Raw::RunTimeout(_)));
            owner.step(&tx, second);
            assert!(!owner.exit_read.end.is_cancelled() && !owner.core.timed_out_at_exit);
            drop(events_tx);
            owner.events = None;
            assert_eq!(exit(&mut owner, &tx, 2), Phase::Reenter);
        }

        /// With no process id recorded (the cross-user path), the reader's end
        /// is the exit, and the reader stamps the read's instants when the run
        /// returns: a timer due after that, taken before the queued end, does
        /// not fail the instance, and the exit before READY is re-entered.
        #[tokio::test(start_paused = true)]
        async fn without_a_pid_a_timeout_after_the_run_returned_does_not_apply() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            assert!(!owner.core.has_pid);
            let t0 = tokio::time::Instant::now();
            owner.exit_read.run_returned();
            tokio::time::advance(Duration::from_millis(10)).await;
            owner.step(&tx, Raw::RunTimeout(t0 + Duration::from_millis(5)));
            assert_eq!(owner.core.phase, Phase::Probing);
            assert_eq!(exit(&mut owner, &tx, 2), Phase::Reenter);
        }

        /// The instant the owner learned of an exit is per instance: after a
        /// relaunch, the next instance's exit is learned at the step that
        /// takes it, so a timer due between the two exits does not apply.
        #[tokio::test(start_paused = true)]
        async fn the_exit_learned_is_reset_for_the_next_instance() {
            let ms = Duration::from_millis;
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 2);
            owner.core.has_pid = true;
            let t0 = tokio::time::Instant::now();
            owner.run_pid = Some(PidSlot::exited_for_test(Some(2)));
            owner.step(&tx, Raw::Event(Event::Nothing));
            assert_eq!(owner.exit_learned_at, Some(t0));
            assert_eq!(exit(&mut owner, &tx, 2), Phase::Reenter);
            // A second instance of a daemon in place: back to Pending.
            owner.core.phase = Phase::Pending;
            owner.exit_read = Arc::default();
            launch_by_hand(&mut owner);
            owner.core.has_pid = true;
            owner.run_pid = Some(PidSlot::exited_for_test(Some(2)));
            tokio::time::advance(ms(10)).await;
            owner.step(&tx, Raw::Event(Event::Nothing));
            assert_eq!(owner.exit_learned_at, Some(t0 + ms(10)));
            owner.step(&tx, Raw::RunTimeout(t0 + ms(5)));
            assert!(!owner.core.timed_out_at_exit);
        }

        /// While the instance runs, a timer that fires is the timeout's
        /// failure, whatever the read's instants say (there are none yet).
        #[tokio::test(start_paused = true)]
        async fn a_timeout_while_the_instance_runs_is_its_failure() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            owner.step(&tx, Raw::RunTimeout(tokio::time::Instant::now()));
            assert_eq!(owner.core.phase, Phase::Failing);
            assert!(!owner.exit_read.end.is_cancelled());
        }

        /// The probe had succeeded when the exit was taken: relaunched in
        /// place, not re-entered, and the probe is not taken twice.
        #[tokio::test]
        async fn a_completed_probe_taken_with_the_exit_counts() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            completed_probe(&mut owner);
            assert_eq!(exit(&mut owner, &tx, 1), Phase::Paused);
            assert!(owner.core.ready_since_entry && owner.core.was_ready);
            assert!(owner.probe.is_none() && owner.stopped_probe.is_none());
        }

        /// The probe had succeeded when an `openjd_fail` was taken: that
        /// instance is relaunched in place in any case, and the success
        /// makes the next one, which exits before it is READY, a relaunch
        /// in place too.
        #[tokio::test]
        async fn a_completed_probe_taken_with_an_openjd_fail_counts_for_the_next_instance() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 2);
            completed_probe(&mut owner);
            owner.step(
                &tx,
                Raw::Messages(vec![ActionMessage::Fail("broken".into())]),
            );
            assert_eq!(owner.core.phase, Phase::Failing);
            assert!(owner.core.ready_since_entry);
            assert_eq!(exit(&mut owner, &tx, 1), Phase::Paused);
            owner.step(&tx, Raw::Event(Event::PauseEnded));
            launch_by_hand(&mut owner);
            assert_eq!(exit(&mut owner, &tx, 1), Phase::Paused);
        }

        /// A probe still running when probing stops is dropped: the
        /// instance, never READY, is re-entered.
        #[tokio::test]
        async fn a_probe_still_running_at_the_exit_is_dropped() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            owner.probe = Some(Box::pin(std::future::pending()));
            assert_eq!(exit(&mut owner, &tx, 1), Phase::Reenter);
            assert!(owner.probe.is_none() && !owner.core.ready_since_entry);
        }

        /// A probe success taken after probing stopped (here, once an
        /// `openjd_fail` canceled the instance), as the step after
        /// `Act::StopProbing` takes one, makes nothing READY and counts for
        /// item 4's re-entry test.
        #[tokio::test]
        async fn a_late_probe_success_is_a_ready_signal() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            owner.step(
                &tx,
                Raw::Messages(vec![ActionMessage::Fail("broken".into())]),
            );
            assert!(!owner.core.ready_since_entry);
            owner.step(&tx, Raw::Probe(ProbeResult::Ok));
            assert_eq!(owner.core.phase, Phase::Failing);
            assert!(owner.core.ready_since_entry && !owner.core.was_ready);
        }

        /// A `TCP_CONNECT` probe the owner has started but not yet polled
        /// when it stops probing, at the exit or at the start of the exit
        /// once READY, never connects: looking at its result starts no work.
        #[tokio::test]
        async fn a_tcp_probe_not_yet_polled_does_not_connect_after_the_stop() {
            for begin_exit in [false, true] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let dir = tempfile::tempdir().unwrap();
                let session = crate::Session::new_for_test(dir.path().to_path_buf());
                let (mut owner, tx) = probing_owner_with(&session, 1, tcp_plan(port));
                if begin_exit {
                    owner.step(&tx, Raw::Probe(ProbeResult::Ok));
                    assert_eq!(owner.core.phase, Phase::Ready);
                }
                owner.step(&tx, Raw::ProbeDue);
                assert!(owner.probe.is_some());
                if begin_exit {
                    owner.step(&tx, Raw::Event(Event::BeginExit));
                    assert_eq!(owner.core.phase, Phase::Stopping);
                } else {
                    assert_eq!(exit(&mut owner, &tx, 1), Phase::Reenter);
                }
                assert!(owner.probe.is_none());
                let accepted =
                    tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
                assert!(
                    accepted.is_err(),
                    "begin_exit {begin_exit}: connected after the stop"
                );
            }
        }

        /// A `TCP_CONNECT` probe that has connected when the exit is taken
        /// counts, as a `COMMAND` probe's success does.
        #[tokio::test]
        async fn a_completed_tcp_probe_taken_with_the_exit_counts() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner_with(&session, 1, tcp_plan(port));
            owner.step(&tx, Raw::ProbeDue);
            // The probe's task runs, and connects, while the test waits.
            let _accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("the probe's task never connected")
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(exit(&mut owner, &tx, 1), Phase::Paused);
            assert!(owner.core.ready_since_entry);
        }

        /// A `TCP_CONNECT` plan with one target, `port` on loopback.
        fn tcp_plan(port: u16) -> ProbePlan {
            ProbePlan::TcpConnect {
                targets: vec![("main".into(), "127.0.0.1".into(), port)],
                readiness_interval: Duration::from_secs(1),
            }
        }

        /// Template Schemas §9.4 item 1: each probe the owner starts, at a
        /// `ProbeDue` or at `Act::StartProbing`, gets the phase from the
        /// owner's own state, so a `TCP_CONNECT` probe is bounded by
        /// `readinessIntervalSeconds` (3 s) before READY and by
        /// `healthIntervalSeconds` (7 s) once READY, also after a failed
        /// probe below `failureThreshold` (2), and by the readiness interval
        /// again for the next instance. The test reads the phase each start
        /// passed to `owner_probe` (on the test's thread: the test is on a
        /// current-thread runtime). The probes target a port that refuses.
        #[tokio::test]
        async fn each_probe_start_gets_the_phase_from_the_owner_s_state() {
            let reserved = tokio::net::TcpSocket::new_v4().unwrap();
            reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let port = reserved.local_addr().unwrap().port();
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner_with(
                &session,
                1,
                ProbePlan::TcpConnect {
                    targets: vec![("main".into(), "127.0.0.1".into(), port)],
                    readiness_interval: Duration::from_secs(3),
                },
            );
            owner.spec.plan.health_interval = Some(Duration::from_secs(7));
            owner.spec.plan.failure_threshold = 2;
            // The bound of the probe the owner started last.
            let started = |owner: &DaemonOwner| {
                let ready = LAST_OWNER_PROBE_READY.take().expect("a probe started");
                crate::service_session::tcp_probe_bound(&owner.spec.plan, ready)
            };
            // Before READY.
            owner.act(Act::StartProbing);
            assert_eq!(started(&owner), Duration::from_secs(3));
            owner.step(&tx, Raw::ProbeDue);
            assert_eq!(started(&owner), Duration::from_secs(3));
            // READY.
            owner.step(&tx, Raw::Probe(ProbeResult::Ok));
            assert_eq!(owner.core.phase, Phase::Ready);
            owner.step(&tx, Raw::ProbeDue);
            assert_eq!(started(&owner), Duration::from_secs(7));
            // READY after a failed probe below the threshold.
            owner.step(&tx, Raw::Probe(ProbeResult::Failed("refused".into())));
            assert_eq!(owner.core.phase, Phase::Ready);
            assert_eq!(owner.health, HealthPhase::Ready { failed_probes: 1 });
            owner.step(&tx, Raw::ProbeDue);
            assert_eq!(started(&owner), Duration::from_secs(7));
            // The next instance (a relaunch in place, the instance having
            // been READY), once its process has spawned, as `spawn_reader`
            // leaves the owner.
            assert_eq!(exit(&mut owner, &tx, 1), Phase::Paused);
            owner.health = HealthPhase::Pending;
            owner.act(Act::StartProbing);
            assert_eq!(started(&owner), Duration::from_secs(3));
        }

        /// A step that stops probing twice, a stop after `kill_now` (which
        /// applies the stop and then the event's own), keeps the success
        /// the first took.
        #[tokio::test]
        async fn a_second_stop_in_one_step_keeps_the_completed_probe() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            completed_probe(&mut owner);
            owner.killed.store(true, Ordering::Release);
            owner.step(&tx, Raw::Event(Event::Stop));
            assert_eq!(owner.core.phase, Phase::Stopping);
            assert!(owner.core.ready_since_entry);
        }

        /// A failed probe taken at the exit decides nothing.
        #[tokio::test]
        async fn a_completed_failed_probe_at_the_exit_decides_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            owner.probe = Some(Box::pin(std::future::ready(ProbeResult::Failed(
                "no".into(),
            ))));
            assert_eq!(exit(&mut owner, &tx, 1), Phase::Reenter);
        }

        /// The probe had succeeded when the owner, which had spent its
        /// task's cooperative budget on the events of the same poll, took an
        /// `openjd_fail`: the success is still taken.
        #[tokio::test]
        async fn a_completed_probe_counts_when_the_budget_is_spent() {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::Session::new_for_test(dir.path().to_path_buf());
            let (mut owner, tx) = probing_owner(&session, 1);
            let (sent, result) = tokio::sync::oneshot::channel();
            sent.send(ProbeResult::Ok).unwrap();
            owner.probe = Some(Box::pin(async move { result.await.unwrap() }));
            while tokio::task::coop::has_budget_remaining() {
                tokio::task::consume_budget().await;
            }
            owner.step(
                &tx,
                Raw::Messages(vec![ActionMessage::Fail("broken".into())]),
            );
            assert!(owner.core.ready_since_entry);
        }

        /// An event the owner takes while the instance runs, which changes
        /// nothing before READY: a progress message (taken through the
        /// health tracker, which a daemon's does not honor) or a heartbeat
        /// timer.
        fn other(n: u8) -> Raw {
            if n.is_multiple_of(2) {
                Raw::Messages(vec![ActionMessage::Progress(f64::from(n))])
            } else {
                Raw::HeartbeatDue
            }
        }

        /// How the first instance ends: its exit; an `openjd_fail`, then its
        /// exit; or its readiness deadline, then its exit.
        #[derive(Debug, Clone, Copy)]
        enum End {
            Exit,
            FailLine,
            Deadline,
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            /// Item 4's re-entry decision, for the instance whose probe
            /// succeeded and for a later instance that exits before it is
            /// READY, does not depend on where the success falls: taken
            /// alone after `at` of the `others` events, or waiting (`at` =
            /// `others.len()`) when the first event of the instance's end
            /// is taken in the same poll. As in `DaemonOwner::run`, the
            /// owner looks at the probe before it takes a readiness
            /// deadline, so a success waiting then is taken first.
            #[test]
            fn the_reentry_decision_does_not_depend_on_where_a_probe_success_falls(
                others in proptest::collection::vec(any::<u8>(), 0..4),
                at in 0usize..6,
                end in prop_oneof![Just(End::Exit), Just(End::FailLine), Just(End::Deadline)],
            ) {
                let at = at.min(others.len());
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    let dir = tempfile::tempdir().unwrap();
                    let session = crate::Session::new_for_test(dir.path().to_path_buf());
                    let (mut owner, tx) = probing_owner(&session, 2);
                    for (i, n) in others.iter().enumerate() {
                        if i == at {
                            owner.step(&tx, Raw::Probe(ProbeResult::Ok));
                        }
                        owner.step(&tx, other(*n));
                    }
                    if at == others.len() {
                        completed_probe(&mut owner);
                    }
                    let ended = Raw::Reader(ReaderEvent::Ended(ReaderEnd {
                        exit_code: Some(1),
                        failed_to_run: None,
                    }));
                    let first = match end {
                        End::Exit => ended,
                        End::FailLine => Raw::Messages(vec![ActionMessage::Fail("broken".into())]),
                        End::Deadline => Raw::Deadline,
                    };
                    let exits_later = !matches!(end, End::Exit);
                    if matches!(first, Raw::Deadline) {
                        if let Some(outcome) = take_ready_probe(&mut owner.probe) {
                            owner.step(&tx, Raw::Probe(outcome));
                        }
                    }
                    owner.step(&tx, first);
                    if exits_later {
                        owner.step(
                            &tx,
                            Raw::Reader(ReaderEvent::Ended(ReaderEnd {
                                exit_code: Some(1),
                                failed_to_run: None,
                            })),
                        );
                    }
                    owner.step(&tx, Raw::Event(Event::CheckEnded));
                    owner.step(&tx, Raw::Event(Event::DrainEnded));
                    prop_assert_eq!(owner.core.phase, Phase::Paused, "the instance whose probe succeeded");
                    owner.step(&tx, Raw::Event(Event::PauseEnded));
                    launch_by_hand(&mut owner);
                    let second = exit(&mut owner, &tx, 1);
                    prop_assert_eq!(second, Phase::Paused, "a later instance never READY");
                    Ok(())
                })?;
            }
        }
    }

    mod property {
        use super::*;
        use proptest::prelude::*;

        fn is_failed(s: &Supervision) -> bool {
            matches!(s, Supervision::Failed { .. })
        }

        fn event(n: u8) -> Event {
            match n % 20 {
                0 => Event::Nothing,
                1 => Event::Launch {
                    has_pid: true,
                    has_check: n.is_multiple_of(3),
                },
                2 => Event::LaunchFailed("could not".into()),
                3 => Event::EarlierFailed,
                4 => Event::Spawned,
                5 => Event::BecameReady,
                6 => Event::ReadySignal,
                7 => Event::Unhealthy("sick".into()),
                8 => Event::FailLine("broken".into()),
                9 => Event::ReadinessDeadline("slow".into()),
                10 => Event::RunTimeout,
                11 => Event::ReaderEnded(ReaderEnd {
                    exit_code: Some(1),
                    failed_to_run: None,
                }),
                12 => Event::CheckEnded,
                13 => Event::DrainEnded,
                14 => Event::PauseEnded,
                15 => Event::BeginExit,
                16 => Event::Stop,
                17 => Event::Kill,
                18 => Event::KillDeadline,
                _ => Event::SessionCancel,
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(2000))]

            /// The owner's invariants on every prefix of a sequence of
            /// events, with the kernel's answer turning to "exited" at a
            /// random step of each instance; and a reader's `effective`
            /// answer before each step equal to the owner's next state.
            #[test]
            fn the_owner_keeps_its_invariants(
                max_restarts in 0u64..3,
                declares_ports: bool,
                used in 0u64..3,
                steps in proptest::collection::vec((any::<u8>(), any::<bool>(), any::<bool>()), 1..80),
            ) {
                let used = used.min(max_restarts);
                let mut c = Core::new(RUN, max_restarts, declares_ports, used);
                let mut exited = false;
                let mut signaled_ready = false;
                for (n, exit_now, killed) in steps {
                    // `kill_now` sets the mark at most once, and never
                    // clears it.
                    let killed = c.killed || (killed && n.is_multiple_of(7));
                    let ev = event(n);
                    if matches!(ev, Event::Launch { .. }) && c.phase == Phase::Pending {
                        exited = false;
                    }
                    if exit_now && c.launches > 0 {
                        exited = true;
                    }
                    let exit = exited.then_some(Some(1));
                    let before = c.clone();
                    // A reader's answer before the step: the owner's state
                    // after the same kernel answer.
                    let snap = DaemonSnapshot { epoch: 0, core: before.clone(), pid: None };
                    let read = effective(&snap, killed, false, exit);
                    c.killed = killed;
                    let mut after_exit = c.clone();
                    let _ = after_exit.step(Event::Nothing, exit);
                    prop_assert_eq!(&read, &after_exit.state());
                    // A reader that has asked for the start of the exit
                    // reads what the owner decides when it takes it.
                    let asked = effective(&snap, killed, true, exit);
                    let mut after_begin = c.clone();
                    let event = if after_begin.exit_began { Event::Nothing } else { Event::BeginExit };
                    let _ = after_begin.step(event, exit);
                    prop_assert_eq!(&asked, &after_begin.state());
                    let _ = c.step(ev.clone(), exit);
                    // Nothing READY once the kernel says the instance has
                    // exited.
                    if exited && c.has_pid {
                        prop_assert_ne!(c.phase, Phase::Ready);
                    }
                    // Failed is never left; Reenter only for Stopping.
                    if before.phase == Phase::Failed {
                        prop_assert_eq!(c.phase, Phase::Failed);
                    }
                    if before.phase == Phase::Reenter {
                        prop_assert!(matches!(c.phase, Phase::Reenter | Phase::Stopping));
                    }
                    // Every launch passes through Pending, and none follows
                    // the start of the exit.
                    if c.launches > before.launches {
                        prop_assert_eq!(before.phase, Phase::Pending);
                        prop_assert!(!before.exit_began);
                    }
                    if c.phase == Phase::Launching {
                        prop_assert!(!c.exit_began);
                    }
                    // FAILED exactly when a failure finds no restart left.
                    if c.phase == Phase::Failed && before.phase != Phase::Failed {
                        prop_assert_eq!(c.restarts_used, max_restarts);
                        prop_assert!(!c.killed);
                    }
                    prop_assert!(c.restarts_used <= max_restarts);
                    // Reenter only with ports and no READY since entry, and
                    // never once any ready signal has been taken since a
                    // launch, in whatever phase it was read (item 4).
                    signaled_ready |= (ev == Event::ReadySignal && before.launches > 0)
                        || (ev == Event::BecameReady && before.phase == Phase::Probing);
                    if c.phase == Phase::Reenter && before.phase != Phase::Reenter {
                        prop_assert!(declares_ports && !c.ready_since_entry && !c.was_ready);
                        prop_assert!(!signaled_ready, "re-entered after a ready signal");
                    }
                    // A reader's answer matches what the owner published,
                    // except that a control event in the same step turns
                    // Unready or Reenter into Stopping.
                    let published = c.state();
                    let control = matches!(
                        ev,
                        Event::BeginExit | Event::Stop | Event::Kill | Event::SessionCancel
                            | Event::EarlierFailed
                    );
                    if read != published && !control {
                        // The event itself decided something new.
                        prop_assert!(!is_failed(&read) || is_failed(&published));
                    }
                    if is_failed(&read) {
                        prop_assert!(is_failed(&published));
                    }
                }
                // From any phase, the stop and the ends of what runs end the
                // owner's task.
                c.step(Event::Stop, None);
                c.step(Event::Nothing, Some(Some(1)));
                c.step(Event::ReaderEnded(ReaderEnd { exit_code: Some(1), failed_to_run: None }), None);
                c.step(Event::CheckEnded, None);
                c.step(Event::DrainEnded, None);
                prop_assert!(c.finished, "{:?}", c.phase);
            }
        }
    }
}
