# Public API

[README](README.md) · Public API

This document is the reference for the `openjd-sessions` crate's public API.
It describes the public types, functions, traits, and constants and their
signatures, organized by module role. The generated, CI-checked listings
[`public-api.txt`](public-api.txt) (Unix) and
[`public-api.windows.txt`](public-api.windows.txt) (Windows) are the complete
lists of public items and the authority on their exact signatures. Where they
disagree with this document, this document is wrong.

The crate is the Rust-side runtime for executing OpenJD sessions as defined in
the [How Jobs Are Run][spec-how-run] specification: a session is a worker-host
environment created to run a set of tasks from the same job, with zero or more
named environments (with `onEnter` / `onExit` actions and environment variables)
entered in order at the start and exited in reverse LIFO order at the end.

A typical caller (e.g. the Deadline Cloud worker agent) flow is:

1. Build a [`SessionConfig`] with the job parameters, path-mapping rules, and
   (optionally) a cross-user [`SessionUser`].
2. `Session::with_config(config)?` to create the session.
3. For each job/step environment, `session.enter_environment(env, resolved_symtab, …).await?`,
   where `resolved_symtab` is the Environment's full symbol table: for an Environment of a
   Job from `create_job`, its own `resolved_symtab`. The session builds no job-scope symbol
   from its job parameter values.
   With `ENV_PARAMS`, enter only the Job Environments the Step enters
   (`job::Job::entered_job_environments`, in that order; for a Job from `create_job`, the
   `job_environments` entries for which `job::Step::enters_job_environment` holds, in Job
   order). For one that declares parameters, `job::Step::environment_parameters_for` gives
   the Step's values, and pass as `resolved_symtab` their
   `EnvironmentParameterValues::environment_symbol_table` on the Environment's own `resolved_symtab`
   (which carries `Job.Name` and `Job.EnvNames` with `EXPR`); for one that declares none,
   the Environment's own `resolved_symtab`. A caller that keeps a Session between Steps
   records the values it entered each Environment with, to check that a later Step's
   values equal them (`EnvironmentParameterValues::values_equal`).
4. For each task, `session.run_task(step_name, script, task_params, resolved_symtab, …).await?`,
   where `resolved_symtab` is the Step's `resolved_symtab`.
5. For each environment in reverse LIFO order, `session.exit_environment(id, …).await?`.
6. `session.cleanup()` when done.

Real-time progress, status, and env-var updates surface through the
`SessionConfig.callback` closure, which is invoked on every `openjd_*`
directive emitted to stdout by a running action and on every action state
transition.

A **Service Session** (RFC 0009, `SERVICE` extension) runs one `<Service>`
instead of Tasks. Its entry point is [`ServiceSession`] (below), which
composes a `Session`:

1. `ServiceSession::with_config(ServiceSessionConfig { session, service, environments, environment_profiles, environment_parameters, endpoints, in_scope_endpoints, decide_end_on, action_check })?`.
2. `svc.enter().await?` — enter the `SERVICE`-scoped Environments, run `onEnter` (an error is a *start failure*).
3. `svc.launch().await?` — launch `onRun` in the background and start the health check (for `COMMAND`, the concurrent `onHealthCheck` invocations); it keeps probing after READY and cancels `onRun` on UNHEALTHY.
4. `svc.wait_ready().await?` — `Ready`, `TimedOut`, `ExitedBeforeReady`, `Unhealthy` (READY and UNHEALTHY before observed), or `Failed` (onRun reported `openjd_fail`).
5. Observe with `wait_exit()` / `exit_watch()`; stop with `cancel_run(..)`; relaunch with `launch()` once exited.
6. `svc.end().await` — cancel a running `onRun`, run `onExit`, exit the Environments, delete the working directory.

`ServiceSession` is `Send + Sync` on every platform, so a caller can drive
its steps from a spawned task that holds `&ServiceSession` across `await`s,
as `openjd run` does. A compile-time assertion beside the type checks this in
every build; on Windows it holds because the cross-user helper's process
handle is wrapped in a type that is `Send + Sync` (see the source for the
safety argument).

[spec-how-run]: https://github.com/OpenJobDescription/openjd-specifications/wiki/How-Jobs-Are-Run

## Module Structure

```
openjd_sessions                 — crate root (most public items re-exported here)
├── action                      — ActionState, ActionMessage, ActionResult
├── action_status               — ActionStatus
├── (daemon, crate-internal)    — DaemonState, DaemonWait, re-exported at the root (RFC 0014)
├── embedded_files              — EmbeddedFiles, EndOfLine re-export
├── error                       — SessionError
├── (host_ports, crate-internal)— HostPorts, re-exported at the root (RFC 0014)
├── let_bindings                — re-exports openjd_model::evaluate_let_bindings
├── logging                     — LogContent, LogTag, session_log!, session_action_log!, session_tagged_log!, banner helpers
├── limits                      — SessionLimits (caps + evaluation budgets)
├── path_mapping                — re-exported from openjd_expr
├── runner                      — CancelMethod, ScriptRunnerState, runner modules
│   ├── env_script              — EnvironmentScriptRunner
│   └── step_script             — StepScriptRunner
├── service_session             — ServiceSession, ServiceSessionConfig, ServiceSessionState,
│                                 ServiceHealth, ServiceUnhealthy, ServiceRunExit (RFC 0009)
├── session                     — Session, SessionConfig, SessionState, EnvironmentIdentifier
├── session_user                — SessionUser trait, PosixSessionUser, WindowsSessionUser
├── tempdir                     — TempDir, StickyBitPolicy, openjd_temp_dir
├── win32 (Windows only)        — Windows helpers (mostly crate-internal; get_process_user is public)
├── win32_permissions (feature = "test-utils")
│                               — DACL helpers for integration tests
└── fuzzing (feature = "fuzzing", #[doc(hidden)])
                                — crate-internal parsers re-exported for fuzz/
```

The `fuzzing` feature exists only for the out-of-tree fuzz harness in
`fuzz/` and is not part of the stable API. It exposes the subprocess-output
parsers, which are the most attacker-controlled input the runtime sees but
are otherwise crate-private:

```rust
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    pub use crate::action_filter::{
        redact_openjd_redacted_env_requests, ActionFilter, ActionMessageKind,
        ActionMessageValue, FilterCallback,
    };
    pub const LOG_LINE_MAX_LENGTH: usize;
    pub fn decode_backslashreplace(bytes: &[u8]) -> Cow<'_, str>;
    pub fn truncate_line(line: &str) -> &str;
    /// One output line through the filter, as the subprocess reader runs it:
    /// (display line, passes through to the log, messages, saw openjd_fail).
    pub fn process_line(
        line: &str, filter: &mut ActionFilter, session_id: &str,
    ) -> (String, bool, Vec<ActionMessage>, bool);
}
```

SubprocessResult is re-exported at the crate root. The `subprocess`,
`action_filter`, `cross_user_helper`, `helper_binary`, `win32_file_locks`,
`win32_locate`, `win32_remove`,
and (outside `test-utils`) `win32_permissions` modules are
crate-internal.

The `subprocess` module is crate-internal. Its result type
([`SubprocessResult`]) is re-exported at the crate root so it can
appear in public return types, but the entry-point function
(`run_subprocess`) and configuration struct (`SubprocessConfig`) are
not part of the public API. Callers drive subprocess execution via
[`Session::run_task`] or [`Session::run_subprocess`] rather than
calling subprocess primitives directly.

## Constants

```rust
/// Notify period a cross-user cancel command uses after the helper has
/// the action's Run command, when the action's cancel method failed to
/// resolve and the caller gave no `time_limit` (see
/// embedded-cross-user-helper.md § Choosing the cancel command). Not the default grace of an action: that is 120 s for
/// `onRun` and 30 s for environment actions (runners.md).
pub const session::DEFAULT_CANCEL_NOTIFY_PERIOD_SECS: u64 = 5;

/// Default `timeout` of a Service's `onExit` (Template Schemas §5 defaults
/// table: 300 seconds). RFC 0009.
pub const service_session::SERVICE_EXIT_DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// Default `timeout` of one `onHealthCheck` invocation (Template Schemas §5
/// defaults table: 30 seconds).
pub const service_session::SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
```

## Entry Points

### `Session`

The top-level type. A session owns a working directory, an optional
files directory, a symbol table, the entered-environments stack, and
(for cross-user work) a single long-lived helper subprocess.

