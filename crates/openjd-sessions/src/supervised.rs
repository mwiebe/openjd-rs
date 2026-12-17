// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The supervision of a long-lived action: the background driver of one
//! instance of a Service's `onRun` (RFC 0009), its health check in both
//! phases (`TCP_CONNECT`, `STDOUT`, and `COMMAND`, whose `onHealthCheck`
//! runs in a second action slot under the rules of Template Schemas
//! §9.7.1), and the cancelation of the instance when it becomes UNHEALTHY or
//! reports `openjd_fail`. [`crate::service_session`] launches one driver per
//! `onRun` instance.
//!
//! See `specs/sessions/service-session.md`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openjd_expr::function_library::FunctionLibrary;
use openjd_model::job::Action;
use openjd_model::symbol_table::SymbolTable;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::action::{ActionMessage, ActionState};
use crate::logging::{LogContent, LogTag};
use crate::runner::ScriptRunnerBase;
use crate::service_session::{
    ServiceHealth, ServiceRunExit, ServiceUnhealthy, SERVICE_DEFAULT_NOTIFY_PERIOD,
    SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT,
};
use crate::session::{ActionCancelSlot, ActionStatusFields, SessionCancelHandle, SharedCallback};
use crate::{session_log, session_tagged_log};

/// Bound on one `TCP_CONNECT` attempt so an unresponsive address cannot
/// stall the probe loop past the ready timeout (or, after READY, past the
/// health interval).
pub(crate) const TCP_PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// The health check to apply to a launched instance, with the
/// `TCP_CONNECT` targets resolved against the endpoint assignment.
#[derive(Debug, Clone)]
pub(crate) struct HealthPlan {
    pub(crate) probe: ProbePlan,
    /// `readinessTimeoutSeconds`, measured from launch.
    pub(crate) readiness_timeout: Duration,
    /// `healthIntervalSeconds`: the pause between the end of one probe and
    /// the start of the next after READY. `None` for a `STDOUT` check
    /// without a heartbeat: the instance is not monitored after READY.
    pub(crate) health_interval: Option<Duration>,
    /// `failureThreshold`.
    pub(crate) failure_threshold: u64,
}

/// The probe mechanism of a [`HealthPlan`].
#[derive(Debug, Clone)]
pub(crate) enum ProbePlan {
    TcpConnect {
        /// `(port name, address to connect to, port)` for each probed port.
        targets: Vec<(String, String, u16)>,
        /// `readinessIntervalSeconds`.
        readiness_interval: Duration,
    },
    Stdout,
    Command {
        /// `readinessIntervalSeconds`: the pause between the end of one
        /// `onHealthCheck` invocation and the start of the next before READY.
        readiness_interval: Duration,
    },
}

impl HealthPlan {
    fn type_name(&self) -> &'static str {
        match self.probe {
            ProbePlan::TcpConnect { .. } => "TCP_CONNECT",
            ProbePlan::Stdout => "STDOUT",
            ProbePlan::Command { .. } => "COMMAND",
        }
    }

    /// The pause between probes before READY; `None` for `STDOUT`, whose
    /// ready line arrives when it arrives.
    fn readiness_interval(&self) -> Option<Duration> {
        match self.probe {
            ProbePlan::TcpConnect {
                readiness_interval, ..
            }
            | ProbePlan::Command { readiness_interval } => Some(readiness_interval),
            ProbePlan::Stdout => None,
        }
    }

    /// One line describing the plan for the launch log.
    pub(crate) fn describe(&self) -> String {
        let mut s = format!(
            "Health check: {} (readinessTimeoutSeconds {}",
            self.type_name(),
            self.readiness_timeout.as_secs()
        );
        if let Some(i) = self.readiness_interval() {
            s.push_str(&format!(", readinessIntervalSeconds {}", i.as_secs()));
        }
        match self.health_interval {
            Some(i) => s.push_str(&format!(
                ", healthIntervalSeconds {}, failureThreshold {})",
                i.as_secs(),
                self.failure_threshold
            )),
            None => s.push_str(", no heartbeat after READY)"),
        }
        s
    }
}

/// Everything the background `onRun` driver owns.
pub(crate) struct RunDriverInputs {
    pub(crate) session_id: String,
    /// What the supervised action belongs to, as the log names it:
    /// `Service 'Name'`, or `Environment 'Name' daemon`.
    pub(crate) subject: String,
    /// The tag of the driver's own per-probe lines, after the Session's:
    /// `None` for a Service's `onRun`, whose lines a merged log attributes
    /// by the Session tag; the daemon's `<Environment> <action>` tag for a
    /// daemon, every line of which is tagged (Template Schemas §4.6 item 8).
    pub(crate) probe_tag: Option<String>,
    /// Whether `openjd_progress` and `openjd_status` set the action's
    /// status: `true` for a Service's `onRun`, `false` for a daemon, whose
    /// messages of these kinds are ignored (§4.6 item 7).
    pub(crate) honor_status_messages: bool,
    /// Why an environment-variable message from the action is ignored, for
    /// its log line.
    pub(crate) env_message_note: &'static str,
    /// The Session's log tag (`SessionConfig::log_tag`), prefixed to the
    /// health probe lines so a consumer merging Sessions' logs can show a
    /// Service's probe timeline attributed.
    pub(crate) session_tag: Option<String>,
    pub(crate) runner: ScriptRunnerBase,
    /// The name of the action that runs as `onRun` (`onRun`, or
    /// `onWrapServiceRun` when wrapped).
    pub(crate) action_name: &'static str,
    pub(crate) action: Action,
    pub(crate) symtab: Box<SymbolTable>,
    pub(crate) library: Arc<FunctionLibrary>,
    pub(crate) env_vars: HashMap<String, Option<String>>,
    pub(crate) plan: HealthPlan,
    pub(crate) status: Arc<Mutex<ActionStatusFields>>,
    pub(crate) callback: Option<SharedCallback>,
    pub(crate) health_tx: watch::Sender<ServiceHealth>,
    pub(crate) exit_tx: watch::Sender<Option<ServiceRunExit>>,
    pub(crate) message_tx: mpsc::UnboundedSender<ActionMessage>,
    pub(crate) message_rx: mpsc::UnboundedReceiver<ActionMessage>,
    pub(crate) cancel_requested: Arc<AtomicBool>,
    /// Cancels `onRun` with its own cancelation method when the instance
    /// becomes UNHEALTHY ("Service failure and restart" step 2).
    pub(crate) cancel_handle: SessionCancelHandle,
    /// The `onHealthCheck` driver's inputs, for a `COMMAND` health check.
    /// The `onRun` driver spawns it, requests one invocation per probe,
    /// decides READY and UNHEALTHY from the results, and stops it
    /// (`check_stop`) when probing ends: on the ready timeout, on
    /// UNHEALTHY, and when `onRun` exits.
    pub(crate) check: Option<CheckDriverInputs>,
    pub(crate) check_stop: CancellationToken,
    /// Ends probing without ending the action: once it fires, no probe
    /// result, readiness line, heartbeat deadline, readiness timeout or
    /// `openjd_fail` line decides anything, and the `onHealthCheck` driver
    /// is stopped, while the action runs on until it exits or is canceled.
    /// A daemon's supervisor fires it when the Session begins to exit the
    /// daemon's Environment (§4.6 item 6); a Service Session never does.
    pub(crate) probe_stop: CancellationToken,
    /// RFC 0014 (Template Schemas §4.6 item 11): for a Service's `onRun`,
    /// the Session's record of the first daemon that became FAILED,
    /// `(Environment, reason)`. Once it holds one, the instance has failed:
    /// the driver publishes [`ServiceHealth::DaemonFailed`], stops probing
    /// and cancels the action, as on UNHEALTHY. `None` for a daemon.
    pub(crate) daemon_failure: Option<watch::Receiver<Option<(String, String)>>>,
    /// Where an `openjd_redacted_env` value is put the moment it is read,
    /// for a caller that redacts it from later output while the action
    /// still runs: a daemon's supervisor (RFC 0014). `None` for a Service,
    /// whose values the Session takes when `onRun` exits.
    pub(crate) redaction_sink: Option<crate::action_filter::LiveRedactions>,
    /// Return without waiting for the `onHealthCheck` driver, handing its
    /// task back in [`RunDriverOutput::check_join`]: `true` for a daemon
    /// (RFC 0014), whose supervisor decides on the exit at once and waits
    /// for the check only where an order needs it (before a relaunch, and
    /// before the Environment's onExit). `false` for a Service, whose exit is
    /// published only once the check has stopped (§9.7.1 rule 5).
    pub(crate) defer_check_join: bool,
}

