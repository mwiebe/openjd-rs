// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Service Session runtime — RFC 0009 (`SERVICE` extension).
//!
//! A [`ServiceSession`] runs the actions of one `<Service>` on the service
//! host: it enters the Job Environments the Service's Sessions enter
//! (`openjd_model::job::Job::service_entered_job_environments`, which the caller selects),
//! each with the Service's own effective values, runs the Service's
//! `onEnter`, launches `onRun` in the
//! background, applies the health check (`TCP_CONNECT`, `STDOUT`, or
//! `COMMAND` — the latter running `onHealthCheck` concurrently with
//! `onRun` under the rules of Template Schemas §9.7.1) in its
//! two phases — probing for readiness until the instance is READY, then
//! probing for health until `failureThreshold` consecutive failures make it
//! UNHEALTHY, an instance failure that cancels `onRun` — reports `onRun`'s
//! exit, allows `onRun` to be relaunched within the same Session,
//! and ends per *How Jobs Are Run* "Service lifecycle" constraint 7 (cancel
//! the running action, run `onExit`, exit the Environments in reverse,
//! delete the working directory). When the entered stack contains a
//! wrapping Environment (`WRAP_ACTIONS`), its `onWrapService*` hooks run in
//! place of the Service's actions.
//!
//! It composes a [`Session`] — which owns the working directory, the
//! Environment stack, cumulative environment variables, path mapping, the
//! cross-user helper, and cleanup — and adds the Service-specific pieces: the
//! `Service.*` symbol scope, Service `variables`, `onEnter`'s retained
//! `openjd_env` changes, the background `onRun` driver, the health check,
//! and the second action slot `onHealthCheck` runs in.
//!
//! See `specs/sessions/service-session.md`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openjd_expr::function_library::FunctionLibrary;
use openjd_model::job::service_symbols::{build_service_symbol_table, ServiceEndpoints};
use openjd_model::job::{Action, Environment, Service, ServiceHealthCheck, ServicePortProtocol};
use openjd_model::symbol_table::SymbolTable;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::action::{ActionMessage, ActionState};
use crate::action_status::ActionStatus;
use crate::embedded_files::{EmbeddedFiles, EmbeddedFilesScope};
use crate::error::SessionError;
use crate::logging::{LogContent, LogTag};
use crate::runner::ScriptRunnerBase;
use crate::session::{
    normalize_env_key, seed_wrapped_action_symbols, ActionCancelSlot, ActionStatusFields,
    EnvVarChanges, Session, SessionCancelHandle, SessionConfig, SharedCallback, WrapLibraries,
    WrappedContext,
};
use crate::session_tagged_log;
use crate::subprocess::SubprocessResult;

/// Default `timeout` of a Service's `onExit` (Template Schemas §5 defaults
/// table: 300 seconds, like an Environment's `onExit`).
pub const SERVICE_EXIT_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Default `timeout` of a Service's `onHealthCheck` — one invocation
/// (Template Schemas §5 defaults table: 30 seconds).
pub const SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default `notifyPeriodInSeconds` for every Service action (Template
/// Schemas §5.3.2: 120 for a `<StepActions>` `onRun`, 30 otherwise).
pub(crate) const SERVICE_DEFAULT_NOTIFY_PERIOD: Duration = Duration::from_secs(30);

/// The least bound of a `TCP_CONNECT` probe: one second, the least
/// `readinessIntervalSeconds` or `healthIntervalSeconds` Template Schemas
/// §9.4 allows (a positive integer).
const TCP_PROBE_MIN_BOUND: Duration = Duration::from_secs(1);

/// Configuration for a [`ServiceSession`].
pub struct ServiceSessionConfig {
    /// The underlying Session configuration: session id, job parameter
    /// values, path mapping rules, session user, callback, limits, …
    /// exactly as for a Session that runs Tasks.
    pub session: SessionConfig,
    /// The Service whose actions this Session runs.
    pub service: Service,
    /// The Job Environments this Service's Sessions enter, in the order of
    /// the Job's `jobEnvironments` (never a Step's `stepEnvironments`: a
    /// Service belongs to no Step). The caller selects them: Template
    /// Schemas §4 item 8 gives the rule, and
    /// `openjd_model::job::Job::service_entered_job_environments` the result for a Job from
    /// `create_job`. Every entry is entered.
    pub environments: Vec<Environment>,
    /// The document profile of each entry of
    /// [`environments`](Self::environments), index for index, for an
    /// Environment that comes from a document other than the Service's
    /// (Template Schemas §1.2 item 3: an extension applies to the document
    /// that lists it). `Some(profile)` enters that Environment through
    /// [`Session::enter_environment_with_profile`]; `None`, or an index past
    /// the end of this list, enters it with the Session's own profile —
    /// [`session`](Self::session)`.profile`, which is the profile of the
    /// Service's **own** document (the Job Template for a `services` entry,
    /// the attached Environment Template for an external Service) and also
    /// governs the Service's actions,
    /// `variables`, `let` bindings, and embedded files. An empty list means
    /// every scope Environment shares the Service's document.
    pub environment_profiles: Vec<Option<openjd_model::ModelProfile>>,
    /// The Environment parameter values (`ENV_PARAMS`) of each entry of
    /// [`environments`](Self::environments), index for index: the
    /// Service's own effective values (Template Schemas §3.2.2 applied to a
    /// Service, §9 item 4), which a Job from `create_job` carries in
    /// `openjd_model::job::Service::environment_parameters`. Each is written
    /// onto that Environment's own `resolved_symtab` with
    /// [`EnvironmentParameterValues::environment_symbol_table`](openjd_model::job::EnvironmentParameterValues::environment_symbol_table)
    /// and travels to [`Session::enter_environment_with_profile`] in that
    /// symbol table, as `Env.RawParam.*` and `Env.Param.*`; values it
    /// refuses fail the start with
    /// [`SessionError::InvalidEnvironmentParameters`] before the Environment
    /// is entered. `None`, or an index past the end of this list, enters
    /// that Environment with its symbol table unchanged, so with whatever
    /// `Env.*Param.*` entries it already carries.
    pub environment_parameters: Vec<Option<openjd_model::job::EnvironmentParameterValues>>,
    /// The caller's endpoint assignment for every port the Service
    /// declares (`Service.<own>.<port>.*`, including `bindAddress`). Port
    /// allocation policy is the caller's: a single-host runner uses
    /// loopback for both addresses.
    pub endpoints: ServiceEndpoints,
    /// The endpoints of every Service this Service may reference —
    /// Services earlier in the start order (Template Schemas §9 scope
    /// list). Seeded without `bindAddress`.
    pub in_scope_endpoints: Vec<ServiceEndpoints>,
    /// When given, canceling this token decides the end of the Service
    /// Session, as [`ServiceSession::decide_end`] does. A scheduler binds it
    /// to its own decision to stop the Service, so the decision reaches the
    /// Session wherever the Session is held at that moment. `None`: only
    /// `decide_end` and `end` decide it. As for `decide_end`, a pending
    /// instance then stays pending until `onRun` exits, so a caller that
    /// cancels it while awaiting [`ServiceSession::start`] or
    /// [`ServiceSession::wait_ready`] should also watch the token itself.
    pub decide_end_on: Option<CancellationToken>,
    /// When given, called just before the Service Session begins each of
    /// its Actions that can depend on another Service ([`ServiceAction`]):
    /// each Environment's enter, the Service's `onEnter`, and each `onRun`
    /// launch. `Err(reason)` refuses it: the Action is not begun, and
    /// [`ServiceSession::enter`] or [`ServiceSession::launch`] fails with
    /// [`SessionError::Runtime`] naming the Action and the reason. A scheduler
    /// uses it to keep lifecycle constraint 2: no Action of a Service Session
    /// begins until every Service it depends on is READY. `onHealthCheck`
    /// (which runs only while `onRun` runs) and `onExit` (the Session's
    /// teardown, which constraint 7 runs) are not checked. `None`: nothing
    /// is refused.
    pub action_check: Option<ActionCheck>,
}

/// An Action of a Service Session that [`ServiceSessionConfig::action_check`]
/// is asked about before it begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    /// Entering the Environment at this index of
    /// [`ServiceSessionConfig::environments`].
    Environment(usize),
    /// The Service's own `onEnter`.
    OnEnter,
    /// A launch of `onRun`, the first or a relaunch in the same Session.
    OnRun,
}

/// The check [`ServiceSessionConfig::action_check`] runs before an Action
/// begins: `Ok(())` to begin it, `Err(reason)` to refuse it.
pub type ActionCheck = Arc<dyn Fn(ServiceAction) -> Result<(), String> + Send + Sync>;

/// Lifecycle phase of a [`ServiceSession`].
///
/// ```
/// use openjd_sessions::ServiceSessionState;
///
/// assert_eq!(format!("{}", ServiceSessionState::Running), "RUNNING");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceSessionState {
    /// Constructed; nothing has run. [`ServiceSession::enter`] is next.
    Created,
    /// Environments entered and `onEnter` (if any) succeeded; no `onRun`
    /// is running. [`ServiceSession::launch`] is allowed.
    Entered,
    /// An `onRun` instance is running (launched and not yet exited).
    Running,
    /// The most recent `onRun` has exited. [`ServiceSession::launch`]
    /// (relaunch) or [`ServiceSession::end`] are allowed.
    Exited,
    /// Entering an Environment or running `onEnter` failed (a *start
    /// failure*). Only [`ServiceSession::end`] is allowed.
    StartFailed,
    /// [`ServiceSession::end`] has completed.
    Ended,
}

impl std::fmt::Display for ServiceSessionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Created => write!(f, "CREATED"),
            Self::Entered => write!(f, "ENTERED"),
            Self::Running => write!(f, "RUNNING"),
            Self::Exited => write!(f, "EXITED"),
            Self::StartFailed => write!(f, "START_FAILED"),
            Self::Ended => write!(f, "ENDED"),
        }
    }
}

/// Health of the current (or most recent) `onRun` instance, as the
/// Service's health check (Template Schemas §9.4) decides it in
/// its two phases: readiness before the first successful probe, health
/// after.
///
/// The three failure variants are the *instance failures* of How Jobs Are
/// Run "Service failure and restart" that this runtime can observe; the
/// restart decision is the caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceHealth {
    /// `onRun` is running and no probe has succeeded yet (phase 1).
    Pending,
    /// The instance is READY: a probe passed while `onRun` was running, and
    /// fewer than `failureThreshold` consecutive probes have failed since
    /// (phase 2). For a `STDOUT` check, `message` is the text of the first
    /// `openjd_service_ready` line.
    Ready {
        /// The informational `openjd_service_ready` message, if any.
        message: Option<String>,
        /// Consecutive failed health probes since the last success — below
        /// `failureThreshold`, else the instance is [`Unhealthy`](Self::Unhealthy).
        /// Always 0 for a `STDOUT` check without `healthIntervalSeconds`.
        failed_probes: u64,
    },
    /// `readinessTimeoutSeconds` elapsed (measured from launch) before a probe
    /// passed. `onRun` may still be running; the caller cancels it with
    /// [`ServiceSession::cancel_run`] before relaunching or ending.
    TimedOut,
    /// `onRun` exited before a probe passed.
    ExitedBeforeReady,
    /// `failureThreshold` consecutive health probes failed after READY. The
    /// runtime has canceled `onRun` with its cancelation method; the caller
    /// awaits the exit ([`ServiceSession::wait_exit`], whose
    /// [`ServiceRunExit::unhealthy`] carries the same detail) and takes the
    /// restart decision.
    Unhealthy(ServiceUnhealthy),
    /// `onRun` reported with an `openjd_fail` line that it cannot serve
    /// (Template Schemas §9.7): an instance failure in itself, before
    /// or after READY. Published the moment the line is read, and the runtime
    /// has canceled `onRun` with its cancelation method; the caller awaits
    /// the exit ([`ServiceSession::wait_exit`], whose
    /// [`ServiceRunExit::reported_failure`] carries the same message) and
    /// takes the restart decision — it need not wait for the exit to learn
    /// the instance is UNREADY.
    Failed {
        /// The `openjd_fail` message: the failure's reason.
        message: String,
    },
    /// RFC 0014 (`ENV_DAEMON`, Template Schemas §4.6 item 11): the daemon
    /// of an Environment the Service Session entered became FAILED after
    /// `onRun` was launched: an instance failure of the Service, after
    /// which a relaunch begins a new Service Session. Published at once,
    /// and the runtime has canceled `onRun` with its cancelation method;
    /// the caller awaits the exit. A daemon that fails before `onRun` is
    /// launched fails [`ServiceSession::enter`] or
    /// [`ServiceSession::launch`] instead, with
    /// [`SessionError::EnvironmentDaemonFailed`]: a start failure.
    DaemonFailed {
        /// The Environment whose daemon failed.
        environment: String,
        /// Why its last instance failed, and how many restarts it used.
        reason: String,
    },
}

impl ServiceHealth {
    /// `true` once the readiness phase has reached a decision: anything but
    /// [`Pending`](Self::Pending). [`ServiceSession::wait_ready`] returns on
    /// the first such value.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Pending)
    }

    /// `true` iff the instance is READY.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Why an instance became UNHEALTHY (Template Schemas §9.4 item 6):
/// `failureThreshold` consecutive health probes failed after READY.
///
/// ```
/// use openjd_sessions::ServiceUnhealthy;
///
/// let u = ServiceUnhealthy {
///     failed_probes: 2,
///     failure_threshold: 2,
///     last_failure: "onHealthCheck exit code: 1".into(),
/// };
/// assert_eq!(
///     u.to_string(),
///     "2 consecutive health probes failed (failureThreshold: 2); \
///      last probe: onHealthCheck exit code: 1"
/// );
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceUnhealthy {
    /// The consecutive failures observed — equal to `failure_threshold`.
    pub failed_probes: u64,
    /// The Service's effective `failureThreshold`.
    pub failure_threshold: u64,
    /// What the last failed probe reported (a refused connection, the
    /// `onHealthCheck` exit code or timeout, a missed heartbeat).
    pub last_failure: String,
}

impl std::fmt::Display for ServiceUnhealthy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} consecutive health probes failed (failureThreshold: {}); last probe: {}",
            self.failed_probes, self.failure_threshold, self.last_failure
        )
    }
}