```rust
pub struct Session { /* private fields */ }

impl Session {
    /// Primary constructor. Builds the session's `PathMapper` first,
    /// failing with `SessionError::InvalidPathMappingRule` before any
    /// directory is created when a rule is invalid (a relative source path, or a path longer than 32 KiB) or the rules' trie would pass its size limit.
    /// Then validates paths, creates a working directory (via a `TempDir`
    /// that gets cleaned up on drop), and, for cross-user sessions, spawns
    /// the embedded helper process. Path mapping rules are written to the
    /// JSON file behind `Session.PathMappingRulesFile` before each action.
    pub fn with_config(config: SessionConfig) -> Result<Self, SessionError>;

    // ── Accessors ──

    pub fn session_id(&self) -> &str;
    /// The lifecycle state. `ReadyEnding` is derived, not stored: it is
    /// `Ready` while the session is ending-only (session.md § Brittle
    /// Sessions).
    pub fn state(&self) -> SessionState;
    /// The session working directory: a new directory directly under the
    /// session root, named with 8 random characters from `[a-z0-9_]`.
    /// The name carries no part of the session ID; the session log records
    /// this path beside the session ID.
    pub fn working_directory(&self) -> &Path;
    pub fn files_directory(&self) -> &Path;
    pub fn environments_entered(&self) -> &[EnvironmentIdentifier];
    pub fn job_parameter_values(&self) -> &JobParameterValues;
    pub fn path_mapping_rules(&self) -> &[PathMappingRule];

    /// Latest action status — `None` before the first action runs.
    /// The `Session` calls the `SessionConfig.callback` on every update;
    /// this method lets callers poll the status at will.
    pub fn action_status(&self) -> Option<ActionStatus>;

    // ── Lifecycle actions (async) ──
    //
    // An error from these methods is either a rejection from the
    // up-front checks (wrong state, an unknown or duplicate environment,
    // LIFO order, the wrap-layer rule, run_subprocess's argument checks,
    // and, with ENV_PARAMS, Environment parameter entries enter cannot
    // bind or that a Task's symbol table has), which changes nothing, or
    // a failed action, which makes the session
    // ending-only. For a failure before the subprocess starts the action
    // status is Failed with the error's message; for an onEnter/onExit
    // that runs and ends non-Success the error is EnvironmentScriptFailed
    // and the status is the script's own terminal state (Failed, Canceled
    // or Timeout). A failed enter_environment leaves the environment
    // entered. See session.md § Failures before an action starts.

    /// Enter an environment (runs its `onEnter` action, if any).
    /// Returns the identifier used to later `exit_environment`.
    ///
    /// `resolved_symtab` is the Environment's full symbol table: the
    /// symbols it references, as job creation writes them in
    /// `Environment::resolved_symtab`, with its parameter values added
    /// when it has them. The session builds no job-scope symbol from its
    /// job parameter values; it adds only the path-mapped `Param.*` of
    /// PATH and LIST[PATH] job parameters and `Session.*`, so a symbol the
    /// Environment reads that the symbol table lacks is undefined.
    /// `env.resolved_symtab` is not read: the argument replaces it on the
    /// stored environment, so later readers (`exit_environment`, the RFC
    /// 0008 wrap hooks) see the same symbol table.
    ///
    /// ENV_PARAMS: the Environment's effective parameter values travel
    /// in the symbol table as `Env.RawParam.<name>` for every value and
    /// `Env.Param.<name>` for every value that is not a PATH or
    /// LIST[PATH] (`openjd_model::job::EnvironmentParameterValues::environment_symbol_table`
    /// writes them). The session takes them out of the symbol table and binds
    /// `Env.RawParam.<name>` as sent, `Env.Param.<name>` as sent when it
    /// is sent, and otherwise `Env.Param.<name>` as the PATH string (or
    /// each LIST[PATH] string) path-mapped with the session's rules, as
    /// a `path` (`list[path]`), for this Environment's `variables`,
    /// script `let`, `onEnter`, `onExit`, embedded files, and its own
    /// wrap hooks, and nothing else. The session stores them until
    /// `exit_environment`, which reuses them. Values are not checked
    /// against the parameter definitions. The session knows no
    /// Environment parameter's type, so a caller that builds the symbol table
    /// itself must send a PATH or LIST[PATH] value under `Env.RawParam`
    /// only (under both names it is bound unmapped) and a STRING or
    /// LIST[STRING] value under both (under `Env.RawParam` only it is
    /// path-mapped); neither mistake can be detected.
    ///
    /// Fails with `SessionError::InvalidEnvironmentParameters`, before
    /// any state is recorded, when those entries cannot be bound (among
    /// them an `Env.Param.<name>` of type `path` or `list[path]`; see
    /// session.md), and with `SessionError::Runtime`, also before any
    /// state is recorded, when a PATH value or a LIST[PATH] element is
    /// longer than path mapping's `MAX_PATH_LEN` (naming it as
    /// `Env.Param.<name>` with a long name, not the whole symbol, cut to
    /// its first and last 50 characters; `InvalidEnvironmentParameters`
    /// cuts the whole symbol).
    ///
    /// `os_env_vars` supplements the session-level env var map for
    /// this action only.
    pub async fn enter_environment(
        &mut self,
        env: &Environment,
        resolved_symtab: &SerializedSymbolTable,
        identifier: Option<&str>,
        os_env_vars: Option<&HashMap<String, String>>,
    ) -> Result<String, SessionError>;

    /// Same arguments, but also returns the
    /// stdout captured from the onEnter script: empty without an
    /// onEnter, and unless `SessionConfig.debug_collect_stdout` is true.
    /// Use when the caller needs to inspect or log the full output
    /// stream.
    pub async fn enter_environment_with_output(
        &mut self,
        env: &Environment,
        resolved_symtab: &SerializedSymbolTable,
        identifier: Option<&str>,
        os_env_vars: Option<&HashMap<String, String>>,
    ) -> Result<(String, String), SessionError>;

    /// Same as `enter_environment_with_output`, for an environment that
    /// comes from a document with its own extension profile — an
    /// Environment Template a scheduler attached (Template Schemas §1.2
    /// item 3: an extension applies to the document that lists it). With
    /// `profile: Some(p)`, every format string of this environment
    /// (`variables`, `onEnter`, `onExit`, the hook wrapping them, its `let`
    /// bindings and embedded files, and its own `onWrap*` hooks when it is
    /// the wrapper) is evaluated with a function library derived from `p`
    /// under the session's path-mapping rules, and `openjd_redacted_env`
    /// from its actions is honored per `p`'s `REDACTED_ENV_VARS`. The
    /// profile is kept until the environment is exited. `None` is exactly
    /// `enter_environment_with_output`. A Service Session enters its
    /// Environments through it.
    pub async fn enter_environment_with_profile(
        &mut self,
        env: &Environment,
        resolved_symtab: &SerializedSymbolTable,
        identifier: Option<&str>,
        os_env_vars: Option<&HashMap<String, String>>,
        profile: Option<&openjd_model::ModelProfile>,
    ) -> Result<(String, String), SessionError>;

    /// Exit an environment. Must be called in LIFO order — the
    /// last-entered environment first. Fails with
    /// `SessionError::LifoViolation` if called out of order.
    ///
    /// `keep_session_running: false` makes the session ending-only,
    /// so it is ReadyEnding after this exit completes, blocking
    /// further work. `true` only means "don't make the session
    /// ending-only on this exit", so a session that was Ready stays
    /// Ready for later `run_task` / `enter_environment` calls unless
    /// the exit fails — either before its action starts (building the
    /// symbol table, path mapping, wrap-hook setup) or with an `onExit`
    /// that ends Failed, Canceled or Timeout — like any other action.
    /// The `onExit` resolves against `resolved_symtab` when it is given
    /// and against the symbol table the environment was entered with when
    /// it is `None`. A `resolved_symtab` that can't build the symbol table
    /// doesn't fail the exit while the symbol table the environment was
    /// entered with still builds: the `onExit` runs with that one and the session
    /// log records a warning (session.md § Exit).
    /// It never brings an ending-only session back to Ready, for example
    /// after an earlier action ended Failed, Canceled or Timeout;
    /// only `clear_ending_only` does that.
    ///
    /// ENV_PARAMS: the `onExit` binds the `Env.Param.*` /
    /// `Env.RawParam.*` values the environment was entered with, and
    /// ignores those entries of `resolved_symtab`; the session drops them
    /// once the environment is exited.
    pub async fn exit_environment(
        &mut self,
        identifier: &EnvironmentIdentifier,
        resolved_symtab: Option<&SerializedSymbolTable>,
        keep_session_running: bool,
        os_env_vars: Option<&HashMap<String, String>>,
    ) -> Result<String, SessionError>;

    /// Run a step's `onRun` action.
    ///
    /// `task_parameter_values` supplies `Task.Param.*` / `Task.RawParam.*`
    /// for this task's symbol table. `resolved_symtab` is the task's full
    /// symbol table, `Step::resolved_symtab` for a Step of a Job from
    /// `create_job` (the session layers the path-mapped `Param.*` of PATH
    /// and LIST[PATH] job parameters, Task.* and Session.* over this
    /// base, and builds no other job-scope symbol). It must not contain an
    /// `Env.Param.*` or `Env.RawParam.*` entry (ENV_PARAMS), whatever its
    /// form, because an Environment's values are never in a Task's scope:
    /// the call fails with `SessionError::EnvironmentParameterInTaskSymbolTable`
    /// naming the first one, before the action starts, and changes nothing.
    pub async fn run_task(
        &mut self,
        step_name: &str,
        script: &StepScript,
        task_parameter_values: Option<&TaskParameterSet>,
        resolved_symtab: &SerializedSymbolTable,
        os_env_vars: Option<&HashMap<String, String>>,
    ) -> Result<ActionResult, SessionError>;

    /// Run an ad-hoc subprocess within the session's environment.
    /// Unlike `run_task`, does not evaluate format strings, materialize
    /// embedded files, or apply path mapping. Used by the worker agent
    /// for install/sync operations.
    pub async fn run_subprocess(
        &mut self,
        command: &str,
        args: Option<&[String]>,
        timeout: Option<Duration>,
        os_env_vars: Option<&HashMap<String, String>>,
        use_session_env_vars: bool,
        log_banner_message: Option<&str>,
    ) -> Result<SubprocessResult, SessionError>;

    // ── Cancellation and cleanup ──

    /// Cancel the currently running action with its own cancel
    /// method. A `TERMINATE` action (including one that declares no
    /// cancelation) is killed at once. A `NOTIFY_THEN_TERMINATE` action
    /// is notified and killed after its declared grace, capped at
    /// `time_limit`; `Some(zero)` kills at once. Same-user and
    /// cross-user sessions follow the same rule, except that cross-user
    /// sends the grace in whole seconds, truncated: a grace under one
    /// second kills at once without the notify signal.
    ///
    /// `mark_action_failed: true` reports a cancelled action as
    /// Failed rather than Canceled in the final `ActionResult`. This
    /// matches the spec's "openjd_fail from stdout → cancel + mark
    /// failed" behavior.
    pub fn cancel_action(
        &mut self,
        time_limit: Option<Duration>,
        mark_action_failed: bool,
    ) -> Result<(), SessionError>;

    /// Thread-safe handle for cancelling the running action while the
    /// `Session` value is owned by the thread driving it. Reusable for
    /// the life of the session; see session.md § SessionCancelHandle.
    pub fn cancel_handle(&self) -> SessionCancelHandle;

    /// Take the session out of ending-only mode: ReadyEnding → Ready.
    /// The only way back to Ready after a Failed, Canceled or Timeout
    /// action or an ending `exit_environment`, whatever set it. Fails
    /// with `SessionError::InvalidState` in any other state. Runs no
    /// action and leaves the entered environments, the last action
    /// status and the environment variables as they were. Fails with
    /// `SessionError::SessionCanceled`, changing nothing, when the
    /// session-wide `SessionConfig.cancel_token` has been canceled — that
    /// cancellation is permanent, so the session can't return to Ready.
    /// A per-action cancel doesn't block it.
    ///
    /// Use with care: by default a session only allows shutdown after
    /// a failure. This is for callers that deliberately keep running
    /// work after that, and they take responsibility for the
    /// session's state (session.md § Brittle Sessions).
    pub fn clear_ending_only(&mut self) -> Result<(), SessionError>;

    /// Shut down the cross-user helper, if any, and remove the working
    /// directory and associated temp files. With `retain_working_dir`
    /// set it does neither and sends the helper nothing (session.md
    /// § Drop safety net, item 4, says when the helper ends). Dropping
    /// the session without it removes the working directory best-effort
    /// unless `retain_working_dir` is set (session.md § Drop safety
    /// net), so callers
    /// should call it explicitly at the end of a session to surface
    /// cleanup errors. On Windows it can block for 31 s or more per
    /// directory while it waits for other processes to release files
    /// (see `TempDir::cleanup`). A directory it cannot remove is logged
    /// at error level, not returned.
    pub fn cleanup(&mut self);

    // ── Builder-style configuration (post-construction) ──

    /// Replace the session's path-mapping rules, keeping the order given.
    /// Rebuilds the session's `PathMapper` and the derived
    /// `FunctionLibrary` used for evaluating `apply_path_mapping`. Fails
    /// with `SessionError::InvalidPathMappingRule` when a rule is invalid (a relative source path, or a path longer than 32 KiB) or the rules' trie would pass its size limit.
    pub fn with_path_mapping(self, rules: Vec<PathMappingRule>) -> Result<Self, SessionError>;

    /// Append to the existing rules (in-place). Between rules for the
    /// same location the one given last wins, so an added rule takes
    /// precedence over an existing one (`path_mapping_rules()` keeps both).
    /// On `SessionError::InvalidPathMappingRule` the rules are unchanged;
    /// its index counts from the first existing rule.
    pub fn extend_path_mapping_rules(
        &mut self, additional: Vec<PathMappingRule>,
    ) -> Result<(), SessionError>;

    /// Replace the session's profile (revision + extensions).
    /// Rebuilds the derived `FunctionLibrary`.
    pub fn with_profile(self, profile: openjd_model::ModelProfile) -> Self;

    // ── Environment daemons (RFC 0014, ENV_DAEMON; daemons.md) ──

    /// Allocate the daemons' `ports` from `ports`, the host's shared
    /// record, instead of a record of this Session's own. Call it before
    /// entering an Environment.
    pub fn with_host_ports(self, ports: HostPorts) -> Self;
    /// The state of the daemon of the entered Environment `identifier`, or
    /// `None` when it defines none or is not entered.
    pub fn daemon_state(&self, identifier: &str) -> Option<DaemonState>;
    /// The Session has begun to exit `identifier` and every Environment
    /// entered after it (Template Schemas §4.6 item 6): their daemons are
    /// no longer supervised, and one that is not READY is canceled at once.
    /// `UnknownEnvironment` when `identifier` is not entered.
    pub fn begin_environment_exit(
        &mut self, identifier: &EnvironmentIdentifier,
    ) -> Result<(), SessionError>;
    /// Wait until no daemon holds back the next `enter_environment` or
    /// `run_task` (§4.6 item 2), re-entering on the way as that call would;
    /// for a caller that logs the call and wants the log line after the
    /// wait (`openjd run`). Returns how the wait ended, for the caller to
    /// report from; a `Canceled` wait makes the next of those calls end
    /// canceled at once, which an `exit_environment` clears.
    /// `EnvironmentDaemonFailed` when a daemon is FAILED, with no action
    /// run; the caller treats it as the call's error and does not make the
    /// call.
    pub async fn wait_for_daemon_gate(&mut self) -> Result<DaemonWait, SessionError>;

    /// The session-wide log tag (`SessionConfig::log_tag`).
    pub fn log_tag(&self) -> Option<&str>;

    /// The profile's enabled extensions as their spec-string names.
    pub fn get_enabled_extensions(&self) -> Vec<String>;

    // ── Miscellaneous ──

    /// Apply the session's redaction rules to a piece of text. Used
    /// by callers who generate log output themselves (rather than
    /// receiving it through the callback) and want to redact secrets.
    pub fn redact(&self, text: &str) -> String;

    /// Overwrite the current action's state — intended for the
    /// worker agent's mark-as-failed bookkeeping, not general use.
    pub fn override_action_state(&mut self, state: ActionState);

    /// Compute the cumulative env var map: process env + session
    /// env var changes (set by entered environments) + optional
    /// extras. Includes `OPENJD_SESSION_WORKING_DIR` automatically.
    pub fn evaluate_env_vars(
        &self,
        extra: Option<&HashMap<String, String>>,
    ) -> HashMap<String, Option<String>>;

    /// Build the action-time symbol table: everything in `base`, the
    /// action's full symbol table, plus the path-mapped `Param.*` of the
    /// PATH and LIST[PATH] job parameters, Task.Param.*, Task.RawParam.*
    /// and Session.WorkingDirectory. It builds no other job-scope symbol.
    /// Fails with `SessionError::Runtime` when `base` cannot be
    /// deserialized; when a task parameter value other than CHUNK[INT]
    /// cannot be coerced to its declared type; when a PATH value is not a
    /// string or path, or a LIST[PATH] value is not a list of them or a
    /// single path (see session.md); when a path is longer than
    /// `openjd_expr::path_mapping::MAX_PATH_LEN`; or when two keys
    /// conflict. Every error but the first names the symbol key.
    pub fn build_symbol_table(
        &self,
        task_parameter_values: Option<&TaskParameterSet>,
        base: &SerializedSymbolTable,
    ) -> Result<SymbolTable, SessionError>;
}
```