/// Everything the `onHealthCheck` driver owns — the second action slot of a
/// Service Session (Template Schemas §9.7.1).
pub(crate) struct CheckDriverInputs {
    pub(crate) session_id: String,
    /// As [`RunDriverInputs::subject`].
    pub(crate) subject: String,
    /// The Session's log tag (`SessionConfig::log_tag`), prefixed to every
    /// process-control line of the driver ahead of the action tag.
    pub(crate) session_tag: Option<String>,
    /// A runner with its own cross-user helper (when the Session is
    /// cross-user) and `action_tag` set to `action_name`, so every log
    /// record of the check is attributed to it (rule 3).
    pub(crate) runner: ScriptRunnerBase,
    /// `onHealthCheck`, or `onWrapServiceHealthCheck` when wrapped.
    pub(crate) action_name: &'static str,
    pub(crate) action: Action,
    pub(crate) symtab: Box<SymbolTable>,
    pub(crate) library: Arc<FunctionLibrary>,
    pub(crate) env_vars: HashMap<String, Option<String>>,
    /// The check's own cancel slot: the invocation in flight is canceled
    /// through it with the action's own cancelation method.
    pub(crate) slot: ActionCancelSlot,
    /// The cancel-pipe writer and auth token of the check's own cross-user
    /// helper, for the slot's cancel handle.
    pub(crate) handle_route: Option<(Arc<std::fs::File>, String)>,
    /// Parent of each invocation's cancel token (a child of the caller's
    /// external token, when one was given).
    pub(crate) parent_token: CancellationToken,
    /// See [`RunDriverInputs::redaction_sink`].
    pub(crate) redaction_sink: Option<crate::action_filter::LiveRedactions>,
}

/// What the `onHealthCheck` driver hands back when it stops.
pub(crate) struct CheckDriverOutput {
    /// Values from `openjd_redacted_env` lines on the check's stdout: the
    /// directive is ignored (rule 2) but the value is still redacted from
    /// every later line of the Session.
    pub(crate) redacted_values: Vec<String>,
}

/// One probe request to the `onHealthCheck` driver: the sender the
/// invocation's result is reported on.
pub(crate) type ProbeRequest = tokio::sync::oneshot::Sender<ProbeResult>;

/// The result of one health-check probe, whichever mechanism produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeResult {
    /// The probe succeeded.
    Ok,
    /// The probe failed; the text says how, for the log and for
    /// [`ServiceUnhealthy::last_failure`].
    Failed(String),
}

/// What the driver hands back when `onRun` has exited.
pub(crate) struct RunDriverOutput {
    pub(crate) runner: ScriptRunnerBase,
    /// Values from `openjd_redacted_env` lines on `onRun`'s stdout. The
    /// env-var effect is ignored (RFC 0009), but the value is still redacted
    /// from every later line of the Session.
    pub(crate) redacted_values: Vec<String>,
    /// With [`RunDriverInputs::defer_check_join`]: the `onHealthCheck`
    /// driver's task, which has been told to stop (an invocation in flight
    /// is being canceled with its own cancelation method) and which the
    /// caller must await before it runs the action or its Environment's
    /// onExit. Its redacted values go to the redaction sink, not here.
    pub(crate) check_join: Option<tokio::task::JoinHandle<CheckDriverOutput>>,
}

pub(crate) fn format_exit_code(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exit code: {c}"),
        None => "exit code: N/A".to_string(),
    }
}

pub(crate) fn log_env_message_ignored(
    session_id: &str,
    subject: &str,
    phase: &str,
    what: &str,
    note: &str,
) {
    session_log!(
        info,
        session_id,
        LogContent::PROCESS_CONTROL,
        "Ignoring {what} from {subject} {phase}: {note}"
    );
}

/// One `TCP_CONNECT` probe: connect to every target and close immediately.
/// `Ok` iff every connection succeeded; otherwise the first port that could
/// not be connected to, and why.
pub(crate) async fn tcp_probe(targets: &[(String, String, u16)]) -> ProbeResult {
    for (name, address, port) in targets {
        let connect = tokio::net::TcpStream::connect((address.as_str(), *port));
        // Joined for the message as §9.3 joins an address and a port: an
        // IPv6 literal in brackets.
        let endpoint = if address.contains(':') {
            format!("[{address}]:{port}")
        } else {
            format!("{address}:{port}")
        };
        match tokio::time::timeout(TCP_PROBE_CONNECT_TIMEOUT, connect).await {
            Ok(Ok(_stream)) => {}
            Ok(Err(e)) => {
                return ProbeResult::Failed(format!(
                    "TCP connect to port '{name}' ({endpoint}) failed: {e}"
                ));
            }
            Err(_) => {
                return ProbeResult::Failed(format!(
                    "TCP connect to port '{name}' ({endpoint}) timed out after {}s",
                    TCP_PROBE_CONNECT_TIMEOUT.as_secs()
                ));
            }
        }
    }
    ProbeResult::Ok
}

