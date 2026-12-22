# Service Session (RFC 0009)

## Overview

A **Service Session** runs the actions of one `<Service>` (RFC 0009, the `SERVICE`
extension) on the service host. It is implemented by `ServiceSession` in
`service_session.rs`, a sibling of `Session` that composes one: the `Session`
owns the working directory, the Environment stack, cumulative environment
variables, path mapping, redaction, the cross-user helper, and cleanup; the
`ServiceSession` adds the `Service.*` symbol scope, Service `variables`,
`onEnter`'s retained `openjd_env` changes, the background `onRun` driver with
its two-phase health check (readiness, then health monitoring until
UNHEALTHY), the second action slot in which `onHealthCheck` runs
concurrently with `onRun` (`COMMAND` probes), the `onWrapService*` hook
dispatch, and the constraint-7 teardown.

Normative references: wiki *How Jobs Are Run* § Services, including "Service
lifecycle" (constraints 1–10) and "Service failure and restart", and its
"Stdout/Stderr Messages" (`openjd_service_ready`); wiki *Template Schemas*
§4 item 8 (which Environments a Service Session enters), §4.3 item 5 and
`WRAP_ACTIONS` constraint 6 (`onWrapService*`), §4.3.1 (`WrappedService.*`),
§9.4 (`<ServiceHealthCheck>`), §9.6, §9.7 (`<ServiceActions>`, including the
environment variables within a Service), and §9.7.1 (concurrency with
`onRun`, rules 1–6).

### What this runtime decides, and what it leaves to the caller

The runtime implements everything that happens *inside* one Service Session.
The scheduler's decisions stay with the caller (`openjd-cli` or a worker
agent):