/// How an `onRun` instance ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRunExit {
    /// `Success` (exit 0), `Failed` (non-zero exit, `openjd_fail`, or the
    /// process could not be started), `Canceled` (canceled through this
    /// runtime — by the caller, or by the health check on UNHEALTHY), or
    /// `Timeout` (the action's own `timeout` expired — an instance failure
    /// per Template Schemas §5 note 3).
    pub state: ActionState,
    /// The process exit code, when the process ran and reported one.
    pub exit_code: Option<i32>,
    /// `true` when the exit was requested through [`ServiceSession::cancel_run`],
    /// [`ServiceSession::end`], or the cancel handle — i.e. not an instance
    /// failure under How Jobs Are Run "Service failure and restart". `false` for
    /// an exit the health check forced on UNHEALTHY (see
    /// [`unhealthy`](Self::unhealthy)), which is one.
    pub canceled: bool,
    /// `Some` when the health check canceled `onRun` because the instance
    /// became UNHEALTHY (How Jobs Are Run "Service failure and restart"
    /// step 2). Set even when the caller's own cancelation raced it, in
    /// which case `canceled` is also `true` and the exit is not a failure.
    pub unhealthy: Option<ServiceUnhealthy>,
    /// `Some(message)` when `onRun` itself reported that it had failed with
    /// an `openjd_fail` line and the runtime canceled it for that reason
    /// (Template Schemas §9.7: the message is an instance failure in
    /// itself, and its reason). Like [`unhealthy`](Self::unhealthy), set even
    /// when the caller's own cancelation raced it, in which case `canceled`
    /// is also `true` and the exit is not a failure. [`fail_message`](Self::fail_message)
    /// carries the same text.
    pub reported_failure: Option<String>,
    /// The `openjd_fail` message, or the reason the action could not run.
    pub fail_message: Option<String>,
    /// `onRun`'s captured output, when `SessionConfig::debug_collect_stdout`
    /// is set; empty otherwise.
    pub stdout: String,
}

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
    pub(crate) fn type_name(&self) -> &'static str {
        match self.probe {
            ProbePlan::TcpConnect { .. } => "TCP_CONNECT",
            ProbePlan::Stdout => "STDOUT",
            ProbePlan::Command { .. } => "COMMAND",
        }
    }

    /// The pause between probes before READY; `None` for `STDOUT`, whose
    /// ready line arrives when it arrives.
    pub(crate) fn readiness_interval(&self) -> Option<Duration> {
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

/// The four actions of a Service, as the runtime dispatches them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceActionKind {
    Enter,
    Run,
    HealthCheck,
    Exit,
}

impl ServiceActionKind {
    /// The `<ServiceActions>` property name.
    fn name(self) -> &'static str {
        match self {
            Self::Enter => "onEnter",
            Self::Run => "onRun",
            Self::HealthCheck => "onHealthCheck",
            Self::Exit => "onExit",
        }
    }

    /// The `<EnvironmentActions>` hook that runs in its place in a wrapped
    /// Service Session (Template Schemas §4.3 item 5).
    fn hook_name(self) -> &'static str {
        match self {
            Self::Enter => "onWrapServiceEnter",
            Self::Run => "onWrapServiceRun",
            Self::HealthCheck => "onWrapServiceHealthCheck",
            Self::Exit => "onWrapServiceExit",
        }
    }
}

/// A Service action resolved for one run: either the Service's own action
/// with the Service's symbol table, or — when the entered stack contains a
/// wrapping Environment which defines the corresponding hook — that hook with the hook's own scope
/// (`WrappedAction.*`, `WrappedService.*`, the wrapping Environment's
/// symbols).
struct ResolvedAction {
    /// The name of the action that actually runs: the `<ServiceActions>`
    /// name, or the hook's name when wrapped. Used in log lines and as the
    /// log attribution tag of `onHealthCheck`.
    name: &'static str,
    action: Action,
    symtab: Box<SymbolTable>,
    /// The function library the action's command, args, timeout, and
    /// cancelation resolve with: the Session's (the Service's document's)
    /// for the Service's own action, the wrapping Environment's document's
    /// for a hook.
    library: Arc<FunctionLibrary>,
}

/// Everything the background `onRun` driver owns.
struct RunDriverInputs {
    session_id: String,
    service_name: String,
    /// The Session's log tag (`SessionConfig::log_tag`), prefixed to the
    /// health probe lines so a consumer merging Sessions' logs can show a
    /// Service's probe timeline attributed.
    session_tag: Option<String>,
    runner: ScriptRunnerBase,
    /// The name of the action that runs as `onRun` (`onRun`, or
    /// `onWrapServiceRun` when wrapped).
    action_name: &'static str,
    action: Action,
    symtab: Box<SymbolTable>,
    library: Arc<FunctionLibrary>,
    env_vars: HashMap<String, Option<String>>,
    plan: HealthPlan,
    status: Arc<Mutex<ActionStatusFields>>,
    callback: Option<SharedCallback>,
    health_tx: watch::Sender<ServiceHealth>,
    exit_tx: watch::Sender<Option<ServiceRunExit>>,
    /// Where `run_subprocess` records `onRun`'s process; its
    /// [`exited_watch`](crate::subprocess::PidSlot::exited_watch) is the
    /// Session's [`run_process_exit_watch`](ServiceSession::run_process_exit_watch).
    pid_slot: crate::subprocess::PidSlot,
    message_tx: mpsc::UnboundedSender<ActionMessage>,
    message_rx: mpsc::UnboundedReceiver<ActionMessage>,
    cancel_requested: Arc<AtomicBool>,
    /// Cancels `onRun` with its own cancelation method when the instance
    /// becomes UNHEALTHY ("Service failure and restart" step 2).
    cancel_handle: SessionCancelHandle,
    /// The `onHealthCheck` driver's inputs, for a `COMMAND` health check.
    /// The `onRun` driver spawns it, requests one invocation per probe,
    /// decides READY and UNHEALTHY from the results, and stops it
    /// (`check_stop`) when probing ends: on the ready timeout, on
    /// UNHEALTHY, and when `onRun` exits.
    check: Option<CheckDriverInputs>,
    check_stop: CancellationToken,
    /// The Service Session's end decision ([`ServiceSession::decide_end`]):
    /// once canceled, nothing the driver observes decides the instance
    /// (service-session.md, invariant E).
    end_decided: CancellationToken,
    /// RFC 0014 (Template Schemas §4.6 item 11): the Session's first daemon
    /// failure, `(Environment, reason)`. When it is set while `onRun` runs,
    /// the instance fails: the driver publishes
    /// [`ServiceHealth::DaemonFailed`], stops probing and cancels `onRun`
    /// with its cancelation method, unless the end of the Service Session
    /// is decided (invariant E). `launch` always gives the Session's; a
    /// Service Session that runs no daemon never sets it.
    daemon_failure: Option<watch::Receiver<Option<(String, String)>>>,
}

/// Everything the `onHealthCheck` driver owns — the second action slot of a
/// Service Session (Template Schemas §9.7.1).
pub(crate) struct CheckDriverInputs {
    pub(crate) session_id: String,
    /// How the log names the action's owner: `Service '<name>'`, or an
    /// Environment's daemon (RFC 0014).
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
struct RunDriverOutput {
    runner: ScriptRunnerBase,
    /// Values from `openjd_redacted_env` lines on `onRun`'s stdout. The
    /// env-var effect is ignored (RFC 0009), but the value is still redacted
    /// from every later line of the Session.
    redacted_values: Vec<String>,
}

/// The current (or most recent) launched `onRun` instance.
struct RunInstance {
    health_rx: watch::Receiver<ServiceHealth>,
    exit_rx: watch::Receiver<Option<ServiceRunExit>>,
    /// `true` once `onRun`'s process has exited ([`ServiceSession::run_process_exit_watch`]).
    process_exited_rx: watch::Receiver<bool>,
    join: Option<tokio::task::JoinHandle<RunDriverOutput>>,
    cancel_requested: Arc<AtomicBool>,
    /// Stops the `onHealthCheck` driver (if any); canceled by the `onRun`
    /// driver itself in normal operation, and by `Drop` if the Service
    /// Session is dropped without `end()`.
    check_stop: CancellationToken,
}

/// A Session that runs one Service (RFC 0009).
///
/// Typical use by a scheduler or single-host runner:
///
/// 1. [`ServiceSession::with_config`] — allocate the working directory.
/// 2. [`ServiceSession::enter`] — enter the scope's `SERVICE` Environments
///    and run `onEnter`. An error is a *start failure*.
/// 3. [`ServiceSession::launch`] — launch `onRun` in the background and start
///    the health check (for `COMMAND`, the concurrent `onHealthCheck`
///    invocations).
/// 4. [`ServiceSession::wait_ready`] — await READY, or an instance failure.
/// 5. Observe the instance with [`ServiceSession::wait_exit`] /
///    [`ServiceSession::exit_watch`] / [`ServiceSession::health_watch`] —
///    the health check keeps probing and, on UNHEALTHY, cancels `onRun`
///    itself; stop it with [`ServiceSession::cancel_run`]; relaunch with
///    [`ServiceSession::launch`] once it has exited (constraint 5).
/// 6. [`ServiceSession::end`] — constraint 7 teardown. Always call it, in
///    every state except `Ended`.
///
/// [`ServiceSession::start`] bundles steps 2–4.
///
/// When the entered Environments include a wrapping Environment
/// (`WRAP_ACTIONS`), its `onWrapServiceEnter` / `onWrapServiceRun` / `onWrapServiceHealthCheck`
/// / `onWrapServiceExit` run in place of the Service's actions, each only
/// when the Service defines the corresponding action (Template Schemas §4.3 item 5). The hooks
/// see `WrappedAction.*` as RFC 0008 defines them, plus `WrappedService.Name` / `.PortNames` /
/// `.Ports` / `.BindAddresses` / `.Protocols`.
pub struct ServiceSession {
    session: Session,
    service: Service,
    environments: Vec<Environment>,
    /// See [`ServiceSessionConfig::environment_profiles`].
    environment_profiles: Vec<Option<openjd_model::ModelProfile>>,
    /// See [`ServiceSessionConfig::environment_parameters`].
    environment_parameters: Vec<Option<openjd_model::job::EnvironmentParameterValues>>,
    endpoints: ServiceEndpoints,
    in_scope_endpoints: Vec<ServiceEndpoints>,
    state: ServiceSessionState,
    /// Whether any action of the Service (`onEnter` or `onRun`) has run —
    /// constraint 7's condition for running `onExit`.
    any_action_ran: bool,
    /// The Service's resolved symbol table: `Param.*`, `Session.*`,
    /// `Service.*`, `Service.File.*`, `<ServiceScript>.let`. Built once in
    /// [`enter`](Self::enter); constant for the Session's lifetime.
    symtab: Option<Box<SymbolTable>>,
    /// Service `variables`, resolved at service start (normalized keys).
    service_vars: HashMap<String, String>,
    /// `openjd_env` / `openjd_redacted_env` / `openjd_unset_env` changes
    /// from `onEnter`, retained for every later action of the Session.
    on_enter_changes: EnvVarChanges,
    /// Status of the Service's own current/most recent action (`onEnter`,
    /// `onRun`, `onExit`). Environment actions report through
    /// [`Session::action_status`] instead.
    status: Arc<Mutex<ActionStatusFields>>,
    run: Option<RunInstance>,
    /// Number of `onRun` launches so far in this Session.
    launch_count: u32,
    /// The wrapping Environment's embedded files (`Env.File.*` in its
    /// `onWrapService*` hooks), allocated and written once per Service
    /// Session on the first hook that runs and re-registered for every later
    /// hook — never rewritten, so a hook running concurrently with
    /// `onWrapServiceRun` cannot modify a file it was given (Template
    /// Schemas §9.7.1 rule 1).
    wrap_hook_files: Option<EmbeddedFiles>,
    /// See [`ServiceSessionConfig::action_check`].
    action_check: Option<ActionCheck>,
    /// Whether the last error came from `action_check` refusing an Action
    /// (logged as a stopped start, not a failure).
    action_refused: std::sync::atomic::AtomicBool,
    /// Canceled once the caller has decided to end this Service Session
    /// ([`decide_end`](Self::decide_end)): from then on nothing the `onRun`
    /// driver observes decides the instance (service-session.md, invariant
    /// E). Never reset.
    end_decided: CancellationToken,
}

// `openjd run` drives a Service's start and relaunches on tokio's
// multi-threaded runtime, in spawned tasks whose futures hold
// `&ServiceSession` across `await`s, so a `ServiceSession` must be `Send` and
// `Sync` on every target. This is checked here, in every build of the crate,
// so a field that breaks it on one platform fails that platform's build at
// this line rather than only in the CLI.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ServiceSession>();
};

impl ServiceSession {
    /// Create the Service Session: allocate its working directory (and
    /// cross-user helper, if any) like [`Session::with_config`], and check
    /// that the endpoint assignment covers every declared port.
    ///
    /// # Errors
    ///
    /// Any [`Session::with_config`] error; [`SessionError::ServicePortUnassigned`]
    /// when a declared or probed port has no endpoint; [`SessionError::Runtime`]
    /// when the endpoint assignment names a different Service, an endpoint's
    /// protocol differs from its port's declared `protocol`, a `TCP_CONNECT`
    /// check names a UDP port, or the health check type is `COMMAND` and
    /// the Service defines no `onHealthCheck` (model validation forbids
    /// the last two combinations).
    pub fn with_config(config: ServiceSessionConfig) -> Result<Self, SessionError> {
        let ServiceSessionConfig {
            session,
            service,
            environments,
            environment_profiles,
            environment_parameters,
            mut endpoints,
            in_scope_endpoints,
            decide_end_on,
            action_check,
        } = config;

        if endpoints.name != service.name {
            return Err(SessionError::Runtime(format!(
                "Service '{}' was given the endpoint assignment of Service '{}'",
                service.name, endpoints.name
            )));
        }
        for port in &service.ports {
            let Some((_, endpoint)) = endpoints.ports.iter().find(|(n, _)| *n == port.name) else {
                return Err(SessionError::ServicePortUnassigned {
                    name: service.name.clone(),
                    port: port.name.clone(),
                });
            };
            // The number was allocated in the declared protocol's space
            // (§9.3 item 3); an assignment in the other space is the
            // scheduler's error, not the Service's.
            if endpoint.protocol != port.protocol {
                return Err(SessionError::Runtime(format!(
                    "Service '{}' port '{}' is declared {} but its endpoint assignment is {}",
                    service.name, port.name, port.protocol, endpoint.protocol
                )));
            }
        }
        if let ServiceHealthCheck::TcpConnect { ports, .. } = &service.health_check {
            for p in ports {
                let Some((_, endpoint)) = endpoints.ports.iter().find(|(n, _)| n == p) else {
                    return Err(SessionError::ServicePortUnassigned {
                        name: service.name.clone(),
                        port: p.clone(),
                    });
                };
                // Model validation restricts TCP_CONNECT to TCP ports
                // (§9.4 item 2).
                if endpoint.protocol != ServicePortProtocol::Tcp {
                    return Err(SessionError::Runtime(format!(
                        "Service '{}': TCP_CONNECT health check names port '{p}', whose \
                         protocol is {}; only TCP ports can be probed",
                        service.name, endpoint.protocol
                    )));
                }
            }
        }
        if matches!(service.health_check, ServiceHealthCheck::Command { .. })
            && service.script.actions.on_health_check.is_none()
        {
            return Err(SessionError::Runtime(format!(
                "Service '{}': health check type is COMMAND but onHealthCheck is not defined",
                service.name
            )));
        }
        // `WrappedService.PortNames` / `.Ports` / `.BindAddresses` /
        // `.Protocols` are parallel lists in *declaration* order (Template
        // Schemas §4.3.1): order the assignment by the Service's `ports`
        // once, here.
        let mut ordered = Vec::with_capacity(endpoints.ports.len());
        for port in &service.ports {
            if let Some(i) = endpoints.ports.iter().position(|(n, _)| *n == port.name) {
                ordered.push(endpoints.ports.remove(i));
            }
        }
        ordered.append(&mut endpoints.ports);
        endpoints.ports = ordered;

        let mut session = Session::with_config(session)?;
        // `onRun` and `onHealthCheck` run at the same time, and a value one
        // registers with `openjd_redacted_env` must be redacted from every
        // later line of every action of the Session (How Jobs Are Run
        // "Stdout/Stderr Messages"): every action shares one redaction set.
        session.share_redactions_across_actions();
        // A child token: the caller's cancel decides the end, and
        // `decide_end` decides it without canceling the caller's token.
        let end_decided = decide_end_on
            .as_ref()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        // RFC 0014 (§4.6 items 6 and 11): the end decision begins the exit
        // of every Environment whose daemon the Service Session runs.
        session.begin_daemon_exit_on(end_decided.clone());
        Ok(Self {
            session,
            service,
            environments,
            environment_profiles,
            environment_parameters,
            endpoints,
            in_scope_endpoints,
            state: ServiceSessionState::Created,
            any_action_ran: false,
            symtab: None,
            service_vars: HashMap::new(),
            on_enter_changes: HashMap::new(),
            status: Arc::new(Mutex::new(ActionStatusFields::new())),
            run: None,
            launch_count: 0,
            wrap_hook_files: None,
            action_check,
            action_refused: std::sync::atomic::AtomicBool::new(false),
            end_decided,
        })
    }