/// The health check's view of one `onRun` instance: which phase it is in
/// and how many consecutive probes have failed in phase 2. Owned by the
/// `onRun` driver, which also applies `onRun`'s `openjd_*` messages through
/// it (the `STDOUT` probe *is* a message).
pub(crate) struct HealthTracker<'a> {
    session_id: &'a str,
    subject: &'a str,
    /// The Session's log tag, for the per-probe lines.
    tag: LogTag<'a>,
    /// The name of the action running as `onRun` (`onRun`, or
    /// `onWrapServiceRun` when wrapped), for log lines.
    action_name: &'a str,
    /// The health check type, for log lines.
    check_type: &'static str,
    /// Whether `openjd_service_ready` is honored (type `STDOUT`).
    stdout_check: bool,
    /// See [`RunDriverInputs::honor_status_messages`].
    honor_status_messages: bool,
    /// See [`RunDriverInputs::env_message_note`].
    env_message_note: &'static str,
    failure_threshold: u64,
    status: &'a Arc<Mutex<ActionStatusFields>>,
    callback: Option<&'a SharedCallback>,
    health_tx: &'a watch::Sender<ServiceHealth>,
    phase: HealthPhase,
    /// See [`RunDriverInputs::redaction_sink`].
    redaction_sink: Option<&'a crate::action_filter::LiveRedactions>,
    /// Values from `openjd_redacted_env` lines; see [`RunDriverOutput`].
    redacted_values: Vec<String>,
}

/// Where the health check stands for the current instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HealthPhase {
    /// Phase 1: no probe has succeeded yet.
    Pending,
    /// Phase 2: READY, counting consecutive failures.
    Ready { failed_probes: u64 },
    /// Probing has stopped: the ready timeout elapsed, the instance became
    /// UNHEALTHY, or `onRun` exited.
    Stopped,
}

impl HealthTracker<'_> {
    fn lock_status(&self) -> std::sync::MutexGuard<'_, ActionStatusFields> {
        self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn notify(&self) {
        if let Some(cb) = self.callback {
            if let Some(snapshot) = self.lock_status().snapshot() {
                cb(self.session_id, &snapshot);
            }
        }
    }

    fn is_pending(&self) -> bool {
        self.phase == HealthPhase::Pending
    }

    /// Log one ignored `openjd_progress` or `openjd_status` line (see
    /// [`RunDriverInputs::honor_status_messages`]).
    fn log_status_message_ignored(&self, what: &str) {
        session_tagged_log!(
            info,
            self.session_id,
            self.tag,
            LogContent::PROCESS_CONTROL,
            "Ignoring {what} from {} {}: it reports no progress or status",
            self.subject,
            self.action_name
        );
    }

    fn is_ready(&self) -> bool {
        matches!(self.phase, HealthPhase::Ready { .. })
    }

    /// Phase 1 → 2: the first successful probe while `onRun` runs.
    fn set_ready(&mut self, message: Option<String>) {
        self.phase = HealthPhase::Ready { failed_probes: 0 };
        session_log!(
            info,
            self.session_id,
            LogContent::PROCESS_CONTROL,
            "{} is READY{}",
            self.subject,
            message
                .as_deref()
                .map(|m| format!(": {m}"))
                .unwrap_or_default()
        );
        let _ = self.health_tx.send(ServiceHealth::Ready {
            message,
            failed_probes: 0,
        });
    }

    /// Phase 1 ended without READY: `readinessTimeoutSeconds` elapsed.
    fn set_timed_out(&mut self, readiness_timeout: Duration) {
        self.phase = HealthPhase::Stopped;
        session_log!(
            error,
            self.session_id,
            LogContent::PROCESS_CONTROL,
            "{} did not become READY within {}s ({} health check)",
            self.subject,
            readiness_timeout.as_secs(),
            self.check_type
        );
        let _ = self.health_tx.send(ServiceHealth::TimedOut);
    }

    /// `onRun` exited while phase 1 was undecided.
    fn set_exited_before_ready(&mut self) {
        self.phase = HealthPhase::Stopped;
        session_log!(
            error,
            self.session_id,
            LogContent::PROCESS_CONTROL,
            "{} {} exited before becoming READY",
            self.subject,
            self.action_name
        );
        let _ = self.health_tx.send(ServiceHealth::ExitedBeforeReady);
    }

    /// `onRun` reported `openjd_fail`: probing stops and the instance is
    /// FAILED whatever its phase (published at once, so the scheduler sees
    /// it UNREADY before the canceled `onRun` has exited).
    fn set_reported_failure(&mut self, message: String) {
        self.phase = HealthPhase::Stopped;
        let _ = self.health_tx.send(ServiceHealth::Failed { message });
    }

    /// Apply a phase-2 probe result. Returns `Some` when the instance has
    /// just become UNHEALTHY (`failureThreshold` reached); the caller stops
    /// probing and cancels `onRun`.
    fn apply_health_probe(&mut self, result: ProbeResult) -> Option<ServiceUnhealthy> {
        let HealthPhase::Ready { failed_probes } = &mut self.phase else {
            return None;
        };
        match result {
            ProbeResult::Ok => {
                if *failed_probes > 0 {
                    session_tagged_log!(
                        info,
                        self.session_id,
                        self.tag,
                        LogContent::PROCESS_CONTROL,
                        "{} health probe ok; failure count reset from {}",
                        self.subject,
                        failed_probes
                    );
                    *failed_probes = 0;
                    self.publish_ready_count();
                } else {
                    // Every passing probe, at DEBUG: a TCP_CONNECT
                    // connection, a COMMAND exit 0, a STDOUT heartbeat line.
                    // A consumer that wants the probe timeline (`openjd run
                    // --verbose`) prints these; the default log does not.
                    session_tagged_log!(
                        debug,
                        self.session_id,
                        self.tag,
                        LogContent::PROCESS_CONTROL,
                        "{} health probe ok",
                        self.subject
                    );
                }
                None
            }
            ProbeResult::Failed(detail) => {
                *failed_probes += 1;
                let count = *failed_probes;
                if count >= self.failure_threshold {
                    let unhealthy = ServiceUnhealthy {
                        failed_probes: count,
                        failure_threshold: self.failure_threshold,
                        last_failure: detail,
                    };
                    session_log!(
                        error,
                        self.session_id,
                        LogContent::PROCESS_CONTROL,
                        "{} is UNHEALTHY: {unhealthy}",
                        self.subject
                    );
                    self.phase = HealthPhase::Stopped;
                    let _ = self
                        .health_tx
                        .send(ServiceHealth::Unhealthy(unhealthy.clone()));
                    Some(unhealthy)
                } else {
                    session_tagged_log!(
                        warn,
                        self.session_id,
                        self.tag,
                        LogContent::PROCESS_CONTROL,
                        "{} health probe failed ({count} of {}): {detail}",
                        self.subject,
                        self.failure_threshold
                    );
                    self.publish_ready_count();
                    None
                }
            }
        }
    }

    /// Re-send `Ready` with the current failure count, keeping the message.
    fn publish_ready_count(&self) {
        let HealthPhase::Ready { failed_probes } = self.phase else {
            return;
        };
        self.health_tx.send_modify(|h| {
            if let ServiceHealth::Ready {
                failed_probes: count,
                ..
            } = h
            {
                *count = failed_probes;
            }
        });
    }

    /// Stop probing because `onRun` exited (constraint 10): a phase-1
    /// instance has failed; a phase-2 instance is simply no longer probed.
    fn stop_for_exit(&mut self) {
        if self.is_pending() {
            self.set_exited_before_ready();
        } else {
            self.phase = HealthPhase::Stopped;
        }
    }

    /// Apply one `onRun` message. `running` is false for messages drained
    /// after `onRun` exited, which cannot make the instance READY or count
    /// as a heartbeat. Returns what the driver must act on: a heartbeat (an
    /// honored `openjd_service_ready` line, the `STDOUT` probe, so the driver
    /// re-arms its timer) or a reported failure (an `openjd_fail` line —
    /// Template Schemas §9.7: an instance failure in itself, on which the
    /// driver cancels `onRun` if it still runs).
    fn apply(&mut self, msg: ActionMessage, running: bool) -> Applied {
        let mut applied = Applied::Nothing;
        match msg {
            ActionMessage::Progress(v) if self.honor_status_messages => {
                self.lock_status().progress = Some(v);
            }
            ActionMessage::Status(s) if self.honor_status_messages => {
                self.lock_status().status_message = Some(s);
            }
            ActionMessage::Progress(_) => self.log_status_message_ignored("openjd_progress"),
            ActionMessage::Status(_) => self.log_status_message_ignored("openjd_status"),
            ActionMessage::Fail(s) => {
                self.lock_status().fail_message = Some(s.clone());
                // Reported whether or not onRun is still running: a line
                // drained after the exit is the same verdict, with nothing
                // left to cancel (the driver decides what to do with it).
                applied = Applied::ReportedFailure(s);
            }
            ActionMessage::ServiceReady(message) => {
                if !self.stdout_check {
                    session_log!(
                        info,
                        self.session_id,
                        LogContent::PROCESS_CONTROL,
                        "Ignoring openjd_service_ready from {} {}: its health check type is {}",
                        self.subject,
                        self.action_name,
                        self.check_type
                    );
                } else if running {
                    if self.is_pending() {
                        self.set_ready(Some(message));
                    } else if self.is_ready() {
                        // After READY the line is a heartbeat (when the
                        // check gives healthIntervalSeconds) and has no
                        // other effect.
                        self.apply_health_probe(ProbeResult::Ok);
                    }
                    applied = Applied::Heartbeat;
                }
            }
            ActionMessage::SetEnv { .. } => {
                log_env_message_ignored(
                    self.session_id,
                    self.subject,
                    self.action_name,
                    "openjd_env",
                    self.env_message_note,
                );
            }
            ActionMessage::UnsetEnv { .. } => {
                log_env_message_ignored(
                    self.session_id,
                    self.subject,
                    self.action_name,
                    "openjd_unset_env",
                    self.env_message_note,
                );
            }
            ActionMessage::RedactedEnv { value, .. } => {
                log_env_message_ignored(
                    self.session_id,
                    self.subject,
                    self.action_name,
                    "openjd_redacted_env",
                    self.env_message_note,
                );
                if let Some(sink) = self.redaction_sink {
                    sink.lock().unwrap_or_else(|p| p.into_inner()).push(value);
                } else {
                    self.redacted_values.push(value);
                }
            }
            ActionMessage::CancelMarkFailed { .. } => {
                log_env_message_ignored(
                    self.session_id,
                    self.subject,
                    self.action_name,
                    "malformed openjd env",
                    self.env_message_note,
                );
            }
        }
        self.notify();
        applied
    }
}