#### Test-only constructors

These are technically public but exist only for test instrumentation
(they allow building a `Session` that skips the full `SessionConfig`
pipeline). Production callers should use `with_config`.

```rust
impl Session {
    pub fn new_for_test(working_directory: PathBuf) -> Self;
    /// Never clears ending-only mode: `ReadyEnding` turns it on, and any
    /// other state leaves it as it was, so `Ready` on an ending-only
    /// session reports `ReadyEnding`.
    pub fn set_state_for_test(&mut self, state: SessionState);
    pub fn set_job_parameter_values_for_test(&mut self, values: JobParameterValues);
    pub fn set_cancel_writer_for_test(&mut self, writer: std::fs::File);
    pub fn set_helper_auth_token_for_test(&mut self, token: String);
    /// Called on the session thread after each later action registers for
    /// cancellation and right before its Run command goes to the
    /// cross-user helper, so a test can cancel in that window.
    pub fn set_before_helper_run_hook_for_test(&mut self, hook: Arc<dyn Fn() + Send + Sync>);
    /// Makes every later dup of the cross-user cancel pipe fail, so
    /// `clone_cancel_writer` returns `None`; no cancel path needs a dup.
    pub fn fail_cancel_pipe_dup_for_test(&mut self);
    pub fn clone_cancel_writer(&self) -> Option<std::fs::File>;
}
```

### `SessionConfig`

Every field is public so callers can build a config with struct syntax.
There is no constructor — callers fill in the fields they need and
accept defaults (via `Default` on the field types) for the rest.

