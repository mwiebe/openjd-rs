# Environment daemons (RFC 0014)

## Overview

An Environment whose script defines `onDaemonRun` runs a **daemon** in each Session that
enters it: a long-lived process beside the Session's Tasks (RFC 0014, the `ENV_DAEMON`
extension). A `Session` runs the daemons of the Environments it enters, whether it is a Task
Session or the Session inside a `ServiceSession`.

Normative references: wiki *Template Schemas* §4.6 "Environment daemons" (items 1 to 11 and
the constraints), §4.6.1 `<EnvironmentDaemonPort>`, §4.6.2 `<EnvironmentDaemonRestartPolicy>`,
§4.6.3 "Wrapped daemons", §4 scope item 10 (`Env.Port.<name>`), and *How Jobs Are Run*
"Daemons". Template validation and job creation of the extension are in openjd-model
([validation.md](../model/validation.md#pass-13-env_daemon-rfc-0014)).

The code is in two places:

- `src/daemon.rs`: the **supervisor** of one daemon, a tokio task of its own
  (`spawn_supervisor`), which launches the daemon's instances with the onRun driver of
  `src/supervised.rs` (the one a Service's `onRun` uses), applies the health check, relaunches
  an instance that failed while restarts remain, and publishes the daemon's state
  (`Supervision`). `DaemonState` is the public form.
- `src/session.rs`: everything that needs the `Session` itself: allocating the daemon's
  ports, resolving its actions, starting its supervisor, the wait for the daemons to be READY,
  the re-entry of an Environment whose daemon failed before it was READY, and stopping a daemon
  before its Environment's `onExit`.

`src/host_ports.rs` holds `HostPorts`, the record of the port numbers in use on the host.

## Entering an Environment with a daemon

`enter_environment` (and its variants) with an Environment that defines `onDaemonRun`:

1. **Waits for the daemons already supervised** to be READY (item 2), as every entry does;
   see [The wait](#the-wait).
2. **Allocates the ports** (item 1, §4.6.1), once the Environment is on the stack and before
   any of its format strings resolves. Each `ports` entry gets a number on `127.0.0.1` from the
   Session's `HostPorts` (`HostPorts::allocate_loopback`): a socket of the port's protocol is
   bound to port 0, and the number is taken if the record does not hold it (up to 64 tries).
   The numbers are bound as `Env.Port.<name>` (an `int`) in the Environment's own scope, the
   layer that also holds its `Env.Param.*`: its `variables`, `let`, embedded files, `onEnter`,
   `onExit`, its daemon's actions and, for a wrapping Environment with a daemon of its own, its
   wrap hooks (`stored_own_scope_symbols`). For an Environment that did not come from job
   creation, an empty `ports` list, more than 10 ports, or a name declared twice (§4.6
   constraint 3) fails the action
   before anything is bound, and a port name that is not an identifier is refused rather than
   set, since a dotted name collides in the symbol table. An allocation failure fails the
   action.
3. Sets the variables and runs `onEnter` as for any Environment. `onEnter` is marked as an
   action that a FAILED daemon cancels (see [Failure](#failure)).
4. **Resolves the daemon** (`start_daemon`, into a `DaemonSpec`), with the table the variables
   resolved in, which has no `Env.Port.*` (§4 scope item 10):
   - the health check's numbers and `restartPolicy.maxRestarts`, each a format string resolved
     as an action `timeout` is (`runner::resolve_numeric_field`, whole-field `int?`, `null`
     meaning not given), with the §9.4 defaults. A value out of range (below 1, or below 0
     for `maxRestarts`, or above `i64::MAX`, as at job creation) fails the action;
   - a `TCP_CONNECT` check's targets: each named TCP port, or every TCP port when none is
     named, on `127.0.0.1` with its allocated number. A named port that is not a TCP port of
     the Environment, or no TCP port at all (the probe would succeed without connecting), fails
     the action;
   - the actions. Unwrapped, `onDaemonRun` and `onDaemonHealthCheck` run in the Environment's
     own scope, with its `let` evaluated and its embedded files written once
     (`build_wrapped_inner_scope`), shared by every instance (item 8, rule 1). When a
     wrapping Environment was entered before this one (`wrap_env_id_excluding`), they run as
     its `onWrapDaemonRun` and `onWrapDaemonHealthCheck` (item 10), each with a hook scope
     built as for `onWrapEnvEnter`: `WrappedAction.*` from the inner action in the daemon's
     own scope, `WrappedEnv.Name` the daemon's Environment, and `WrappedAction.Environment`
     the variables of the Environments entered so far, which are those up to and including
     the daemon's (§4.3.1). A wrapper without the hooks fails the action (§4.6.3; job creation
     rejects such a Job first). The wrapping Environment's own daemon is not wrapped;
   - the process environment (`evaluate_env_vars` now): the variables of the Environments
     entered before and of this one, with `onEnter`'s `openjd_env` changes, and none of a
     later Environment (item 1).

   A resolution failure fails the action (`fail_action_setup`), and no daemon is supervised.
5. **Starts the supervisor**, which launches the first instance as soon as every daemon of an
   Environment entered before this one is READY. The call returns; the daemon is supervised
   until the Session begins to exit the Environment.

## The supervisor

One `supervise` task per daemon. Its loop:

1. Wait until no earlier daemon holds the Session back (`wait_for_earlier`, item 2: a launch
   or relaunch stays pending until every earlier daemon is READY). The wait reads every
   earlier state at once; an earlier daemon that is FAILED, or the start of the exit, drops
   the pending launch, and the daemon reads `Stopping`.
2. Launch an instance (`run_instance`): a runner from the Session's `DetachedRunnerFactory`,
   with its own cancel slot and, in a cross-user Session, its own helper process, so the
   instance runs concurrently with the Session's actions. The health check's
   `onDaemonHealthCheck` gets another such runner. Both runners tag every line with
   `<Environment> <action>`, such as `[AssetCache onDaemonRun]` (item 8), write no
   `cancel_info.json` on a `NOTIFY_THEN_TERMINATE` cancel
   (`ScriptRunnerBase::write_cancel_info`, item 8), collect no stdout whatever
   `debug_collect_stdout` says, honor `openjd_redacted_env` by the Environment's own document
   profile, and record their process id in a slot of the daemon's handle
   (`SubprocessConfig::pid_slot`; see [Exit](#exit)). They run as daemon processes
   (`SubprocessConfig::daemon_process`,
   [subprocess.md](subprocess.md#daemon-processes-daemon_process)): their exit is watched on
   its own, not inferred from the end of their output, so a daemon may redirect its output
   (`exec > daemon.log`) and go on running, and one that exits while a child holds its output
   open has exited (item 2: the child's later ready line does not make it READY); when one
   exits, the rest of its process group is killed. The run returns at the exit, so the driver
   and the supervisor see the exit when it happens, whatever a child does with the output: what
   was written by the time the exit is seen (the bytes in the reader's buffer and the pipe, at
   most 65536 lines, ending at a newline) is read as output from before the exit, and what
   a child writes later goes
   to a drain task (`SubprocessConfig::after_exit_drain`) that, for at most 1 s, logs and
   redacts each line and honors nothing but `openjd_redacted_env`. The onRun driver
   (`supervised::drive_run`) is given:
   - the subject `Environment '<name>' daemon` for its log lines;
   - `honor_status_messages: false`: `openjd_progress` and `openjd_status` are logged and
     ignored, as are `openjd_env`, `openjd_unset_env` and `openjd_redacted_env`, whose value is
     appended at once (`redaction_sink`) to the Session's live list of values to redact
     (`LiveRedactions`, a `RedactionLog` that keeps each value once). Every action of the
     Session, the running Task, an `onExit` and the other daemons included, reads that list
     as it filters each line of output (`ActionFilter::set_live_redactions`), so the value is
     redacted from the next line any action prints (item 7), and `Session::redact` reads it
     too. Every action's filter puts the value of an `openjd_redacted_env` it filters (a
     Task's or an `onEnter`'s) on the same list as it filters the line, before the message
     reaches the Session, so it is redacted from a running daemon's next line as well. The values
     `onDaemonHealthCheck` prints are added the same way when each invocation ends;
   - `probe_stop`, fired when the exit begins (below);
   - no callback: the daemon reports no action status.
3. Observe the instance: READY publishes `Ready`. A readiness timeout (TimedOut) cancels the
   instance. UNHEALTHY and `openjd_fail` are canceled by the driver. Each of these publishes
   `Unready` at once, and so does an exit, so the gate holds again (item 4). At the exit,
   which is the run's return, the driver stops probing (an `onDaemonHealthCheck` invocation
   in flight is told to cancel, item 8) and returns without waiting for the check to end
   (`RunDriverInputs::defer_check_join`), so nothing observed after the exit makes the daemon
   READY or keeps it READY (item 2), and whether it was READY before it exited decides between
   a relaunch and a re-entry.
   The daemon's run is polled last in the driver's and the supervisor's loops, so an
   output that floods cannot starve the other branches; and since an exit and another
   event can then be ready at one poll, each decision that holds only while the process
   runs asks the kernel first (`subprocess::recorded_process_has_exited`, POSIX `waitid`
   with `WNOWAIT`, on the pid in the instance's `pid_slot`): a READY from a probe, a
   readiness timeout and a missed heartbeat are not taken once the process has exited,
   and an exit that begins after the process exited (`exiting` or `stop`) leaves the
   instance's end a failure (item 3). The check answers only for a process this Session
   started directly: a cross-user daemon runs under the helper, records no pid, and keeps
   the order it sees.
4. At the instance's exit, unless the exit had begun, it has failed (item 3). With no
   restarts left (`maxRestarts`, counted per entry of the Environment, re-entries included),
   the daemon is `Failed` (`declare_failed`, the one place this is done): the supervisor
   records the first failure of the Session (`daemon_failed`), publishes `Failed`, and
   cancels the action registered in the Session's main cancel slot if that action is one a
   FAILED daemon cancels (`SessionCancelHandle::cancel_for_daemon_failure`, item 5).
   These decisions wait for nothing. Afterwards, and only to order what follows, the
   supervisor waits for the old instance's health check to end its cancel (`finish_check`,
   with its own cancelation method), before it ends in every case, so `exit_environment` and
   the Environment's `onExit` follow it (item 6), and before a relaunch or re-entry, so two
   instances' checks never run at once (item 8). Otherwise a restart is used, once that
   check and the old instance's drain task have ended (the drain at most 1 s; the start of
   the exit or the Session's cancel ends the wait for it, and the supervisor then ends), so
   two instances' lines never interleave under one tag, and:
   - when the instance exited before it was READY, it has not been READY since the Session
     entered the Environment, and the Environment declares ports, the supervisor publishes
     `Reenter` and ends: the Session enters the Environment again (item 4's re-entry);
   - otherwise it relaunches in place, with the same actions, scope, ports and process
     environment, after a pause of 250 ms (item 4 lets a runtime wait a short time; the pause
     bounds how fast a daemon that exits at once is relaunched) and after the earlier daemons
     are READY (step 1).

Every published change bumps the Session's `daemon_changes` counter, which the Session waits
on.

## The wait

`Session::wait_for_daemons` holds back what item 2 lists. `enter_environment`, `run_task`,
and in a Service Session the Service's `onEnter` and every `launch` of its `onRun`
(`wait_for_daemons_ready`), call it first. Each pass reads every daemon's state once, so a
change between two readings cannot be missed, and then:

- a `Failed` daemon fails the Session: the failure is kept (`daemon_failure`), the Session is
  made ending-only, and the call returns `SessionError::EnvironmentDaemonFailed`;
- a `Reenter` daemon is re-entered (`reenter_daemon_environment`): the Session exits the
  Environment (its `onExit`, then the numbers are released), enters it again under the same
  identifier with its stored parameters, profile and `os_env_vars` (new numbers, variables,
  `let` and embedded files, `onEnter`), and starts a new supervisor with the restarts used so
  far. The Environment is always the innermost one, since nothing is entered after a daemon
  that has not been READY; should it not be, the daemon is recorded as FAILED instead. A
  failure of the re-entry's `onExit` or `onEnter` is returned, as from those calls;
- an `Unready` daemon is waited for. The wait registers a token in the Session's cancel slot,
  so a cancel through `cancel_action` or a `SessionCancelHandle`, or of the Session-wide
  token, ends it: `run_task` then returns a `Canceled` result (`Failed` when the cancel marked
  it so) without running the Task, and an entry fails before it starts;
- otherwise (every daemon READY, or its exit begun) the wait is over.

A daemon whose exit has begun reads as `Stopping` from that moment
(`DaemonHandle::supervision`), whatever its supervisor has published, unless it had already
FAILED.

## Failure

A FAILED daemon (item 5) fails the Session:

- The action running in the Session's main slot is canceled and fails if it is a Task or an
  `onEnter` (or the hook that wraps it), or a Service's `onEnter`: they are registered with
  `cancel_on_daemon_failure`, which also cancels the action at once when a daemon became FAILED
  between the wait and the registration. An `onExit` runs to completion. The Task's
  `fail_message` names the daemon (`note_daemon_failure_on_action`).
- `state()` reports `ReadyEnding` from then on, even once the daemon's Environment is exited.
  `enter_environment` and `run_task` return `SessionError::EnvironmentDaemonFailed`, and
  `clear_ending_only` refuses with it. Only `exit_environment` and `cleanup` remain.
- In a Service Session (item 11), a daemon that fails before the Service's `onRun` is launched
  fails `ServiceSession::enter` or `launch`; after it, the onRun driver, which watches the
  Session's first failure (`RunDriverInputs::daemon_failure`), publishes
  `ServiceHealth::DaemonFailed` and cancels `onRun` as on UNHEALTHY, and the exit is not a
  caller's cancel. `openjd run` relaunches the Service in a new Service Session
  ([../cli/run.md](../cli/run.md)).

## Exit

`exit_environment` cancels the Environment's daemon, if it has one, and waits for its
supervisor to end (`stop_daemon`: the instance is canceled with its cancelation method, the
health check's invocation in flight is canceled), before its `onExit`. The numbers are
released once the `onExit` has run (`release_daemon_ports`). The wait is registered in the
Session's cancel slot, so a cancel through `cancel_action` or a `SessionCancelHandle` while
it runs reaches the daemon: one with a time limit kills the daemon's process trees
(`DaemonKiller::kill_now`) when the limit ends, at once for an urgent cancel
(`Some(Duration::ZERO)`), as a cancel's limit ends any action's notify period. The cancel
applies to the stop only; the `onExit` that follows is a new action. If the
`exit_environment` future is dropped while it waits, the daemon's handle, already taken
from the Session, kills the process trees when it is dropped.

The **exit begins** (item 6) for one Environment's daemon when:

- the Session exits that Environment;
- `exit_environment` is called with `keep_session_running` false, for every daemon;
- the caller calls `Session::begin_environment_exit(identifier)`, for that Environment and
  every one entered after it, as `openjd run` does before it exits a run of Environments;
- `ServiceSession::end` begins, for every daemon of the Service Session
  (`begin_exit_of_every_daemon`), before the Service's own actions are canceled.

From then on the daemon is not supervised: its pending relaunch is dropped, probing stops
(`probe_stop`), nothing it does is a failure, and one that is not READY is canceled at once.
A READY one runs on until its Environment is exited. A cancel of the Session-wide token
(`SessionConfig::cancel_token`) also begins the exit, but cancels every daemon at once,
READY or not, with its cancelation method: the daemons' action tokens are children of it,
as every action's are, so it cancels the Session's actions as a whole, an `onExit`
included, rather than one exit at a time. A Session that exits only Environments
entered after a daemon's, without one of these, keeps it supervised.

`cleanup` kills the process trees of the daemons of Environments that were not exited, and
of their health checks' invocations, at once and without their cancelation method
(`DaemonHandle::kill_now`, from the process ids recorded in `pid_slot`), and then releases
their numbers; dropping the Session without `cleanup` does the same. The kill marks each
slot killed (`PidState::Killed`), so an instance spawned while the kill ran, by a launch
that had passed its check of the exit, is killed as soon as its process id is recorded.
A run's future dropped before its process was waited for, for example when the runtime
shuts down, kills the tree too (`PidGuard`). The kill reaches the process group, so a child
that left it (`setsid`) is not killed.

In a cross-user Session each instance runs through a helper process of its own, and no
process id is recorded, so `kill_now` only cancels the instance: the kill is left to the
instance's cancelation, and to the helper's own drop, which kills the `sudo` child. Whether
that reaches the daemon's process tree when the runtime is gone is not verified (no
cross-user test user on the development host). The helper path does not read
`daemon_process` either: the helper waits for its child after the end of its output without
reading commands, so a cross-user daemon that redirects its output may not be cancelable
(also unverified).

## Ports and `HostPorts`

`HostPorts` is a shared record of `(protocol, number)` pairs in use on the host. A Session
uses a record of its own unless given one with `Session::with_host_ports` (or
`ServiceSession::with_host_ports`). A caller that allocates numbers outside the Sessions, as
`openjd run` allocates Service ports, records each with `HostPorts::reserve` and gives every
Session the same record, so a daemon is never given a number a Service holds or released
(§4.6.1, the reuse rule of lifecycle constraint 7). A daemon's number is recorded from its
allocation until its Environment's `onExit` has run.

## Tests

`tests/integration/test_daemons.rs` (POSIX: the actions are `sh` scripts) covers:

1. the gate for a `STDOUT` daemon, its closing while a READY daemon fails and relaunches, and
   two daemons' order;
2. port allocation and `TCP_CONNECT`, 10 ports and a check that names all 10, and the
   refusals of an Environment that did not come from job creation (empty, too many or
   duplicate ports, a name that is not an identifier, a check with no TCP port, a check that
   gives no, more than 10 or a repeated port name, COMMAND without `onDaemonHealthCheck`, a
   wrapper without the daemon hooks, numbers out of range through both arms of their
   resolution);
3. relaunch in place, its pacing, re-entry, restarts counted across re-entries, and a later
   daemon's relaunch dropped when an earlier daemon is FAILED;
4. the FAILED daemon that cancels the Task, or an `onEnter` (naming the daemon), and fails the
   Session; a readiness timeout failing the next entry;
5. the exit: not waiting for a daemon that is not READY, `begin_environment_exit` canceling
   only an unready daemon, probing stopped, an ending exit ending every daemon's supervision, a
   cancel ending the wait, cancels with time limits (urgent or not, first or later) reaching a
   daemon that the exit is stopping, no health check while the exit stops a daemon, a dropped
   `exit_environment` future (and no stale cancel after it), no `cancel_info.json` for the
   daemon or its health check, and a notify period longer than the output's drain;
6. processes: `cleanup` and a dropped Session killing the daemon and a running health check
   without the runtime (and releasing the ports), a background child killed when the daemon
   exits, a daemon that exits while a child holds its output, and a daemon or health check
   that redirects its output;
7. the exit seen at the moment it happens, while a child that left the process group holds the
   output: a probe that succeeds after the exit makes nothing READY, the gate holds from the
   exit (with the output closed or held), a daemon READY only after its exit is re-entered
   (also for a TCP_CONNECT probe due after the exit), a health check in flight is canceled at
   the exit, a readiness timeout that passes after the exit is not the failure, a daemon with
   no restarts left is FAILED at its exit (the running Task canceled), an exit that begins
   during the drain keeps the failure, an exit after the exit began is no failure, an
   `openjd_fail` line just before the exit is the reason (also when the line and the exit are
   ready together), exiting the Environment of a daemon that has exited waits no notify period,
   a relaunch follows the old output's bounded drain, a second `openjd_fail` while shutting
   down is not the reason, a line drained after the exit is redacted and tagged, and a health
   check slow to cancel neither keeps the exited daemon READY nor lets a Task start, while
   `onExit` still follows it, a flood at the exit neither holds the return nor delays the
   failure, a flooding daemon does not starve a Task, nor a flooding Task the daemon, a daemon
   that floods once READY becomes READY, one that floods and is never READY times out, and an
   `openjd_fail` after thousands of lines before the exit is the reason;
8. redaction both ways while the daemon runs: a daemon's or health check's value from a
   running Task, an `onExit` and `Session::redact`, a value read after the daemon's exit,
   and a Task's value from the daemon's output; a ready line read after the exit, not
   honored; a wrapper's `onWrapDaemonRun`;
9. the cancel of any action through `run_subprocess`'s read loop, which the daemon work
   changed: a notify period longer than the drain for a Task with its output open or
   closed, a canceled Task that exits while a descendant holds its output, and a cancel's
   time limit, first or later (urgent), a later longer one not extending it.

`tests/integration/test_daemon_ordering.rs` (POSIX) covers the order in which the runtime takes
a daemon's exit and another event when it falls behind, through the `Session` API only: a
current-thread runtime is blocked from 0.7 s to 1.4 s after the daemon's start. A runtime event
(the readiness deadline, a `COMMAND` probe's success, the heartbeat deadline, the end of a later
Environment's `onEnter`, which releases its daemon's launch, and a Task's end) comes due at 1.0 s
while the daemon exits at 1.1 s, 0.9 s or 1.0 s. A ready line or `openjd_fail` line is written
before the exit, or by a child after the runtime has seen the exit. A call
(`begin_environment_exit`, `exit_environment`, the Session-wide cancel, the gate before a Task)
is made once the runtime runs again, after an exit it has not yet acted on. The file also covers
pairs of the daemon's own events at one poll, a cancel while the gate waits to re-enter an
Environment, a Task that ends after its daemon exited, a probe result and a heartbeat deadline
ready with the exit after a longer block, and floods on both runtimes. The flood tests of
`test_daemons.rs` run on both runtimes too, and `openjd run`'s `env_daemon` CLI tests cover a
daemon that fails while its Task, or its Service's `onRun`, floods its output. The tests that the
runtime does not yet pass are `#[ignore]`d with the case that fails.

`src/daemon.rs`, `src/host_ports.rs`, `src/subprocess.rs` (`pid_guard`, the capped line read,
at the production cap and against the helper's framer) and `src/action_filter.rs` have unit
tests for the failure reasons, the states, the allocation, the pid slot, the line cap and the
live redaction list. The `ENV_DAEMON/jobs` conformance fixtures of openjd-specifications run
the README's job-run list through `openjd run` on every platform.