/// What [`HealthTracker::apply`] saw in an `onRun` message that the driver
/// must act on.
pub(crate) enum Applied {
    Nothing,
    /// An honored `openjd_service_ready` line: re-arm the heartbeat timer.
    Heartbeat,
    /// An `openjd_fail` line while `onRun` runs: cancel `onRun`, the
    /// message is the instance failure's reason.
    ReportedFailure(String),
}

/// Resolves with the first daemon failure of the Session, `(Environment,
/// reason)`, or `None` once no failure can come (see
/// [`RunDriverInputs::daemon_failure`]).
type DaemonFailureFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<(String, String)>> + Send>>;

pub(crate) type ProbeFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = ProbeResult> + Send>>;

/// Start one probe of the plan's mechanism: a `TCP_CONNECT` round, or one
/// `onHealthCheck` invocation requested from the check driver (whose result
/// is `Failed` if the driver has stopped). Never called for `STDOUT`.
pub(crate) fn start_probe(
    probe: &ProbePlan,
    request_tx: Option<&mpsc::UnboundedSender<ProbeRequest>>,
) -> ProbeFuture {
    match probe {
        ProbePlan::TcpConnect { targets, .. } => {
            let t = targets.clone();
            Box::pin(async move { tcp_probe(&t).await })
        }
        ProbePlan::Command { .. } => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let sent = request_tx.is_some_and(|req| req.send(tx).is_ok());
            Box::pin(async move {
                if !sent {
                    return ProbeResult::Failed("the health check driver has stopped".into());
                }
                rx.await.unwrap_or_else(|_| {
                    ProbeResult::Failed("the health check invocation was canceled".into())
                })
            })
        }
        ProbePlan::Stdout => Box::pin(async {
            ProbeResult::Failed("a STDOUT health check has no probe to run".into())
        }),
    }
}