    /// Allocate the ports of the daemons this Service Session runs (RFC
    /// 0014) from `ports`, the record of the numbers in use on the host,
    /// as [`Session::with_host_ports`] does. Call it before
    /// [`enter`](Self::enter).
    #[must_use]
    pub fn with_host_ports(mut self, ports: crate::HostPorts) -> Self {
        self.session.set_host_ports(ports);
        self
    }

    // --- Accessors ---

    /// The underlying Session (working directory, entered Environments,
    /// redaction, the status of Environment actions, …).
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The Service this Session runs.
    pub fn service(&self) -> &Service {
        &self.service
    }

    /// The Service's own endpoint assignment.
    pub fn endpoints(&self) -> &ServiceEndpoints {
        &self.endpoints
    }

    /// The lifecycle phase.
    pub fn state(&self) -> ServiceSessionState {
        self.state
    }

    /// Status of the Service's current or most recent action (`onEnter`,
    /// `onRun`, or `onExit`), or `None` before any has started.
    pub fn action_status(&self) -> Option<ActionStatus> {
        self.lock_status().snapshot()
    }

    /// Number of times `onRun` has been launched in this Session.
    pub fn launch_count(&self) -> u32 {
        self.launch_count
    }

    /// Health of the current/most recent `onRun` instance; `None` before
    /// the first launch.
    pub fn health(&self) -> Option<ServiceHealth> {
        self.run.as_ref().map(|r| r.health_rx.borrow().clone())
    }

    /// How the most recent `onRun` instance exited; `None` before the first
    /// launch or while it is still running.
    pub fn run_exit(&self) -> Option<ServiceRunExit> {
        self.run.as_ref().and_then(|r| r.exit_rx.borrow().clone())
    }

    /// A receiver that tracks the current instance's health: `Pending`,
    /// then `Ready` (re-sent whenever its `failed_probes` count changes) or
    /// one of the readiness failures, and `Unhealthy` once
    /// `failureThreshold` consecutive probes fail after READY. Available
    /// after [`launch`](Self::launch); each launch installs a fresh channel.
    pub fn health_watch(&self) -> Option<watch::Receiver<ServiceHealth>> {
        self.run.as_ref().map(|r| r.health_rx.clone())
    }

    /// A receiver that becomes `Some` when the current instance's `onRun`
    /// exits — the asynchronous exit notification a scheduler selects on.
    /// Available after [`launch`](Self::launch); each launch installs a
    /// fresh channel.
    pub fn exit_watch(&self) -> Option<watch::Receiver<Option<ServiceRunExit>>> {
        self.run.as_ref().map(|r| r.exit_rx.clone())
    }

    /// A receiver that becomes `true` once the current instance's `onRun`
    /// process has exited, and stays `true`: once it has, How Jobs Are Run
    /// lifecycle constraint 10 says "the scheduler has learned of the exit". It is set
    /// before [`exit_watch`](Self::exit_watch) carries the exit, which
    /// follows once the rest of `onRun`'s output has been read, for a bounded
    /// time (service-session.md, invariant H): from then on the instance is
    /// not READY, though its exit is not yet published. It stays `false` for
    /// a cross-user `onRun`, whose exit the cross-user helper reports only
    /// when it returns, after its own drain of at most 5 s. Available after [`launch`](Self::launch);
    /// each launch installs a fresh channel.
    pub fn run_process_exit_watch(&self) -> Option<watch::Receiver<bool>> {
        self.run.as_ref().map(|r| r.process_exited_rx.clone())
    }

    /// A thread-safe handle that cancels whichever action of this Session is
    /// running in its main slot — `onEnter`, `onRun`, `onExit`, or an
    /// Environment action — with its own cancelation method. See
    /// [`SessionCancelHandle`]. A concurrent `onHealthCheck` invocation
    /// runs in its own slot and is canceled only by the runtime (when
    /// `onRun` exits, the health check stops probing, or the Session ends).
    pub fn cancel_handle(&self) -> SessionCancelHandle {
        self.session.cancel_handle()
    }

    /// Record that the caller has decided to end this Service Session — its
    /// scope has completed, or it is to be stopped, relaunched in a new
    /// Service Session, or suspended (How Jobs Are Run "Service failure and
    /// restart"). From then on nothing the runtime observes decides the
    /// instance or cancels `onRun`: probing stops (an `onHealthCheck`
    /// invocation in flight is canceled and its result discarded), no probe
    /// result, heartbeat deadline or ready deadline applies, `onRun`'s own
    /// `timeout` no longer fires, an `openjd_service_ready` line is not a
    /// probe, and an `openjd_fail` line only sets the fail message. A
    /// verdict published before the call stands, and `onRun` keeps running
    /// until it exits or the caller cancels it, so a client Environment's
    /// `onExit` still reaches it (lifecycle constraint 6). An instance
    /// whose readiness is still pending stays pending until `onRun` exits,
    /// so [`wait_ready`](Self::wait_ready) and [`start`](Self::start) return
    /// only then. The decision cannot be undone: a later
    /// [`launch`](Self::launch) is refused. [`end`](Self::end) makes it
    /// first. Idempotent.
    ///
    /// RFC 0014 (`ENV_DAEMON`, Template Schemas §4.6 items 6 and 11): the
    /// decision also begins the exit of every Environment whose daemon the
    /// Service Session runs, as canceling `decide_end_on` does: a daemon
    /// that is not READY is canceled at once, a READY one runs on, no
    /// longer probed or relaunched, until its Environment is exited, and
    /// nothing a daemon does that the runtime learns of afterwards is a
    /// failure, of the daemon or of the Service.
    pub fn decide_end(&self) {
        self.end_decided.cancel();
    }

    /// Whether [`decide_end`](Self::decide_end) (or [`end`](Self::end)) has
    /// been called on this Service Session.
    pub fn end_is_decided(&self) -> bool {
        self.end_decided.is_cancelled()
    }

    /// `launch`'s refusal once the end is decided ([`decide_end`](Self::decide_end)).
    fn refuse_if_end_decided(&self) -> Result<(), SessionError> {
        if self.end_is_decided() {
            return Err(SessionError::Runtime(format!(
                "Service '{}': the end of its Service Session has been decided; onRun is not \
                 launched again",
                self.service.name
            )));
        }
        Ok(())
    }

    // --- Lifecycle ---

    /// Enter the Job Environments the Service's Sessions enter
    /// ([`ServiceSessionConfig::environments`]), in order, each with the
    /// Service's own values; resolve the Service's symbol table, embedded files,
    /// `<ServiceScript>.let`, and `variables`; then run `onEnter` if defined.
    ///
    /// # Errors
    ///
    /// Any failure is a *start failure* (How Jobs Are Run "Service failure
    /// and restart"): the state becomes
    /// [`ServiceSessionState::StartFailed`] and only [`end`](Self::end) may
    /// follow. An Environment `onEnter` failure surfaces as
    /// [`SessionError::EnvironmentScriptFailed`]; a Service `onEnter`
    /// failure as [`SessionError::ServiceScriptFailed`].
    pub async fn enter(&mut self) -> Result<(), SessionError> {
        self.require_state(&[ServiceSessionState::Created])?;
        match self.enter_inner().await {
            Ok(()) => {
                self.state = ServiceSessionState::Entered;
                Ok(())
            }
            Err(e) if self.action_refused.load(Ordering::SeqCst) => {
                // Not a failure of the Service: the caller refused an
                // Action (`action_check`), and says why.
                self.state = ServiceSessionState::StartFailed;
                Err(e)
            }
            Err(e) => {
                session_tagged_log!(
                    error,
                    self.session.session_id(),
                    self.log_tag(),
                    LogContent::EXCEPTION_INFO,
                    "Service '{}' failed to start: {e}",
                    self.service.name
                );
                self.state = ServiceSessionState::StartFailed;
                Err(e)
            }
        }
    }