```rust
pub struct SessionConfig {
    /// Opaque identifier used as a log correlation key. Not
    /// structurally meaningful to the session runtime.
    pub session_id: String,

    /// Resolved job parameter values. The session reads only the PATH
    /// and LIST[PATH] ones, to bind their path-mapped `Param.*`, which
    /// job creation leaves out of the symbol tables it writes. Produce
    /// this via `openjd_model::preprocess_job_parameters`.
    pub job_parameter_values: JobParameterValues,

    /// Path-mapping rules from the spec's Path Mapping JSON object, in
    /// the order given. Registered as `apply_path_mapping(...)` in the session's
    /// function library at construction time. `with_config` fails with
    /// `SessionError::InvalidPathMappingRule` when a rule is invalid (a relative source path, or a path longer than 32 KiB) or the rules' trie would pass its size limit.
    pub path_mapping_rules: Option<Vec<PathMappingRule>>,

    /// If true, the working directory and the embedded files directory
    /// in it are kept when the session ends, by `cleanup()` or by drop —
    /// useful for post-mortem debugging of a failed job. The caller
    /// removes them (session.md § retain_working_dir).
    pub retain_working_dir: bool,

    /// Invoked on every action state transition (Running, Success,
    /// Failed, Canceled, Timeout) and on every `openjd_*` directive
    /// parsed from stdout. The first argument is the session_id; the
    /// second is the current ActionStatus.
    pub callback: Option<SessionCallbackType>,

    /// Extra environment variables applied to every action in the
    /// session. Layered under per-environment `openjd_env` changes
    /// and per-action `os_env_vars` overrides.
    pub os_env_vars: Option<HashMap<String, String>>,

    /// Parent directory under which the session working directory
    /// will be created, with an 8-character random name. Defaults to the
    /// platform-specific OpenJD temp directory (see `openjd_temp_dir`).
    pub session_root_directory: Option<PathBuf>,

    /// Cross-user execution: when set, actions run as this user via
    /// the embedded cross-user helper process. See [Cross-User Execution](#cross-user-execution).
    pub user: Option<Arc<dyn SessionUser>>,

    /// Revision + extensions profile. Drives which expression
    /// functions are available (via
    /// `profile.to_expr_profile(HostContext::WithRules(rules))`) and
    /// whether redaction is active (REDACTED_ENV_VARS extension).
    /// `None` means "current revision, no extensions."
    pub profile: Option<openjd_model::ModelProfile>,

    /// External cancellation token. When cancelled, cancels the
    /// current action (if any) and prevents new actions from
    /// starting. Action cancel tokens are constructed as child
    /// tokens of this parent, so cancelling the parent cascades.
    pub cancel_token: Option<CancellationToken>,

    /// Policy for parent-directory sticky-bit checks (POSIX only;
    /// ignored on Windows). Default: `Strict` (fail-closed).
    pub sticky_bit_policy: StickyBitPolicy,

    /// Debug aid — accumulate subprocess stdout into result strings.
    /// Production callers should leave this false and observe
    /// output via the real-time callback instead.
    pub debug_collect_stdout: bool,

    /// Whether to echo `openjd_*` directive lines (e.g.
    /// `openjd_progress`, `openjd_status`, `openjd_env`,
    /// `openjd_redacted_env`, …) from subprocess stdout to the
    /// session log. Default: `true`, matching the Python
    /// `openjd-sessions` reference implementation.
    ///
    /// When `false`, recognised directives are still parsed and
    /// acted on (progress updates, env-var changes, redacted-value
    /// registration, …) but the directive lines themselves are
    /// filtered out of the log stream.
    ///
    /// **Redaction interaction**: regardless of this flag, values
    /// from `openjd_redacted_env` directives are added to the
    /// session's redaction set *before* the originating line is
    /// considered for pass-through. So when
    /// `echo_openjd_directives = true`, the directive line that
    /// introduces a secret is logged in its already-redacted form
    /// (`NAME=********`); subsequent occurrences of the secret in
    /// any log line are also redacted. Setting this flag to
    /// `false` does not improve security — it just removes the
    /// directive lines from operator-facing output.
    pub echo_openjd_directives: bool,

    /// A label prefixed to the log records of this session's actions (its
    /// runners' output, the action filter's `COMMAND_OUTPUT` records,
    /// section banners and `Action failed to run: …`, and in a Service
    /// Session the Service runtime's own records; not the Session's records
    /// about itself such as initialization, embedded files and cleanup
    /// failures):
    /// `[<tag>] ` on the message, an `openjd_session_tag` structured field, for a
    /// runner that merges several Sessions' logs into one stream, as
    /// `openjd run` does for a Job's Service Sessions (`Service <name>`).
    /// A concurrently running action's tag follows it (`[Service Files]
    /// [onHealthCheck] …`), and each section banner of the session
    /// becomes one tagged line instead of four. Default `None`: no record
    /// carries a session tag. See logging.md "LogTag".
    pub log_tag: Option<String>,

    /// Caller-policy caps and evaluation budgets enforced during
    /// action resolution. Task execution is the enforcement boundary
    /// for resolved-value limits — a worker can run a job that never
    /// passed through this client's template validation or job
    /// creation. Mirrors the corresponding
    /// `openjd_model::CallerLimits` fields a submitting service would
    /// set. Default: no limits beyond the spec.
    pub limits: SessionLimits,
}
```

#### `SessionLimits`

```rust
/// From the `limits` module; re-exported at the crate root.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionLimits {
    /// Cap on the resolved action `command` (§5.1) and on each final
    /// argv entry an `args` element produces (§5.2, after null-skip
    /// and list-flatten). The spec sets no maximum but notes the OS
    /// imposes one; this surfaces that failure legibly instead of an
    /// opaque spawn error.
    pub max_resolved_arg_len: Option<usize>,
    /// Cap on each resolved embedded-file `data` value (§6.1.2 sets
    /// no spec limit).
    pub max_resolved_data_len: Option<usize>,
    /// Memory budget in bytes for each format-string expression
    /// evaluation. `None` = `openjd_expr::DEFAULT_MEMORY_LIMIT`
    /// (100 MB, the Expression Language spec default).
    pub max_eval_memory_bytes: Option<usize>,
    /// Operation budget per expression evaluation. `None` =
    /// `openjd_expr::DEFAULT_OPERATION_LIMIT` (10 million).
    pub max_eval_operations: Option<usize>,
    /// Limit on the estimated size of the path mapping trie
    /// (`PathMapper::with_max_trie_bytes`). `None` = 30 MiB
    /// (`openjd_expr::path_mapping::DEFAULT_MAX_TRIE_BYTES`). Applies in
    /// `with_config`, `with_path_mapping` and `extend_path_mapping_rules`.
    pub max_path_mapping_trie_bytes: Option<usize>,
}

/// Mirror the run-time-relevant fields of a submitting service's
/// `openjd_model::CallerLimits` (the four fields above); fields with
/// no run-time counterpart are ignored. Lets one policy value drive
/// both the model-side stages and the session runtime without drift.
impl From<&openjd_model::CallerLimits> for SessionLimits;
```

Violations surface as `SessionError::FormatString` with reason
`resolved value is {n} characters, exceeding the maximum of {max}.`
(caps) or the evaluator's budget-exceeded message (budgets). The
runners and `EmbeddedFiles` receive the value via their `with_limits`
builders; `Session::with_config` threads it everywhere automatically.

#### `SessionCallbackType`

```rust
pub type SessionCallbackType =
    Box<dyn Fn(&str, &ActionStatus) + Send + Sync>;
```

Called with `(session_id, action_status)` on every state transition
and every parsed directive. Must be cheap and non-blocking — it runs
on the session's action-driving task. The Deadline Cloud worker agent
uses it to forward updates to the control plane.

### `SessionState`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Can start new actions or enter environments.
    Ready,
    /// An action is running.
    Running,
    /// Cancellation has been requested; the subprocess is being torn down.
    Canceling,
    /// Ending-only: environments can still be exited but no new actions
    /// can start until `Session::clear_ending_only` is called.
    ReadyEnding,
    /// All environments exited; `cleanup()` may be called.
    Ended,
}
```

Displays as the SCREAMING_SNAKE_CASE spec name (`Ready` → `"READY"`,
etc.) for interop with the Python reference implementation.

### `EnvironmentIdentifier`

```rust
pub type EnvironmentIdentifier = String;
```

Opaque identifier used to refer to an entered environment. Returned
by `enter_environment`, consumed by `exit_environment`. The caller may
supply its own identifier string or let the session auto-generate one.

## Action Types

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionState {
    Running,
    Success,
    Failed,
    Canceled,
    Timeout,
}

/// Parsed `openjd_*` directive from a running action's stdout.
#[derive(Debug, Clone)]
pub enum ActionMessage {
    /// `openjd_progress: <number>`
    Progress(f64),
    /// `openjd_status: <message>`
    Status(String),
    /// `openjd_fail: <message>`
    Fail(String),
    /// `openjd_env: <var>=<value>` — only valid in onEnter actions.
    SetEnv { name: String, value: String },
    /// `openjd_unset_env: <var>` — only valid in onEnter actions.
    UnsetEnv { name: String },
    /// `openjd_redacted_env: <var>=<value>` — value added to the
    /// redaction set, env var set. REDACTED_ENV_VARS extension.
    RedactedEnv { name: String, value: String },
    /// `openjd_service_ready: <message>` — RFC 0009 (`SERVICE`). Honored
    /// only from a Service's `onRun` under a `STDOUT` health check;
    /// `Session` ignores it from every other action.
    ServiceReady(String),
    /// Internal signal (emitted from ActionFilter when a malformed
    /// env-directive is detected): cancel this action and mark it
    /// failed.
    CancelMarkFailed { fail_message: String },
}

/// Result of a completed action. `stdout` is non-empty only when
/// `SessionConfig.debug_collect_stdout` is true; otherwise output is
/// observable through the callback only.
#[derive(Debug)]
pub struct ActionResult {
    pub state: ActionState,
    pub exit_code: Option<i32>,
    pub stdout: String,
}