| Runtime (this crate) | Caller |
|---|---|
| Enter the configured Environments (each with the Service's values), run `onEnter`, launch `onRun`, probe readiness then health, report exit, relaunch, `onExit`, exit Environments, cleanup | Port allocation and `bindAddress`/`connectAddress` choice |
| Detect instance failures: ready timeout, `onRun` exit before READY, `onRun` exit at any time, UNHEALTHY (`failureThreshold` consecutive failed probes after READY) | Restart decision (`restartPolicy`, relaunch vs. new Session), Task gating, multi-Service ordering |
| Cancel `onRun` with its own `cancelation` method on request, at `end()`, and on UNHEALTHY ("Service failure and restart" step 2, performed here rather than by the scheduler) | When to cancel otherwise (scope complete, ready timeout, …) |
| Run `onHealthCheck` concurrently with `onRun` under the rules of §9.7.1; run the `onWrapService*` hooks of the entered wrapping Environment in place of the Service's actions | Select the Environments the Service's Sessions enter and their values (`job::Job::service_entered_job_environments` / `environment_parameters`); validate the stack (single wrap layer, Template Schemas §4.3 WRAP_ACTIONS constraint 6 — done by the model at template validation and job creation) |

## Why a sibling type, not a mode of `Session`

`Session`'s state machine runs one action at a time behind `&mut self`, and
every caller-facing operation (`enter_environment`, `run_task`, …) awaits the
action to completion. A Service's `onRun` is the opposite: it is launched and
*not* awaited, and while it runs the caller must be able to observe health,
observe exit, cancel it, and end the Session. Threading that through `Session`
would have meant a second state machine inside the first. Composition keeps
`Session` unchanged for Task Sessions and gives Service Sessions their own
small, explicit lifecycle.

The crate-internal seams `ServiceSession` uses on `Session` are `pub(crate)`:
`build_symbol_table`, `materialize_path_mapping`, `resolve_variables`,
`evaluate_env_vars`, `live_session_env_vars`, `embedded_files`,
`new_runner_base` / `restore_runner_base` (a fully configured
`ScriptRunnerBase`, carrying the cross-user helper), `cancel_fields` (the
Session's *main* cancel slot, so one `SessionCancelHandle` cancels whichever
action — Environment or Service — is running in it), `spawn_detached_helper`
/ `new_detached_runner_base` (a runner for the *second* slot, with its own
cross-user helper), `wrap_hook_base_symtab` / `service_wrap_hooks` and the
shared `seed_wrapped_action_symbols` (wrap hook dispatch), `callback_arc`,
`library_arc`, `limits`, `add_redacted_values`.

### Two action slots

`Session` runs one action at a time, and its cancel state is one slot
(`ActionCancelSlot`, wrapped by `CancelFields`): a token, a time-limit
channel, the running action's cancel method (`runner::CancelMethod`, from
`cancel_method_for_action`), and, when the slot's actions run through a
cross-user helper, the action's `HelperRunGate`, which a
`SessionCancelHandle` delivers a cancel to. A Service Session's `onEnter`,
`onRun`, `onExit`, and Environment actions all run in that **main slot** —
`ServiceSession::cancel_handle()` / `cancel_run()` target it — and register
in it exactly as a Task action does (`set_action`, then `set_cancel_method`
once the action to run, wrap hook or not, is resolved), so they are canceled
and terminated through the same path: the same cancel method, the same
helper Run gate, and the session-wide `SessionConfig::cancel_token` as the
parent of each action's token
(see [embedded-cross-user-helper.md § Cancel before Run](embedded-cross-user-helper.md#cancel-before-run)).

`onHealthCheck` is the one action that runs *while* another runs, so it
gets a **second slot** of its own: its own `ActionCancelSlot` (helper-routed
when the Session is cross-user; each invocation registers in it and hands its
`HelperRunGate` to the runner), its own
`ScriptRunnerBase` (built by `Session::new_detached_runner_base`, which does
not take the Session's cross-user helper), its own cross-user helper when the
Session is cross-user (`Session::spawn_detached_helper` — the helper protocol
runs one command at a time, so each concurrent action needs its own helper
process, spawned from the same helper binary and shut down with the runner),
and its own log attribution tag. The runtime alone cancels through the second
slot (when `onRun` exits, probing stops, or the Session
ends); the caller's handle never reaches it. The shared slot stays shared for
everything that runs one at a time, and only the concurrent action gets a
separate one.

Only an Environment action that fails, is canceled or times out makes the
inner Session ending-only, as it does for a Task Session (see
[session.md § Brittle Sessions](session.md#brittle-sessions)). The Service's
own `onEnter`, `onRun`, `onHealthCheck` and `onExit` run on the Service
Session's own runners rather than through `Session::settle_after_action`, so
a failure of one of them leaves the inner Session `Ready`. The Service
Session's own state carries that outcome instead: a failed `onEnter` is a
start failure (`StartFailed`, after which only `end()` is allowed), and an
`onRun` that exits leaves the Session open for the restart policy's
same-Session relaunch ("Service failure and restart" step 3, see
[Relaunch](#relaunch-constraint-5-failure-and-restart-step-3)). The test
`only_a_failed_environment_action_makes_a_service_session_ending_only`
(`tests/integration/test_service_session.rs`) pins this.

## ServiceSessionState

```rust
pub enum ServiceSessionState {
    Created,      // constructed; enter() next
    Entered,      // Environments entered, onEnter succeeded; launch() allowed
    Running,      // an onRun instance is running
    Exited,       // the most recent onRun has exited; launch() (relaunch) or end()
    StartFailed,  // an Environment onEnter or the Service onEnter failed; only end()
    Ended,        // end() completed
}
```

```
Created ──enter()──► Entered ──launch()──► Running ──(onRun exits)──► Exited
   │                    │                     │                          │
   │ (failure)          │                     │ cancel_run() → exit      │ launch() ──► Running
   ▼                    │                     │                          │
StartFailed             └──────── end() ──────┴──────────────────────────┴──► Ended
```

`Running → Exited` happens when the caller next observes the exit
(`wait_exit`, `launch`, `end`): the background driver publishes the exit on a
watch channel, and the `ServiceSession` reclaims the driver — restoring the
cross-user helper and recording any redacted values — at that point. A
wrong-state call returns `SessionError::InvalidServiceState { expected, current }`
with the message `Service Session must be in ENTERED or EXITED state, current:
RUNNING` (same shape as `InvalidState`).

## Construction

`ServiceSession::with_config(ServiceSessionConfig)`:

```rust
pub struct ServiceSessionConfig {
    pub session: SessionConfig,                 // as for a Task Session; `profile` is the Service's document's
    pub service: job::Service,
    pub environments: Vec<job::Environment>,    // the Job's Environments, in entry order
    pub environment_profiles: Vec<Option<ModelProfile>>, // per entry of `environments`: its document's profile when not the Service's
    pub environment_parameters: Vec<Option<EnvironmentParameterValues>>, // per entry of `environments`: its Environment parameter values (ENV_PARAMS)
    pub endpoints: ServiceEndpoints,            // own ports: port, bindAddress, connectAddress
    pub in_scope_endpoints: Vec<ServiceEndpoints>, // the Services it lists with the service key in dependencies (no bindAddress)
    pub decide_end_on: Option<CancellationToken>,  // canceling it decides the end (see "decide_end()")
    pub action_check: Option<ActionCheck>,      // asked before each Action that can depend on a Service (invariant W)
}

pub enum ServiceAction { Environment(usize), OnEnter, OnRun }
pub type ActionCheck = Arc<dyn Fn(ServiceAction) -> Result<(), String> + Send + Sync>;
```

**Documents and profiles.** `session.profile` is the profile of the Service's
*own* document (Template Schemas §1.2 item 3: an extension applies to the
document that lists it): the Job Template's for a `services` entry, the
attached Environment Template's for an external Service. It governs the
Service's actions, `variables`, `<ServiceScript>.let`, and embedded files.
The Job's Environments may come from other documents — an external
Service's Session enters the Job Template's `jobEnvironments`; a Job Template
Service's Session enters the attached Environments — so
`environment_profiles[i]` carries `Some(profile)` for `environments[i]` when
its document is not the Service's, and `enter()` enters it through
`Session::enter_environment_with_profile`, with
`environment_parameters[i]` (`ENV_PARAMS`) as its Environment parameter
values: the Service's own effective values (Template Schemas §3.2.2 applied to a Service, §9 item
4), which a Job from `create_job` carries in `job::Service::environment_parameters`. They travel in
the symbol table the Environment is entered with: `enter()` writes them onto `env.resolved_symtab`
with `EnvironmentParameterValues::environment_symbol_table`, as `Env.RawParam.*` and, for values
other than PATH and LIST[PATH], `Env.Param.*`, and the Session binds them for that Environment
only. Values `environment_symbol_table` refuses fail the start with
`SessionError::InvalidEnvironmentParameters` before the Environment is entered. `None`, or an
index past the end of that list, enters with `env.resolved_symtab` unchanged. For `environment_profiles`, `None`,
or an index past the end of the list, enters with the Session's profile. The CLI fills this from
each Job Environment's document (`PreparedRun::environment_documents`) and the profiles of the Job
Template and the `--environment` templates. A wrapping scope Environment from another document
resolves its `onWrapService*` hooks with its own document's library (`ServiceWrapHooks::library`)
while `WrappedAction.*` is resolved with the Service's (see "Wrap hooks").

Checks, before any directory is created:

- `endpoints.name == service.name`, else `SessionError::Runtime("Service 'svc'
  was given the endpoint assignment of Service 'other'")`.
- Every declared port, and every port a `TCP_CONNECT` check names, has an
  endpoint: else `SessionError::ServicePortUnassigned { name, port }` —
  `Service 'svc' port 'metrics' has no endpoint assignment`.
- Each endpoint's `protocol` is the declared port's `protocol` (§9.3 item 3;
  the number was allocated in that protocol's space): else
  `SessionError::Runtime("Service 'svc' port 'ingest' is declared UDP but its
  endpoint assignment is TCP")`. And every port a `TCP_CONNECT` check names
  is TCP (§9.4 item 2): else `SessionError::Runtime("Service 'svc':
  TCP_CONNECT health check names port 'ingest', whose protocol is UDP;
  only TCP ports can be probed")` — model validation already forbids this.
- A `COMMAND` health check comes with an `onHealthCheck`: else
  `SessionError::Runtime("Service 'svc': health check type is COMMAND but
  onHealthCheck is not defined")` (model validation already forbids this
  combination, §9.7 item 3).

The endpoint assignment's ports are then re-ordered into the Service's
`ports` declaration order, so `WrappedService.PortNames` / `.Ports` /
`.BindAddresses` / `.Protocols` are parallel lists in declaration order
(§4.3.1).

Then `Session::with_config(config.session)` runs — same working directory,
sticky-bit, cross-user helper, and host-info logging as any Session.

## `enter()` — opening the Session (constraints 1, 2 are the caller's; this is "Starting a Service")

Banner `Starting Service: <name>`. Any error leaves the state `StartFailed`
(a *start failure*), logs `Service '<name>' failed to start: <error>`, and
returns it; `end()` is still required.

1. **The Job's Environments** (Template Schemas §4 item 8; a Service belongs to no Step, so a Step's
   `stepEnvironments` are never configured here). For each configured
   Environment in order — the caller has already selected the Job
   Environments the Service's Sessions enter, exactly as a Step's (every `ALWAYS` one and every
   `BY_DEFAULT` one it does not decline, plus the `ON_REQUEST` ones it requests, less any whose
   `enableIf` is false for it or that an earlier one of its `exclusiveGroup` supersedes;
   `job::Job::service_entered_job_environments`), so every
   entry is entered, with nothing skipped:
   `Session::enter_environment_with_profile(env, symtab, None, None,
   environment_profiles[i])`, where `symtab` is `env.resolved_symtab`
   with `environment_parameters[i]` written onto it by
   `EnvironmentParameterValues::environment_symbol_table` (unchanged when
   that entry is `None`) — its own document's library when it has
   one, else the Session's. An Environment resolves against the plain
   Session scope and its `resolved_symtab`, onto which the caller has
   layered the `Service.*` endpoints of the Services that Environment lists
   (the CLI's `environments_with_endpoints`), as in a Task Session. An Environment `onEnter` failure
   returns `SessionError::EnvironmentScriptFailed`; the Environment counts as
   entered and is exited by `end()`, exactly as in a Task Session. When the caller gave an
   `action_check`, it is asked about `ServiceAction::Environment(i)` just before each enter (after
   the wait for the daemons of the Environments entered before it, RFC 0014,
   [daemons.md](daemons.md#the-wait)), and
   about `OnEnter` just before the Service's `onEnter` (and `launch()` asks about `OnRun` before
   each launch); `Err(reason)` refuses it with `SessionError::Runtime` (`Environment '<name>' was
   not entered: <reason>`, `Service '<name>' onEnter was not begun: …`, `Service '<name>' onRun
   was not launched: …`), that Action and the rest not begun, and `end()` exits what was entered.
   A refusal is not logged as a failure to start. `openjd run` uses it to keep lifecycle
   constraint 2 for every Action of a Service Session (invariant W).
2. **Symbol table**, built once and kept for the Session's lifetime:
   `Session::build_symbol_table(None, service.resolved_symtab)` (`Param.*`,
   `RawParam.*`, `Job.Name`, `<Service>.let` values, with PATH
   parameters re-mapped for this host and every path value, a
   `<Service>.let` one included, read in this host's path format
   (`to_symtab(PathFormat::host())`, Template Schemas §7.4), plus
   `Session.WorkingDirectory`), then
   `openjd_model::job::service_symbols::build_service_symbol_table(in_scope,
   Some(own))` merged in (own ports with `bindAddress`; the Services it
   depends on without), then `materialize_path_mapping` (`Session.HasPathMappingRules`,
   `Session.PathMappingRulesFile` — the rules file is written to the working
   directory), then `Service.File.*` (embedded file paths allocated under
   `EmbeddedFilesScope::Service`), then `<ServiceScript>.let` evaluated, then
   the embedded files' contents written.

   Embedded files are written **once**, here, and never again in the Session —
   not before `onRun`, not before any `onHealthCheck` invocation, not on
   relaunch, not before `onExit`. This is how Template Schemas §9.7.1 rule 1
   is satisfied: a Service Session's format-string values are constant for its
   lifetime, so the content never changes, and the rule explicitly allows
   leaving an unchanged file in place; since nothing is ever rewritten, no
   action can modify a file a still-running action was given.
   `Service.File.<name>` therefore resolves to the same path in every action.
3. **Service `variables`**, resolved once against that table with
   `Session::resolve_variables`, the function that resolves an Environment's:
   the same `string` target type, NUL rejection, and 2048-character cap
   (§4.4.2), in name order, and all of them before any is set.
4. **`onEnter`**, if defined (or `onWrapServiceEnter` in its place — see
   "Wrap hooks"): an ordinary foreground action (no default timeout; its
   `timeout` and `cancelation` apply; cancelable through `cancel_handle()`).
   Banner `Service onEnter: <name>`. A non-`Success` result is
   `SessionError::ServiceScriptFailed { name, action: "onEnter", reason }`
   with reason `exit code: N` / `canceled` / `timed out`, followed by
   `; openjd_fail: <message>` when the action emitted one (Template Schemas
   §9.7: the message is the failure's reason) — or, when the action exited 0
   and failed only because of the `openjd_fail` line (Template Schemas §9.7:
   from `onEnter` or `onExit` the line marks the action failed whatever its
   exit status), `openjd_fail: <message> (exit code: 0)`, so the reason
   leads with its cause. The same shape is used for an `onExit` failure in
   `end()`.

## Environment variables of a Service action

`service_env_vars()` layers, lowest precedence first:

1. `Session::evaluate_env_vars(None)` — `SessionConfig.os_env_vars`,
   `OPENJD_SESSION_WORKING_DIR`, and the entered Environments' `variables` and
   `openjd_env` / `openjd_unset_env` changes, in entry order (a later
   Environment overrides an earlier one);
2. the Service's `variables`;
3. `onEnter`'s `openjd_env` / `openjd_redacted_env` (when redaction is enabled
   by the profile) / `openjd_unset_env` changes.

A same-user action's child gets this map applied to the process environment it
inherits, as a Task's does, so a host variable the map does not name passes
through unchanged, even one that isn't valid Unicode ([subprocess.md § Child
environment](subprocess.md#child-environment)). A cross-user action runs through
the helper, whose child starts from the target user's environment instead
([cross-user.md](cross-user.md), [embedded-cross-user-helper.md](embedded-cross-user-helper.md)).

This is the precedence Template Schemas §9.7 states (Environments < Service
`variables` < `onEnter`). The map is recomputed for each action, so every
`onRun` instance (including relaunches) and `onExit` see `onEnter`'s changes —
they are retained across relaunches because `onEnter` is not re-run (constraint
5 / "Service failure and restart" step 3).

The same map is given to `onHealthCheck`, which therefore sees
`onEnter`'s variables too (RFC 0009: "every instance of *onRun*,
*onHealthCheck*, and *onExit*").

Messages honored per action (Template Schemas §9.7, the wiki's message
table, and §9.7.1 rule 2):

| Message | `onEnter` | `onRun` | `onHealthCheck` | `onExit` |
|---|---|---|---|---|
| `openjd_status` / `openjd_progress` | honored | honored | ignored (logged) | honored |
| `openjd_fail` | honored (fails the action when it exits) | honored (**cancels** `onRun`: an instance failure, see "Reported failure") | ignored (logged) | honored (fails the action when it exits) |
| `openjd_env` / `openjd_redacted_env` / `openjd_unset_env` | honored | ignored (logged) | ignored (logged) | ignored (logged) |
| malformed env command (`CancelMarkFailed`) | cancels + fails the action | ignored (logged) | ignored (logged) | ignored (logged) |
| `openjd_service_ready` | ignored (logged) | honored iff type is `STDOUT` | ignored (logged) | ignored (logged) |

"Ignored (logged)" is one `info` line, e.g. `Ignoring openjd_env from Service
'svc' onRun: environment variable messages are honored only from onEnter`, or
for the check `[onHealthCheck] Ignoring openjd_fail from Service 'svc'
onHealthCheck: messages on the health check's stdout are not honored`.
The value of an ignored `openjd_redacted_env` is still added to the Session's
redaction set — the directive's effect is ignored, not its secrecy. `onRun` and
`onHealthCheck` run at the same time, so every action of a Service Session
shares one redaction set (`action_filter::SharedRedactions`), created with the
Session (`Session::share_redactions_across_actions`) and given to every runner
the Session builds (`ScriptRunnerBase::shared_redactions`): the entered
Environments' actions, `onEnter`, `onRun`, every check invocation, `onExit`, and
the wrap hooks in their place. A value any action registers is redacted from the
next line of every action, in every form its filter holds it (a multi-line
value's first and last parts as substrings, its inner lines as whole lines), as
How Jobs Are Run "Stdout/Stderr Messages" requires ("in any future lines")
(`a_value_one_concurrent_action_registers_is_redacted_from_the_other`,
`a_multi_line_value_on_run_registers_is_redacted_from_later_actions`). Nothing a
Service sets is ever propagated to the entities in its scope: the `Session`'s
own `created_env_vars` are untouched by Service actions. The check's
`openjd_fail` does not even affect the check's own result: its result is its
exit status (rule 2), so an invocation that prints `openjd_fail` and exits 0
is READY, unless its `timeout` came due before the drain after its exit ended,
which is a failed probe. Under wrapping, the action name in these lines is the hook's
(`onWrapServiceRun`, …).

## `launch()` — the background `onRun` driver

Allowed in `Entered` and `Exited`, and in `Running` once that instance's exit has been
published but not yet settled (it is reclaimed first — the state moves to `Exited` — so a
caller may relaunch directly off `exit_watch`), unless the end of the Service Session has been
decided (`decide_end`), when it is `SessionError::Runtime`. Banner `Service onRun: <name> (launch N)`
and `Health check: <TYPE> (readinessTimeoutSeconds N[, readinessIntervalSeconds
N], healthIntervalSeconds N, failureThreshold N)` — or, for a `STDOUT` check
without a heartbeat, `Health check: STDOUT (readinessTimeoutSeconds N, no
heartbeat after READY)`. Steps:

1. Reclaim the previous driver, if any (restores the cross-user helper).
2. Resolve the action to run as `onRun` (the Service's, or
   `onWrapServiceRun`) and the health plan (below). For `COMMAND`,
   resolve the check action (the Service's `onHealthCheck`, or
   `onWrapServiceHealthCheck`) and build its second-slot runner
   (`prepare_health_check`: detached helper, detached runner base with
   `action_tag` = the check action's name, a fresh `ActionCancelSlot`,
   helper-routed when the Session is cross-user). A
   failure here — a wrap hook's scope not resolving, or the detached
   helper not spawning — is returned from `launch()` with the state
   unchanged.
3. Register a fresh cancel token in the Session's main cancel slot and
   record the action's cancel method (`cancel_method_for_action`, with a
   default notify period of 30 s — Template Schemas §5.3.2 "30 otherwise"),
   so `cancel_handle()` / `cancel_run()` deliver the right cancel, including
   over the cross-user helper pipe.
4. Build a `ScriptRunnerBase` via `Session::new_runner_base`, with the
   registration's `HelperRunGate` (this moves the cross-user helper into the
   runner).
5. Reset the Service action status to `Running` and notify the callback.
6. `tokio::spawn(drive_run(..))`, passing the runner, the cloned symbol table,
   the resolved environment, the plan, the status, the callback, and fresh
   `watch` channels for health and exit, and the Session's cancel handle
   (for canceling `onRun` on UNHEALTHY). The `run_subprocess` future is
   `Send` on every platform ([subprocess.md](subprocess.md)), which is what
   makes spawning possible.

`drive_run` is one `tokio::select!` loop, `biased` toward messages, around a
`HealthTracker` (phase: `Pending` → `Ready { failed_probes }` → `Stopped`).
For a `COMMAND` check it first spawns the check driver (`drive_health_check`,
a second task) with a `check_stop` token and a request channel: each probe is
one request carrying a `oneshot` for its `ProbeResult` (`Ok` or `Failed(why)`),
so invocations are sequential by construction. A `TCP_CONNECT` probe is a
`tcp_probe` future, bounded by its phase's interval; a `STDOUT` check has no
probe future — its probe is the `openjd_service_ready` message, with a
heartbeat timer after READY:

```
loop select! {
    msg   = message_rx.recv()                        → apply (status/progress/fail; service_ready = STDOUT probe; env lines ignored)
    r     = onRun future                             → exit observed; stop everything
    ()    = end decided (decide_end), once           → stop the check, drop the probe and the timers
    f     = the Session's first daemon failure       → DaemonFailed: stop probing, cancel onRun (RFC 0014)
    res   = probe in flight, if any                  → Pending: Ok → READY, arm next after healthIntervalSeconds (or Stopped if none);
                                                       Failed → "not yet READY: why", arm next after readinessIntervalSeconds
                                                       Ready: apply_health_probe → reset / "failed (n of t)" / UNHEALTHY → cancel onRun, stop the check
    ()    = next-probe timer, if armed               → start the next probe (unless Stopped)
    ()    = heartbeat timer, if armed (STDOUT)       → drain the lines read; unless one re-armed it, one failed probe
                                                       ("no openjd_service_ready line within Ns"); re-arm, or UNHEALTHY → cancel onRun
    _     = ready deadline, if Pending               → drain the lines read; if still Pending, TimedOut; stop the check
}
```

The probe, next-probe, heartbeat, ready-deadline and daemon-failure branches are off once the end
is decided (invariant E, below), and the two timer branches drain the lines the run has read before they
decide (invariant D, below).

Once `onRun`'s process has exited and a verdict is held for the exit (below),
the probe, heartbeat and ready-deadline branches are off until the run returns.

The onRun future is polled ahead of the probes and timers, so an exit ready
in the same poll as one of them is seen first: an instance that exits as its
ready deadline passes is `ExitedBeforeReady`, not `TimedOut`, one that exits as
its heartbeat deadline passes is not UNHEALTHY, and a probe success in the same
poll as the exit does not make it READY.

An `onRun` whose output floods spends the task's cooperative budget in its read
loop, which charges each line ([subprocess.md](subprocess.md)), and its future
returns Pending; a branch polled after it would then find the budget spent and
stay pending too. So the probe, next-probe, heartbeat and ready-deadline branches
are polled inside `tokio::task::unconstrained`: a probe or timer whose time has
come is ready whatever the budget. A Service that floods and never prints its
ready line is still timed out (`a_flooding_on_run_is_still_timed_out`), one that
floods after READY is still health-checked
(`a_flooding_on_run_after_ready_is_still_health_checked`), and a `TCP_CONNECT`
check of a flooding `onRun` still probes (`a_flooding_tcp_on_run_still_becomes_ready`,
`a_flooding_tcp_on_run_after_ready_is_still_health_checked`). The run branch
itself stays constrained, so a flood still yields to the rest of the runtime.

#### `onRun` exits when its process exits (invariant H)

How Jobs Are Run lifecycle constraint 10: "`onRun` exits when its process exits, whether or not its
descendants (processes it started, directly or through processes they started) still hold its
stdout or stderr open." The scheduler must find the exit "without waiting for `onRun`'s stdout or
stderr to close", "may then read the output that is left, but for a bounded time only", and
"nothing read then is acted on as if `onRun` were still running". The runtime keeps it in two
places.

**The run.** `onRun` runs with `SubprocessConfig::end_at_exit` ([subprocess.md](subprocess.md)
"Ending at the process's exit"). `run_subprocess` waits for the process as well as reading its
output, as it does for every action (an action completes when its command exits); once the process has exited it reads what is left of the output until EOF, for at
most 5 s (`STDOUT_GRACE_TIME`, the base's drain), and, with `end_at_exit`, until no line has come
for 50 ms (`EXIT_DRAIN_IDLE`), and then returns the exit. The action's own `timeout` continues to
apply during the drain (Template Schemas §5): one that comes due then ends the drain, and the run
returns a Timeout, with the exit's code, rather than the exit's own state. The idle end is short because output a
process leaves in its pipe is readable at once, so a 50 ms pause means what is left is open to a
descendant and idle. Output after the bound is not read.

What is left running is handled by the rule that applies to how the leader exited:

1. **The leader exited on its own** (an instance failure; for `onHealthCheck`, a finished probe):
   the rest of its process group (on Windows, its process tree) is terminated once the drain
   ends. Constraint 10: "The scheduler does not wait for a descendant that is still running before
   it treats `onRun` as exited; Service failure and restart steps 3 and 6, and constraint 7, say when
   it should be terminated". Step 3 terminates it before a relaunch in the same Service Session,
   and the drain ends before any relaunch can begin. For a cross-user `onRun` on POSIX the same
   holds: the helper leaves a descendant running after its child exits on its own
   ([embedded-cross-user-helper.md](embedded-cross-user-helper.md)), so `run_via_helper`, once the
   helper reports that exit, has the helper run a second command as the same user that SIGKILLs
   the child's process group (`end_rest_of_group`), before the action returns
   (`a_descendant_of_an_end_at_exit_command_is_killed_after_its_exit`; the cases, and the races
   it leaves after a `NOTIFY_THEN_TERMINATE` cancel, are in [subprocess.md](subprocess.md)
   "Ending at the process's exit"). On Windows a cross-user `onRun`'s descendants are not ended
   at its exit.
2. **The leader exited because it was canceled** (its cancelation method, a stop, Ctrl-C): nothing
   more is done at the exit. Constraint 10: "Canceling `onRun` while its process runs reaches a
   descendant only as the cancelation method in use says." So a descendant gets the method's own
   handling of the process group: under `NOTIFY_THEN_TERMINATE`, the notify, and the terminate
   once the notify period has run out; under `TERMINATE`, the terminate at the cancel.
   `a_canceled_on_run_s_descendant_gets_the_cancelation_grace` pins it: a descendant that traps
   the notify, takes 1 s and writes a marker, still writes it.

A cancel that comes after the process has exited is not acted on: the action has already exited,
and the drain returns within its bound. A timeout that comes due during the drain is acted on
(above): for `onRun`, the instance fails either way, since its process has exited: the run's state
is Timeout rather than the exit's own, it keeps the exit code, and `openjd run` still reports the
failure with that code (`describe_exit`; How Jobs Are Run lifecycle constraint 10 allows the timeout
to be the recorded reason, and does not require it); for a `COMMAND` invocation, the
probe fails (`onHealthCheck exceeded its timeout`) though the process exited 0
(`a_command_invocation_whose_drain_runs_past_its_timeout_fails_the_probe`).

**The driver.** `drive_run` records `onRun`'s process id (`SubprocessConfig::pid_slot`), and
`recorded_process_exited` reports the exit without waiting for the run: a non-reaping
`waitid(WNOWAIT)` while the process is unreaped, and `PidState::Exited` once `run_subprocess` has
reaped it and is reading what is left. Once the process has exited:

- a probe result, heartbeat deadline or ready deadline that comes due is held for the exit
  (`held_for_exit`, logged once, `Service '<name>' onRun has exited; its exit decides once its
  remaining output is read`): its branch, and every other verdict branch, stays off until the run
  returns, and the exit decides, as if it had won the poll;
- an `openjd_service_ready` line applied then does not make the instance READY or count as a
  heartbeat, whether it was read before or after the exit (constraint 10: the scheduler "acts on
  it, and not on the event or on any `openjd_service_ready` line it has not yet acted on");
- an `openjd_fail` line applied then gives the reason only: it is published (`Failed`, with the
  message) without canceling anything, as a line drained after the exit is (constraint 10: "an
  `openjd_fail` line read then, or read earlier and not yet acted on, may give its reason").

Invariant H: **once `onRun`'s process has exited, nothing decides the instance but the exit.** The
exit here is the run's result: the exit's own state, or a Timeout when `onRun`'s own `timeout` came
due during the drain ([subprocess.md](subprocess.md) invariant X). A
verdict that comes due while the process still runs applies as it comes due, whether or not the
run has spent its budget: a flood from a running process does not hold anything. Because the run
returns within the drain's bound once the process has exited, a held verdict waits at most that
long, and a hold never ends before the exit, so no held verdict ever applies.

**A probe's length and the hold.** A `TCP_CONNECT` probe lasts at most its phase's interval
(`readinessIntervalSeconds` or `healthIntervalSeconds`, "Health" below), and a `COMMAND`
invocation at most `onHealthCheck`'s `timeout` and the bounded read and wait after the kill
([subprocess.md](subprocess.md) "Final Wait After a Cancel or Timeout"). Neither length enters the
hold. A `TCP_CONNECT`
probe in flight when `onRun`'s process exits is never awaited: its branch is off once a verdict is
held, and off once the run returns, so the exit is published within the drain's bound however
much of its interval the probe has left. A `COMMAND` invocation in flight is stopped before the
exit is published, which its cancelation method bounds ("The caller", below). The ready deadline is
not held by a probe either: it runs while a probe is in flight (Template Schemas §9.4 item 4).

While `onRun` runs, the bound sets the schedule of a `TCP_CONNECT` check. Each probe starts an
interval after the previous one ended (§9.4), and lasts at most an interval, so, up to the few
milliseconds by which a timer fires late:

1. before READY, probes start at most `2 × readinessIntervalSeconds` apart;
2. after READY, they start at most `2 × healthIntervalSeconds` apart, and an instance whose
   probes start failing is UNHEALTHY at most `2 × failureThreshold × healthIntervalSeconds` after
   the last probe that passed ended.

A `COMMAND` check's schedule has the same shape with `onHealthCheck`'s `timeout` in place of the
probe's length.

**The caller.** From the process's exit until the exit is published on `exit_watch()` (the
drain, at most 5 s, then the stop of a `COMMAND` invocation in flight, which its cancelation
method bounds, rule 5 of "Concurrency of onHealthCheck with onRun"), the instance is not READY either, but a caller that reads only `exit_watch()` and
`health_watch()` sees nothing yet. `run_process_exit_watch()` becomes `true` at the exit itself (the
`pid_slot`'s `exited_watch`, [subprocess.md](subprocess.md) "Ending at the process's exit") and
stays `true`, so a scheduler can stop treating the instance as READY there and decide on the exit
once it is published (constraint 10: once the process has exited, "the scheduler has learned of
the exit"). `openjd run` does so (invariant W, the drain rows).

A cross-user `onRun` runs through the helper ([cross-user.md](cross-user.md)), which records no
process id. The helper ends it at its child's exit after a drain of at most 5 s (with no 50 ms
idle end), so a descendant that holds the output does not keep it running; but its exit is taken only once the helper returns,
its verdicts during that drain are decided by the poll order alone, and its
`run_process_exit_watch()` stays `false`.

The tests of the drain and the hold, one per path where H must hold:

| Path | Test |
|------|------|
| Leader exits at the ready deadline, 1000 lines unread | `an_exit_ready_with_the_ready_deadline_is_exited_before_ready` |
| Leader exits at the heartbeat deadline | `an_exit_ready_with_the_heartbeat_deadline_is_not_unhealthy` |
| Leader exits with a probe success in the same poll | `an_exit_ready_with_a_probe_success_is_exited_before_ready` |
| Leader exits with a 1 MiB pipe, 192 KiB unread (Linux) | `an_exit_with_a_full_large_pipe_at_the_ready_deadline_is_exited_before_ready` |
| Leader exits while a descendant holds the output, idle: the exit is published at once, the descendant terminated | `a_leader_exit_ends_on_run_while_a_descendant_holds_its_output`; `subprocess::tests::an_action_that_ends_at_exit_is_not_held_by_a_descendant` |
| A descendant floods after the exit: the drain's bound | `subprocess::tests::the_drain_after_the_exit_is_bounded` |
| Ready deadline and a ready line due during the drain | `a_ready_line_and_the_deadline_during_the_drain_are_decided_by_the_exit` |
| Probe success due during the drain | `a_probe_success_during_the_drain_is_decided_by_the_exit` |
| `openjd_fail` during the drain | `a_fail_line_during_the_drain_gives_the_exit_its_reason` |
| `openjd_fail` lines queued at the exit | `a_fail_line_read_during_the_drain_is_a_reported_failure`, `fail_lines_during_the_drain_keep_the_first_verdict_and_the_last_message`, `fail_lines_across_the_drain_keep_the_first_verdict_and_the_last_message` |
| The end decided during the drain | `the_end_decided_during_the_drain_leaves_the_instance_to_its_exit` |
| A canceled leader: the descendants get the cancelation method's grace | `a_canceled_on_run_s_descendant_gets_the_cancelation_grace` |
| A `COMMAND` invocation ends when its process exits | `a_health_check_invocation_ends_when_its_process_exits` |
| Without `end_at_exit`, the drain after the exit has no idle end | `subprocess::tests::an_action_that_does_not_end_at_exit_drains_until_eof` |
| A `TCP_CONNECT` probe in flight at the exit, its connection hanging within a 30 s interval (Linux) | `a_tcp_probe_in_flight_at_the_exit_does_not_delay_it` |
| The ready deadline passes while a `TCP_CONNECT` probe is in flight (Linux) | `the_ready_deadline_passes_while_a_tcp_probe_is_in_flight` |
| `openjd run`: a leader's exit with a descendant holding its output is an instance failure | `test_a_service_leader_exit_is_seen_while_a_descendant_holds_its_output` (cli) |

The tests that pinned the hold before the exit decided it, and what became of each:

| Test | Now | Why |
|------|-----|-----|
| `a_probe_after_the_leader_exits_with_idle_output_is_not_held` | removed; `a_leader_exit_ends_on_run_while_a_descendant_holds_its_output` | it pinned READY after the leader had exited; the exit now decides |
| `a_hold_ends_when_the_output_goes_idle` | removed | a hold no longer ends on idle output; the drain does (`subprocess::tests::an_action_that_ends_at_exit_is_not_held_by_a_descendant`) |
| `a_held_deadline_is_not_decided_by_a_descendants_late_ready_line` | inverted: `a_ready_line_and_the_deadline_during_the_drain_are_decided_by_the_exit` | the held deadline no longer applies at a cap: ExitedBeforeReady, not TimedOut |
| `a_held_probe_result_applies_when_the_hold_ends` | removed | no held verdict applies |
| `a_probe_success_during_a_held_deadline_does_not_make_it_ready` | inverted: `a_probe_success_during_the_drain_is_decided_by_the_exit` | the exit decides, not the held deadline |
| `a_fail_line_during_a_held_deadline_does_not_decide_it` | inverted: `a_fail_line_during_the_drain_gives_the_exit_its_reason` | the line gives the exit's reason; the deadline no longer applies |
| `heartbeats_after_a_held_heartbeat_count_again` | removed | no held heartbeat applies |
| `ready_lines_waiting_when_a_hold_ends_do_not_go_first` | removed | no line is replayed after a hold |
| `deferred_fail_lines_are_replayed_after_a_held_heartbeat` | removed | as above |
| `a_deferred_fail_line_is_replayed_after_a_held_probe_result` | removed | as above |
| `a_deferred_ready_line_is_replayed_as_a_heartbeat` | removed | as above |
| `a_verdict_with_nothing_to_read_does_not_use_up_the_hold` | removed | a hold is no longer used up: every verdict due after the exit is held |
| `a_held_heartbeat_applies_before_the_lines_waiting_when_its_hold_ends` | removed | no held heartbeat applies |
| `a_caller_cancel_during_a_held_ready_deadline_is_exited_before_ready` | removed | a cancel after the exit is not acted on (above), so it no longer sets `canceled` |
| `a_decision_during_a_hold_leaves_the_instance_to_its_exit` | replaced: `the_end_decided_during_the_drain_leaves_the_instance_to_its_exit` | same rule; the log line it matched changed |

These tests are POSIX only (the file is `cfg(unix)`); on Windows only the exit check itself is
tested (`a_recorded_exit_is_seen_without_reaping_it`), and the drain's terminate of the process
tree is not run by any local test.

#### Lines before timers, and the end decision (invariants D and E)

Two more rules order the verdicts: one against the lines the run has already read, one against
the caller's decision to end the Service Session. Both keep invariant H and the order in which the
branches are polled (the run first).

**Invariant D: lines the run has read are applied before a timer decides.** The run branch reads
`onRun`'s lines into the message channel, and the message branch applies them on its next pass, so a
line the run read in the same poll as an elapsed timer would otherwise be applied after the timer
had decided. So the ready-deadline and heartbeat branches first drain the channel
(`message_rx.try_recv()`) through the same handler as the message branch, and decide only what the
drained lines left undecided:

- at the ready deadline, a drained ready line makes the instance READY, and the deadline does not
  time it out;
- at the heartbeat deadline, a drained ready line is a successful probe and re-arms the heartbeat,
  so no probe has failed;
- at either, a drained `openjd_fail` is a reported failure.

A line counts as before the timer when the run has read it by the time the timer's branch runs.
This is the rule the exit already follows: what the run has produced by the time of the poll wins.
A probe branch does not drain. A `TCP_CONNECT` or `COMMAND` probe result is polled before the ready
deadline, and ready lines do not apply to those types. D keeps H: a timer that finds `onRun`'s
process exited holds its verdict for the exit (`hold_for_exit`) before it would drain, and lines
applied once the process has exited cannot decide.

**Invariant E: once the end is decided, nothing later decides the instance.** Once the caller has
decided to end the Service Session (`ServiceSession::decide_end`, which `end()` calls first),
nothing the driver observes after that decides the instance or cancels `onRun`:

- no probe starts, and no probe result, heartbeat deadline or ready deadline is applied;
- an `onHealthCheck` invocation in flight is canceled with its own cancelation method, and its
  result is discarded (`check_stop`);
- `onRun`'s own `timeout` no longer fires (`SubprocessConfig::timeout_disarm`, in `run_subprocess`
  and in `run_via_helper`); a timeout that fired before the decision stands;
- an `openjd_service_ready` line is treated like one drained after the exit: it does not make the
  instance READY and is not a heartbeat;
- an `openjd_fail` line only sets the fail message, as it does when drained after the exit.

Only `onRun`'s own exit, or the caller's cancel (`cancel_run`, `end()`), ends `onRun` from then on.
A verdict decided before the decision stands. This is How Jobs Are Run "Service failure and
restart": once the scheduler has decided to end a Service Session, nothing observed in it is a
failure of the Service, and probing stops. Lifecycle constraint 6 depends on it: a Service whose
scope has completed stays up while a client Environment's `onExit` still reaches it.

The decision wins a tie. Each verdict branch's guard, and each place a line could decide, checks the
token when it runs, so a verdict observed in the same poll as the decision, or after it, is not
applied, wherever the decision was made from. The decision's own branch (polled after the run, inside
`unconstrained` like the timers) stops the check and drops the probe and the timers. E keeps H: a
verdict held for the exit stays held, and the exit, which follows within the drain's bound, is
published as usual. E keeps D: a timer
branch that would drain is off. The exit is still observed and published; whether it is a failure is
the caller's call, and after the decision it is not one. The decision belongs to the Service Session
and cannot be undone: a later `launch()` is refused (`SessionError::Runtime`, `Service 'svc': the end
of its Service Session has been decided; onRun is not launched again`), and a new Service Session
starts undecided.

The tests for each path, one per path where D or E must hold. Each fails when the part of the
driver that serves its path is removed, except the rows that name no test, whose reasons follow.

| Path | Rule | Test |
|------|------|------|
| Ready line read in the same poll as the ready deadline | D | `a_ready_line_read_with_the_ready_deadline_makes_it_ready` |
| Heartbeat line read in the same poll as the heartbeat deadline | D | `a_heartbeat_read_with_the_heartbeat_deadline_is_a_successful_probe` |
| `openjd_fail` read in the same poll as the ready deadline | D | `a_fail_line_read_with_the_ready_deadline_is_a_reported_failure` |
| A ready deadline due once the process has exited: held, not drained | D, H | `a_ready_line_and_the_deadline_during_the_drain_are_decided_by_the_exit` |
| The probe, next-probe and heartbeat branches' own checks of the decision | E | none |
| Heartbeat deadline after the decision | E | `no_heartbeat_verdict_applies_after_the_end_is_decided` |
| `COMMAND` check after the decision: the invocation in flight canceled, no new one, its result not applied | E | `the_health_check_stops_when_the_end_is_decided` |
| Ready deadline, and a ready line, after the decision | E | `the_ready_deadline_does_not_apply_after_the_end_is_decided` |
| `onRun`'s `timeout` after the decision | E | `the_on_run_timeout_does_not_fire_after_the_end_is_decided` |
| `openjd_fail` after the decision | E | `a_fail_line_after_the_end_is_decided_is_a_message_only` |
| `openjd_fail` drained at `onRun`'s own exit, after the decision | E | `a_fail_line_drained_at_the_exit_after_the_end_is_decided_is_a_message_only` |
| `end()` decides first: no verdict during `onRun`'s cancel grace | E | `end_stops_the_health_check_before_canceling_on_run` |
| `launch()` after the decision | E | `launch_after_the_end_is_decided_is_refused` |
| The caller's `decide_end_on` token canceled | E | `canceling_the_decide_end_on_token_decides_the_end` |
| Disarmed timeout, same user | E | `subprocess::tests::a_disarmed_timeout_does_not_fire` |
| Disarmed timeout, through the cross-user helper | E | `cross_user_helper::run_via_helper_gate_tests::a_disarmed_timeout_sends_no_command` |
| Decision during the post-exit drain | E, H | `the_end_decided_during_the_drain_leaves_the_instance_to_its_exit` |

The per-branch checks of the decision in the probe and heartbeat branches (their guards and the
`continue` at the top of their bodies) and in the next-probe branch have no test of their own.
The decision's own branch, polled ahead of them, drops those futures in the pass that first sees
the decision, so the checks matter only when another thread decides the end between that branch
and a later one in the same pass, which a test cannot arrange. The ready-deadline branch's check
does have a test, because the decision's branch leaves the deadline armed.


A caller can also bind the decision to a token of its own
(`ServiceSessionConfig::decide_end_on`): the Session's decision is a child of that token, so
canceling it decides the end, wherever the Session is held at that moment, and `decide_end` does
not cancel the caller's token.

`openjd run` creates every Service Session with the Service's stop token as `decide_end_on`
(`launch_until_ready`, `crates/openjd-cli/src/run/services.rs`), and cancels that token
(`Managed::decide_end`) exactly when it has decided to stop the Service
([cli/run.md](../cli/run.md) "Stopping"), so a start or relaunch under way is decided by the same
token. Its rule: whenever a Service's scope completes, by any route, its end is decided before any
Task Session exits an Environment that lists it. Two decision points carry it. When the run fails,
it runs no further Task, so every scope has completed ("because the scope failed or was canceled",
How Jobs Are Run "Service lifecycle" constraint 6); the run's failure flag
(`run_failure::RunFailure`) can be set only together with the decision to end every Service
(`RunContext::fail_run`), so no Environment exits between the two. When the run ends without
failing, `execute_step` decides every Service before the Step's Environments exit (`run_goes_on`
false: the run's last Task has returned, or the Tasks ended with an error). When a step 8 stop is
deferred until the Task Session has exited an Environment that lists the dependent, the
dependent's Session is decided directly (`decide_end`). The watchers skip a Service Session whose
end is decided (`ServiceSession::end_is_decided`), so nothing observed in it is taken as an
instance failure.

Deciding every Service at a failure also cuts short every other Service's start or relaunch under
way, through its stop token, at the failure rather than when the Services are stopped. How Jobs Are
Run "Service failure and restart" allows this: "Nothing observed after the scope has completed is a
failure of the Service, whatever its kind, and the restart policy is not consulted", and the scope
of every Service has completed once the run runs no further Task.

**Invariant A: from a Task's start to the next gate, every Service failure that will fail the run is
acted on as soon as it is observed.** "Acted on" means `fail_run`, which decides every Service. A failure that will
not fail the run (one with attempts left) neither blocks that nor is lost: it is handled by the gate, with the requeue
the gate knows of. The places where it must hold, and how:

| Place | How it holds |
|-------|--------------|
| While a Task runs | the in-Task watcher (`run_task`): a FAILED in the Task's scope cancels the Task and fails the run; one outside it fails the run when the Task returns; an instance failure begins its recovery |
| At the Task's return, and a failure in the same poll | `collect_finished_service_failures` before the Step's Environments exit; a READY exit in that poll is seen by the exit watcher as the first Environment exits |
| While each Environment exits (a Step's, the completing scopes', the moves between Steps, the run's end) | the exit watcher in `exit_environments_down_to`: a FAILED fails the run at once; an instance failure that uses the last attempt goes to its recovery, whose FAILED follows; any other is deferred to the gate (`ServiceManager::defer_failure`) and the watcher goes on |
| At the gate | `poll_failures` (deferred instances included), `await_busy`; every FAILED is recorded (`GateOutcome::failure` is a list) |
| Between a move's exits and its enters (the Job Environments of the next Step) | `execution.rs:462` `run_workload`: the move's exits run first (`exit_job_environments_not_in`); if a failure was deferred or a start or relaunch is under way (`ServiceManager::needs_gate`), a gate runs again before any Environment of the Step is entered (lifecycle constraint 3); `test_a_service_failure_during_a_move_between_steps_is_gated`. Each enter after it is watched too (invariant W, below) |

A deferred instance is skipped by the watchers (`Managed::deferred_failure`), so it is not reported again; the flag
is cleared on every path that handles or drops the instance: its recovery begun (`spawn_recovery`, from the gate or
the in-Task watcher), a stop (`stop_managed`; `stop_to_restart`), and a new instance held READY (`await_busy`,
`promote_finished_relaunches`). Tests: `test_job_wide_service_stays_up_when_a_service_fails_after_a_deferred_failure`
(and `..._in_an_earlier_exit`, `..._deferred_rerun_failure`, each also checking that the deferred Service is not
relaunched after the run fails), `run::services::tests::a_deferred_failure_is_cleared_when_the_service_is_stopped_or_recovered`
(the stop and recovery paths), and `test_every_service_failed_at_one_gate_is_named_in_the_results` (text and
`--output json`).

**Invariant W: every Service is watched from its launch until its end is decided, and `onRun`'s
end is its process's exit plus a bounded drain.** It extends H, D, E and A and replaces none of
them. "Watched" means that a Service's failure is acted on, under A's rules, before any
Environment that lists the Service exits or is entered: a FAILED goes through `fail_run` (its
flag, `RunFailure::set`) at once; an instance failure that uses the last attempt goes to its
recovery, whose FAILED follows; any other is left to the next gate (`defer_failure`). And no
Action begins while a Service it depends on is not READY (lifecycle constraints 2 and 3): no
Environment that lists the Service is entered by the Task Session, and no Action of a Service
Session whose dependency set holds the Service begins, until a gate has handled it. The drain is H's: once the process has exited, its output is read for at most 5 s,
whoever holds the output, and the exit is published once a `COMMAND` invocation in flight
then has been stopped, which its cancelation method bounds. A Service is not READY from its
process's exit, before the exit is published: W treats it as failed from then on, and the
gate waits for the exit and decides on it (lifecycle constraint 10, "the scheduler has
learned of the exit"). And a Service is READY to a Service Session only in the Service
Session whose endpoints the dependent Session holds: once it is READY in a new one, those
values are no longer valid ("Service failure and restart" step 8).

Before the Task Session enters an Environment, `openjd run` asks how READY the Services it lists
are (`ServiceManager::listed_readiness`) and decides with `gate_before_enter`:

1. one is READY with a published instance failure, or its `onRun` process has exited and its exit
   is not yet published (`exit_draining`) (`Failed`): a gate runs first, every time,
   including after a gate has just run for the same Environment, because a gate always handles a
   published failure (`poll_failures`, then its recovery), so the loop ends once the attempts are
   used and the Service is FAILED;
2. one is active and starting, relaunching or idle to start (`Pending`): a gate runs first, once
   per Environment; one still not READY after that gate (held, or its start blocked) is entered
   against;
3. otherwise the Environment is entered.

A Service Session asks before each Action it begins (`ServiceSessionConfig::action_check`, from
one private place, `ServiceSession::check_action`, so no Action can skip it): each Environment's
enter (`ServiceAction::Environment`), the Service's `onEnter` and each `onRun` launch, the first
or a relaunch in the same Session. A Service Session has one dependency set for every
Action, lifecycle constraint 2's: "No Action of a Service Session … begins until … every listed
Service is READY, and every Service that an Environment the Service Session enters lists is
READY". It is the Services the Service lists plus the Services every Environment its Session
enters lists: `Managed::depends_on_services`, the set `start_pending` waits on before it starts
the Service, which each instance carries (`Instance::depends_on`) and `action_check` checks, one
definition for both (`the_start_gate_and_the_action_check_share_one_dependency_set`). So an
Environment's enter is refused when a Service that another of the Session's Environments lists, or
that the Service lists, is not READY, as the constraint's sentence requires. `openjd run` answers
from `Shared::ready`, the watches of every READY Service's instance as the manager last published
them (`publish_ready`, wherever a Service may have become READY): an Action is refused when a
Service of the set is not in that map, is READY in another Service Session than the one this
Session was started against, has published an instance failure, or has exited, which it has
once its `onRun` process has (`run_process_exit_watch`), before the exit is published. Each
Service Session is numbered (`Instance::session_number`, from `Shared::session_counter`), and
`start_pending` records on a new instance the number of the Service Session each Service of its
set is READY in when it is given their endpoints (`Instance::dependency_sessions`); the map
carries the number (`DependencyWatch::session`), and the check compares them. A refused Action ends the Session, and the
Service goes back to the gate (`Launch::Regate`, `Outcome::Regate`), which starts it again in a
new Service Session once those Services are READY, using none of its attempts.

So a refused relaunch in the same Service Session becomes a start in a new one, with new ports,
and the Service's own dependents are stopped and started again under "Service failure and
restart" step 8. Lifecycle constraint 2 requires the wait ("No Action of a Service Session …
begins until … every listed Service is READY"), and when the dependency has begun a new Service
Session, step 8 already requires the dependent to begin a new one, since the endpoints it holds
are no longer valid. Holding the dependent in its own Session until a dependency that relaunches
in place is READY again would keep its ports, but it is a second wait path for a rare case, so it
was not taken (`test_a_refused_relaunch_starts_a_new_session_and_restarts_dependents`).

The stretches of `openjd run` where W must hold, and the code that holds it (lines of
`crates/openjd-cli/src/run/` and `crates/openjd-sessions/src/` at the commit this text describes):

| Stretch | How W holds | Code | Test |
|---------|-------------|------|------|
| A Task runs | the in-Task watcher, as A says | `mod.rs:1096` `run_task` (`task_or_service_event`) | `test_service_failed_during_a_flooding_task_cancels_it` |
| A Task's return to the next gate | `collect_finished_service_failures` before the Step's Environments exit; then only exits (next row) and the scope stops run before the next gate, and the next gate's `poll_failures` handles what they left | `execution.rs:805` `execute_step` | the route table's rows for a Task's return |
| An Environment exits (Task Session) | the watcher around each exit | `mod.rs:574` `exit_environments_down_to` → `mod.rs:1285` `watch_services_while` | `test_job_wide_service_stays_up_when_a_service_fails_during_an_environment_exit` |
| An Environment is entered by the Task Session (a Job Environment, a Step Environment, one entered again in a new Task Session) | the same watcher around each enter; before each Environment, `gate_before_enter` (the rule above) decides whether a gate runs first | `mod.rs:453` `enter_environment`; `mod.rs:354` `move_to_job_environments` with `execution.rs:462` `run_workload`; `execution.rs:805` `execute_step`; `mod.rs:673` `gate_services_for` with `mod.rs:853` `reenter_environments` | `test_unwatched_enter_does_not_enter_a_dead_service`, `test_a_step_environment_is_not_entered_with_a_dead_service`, `test_an_environment_after_a_reentering_gate_is_not_entered_with_a_dead_service`, `test_an_unhealthy_or_reporting_service_is_relaunched_before_a_listing_enter`; the watcher's own work, a FAILED during an enter: `test_a_service_failed_during_an_enter_fails_the_run_before_the_next_enter` |
| `await_busy` (a gate waits for a start or relaunch) | the READY Services are watched while it waits; an instance failure that `poll_failures` reports interrupts the wait, the task awaited is put back, and the gate handles the failure before it starts anything (a lost driver is one: `published_failure` reports it, `exit_lost`; a failure the watcher reports that `poll_failures` does not would stop the watching, and the task would be awaited alone). Services may then still be `Busy`: a step 8 dependent among them is stopped by awaiting its start and ending its Session (`end_session_of`, the one place a `Managed` state with a live Session is replaced, which `stop_managed` uses too), so no Session is dropped without its end | `services.rs:2528` `await_busy`; `services.rs:3287` `end_session_of` | `test_a_service_failed_while_a_gate_waits_is_relaunched_at_once`, `test_an_interrupted_wait_ends_a_busy_dependent_s_session` |
| A Service Session's Action 1: an Environment's enter | `start_pending` starts nothing while a READY Service has a published failure (the gate handles it first); then `action_check`, over the Session's one set, before each Environment | `services.rs:2830` `start_pending`; `service_session.rs:988` `enter_inner`; `services.rs:3022` `action_check` | `test_a_service_session_does_not_enter_an_environment_listing_a_dead_service`; `start_pending`'s early return has no test of its own: with the `await_busy` interrupt also removed, `test_unwatched_gate_await_does_not_enter_a_dead_service` fails |
| A Service Session's Action 2: the Service's `onEnter` | `action_check`, over the same set, before it | `service_session.rs:988` `enter_inner` | `action_check_is_asked_before_each_action_and_a_refusal_stops_it` |
| A Service Session's Action 3: an `onRun` launch, the first or a relaunch in the Session | `action_check`, over the same set, before it; a refused relaunch becomes a new-Session start (above) | `service_session.rs:1155` `launch`; `services.rs:3644` `launch_until_ready` | `test_a_service_s_own_action_does_not_begin_against_a_dead_service` (a Service it lists), `test_a_service_s_onrun_waits_for_a_service_its_environment_lists` (a Service an Environment of its Session lists), `test_a_refused_relaunch_starts_a_new_session_and_restarts_dependents` |
| A Service Session's Action 4: `onHealthCheck` | exempt: an invocation runs only while `onRun` runs, which began only once its dependencies were READY, and a dependency that fails then is handled by step 8 for the dependent, not by a check per probe | (none) | (none) |
| A Service Session's Action 5: `onExit` | exempt: it is the Session's teardown, which lifecycle constraint 7 runs once any Action has run, whatever its dependencies' state; a client `onExit` still reaching a Service is constraint 6's | (none) | (none) |
| The Task Session's end at a gate (step 8) | its exits are watched (above); the new Session enters again through `reenter_environments`, which stops before an Environment `gate_before_enter` says waits for a gate, and the gate runs again | `mod.rs:673` `gate_services_for` | `test_unwatched_gate_session_end_does_not_reenter_a_dead_service`, `test_an_environment_after_a_reentering_gate_is_not_entered_with_a_dead_service` |
| A relaunch (in the background) | the relaunch itself is decided in its task, and its `onRun` launch is Action 3; the other Services are watched by the stretch the run is in (a Task, an exit or enter, `await_busy`); its own exit is the drain's (next row) | `services.rs:3463` `start_or_recover` | `test_job_wide_service_stays_up_when_a_relaunch_fails_during_an_environment_exit` |
| The post-exit drain | invariant H: the exit decides, once the drain (at most 5 s, or ended by the action's timeout as a Timeout) and the stop of a `COMMAND` invocation in flight have ended; the rest of the process group is terminated when the leader exited on its own | `subprocess.rs:792` `run_subprocess`; `service_session.rs:2521` `drive_run` (`hold_for_exit`) | the tables under H |
| The post-exit drain of a Service others depend on | from the process's exit the Service is not READY: `run_process_exit_watch` is `true` (`PidSlot::exited_watch`, set where `run_subprocess` collects the exit), so `action_check` refuses an Action of a dependent's Session (Regate), `listed_readiness` returns `Failed` and `start_pending` starts nothing (`exit_draining`), and the gate first waits for the exit to be published (`await_exit_drains`: the drain, then the stop of a `COMMAND` invocation in flight), then decides on it (`poll_failures`); a driver lost before it publishes an exit is an instance failure (`exit_lost`), as for the in-Task watcher, so the wait and the gate end | `subprocess.rs:390` `PidGuard::exited`; `service_session.rs:863` `run_process_exit_watch`; `services.rs:3022` `action_check`; `services.rs:3117` `exit_draining`; `services.rs:2478` `await_exit_drains` | `test_a_dependent_action_waits_while_its_dependency_s_exit_drains` (a dependent's Action), `test_a_task_waits_while_its_service_s_exit_drains` (the gate before a Task), `test_an_environment_waits_while_its_service_s_exit_drains` (an enter by the Task Session); `the_process_exit_is_known_before_the_drain_ends`, `subprocess::tests::the_exit_is_on_the_slot_before_the_drain_ends`, `..._after_a_wait_at_eof`; `start_pending`'s early return has no test of its own: without it a dependent's start is refused by `action_check` instead (Regate) |
| A dependent's relaunch in its own Service Session after a Service it depends on began a new one | `action_check` refuses the relaunch's `onRun` launch, and any later Action of the Session, because the Service is READY in another Service Session than the one recorded for it (`dependency_sessions`); the Service goes back to the gate (Regate), which starts it again in a new Service Session with the current endpoints (step 8) | `services.rs:3022` `action_check`; `services.rs:2830` `start_pending` | `test_a_dependent_relaunch_after_its_dependency_s_new_session_starts_a_new_session` |
| Ctrl-C | every Service's stop token is a child of the run's cancel token, so the interruption decides every Session at once (E), and nothing observed after is a failure | `services.rs:1052` `register` | the route table's Ctrl-C row |
| A Step that runs no Task (`--tasks '[]'`) | its Services are not started (constraint 9), so the Task Session enters none of the Step's Job Environments from the first that lists a Service on, and no Step Environment when one was dropped or the Step lists a Service; nothing it enters lists a Service | `execution.rs` `run_workload` (`lists_a_service`, the truncated targets) and `execute_step` (`enter_step_environments`) | `test_a_step_that_runs_no_task_enters_only_the_environments_before_a_listing_one`, `test_a_step_that_runs_no_task_and_lists_a_service_enters_no_step_environment`, `test_a_step_that_runs_no_task_enters_no_environment_listing_a_bound_requirement` |
| A relaunch's backoff (in the background) | no Action begins and nothing is decided during it; the Service is `Busy`, so it is not READY to any gate, enter or `action_check`, and the Services it depends on are watched by the stretch the run is in | `services.rs` `start_or_recover` | the table under invariant B |

Each route by which `openjd run` ends a Service's scope or Service Session, where it is decided, and
its test. Lines are those of `crates/openjd-cli/src/run/` at the commit this text describes; each
names the function too, which outlives a line number.

| Route | Decided at | Test |
|-------|------------|------|
| A Step-scoped Service's last Step: its last Task returns | `execution.rs` `execute_step`, `complete_scopes(remaining)` | `test_service_stays_up_for_a_client_on_exit_after_its_scope_completes_heartbeat`, `..._timeout`, `..._fail` |
| A Step-scoped Service's last Step that runs a Task, when a later Step of its scope runs none (`--tasks '[]'`): its last Task returns | `execution.rs` `run_workload` builds `remaining` from the later Steps that run a Task (`step_runs_tasks`), so `execute_step`'s `complete_scopes(remaining)` completes the scope | `test_service_stays_up_for_a_client_on_exit_with_a_step_that_runs_no_task_heartbeat`, `..._timeout`, `..._fail`; `test_a_step_that_runs_no_task_does_not_keep_a_rerun_scope_open` |
| The run's last Task returns (a Service whose scope is every Step) | `execution.rs` `execute_step`, `run_goes_on` false (`Ok(Done)` with `last_tasks`, which is `remaining` empty) → `complete_all_scopes` | `test_job_wide_service_stays_up_for_a_step_environment_on_exit` |
| The Step's Tasks end with an error (`execute_step_tasks` returns `Err`) | `execution.rs:891-898`, `run_goes_on` false (`Err(_)`) | `test_job_wide_service_stays_up_when_the_tasks_end_with_an_error` (`--tasks` names a value outside the parameter space) |
| The run fails: a Task fails (`mod.rs:1096` `run_task`) | `RunContext::fail_run` (`mod.rs:1026`; `run_failure.rs:37`, `RunFailure::set` → `complete_all_scopes`) | `test_job_wide_service_stays_up_for_a_step_environment_on_exit_after_a_task_fails` |
| The run fails: an Environment's `onExit` fails while Environments exit (`mod.rs:574` `exit_environments_down_to`) | `fail_run` | `test_job_wide_service_stays_up_when_an_environment_on_exit_fails` |
| The run fails: a Service becomes FAILED: at a gate (`mod.rs:1075` `record_service_failure`), or during a Task (`mod.rs:1096` `run_task`) | `fail_run` | `test_job_wide_service_stays_up_when_a_service_fails_at_a_gate` (gate), `test_job_wide_service_stays_up_when_a_service_fails_during_a_task` (during a Task) |
| The run fails: an Environment cannot be entered: its scope does not resolve (`mod.rs:469`) or its `onEnter` fails (`mod.rs:453` `enter_environment`) | `fail_run` | `test_job_wide_service_stays_up_when_an_environment_on_enter_fails` (`onEnter`); none for a scope that does not resolve, the same call |
| The run fails: the interruption is recorded (`mod.rs:1251` `record_interruption`) | `fail_run` | none: Ctrl-C has decided already (next row) |
| The run fails: a Service Session's teardown fails (its `onExit`, or an Environment exit, in `end()`), recorded by `end_instance` (`Shared::teardown_errors`) | `RunContext::collect_service_teardown_errors` → `fail_run`, after each gate pass (`gate_services_for`), in `collect_finished_service_failures`, after `stop_completed_scopes` (`execute_step`) and the requeue's stops (`RunContext::apply_rerun_plan`), and after `stop_all` (`record_stop_all`) | `test_a_failed_service_on_exit_in_a_relaunch_fails_the_run_at_the_gate` (gate); `test_a_failed_service_on_exit_fails_the_run` (`stop_completed_scopes`, then `stop_all` would catch it) |
| The run fails: `stop_all` returns an internal error (a background task panicked) | `RunContext::record_stop_all` → `fail_run` | `run::tests::an_error_stopping_the_services_fails_the_run` |
| A Service becomes FAILED during a Task outside its scope, reported by the in-Task watcher (sweep site (a)) | `mod.rs:1096` `run_task` notes it, and `mod.rs:1212` collects it when the Task returns (`collect_finished_service_failures` → `record_service_failure` → `fail_run`), before the Step starts another Task or its Environments exit | `test_job_wide_service_stays_up_when_an_out_of_scope_service_fails_during_the_last_task`, which also checks that the Results name T, not S. It fails only when this collection and the next row's are both removed: each alone covers a Step's last Task, and for an earlier Task the gate before the next one fails the run too |
| A start or relaunch reaches FAILED while a Step runs and no watcher reports it, or in the same poll as the Step's last Task returns, which the Task wins (the I31 order) (sweep sites (b), (c)) | `execution.rs:805` `execute_step`, `collect_finished_service_failures` before the Step's Environments exit: it takes every settled `Busy` outcome (`ServiceManager::take_finished_failures`, `services.rs:2132`) | none: by construction, the same call as the previous row; a test would need a relaunch to settle in the poll the Task returns in, which no hook arranges |
| A FAILED that `stop_completed_scopes` would collect only after the Job Environments that list completing Services have exited (sweep site (d)) | `execution.rs:920`, `collect_finished_service_failures` before `exit_environments_of_completing_scopes` | none: by construction, as above |
| A Service fails while an Environment exits, using its last attempt (a READY instance's exit, or a relaunch that reaches FAILED) | `mod.rs:574` `exit_environments_down_to` → `watch_services_while`: the Services stay watched while each Environment exits; a FAILED verdict fails the run at once (`RunFailure::set`, `mod.rs:1303`), an instance failure that uses the last attempt is handed to its recovery (`uses_last_attempt`, `mod.rs:1305`), whose FAILED follows on a later pass, and the FAILED is recorded after the exit (`mod.rs:604`) | `test_job_wide_service_stays_up_when_a_service_fails_during_an_environment_exit` (READY exit), `test_job_wide_service_stays_up_when_a_relaunch_fails_during_an_environment_exit` (relaunch) |
| A Service fails while an Environment exits and has attempts left | deferred to the next gate (`defer_failure`); the watcher goes on, so a later FAILED in the same or a later exit still fails the run at once | `test_job_wide_service_stays_up_when_a_service_fails_after_a_deferred_failure` and its two variants |
| Several Services reach FAILED in one watcher pass, during a Task | `services.rs:2031`, `promote_finished_relaunches` reports the union of their scopes, so a running Task in any of them is canceled | none: by construction; the auditor's repro needs a test hook and fails 2 of 12 runs |
| Ctrl-C | the stop tokens are children of the run's cancel token (`services.rs:1151`), so the binding decides every Session at once | none: the binding the relaunch row tests; the interruption also cancels the client Environments' own `onExit`, so a probe cannot watch one reach the Service |
| A relaunch waits in its backoff when the scope completes or the run stops | the wait ends on the stop token and returns `Outcome::Stopped` (invariant B) | `test_an_interruption_ends_the_relaunch_backoff` |
| The run stops between Steps, or its last Steps run no Task | `execution.rs:462` `run_workload`, `complete_all_scopes` before the Job Environments exit | `test_job_wide_service_stays_up_when_a_service_fails_at_a_gate` fails only when this call and `fail_run`'s are both removed: every route reaching it has decided already, and it is kept so the Job Environments never exit with a Service undecided |
| `run_workload` returns an error | `execution.rs:12` `execute`, `complete_all_scopes` before `exit_environments_down_to(0)` | none: an internal failure no template is known to cause |
| A start or relaunch is under way when the scope completes | the binding, `services.rs:3692` (`decide_end_on: Some(stop.clone())`) | `test_relaunch_cut_short_stays_up_for_a_client_on_exit` |
| A step 8 dependent's stop is deferred until the Task Session has exited its client Environment | `services.rs:1663` `defer_stops_for_task_session`, `decide_end_of`; it runs right after an `await_busy` that was not interrupted, which awaits every start and relaunch, so the dependent is READY there; after an interrupted one a dependent may still be `Busy`, and only its READY entries' ends are decided here (the `Busy` one is ended when `restart_dependents` stops it, `end_session_of`) | `test_new_session_dependent_stays_up_for_a_client_on_exit_while_its_stop_waits` |
| A set of Services is stopped (`stop_set`), or the step 7 consumers or step 8 dependents of one requeue or gate pass are (`stop_to_restart`) | `services.rs`, `Managed::decide_end` for each before the first is stopped (`stop_set`, `decide_ends_before_stops`) | for a requeue and a gate pass, unit test `every_end_is_decided_before_the_first_stop`: a Service stopped later has its end decided while an earlier one is ended |

No RERUN is pending when a Step's Tasks were the run's last. A pending one is a `RERUN` Service
relaunched while a Step outside its scope ran, so its scope had not completed, and `remaining`,
which holds only the later Steps that run a Task ([cli/run.md](../cli/run.md) "A Step that runs no
Task"), holds a Step of it. A Step that runs no Task under `--tasks '[]'` keeps no scope open
(lifecycle constraint 6: a scope completes once "no Step in the scope has a Task that could still
run"), so a Service whose scope holds one is decided at the last Step of its scope that runs a Task
and stopped after it (`test_a_step_that_runs_no_task_does_not_keep_a_rerun_scope_open`, and the
first route below with `_with_a_step_that_runs_no_task`).

After the exit, remaining messages are drained with the same handler, except
that an `openjd_service_ready` drained after the exit cannot make the instance
READY or count as a heartbeat (How Jobs Are Run "Service lifecycle" constraint
10), and a probe result is no longer received. The driver awaits the check
driver (so an invocation in flight is canceled and reaped before the exit is
published — and so before `end()` can run `onExit`, rule 5), merges its
redacted values, then: if readiness is still pending (not decided by READY, a
timeout, or a reported failure) it becomes `ExitedBeforeReady`; it logs
`Service '<name>' onRun exited: <state> (exit code: N)[, canceled by the
runtime[: UNHEALTHY]]`, finishes the status, notifies the callback, publishes
the `ServiceRunExit`, and returns the runner.

`onRun` runs with **no default timeout**; a declared `timeout` is measured
from launch and its expiry is reported as `state: Timeout` (Template Schemas
§5 note 3: an instance failure).

### Health

```rust
pub enum ServiceHealth {
    Pending,                                               // phase 1: no probe has passed
    Ready { message: Option<String>, failed_probes: u64 }, // phase 2; message = STDOUT ready text; failed_probes < failureThreshold
    TimedOut,                                              // readinessTimeoutSeconds elapsed; onRun may still run
    ExitedBeforeReady,                                     // onRun exited first
    Unhealthy(ServiceUnhealthy),                           // failureThreshold reached; onRun canceled by the runtime
    Failed { message: String },                            // onRun reported openjd_fail; onRun canceled by the runtime
}

pub struct ServiceUnhealthy {
    pub failed_probes: u64,       // == failure_threshold
    pub failure_threshold: u64,
    pub last_failure: String,     // what the last failed probe reported
}
// Display: "3 consecutive health probes failed (failureThreshold: 3); last probe: <last_failure>"
```

`is_terminal()` is true for everything but `Pending` (it is what
`wait_ready()` returns on); `is_ready()` for `Ready` only. The watch channel
re-sends `Ready` whenever `failed_probes` changes, so a scheduler can log
each below-threshold failure if it wants to.

One probe mechanism, two phases (Template Schemas §9.4). **Phase 1 (readiness):** the first probe
starts as soon as `onRun` is launched; each failed probe logs `Service '<name>' is not yet READY:
<why>` and the next starts `readinessIntervalSeconds` (model default 1 for `TCP_CONNECT`, 5 for
`COMMAND`) after it ends; the first success makes the instance READY (`Ready { failed_probes: 0 }`)
iff `onRun` is still running. `readinessTimeoutSeconds` (model default 300) is measured from launch
and runs continuously, including while a probe is in progress. **Phase 2 (health):** a probe starts
`healthIntervalSeconds` (model default 30) after the previous one ends. A failure increments
`failed_probes` and logs `Service '<name>' health probe failed (n of t): <why>` (warn); a success
resets it, logging `Service '<name>' health probe ok; failure count reset from n` when it was
non-zero and `Service '<name>' health probe ok` (debug) otherwise, so a consumer can show the whole
probe timeline — `openjd run --verbose` does. When `failed_probes` reaches `failureThreshold` (model
default 3) the instance is UNHEALTHY: `Service '<name>' is UNHEALTHY: <ServiceUnhealthy>` (error),
`Unhealthy` is published, probing stops (the check driver is stopped), and the runtime cancels
`onRun` with its own cancelation method through the Session's cancel handle (`Canceling Service
'<name>' onRun: the instance is UNHEALTHY`) — the cancel that "Service failure and restart" step 2
assigns to the scheduler, which this runtime performs itself. The resulting `ServiceRunExit` has
`unhealthy: Some(..)` and `canceled: false`: UNHEALTHY is an instance failure, and the caller takes
the restart decision once the exit arrives. A probe result that arrives after probing stopped is
discarded.

**Reported failure.** An `openjd_fail: <message>` line on `onRun`'s stdout
while `onRun` runs is an instance failure in itself (Template Schemas §9.7):
the driver publishes `ServiceHealth::Failed { message }` on the health watch
**at once** — so the scheduler sees the instance UNREADY the moment the line
is read, before the canceled `onRun` has exited, and gates no further Task on
it — cancels `onRun` with its own cancelation method, as on UNHEALTHY
(`Canceling Service '<name>' onRun: it reported openjd_fail: <message>`), and
stops probing (an in-flight `COMMAND` invocation is canceled with its own
method, no further probe or heartbeat timer is armed, a later
`openjd_service_ready` line does not make the instance READY). The resulting
`ServiceRunExit` has `reported_failure: Some(message)`, `fail_message:
Some(message)` and `canceled: false`. Only the first such line acts; later
ones only update the status message, and a line read after an UNHEALTHY
verdict already canceled `onRun` is likewise a message in passing (`unhealthy`
wins). It may arrive before or after READY: `Failed` is terminal, so before
READY `wait_ready` returns it (not `ExitedBeforeReady`). The `running` guard
in `HealthTracker::apply` means a line that is only drained after `onRun` has
already exited cannot cancel anything and sets `fail_message` alone. The
message is redacted like the echoed line (`ActionFilter` applies the Session's
redactions to the `openjd_fail` and `openjd_status` payloads), so a value
registered with `openjd_redacted_env` never reaches a failure's reason. When
the caller's own cancel raced it, `canceled` is also `true` and the exit is
not a failure, as for UNHEALTHY.

- **`TCP_CONNECT`** — for each probed port (the check's `ports`, which the
  model restricts to TCP ports and defaults to every declared TCP port — a
  UDP port of a mixed Service is never probed, §9 item 7), the probe address
  is the loopback address of the same family when `bindAddress` is a
  wildcard (`0.0.0.0` → `127.0.0.1`, `::` → `::1`), otherwise `bindAddress`
  itself (an IP literal or a hostname). One probe connects to every target at
  once (`tcp_probe`, one connect future per target, polled together) and
  closes each connection as soon as it is made; it succeeds when every
  connection has. Template Schemas §9.4 item 1 gives its two ends:
  1. A connection that is refused or fails fails the probe at once, even
     while another target's connection is still pending (`TCP connect to
     port 'main' (127.0.0.1:4100) failed: Connection refused`). When several
     fail in the same poll, the first in the check's port order is named.
  2. A probe whose connections have not all succeeded within its phase's
     interval of its start, `readinessIntervalSeconds` before READY or
     `healthIntervalSeconds` after, is abandoned: the pending connections
     are dropped and the probe fails naming the first target, in port
     order, still pending (`TCP connect to port 'main' (127.0.0.1:4100) did
     not succeed within 3s`). There is no bound per connection: one that
     succeeds after 2 s within a 3 s interval succeeds. The bound
     (`tcp_probe_bound`) is never below 1 s (`TCP_PROBE_MIN_BOUND`), the
     least interval §9.4 allows: a Job deserialized without validation can
     carry an interval of 0, and a zero bound can abandon a probe before a
     hostname `bindAddress` resolves. For a validated Job the floor never
     applies, so "the phase's interval" elsewhere in this document is the
     bound exactly.

  The connections are concurrent so that the bound covers the probe as a
  whole. Made in turn, N connections that are each slow but succeed would
  need up to N bounds, and a refusal behind a hanging connection would wait
  for it, which item 1's "fails once any of its connections is refused"
  rules out. The
  phase is the one the probe starts in (`start_probe`, from
  `HealthTracker::is_ready`). An IPv6 address is bracketed, `([::1]:4100)`,
  as §9.3 joins an address and a port. The bound includes resolving a
  hostname `bindAddress`.

  The paths where the bound must hold, and their tests (the Linux ones
  hold a connection pending with a listener whose accept queue is full):

  | Path | Test |
  |------|------|
  | One port, before READY: a hanging connection fails at the interval, not before | `a_tcp_probe_is_abandoned_after_the_phases_interval` (Linux) |
  | The bound runs from the probe's start, not from each connection's | `tcp_probe_bound_runs_from_the_probe_s_start` (Linux) |
  | Several hanging ports: abandoned at one bound, the first pending port named | `tcp_probe_of_several_hanging_ports_is_abandoned_at_its_bound`, `a_tcp_probe_of_several_hanging_ports_is_abandoned_after_the_phases_interval` (Linux) |
  | After READY: the bound is `healthIntervalSeconds` | `a_tcp_health_probe_is_abandoned_after_the_health_interval` (Linux) |
  | A refusal behind a pending connection fails the probe at once | `tcp_probe_fails_at_once_on_a_refusal_behind_a_pending_connection` (Linux) |
  | A refusal alone fails the probe at once | `tcp_probe_fails_at_once_on_a_refused_connection` |
  | Several refusals in one poll name the first port in port order | `several_refusals_in_one_poll_name_the_first_port` |
  | The phase picks the interval, floored at 1 s (an interval of 0 in a Job read without validation) | `a_tcp_probe_is_bounded_by_its_phase_s_interval_and_at_least_one_second`; end to end, a hostname target with interval 0, `a_zero_interval_does_not_bound_a_tcp_probe_below_one_second` |
  | Each connection made is closed | `tcp_probe_closes_each_connection_it_makes` |
  | The pending connections are dropped when the probe is abandoned, and when it fails on a refusal | `an_abandoned_tcp_probe_drops_its_pending_connections`, `a_refused_tcp_probe_drops_its_other_pending_connections` (Linux) |
  | A connection that takes longer than 1 s within the bound succeeds | `a_slow_connection_within_the_bound_succeeds` (Linux) |
  | A probe in flight at `onRun`'s exit, and at the ready deadline | the table under invariant H |
  | A probe in flight when the end is decided | none: the decision's branch drops it (invariant E), and nothing waits on it |
- **`STDOUT`** — the probe is an `openjd_service_ready: <message>` line on
  `onRun`'s stdout (same `openjd_<kind>: <payload>` syntax as every message;
  `ActionFilter` parses it to `ActionMessage::ServiceReady`). The first
  makes the instance READY (`Ready { message: Some(text), .. }`). Afterwards,
  when the check gives `healthIntervalSeconds`, the line is a heartbeat: the
  runtime arms a deadline `healthIntervalSeconds` after the later of READY
  and the most recent `openjd_service_ready` line; a line before the
  deadline is a successful probe and re-arms it, and a deadline that passes
  without a line is a failed probe (`no openjd_service_ready line within
  Ns`) and arms the next; a line after a miss resets the count. (For
  `TCP_CONNECT` and `COMMAND` an interval is instead measured from the end
  of the previous probe.) Without `healthIntervalSeconds` the instance is not
  monitored after READY (`HealthPhase::Stopped`; its health is that `onRun`
  runs) and later lines have no effect — they are still echoed/logged like
  any directive. Under `TCP_CONNECT` and `COMMAND` the line is logged as
  ignored (`Ignoring openjd_service_ready from Service 'svc' onRun: its
  health check type is COMMAND`). `readinessIntervalSeconds` does not exist
  for this type.
- **`COMMAND`** — a probe is one `onHealthCheck` invocation, run by the check
  driver in the second slot, concurrently with `onRun`, on request from the
  `onRun` driver. One invocation is bounded by the action's own `timeout`,
  default `SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT` (30 s): on overrun the
  process is terminated and the probe fails (`onHealthCheck exceeded its
  timeout`); any exit status other than 0 (`onHealthCheck exit code: 1`) or
  a command that cannot be run (`onHealthCheck failed to run: …`) fails the
  probe; exit status 0 succeeds regardless of the output (rule 2), unless the
  timeout comes due during the drain after the exit, which fails the probe
  as a timeout (Template Schemas §5). No single
  failure is a Service failure. The ready deadline is the `onRun` driver's,
  not the check driver's.

  Per-invocation log lines (all tagged, see "Logging"): `Service 'svc'
  health check invocation N`, then `Health check invocation N: succeeded
  (exit code: 0)` / `failed (onHealthCheck exit code: 1)` / `failed
  (onHealthCheck exceeded its timeout)` / `failed (onHealthCheck failed to
  run: <error>)`, or `Canceling health check invocation N: its result will
  be discarded`.

READY is logged as `Service '<name>' is READY[: <message>]`; a ready timeout
as `Service '<name>' did not become READY within Ns (<TYPE> health check)`
(error level); an exit before READY as `Service '<name>' onRun exited before
becoming READY`.

On `TimedOut` the runtime does **not** cancel `onRun`: the restart decision of
How Jobs Are Run "Service failure and restart" step 2 ("the scheduler cancels
it and waits for it to exit") belongs to the scheduler, which calls
`cancel_run` then `wait_exit`. It does stop the check driver: a `COMMAND`
invocation in flight at the deadline is canceled, and no further invocation
starts. On `Unhealthy` the runtime *does* cancel `onRun` ("Service failure and
restart" step 2's cancel, performed by the runtime rather than the scheduler);
the scheduler only awaits the exit.

### Concurrency of onHealthCheck with onRun (Template Schemas §9.7.1), rule by rule

1. **Embedded files** — written once at `enter()`, never rewritten (see
   `enter()` step 2). A wrapping Environment's embedded files (`Env.File.*`
   in its hooks) are likewise allocated and written once per Service
   Session, on the first `onWrapService*` hook that runs, and only
   re-registered for later hooks (`ServiceSession::wrap_hook_files`); their
   `data` may reference the wrapping Environment's `Param.*`, `let`s,
   `Session.*`, and `WrappedService.*` (constant for the Session), but not
   `WrappedAction.*`, which differs per hook — a file is never rewritten
   while `onWrapServiceRun` may be reading it.
2. **Stdout** — every `ActionMessage` from the check is logged and ignored
   (`log_check_message_ignored`); the check's result is `exit_code == 0`,
   not `SubprocessResult::state`, so an `openjd_fail` line cannot turn an
   exit-0 invocation into a failed probe. The Service's `ActionStatus` is
   written by `onEnter`, `onRun`, `onExit` only.
3. **Log attribution** — see "Logging".
4. **At most one invocation at a time** — structural: the check driver is one
   sequential loop that runs one invocation per request, and the `onRun`
   driver requests the next only after receiving the previous result and
   waiting the phase's interval; it exists only between `launch()` and the
   `onRun` exit (so never while `onEnter` or `onExit` runs, which happen
   outside that window and in the main slot). Invocations continue for as
   long as `onRun` runs: every `readinessIntervalSeconds` before READY and
   every `healthIntervalSeconds` after, until UNHEALTHY stops them.
5. **A probe in progress when `onRun` exits** (and How Jobs Are Run "Service
   lifecycle" constraint 10) — a probe result is only honored while the
   `onRun` future is still pending (the probe arm is disabled once the exit is
   observed and the in-flight future dropped); on exit the `onRun` driver
   cancels `check_stop`, the check driver cancels the in-flight invocation
   through its own slot (`SessionCancelHandle::cancel(None, false)` — the
   action's own cancelation method, full declared grace) and discards the
   result (the dropped `oneshot` tells the requester so); the `onRun` driver
   awaits the check driver before publishing the exit. This holds whether the
   instance was READY or not: an exit after READY is an ordinary instance
   failure, never UNHEALTHY. `end()` cancels `onRun`, awaits that exit (and
   thus the check), then runs `onExit`.
6. **Wrap hooks** — `onWrapServiceHealthCheck` runs in the second slot
   while `onWrapServiceRun` runs in the main slot, exactly as the unwrapped
   pair does. Wrap scripts must tolerate this (RFC); nothing in the runtime
   serializes them.

The check SHOULD be read-only with respect to the working directory it shares
with `onRun` (Template Schemas §9.7 item 3). This is advice to template
authors; the runtime cannot enforce it.

### Exit

```rust
pub struct ServiceRunExit {
    pub state: ActionState,         // Success | Failed | Canceled | Timeout
    pub exit_code: Option<i32>,
    pub canceled: bool,             // requested by the caller through this runtime
    pub unhealthy: Option<ServiceUnhealthy>, // Some: the health check canceled onRun (UNHEALTHY)
    pub reported_failure: Option<String>,    // Some: onRun's openjd_fail line canceled it
    pub fail_message: Option<String>,
    pub stdout: String,             // when debug_collect_stdout
}
```

`canceled` is true when the cancel was requested through `cancel_run`,
`end`, or the cancel handle, or the runner reported `Canceled` other than
because the health check canceled it — i.e. the exit is *not* an instance
failure under "Service failure and restart". An UNHEALTHY exit has
`unhealthy: Some(..)` and `canceled: false` (it *is* an instance failure); a
reported failure (an `openjd_fail` line while `onRun` ran, on which the
runtime canceled it) has `reported_failure: Some(message)` and `canceled:
false` (likewise an instance failure); when the caller's own cancel races
either, `canceled` is also set and the exit is not a failure. A command that
cannot be started, or a format string that fails to resolve, is a `Failed`
exit with `exit_code: None` and the error as `fail_message` (instance
failure, not a `launch()` error). `fail_message` carries the `openjd_fail`
text whenever one was emitted — including one drained after an exit `onRun`
reached on its own, which is then an ordinary `Failed` exit, as for every
action in this crate.

Observation API: `wait_ready()` / `health()` / `health_watch()`,
`wait_exit()` / `run_exit()` / `exit_watch()`, `run_process_exit_watch()`
(`true` from the process's exit, before the exit is published; invariant H),
`action_status()` (the Service
action's `ActionStatus`, also delivered to the `SessionConfig` callback), and
`launch_count()`.

## `decide_end()` and `end_is_decided()`

`decide_end()` records the caller's decision to end the Service Session (invariant E, above)
and `end_is_decided()` reports it; canceling `ServiceSessionConfig::decide_end_on` does the same.
An instance whose readiness is still pending when the end is decided stays `Pending` until
`onRun` exits, so `wait_ready()` and `start()` return only then: a caller that decides the end
while awaiting them must watch its own decision too, as the CLI's `launch_until_ready` does by
selecting on the Service's stop token. Both take `&self`, so a caller can decide the end while the
Session is held elsewhere, and a second call has no effect. The decision is a
`CancellationToken` the Session holds and gives to each `onRun` driver; it is never reset, so a
`launch()` after it is refused and a relaunch needs a new Service Session. A `launch()` that is
waiting for the Session's daemons to be READY (RFC 0014) when the end is decided returns the
same refusal at once (a daemon already FAILED fails it first, with
`SessionError::EnvironmentDaemonFailed`), and the decision begins the exit of those daemons ([Daemons in a Service
Session](#daemons-in-a-service-session-rfc-0014)).

## `cancel_run(time_limit)`

Cancels the running `onRun` with the action's `cancelation` method —
`NOTIFY_THEN_TERMINATE` grace capped at `time_limit`, `Some(0)` terminates
immediately — through `Session::cancel_handle()`, and marks the pending exit
`canceled`. Returns `false` when no `onRun` is running (state ≠ `Running`).
`cancel_handle()` returns the same `SessionCancelHandle`, which also cancels a
running `onEnter`, `onExit`, or Environment action from another task.

## Wrap hooks (`WRAP_ACTIONS` + `SERVICE`)

`Session::service_wrap_hooks()` returns the innermost entered Environment
that defines any wrap hook (`Session::active_wrap_env_id`, RFC 0008's single
layer). Only the Environments the caller configured are entered, so a
wrapper no Service Session enters never appears here. When such an Environment is present, `ServiceSession::resolve_action(kind)`
substitutes the hook for the Service's action:

| Service action | Hook | Runs when |
|---|---|---|
| `onEnter` | `onWrapServiceEnter` | the Service defines `onEnter` |
| `onRun` | `onWrapServiceRun` | always (every Service defines `onRun`) |
| `onHealthCheck` | `onWrapServiceHealthCheck` | health check type is `COMMAND` (so the Service defines `onHealthCheck`) |
| `onExit` | `onWrapServiceExit` | the Service defines `onExit` and any Service action ran |

("Nothing to replace", Template Schemas §4.3 WRAP_ACTIONS constraint 5.) A
hook that is defined but whose Service action is not never runs; a Service
action whose hook the wrapping Environment does not define runs unwrapped (the
CLI's validation ensures, by Template Schemas §4.3 WRAP_ACTIONS constraint 6,
that a wrapper any Service Session enters defines all four). The log line
`Service 'svc' onRun: running onWrapServiceRun of wrapping Environment 'W' in
its place` records each substitution.

The hook's scope is built as for RFC 0008's hooks, through the shared
`seed_wrapped_action_symbols`: `Session::wrap_hook_base_symtab()` (an
empty symbol table with the Session's own symbols, `Session.*` and the
path-mapped `Param.*` of PATH and LIST[PATH] Job Parameters, with path
mapping materialized), the wrapping
Environment's `Env.File.*` (see rule 1 above), its frozen `resolved_symtab`,
its own `Env.Param.*` / `Env.RawParam.*` (`ENV_PARAMS`, built from the values
the Service Session entered it with, as for its `onWrapTaskRun` in a Task
Session), and its script `let` bindings, then `WrappedAction.Command` / `.Args` /
`.Environment` / `.Timeout` / `.Cancelation.Mode` /
`.Cancelation.NotifyPeriodInSeconds` — resolved against the **Service's**
own symbol table (`Param.*`, `Service.*`, `Service.File.*`, its `let`s) and
with the Service's document library, so a wrapper-defined name never leaks
into the wrapped command, while the wrapping Environment's `let`s, embedded
files, and the hook's own command/args/timeout/cancelation resolve with
*its* document's library (`WrapLibraries { inner, hook }`) — and
`WrappedService.Name` / `.PortNames` / `.Ports` / `.BindAddresses` /
`.Protocols` (`"TCP"` / `"UDP"` per port;
`openjd_model::job::service_symbols::add_wrapped_service_symbols`, parallel
lists in port declaration order). `WrappedAction.Environment` is the
session-defined environment the wrapped action would have run with: the
entered Environments' `variables` and `openjd_env` exports (RFC 0008), then
the Service's `variables`, then `onEnter`'s `openjd_env` / `openjd_unset_env`
changes (`ServiceSession::wrapped_env_vars`) — host-inherited variables
excluded. `WrappedAction.Cancelation.NotifyPeriodInSeconds` applies the
30-second default (§5.3.2 "30 otherwise"). The hook runs in the Service
action's process environment (`service_env_vars()`), with the Service
action's default timeout (none for `onEnter`/`onRun`, 30 s for the check,
300 s for `onExit`) unless it declares its own, and with its own
`cancelation`.

Stdout scanning is on the wrap script (§4.3 WRAP_ACTIONS constraint 6):
`openjd_env` from a wrapped `onEnter` and `openjd_service_ready` from a
wrapped `onRun` are honored when the wrapper forwards the wrapped process's
stdout; the wrapped check's exit status is the hook's exit status. Failure
mapping is the wrapped action's (§4.3 WRAP_ACTIONS constraint 6): a failed
`onWrapServiceEnter` is a start failure (`ServiceScriptFailed { action:
"onEnter" }`), an `onWrapServiceRun` exit is an instance exit, a failed
`onWrapServiceExit` is an `onExit` failure, and an `onWrapServiceHealthCheck`
invocation's status has the check's meaning. The wrapping Environment's own
`onEnter` / `onExit` are never wrapped, and inner Environments entered in the
Service Session (the scope's Environments after a wrapping one) are wrapped by
its `onWrapEnvEnter` / `onWrapEnvExit` exactly as in a Task Session — that is
`Session::enter_environment` / `exit_environment`'s existing behavior, which
`enter()` and `end()` call unchanged.

## Relaunch (constraint 5, "Service failure and restart" step 3)

`launch()` in `Exited` relaunches `onRun` in the same Session: same working
directory and endpoints, `onEnter` not re-run, its environment-variable changes
retained, embedded files already in place, a fresh health check (for
`COMMAND`, a fresh check driver and invocation count). Constraint
5 is enforced structurally: `launch()` in `Running` whose `onRun` has not yet exited is
`InvalidServiceState` (once the exit is published it is reclaimed and the relaunch
proceeds). Whether to relaunch here or open a new Session (new
ports) is the caller's decision.

### Invariant B: the relaunch backoff holds nothing but the relaunch

`openjd run` waits before every relaunch after the first (`relaunch_backoff`, [cli/run.md](../cli/run.md)
"Relaunch backoff"). **Invariant B:** the wait decides nothing and begins nothing, and it ends at
once when the Service's end is decided. It is one `select!` in `start_or_recover`, biased to the
stop token, with the timer second, so a stop that is due when the timer is also due wins. It runs
after the restart decision has found an attempt left and has counted it, so it never delays a
FAILED verdict, and a stop during it leaves the attempt used, as a hold does; every relaunch path
after it (the hold for a returned Step, a new
Service Session, `Outcome::Regate`, a same-Session relaunch) begins only once it has ended. The
failed instance is unchanged during it: its exit has been awaited (step 2) and its Session, if it
has one, stays open until the path after the wait ends it.

| Path | What holds | Test |
|------|------------|------|
| The wait runs out | the relaunch goes on as without a wait, after the `Waiting … before relaunching` line | `test_relaunches_back_off` |
| An interruption during the wait | the stop token, a child of the run's, ends the wait; `Outcome::Stopped`, and the caller ends the Session | `test_an_interruption_ends_the_relaunch_backoff` |
| `fail_run`, a scope completion or a stop during the wait | the same token (`Managed::decide_end`), so after `fail_run` no relaunch begins; the attempt stays used (`pending_relaunches` takes the instance's count where each `Outcome::Stopped` is read, `await_busy` and `end_session_of`) | the stop: the same branch as the previous row; the count: `test_a_stop_during_the_relaunch_backoff_leaves_the_attempt_used`, in which a dependency's new Service Session stops the Service during the wait before its last relaunch (`restart_dependents` after an interrupted `await_busy`), and its first failure after it starts again from idle finds every relaunch used |
| The stop and the timer due in one poll | `biased`: the stop wins | none: a test cannot make both due in one poll |
| The first relaunch, and the FAILED verdict | no wait (`relaunch_backoff(1)` is zero; the FAILED check comes first) | `test_relaunches_back_off` (relaunch 1 has no `Waiting` line), `relaunch_backoff_doubles_up_to_its_cap` |
| A `maxRestarts` near `2^63` | the wait is capped at 30 s and its arithmetic saturates | `relaunch_backoff_doubles_up_to_its_cap` |

## `end()` — constraint 7

Allowed in every state but `Ended`. Banner `Ending Service: <name>`. It first
decides the end (`decide_end`, invariant E), so nothing observed while `onRun` is
canceled is a verdict. Every step runs regardless of earlier failures and the
first error is returned once teardown is complete:

1. If `Running`: `cancel_run(None)` (the action's own method, full declared
   grace), then await the exit — which includes the cancelation of any
   `onHealthCheck` invocation in flight (rule 5: canceled before `onExit`).
2. If any action of the Service has run (`onEnter` ran, or `onRun` was ever
   launched) and `onExit` is defined: run it (or `onWrapServiceExit`) in the
   foreground with the 300 s default timeout (banner `Service onExit:
   <name>`). A non-`Success` result
   is `SessionError::ServiceScriptFailed { action: "onExit", .. }` —
   reported, but per RFC 0009 it does not change the outcome of the scope.
   `onExit` does not run after an Environment `onEnter` start failure, since
   no Service action ran.
3. Exit the entered Environments in reverse order
   (`Session::exit_environment(id, None, false, None)`).
4. `Session::cleanup()` — the working directory is deleted and the cross-user
   helper is shut down. With `retain_working_dir`, it removes nothing and sends
   the helper nothing, as for a Task Session (session.md § Explicit cleanup via
   `cleanup()`).

State becomes `Ended`. Dropping a `ServiceSession` without `end()` logs a
warning, cancels the check driver's stop token, aborts the `onRun` driver
task (which detaches but does not stop the `onRun` process beyond what the
`Session`'s `Drop` does), and relies on `Session`'s `Drop` for the working
directory. With `retain_working_dir`, the working directory, the embedded
files directory and their contents stay on disk on both paths, `end()` and a
drop without it, because `Session::with_config` keeps them (session.md
§ retain_working_dir).

`start()` is `enter()` → `launch()` → `wait_ready()`, returning the readiness
decision.

## Logging and attribution (rule 3)

Service Sessions use the same `session_log!` records (session id,
`LogContent`, timestamp) and the same per-action banners as Task Sessions.
`onEnter`, `onRun`, and `onExit` run one at a time in the main slot, so their
banners delimit their output as in any Session, and `onRun`'s lines stay
**untagged** — it is the Service's main stream and the only one present once
the instance is READY.

`onHealthCheck` interleaves with `onRun`, so every record about it is
attributed to it in both forms RFC 0009 describes:

- **structured**: the record carries the key-value field `openjd_action =
  "<action name>"` next to `session_id` / `openjd_log_content` /
  `openjd_timestamp_usec`;
- **plain text**: the message is prefixed with `[<action name>] `, e.g.
  `[onHealthCheck] connection refused`.

Both come from the `session_tagged_log!` macro (`logging.rs`), the tagged
sibling of `session_log!`, given a `LogTag` whose `action` is the action's
name. The tag is carried by `ScriptRunnerBase::action_tag`
→ `ActionFilter::action_tag`, and `run_subprocess` / `run_via_helper` use it
for every record they emit about the action: `Running command …`, `Command
started as pid: …`, `Output:`, each `COMMAND_OUTPUT` line, cancel/timeout
notices, `Process exit code: …`. The runner's `Phase: Running action`
subsection banner is replaced by one tagged line for a tagged action (banners
would interleave). The check driver's own lines (invocation start/outcome,
ignored messages, cancelation) are tagged the same way. The tag is the name
of the action that actually ran: `onHealthCheck`, or
`onWrapServiceHealthCheck` when wrapped (§9.7.1 rule 3 applies to the wrap
script's output too). The tag is added by the runtime; the Service's
processes do not prefix their own output. Redaction applies to the line
before the prefix is added.

Not implemented (RFC MAY): collapsing the output of invocations that
succeed. Lines are logged as they stream, before the exit status is known;
buffering them per invocation would be a separate change.

**Session tag (merged logs).** The above assumes one log stream per Session.
A single-host runner that merges every Session's log into one — `openjd run`
— sets `SessionConfig::log_tag` (the CLI: `Service <name>`, with `(from
<document>)` for an external Service), and then every record of the Service
Session logged with `session_tagged_log!` carries it ahead of any action tag:
`[Service Files] line` for
`onRun`, `onEnter`, `onExit` and the entered Environments' actions, `[Service
Files] [onHealthCheck] line` for the check (the action tag's rule-3
meaning is unchanged), the Service runtime's own records (the health-check
description, the ignored-message notices, `Service 'Files' is READY`, the
UNHEALTHY, readiness-timeout and exited-before-READY verdicts, `Canceling
Service 'Files' onRun…`, `Service 'Files' onRun exited: …` and its driver
failures), and the Session's section banners — `Starting Service:
…`, `Entering Environment: …`, `Service onEnter: …`, `Service onRun: … (launch
N)`, `Ending Service: …`, `Service onExit: …`, `Exiting Environment: …` —
collapse to one tagged `BANNER` line each (`Session::log_banner`). Records logged
with `session_log!` or a plain `log::warn!`, such as the underlying `Session`'s
initialization and embedded-file records and the drop warnings, are untagged, as
for a Task Session (`specs/sessions/logging.md` "LogTag and session_tagged_log!"
gives more). The check
driver passes the Session's tag into its `LogTag` alongside the action name.
See `specs/sessions/logging.md` "LogTag and session_tagged_log!". Without a
tag nothing changes.

## Daemons in a Service Session (RFC 0014)

A Service Session that enters an Environment with a daemon runs it, through its `Session`,
by the rules of [daemons.md](daemons.md) (Template Schemas §4.6 item 11):

- `enter()` waits for the daemons of the Environments it entered to be READY before the
  Service's `onEnter`, and `launch()` waits before every launch of `onRun`, first or
  relaunch (`Session::wait_for_daemons_ready`). A daemon that is FAILED first fails the call
  with `SessionError::EnvironmentDaemonFailed`: before `onRun` has been launched in the
  Service Session, a start failure; on a relaunch after a failed instance, the caller's to
  classify (`openjd run` counts it as no further failure, and begins a new Service Session).
  The Service's `onEnter` is an action a FAILED daemon cancels, and one that ends `Success` once
  a daemon of the Session reads as FAILED fails too ([daemons.md](daemons.md#readers)).
- After `onRun` is launched, the driver watches the Session's first daemon failure
  (`RunDriverInputs::daemon_failure`), polled after the run and inside
  `tokio::task::unconstrained`, as the timers are, so an `onRun` that floods its output does
  not hide it. When a daemon becomes FAILED it publishes
  `ServiceHealth::DaemonFailed`, stops probing, and cancels `onRun` with its cancelation
  method, as on UNHEALTHY; the exit is not a caller's cancel (`canceled: false`). A daemon
  relaunched in place does not touch `onRun` or its health check.
- The end decision (`decide_end()`, which `end()` makes before it cancels `onRun`, or a cancel
  of `decide_end_on`) begins the exit of every daemon (`Session::begin_daemon_exit_on`: each
  daemon's start of the exit is a child of the decision), so nothing a daemon does that the
  runtime learns of from then on is a failure (an exit taken first with that start still is;
  [daemons.md](daemons.md#exit-timing)), and the driver's daemon-failure branch is off, as its
  other branches are (invariant E). The Session's `exit_environment` stops each daemon before
  its Environment's `onExit`.
- `with_host_ports` gives the Session the host's port record, as for a Task Session.

## Not covered by this runtime (by design)

- Port allocation, `bindAddress`/`connectAddress` selection, and the restart
  policy are inputs/decisions of the caller.
- Validation of the Environment stack given to the Service Session — the
  single-layer rule (checked by `Session::enter_environment` as in any
  Session), and that a wrapping Environment any Service Session enters defines
  `onWrapEnvEnter`, `onWrapEnvExit` and all four `onWrapService*` hooks (Template
  Schemas §4.3 WRAP_ACTIONS constraint 6) — is the model's (template validation
  and job creation) and the caller's, as is choosing which Environments to
  configure.
- Collapsing successful `onHealthCheck` output (RFC MAY) — see "Logging".
- Host loss ("Service failure and restart" step 6) is a scheduler concern; nothing here
  waits on a lost host because nothing here runs there.