    /// The symbol table `env` is entered with when the Service has
    /// Environment parameter values for it: `values` written onto the
    /// Environment's own symbol table, `env.resolved_symtab`
    /// ([`EnvironmentParameterValues::environment_symbol_table`](openjd_model::job::EnvironmentParameterValues::environment_symbol_table)).
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidEnvironmentParameters`] naming `env` when
    /// `environment_symbol_table` refuses `values`.
    fn environment_symbol_table(
        &self,
        env: &Environment,
        values: &openjd_model::job::EnvironmentParameterValues,
    ) -> Result<openjd_expr::SerializedSymbolTable, SessionError> {
        values
            .environment_symbol_table(&env.resolved_symtab)
            .map_err(|e| SessionError::InvalidEnvironmentParameters {
                environment: env.name.clone(),
                reason: e.to_string(),
            })
    }

    async fn enter_inner(&mut self) -> Result<(), SessionError> {
        self.session
            .log_banner(&format!("Starting Service: {}", self.service.name));

        // Template Schemas §4 item 8: enter the Job
        // Environments the Service's Sessions enter, in order, each with the
        // Service's own values and its own document's profile when it has
        // one. An Environment resolves against the plain Session scope and
        // its own symbol table, onto which the caller has layered the
        // `Service.*` symbols of the Services it lists.
        let environments = std::mem::take(&mut self.environments);
        for (i, env) in environments.iter().enumerate() {
            // RFC 0014 (§4.6 item 2): the entry waits for the daemons of
            // the Environments entered before it to be READY. Wait first, so
            // the check below is asked just before the entry begins, as it
            // is for `onEnter` and `onRun`, not before that wait.
            // A canceled or stopped wait is left to the entry's own, which
            // ends canceled at once; a re-entry's error is the entry's.
            let waited = match self.session.wait_for_daemon_gate().await {
                Ok(crate::DaemonWait::ReentryFailed { error, .. }) => Err(error),
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = waited {
                self.environments = environments;
                return Err(e);
            }
            if let Err(e) = self.check_action(ServiceAction::Environment(i), &environments[i].name)
            {
                self.environments = environments;
                return Err(e);
            }
            let profile = self.environment_profiles.get(i).and_then(Option::as_ref);
            // ENV_PARAMS: the Service's values for this Environment travel
            // in the symbol table it is entered with, written onto its own
            // (`EnvironmentParameterValues::environment_symbol_table`), as
            // `Env.RawParam.*` and, for values other than PATH and
            // LIST[PATH], `Env.Param.*`; the Session binds them for this
            // Environment only.
            let symtab = match self.environment_parameters.get(i).and_then(Option::as_ref) {
                None => env.resolved_symtab.clone(),
                Some(values) => match self.environment_symbol_table(env, values) {
                    Ok(table) => table,
                    Err(e) => {
                        self.environments = environments;
                        return Err(e);
                    }
                },
            };
            let entered = self
                .session
                .enter_environment_with_profile(env, &symtab, None, None, profile)
                .await;
            if let Err(e) = entered {
                self.environments = environments;
                return Err(e);
            }
        }
        self.environments = environments;
        // RFC 0014 (§4.6 items 2 and 11): the Service's own onEnter waits
        // for the daemons of the Environments entered to be READY; a daemon
        // that fails first is a start failure.
        self.session.wait_for_daemons_ready().await?;

        // The Service's symbol table: Param.*/RawParam.*/Job.Name
        // (from its resolved_symtab), Session.WorkingDirectory, the
        // Service.* endpoints in scope (own ports with bindAddress), path
        // mapping (Session.HasPathMappingRules / PathMappingRulesFile),
        // Service.File.*, then <ServiceScript>.let — in the runners' order:
        // allocate file paths → evaluate lets → write file contents.
        let mut symtab = self
            .session
            .build_symbol_table(None, &self.service.resolved_symtab)?;
        // The Service.* endpoints in scope: the Service's own ports with
        // bindAddress, and the port / connectAddress of every Service it may
        // reference.
        let service_symbols =
            build_service_symbol_table(&self.in_scope_endpoints, Some(&self.endpoints)).map_err(
                |e| SessionError::Runtime(format!("Failed to seed Service.* symbols: {e}")),
            )?;
        symtab.merge_from(&service_symbols);
        self.session.materialize_path_mapping(&mut symtab)?;

        let library = self.session.library_arc();
        let script = &self.service.script;
        let mut embedded = None;
        if let Some(files) = script.embedded_files.as_deref() {
            let mut ef = self.session.embedded_files(EmbeddedFilesScope::Service);
            ef.allocate_file_paths(files, &mut symtab)?;
            embedded = Some(ef);
        }
        if let Some(bindings) = script.let_bindings.as_deref() {
            let limits = self.session.limits();
            symtab = crate::let_bindings::evaluate_let_bindings(
                bindings,
                &symtab,
                Some(&library),
                openjd_expr::PathFormat::host(),
                limits.max_eval_memory_bytes,
                limits.max_eval_operations,
            )
            .map_err(|e| SessionError::FormatString {
                context: "let bindings".into(),
                reason: e.to_string(),
            })?;
        }
        if let Some(ef) = embedded {
            // Written once: a Service Session's format-string values are
            // constant for its lifetime, so the content never changes
            // (Template Schemas §9.7.1 rule 1 allows not rewriting
            // an unchanged file, which also keeps a later concurrent action
            // from rewriting a script onRun is still reading).
            ef.write_file_contents(&symtab, Some(&library))?;
        }

        // Service `variables`: resolved once, at service start, with the
        // same checks as an Environment's (§4.4.2).
        self.service_vars = self
            .session
            .resolve_variables(self.service.variables.as_ref(), &symtab, Some(&library))?
            .into_iter()
            .collect();
        self.symtab = Some(Box::new(symtab));

        if let Some(on_enter) = self.resolve_action(ServiceActionKind::Enter)? {
            self.check_action(ServiceAction::OnEnter, &self.service.name)?;
            self.any_action_ran = true;
            self.session
                .log_banner(&format!("Service onEnter: {}", self.service.name));
            let result = self.run_foreground_action(&on_enter, None, true).await?;
            if result.state != ActionState::Success {
                let fail_message = self.lock_status().fail_message.clone();
                let mut reason = failure_reason(&result, fail_message.as_deref());
                // RFC 0014 (§4.6 item 11): a daemon that became FAILED
                // canceled this onEnter; say so.
                if let Some((environment, daemon_reason)) = self.session.failed_daemon() {
                    reason.push_str(&format!(
                        "; the daemon of Environment '{environment}' is FAILED: {daemon_reason}"
                    ));
                }
                return Err(SessionError::ServiceScriptFailed {
                    name: self.service.name.clone(),
                    action: "onEnter".into(),
                    reason,
                });
            }
        }
        Ok(())
    }

    /// Launch `onRun` in the background and begin the health check.
    /// Returns as soon as the process has been handed to the background
    /// driver; observe it with [`wait_ready`](Self::wait_ready),
    /// [`wait_exit`](Self::wait_exit), and the watch receivers.
    ///
    /// The health check runs in two phases (Template Schemas §9.4). Before READY the
    /// first probe runs as soon as `onRun` is launched and one more
    /// `readinessIntervalSeconds` after each failure, until one succeeds while
    /// `onRun` is running (READY), `readinessTimeoutSeconds` elapses, or `onRun`
    /// exits. After READY a probe runs every `healthIntervalSeconds`;
    /// `failureThreshold` consecutive failures make the instance UNHEALTHY, on which
    /// the runtime cancels `onRun` with its cancelation method ("Service failure and
    /// restart" step 2) and stops probing; a success resets the count. For
    /// `TCP_CONNECT` and `COMMAND`, an interval is measured from the end of the
    /// previous probe: a `TCP_CONNECT` probe connects to every listed port; a
    /// `COMMAND` probe is one `onHealthCheck` invocation (sequential, each bounded by
    /// the action's `timeout`, default 30 s), run by the check driver this also
    /// starts. For `STDOUT` the first `openjd_service_ready` line is the readiness
    /// probe; afterwards, only when `healthIntervalSeconds` is given, the runtime
    /// arms a deadline `healthIntervalSeconds` after the later of READY and the most
    /// recent `openjd_service_ready` line — a line before the deadline is a
    /// successful probe and re-arms it, and a deadline that passes without a line is
    /// a failed probe and arms the next.
    ///
    /// Allowed in [`Entered`](ServiceSessionState::Entered) (first launch)
    /// and [`Exited`](ServiceSessionState::Exited) (relaunch within the same
    /// Session: same working directory and ports, `onEnter` not re-run, its
    /// environment variables retained — constraint 5 guarantees the previous
    /// `onRun` has exited). Also allowed in
    /// [`Running`](ServiceSessionState::Running) once that instance's exit
    /// has been published (observed on `exit_watch`, not yet settled by a
    /// `wait_exit`/`end`): the exit is reclaimed first, moving the state to
    /// `Exited`, so a caller may relaunch straight off `exit_watch`.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidServiceState`] in any other state (a `Running`
    /// instance whose `onRun` has not exited). [`SessionError::Runtime`]
    /// once the end of the Service Session has been decided
    /// ([`decide_end`](Self::decide_end)). A failure
    /// to build a wrap hook's scope (`WrappedAction.*` resolution, the
    /// wrapping Environment's `let` bindings or embedded files), or to spawn
    /// the health check's cross-user helper, is returned without changing
    /// the state.
    pub async fn launch(&mut self) -> Result<(), SessionError> {
        // A caller may relaunch straight after observing the exit on
        // `exit_watch()`, while the state is still `Running` (nothing has
        // called `wait_exit`/`end` to settle it). Reclaim that exit here —
        // moving the state to `Exited` — so `launch` is accepted, as the
        // public API documents.
        self.reclaim_run().await;
        self.require_state(&[ServiceSessionState::Entered, ServiceSessionState::Exited])?;
        // RFC 0014 (§4.6 items 2 and 11): onRun, launched or relaunched,
        // waits for the Session's daemons to be READY, and a daemon that
        // fails first fails the launch, using no restart of the Service.
        // An end decided before or during the wait (which it ends, since
        // it begins the daemons' exit) refuses the launch, unless a daemon
        // was already FAILED, which fails it first as a start failure.
        self.session.wait_for_daemons_ready().await?;
        self.refuse_if_end_decided()?;

        self.check_action(ServiceAction::OnRun, &self.service.name)?;
        let sid = self.session.session_id().to_string();
        let run = self
            .resolve_action(ServiceActionKind::Run)?
            .expect("every Service defines onRun");
        let library = run.library.clone();
        let env_vars = self.service_env_vars();
        let plan = self.health_plan()?;
        let check_stop = CancellationToken::new();
        let check = match &plan.probe {
            ProbePlan::Command { .. } => Some(self.prepare_health_check(&env_vars)?),
            _ => None,
        };

        self.launch_count += 1;
        self.any_action_ran = true;
        self.session.log_banner(&format!(
            "Service onRun: {} (launch {})",
            self.service.name, self.launch_count
        ));
        session_tagged_log!(
            info,
            &sid,
            self.log_tag(),
            LogContent::PROCESS_CONTROL,
            "{}",
            plan.describe()
        );

        let cancel_token = self.session.action_cancel_token();
        let (cancel_tx, cancel_rx) = watch::channel(None);
        let run_gate = self
            .session
            .cancel_fields()
            .set_action(cancel_token.clone(), cancel_tx);
        self.session.cancel_fields().set_cancel_method(
            crate::runner::cancel_method_for_action(
                &run.action.cancelation,
                &run.symtab,
                Some(&library),
                self.session.limits(),
                SERVICE_DEFAULT_NOTIFY_PERIOD,
            )
            .ok(),
        );
        let runner = self
            .session
            .new_runner_base(cancel_token, cancel_rx, run_gate);
        let cancel_handle = self.session.cancel_handle();

        {
            let mut status = self.lock_status();
            status.reset();
        }
        self.notify_callback();

        let (message_tx, message_rx) = mpsc::unbounded_channel();
        let (health_tx, health_rx) = watch::channel(ServiceHealth::Pending);
        let (exit_tx, exit_rx) = watch::channel(None);
        let pid_slot = crate::subprocess::PidSlot::default();
        let process_exited_rx = pid_slot.exited_watch();
        let cancel_requested = Arc::new(AtomicBool::new(false));

        let inputs = RunDriverInputs {
            session_id: sid,
            service_name: self.service.name.clone(),
            session_tag: self.session.log_tag().map(str::to_string),
            runner,
            action_name: run.name,
            action: run.action,
            symtab: run.symtab,
            library,
            env_vars,
            plan,
            status: self.status.clone(),
            callback: self.session.callback_arc(),
            health_tx,
            exit_tx,
            pid_slot,
            message_tx,
            message_rx,
            cancel_requested: cancel_requested.clone(),
            cancel_handle,
            check,
            check_stop: check_stop.clone(),
            end_decided: self.end_decided.clone(),
            daemon_failure: Some(self.session.daemon_failure_watch()),
        };
        let join = tokio::spawn(drive_run(inputs));
        self.run = Some(RunInstance {
            health_rx,
            exit_rx,
            process_exited_rx,
            join: Some(join),
            cancel_requested,
            check_stop,
        });
        self.state = ServiceSessionState::Running;
        Ok(())
    }

    /// Resolve `onHealthCheck` (or `onWrapServiceHealthCheck`) and
    /// build its runner: the second action slot, with its own cancel slot,
    /// its own cross-user helper when the Session is cross-user, and its log
    /// attribution tag.
    fn prepare_health_check(
        &mut self,
        env_vars: &HashMap<String, Option<String>>,
    ) -> Result<CheckDriverInputs, SessionError> {
        let check = self
            .resolve_action(ServiceActionKind::HealthCheck)?
            .ok_or_else(|| {
                SessionError::Runtime(format!(
                    "Service '{}': health check type is COMMAND but onHealthCheck is not defined",
                    self.service.name
                ))
            })?;
        let helper = self.session.spawn_detached_helper()?;
        let parent_token = self.session.action_cancel_token();
        let (_placeholder_tx, placeholder_rx) = watch::channel(None);
        let (mut runner, slot, handle_route) = self.session.new_detached_runner_base(
            parent_token.child_token(),
            placeholder_rx,
            helper,
        );
        runner.action_tag = Some(check.name.to_string());
        Ok(CheckDriverInputs {
            session_id: self.session.session_id().to_string(),
            subject: service_subject(&self.service.name),
            session_tag: self.session.log_tag().map(str::to_string),
            runner,
            action_name: check.name,
            action: check.action,
            symtab: check.symtab,
            library: check.library,
            env_vars: env_vars.clone(),
            slot,
            handle_route,
            parent_token,
        })
    }

    /// [`enter`](Self::enter), [`launch`](Self::launch), then
    /// [`wait_ready`](Self::wait_ready): the whole "start a Service"
    /// sequence of *How Jobs Are Run*. The returned health is either
    /// `Ready` or one of the readiness-failure variants; a start failure is
    /// an `Err`. Once the end is decided before readiness is
    /// ([`decide_end`](Self::decide_end)), it returns only when `onRun`
    /// exits, as [`wait_ready`](Self::wait_ready) does.
    ///
    /// # Errors
    ///
    /// As [`enter`](Self::enter) and [`launch`](Self::launch).
    pub async fn start(&mut self) -> Result<ServiceHealth, SessionError> {
        self.enter().await?;
        self.launch().await?;
        self.wait_ready().await
    }

    /// Wait until the current instance's readiness phase is decided —
    /// READY, or one of the readiness failures — and return that
    /// [`ServiceHealth`]. Returns immediately once it is decided (including
    /// `Unhealthy`, for an instance that was READY and has since failed).
    /// Once the end of the Service Session is decided
    /// ([`decide_end`](Self::decide_end)) while readiness is still pending,
    /// nothing but `onRun`'s exit decides it, so this returns
    /// `ExitedBeforeReady` only when `onRun` exits: a caller that decides
    /// the end should not wait on it alone.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidServiceState`] if `onRun` has never been
    /// launched.
    pub async fn wait_ready(&self) -> Result<ServiceHealth, SessionError> {
        let mut rx = self.require_run()?.health_rx.clone();
        loop {
            let current = rx.borrow_and_update().clone();
            if current.is_terminal() {
                return Ok(current);
            }
            if rx.changed().await.is_err() {
                // The driver is gone without a terminal value: it exited.
                return Ok(ServiceHealth::ExitedBeforeReady);
            }
        }
    }

    /// Wait until the current instance's `onRun` has exited and return how.
    /// Returns immediately once it has.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidServiceState`] if `onRun` has never been
    /// launched.
    pub async fn wait_exit(&mut self) -> Result<ServiceRunExit, SessionError> {
        let mut rx = self.require_run()?.exit_rx.clone();
        let exit = loop {
            if let Some(exit) = rx.borrow_and_update().clone() {
                break exit;
            }
            if rx.changed().await.is_err() {
                break ServiceRunExit {
                    state: ActionState::Failed,
                    exit_code: None,
                    canceled: false,
                    unhealthy: None,
                    reported_failure: None,
                    fail_message: Some("onRun driver ended without reporting an exit".into()),
                    stdout: String::new(),
                };
            }
        };
        self.reclaim_run().await;
        Ok(exit)
    }

    /// Cancel the running `onRun` with the action's `cancelation` method
    /// (`NOTIFY_THEN_TERMINATE` grace capped at `time_limit`; `Some(0)`
    /// terminates immediately). The resulting exit reports
    /// `canceled: true`. Returns `false` when no `onRun` is running —
    /// including when it has already exited and that exit is published but
    /// not yet settled (there is nothing left to cancel).
    pub fn cancel_run(&self, time_limit: Option<Duration>) -> bool {
        if self.state != ServiceSessionState::Running {
            return false;
        }
        let Some(run) = self.run.as_ref() else {
            return false;
        };
        // The onRun has already exited (its exit is published, awaiting a
        // `wait_exit`/`launch`/`end` to settle the state): nothing to cancel.
        if run.exit_rx.borrow().is_some() {
            return false;
        }
        run.cancel_requested.store(true, Ordering::SeqCst);
        session_tagged_log!(
            info,
            self.session.session_id(),
            self.log_tag(),
            LogContent::PROCESS_CONTROL,
            "Canceling Service '{}' onRun",
            self.service.name
        );
        self.session.cancel_handle().cancel(time_limit, false)
    }

    /// End the Service Session per constraint 7: cancel a running `onRun`
    /// and wait for it to exit; run `onExit` (default timeout 300 s) if it
    /// is defined and any action of the Service has run; exit the entered
    /// Environments in reverse order; end the inner Session with
    /// [`Session::cleanup`], which deletes the working directory unless
    /// its `retain_working_dir` is set.
    ///
    /// Every step runs regardless of earlier failures; the first error is
    /// returned once teardown is complete. An `onExit` failure is
    /// [`SessionError::ServiceScriptFailed`] — reported, but per RFC 0009 it
    /// does not change the outcome of the scope.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidServiceState`] when already ended; otherwise
    /// the first teardown failure.
    pub async fn end(&mut self) -> Result<(), SessionError> {
        if self.state == ServiceSessionState::Ended {
            return Err(SessionError::InvalidServiceState {
                expected: vec![
                    ServiceSessionState::Created,
                    ServiceSessionState::Entered,
                    ServiceSessionState::Running,
                    ServiceSessionState::Exited,
                    ServiceSessionState::StartFailed,
                ],
                current: self.state,
            });
        }
        self.session
            .log_banner(&format!("Ending Service: {}", self.service.name));
        // The end is decided before onRun is canceled, so nothing observed
        // during its cancelation (a probe, a heartbeat deadline, an
        // openjd_fail line) is taken as a verdict (invariant E). The
        // decision also begins the exit of every Environment whose daemon
        // the Service Session runs (RFC 0014, §4.6 items 6 and 11), before
        // the Service's own actions are canceled, so nothing its daemons do
        // that the runtime learns of from now on is a failure.
        self.decide_end();
        let mut first_error: Option<SessionError> = None;

        if self.state == ServiceSessionState::Running {
            self.cancel_run(None);
            if let Err(e) = self.wait_exit().await {
                first_error.get_or_insert(e);
            }
        }
        self.reclaim_run().await;

        if self.any_action_ran {
            match self.resolve_action(ServiceActionKind::Exit) {
                Ok(Some(on_exit)) => {
                    self.session
                        .log_banner(&format!("Service onExit: {}", self.service.name));
                    match self
                        .run_foreground_action(&on_exit, Some(SERVICE_EXIT_DEFAULT_TIMEOUT), false)
                        .await
                    {
                        Ok(result) if result.state == ActionState::Success => {}
                        Ok(result) => {
                            let fail_message = self.lock_status().fail_message.clone();
                            first_error.get_or_insert(SessionError::ServiceScriptFailed {
                                name: self.service.name.clone(),
                                action: "onExit".into(),
                                reason: failure_reason(&result, fail_message.as_deref()),
                            });
                        }
                        Err(e) => {
                            first_error.get_or_insert(e);
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }

        // Exit the Environments in reverse (a failed onEnter still counts
        // as entered, exactly as in a Task Session).
        let entered: Vec<_> = self.session.environments_entered().to_vec();
        for id in entered.iter().rev() {
            if let Err(e) = self.session.exit_environment(id, None, false, None).await {
                first_error.get_or_insert(e);
            }
        }

        self.session.cleanup();
        self.state = ServiceSessionState::Ended;
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // --- Internals ---

    /// The tag every record this Service Session logs itself carries: the
    /// Session's [`SessionConfig::log_tag`](crate::session::SessionConfig::log_tag),
    /// as its actions' records do.
    fn log_tag(&self) -> LogTag<'_> {
        LogTag {
            session: self.session.log_tag(),
            action: None,
        }
    }

    /// The one place a Service Session asks
    /// [`ServiceSessionConfig::action_check`] whether it may begin `action`
    /// (`name` names its Environment, or the Service): every Action it lists
    /// passes here before it begins.
    fn check_action(&self, action: ServiceAction, name: &str) -> Result<(), SessionError> {
        let Some(check) = &self.action_check else {
            return Ok(());
        };
        check(action).map_err(|reason| {
            self.action_refused.store(true, Ordering::SeqCst);
            let what = match action {
                ServiceAction::Environment(_) => format!("Environment '{name}' was not entered"),
                ServiceAction::OnEnter => format!("Service '{name}' onEnter was not begun"),
                ServiceAction::OnRun => format!("Service '{name}' onRun was not launched"),
            };
            SessionError::Runtime(format!("{what}: {reason}"))
        })
    }

    fn require_state(&self, expected: &[ServiceSessionState]) -> Result<(), SessionError> {
        if expected.contains(&self.state) {
            Ok(())
        } else {
            Err(SessionError::InvalidServiceState {
                expected: expected.to_vec(),
                current: self.state,
            })
        }
    }

    fn require_run(&self) -> Result<&RunInstance, SessionError> {
        self.run.as_ref().ok_or(SessionError::InvalidServiceState {
            expected: vec![ServiceSessionState::Running, ServiceSessionState::Exited],
            current: self.state,
        })
    }

    fn lock_status(&self) -> std::sync::MutexGuard<'_, ActionStatusFields> {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn notify_callback(&self) {
        if let Some(cb) = self.session.callback_arc() {
            if let Some(status) = self.action_status() {
                cb(self.session.session_id(), &status);
            }
        }
    }

    /// Await the background driver once its `onRun` has exited, restoring
    /// the runner (and cross-user helper) to the Session and recording the
    /// redacted values it collected. No-op when nothing is outstanding.
    async fn reclaim_run(&mut self) {
        let Some(run) = self.run.as_mut() else {
            return;
        };
        // Only reclaim once the driver task has finished — it finishes when
        // `onRun` exits (publishing the exit) or when the task itself ends
        // without reporting one (e.g. a panic, which `wait_exit` turns into
        // a synthetic exit). Joining a still-live driver would block, so
        // `launch` — which calls this eagerly, before any `wait_exit` — must
        // not. A finished-but-unpublished driver is still reclaimed, so the
        // state leaves `Running`.
        let Some(join) = run.join.as_ref() else {
            return;
        };
        if run.exit_rx.borrow().is_none() && !join.is_finished() {
            return;
        }
        let join = run.join.take().expect("checked above");
        match join.await {
            Ok(output) => {
                self.session.restore_runner_base(output.runner);
                self.session.add_redacted_values(output.redacted_values);
            }
            Err(e) => {
                session_tagged_log!(
                    error,
                    self.session.session_id(),
                    self.log_tag(),
                    LogContent::EXCEPTION_INFO,
                    "Service '{}' onRun driver task failed: {e}",
                    self.service.name
                );
            }
        }
        self.session.cancel_fields().reset();
        if self.state == ServiceSessionState::Running {
            self.state = ServiceSessionState::Exited;
        }
    }

    /// The process environment of a Service action: the Session's
    /// cumulative variables (process env, `OPENJD_SESSION_WORKING_DIR`, the
    /// entered Environments' `variables` and `openjd_env` changes), then the
    /// Service's `variables`, then `onEnter`'s changes — lowest to highest
    /// precedence (Template Schemas §9.7).
    fn service_env_vars(&self) -> HashMap<String, Option<String>> {
        let mut env = self.session.evaluate_env_vars(None);
        for (k, v) in &self.service_vars {
            env.insert(k.clone(), Some(v.clone()));
        }
        for (k, v) in &self.on_enter_changes {
            env.insert(k.clone(), v.clone());
        }
        env
    }

    /// Resolve the health check against the endpoint assignment.
    fn health_plan(&self) -> Result<HealthPlan, SessionError> {
        let check = &self.service.health_check;
        let probe = match check {
            ServiceHealthCheck::TcpConnect {
                ports,
                readiness_interval_seconds,
                ..
            } => {
                let mut targets = Vec::with_capacity(ports.len());
                for port_name in ports {
                    let (_, endpoint) = self
                        .endpoints
                        .ports
                        .iter()
                        .find(|(n, _)| n == port_name)
                        .ok_or_else(|| SessionError::ServicePortUnassigned {
                        name: self.service.name.clone(),
                        port: port_name.clone(),
                    })?;
                    targets.push((
                        port_name.clone(),
                        probe_address(&endpoint.bind_address),
                        endpoint.port,
                    ));
                }
                ProbePlan::TcpConnect {
                    targets,
                    readiness_interval: Duration::from_secs(*readiness_interval_seconds),
                }
            }
            ServiceHealthCheck::Stdout { .. } => ProbePlan::Stdout,
            ServiceHealthCheck::Command {
                readiness_interval_seconds,
                ..
            } => ProbePlan::Command {
                readiness_interval: Duration::from_secs(*readiness_interval_seconds),
            },
        };
        Ok(HealthPlan {
            probe,
            readiness_timeout: Duration::from_secs(check.readiness_timeout_seconds()),
            health_interval: check.health_interval_seconds().map(Duration::from_secs),
            failure_threshold: check.failure_threshold(),
        })
    }

    /// The Service action to run for `kind`: `None` when the Service does not
    /// define it (`onEnter`, `onHealthCheck`, `onExit` are optional; `onRun`
    /// always resolves). When the entered stack contains a wrapping
    /// Environment which defines the corresponding `onWrapService*` hook, the
    /// hook is returned instead, with its scope built as for RFC 0008's
    /// hooks: the Session's base scope, the wrapping Environment's
    /// `Env.File.*`, its frozen symbol table and `let` bindings, then
    /// `WrappedAction.*` (resolved against the Service's own scope) and
    /// `WrappedService.*`. A hook never runs for an action the Service does
    /// not define ("nothing to replace").
    fn resolve_action(
        &mut self,
        kind: ServiceActionKind,
    ) -> Result<Option<ResolvedAction>, SessionError> {
        let actions = &self.service.script.actions;
        let inner = match kind {
            ServiceActionKind::Enter => actions.on_enter.as_ref(),
            ServiceActionKind::Run => Some(&actions.on_run),
            ServiceActionKind::HealthCheck => actions.on_health_check.as_ref(),
            ServiceActionKind::Exit => actions.on_exit.as_ref(),
        };
        let Some(inner) = inner.cloned() else {
            return Ok(None);
        };
        let inner_symtab = self
            .symtab
            .clone()
            .expect("symtab is built before any Service action runs");

        let hooks = self.session.service_wrap_hooks()?;
        let hook = hooks.as_ref().and_then(|h| match kind {
            ServiceActionKind::Enter => h.on_enter.clone(),
            ServiceActionKind::Run => h.on_run.clone(),
            ServiceActionKind::HealthCheck => h.on_health_check.clone(),
            ServiceActionKind::Exit => h.on_exit.clone(),
        });
        let (Some(hooks), Some(hook)) = (hooks, hook) else {
            return Ok(Some(ResolvedAction {
                name: kind.name(),
                action: inner,
                symtab: inner_symtab,
                library: self.session.library_arc(),
            }));
        };

        let sid = self.session.session_id().to_string();
        session_tagged_log!(
            info,
            &sid,
            self.log_tag(),
            LogContent::PROCESS_CONTROL,
            "Service '{}' {}: running {} of wrapping Environment '{}' in its place",
            self.service.name,
            kind.name(),
            kind.hook_name(),
            hooks.scope.name
        );
        let library = self.session.library_arc();
        let mut hook_symtab = self.session.wrap_hook_base_symtab()?;

        // The wrapping Environment's embedded files: paths registered before
        // the seed so its `let` bindings can reference `Env.File.*`; contents
        // written once per Service Session (rule 1 — see `wrap_hook_files`).
        let mut first_use = false;
        match &self.wrap_hook_files {
            Some(cached) => cached.register_file_paths(&mut hook_symtab)?,
            None => {
                if let Some(files) = hooks.embedded_files.as_deref().filter(|f| !f.is_empty()) {
                    let mut ef = self.session.embedded_files(EmbeddedFilesScope::Env);
                    ef.allocate_file_paths(files, &mut hook_symtab)?;
                    self.wrap_hook_files = Some(ef);
                    first_use = true;
                }
            }
        }
        // The Service's own strings (WrappedAction.*) resolve with the
        // Session's library — the Service's document's; the hook and the
        // wrapping Environment's scope with that Environment's document's.
        seed_wrapped_action_symbols(
            &mut hook_symtab,
            &hooks.scope,
            &inner_symtab,
            &inner,
            WrappedContext::Service(&self.endpoints),
            &self.wrapped_env_vars(),
            WrapLibraries {
                inner: Some(&library),
                hook: Some(&hooks.library),
            },
            self.session.limits(),
            &format!("Service {}", kind.name()),
        )?;
        if first_use {
            if let Some(ef) = &self.wrap_hook_files {
                ef.write_file_contents(&hook_symtab, Some(&hooks.library))?;
            }
        }
        Ok(Some(ResolvedAction {
            name: kind.hook_name(),
            action: hook,
            symtab: Box::new(hook_symtab),
            library: hooks.library,
        }))
    }

    /// The session-defined variables a Service's wrapped action would have
    /// run with, for `WrappedAction.Environment`: the entered Environments'
    /// `variables` and `openjd_env` exports (as for every RFC 0008 hook),
    /// then the Service's `variables`, then `onEnter`'s `openjd_env` /
    /// `openjd_unset_env` changes — the same layering as the process
    /// environment of the action itself. Host-inherited variables are
    /// excluded, as RFC 0008 requires.
    fn wrapped_env_vars(&self) -> HashMap<String, String> {
        let mut env = self.session.live_session_env_vars();
        for (k, v) in &self.service_vars {
            env.insert(k.clone(), v.clone());
        }
        for (k, v) in &self.on_enter_changes {
            match v {
                Some(v) => {
                    env.insert(k.clone(), v.clone());
                }
                None => {
                    env.remove(k);
                }
            }
        }
        env
    }

    /// Run `onEnter` or `onExit` (or the hook wrapping it) to completion in
    /// the foreground, processing its `openjd_*` messages as they arrive.
    /// `honor_env_messages` is true for `onEnter` only (Template Schemas
    /// §9.7); from `onExit` they are ignored.
    async fn run_foreground_action(
        &mut self,
        resolved: &ResolvedAction,
        default_timeout: Option<Duration>,
        honor_env_messages: bool,
    ) -> Result<SubprocessResult, SessionError> {
        let ResolvedAction {
            name: phase,
            action,
            symtab,
            library,
        } = resolved;
        let env_vars = self.service_env_vars();

        let cancel_token = self.session.action_cancel_token();
        let (cancel_tx, cancel_rx) = watch::channel(None);
        let run_gate = self
            .session
            .cancel_fields()
            .set_action(cancel_token.clone(), cancel_tx);
        if honor_env_messages {
            // RFC 0014 (§4.6 items 5 and 11): a daemon that becomes FAILED
            // cancels the Service's onEnter, which fails: a start failure.
            self.session.cancel_on_daemon_failure();
        }
        self.session.cancel_fields().set_cancel_method(
            crate::runner::cancel_method_for_action(
                &action.cancelation,
                symtab,
                Some(library),
                self.session.limits(),
                SERVICE_DEFAULT_NOTIFY_PERIOD,
            )
            .ok(),
        );
        let mut runner = self
            .session
            .new_runner_base(cancel_token, cancel_rx, run_gate);
        self.lock_status().reset();
        self.notify_callback();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let redactions_enabled = self.session.redactions_are_enabled();
        let result = {
            let run_fut = Box::pin(runner.run_action(
                action,
                symtab,
                Some(library),
                &env_vars,
                tx,
                default_timeout,
                SERVICE_DEFAULT_NOTIFY_PERIOD,
            ));
            tokio::pin!(run_fut);
            let mut result = None;
            loop {
                tokio::select! {
                    biased;
                    msg = rx.recv(), if result.is_none() => {
                        if let Some(msg) = msg {
                            self.apply_foreground_message(msg, phase, honor_env_messages, redactions_enabled);
                        }
                    }
                    r = &mut run_fut, if result.is_none() => {
                        result = Some(r);
                    }
                    else => break,
                }
                if result.is_some() {
                    while let Ok(msg) = rx.try_recv() {
                        self.apply_foreground_message(
                            msg,
                            phase,
                            honor_env_messages,
                            redactions_enabled,
                        );
                    }
                    break;
                }
            }
            result.expect("loop guarantees result is Some")
        };
        self.session.restore_runner_base(runner);
        self.session.cancel_fields().reset();

        let result = match result {
            Ok(r) => r,
            Err(e) => {
                session_tagged_log!(
                    error,
                    self.session.session_id(),
                    self.log_tag(),
                    LogContent::EXCEPTION_INFO,
                    "Service '{}' {phase} failed to run: {e}",
                    self.service.name
                );
                {
                    let mut status = self.lock_status();
                    status.fail_message = Some(e.to_string());
                    status.finish(ActionState::Failed, None);
                }
                self.notify_callback();
                return Err(e);
            }
        };
        let mut result = result;
        if honor_env_messages
            && result.state == ActionState::Success
            && self.session.failed_daemon().is_some()
        {
            // RFC 0014 (§4.6 items 5 and 11): the Service's onEnter, whose
            // end is taken once a daemon of its Session is FAILED, fails,
            // though it ended before the daemon's owner could cancel it.
            result.state = ActionState::Failed;
        }
        self.lock_status().finish(result.state, result.exit_code);
        self.notify_callback();
        Ok(result)
    }

    fn apply_foreground_message(
        &mut self,
        msg: ActionMessage,
        phase: &str,
        honor_env_messages: bool,
        redactions_enabled: bool,
    ) {
        let sid = self.session.session_id().to_string();
        let subject = service_subject(&self.service.name);
        match msg {
            ActionMessage::Progress(v) => self.lock_status().progress = Some(v),
            ActionMessage::Status(s) => self.lock_status().status_message = Some(s),
            ActionMessage::Fail(s) => self.lock_status().fail_message = Some(s),
            ActionMessage::SetEnv { name, value } => {
                if honor_env_messages {
                    self.on_enter_changes
                        .insert(normalize_env_key(&name), Some(value));
                } else {
                    log_env_message_ignored(
                        &sid,
                        self.log_tag(),
                        &subject,
                        phase,
                        "openjd_env",
                        SERVICE_ENV_MESSAGE_NOTE,
                    );
                }
            }
            ActionMessage::UnsetEnv { name } => {
                if honor_env_messages {
                    self.on_enter_changes.insert(normalize_env_key(&name), None);
                } else {
                    log_env_message_ignored(
                        &sid,
                        self.log_tag(),
                        &subject,
                        phase,
                        "openjd_unset_env",
                        SERVICE_ENV_MESSAGE_NOTE,
                    );
                }
            }
            ActionMessage::RedactedEnv { name, value } => {
                if honor_env_messages {
                    if redactions_enabled {
                        self.on_enter_changes
                            .insert(normalize_env_key(&name), Some(value.clone()));
                    }
                } else {
                    log_env_message_ignored(
                        &sid,
                        self.log_tag(),
                        &subject,
                        phase,
                        "openjd_redacted_env",
                        SERVICE_ENV_MESSAGE_NOTE,
                    );
                }
                self.session.add_redacted_values([value]);
            }
            ActionMessage::ServiceReady(_) => {
                session_tagged_log!(
                    info,
                    &sid,
                    self.log_tag(),
                    LogContent::PROCESS_CONTROL,
                    "Ignoring openjd_service_ready from Service '{}' {phase}: it is honored only from onRun",
                    self.service.name
                );
            }
            ActionMessage::CancelMarkFailed { fail_message } => {
                if honor_env_messages {
                    self.lock_status().fail_message = Some(fail_message);
                    self.session.cancel_handle().cancel(None, true);
                } else {
                    log_env_message_ignored(
                        &sid,
                        self.log_tag(),
                        &subject,
                        phase,
                        "malformed openjd env",
                        SERVICE_ENV_MESSAGE_NOTE,
                    );
                }
            }
        }
        self.notify_callback();
    }
}

impl Drop for ServiceSession {
    fn drop(&mut self) {
        if self.state != ServiceSessionState::Ended {
            // The inner Session's Drop removes the working directory unless
            // its `retain_working_dir` keeps it; the background onRun, if
            // any, is detached and keeps running until its own cancel token
            // (a child of the caller's, if given) fires.
            log::warn!(
                target: "openjd.sessions",
                "ServiceSession for Service '{}' was dropped without calling end(). \
                 A running onRun is not stopped and onExit does not run.",
                self.service.name
            );
            if let Some(run) = self.run.as_ref() {
                // Stop the onHealthCheck driver (it is owned by the onRun
                // driver task, which is aborted next).
                run.check_stop.cancel();
                if let Some(join) = run.join.as_ref() {
                    join.abort();
                }
            }
        }
    }
}

/// How the log names a Service: `Service '<name>'`.
fn service_subject(name: &str) -> String {
    format!("Service '{name}'")
}

/// Why an environment-variable message from a Service action other than
/// `onEnter` is ignored, for its log line.
const SERVICE_ENV_MESSAGE_NOTE: &str =
    "environment variable messages are honored only from onEnter";

pub(crate) fn format_exit_code(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exit code: {c}"),
        None => "exit code: N/A".to_string(),
    }
}

/// The `reason` of a [`SessionError::ServiceScriptFailed`] for a finished
/// foreground action. An `openjd_fail` message the action emitted accompanies
/// the reason (Template Schemas §9.7: the message is the failure's reason).
fn failure_reason(result: &SubprocessResult, fail_message: Option<&str>) -> String {
    let base = match result.state {
        ActionState::Canceled => "canceled".to_string(),
        ActionState::Timeout => "timed out".to_string(),
        _ => format_exit_code(result.exit_code),
    };
    match fail_message {
        // The action exited 0 and failed only because it emitted
        // `openjd_fail` (the crate's rule for every action; see open question
        // Q1 in specs/service-extension-status.md): lead with the cause.
        Some(msg) if !msg.is_empty() && result.exit_code == Some(0) => {
            format!("openjd_fail: {msg} ({base})")
        }
        Some(msg) if !msg.is_empty() => format!("{base}; openjd_fail: {msg}"),
        _ => base,
    }
}

pub(crate) fn log_env_message_ignored(
    session_id: &str,
    tag: LogTag<'_>,
    subject: &str,
    phase: &str,
    what: &str,
    note: &str,
) {
    session_tagged_log!(
        info,
        session_id,
        tag,
        LogContent::PROCESS_CONTROL,
        "Ignoring {what} from {subject} {phase}: {note}"
    );
}

/// The address a `TCP_CONNECT` probe connects to for a port bound at
/// `bind_address`: the loopback address of the same family when the bind
/// address is a wildcard (`0.0.0.0` / `::`, which cannot be connected to on
/// every operating system), otherwise the bind address itself.
fn probe_address(bind_address: &str) -> String {
    match bind_address.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) if ip.is_unspecified() => "127.0.0.1".to_string(),
        Ok(IpAddr::V6(ip)) if ip.is_unspecified() => "::1".to_string(),
        _ => bind_address.to_string(),
    }
}