#[derive(Debug, Clone)]
pub struct ActionStatus {
    pub state: ActionState,
    pub progress: Option<f64>,
    pub status_message: Option<String>,
    pub fail_message: Option<String>,
    pub exit_code: Option<i32>,
    pub started_at: Option<SystemTime>,
    pub ended_at: Option<SystemTime>,
}
```

All of `ActionState`, `ActionMessage`, and `ActionStatus` implement
`Display` / `Debug`. `ActionStatus` also implements `Default`.

## Service Session (RFC 0009)

Everything here lives in `service_session` and is re-exported at the crate
root. Design and lifecycle: [service-session.md](service-session.md).

```rust
pub struct ServiceSessionConfig {
    /// As for a Task Session: session id, job parameter values, path mapping
    /// rules, user, callback, os_env_vars, limits, …
    pub session: SessionConfig,
    /// The Service whose actions this Session runs.
    pub service: openjd_model::job::Service,
    /// The Job Environments this Service's Sessions enter, in the order of
    /// the Job's `jobEnvironments` (never a Step's `stepEnvironments`: a
    /// Service belongs to no Step). The caller selects them (Template
    /// Schemas §4 item 8; for a Job from `create_job`,
    /// `job::Job::service_entered_job_environments` / `enters_job_environment`). Every entry is
    /// entered.
    pub environments: Vec<openjd_model::job::Environment>,
    /// The document profile of each entry of `environments`, index for index,
    /// for one from a document other than the Service's own: `Some(p)` enters
    /// it through `Session::enter_environment_with_profile`; `None`, or an
    /// index past the end, uses the Session's profile (`session.profile` — the
    /// Service's own document's, which also governs its actions, `variables`,
    /// `let` and embedded files). Empty when every scope Environment shares
    /// the Service's document.
    pub environment_profiles: Vec<Option<openjd_model::ModelProfile>>,
    /// ENV_PARAMS: the Environment parameter values of each entry of
    /// `environments`, index for index. Each is written onto that
    /// Environment's own `resolved_symtab` with
    /// `EnvironmentParameterValues::environment_symbol_table` and travels to
    /// `Session::enter_environment_with_profile` in that symbol table, as
    /// `Env.RawParam.*` and `Env.Param.*`; values it refuses fail the start
    /// with `SessionError::InvalidEnvironmentParameters` before the
    /// Environment is entered. `None`, or an index past the end, enters it
    /// with its symbol table unchanged. These are the
    /// Service's own effective values (Template Schemas §3.2.2 applied to a
    /// Service, §9 item 4), which a Job from `create_job` carries in
    /// `job::Service::environment_parameters`.
    pub environment_parameters: Vec<Option<openjd_model::job::EnvironmentParameterValues>>,
    /// The caller's assignment for every declared port (`port`, `bindAddress`,
    /// `connectAddress`). Port allocation is the caller's policy.
    pub endpoints: openjd_model::job::service_symbols::ServiceEndpoints,
    /// Endpoints of the Services this Service may reference (earlier in the
    /// start order); seeded without `bindAddress`.
    pub in_scope_endpoints: Vec<openjd_model::job::service_symbols::ServiceEndpoints>,
    /// When given, canceling this token decides the end of the Service
    /// Session, as `ServiceSession::decide_end` does; `decide_end` does not
    /// cancel it. A scheduler binds it to its own decision to stop the
    /// Service.
    pub decide_end_on: Option<tokio_util::sync::CancellationToken>,
    /// When given, asked just before the Service Session begins each Action
    /// that can depend on another Service: each Environment's enter, the
    /// Service's `onEnter`, each `onRun` launch. `Err(reason)` refuses it:
    /// `enter` or `launch` fails with `SessionError::Runtime`. A scheduler
    /// uses it to keep lifecycle constraint 2.
    pub action_check: Option<ActionCheck>,
}

/// An Action `ServiceSessionConfig::action_check` is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Environment(usize), // the enter of `environments[i]`
    OnEnter,            // the Service's onEnter
    OnRun,              // a launch of onRun, the first or a relaunch
}

/// The check `ServiceSessionConfig::action_check` runs: `Ok(())` to begin
/// the Action, `Err(reason)` to refuse it.
pub type ActionCheck = std::sync::Arc<dyn Fn(ServiceAction) -> Result<(), String> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceSessionState {
    Created,      // constructed; `enter()` next
    Entered,      // Environments entered, onEnter succeeded; `launch()` allowed
    Running,      // an onRun instance is running
    Exited,       // the most recent onRun has exited; `launch()` (relaunch) or `end()`
    StartFailed,  // an Environment onEnter or the Service onEnter failed; only `end()`
    Ended,        // `end()` completed
}
impl Display for ServiceSessionState;  // CREATED, ENTERED, RUNNING, EXITED, START_FAILED, ENDED

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceHealth {
    /// Phase 1: no probe has passed yet.
    Pending,
    /// READY (phase 2). `message` is the `openjd_service_ready` text for a
    /// STDOUT check; `failed_probes` the consecutive failures since the last
    /// success (below `failureThreshold`). Re-sent on the watch when the
    /// count changes.
    Ready { message: Option<String>, failed_probes: u64 },
    /// `readinessTimeoutSeconds` elapsed since launch; onRun may still be running.
    TimedOut,
    /// onRun exited before a probe passed.
    ExitedBeforeReady,
    /// `failureThreshold` consecutive probes failed after READY; the runtime
    /// has canceled onRun with its cancelation method ("Service failure and restart"
    /// step 2).
    Unhealthy(ServiceUnhealthy),
    /// onRun reported `openjd_fail` (Template Schemas §9.7): an instance
    /// failure in itself, before or after READY. Published at once; the
    /// runtime has canceled onRun with its cancelation method.
    Failed { message: String },
    /// RFC 0014 (Template Schemas §4.6 item 11): the daemon of an
    /// Environment the Service Session entered became FAILED after onRun
    /// was launched: an instance failure, after which a relaunch begins a
    /// new Service Session. Published at once; the runtime has canceled
    /// onRun with its cancelation method.
    DaemonFailed { environment: String, reason: String },
}
impl ServiceHealth {
    pub fn is_terminal(&self) -> bool;   // !Pending — what wait_ready() returns on
    pub fn is_ready(&self) -> bool;      // Ready only
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceUnhealthy {
    pub failed_probes: u64,        // == failure_threshold
    pub failure_threshold: u64,
    pub last_failure: String,      // what the last failed probe reported
}
impl Display for ServiceUnhealthy; // "N consecutive health probes failed (failureThreshold: T); last probe: <last_failure>"

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRunExit {
    pub state: ActionState,            // Success | Failed | Canceled | Timeout
    pub exit_code: Option<i32>,
    /// Requested through `cancel_run` / `end` / the cancel handle — not an
    /// instance failure. `false` for an exit the health check forced.
    pub canceled: bool,
    /// `Some` when the health check canceled onRun on UNHEALTHY — an
    /// instance failure (also set when the caller's cancel raced it).
    pub unhealthy: Option<ServiceUnhealthy>,
    /// `Some(message)` when onRun's own `openjd_fail` line made the runtime
    /// cancel it (Template Schemas §9.7) — an instance failure, the
    /// message its reason (also set when the caller's cancel raced it).
    pub reported_failure: Option<String>,
    /// `openjd_fail` text, or why the action could not run.
    pub fail_message: Option<String>,
    /// Captured onRun output when `SessionConfig.debug_collect_stdout`.
    pub stdout: String,
}

pub struct ServiceSession { /* private */ }

impl ServiceSession {
    /// Validate the endpoint assignment (every declared/probed port assigned,
    /// `endpoints.name == service.name`, a COMMAND check has an
    /// onHealthCheck), order the assignment's ports in declaration order,
    /// and create the underlying Session (working directory, cross-user helper).
    pub fn with_config(config: ServiceSessionConfig) -> Result<Self, SessionError>;
    /// Allocate the ports of the daemons this Service Session runs (RFC
    /// 0014) from the host's shared record, as `Session::with_host_ports`.
    pub fn with_host_ports(self, ports: HostPorts) -> Self;

    // Accessors
    pub fn session(&self) -> &Session;
    pub fn service(&self) -> &openjd_model::job::Service;
    pub fn endpoints(&self) -> &ServiceEndpoints;
    pub fn state(&self) -> ServiceSessionState;
    /// Status of the Service's own current/most recent action (onEnter,
    /// onRun, onExit). Environment actions report via `session().action_status()`.
    pub fn action_status(&self) -> Option<ActionStatus>;
    pub fn launch_count(&self) -> u32;
    pub fn health(&self) -> Option<ServiceHealth>;                  // None before first launch
    pub fn run_exit(&self) -> Option<ServiceRunExit>;               // None until the instance exits
    pub fn health_watch(&self) -> Option<tokio::sync::watch::Receiver<ServiceHealth>>;
    pub fn exit_watch(&self) -> Option<tokio::sync::watch::Receiver<Option<ServiceRunExit>>>;
    /// `true` once the current instance's onRun process has exited, before
    /// its exit is published on `exit_watch` (the post-exit drain); stays
    /// `true`. Stays `false` for a cross-user onRun.
    pub fn run_process_exit_watch(&self) -> Option<tokio::sync::watch::Receiver<bool>>;
    /// Cancels whichever action of this Session is running in its main slot
    /// (onEnter, onRun, onExit, or an Environment action) with its own
    /// cancelation method. A concurrent onHealthCheck invocation runs in
    /// its own slot and is canceled only by the runtime.
    pub fn cancel_handle(&self) -> SessionCancelHandle;