/// The background driver of one `onRun` instance: runs the action, applies
/// its `openjd_*` messages, runs the health check against it in both
/// phases (spawning and stopping the `onHealthCheck` driver for a `COMMAND`
/// check), cancels `onRun` on UNHEALTHY, and publishes health and exit.
pub(crate) async fn drive_run(inputs: RunDriverInputs) -> RunDriverOutput {
    let RunDriverInputs {
        session_id,
        subject,
        probe_tag,
        honor_status_messages,
        env_message_note,
        session_tag,
        mut runner,
        action_name,
        action,
        symtab,
        library,
        env_vars,
        plan,
        status,
        callback,
        health_tx,
        exit_tx,
        message_tx,
        mut message_rx,
        cancel_requested,
        cancel_handle,
        check,
        check_stop,
        probe_stop,
        daemon_failure,
        redaction_sink,
        defer_check_join,
    } = inputs;
    // A daemon's: polled last, with its exit asked of the kernel.
    let run_last = defer_check_join;
    // For a daemon (RFC 0014): whether its process has exited, asked of the
    // kernel at a decision that holds only while it runs (READY from a
    // probe, a readiness timeout, a missed heartbeat), so a decision taken
    // at the same poll
    // as the run's end is not taken when the exit came first; the run's
    // end, which follows, decides. Always `false` for a Service's onRun,
    // which records no pid and keeps its order.
    let pid_slot = runner.pid_slot.clone().filter(|_| run_last);
    let has_exited = || {
        pid_slot
            .as_ref()
            .is_some_and(crate::subprocess::recorded_process_has_exited)
    };
    let mut deadline_after_exit = false;
    let lock_status = || status.lock().unwrap_or_else(|p| p.into_inner());
    let notify = || {
        if let Some(cb) = &callback {
            if let Some(snapshot) = lock_status().snapshot() {
                cb(&session_id, &snapshot);
            }
        }
    };

    // The ready timeout is measured from launch (Template Schemas §9.4 item
    // 4) and runs continuously, including while a probe is in progress.
    let deadline = tokio::time::sleep(plan.readiness_timeout);
    tokio::pin!(deadline);
    let is_stdout = matches!(plan.probe, ProbePlan::Stdout);

    // COMMAND: the onHealthCheck driver runs in its own task and performs
    // one invocation per request on `request_tx`, reporting the result on
    // the request's oneshot. It stops when `check_stop` fires (probing
    // ended, or onRun exited — rules 4 and 5).
    let (request_tx, request_rx) = mpsc::unbounded_channel::<ProbeRequest>();
    let check_join = check.map(|inputs| {
        let stop = check_stop.clone();
        tokio::spawn(drive_health_check(inputs, stop, request_rx))
    });
    let request_tx = check_join.is_some().then_some(&request_tx);

    let tag = LogTag {
        session: session_tag.as_deref(),
        action: probe_tag.as_deref(),
    };
    let mut tracker = HealthTracker {
        session_id: &session_id,
        subject: &subject,
        tag,
        action_name,
        check_type: plan.type_name(),
        stdout_check: is_stdout,
        honor_status_messages,
        env_message_note,
        failure_threshold: plan.failure_threshold,
        status: &status,
        callback: callback.as_ref(),
        health_tx: &health_tx,
        phase: HealthPhase::Pending,
        redaction_sink: redaction_sink.as_ref(),
        redacted_values: Vec::new(),
    };

    // The probe schedule. For TCP_CONNECT and COMMAND: `probe` is the
    // round in flight, `next_probe` the pause before the next one (the
    // first probe runs as soon as onRun is launched, i.e. now; each later
    // one an interval after the previous ends). For STDOUT after READY with
    // healthIntervalSeconds: `heartbeat` is the deadline armed
    // healthIntervalSeconds after the later of READY and the most recent
    // openjd_service_ready line — a line before it is a successful probe
    // and re-arms it, and a deadline that passes without a line is a failed
    // probe and arms the next (Template Schemas §9.4).
    let mut probe: Option<ProbeFuture> = (!is_stdout).then(|| start_probe(&plan.probe, request_tx));
    let mut next_probe: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut heartbeat: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut unhealthy: Option<ServiceUnhealthy> = None;
    let mut reported_failure: Option<String> = None;
    // Set once `probe_stop` has fired: probing has ended for good.
    let mut probing_ended = false;
    // RFC 0014: the first daemon failure of the Session, which fails this
    // instance (§4.6 item 11); one already recorded counts at once.
    let mut daemon_failed: Option<(String, String)> = None;
    let mut daemon_failure_watch: Option<DaemonFailureFuture> = daemon_failure.map(|mut rx| {
        Box::pin(async move {
            loop {
                if let Some(failure) = rx.borrow_and_update().clone() {
                    return Some(failure);
                }
                if rx.changed().await.is_err() {
                    return None;
                }
            }
        }) as DaemonFailureFuture
    });

    let result = {
        let run_fut = runner.run_action(
            &action,
            &symtab,
            Some(&library),
            &env_vars,
            message_tx,
            None,
            SERVICE_DEFAULT_NOTIFY_PERIOD,
        );
        // Shared by the two branches that poll it, at the position the
        // order calls for (`run_last`), only one of which is enabled.
        // (A mutex only so the driver's future stays `Send`: the branches
        // are polled one at a time, so it is never contended.)
        let run_fut = std::sync::Mutex::new(Box::pin(run_fut));
        let poll_run = || {
            std::future::poll_fn(|cx| {
                let mut run = run_fut.lock().unwrap_or_else(|p| p.into_inner());
                std::future::Future::poll(run.as_mut(), cx)
            })
        };
        let mut result = None;
        // Launch the action before anything else runs, so the first probe
        // follows the launch (Template Schemas §9.4 item 4).
        if let std::task::Poll::Ready(r) = futures_util::poll!(poll_run()) {
            result = Some(r);
        }
        loop {
            tokio::select! {
                biased;
                msg = message_rx.recv(), if result.is_none() => {
                    let Some(msg) = msg else { continue };
                    let was_pending = tracker.is_pending();
                    match tracker.apply(msg, true) {
                        Applied::Nothing => {}
                        Applied::Heartbeat => {
                            // A STDOUT probe: READY on the first line; a
                            // heartbeat afterwards. Either arms the deadline
                            // anew when the check gives an interval.
                            if let Some(interval) = plan.health_interval {
                                if tracker.is_ready() {
                                    heartbeat = Some(Box::pin(tokio::time::sleep(interval)));
                                }
                            } else if was_pending {
                                // No heartbeat: the instance is not monitored
                                // after READY (its health is that onRun runs).
                                tracker.phase = HealthPhase::Stopped;
                            }
                        }
                        Applied::ReportedFailure(message) => {
                            // Template Schemas §9.7: onRun has said it
                            // cannot serve. The line is an instance failure
                            // in itself — onRun is canceled with its own
                            // cancelation method, as on UNHEALTHY, and the
                            // message is the failure's reason. Only the
                            // first line counts; probing stops.
                            // An UNHEALTHY verdict already canceled onRun:
                            // the line is a message in passing, not a second
                            // failure.
                            // Likewise after the caller's own cancel (the
                            // exit is not a failure) or a readiness timeout
                            // (already decided, and onRun already canceled):
                            // the message is kept as `fail_message` only.
                            // And once probing has ended (`probe_stop`):
                            // nothing the action reports then decides
                            // anything.
                            if reported_failure.is_none()
                                && unhealthy.is_none()
                                && !probing_ended
                                && !cancel_requested.load(Ordering::SeqCst)
                                && !matches!(*tracker.health_tx.borrow(), ServiceHealth::TimedOut)
                            {
                                reported_failure = Some(message.clone());
                                check_stop.cancel();
                                drop(probe.take());
                                drop(next_probe.take());
                                drop(heartbeat.take());
                                tracker.set_reported_failure(message.clone());
                                session_log!(
                                    info,
                                    &session_id,
                                    LogContent::PROCESS_CONTROL,
                                    "Canceling {} {action_name}: it reported openjd_fail: {message}",
                                    subject
                                );
                                cancel_handle.cancel(None, false);
                            }
                        }
                    }
                }
                // A Service's onRun is polled right after the messages, as
                // it always was: its exit then wins over a probe result or
                // a deadline that is ready at the same poll.
                r = poll_run(), if !run_last && result.is_none() => {
                    result = Some(r);
                }
                failure = async { daemon_failure_watch.as_mut().expect("guarded").await },
                    if daemon_failure_watch.is_some() && result.is_none() =>
                {
                    daemon_failure_watch = None;
                    // A daemon of the Service Session is FAILED: an instance
                    // failure (§4.6 item 11), unless something else already
                    // decided this instance, as for `openjd_fail`.
                    if let Some((environment, reason)) = failure {
                        if reported_failure.is_none()
                            && unhealthy.is_none()
                            && !probing_ended
                            && !cancel_requested.load(Ordering::SeqCst)
                            && !matches!(*tracker.health_tx.borrow(), ServiceHealth::TimedOut)
                        {
                            check_stop.cancel();
                            drop(probe.take());
                            drop(next_probe.take());
                            drop(heartbeat.take());
                            tracker.phase = HealthPhase::Stopped;
                            session_log!(
                                info,
                                &session_id,
                                LogContent::PROCESS_CONTROL,
                                "Canceling {} {action_name}: the daemon of Environment '{environment}' is FAILED",
                                subject
                            );
                            let _ = tracker.health_tx.send(ServiceHealth::DaemonFailed {
                                environment: environment.clone(),
                                reason: reason.clone(),
                            });
                            daemon_failed = Some((environment, reason));
                            cancel_handle.cancel(None, false);
                        }
                    }
                }
                () = probe_stop.cancelled(), if !probing_ended && result.is_none() => {
                    // Probing ends; the action runs on. An invocation of
                    // the check in flight is canceled and its result
                    // discarded, as when the action exits.
                    probing_ended = true;
                    check_stop.cancel();
                    drop(probe.take());
                    drop(next_probe.take());
                    drop(heartbeat.take());
                    tracker.phase = HealthPhase::Stopped;
                }
                outcome = async { probe.as_mut().expect("guarded").await }, if probe.is_some() && result.is_none() => {
                    probe = None;
                    if has_exited() {
                        // The process exited before this result is taken:
                        // its end decides (§4.6 item 2), not the probe.
                    } else if tracker.is_pending() {
                        match outcome {
                            ProbeResult::Ok => {
                                tracker.set_ready(None);
                                // Phase 2 begins: the next probe is a health
                                // probe, healthIntervalSeconds from now.
                                match plan.health_interval {
                                    Some(i) => next_probe = Some(Box::pin(tokio::time::sleep(i))),
                                    None => tracker.phase = HealthPhase::Stopped,
                                }
                            }
                            ProbeResult::Failed(detail) => {
                                session_tagged_log!(
                                    info,
                                    &session_id,
                                    tag,
                                    LogContent::PROCESS_CONTROL,
                                    "{} is not yet READY: {detail}",
                                    subject
                                );
                                let i = plan.readiness_interval().expect("TCP_CONNECT or COMMAND");
                                next_probe = Some(Box::pin(tokio::time::sleep(i)));
                            }
                        }
                    } else if tracker.is_ready() {
                        match tracker.apply_health_probe(outcome) {
                            Some(u) => {
                                // "Service failure and restart" step 2: an
                                // UNHEALTHY instance's onRun is canceled
                                // with its cancelation method; probing ends.
                                unhealthy = Some(u);
                                check_stop.cancel();
                                session_log!(
                                    info,
                                    &session_id,
                                    LogContent::PROCESS_CONTROL,
                                    "Canceling {} {action_name}: the instance is UNHEALTHY",
                                    subject
                                );
                                cancel_handle.cancel(None, false);
                            }
                            None => {
                                let i = plan.health_interval.expect("phase 2 implies an interval");
                                next_probe = Some(Box::pin(tokio::time::sleep(i)));
                            }
                        }
                    }
                    // Stopped: a result that raced the stop is discarded.
                }
                () = async { next_probe.as_mut().expect("guarded").await }, if next_probe.is_some() && result.is_none() => {
                    next_probe = None;
                    if tracker.phase != HealthPhase::Stopped {
                        probe = Some(start_probe(&plan.probe, request_tx));
                    }
                }
                () = async { heartbeat.as_mut().expect("guarded").await }, if heartbeat.is_some() && result.is_none() => {
                    heartbeat = None;
                    if tracker.is_ready() && !has_exited() {
                        let interval = plan.health_interval.expect("a heartbeat implies an interval");
                        let missed = ProbeResult::Failed(format!(
                            "no openjd_service_ready line within {}s",
                            interval.as_secs()
                        ));
                        match tracker.apply_health_probe(missed) {
                            Some(u) => {
                                unhealthy = Some(u);
                                session_log!(
                                    info,
                                    &session_id,
                                    LogContent::PROCESS_CONTROL,
                                    "Canceling {} {action_name}: the instance is UNHEALTHY",
                                    subject
                                );
                                cancel_handle.cancel(None, false);
                            }
                            None => heartbeat = Some(Box::pin(tokio::time::sleep(interval))),
                        }
                    }
                }
                _ = &mut deadline, if tracker.is_pending() && !deadline_after_exit && result.is_none() => {
                    if has_exited() {
                        // The process exited before the deadline is taken:
                        // its end decides (exited before READY), not the
                        // timeout.
                        deadline_after_exit = true;
                        continue;
                    }
                    tracker.set_timed_out(plan.readiness_timeout);
                    // An invocation in flight is canceled: the decision is
                    // terminal and the check never runs again.
                    probe = None;
                    next_probe = None;
                    check_stop.cancel();
                }
                // A daemon's run is polled last: its read loop spends the
                // task's cooperative budget when the output floods, and the
                // branches above (the probes, the timers) have then had
                // their turn first, so a flood cannot starve them. Which of
                // those decisions or the exit came first is then asked of
                // the kernel (`process_has_exited`), not of this order.
                r = poll_run(), if run_last && result.is_none() => {
                    result = Some(r);
                }
                // Every branch is off only once the run has ended (when it
                // ended at the first poll): the block below then ends it.
                else => {}
            }
            if result.is_some() {
                // Template Schemas §9.7.1 rule 5 and How Jobs Are Run
                // "Service lifecycle" constraint 10: the check is stopped —
                // an invocation in flight is canceled with its own
                // cancelation method and its result discarded — and messages
                // that raced the exit are still applied, but neither a
                // readiness line nor a probe success can make the instance
                // READY or keep it READY now.
                check_stop.cancel();
                drop(probe.take());
                drop(next_probe.take());
                drop(heartbeat.take());
                while let Ok(msg) = message_rx.try_recv() {
                    // `echo openjd_fail: …; exit 1` usually lands here: the
                    // line is the same verdict as one read while onRun ran —
                    // an instance failure with the message as its reason —
                    // with nothing left to cancel. Published so the health
                    // watch reads `Failed`, not `ExitedBeforeReady`.
                    if let Applied::ReportedFailure(message) = tracker.apply(msg, false) {
                        if reported_failure.is_none()
                            && unhealthy.is_none()
                            && !probing_ended
                            && !cancel_requested.load(Ordering::SeqCst)
                            && !matches!(*tracker.health_tx.borrow(), ServiceHealth::TimedOut)
                        {
                            reported_failure = Some(message.clone());
                            tracker.set_reported_failure(message);
                        }
                    }
                }
                break;
            }
        }
        result.expect("loop guarantees result is Some")
    };

    let exit = match result {
        Ok(r) => {
            // A cancel the runtime itself issued (UNHEALTHY, or a reported
            // failure) is an instance failure, not the caller's cancel.
            let runtime_canceled =
                unhealthy.is_some() || reported_failure.is_some() || daemon_failed.is_some();
            let canceled = cancel_requested.load(Ordering::SeqCst)
                || (r.state == ActionState::Canceled && !runtime_canceled);
            let fail_message = lock_status().fail_message.clone();
            ServiceRunExit {
                state: r.state,
                exit_code: r.exit_code,
                canceled,
                unhealthy: unhealthy.clone(),
                reported_failure: reported_failure.clone(),
                fail_message,
                stdout: r.stdout,
            }
        }
        Err(e) => {
            session_log!(
                error,
                &session_id,
                LogContent::EXCEPTION_INFO,
                "{} {action_name} failed to run: {e}",
                subject
            );
            lock_status().fail_message = Some(e.to_string());
            ServiceRunExit {
                state: ActionState::Failed,
                exit_code: None,
                canceled: cancel_requested.load(Ordering::SeqCst),
                unhealthy: unhealthy.clone(),
                reported_failure: reported_failure.clone(),
                fail_message: Some(e.to_string()),
                stdout: String::new(),
            }
        }
    };
    tracker.stop_for_exit();
    let HealthTracker {
        mut redacted_values,
        ..
    } = tracker;

    // For a Service, the check driver stops before the exit is published
    // (and so before `end()` can run onExit — rule 5): await it here. A
    // daemon's supervisor takes the task and awaits it itself.
    let (check_join, deferred_check) = if defer_check_join {
        (None, check_join)
    } else {
        (check_join, None)
    };
    if let Some(join) = check_join {
        match join.await {
            Ok(out) => redacted_values.extend(out.redacted_values),
            Err(e) => session_log!(
                error,
                &session_id,
                LogContent::EXCEPTION_INFO,
                "{} onHealthCheck driver task failed: {e}",
                subject
            ),
        }
    }

    session_log!(
        info,
        &session_id,
        LogContent::PROCESS_CONTROL,
        "{} {action_name} exited: {} ({}){}",
        subject,
        exit.state,
        format_exit_code(exit.exit_code),
        if exit.unhealthy.is_some() {
            ", canceled by the runtime: UNHEALTHY"
        } else if exit.canceled {
            ", canceled by the runtime"
        } else {
            ""
        }
    );
    lock_status().finish(exit.state, exit.exit_code);
    notify();
    let _ = exit_tx.send(Some(exit));

    RunDriverOutput {
        runner,
        redacted_values,
        check_join: deferred_check,
    }
}