/// One `TCP_CONNECT` probe (Template Schemas §9.4 item 1): connect to every
/// target and close each connection as soon as it is made. `Ok` iff every
/// connection succeeded within `within` of the probe's start; otherwise the
/// port that failed, and why.
///
/// The connections are made concurrently, so that the probe "fails once any
/// of its connections is refused or fails", even while another is still
/// pending, and so that the probe as a whole, however many ports it lists,
/// is "abandoned and fails" once `within` ([`tcp_probe_bound`]) has passed
/// with a connection still pending. When several connections fail in the
/// same poll, the first of them in `targets` order is named; when the bound
/// passes, the first target still pending is.
pub(crate) async fn tcp_probe(targets: &[(String, String, u16)], within: Duration) -> ProbeResult {
    type Connect<'a> = std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<tokio::net::TcpStream>> + Send + 'a>,
    >;
    // Joined for the message as §9.3 joins an address and a port: an IPv6
    // literal in brackets.
    let endpoint = |address: &str, port: u16| {
        if address.contains(':') {
            format!("[{address}]:{port}")
        } else {
            format!("{address}:{port}")
        }
    };
    // One slot per target: `Some` while its connection is pending.
    let mut pending: Vec<Option<Connect<'_>>> = targets
        .iter()
        .map(|(_, address, port)| {
            Some(Box::pin(tokio::net::TcpStream::connect((address.as_str(), *port))) as Connect<'_>)
        })
        .collect();
    let all = std::future::poll_fn(|cx| {
        let mut done = true;
        for (i, slot) in pending.iter_mut().enumerate() {
            let Some(connect) = slot else { continue };
            match std::future::Future::poll(connect.as_mut(), cx) {
                // Connected: the stream is dropped, which closes it.
                std::task::Poll::Ready(Ok(_stream)) => *slot = None,
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Some((i, e))),
                std::task::Poll::Pending => done = false,
            }
        }
        if done {
            std::task::Poll::Ready(None)
        } else {
            std::task::Poll::Pending
        }
    });
    match tokio::time::timeout(within, all).await {
        Ok(None) => ProbeResult::Ok,
        Ok(Some((i, e))) => {
            let (name, address, port) = &targets[i];
            ProbeResult::Failed(format!(
                "TCP connect to port '{name}' ({}) failed: {e}",
                endpoint(address, *port)
            ))
        }
        Err(_) => {
            let i = pending
                .iter()
                .position(Option::is_some)
                .expect("a probe that timed out has a connection pending");
            let (name, address, port) = &targets[i];
            ProbeResult::Failed(format!(
                "TCP connect to port '{name}' ({}) did not succeed within {}s",
                endpoint(address, *port),
                within.as_secs()
            ))
        }
    }
}