    // Lifecycle
    /// Created → Entered. Enter `environments` in order, each with its
    /// `environment_parameters` entry; build the
    /// Service symbol table (Param.*, Session.*, Service.*, Service.File.*,
    /// <ServiceScript>.let), path mapping, embedded files, `variables`; run
    /// onEnter. Any error → StartFailed (a start failure).
    pub async fn enter(&mut self) -> Result<(), SessionError>;
    /// Entered | Exited → Running. Launch onRun (or onWrapServiceRun) in the
    /// background and start the health check: probes on launch and every
    /// readinessIntervalSeconds until READY, then every healthIntervalSeconds
    /// until failureThreshold consecutive failures make the instance
    /// UNHEALTHY and the runtime cancels onRun; for COMMAND, also start the
    /// onHealthCheck driver (one sequential invocation per probe, each
    /// bounded by the action's timeout, default 30 s). In Exited
    /// this is a relaunch in the same Session (onEnter not re-run, its env
    /// vars retained). Err (state unchanged) when the end has been decided
    /// (decide_end), a wrap hook's scope cannot be built, or the check's
    /// cross-user helper cannot be spawned.
    pub async fn launch(&mut self) -> Result<(), SessionError>;
    /// enter() → launch() → wait_ready().
    pub async fn start(&mut self) -> Result<ServiceHealth, SessionError>;
    /// Await the readiness decision of the current instance (the first
    /// non-Pending health).
    pub async fn wait_ready(&self) -> Result<ServiceHealth, SessionError>;
    /// Await the current instance's exit. Running → Exited.
    pub async fn wait_exit(&mut self) -> Result<ServiceRunExit, SessionError>;
    /// Cancel the running onRun with its `cancelation` method (grace capped at
    /// `time_limit`; `Some(0)` = terminate now). `false` if none is running.
    pub fn cancel_run(&self, time_limit: Option<Duration>) -> bool;
    /// Record the caller's decision to end this Service Session (its scope
    /// completed, or it is to be stopped, relaunched in a new Session, or
    /// suspended): probing stops, onRun's own timeout no longer fires, and
    /// no later probe result, deadline, ready line or openjd_fail line
    /// decides the instance or cancels onRun (service-session.md, invariant
    /// E). Not undone: a later launch() is refused. end() calls it first.
    /// RFC 0014: it also begins the exit of every Environment whose daemon
    /// the Service Session runs (daemons.md).
    pub fn decide_end(&self);
    /// Whether decide_end (or end) has been called.
    pub fn end_is_decided(&self) -> bool;
    /// Constraint 7: decide the end; cancel a running onRun and await it (which cancels any
    /// onHealthCheck invocation in flight first); run onExit (300 s
    /// default timeout) if defined and any Service action ran; exit the
    /// Environments in reverse; delete the working directory. Every step
    /// runs; the first error is returned. → Ended.
    pub async fn end(&mut self) -> Result<(), SessionError>;
}

impl Drop for ServiceSession;  // warns when end() was not called; stops the check driver; aborts the onRun driver task
```

`ServiceHealth::Ready { message: None, failed_probes: 0 }` is the READY value
of a `TCP_CONNECT` or `COMMAND` check; only `STDOUT` carries a message.

When the entered Environments include a wrapping Environment (`WRAP_ACTIONS`),
its `onWrapServiceEnter` /
`onWrapServiceRun` / `onWrapServiceHealthCheck` / `onWrapServiceExit` run
in place of the Service's actions (each only when the Service defines the
corresponding action), with `WrappedAction.*` and `WrappedService.*` in
scope. See [service-session.md](service-session.md) "Wrap hooks".

Log attribution (Template Schemas §9.7.1 rule 3): every record
about `onHealthCheck` carries the structured field `openjd_action` and the
message prefix `[onHealthCheck] ` (or the hook's name when wrapped);
`onRun`'s records are untagged. See [logging.md](logging.md).

## Subprocess Results

```rust
/// Result of running a subprocess action.
#[derive(Debug)]
pub struct SubprocessResult {
    pub state: ActionState,
    pub exit_code: Option<i32>,
    /// Accumulated stdout. Empty unless
    /// `SessionConfig.debug_collect_stdout` was true.
    pub stdout: String,
}
```

`SubprocessConfig` and `run_subprocess` are **not** part of the public
API — they are crate-internal and subject to change. Callers drive
subprocesses via `Session::run_task` / `Session::run_subprocess`.

## Runners

Two runners exist, one per action kind. Both are primarily internal
(the session calls them), but they are exposed so callers that need
to drive a single action without a full session can do so — for
example, `openjd-cli`'s unit tests and tools that debug a single
action against a mock session.

### `EnvironmentScriptRunner`

```rust
pub struct EnvironmentScriptRunner { /* private fields */ }

impl EnvironmentScriptRunner {
    pub fn new(
        session_id: &str,
        working_directory: PathBuf,
        files_directory: PathBuf,
        user: Option<Arc<dyn SessionUser>>,
    ) -> Self;

    // Builder-style configuration
    pub fn with_redactions(self, enabled: bool) -> Self;
    pub fn with_debug_collect_stdout(self, collect: bool) -> Self;
    pub fn with_initial_redacted_values(self, values: Vec<String>) -> Self;
    pub fn with_cancel_token(self, token: CancellationToken) -> Self;
    pub fn with_cancel_request_rx(
        self,
        rx: tokio::sync::watch::Receiver<Option<Duration>>,
    ) -> Self;
    /// The Session-wide log tag every record of this runner's actions
    /// carries (see `SessionConfig::log_tag`); `None` for no tag.
    pub fn with_session_tag(self, tag: Option<String>) -> Self;

    /// Run the environment's onEnter action. Returns immediately if
    /// the environment has no `onEnter`.
    pub async fn enter(
        &mut self,
        env: &Environment,
        symtab: &SymbolTable,
        library: Option<&FunctionLibrary>,
        env_vars: &HashMap<String, Option<String>>,
        message_tx: mpsc::UnboundedSender<ActionMessage>,
    ) -> Result<SubprocessResult, SessionError>;

    /// Run the environment's onExit action. Enforces a default timeout
    /// of 5 minutes if `action.timeout` is not specified.
    pub async fn exit(
        &mut self,
        env: &Environment,
        symtab: &SymbolTable,
        library: Option<&FunctionLibrary>,
        env_vars: &HashMap<String, Option<String>>,
        message_tx: mpsc::UnboundedSender<ActionMessage>,
    ) -> Result<SubprocessResult, SessionError>;

    pub fn cancel(&self);
    pub fn state(&self) -> ScriptRunnerState;
}
```

### `StepScriptRunner`

```rust
pub struct StepScriptRunner { /* private fields */ }

impl StepScriptRunner {
    pub fn new(
        session_id: &str,
        working_directory: PathBuf,
        files_directory: PathBuf,
        user: Option<Arc<dyn SessionUser>>,
    ) -> Self;

    // Same builder methods as EnvironmentScriptRunner
    pub fn with_redactions(self, enabled: bool) -> Self;
    pub fn with_debug_collect_stdout(self, collect: bool) -> Self;
    pub fn with_initial_redacted_values(self, values: Vec<String>) -> Self;
    pub fn with_cancel_token(self, token: CancellationToken) -> Self;
    pub fn with_cancel_request_rx(
        self,
        rx: tokio::sync::watch::Receiver<Option<Duration>>,
    ) -> Self;
    pub fn with_session_tag(self, tag: Option<String>) -> Self;

    /// Evaluate let bindings, materialize embedded files, then run
    /// the `onRun` action.
    pub async fn run(
        &mut self,
        script: &StepScript,
        symtab: &SymbolTable,
        library: Option<&FunctionLibrary>,
        env_vars: &HashMap<String, Option<String>>,
        message_tx: mpsc::UnboundedSender<ActionMessage>,
    ) -> Result<SubprocessResult, SessionError>;