/// The driver of the `onHealthCheck` invocations of one `onRun` instance
/// (Template Schemas §9.4 `COMMAND`, §9.7.1): one invocation per request on
/// `request_rx`, each bounded by the action's `timeout` (default 30 s,
/// canceled on overrun, a failed probe), its result — exit 0 is a successful
/// probe, anything else a failed one — reported on the request's channel.
/// Invocations are sequential by construction: the `onRun` driver requests
/// the next only after receiving the previous result and waiting the phase's
/// interval. The driver returns when `stop` fires; an invocation in flight
/// then is canceled through the check's own cancel slot with its own
/// cancelation method, and its result is discarded. No `openjd_*` message on
/// the check's stdout is honored (rule 2): each is logged and ignored. Every
/// log record of the check is tagged with the action name (rule 3) through
/// the runner's `action_tag`.
pub(crate) async fn drive_health_check(
    inputs: CheckDriverInputs,
    stop: CancellationToken,
    mut request_rx: mpsc::UnboundedReceiver<ProbeRequest>,
) -> CheckDriverOutput {
    let CheckDriverInputs {
        session_id,
        subject,
        session_tag,
        mut runner,
        action_name,
        action,
        symtab,
        library,
        env_vars,
        slot,
        handle_route,
        parent_token,
        redaction_sink,
    } = inputs;
    let tag = LogTag {
        session: session_tag.as_deref(),
        action: Some(action_name),
    };
    let (route_writer, route_token) = match handle_route {
        Some((w, t)) => (Some(w), Some(t)),
        None => (None, None),
    };
    let mut redacted_values = Vec::new();
    let mut invocation: u32 = 0;

    loop {
        let reply = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            req = request_rx.recv() => match req {
                Some(reply) => reply,
                None => break,
            },
        };
        invocation += 1;
        session_tagged_log!(
            info,
            &session_id,
            tag,
            LogContent::PROCESS_CONTROL,
            "{subject} health check invocation {invocation}"
        );

        // Each invocation gets a fresh cancel token in the check's own slot.
        let token = parent_token.child_token();
        let (cancel_tx, cancel_rx) = watch::channel(None);
        let run_gate = slot.set_action(token.clone(), cancel_tx);
        slot.set_cancel_method(
            crate::runner::cancel_method_for_action(
                &action.cancelation,
                &symtab,
                Some(&library),
                &runner.limits,
                SERVICE_DEFAULT_NOTIFY_PERIOD,
            )
            .ok(),
        );
        runner.cancel_token = token;
        runner.cancel_request_rx = Some(cancel_rx);
        if runner.helper.is_some() {
            runner.helper_run_gate = Some(run_gate);
        }
        let handle = slot.handle(route_writer.clone(), route_token.clone());

        let (message_tx, mut message_rx) = mpsc::unbounded_channel();
        let result = {
            let run_fut = runner.run_action(
                &action,
                &symtab,
                Some(&library),
                &env_vars,
                message_tx,
                Some(SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT),
                SERVICE_DEFAULT_NOTIFY_PERIOD,
            );
            tokio::pin!(run_fut);
            let mut result = None;
            let mut cancel_sent = false;
            loop {
                tokio::select! {
                    biased;
                    msg = message_rx.recv(), if result.is_none() => {
                        let Some(msg) = msg else { continue };
                        log_check_message_ignored(&session_id, &subject, tag, &msg, &mut redacted_values);
                    }
                    _ = stop.cancelled(), if !cancel_sent && result.is_none() => {
                        cancel_sent = true;
                        session_tagged_log!(
                            info,
                            &session_id,
                            tag,
                            LogContent::PROCESS_CONTROL,
                            "Canceling health check invocation {invocation}: its result will be discarded"
                        );
                        handle.cancel(None, false);
                    }
                    r = &mut run_fut, if result.is_none() => {
                        result = Some(r);
                    }
                    else => break,
                }
                if result.is_some() {
                    while let Ok(msg) = message_rx.try_recv() {
                        log_check_message_ignored(
                            &session_id,
                            &subject,
                            tag,
                            &msg,
                            &mut redacted_values,
                        );
                    }
                    break;
                }
            }
            result.expect("loop guarantees result is Some")
        };
        slot.reset();
        if let Some(sink) = &redaction_sink {
            sink.lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend(redacted_values.drain(..));
        }

        if stop.is_cancelled() {
            // Rule 5 / constraint 10: canceled by the runtime (onRun exited,
            // probing ended, or the Session is ending). The result is
            // discarded; the dropped `reply` tells the requester so.
            break;
        }
        let outcome = match result {
            Ok(r) if r.state == ActionState::Timeout => {
                ProbeResult::Failed(format!("{action_name} exceeded its timeout"))
            }
            Ok(r) if r.state != ActionState::Canceled && r.exit_code == Some(0) => {
                // Its result is its exit status (rule 2): exit 0 is a
                // successful probe even if the output carried an
                // openjd_fail line.
                ProbeResult::Ok
            }
            Ok(r) => {
                ProbeResult::Failed(format!("{action_name} {}", format_exit_code(r.exit_code)))
            }
            Err(e) => ProbeResult::Failed(format!("{action_name} failed to run: {e}")),
        };
        session_tagged_log!(
            info,
            &session_id,
            tag,
            LogContent::PROCESS_CONTROL,
            "Health check invocation {invocation}: {}",
            match &outcome {
                ProbeResult::Ok => "succeeded (exit code: 0)".to_string(),
                ProbeResult::Failed(detail) => format!("failed ({detail})"),
            }
        );
        // The requester may have moved on (probing stopped); nothing to do
        // then.
        let _ = reply.send(outcome);
    }

    // The check's own cross-user helper (if any) is done: shut it down
    // cleanly rather than leaving it to `Drop`'s kill. The shutdown waits
    // for the helper process, so it runs on a blocking thread rather than
    // a runtime worker (as the daemon's `run_instance` does).
    if let Some(mut helper) = runner.helper.take() {
        tokio::task::spawn_blocking(move || helper.shutdown());
    }
    CheckDriverOutput { redacted_values }
}