/// The health check's view of one `onRun` instance: which phase it is in
/// and how many consecutive probes have failed in phase 2. Owned by the
/// `onRun` driver, which also applies `onRun`'s `openjd_*` messages through
/// it (the `STDOUT` probe *is* a message).
pub(crate) struct HealthTracker<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) subject: &'a str,
    /// The Session's log tag, for the per-probe lines.
    pub(crate) tag: LogTag<'a>,
    /// The name of the action running as `onRun` (`onRun`, or
    /// `onWrapServiceRun` when wrapped), for log lines.
    pub(crate) action_name: &'a str,
    /// The health check type, for log lines.
    pub(crate) check_type: &'static str,
    /// Whether `openjd_service_ready` is honored (type `STDOUT`).
    pub(crate) stdout_check: bool,
    /// Whether `openjd_progress` and `openjd_status` lines update the
    /// action status: `true` for a Service's `onRun`, `false` for a
    /// daemon's `onDaemonRun` (RFC 0014, Template Schemas §4.6 item 7),
    /// whose lines are logged as ignored.
    pub(crate) honor_status_messages: bool,
    /// Why an environment variable message is ignored, for its log line.
    pub(crate) env_message_note: &'static str,
    pub(crate) failure_threshold: u64,
    pub(crate) status: &'a Arc<Mutex<ActionStatusFields>>,
    pub(crate) callback: Option<&'a SharedCallback>,
    pub(crate) health_tx: &'a watch::Sender<ServiceHealth>,
    pub(crate) phase: HealthPhase,
    /// Values from `openjd_redacted_env` lines; see [`RunDriverOutput`].
    pub(crate) redacted_values: Vec<String>,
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
    pub(crate) fn lock_status(&self) -> std::sync::MutexGuard<'_, ActionStatusFields> {
        self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn notify(&self) {
        if let Some(cb) = self.callback {
            if let Some(snapshot) = self.lock_status().snapshot() {
                cb(self.session_id, &snapshot);
            }
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.phase == HealthPhase::Pending
    }

    /// Log one ignored `openjd_progress` or `openjd_status` line (see
    /// [`HealthTracker::honor_status_messages`]).
    pub(crate) fn log_status_message_ignored(&self, what: &str) {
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

    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.phase, HealthPhase::Ready { .. })
    }

    /// Phase 1 → 2: the first successful probe while `onRun` runs.
    pub(crate) fn set_ready(&mut self, message: Option<String>) {
        self.phase = HealthPhase::Ready { failed_probes: 0 };
        session_tagged_log!(
            info,
            self.session_id,
            self.tag,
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
    pub(crate) fn set_timed_out(&mut self, readiness_timeout: Duration) {
        self.phase = HealthPhase::Stopped;
        session_tagged_log!(
            error,
            self.session_id,
            self.tag,
            LogContent::PROCESS_CONTROL,
            "{} did not become READY within {}s ({} health check)",
            self.subject,
            readiness_timeout.as_secs(),
            self.check_type
        );
        let _ = self.health_tx.send(ServiceHealth::TimedOut);
    }

    /// `onRun` exited while phase 1 was undecided.
    pub(crate) fn set_exited_before_ready(&mut self) {
        self.phase = HealthPhase::Stopped;
        session_tagged_log!(
            error,
            self.session_id,
            self.tag,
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
    pub(crate) fn set_reported_failure(&mut self, message: String) {
        self.phase = HealthPhase::Stopped;
        let _ = self.health_tx.send(ServiceHealth::Failed { message });
    }

    /// Apply a phase-2 probe result. Returns `Some` when the instance has
    /// just become UNHEALTHY (`failureThreshold` reached); the caller stops
    /// probing and cancels `onRun`.
    pub(crate) fn apply_health_probe(&mut self, result: ProbeResult) -> Option<ServiceUnhealthy> {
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
                    session_tagged_log!(
                        error,
                        self.session_id,
                        self.tag,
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
    pub(crate) fn publish_ready_count(&self) {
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
    pub(crate) fn stop_for_exit(&mut self) {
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
    pub(crate) fn apply(&mut self, msg: ActionMessage, running: bool) -> Applied {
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
                    session_tagged_log!(
                        info,
                        self.session_id,
                        self.tag,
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
                    self.tag,
                    self.subject,
                    self.action_name,
                    "openjd_env",
                    self.env_message_note,
                );
            }
            ActionMessage::UnsetEnv { .. } => {
                log_env_message_ignored(
                    self.session_id,
                    self.tag,
                    self.subject,
                    self.action_name,
                    "openjd_unset_env",
                    self.env_message_note,
                );
            }
            ActionMessage::RedactedEnv { value, .. } => {
                log_env_message_ignored(
                    self.session_id,
                    self.tag,
                    self.subject,
                    self.action_name,
                    "openjd_redacted_env",
                    self.env_message_note,
                );
                self.redacted_values.push(value);
            }
            ActionMessage::CancelMarkFailed { .. } => {
                log_env_message_ignored(
                    self.session_id,
                    self.tag,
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

pub(crate) type ProbeFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = ProbeResult> + Send>>;

/// The bound of a `TCP_CONNECT` probe of `plan` (Template Schemas §9.4 item
/// 1): `healthIntervalSeconds` when `ready`, `readinessIntervalSeconds`
/// before, and never below [`TCP_PROBE_MIN_BOUND`]. A Job deserialized
/// without validation can carry an interval of 0, and a zero bound can
/// abandon a probe before a hostname target resolves. `Duration::ZERO` for
/// a plan of another type, which has no such probe.
pub(crate) fn tcp_probe_bound(plan: &HealthPlan, ready: bool) -> Duration {
    let ProbePlan::TcpConnect {
        readiness_interval, ..
    } = &plan.probe
    else {
        return Duration::ZERO;
    };
    let interval = if ready {
        plan.health_interval
            .expect("a health probe implies healthIntervalSeconds")
    } else {
        *readiness_interval
    };
    interval.max(TCP_PROBE_MIN_BOUND)
}

/// Start one probe of the plan's mechanism: a `TCP_CONNECT` round, or one
/// `onHealthCheck` invocation requested from the check driver (whose result
/// is `Failed` if the driver has stopped). Never called for `STDOUT`.
///
/// `ready` is whether the instance is READY, so the probe is a health probe:
/// a `TCP_CONNECT` round is bounded by `healthIntervalSeconds` then, and by
/// `readinessIntervalSeconds` before (Template Schemas §9.4 item 1;
/// [`tcp_probe_bound`]). A `COMMAND` invocation is bounded by
/// `onHealthCheck`'s own `timeout` instead, in the check driver.
pub(crate) fn start_probe(
    plan: &HealthPlan,
    ready: bool,
    request_tx: Option<&mpsc::UnboundedSender<ProbeRequest>>,
) -> ProbeFuture {
    match &plan.probe {
        ProbePlan::TcpConnect { targets, .. } => {
            let within = tcp_probe_bound(plan, ready);
            let t = targets.clone();
            Box::pin(async move { tcp_probe(&t, within).await })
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

/// Resolves with the first daemon failure of the Session, `(Environment,
/// reason)`, or `None` once no failure can come (see
/// [`RunDriverInputs::daemon_failure`]).
type DaemonFailureFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<(String, String)>> + Send>>;
/// The background driver of one `onRun` instance: runs the action, applies
/// its `openjd_*` messages, runs the health check against it in both
/// phases (spawning and stopping the `onHealthCheck` driver for a `COMMAND`
/// check), cancels `onRun` on UNHEALTHY, and publishes health and exit.
async fn drive_run(inputs: RunDriverInputs) -> RunDriverOutput {
    let RunDriverInputs {
        session_id,
        service_name,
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
        pid_slot,
        message_tx,
        mut message_rx,
        cancel_requested,
        cancel_handle,
        check,
        check_stop,
        end_decided,
        daemon_failure,
    } = inputs;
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
        action: None,
    };
    let subject = service_subject(&service_name);
    let mut tracker = HealthTracker {
        session_id: &session_id,
        subject: &subject,
        tag,
        action_name,
        check_type: plan.type_name(),
        stdout_check: is_stdout,
        honor_status_messages: true,
        env_message_note: SERVICE_ENV_MESSAGE_NOTE,
        failure_threshold: plan.failure_threshold,
        status: &status,
        callback: callback.as_ref(),
        health_tx: &health_tx,
        phase: HealthPhase::Pending,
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
    let mut probe: Option<ProbeFuture> =
        (!is_stdout).then(|| start_probe(&plan, false, request_tx));
    let mut next_probe: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut heartbeat: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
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
    let mut unhealthy: Option<ServiceUnhealthy> = None;
    let mut reported_failure: Option<String> = None;

    // The exit decides (How Jobs Are Run lifecycle constraint 10). onRun
    // has exited once its process has, and `run_subprocess` then reads what
    // is left of its output for a bounded time before it returns the exit
    // (`SubprocessConfig::end_at_exit`). While it does, the instance is
    // decided by the exit and by nothing else: a probe result, heartbeat or
    // ready deadline that comes due once the process has exited is held
    // until the run returns (`held_for_exit`), an `openjd_service_ready`
    // line applied then does not make the instance READY or count as a
    // heartbeat, and an `openjd_fail` line applied then gives the reason
    // only. `recorded_process_exited` reads the exit without waiting for
    // the run, from the process id `run_subprocess` records.
    runner.pid_slot = Some(pid_slot.clone());
    runner.end_at_exit = true;
    // Invariant E: once the end is decided, onRun's own timeout no longer
    // fires.
    runner.timeout_disarm = Some(end_decided.clone());
    let mut end_seen = false;
    let mut held_for_exit = false;
    let leader_exited = || crate::subprocess::recorded_process_exited(&pid_slot);
    // Called as a verdict branch fires: whether onRun's process has exited,
    // so the verdict is held for the exit.
    let hold_for_exit = |held_for_exit: &mut bool| -> bool {
        if *held_for_exit {
            return true;
        }
        if !leader_exited() {
            return false;
        }
        session_tagged_log!(
            info,
            &session_id,
            tag,
            LogContent::PROCESS_CONTROL,
            "Service '{}' onRun has exited; its exit decides once its remaining output is read",
            service_name
        );
        *held_for_exit = true;
        true
    };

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
        tokio::pin!(run_fut);
        let mut result = None;
        // Applies one onRun message while onRun runs (the message
        // branch, and a timer's drain). Once onRun's process has exited, a
        // line is applied as one drained after the exit is (lifecycle
        // constraint 10).
        macro_rules! on_message {
                ($msg:expr) => {{
                    let was_pending = tracker.is_pending();
                    // Invariant E: after the end is decided a line is
                    // applied as one drained after the exit is; so it is
                    // once onRun's process has exited (constraint 10).
                    let exited = leader_exited();
                    match tracker.apply($msg, !end_decided.is_cancelled() && !exited) {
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
                            // So it is once the end of the Service Session
                            // is decided (invariant E).
                            // Once onRun's process has exited, the line
                            // gives the exit's reason, with nothing left to
                            // cancel, as one drained after the exit does.
                            if reported_failure.is_none()
                                && unhealthy.is_none()
                                && !cancel_requested.load(Ordering::SeqCst)
                                && !end_decided.is_cancelled()
                                && !matches!(*tracker.health_tx.borrow(), ServiceHealth::TimedOut)
                            {
                                reported_failure = Some(message.clone());
                                check_stop.cancel();
                                drop(probe.take());
                                drop(next_probe.take());
                                drop(heartbeat.take());
                                tracker.set_reported_failure(message.clone());
                                if !exited {
                                session_tagged_log!(
                                    info,
                                    &session_id,
                                    tag,
                                    LogContent::PROCESS_CONTROL,
                                    "Canceling Service '{}' {action_name}: it reported openjd_fail: {message}",
                                    service_name
                                );
                                cancel_handle.cancel(None, false);
                                }
                            }
                        }
                    }
                }};
            }
        // Invariant D: the lines the run has read are applied before a
        // timer decides, through the same handler as the message branch.
        macro_rules! drain_read_lines {
            () => {{
                while let Ok(msg) = message_rx.try_recv() {
                    on_message!(msg);
                }
            }};
        }
        loop {
            tokio::select! {
                biased;
                msg = message_rx.recv(), if result.is_none() => {
                    let Some(msg) = msg else { continue };
                    on_message!(msg);
                }
                // The run is polled ahead of the probes and timers, so an
                // exit ready in the same poll as one of them is seen first:
                // an instance that exits as its ready deadline passes is
                // ExitedBeforeReady, not TimedOut, and one that exits as its
                // heartbeat deadline passes is not UNHEALTHY. Its read loop
                // charges each line to the task's cooperative budget, and an
                // output that floods spends it and the run returns Pending,
                // so the branches after it are polled `unconstrained`: a
                // timer or probe whose time has come is ready whatever the
                // budget, and a flood cannot starve the ready deadline or
                // the health check. A verdict that comes due once onRun's
                // process has exited is held for the exit (`hold_for_exit`).
                r = &mut run_fut, if result.is_none() => {
                    result = Some(r);
                }
                // Invariant E: the end of the Service Session is decided.
                // Probing stops. Polled after the run and ahead of the
                // probes and timers, and `unconstrained` like them; each of
                // those branches also checks the decision itself.
                () = tokio::task::unconstrained(end_decided.cancelled()), if !end_seen && result.is_none() => {
                    end_seen = true;
                    check_stop.cancel();
                    probe = None;
                    next_probe = None;
                    heartbeat = None;
                }
                // Polled inside `unconstrained`, like the timers: an onRun
                // whose output floods spends the task's cooperative budget
                // in the run's read loop, and a daemon's failure must still
                // be seen.
                failure = tokio::task::unconstrained(async { daemon_failure_watch.as_mut().expect("guarded").await }),
                    if daemon_failure_watch.is_some() && !end_decided.is_cancelled() && result.is_none() =>
                {
                    daemon_failure_watch = None;
                    // A daemon of the Service Session is FAILED: an instance
                    // failure (§4.6 item 11), unless something else already
                    // decided this instance, as for `openjd_fail`, or the end
                    // of the Service Session is decided (invariant E).
                    if let Some((environment, reason)) = failure {
                        if reported_failure.is_none()
                            && !end_decided.is_cancelled()
                            && unhealthy.is_none()
                            && !cancel_requested.load(Ordering::SeqCst)
                            && !matches!(*tracker.health_tx.borrow(), ServiceHealth::TimedOut)
                        {
                            check_stop.cancel();
                            drop(probe.take());
                            drop(next_probe.take());
                            drop(heartbeat.take());
                            tracker.phase = HealthPhase::Stopped;
                            session_tagged_log!(
                                info,
                                &session_id,
                                tag,
                                LogContent::PROCESS_CONTROL,
                                "Canceling Service '{}' {action_name}: the daemon of Environment '{environment}' is FAILED",
                                service_name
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
                outcome = tokio::task::unconstrained(async { probe.as_mut().expect("guarded").await }), if probe.is_some() && !held_for_exit && !end_decided.is_cancelled() && result.is_none() => {
                    if end_decided.is_cancelled() {
                        continue;
                    }
                    probe = None;
                    if hold_for_exit(&mut held_for_exit) {
                        // The exit decides; the result is not applied.
                        continue;
                    }
                    if tracker.is_pending() {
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
                                    "Service '{}' is not yet READY: {detail}",
                                    service_name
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
                                session_tagged_log!(
                                    info,
                                    &session_id,
                                    tag,
                                    LogContent::PROCESS_CONTROL,
                                    "Canceling Service '{}' {action_name}: the instance is UNHEALTHY",
                                    service_name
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
                () = tokio::task::unconstrained(async { next_probe.as_mut().expect("guarded").await }), if next_probe.is_some() && result.is_none() => {
                    next_probe = None;
                    if tracker.phase != HealthPhase::Stopped && !end_decided.is_cancelled() {
                        probe = Some(start_probe(&plan, tracker.is_ready(), request_tx));
                    }
                }
                () = tokio::task::unconstrained(async { heartbeat.as_mut().expect("guarded").await }), if heartbeat.is_some() && !held_for_exit && !end_decided.is_cancelled() && result.is_none() => {
                    if end_decided.is_cancelled() {
                        continue;
                    }
                    if hold_for_exit(&mut held_for_exit) {
                        // The exit decides; no probe has failed.
                        continue;
                    }
                    // Invariant D: a line the run has read is before the
                    // deadline. One that re-armed the heartbeat (or decided
                    // the instance) leaves nothing to decide.
                    let due = heartbeat.as_ref().map(|h| h.deadline());
                    drain_read_lines!();
                    if heartbeat.as_ref().map(|h| h.deadline()) != due {
                        continue;
                    }
                    heartbeat = None;
                    if tracker.is_ready() {
                        let interval = plan.health_interval.expect("a heartbeat implies an interval");
                        let missed = ProbeResult::Failed(format!(
                            "no openjd_service_ready line within {}s",
                            interval.as_secs()
                        ));
                        match tracker.apply_health_probe(missed) {
                            Some(u) => {
                                unhealthy = Some(u);
                                session_tagged_log!(
                                    info,
                                    &session_id,
                                    tag,
                                    LogContent::PROCESS_CONTROL,
                                    "Canceling Service '{}' {action_name}: the instance is UNHEALTHY",
                                    service_name
                                );
                                cancel_handle.cancel(None, false);
                            }
                            None => heartbeat = Some(Box::pin(tokio::time::sleep(interval))),
                        }
                    }
                }
                _ = tokio::task::unconstrained(&mut deadline), if tracker.is_pending() && !held_for_exit && !end_decided.is_cancelled() && result.is_none() => {
                    if end_decided.is_cancelled() {
                        continue;
                    }
                    if hold_for_exit(&mut held_for_exit) {
                        // The exit decides: ExitedBeforeReady, not TimedOut.
                        continue;
                    }
                    // Invariant D: a ready or fail line the run has read is
                    // before the deadline, and decides instead.
                    drain_read_lines!();
                    if !tracker.is_pending() {
                        continue;
                    }
                    tracker.set_timed_out(plan.readiness_timeout);
                    // An invocation in flight is canceled: the decision is
                    // terminal and the check never runs again.
                    probe = None;
                    next_probe = None;
                    check_stop.cancel();
                }
                else => break,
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
                    // After the end is decided, the line is a message only
                    // (invariant E).
                    if let Applied::ReportedFailure(message) = tracker.apply(msg, false) {
                        if reported_failure.is_none()
                            && unhealthy.is_none()
                            && !cancel_requested.load(Ordering::SeqCst)
                            && !end_decided.is_cancelled()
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
    runner.pid_slot = None;
    runner.timeout_disarm = None;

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
            session_tagged_log!(
                error,
                &session_id,
                tag,
                LogContent::EXCEPTION_INFO,
                "Service '{}' {action_name} failed to run: {e}",
                service_name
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

    // The check driver stops before the exit is published (and so before
    // `end()` can run onExit — rule 5): await it here.
    if let Some(join) = check_join {
        match join.await {
            Ok(out) => redacted_values.extend(out.redacted_values),
            Err(e) => session_tagged_log!(
                error,
                &session_id,
                tag,
                LogContent::EXCEPTION_INFO,
                "Service '{}' onHealthCheck driver task failed: {e}",
                service_name
            ),
        }
    }

    session_tagged_log!(
        info,
        &session_id,
        tag,
        LogContent::PROCESS_CONTROL,
        "Service '{}' {action_name} exited: {} ({}){}",
        service_name,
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
    // Template Schemas §9.4 COMMAND: an invocation's result is its
    // process's exit, whoever still holds its output, unless its timeout
    // comes due before the drain after the exit ends (§5): then it timed
    // out, a failed probe.
    runner.end_at_exit = true;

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
                // openjd_fail line. One that timed out during the drain
                // after its exit is a Timeout, above.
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
    // a runtime worker (as a daemon's reader does).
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

    /// The defaults the spec fixes: `onHealthCheck` 30 s per invocation
    /// (Template Schemas §9.4 item 1, §5 defaults table), `onExit`
    /// 300 s (§5 defaults table).
    #[test]
    fn default_action_timeouts_match_the_specification() {
        assert_eq!(
            SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT,
            Duration::from_secs(30)
        );
        assert_eq!(SERVICE_EXIT_DEFAULT_TIMEOUT, Duration::from_secs(300));
    }

    #[test]
    fn probe_address_maps_wildcards_to_loopback() {
        assert_eq!(probe_address("0.0.0.0"), "127.0.0.1");
        assert_eq!(probe_address("::"), "::1");
        assert_eq!(probe_address("127.0.0.1"), "127.0.0.1");
        assert_eq!(probe_address("::1"), "::1");
        assert_eq!(probe_address("10.1.2.3"), "10.1.2.3");
        assert_eq!(
            probe_address("svc.example.internal"),
            "svc.example.internal"
        );
    }

    #[test]
    fn health_predicates() {
        let ready = ServiceHealth::Ready {
            message: None,
            failed_probes: 0,
        };
        assert!(!ServiceHealth::Pending.is_terminal());
        assert!(ready.is_terminal());
        assert!(ready.is_ready());
        assert!(ServiceHealth::TimedOut.is_terminal());
        assert!(!ServiceHealth::TimedOut.is_ready());
        assert!(ServiceHealth::ExitedBeforeReady.is_terminal());
        let unhealthy = ServiceHealth::Unhealthy(ServiceUnhealthy {
            failed_probes: 3,
            failure_threshold: 3,
            last_failure: "x".into(),
        });
        assert!(unhealthy.is_terminal());
        assert!(!unhealthy.is_ready());
    }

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

    #[test]
    fn unhealthy_display() {
        let u = ServiceUnhealthy {
            failed_probes: 3,
            failure_threshold: 3,
            last_failure: "TCP connect to port 'main' (127.0.0.1:1) failed: refused".into(),
        };
        assert_eq!(
            u.to_string(),
            "3 consecutive health probes failed (failureThreshold: 3); last probe: TCP connect \
             to port 'main' (127.0.0.1:1) failed: refused"
        );
    }

    #[test]
    fn state_display() {
        assert_eq!(ServiceSessionState::Created.to_string(), "CREATED");
        assert_eq!(ServiceSessionState::Entered.to_string(), "ENTERED");
        assert_eq!(ServiceSessionState::Running.to_string(), "RUNNING");
        assert_eq!(ServiceSessionState::Exited.to_string(), "EXITED");
        assert_eq!(ServiceSessionState::StartFailed.to_string(), "START_FAILED");
        assert_eq!(ServiceSessionState::Ended.to_string(), "ENDED");
    }

    /// A probe with the default `readinessIntervalSeconds` of `TCP_CONNECT`
    /// as its bound.
    async fn tcp_probe_1s(targets: &[(String, String, u16)]) -> ProbeResult {
        tcp_probe(targets, Duration::from_secs(1)).await
    }

    /// A listening port whose accept queue is full, so that a further
    /// connection to it hangs (Linux drops its SYN), with the connections
    /// that fill it. Accepting them lets a hanging connection complete on
    /// its next SYN.
    #[cfg(target_os = "linux")]
    async fn full_backlog_listener() -> (tokio::net::TcpListener, u16, Vec<tokio::net::TcpStream>) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let listener = socket.listen(0).unwrap();
        let mut held = Vec::new();
        for _ in 0..8 {
            match tokio::time::timeout(
                Duration::from_millis(300),
                tokio::net::TcpStream::connect(("127.0.0.1", port)),
            )
            .await
            {
                Ok(Ok(stream)) => held.push(stream),
                _ => break,
            }
        }
        assert!(held.len() < 8, "the backlog did not fill");
        (listener, port, held)
    }

    /// Template Schemas §9.4 item 1: a connection the probe makes is closed
    /// as soon as it is made. The listener accepts it after the probe and
    /// reads end of file.
    #[tokio::test]
    async fn tcp_probe_closes_each_connection_it_makes() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            tcp_probe_1s(&[("a".to_string(), "127.0.0.1".to_string(), port)]).await,
            ProbeResult::Ok
        );
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("the probe's connection was closed")
            .unwrap();
        assert_eq!(read, 0);
    }

    /// Template Schemas §9.4 item 1 names no port for a probe that fails on
    /// several; the runtime names the first in the check's port order when
    /// several fail in the same poll, so the detail does not depend on
    /// polling order. Three bound, non-listening ports refuse at once (on
    /// loopback the refusal is seen on the first poll), and `a` is named.
    #[tokio::test]
    async fn several_refusals_in_one_poll_name_the_first_port() {
        let mut reserved = Vec::new();
        let mut targets = Vec::new();
        for name in ["a", "b", "c"] {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let port = socket.local_addr().unwrap().port();
            targets.push((name.to_string(), "127.0.0.1".to_string(), port));
            reserved.push(socket);
        }
        match tcp_probe_1s(&targets).await {
            ProbeResult::Failed(detail) => assert!(
                detail.starts_with(&format!(
                    "TCP connect to port 'a' (127.0.0.1:{}) failed: ",
                    targets[0].2
                )),
                "{detail}"
            ),
            ProbeResult::Ok => panic!("ports that are not listening probed ok"),
        }
    }

    /// The bound of a `TCP_CONNECT` probe is the phase's interval, and
    /// never below one second, the least interval Template Schemas §9.4
    /// allows: a Job deserialized without validation can carry an interval
    /// of 0.
    #[test]
    fn a_tcp_probe_is_bounded_by_its_phase_s_interval_and_at_least_one_second() {
        let plan = |readiness: u64, health: u64| HealthPlan {
            probe: ProbePlan::TcpConnect {
                targets: vec![],
                readiness_interval: Duration::from_secs(readiness),
            },
            readiness_timeout: Duration::from_secs(10),
            health_interval: Some(Duration::from_secs(health)),
            failure_threshold: 3,
        };
        assert_eq!(tcp_probe_bound(&plan(3, 7), false), Duration::from_secs(3));
        assert_eq!(tcp_probe_bound(&plan(3, 7), true), Duration::from_secs(7));
        assert_eq!(tcp_probe_bound(&plan(0, 0), false), TCP_PROBE_MIN_BOUND);
        assert_eq!(tcp_probe_bound(&plan(0, 0), true), TCP_PROBE_MIN_BOUND);
        assert_eq!(TCP_PROBE_MIN_BOUND, Duration::from_secs(1));
    }

    /// End to end: with an interval of 0 a probe of a hostname target still
    /// has the floor's second to resolve it, in both phases.
    #[tokio::test]
    async fn a_zero_interval_does_not_bound_a_tcp_probe_below_one_second() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let plan = HealthPlan {
            probe: ProbePlan::TcpConnect {
                targets: vec![("a".to_string(), "localhost".to_string(), port)],
                readiness_interval: Duration::ZERO,
            },
            readiness_timeout: Duration::from_secs(10),
            health_interval: Some(Duration::ZERO),
            failure_threshold: 3,
        };
        for ready in [false, true] {
            assert_eq!(
                start_probe(&plan, ready, None).await,
                ProbeResult::Ok,
                "ready: {ready}"
            );
        }
    }

    /// Frees a full accept queue and returns how many connections arrive
    /// beyond the `held` ones that filled it, within `wait`. A connection a
    /// probe left pending arrives on its next SYN once the queue is free; one
    /// the probe dropped never does.
    #[cfg(target_os = "linux")]
    async fn late_arrivals(
        listener: tokio::net::TcpListener,
        held: Vec<tokio::net::TcpStream>,
        wait: Duration,
    ) -> usize {
        let mut accepted = 0usize;
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(Ok(_)) = tokio::time::timeout_at(deadline, listener.accept()).await {
            accepted += 1;
        }
        accepted.saturating_sub(held.len())
    }

    /// Template Schemas §9.4 item 1: an abandoned probe drops its pending
    /// connections. After a probe of a hanging port is abandoned at its
    /// bound, freeing the port's accept queue brings no late connection.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_abandoned_tcp_probe_drops_its_pending_connections() {
        let (listener, port, held) = full_backlog_listener().await;
        let result = tcp_probe_1s(&[("a".to_string(), "127.0.0.1".to_string(), port)]).await;
        assert!(
            matches!(&result, ProbeResult::Failed(d) if d.contains("did not succeed within 1s")),
            "{result:?}"
        );
        assert_eq!(
            late_arrivals(listener, held, Duration::from_secs(4)).await,
            0
        );
    }

    /// Template Schemas §9.4 item 1: a probe that fails on a refusal drops
    /// the connections still pending to its other ports.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_refused_tcp_probe_drops_its_other_pending_connections() {
        let (listener, hanging, held) = full_backlog_listener().await;
        let reserved = tokio::net::TcpSocket::new_v4().unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let refused = reserved.local_addr().unwrap().port();
        let result = tcp_probe(
            &[
                ("a".to_string(), "127.0.0.1".to_string(), hanging),
                ("b".to_string(), "127.0.0.1".to_string(), refused),
            ],
            Duration::from_secs(30),
        )
        .await;
        assert!(
            matches!(&result, ProbeResult::Failed(d) if d.starts_with("TCP connect to port 'b'")),
            "{result:?}"
        );
        assert_eq!(
            late_arrivals(listener, held, Duration::from_secs(4)).await,
            0
        );
    }

    /// Template Schemas §9.4 item 1: a probe "fails once any of its
    /// connections is refused", even while an earlier port's connection is
    /// still pending. The connections are made concurrently, so the refusal
    /// of the second port is not held behind the first.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn tcp_probe_fails_at_once_on_a_refusal_behind_a_pending_connection() {
        let (_listener, hanging, _held) = full_backlog_listener().await;
        let reserved = tokio::net::TcpSocket::new_v4().unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let refused = reserved.local_addr().unwrap().port();
        let started = std::time::Instant::now();
        let result = tcp_probe(
            &[
                ("a".to_string(), "127.0.0.1".to_string(), hanging),
                ("b".to_string(), "127.0.0.1".to_string(), refused),
            ],
            Duration::from_secs(5),
        )
        .await;
        let elapsed = started.elapsed();
        match result {
            ProbeResult::Failed(detail) => assert!(
                detail.starts_with(&format!(
                    "TCP connect to port 'b' (127.0.0.1:{refused}) failed: "
                )),
                "{detail}"
            ),
            ProbeResult::Ok => panic!("a port that is not listening probed ok"),
        }
        assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
    }

    /// Template Schemas §9.4 item 1: the phase's interval bounds the probe
    /// as a whole. Three ports whose connections hang are abandoned together
    /// once the bound has passed, not one bound after another, and the first
    /// port still pending is named.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn tcp_probe_of_several_hanging_ports_is_abandoned_at_its_bound() {
        let a = full_backlog_listener().await;
        let b = full_backlog_listener().await;
        let c = full_backlog_listener().await;
        let started = std::time::Instant::now();
        let result = tcp_probe(
            &[
                ("a".to_string(), "127.0.0.1".to_string(), a.1),
                ("b".to_string(), "127.0.0.1".to_string(), b.1),
                ("c".to_string(), "127.0.0.1".to_string(), c.1),
            ],
            Duration::from_secs(1),
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(
            result,
            ProbeResult::Failed(format!(
                "TCP connect to port 'a' (127.0.0.1:{}) did not succeed within 1s",
                a.1
            ))
        );
        assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(1900), "{elapsed:?}");
    }

    /// Template Schemas §9.4 item 1: the bound runs from the probe's start,
    /// not from each connection's. Port `a`'s accept queue is freed at
    /// 0.5 s, and its connection completes on the next SYN after that (about
    /// 1 s after the probe's start on Linux); port `b`'s hangs. With a bound of
    /// 1.5 s the probe fails at 1.5 s naming `b`; a bound started at each
    /// connection would end it 1.5 s after `a` connected, at 2 s or later.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn tcp_probe_bound_runs_from_the_probe_s_start() {
        let (a_listener, a, a_held) = full_backlog_listener().await;
        let (_b_listener, b, _b_held) = full_backlog_listener().await;
        let freer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mut accepted = Vec::new();
            for _ in 0..a_held.len() + 1 {
                match tokio::time::timeout(Duration::from_secs(5), a_listener.accept()).await {
                    Ok(Ok((stream, _))) => accepted.push(stream),
                    _ => break,
                }
            }
            (a_listener, a_held, accepted)
        });
        let started = std::time::Instant::now();
        // The message gives the bound in whole seconds, as a phase's interval
        // always is.
        let result = tcp_probe(
            &[
                ("a".to_string(), "127.0.0.1".to_string(), a),
                ("b".to_string(), "127.0.0.1".to_string(), b),
            ],
            Duration::from_millis(1500),
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(
            result,
            ProbeResult::Failed(format!(
                "TCP connect to port 'b' (127.0.0.1:{b}) did not succeed within 1s"
            ))
        );
        assert!(elapsed < Duration::from_millis(1900), "{elapsed:?}");
        drop(freer.await.unwrap());
    }

    /// Template Schemas §9.4 item 1: a connection that succeeds within the
    /// phase's interval succeeds, however long it took. The listener's
    /// backlog is freed after 1.5 s, and the pending connection completes on
    /// its next SYN, about 3 s after the probe's start.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_slow_connection_within_the_bound_succeeds() {
        let (listener, port, held) = full_backlog_listener().await;
        let freer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let mut accepted = Vec::new();
            // The connections that filled the queue, and the probe's.
            for _ in 0..held.len() + 1 {
                match tokio::time::timeout(Duration::from_secs(8), listener.accept()).await {
                    Ok(Ok((stream, _))) => accepted.push(stream),
                    _ => break,
                }
            }
            (listener, held, accepted)
        });
        let started = std::time::Instant::now();
        let result = tcp_probe(
            &[("a".to_string(), "127.0.0.1".to_string(), port)],
            Duration::from_secs(8),
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(result, ProbeResult::Ok);
        assert!(elapsed > Duration::from_millis(1500), "{elapsed:?}");
        drop(freer.await.unwrap());
    }

    #[tokio::test]
    async fn tcp_probe_succeeds_only_when_all_listen() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let open = ("a".to_string(), "127.0.0.1".to_string(), port);
        assert_eq!(
            tcp_probe_1s(std::slice::from_ref(&open)).await,
            ProbeResult::Ok
        );
        // A second, closed port fails the round and is named. The socket is
        // bound but not listening, so the port refuses connections and no
        // other test can take it while it is held.
        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        match tcp_probe_1s(&[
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

    /// Template Schemas §9.4 item 1, `TCP_CONNECT`: a probe fails once any
    /// of its connections is refused, at once, not when its bound has
    /// passed. The port is bound and not listening, so it stays reserved and
    /// refuses connections.
    #[tokio::test]
    async fn tcp_probe_fails_at_once_on_a_refused_connection() {
        let reserved = tokio::net::TcpSocket::new_v4().unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = reserved.local_addr().unwrap().port();
        let started = std::time::Instant::now();
        let result = tcp_probe_1s(&[("a".to_string(), "127.0.0.1".to_string(), port)]).await;
        let elapsed = started.elapsed();
        match result {
            ProbeResult::Failed(detail) => assert!(
                detail.starts_with(&format!(
                    "TCP connect to port 'a' (127.0.0.1:{port}) failed: "
                )),
                "{detail}"
            ),
            ProbeResult::Ok => panic!("a port that is not listening probed ok"),
        }
        assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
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
            tcp_probe_1s(&[("a".to_string(), "::1".to_string(), port)]).await,
            ProbeResult::Ok
        );
        drop(listener);
        // A port bound and not listening refuses connections, and stays
        // reserved, so a parallel test cannot take it.
        let reserved = tokio::net::TcpSocket::new_v6().unwrap();
        reserved.bind("[::1]:0".parse().unwrap()).unwrap();
        let refused = reserved.local_addr().unwrap().port();
        match tcp_probe_1s(&[("a".to_string(), "::1".to_string(), refused)]).await {
            ProbeResult::Failed(detail) => assert!(
                detail.starts_with(&format!(
                    "TCP connect to port 'a' ([::1]:{refused}) failed: "
                )),
                "{detail}"
            ),
            ProbeResult::Ok => panic!("closed port probed ok"),
        }
    }
}