    pub fn cancel(&self);
    pub fn state(&self) -> ScriptRunnerState;
}
```

### `ScriptRunnerState`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptRunnerState {
    Ready, Running, Canceling, Canceled, Timeout, Failed, Success,
}
```

Implements `Display`.

### `CancelMethod`

```rust
#[derive(Debug, Clone)]
pub enum CancelMethod {
    /// Immediately terminate via SIGKILL / TerminateProcess.
    Terminate,
    /// Send SIGTERM / CTRL_BREAK_EVENT, wait for grace period, then
    /// SIGKILL / TerminateProcess.
    NotifyThenTerminate { terminate_delay: Duration },
}
```

The session derives this from an action's `cancelation` field per
spec §5.3. Displays as `"Terminate"` or `"NotifyThenTerminate(30s)"`.

## Session User (Cross-User Execution)

```rust
pub trait SessionUser: Send + Sync + std::fmt::Debug {
    fn user(&self) -> &str;
    fn group(&self) -> &str;
    fn is_process_user(&self) -> bool;
    fn as_any(&self) -> &dyn std::any::Any;
}
```

Implementations are platform-specific.

### POSIX: `PosixSessionUser`

```rust
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct PosixSessionUser {
    pub user: String,
    pub group: String,
}

#[cfg(unix)]
impl PosixSessionUser {
    /// Create a PosixSessionUser. If `group` is None, defaults to
    /// the current process's effective group.
    pub fn new(user: &str, group: Option<&str>) -> Self;
}
```

### Windows: `WindowsSessionUser`

Two authentication modes:

- **Password mode** (non-Session 0): `WindowsSessionUser::with_password(user, password)`.
  Credentials are validated immediately via `LogonUserW`.
- **Logon token mode** (Session 0, services, SSH): `WindowsSessionUser::with_logon_token(user, token)`.
  Used when the caller already has a logon token from the OS.
- **Same-user** (no credentials needed): `WindowsSessionUser::for_process_user()`.

```rust
#[cfg(windows)]
pub struct WindowsSessionUser { /* private fields */ }

#[cfg(windows)]
impl WindowsSessionUser {
    pub fn for_process_user() -> Result<Self, String>;

    pub fn with_password(
        user: &str, password: &str,
    ) -> Result<Self, BadCredentialsError>;

    pub fn with_logon_token(
        user: &str,
        token: windows::Win32::Foundation::HANDLE,
    ) -> Result<Self, String>;

    pub fn password(&self) -> Option<&str>;
    pub fn logon_token(&self) -> Option<windows::Win32::Foundation::HANDLE>;
}

#[cfg(windows)]
#[derive(Debug, thiserror::Error)]
pub enum BadCredentialsError {
    #[error("The username or password is incorrect.")]
    LogonFailure,
    #[error("{0}")]
    Other(String),
}
```

`WindowsSessionUser` is `Send + Sync` via explicit `unsafe impl` —
the `HANDLE` it carries is a kernel object that is process-wide and
safe to share across threads, even though `windows-rs` marks `HANDLE`
as `!Send` by convention. See the source for the full safety
argument.

The Windows items name types from the `windows` crate:
`windows::Win32::Foundation::HANDLE` here and on the `win32` module's
`LogonToken`, `SpawnedProcess`, `spawn_as_user*` and
`environment_for_user`, and `windows::core::Error` (the
`windows-result` crate's `Error`) as the error of `get_process_user`,
`logon_user` and `environment_for_user`. These are the types of
`windows` 0.101 (see `crates/openjd-sessions/Cargo.toml`). A caller that
constructs one of these values or names its type must use `windows`
0.101 (or `windows-result` 0.101), because each `0.x` release of these
crates defines distinct types. A bump of the `windows` requirement is a
breaking change for those callers.

## Embedded Files

```rust
pub mod embedded_files {
    /// Scope for embedded file symbol table entries — controls the
    /// variable prefix (`Task.File.*`, `Env.File.*`, or `Service.File.*`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EmbeddedFilesScope { Step, Env, Service }

    impl EmbeddedFilesScope {
        pub fn prefix(&self) -> &'static str;  // "Task.File", "Env.File", or "Service.File"
    }

    /// Re-exported from openjd_model::types::EndOfLine.
    pub use openjd_model::types::EndOfLine;

    /// Convert line endings in data based on the specified mode.
    /// `EndOfLine::Auto` maps to `Crlf` on Windows, `Lf` elsewhere.
    pub fn convert_line_endings(data: &str, eol: EndOfLine) -> Vec<u8>;

    /// Write raw content to a file, creating parent directories as
    /// needed. On POSIX, sets permissions to 0o600.
    pub fn write_embedded_file(
        path: &Path, data: &str,
    ) -> Result<(), std::io::Error>;

    /// Write with `runnable` (0o700 on POSIX) and `end_of_line` options.
    pub fn write_embedded_file_with_options(
        path: &Path,
        data: &str,
        runnable: bool,
        end_of_line: Option<EndOfLine>,
    ) -> Result<(), std::io::Error>;

    /// Adjust ownership/permissions on a file for cross-user access
    /// (POSIX: chown to user's group + 0o660/0o770; Windows: set DACL
    /// granting the session user Modify access).
    pub fn chown_for_user(
        path: &Path,
        user: &dyn SessionUser,
        runnable: bool,
    ) -> Result<(), SessionError>;

    /// Compute the symbol table key for an embedded file:
    /// `{scope.prefix()}.{name}`.
    pub fn symtab_key(scope: EmbeddedFilesScope, name: &str) -> String;

    /// Two-phase embedded file materializer.
    ///
    /// Phase 1: `allocate_file_paths()` — allocates paths and sets
    /// `Task.File.X` / `Env.File.X` entries in the symbol table.
    /// This must run before let bindings evaluate, so the bindings
    /// can reference the file paths.
    ///
    /// Phase 2: `write_file_contents()` — evaluates each file's
    /// `data` format string (which may reference let bindings) and
    /// writes the content to disk.
    pub struct EmbeddedFiles { /* private fields */ }

    impl EmbeddedFiles {
        pub fn new(
            scope: EmbeddedFilesScope,
            session_files_directory: PathBuf,
            session_id: &str,
        ) -> Self;

        pub fn with_user(self, user: Option<Arc<dyn SessionUser>>) -> Self;

        pub fn allocate_file_paths(
            &mut self,
            files: &[EmbeddedFile],
            symtab: &mut SymbolTable,
        ) -> Result<(), SessionError>;

        pub fn write_file_contents(
            &self,
            symtab: &SymbolTable,
            library: Option<&FunctionLibrary>,
        ) -> Result<(), SessionError>;
    }
}
```

## Let Bindings

```rust
pub mod let_bindings {
    /// Re-exported from openjd_model. Evaluates `"name = expr"`
    /// bindings in order against a base symbol table and returns an
    /// extended table with the new entries.
    pub use openjd_model::evaluate_let_bindings;
}
```

## Temp Directory

```rust
/// Platform-specific base dir for OpenJD session working directories:
/// Returns the OpenJD temp directory, creating it if needed.
///
/// `base_dir` is the OpenJD directory itself.
/// - `None` → derive from the environment:
///   - POSIX: `<std::env::temp_dir()>/OpenJD` (typically `/tmp/OpenJD`).
///   - Windows: `%PROGRAMDATA%\Amazon\OpenJD` (with a warning and fallback to
///     `C:\ProgramData\Amazon\OpenJD` if `PROGRAMDATA` is unset).
/// - `Some(p)` → use `p` directly.
///
/// Tests should pass `Some(...)` to avoid mutating process-global env vars.
pub fn tempdir::openjd_temp_dir(base_dir: Option<&Path>) -> Result<PathBuf, SessionError>;

/// Walk ancestors of `root_dir` looking for a world-writable directory
/// missing the sticky bit — a security risk that lets other users
/// rename or delete the session's files. Returns the first offending
/// path, or `None` if all ancestors are safe.
#[cfg(unix)]
pub fn tempdir::find_missing_sticky_bit(root_dir: &Path) -> Option<PathBuf>;

/// Sticky-bit policy: what to do if `find_missing_sticky_bit` returns
/// a path when creating a session working directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StickyBitPolicy {
    #[default]
    /// Refuse to create the session. Default.
    Strict,
    /// Log a warning but proceed.
    Warn,
    /// Skip the check entirely.
    Disabled,
}

/// RAII temp directory. Removes the directory on `cleanup()` — or,
/// best-effort, on drop if `cleanup()` was not called explicitly.
pub struct TempDir { /* private fields */ }

impl TempDir {
    /// `dir`: parent directory (defaults to `openjd_temp_dir(None)`).
    /// `prefix`: name prefix for the new subdirectory.
    /// `user`: if cross-user, sets group ownership and 0o770 perms;
    /// fails with `SessionError::PathPermissions` (never widening the
    /// mode) when the user's group cannot be resolved or set.
    pub fn new(
        dir: Option<&Path>,
        prefix: Option<&str>,
        user: Option<&dyn SessionUser>,
    ) -> Result<Self, SessionError>;

    pub fn path(&self) -> &Path;

    /// Removes the directory and everything in it. A second call returns
    /// `Ok(())` without touching the disk, even if the first call failed.
    ///
    /// On Windows this blocks for at least about 31 s when something in the
    /// directory is held open (longer with many files): each pass deletes what
    /// it can, and a pass that
    /// leaves anything behind is retried after 1, 2, 4, 8 and 16 s. Each failed
    /// pass logs a warning naming the files that could not be deleted and the
    /// processes holding them open. On other platforms a failure returns at
    /// once. Each failed pass also spends time finding the holders: seconds
    /// when hundreds of files are held, up to about 20 s on a slow machine.
    /// Errors with
    /// `SessionError::TempDir`, carrying the first error of the last pass,
    /// including `NotFound` when the directory was gone before the first
    /// pass. See tempdir.md "Cleanup retries on Windows".
    pub fn cleanup(&mut self) -> Result<(), SessionError>;

    /// Keep the directory: neither `cleanup()` nor drop removes it.
    /// `Session::with_config` calls this on both of its directories when
    /// `retain_working_dir` is set, so a retained working directory
    /// survives the Session whether or not `cleanup()` is called.
    pub fn keep(&mut self);
}

impl AsRef<Path> for TempDir { /* ... */ }
impl Drop for TempDir { /* best-effort cleanup unless kept */ }
impl std::fmt::Debug for TempDir { /* ... */ }
```

## Logging

```rust
/// Bitflag set describing the nature of a log record. The worker agent
/// routes records by content: only EXCEPTION_INFO | PROCESS_CONTROL |
/// HOST_INFO go to the worker log; all records go to CloudWatch via
/// the session log stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogContent: u32;

impl LogContent {
    pub const BANNER: LogContent          = 1 << 0;
    pub const FILE_PATH: LogContent       = 1 << 1;
    pub const FILE_CONTENTS: LogContent   = 1 << 2;
    pub const COMMAND_OUTPUT: LogContent  = 1 << 3;
    pub const EXCEPTION_INFO: LogContent  = 1 << 4;
    pub const PROCESS_CONTROL: LogContent = 1 << 5;
    pub const PARAMETER_INFO: LogContent  = 1 << 6;
    pub const HOST_INFO: LogContent       = 1 << 7;
}
```

Implements `log::kv::ToValue` so it can be attached to log records as
the `openjd_log_content` key.

```rust
/// Return the current time as microseconds since the Unix epoch.
/// Used by `session_log!` as the `openjd_timestamp_usec` value.
pub fn logging::timestamp_usec() -> u64;

/// Log a major section banner (surrounded by `=` lines).
pub fn logging::log_section_banner(session_id: &str, title: &str);

/// The same, as one tagged `BANNER` line `[<tag>] --------- <title>` when
/// `session_tag` is `Some` (a Session with a `log_tag`); else
/// `log_section_banner`.
pub fn logging::log_section_banner_tagged(session_id: &str, session_tag: Option<&str>, title: &str);

/// The attribution of a log record: the Session's `log_tag` and/or the
/// concurrently running action's name. `prefix()` is
/// `"[<session>] [<action>] "` with the absent parts omitted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogTag<'a> {
    pub session: Option<&'a str>,
    pub action: Option<&'a str>,
}
impl LogTag<'_> {
    pub fn prefix(&self) -> String;
    pub fn is_empty(&self) -> bool;
}

/// Log a minor section banner (surrounded by `-` lines).
pub fn logging::log_subsection_banner(session_id: &str, title: &str);
```

```rust
/// Emit a structured log record with session_id, openjd_log_content,
/// and a precise timestamp. Thin wrapper over `log::<level>!` that
/// fills in the structured kv fields openjd-sessions consumers expect.
///
/// Usage:
///   session_log!(info, session_id, LogContent::HOST_INFO, "message {}", arg);
#[macro_export]
macro_rules! session_log { /* ... */ }

/// Like `session_log!`, attributing the record to one action of the Session
/// when `$action: Option<&str>` is `Some`: adds the structured field
/// `openjd_action = <name>` and prefixes the message with `[<name>] `.
/// With `None` it is exactly `session_log!`. Used for the Service Session's
/// `onHealthCheck`, which runs concurrently with `onRun` (RFC 0009 log
/// attribution). See logging.md.
///
/// Usage:
///   session_action_log!(info, session_id, Some("onHealthCheck"), LogContent::COMMAND_OUTPUT, "{}", line);
#[macro_export]
macro_rules! session_action_log { /* ... */ }

/// Like `session_log!`, attributing the record per `$tag: LogTag`: the
/// message is prefixed with `tag.prefix()` and the record carries
/// `openjd_session_tag` and/or `openjd_action` for the tags that are set.
/// `session_action_log!` is this with no session tag.
///
/// Usage:
///   session_tagged_log!(info, session_id, tag, LogContent::COMMAND_OUTPUT, "{}", line);
#[macro_export]
macro_rules! session_tagged_log { /* ... */ }
```

Structured fields on every record: `session_id`, `openjd_log_content`,
`openjd_timestamp_usec`; plus `openjd_action` on action-attributed records and
`openjd_session_tag` on records of a Session with a `log_tag`.

## Error Type

```rust
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// Action requested from the wrong state (e.g. run_task in Ended).
    InvalidState { expected: Vec<SessionState>, current: SessionState },

    /// An onEnter/onExit script failed.
    EnvironmentScriptFailed { name: String, action: String, reason: String },

    /// Failed to resolve a format string.
    FormatString { context: String, reason: String },

    /// Failed to write an embedded file.
    EmbeddedFile { name: String, source: std::io::Error },

    /// Embedded file's `filename` field resolved to an unsafe value
    /// (path separators, null bytes, `.`/`..`). Defense-in-depth:
    /// the model layer already rejects these at template validation
    /// time per spec §6.1.1, this is a second barrier before the
    /// filename joins the target directory.
    EmbeddedFilePath { name: String, filename: String, reason: String },

    /// Working directory creation failed.
    WorkingDirectory { path: PathBuf, source: std::io::Error },

    /// Subprocess couldn't be spawned.
    SubprocessStart { command: String, source: std::io::Error },

    /// Temp directory creation/cleanup failed.
    TempDir { path: PathBuf, source: std::io::Error },

    /// Generic runtime error with a human-readable message.
    Runtime(String),

    /// `enter_environment` called with an identifier already in use.
    DuplicateEnvironment { id: String },

    /// Referenced an environment identifier not in the session.
    UnknownEnvironment { identifier: String },

    /// chown/chmod/DACL failure (cross-user file setup).
    PathPermissions { path: String, reason: String },

    /// Cross-user helper IPC failed.
    HelperCommunication(String),

    /// Tried to exit an environment that wasn't the most recently
    /// entered one.
    LifoViolation { expected: String, got: String },

    /// RFC 0008 single-layer rule: `enter_environment` called with a
    /// wrap-hook-defining environment while another wrap-defining
    /// environment is already active. Raised before any state is
    /// recorded for the rejected environment; the session stays Ready.
    MultipleWrapEnvironments { existing: String, entering: String },

    /// RFC 0014: the daemon of an entered Environment is FAILED, so the
    /// Session has failed (Template Schemas §4.6 item 5). From
    /// `enter_environment`, `run_task`, `clear_ending_only`, and
    /// `ServiceSession::enter` / `launch`. Display: "The daemon of
    /// Environment '<environment>' is FAILED: <reason>".
    EnvironmentDaemonFailed { environment: String, reason: String },

    /// A path mapping rule is invalid (a relative source path, or a path
    /// longer than 32 KiB), or the rules' trie would pass its size limit
    /// (`SessionLimits::max_path_mapping_trie_bytes`).
    /// From `with_config`, `with_path_mapping` and
    /// `extend_path_mapping_rules`. Display:
    /// "Invalid path mapping rules: path mapping rule <i>: <reason>".
    InvalidPathMappingRule(openjd_expr::InvalidPathMappingRule),

    /// `clear_ending_only()` called after the session-wide
    /// `SessionConfig.cancel_token` was canceled. That cancellation is
    /// permanent (a tokio token can't be reset), so the session can't be
    /// returned to Ready; only `exit_environment` and `cleanup` remain.
    SessionCanceled,

    /// ENV_PARAMS: `enter_environment` or `enter_environment_with_output`
    /// was given a symbol table whose `Env.RawParam.*` / `Env.Param.*` entries
    /// cannot be bound (session.md lists the reasons). Raised before any
    /// state is recorded; the session
    /// stays Ready. `reason` quotes each name, type, value or
    /// error text it repeats from the values whole when it has at most 100
    /// characters, and otherwise as its first and last 50 characters with
    /// `...` between (error-handling.md).
    InvalidEnvironmentParameters { environment: String, reason: String },

    /// ENV_PARAMS: `run_task` was given a symbol table with an
    /// `Env.Param.*` or `Env.RawParam.*` entry, which a Task's symbol table
    /// must not contain. `symbol` is the first such entry's name, cut as
    /// `InvalidEnvironmentParameters` cuts a quoted input. Raised before
    /// the action starts; the session stays Ready.
    EnvironmentParameterInTaskSymbolTable { symbol: String },
    /// RFC 0009: a `ServiceSession` operation called in the wrong phase.
    /// "Service Session must be in ENTERED or EXITED state, current: RUNNING"
    InvalidServiceState { expected: Vec<ServiceSessionState>, current: ServiceSessionState },

    /// RFC 0009: a Service's onEnter (start failure) or onExit (onExit
    /// failure) did not succeed. "Service 'svc' onEnter failed: exit code: 2"
    /// (reason is `exit code: N`, `canceled`, or `timed out`).
    ServiceScriptFailed { name: String, action: String, reason: String },

    /// RFC 0009: a declared or probed port has no endpoint in the
    /// `ServiceSessionConfig`. "Service 'svc' port 'metrics' has no endpoint assignment"
    ServicePortUnassigned { name: String, port: String },
}
```

## Environment Daemons (RFC 0014)

See [daemons.md](daemons.md) for the runtime.

```rust
/// The state of a daemon, as `Session::daemon_state` reports it.
/// Display: "UNREADY", "READY", "FAILED", "STOPPING".
pub enum DaemonState {
    /// Waiting to be launched or relaunched, or launched and not yet READY.
    Unready,
    Ready,
    /// No restarts left: the Environment, and the Session, have failed.
    Failed { reason: String },
    /// No longer supervised: the Session has begun to exit the
    /// Environment, or an earlier daemon is FAILED and this one's pending
    /// launch was dropped.
    Stopping,
}

/// How a wait for the daemons ended (`Session::wait_for_daemon_gate`);
/// what each end means is in daemons.md, "The stop".
pub enum DaemonWait {
    /// No daemon holds back the next call.
    Clear,
    /// Canceled through the cancel slot, a handle, or the Session token.
    Canceled,
    /// The daemon gate was stopped (`SessionCancelHandle::stop_daemon_gate`).
    Stopped,
    /// A re-entry's `onExit` or `onEnter` (§4.6 item 4) failed; `canceled`
    /// when a cancel or the stop ended it rather than the action itself.
    ReentryFailed { error: SessionError, canceled: bool },
}

/// A shared record of the port numbers in use on one host, per protocol.
/// Cloning it shares the record. A caller that allocates ports outside
/// the Sessions (Service ports) records them with `reserve`, and gives
/// every Session the same record.
pub struct HostPorts { /* private */ }
impl HostPorts {
    pub fn new() -> Self;
    /// Record a number; `false` when it is already recorded.
    pub fn reserve(&self, protocol: ServicePortProtocol, port: u16) -> bool;
    pub fn contains(&self, protocol: ServicePortProtocol, port: u16) -> bool;
    pub fn release(&self, protocol: ServicePortProtocol, port: u16);
}
```

## Re-exports

```rust
pub use openjd_expr::path_mapping;           // the module
pub use openjd_expr::path_mapping::PathFormat;
pub use openjd_expr::path_mapping::PathMappingRule;
```

`PathFormat` and `PathMappingRule` are the types used on
`SessionConfig.path_mapping_rules`, re-exported so downstream callers
don't need to depend on `openjd-expr` directly. `PathMapper` and
`InvalidPathMappingRule` are reachable through the re-exported
`path_mapping` module.

## Cross-User Execution

The crate supports running actions as a different OS user. This is
backed by an embedded cross-user helper binary:

- POSIX: a single `sudo -i <helper>` is spawned at session creation.
  Subsequent actions are dispatched through the helper's stdin/stdout
  IPC, avoiding the ~1s sudo startup cost per action. Cancel commands
  from `cancel_action` and `SessionCancelHandle` go through
  `cancel_writer`, a dup of the helper's stdin made at setup and shared
  by every handle. A cancel that arrives before the action's Run command,
  a timeout and a bare token cancel go through the helper's own stdin.
- Windows: similar design using `CreateProcessWithLogonW` or
  `CreateProcessAsUserW` depending on which `WindowsSessionUser` mode
  is in use.

The helper binary itself is not part of the public API — it's
embedded at build time by `build.rs`. The public surface is just the
`SessionUser` trait and its implementations.

## Platform Support

Primary target: POSIX / Linux (the main Deadline Cloud worker
platform). Windows support covers same-user execution, cross-user
execution with both password and logon-token `WindowsSessionUser`
modes, temp dir and embedded file permissions via ACLs, and process
tree kill via `CreateToolhelp32Snapshot`. A Windows-specific
`win32::get_process_user()` helper is public for callers that need
to identify the current process's user name; most of the
`win32` / `win32_permissions` module is crate-internal.

Cross-user integration tests run under Docker on Linux CI and with a
temporary test user on Windows CI. Both platforms are exercised by
the workspace's clippy, build, and test jobs.

## Versioning and Stability Conventions

This crate tracks revision 2023-09 of the OpenJD specification.
Revision gating lives in `ModelProfile` (from `openjd-model`), which
is passed in via `SessionConfig.profile` and used to derive the
expression-language profile for each action of the session's own
document; an Environment from another document may carry its own
through `Session::enter_environment_with_profile` /
`ServiceSessionConfig::environment_profiles`.

Enums that are `#[non_exhaustive]`:

- `SessionError`

Enums that are intentionally closed (their variant sets map to
finite, well-defined concepts):

- `SessionState`, `ActionState`, `ScriptRunnerState` (state machine
  shapes)
- `CancelMethod` (spec §5.3 defines exactly two cancellation modes)
- `StickyBitPolicy` (a three-valued policy with no room to grow)
- `LogContent` (a `bitflags` type — new variants added at the
  bit-flag level require a new constant, which is a minor/patch
  bump)
- `EmbeddedFilesScope` (step, env, and under RFC 0009 service — the three
  entities that carry embedded files)

`ActionMessage` is not `#[non_exhaustive]` today but probably should
be — `openjd_*` directives are an open-ended spec-extension point.