/// Rule 2: log one line for an `openjd_*` message on `onHealthCheck`'s
/// stdout and ignore it. The value of an `openjd_redacted_env` is still
/// collected for redaction — the directive's effect is ignored, not its
/// secrecy.
pub(crate) fn log_check_message_ignored(
    session_id: &str,
    subject: &str,
    tag: LogTag<'_>,
    msg: &ActionMessage,
    redacted_values: &mut Vec<String>,
) {
    let action_name = tag.action.unwrap_or("onHealthCheck");
    let what = match msg {
        ActionMessage::Progress(_) => "openjd_progress",
        ActionMessage::Status(_) => "openjd_status",
        ActionMessage::Fail(_) => "openjd_fail",
        ActionMessage::SetEnv { .. } => "openjd_env",
        ActionMessage::UnsetEnv { .. } => "openjd_unset_env",
        ActionMessage::RedactedEnv { value, .. } => {
            redacted_values.push(value.clone());
            "openjd_redacted_env"
        }
        ActionMessage::ServiceReady(_) => "openjd_service_ready",
        ActionMessage::CancelMarkFailed { .. } => "malformed openjd env",
    };
    session_tagged_log!(
        info,
        session_id,
        tag,
        LogContent::PROCESS_CONTROL,
        "Ignoring {what} from {subject} {action_name}: messages on the health check's stdout are not honored"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_plan_names_intervals_and_description() {
        let cmd = HealthPlan {
            probe: ProbePlan::Command {
                readiness_interval: Duration::from_secs(5),
            },
            readiness_timeout: Duration::from_secs(7),
            health_interval: Some(Duration::from_secs(30)),
            failure_threshold: 3,
        };
        assert_eq!(cmd.type_name(), "COMMAND");
        assert_eq!(cmd.readiness_interval(), Some(Duration::from_secs(5)));
        assert_eq!(
            cmd.describe(),
            "Health check: COMMAND (readinessTimeoutSeconds 7, readinessIntervalSeconds 5, \
             healthIntervalSeconds 30, failureThreshold 3)"
        );
        let out = HealthPlan {
            probe: ProbePlan::Stdout,
            readiness_timeout: Duration::from_secs(9),
            health_interval: None,
            failure_threshold: 3,
        };
        assert_eq!(out.type_name(), "STDOUT");
        assert_eq!(out.readiness_interval(), None);
        assert_eq!(
            out.describe(),
            "Health check: STDOUT (readinessTimeoutSeconds 9, no heartbeat after READY)"
        );
        let beat = HealthPlan {
            health_interval: Some(Duration::from_secs(15)),
            failure_threshold: 2,
            ..out
        };
        assert_eq!(
            beat.describe(),
            "Health check: STDOUT (readinessTimeoutSeconds 9, healthIntervalSeconds 15, \
             failureThreshold 2)"
        );
        let tcp = HealthPlan {
            probe: ProbePlan::TcpConnect {
                targets: vec![],
                readiness_interval: Duration::from_secs(1),
            },
            readiness_timeout: Duration::from_secs(11),
            health_interval: Some(Duration::from_secs(30)),
            failure_threshold: 3,
        };
        assert_eq!(tcp.type_name(), "TCP_CONNECT");
        assert_eq!(tcp.readiness_interval(), Some(Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn tcp_probe_succeeds_only_when_all_listen() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let open = ("a".to_string(), "127.0.0.1".to_string(), port);
        assert_eq!(
            tcp_probe(std::slice::from_ref(&open)).await,
            ProbeResult::Ok
        );
        // A second, closed port fails the round and is named. The socket is
        // bound but not listening, so the port refuses connections and no
        // other test can take it while it is held.
        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        match tcp_probe(&[
            open,
            ("b".to_string(), "127.0.0.1".to_string(), closed_port),
        ])
        .await
        {
            ProbeResult::Failed(detail) => assert!(
                detail.starts_with(&format!(
                    "TCP connect to port 'b' (127.0.0.1:{closed_port}) failed: "
                )),
                "{detail}"
            ),
            ProbeResult::Ok => panic!("closed port probed ok"),
        }
    }

    /// An IPv6 probe address is bracketed when joined with the port in the
    /// failure detail (§9.3), and an IPv6 listener is reachable.
    #[tokio::test]
    async fn tcp_probe_brackets_an_ipv6_address_in_its_detail() {
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            eprintln!("no IPv6 loopback; skipping");
            return;
        };
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            tcp_probe(&[("a".to_string(), "::1".to_string(), port)]).await,
            ProbeResult::Ok
        );
        // A port bound but not listening refuses connections, and stays
        // held, so no other test can take it.
        let closed = tokio::net::TcpSocket::new_v6().unwrap();
        closed.bind("[::1]:0".parse().unwrap()).unwrap();
        let port = closed.local_addr().unwrap().port();
        match tcp_probe(&[("a".to_string(), "::1".to_string(), port)]).await {
            ProbeResult::Failed(detail) => assert!(
                detail.starts_with(&format!("TCP connect to port 'a' ([::1]:{port}) failed: ")),
                "{detail}"
            ),
            ProbeResult::Ok => panic!("closed port probed ok"),
        }
        drop(listener);
    }
}
