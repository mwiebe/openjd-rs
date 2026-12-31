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

- `src/daemon.rs`: the **owner** of one daemon, a tokio task of its own
  (`spawn_supervisor`, `DaemonOwner`), which launches the daemon's instances, each through a
  reader task of its own, applies the health check with the pieces a Service's `onRun`
  driver uses (`HealthTracker`, `start_probe`, `drive_health_check` in
  `src/service_session.rs`), relaunches an instance that failed while restarts remain, and
  publishes the daemon's state (`DaemonSnapshot`). Every decision is made by one state
  machine, `Core`, and every reader reads the state through `effective`.
  `Supervision` is the state's internal form and `DaemonState` its public form.
- `src/session.rs`: everything that needs the `Session` itself: allocating the daemon's
  ports, resolving its actions, starting its owner, the wait for the daemons to be READY,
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
     the action. The probe is a Service's (`service_session::start_probe`, through the owner's
     `owner_probe`), so it has the same time bound: its connections are made at once, and the
     probe as a whole is abandoned when they have not all succeeded within the daemon's own
     `readinessIntervalSeconds` of its start before READY, or `healthIntervalSeconds` after
     (Template Schemas §9.4 item 1; `tcp_probe_bound`). There is no bound per connection
     (`specs/sessions/service-session.md` "Health"). The phase is the one the probe starts in:
     `DaemonOwner::start_probe` passes `probe_ready`, which is true when the owner's health phase
     is READY, whatever the count of failed probes below `failureThreshold` (unit test
     `daemon::tests::owner::each_probe_start_gets_the_phase_from_the_owner_s_state`). `tcp_probe_bound`'s 1 s floor never
     applies to a daemon, whose intervals are at least 1 s (a smaller value fails the action,
     above);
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
5. **Starts the owner**, which launches the first instance as soon as every daemon of an
   Environment entered before this one is READY. The call returns; the daemon is supervised
   until the Session begins to exit the Environment.

## The owner

One `DaemonOwner` task per daemon, and per entry of its Environment. While the runtime runs,
it is the only party that cancels the daemon's instance (apart from `cleanup` and `Drop`,
below) and the only one that decides on its exit.

### Each instance

An instance is launched from `Pending` once no earlier daemon holds the Session back (item 2:
a launch or relaunch stays pending until every earlier daemon is READY; an earlier daemon that
is FAILED, or a control request, drops it). Before the step that launches it, the owner makes
the instance's runner from the Session's `DetachedRunnerFactory`, with its own cancel slot
and, in a cross-user Session, its own helper process, and the `onDaemonHealthCheck` runner of
a `COMMAND` check the same way. Both runners tag every line with `<Environment> <action>`,
such as `[AssetCache onDaemonRun]` (item 8), write no `cancel_info.json` on a
`NOTIFY_THEN_TERMINATE` cancel (`ScriptRunnerBase::write_cancel_info`, item 8), collect no
stdout whatever `debug_collect_stdout` says, honor `openjd_redacted_env` by the Environment's
own document profile, and record their process id in a new slot for each instance
(`DaemonSlots`, `SubprocessConfig::pid_slot`). The instance's cancel token and its check's are
not children of the Session-wide token: the owner watches that token and cancels the instance
itself. `onDaemonRun` runs without its own `timeout`; the owner resolves it and enforces it
as a timer, so its cancel goes through the owner too.

The instance's **reader** task runs `onDaemonRun` as a daemon process
(`SubprocessConfig::daemon_process`, [subprocess.md](subprocess.md#daemon-processes-daemon_process)):
its exit is watched on its own, not inferred from the end of its output, so a daemon may
redirect its output (`exec > daemon.log`) and go on running, and one that exits while a child
holds its output open has exited; when one exits, the rest of its process group (on Windows,
its process tree) is killed first (Template Schemas §4.6 item 4 case 5). The run returns at the
exit: what the pipe gives at once is then read as the instance's own output (case 2;
`read_at_exit`: the reader's buffer and at least the first 65,536 bytes of the pipe's, no
more once `onDaemonRun`'s timeout has come due during the read (rule 2 below), lines ending
only at a newline, see [subprocess.md](subprocess.md#daemon-processes-daemon_process)),
and what a child writes later goes to a drain task
(`SubprocessConfig::after_exit_drain`) that, for at most 1 s, logs and redacts each line and
honors nothing but `openjd_redacted_env`. The reader sends its owner, on one ordered channel,
`Spawned` after the run's first poll (which spawns the process before it reads anything),
each `openjd_*` message as soon as the poll that read it returns, and the run's end; then it
shuts its cross-user helper down. It decides nothing, and a flood of output spends its own
cooperative budget, not the owner's. The channel holds at most 1024 events, and the reader
forwards each message before it polls the run again, so a daemon whose output floods faster
than the owner takes it is held back by its own pipe, as any action whose output is not read:
the owner falls behind the output by at most the channel's capacity and what one poll of the
run reads (at the exit, at most the bytes the reader held plus 65,536 lines). The owner takes up to 256 waiting messages in
one step, after one kernel check.

Messages: `openjd_fail` is a failure (rule F below); `openjd_service_ready` with a `STDOUT`
check makes the daemon READY or is a heartbeat; `openjd_progress` and `openjd_status` are
logged and ignored, as are `openjd_env`, `openjd_unset_env` and `openjd_redacted_env`. A
Session that starts a daemon first gives every action it runs from then on one redaction set,
the `SharedRedactions` a Service Session's actions share
([action-filter.md](action-filter.md#redaction); `Session::share_redactions_across_actions`,
seeded with the values the Session already holds), and the daemon's runners get it through
`DetachedRunnerFactory`. The filter of every action, the daemon's `onDaemonRun` and
`onDaemonHealthCheck` (and the drain after the exit, a fork of the filter), a running Task's,
an `onEnter`'s and an `onExit`'s, registers the value of an `openjd_redacted_env` line in that
set, in every form it holds it, as it filters the line, so the value is redacted from the next
line any action prints (item 7). A value the Session held before it began to share the set
(an earlier `onEnter`'s) is put in it in the same forms (`redacted_value_forms`).
`Session::redact` also reads the set's values (substrings; not its whole lines).

### The state machine

`Core` holds the daemon's phase and counters and decides every step; the owner feeds it one
event per step and does what it returns (cancel the instance, stop probing, declare FAILED,
start the pause, kill) after publishing. The phases, published as `Supervision`:

| Phase | Published as | Meaning |
| --- | --- | --- |
| `Pending` | Unready | No instance; waiting for the daemons of earlier Environments (item 2) |
| `Launching` | Unready | The reader is spawned; the process is not yet known to run |
| `Probing` | Unready | The instance runs and is not READY |
| `Ready` | Ready | The instance runs and is READY |
| `Failing` | Unready | A failure was decided while it runs, with a restart left; it is being canceled |
| `Draining` | Unready | It has exited; waiting for its reader, check and drain to end (item 8) |
| `Paused` | Unready | The 250 ms pause before a relaunch (item 4) |
| `Failed` | Failed | No restarts left (item 5); never left |
| `Reenter` | Reenter | The Session must enter the Environment again (item 4) |
| `Stopping` | Stopping | The exit began, or the Session was canceled, before a failure was counted |

The rules:

1. **One step.** First the kernel check: if the current instance's process id is recorded and
   the kernel says it has exited (`subprocess::recorded_exit`, POSIX `waitid` with `WNOWAIT`;
   the exit code from `si_status`), exit rule E applies. Then the event. Then the waiting
   condition of the phase it is in, repeated while it holds. The kernel check, the decision
   and the publication run while the owner holds the snapshot's write lock
   (`watch::Sender::send_if_modified`), so a reader sees a step's decision whole.
2. **Exit rule E.** In `Failing`, the exit is the end of the failure already decided:
   `Draining`. In `Launching`, `Probing` or `Ready`, after `kill_now` (`killed`), `Stopping`;
   otherwise a failure (item 3): with no restarts left, `Failed`; else a restart is used, and
   the instance goes to `Draining`. Whether it is then re-entered or relaunched in place is
   decided once its reader, check and drain have ended, so that the lines read with the exit
   have been taken: re-entered when the Environment declares ports, no `openjd_fail` was read
   with the exit, the process was started (a run that could not start had no port to conflict
   on), and the daemon has not been READY since the Session entered the Environment; relaunched
   in place otherwise. "Been READY since entry" is one flag (`ready_since_entry`), set by every
   READY, every probe success and every ready line the owner reads from any instance of the
   entry, whatever that instance's phase when it is read (running, canceled for a failure, or
   with its exit: `Event::ReadySignal`), so the decision does not depend on when the runtime
   read the line (Template Schemas §4.6 item 4). `onDaemonRun`'s own timeout stays in force
   during the read of the instance's own output at its exit, and one that comes due then ends
   the reading past case 2's minimum and may give the failure its reason, as lifecycle
   constraint 10 has it for `onRun` (Template Schemas §4.6 item 4). The owner decides by
   instants, not by the order in which its wait hands it events: the timer's `Raw::RunTimeout`
   carries its deadline, and `run_timeout_applies` passes `Event::RunTimeout` to the core only
   while the instance runs, or when the deadline came after the runtime learned of the exit
   (the first of the step that took it, `exit_learned_at`, and the reader's collecting it,
   `ExitRead::collected_at`) and no later than the end of `read_at_exit` (`ExitRead::over_at`);
   a timer that came due before or after is `Event::Nothing`. The core takes such a timeout,
   after the exit and before the reader ended, by setting `timed_out_at_exit` and asking for
   `Act::EndExitRead`, which cancels `ExitRead::end`, so `read_at_exit` reads no line past the
   minimum and the rest goes to the drain; the reader also stops reading past the minimum by
   itself once the timer's deadline (`ExitRead::due`) has passed, so the reading ends when the
   timeout comes due however late the owner acts. The timeout is no second failure and decides
   nothing: when the exit was an unasked-for failure it is the reason unless an `openjd_fail`
   gives one, and the re-entry is decided as for any exit. Where the run does not read at the
   exit (a daemon whose output had closed, or the cross-user path, which records no process id
   and whose helper reads the output itself), `read_instance` or the run stamps both instants
   when the run returns, so a timer due after that never applies; on the cross-user path the
   exit is then learned at the reader's end. A probe's success counts too when its result is
   waiting at the step that stops probing, such as the exit or an `openjd_fail` taken in the
   same poll (the owner polls the reader's channel before the probe): `Act::StopProbing` polls
   the probe once before it drops it, outside the task's cooperative budget
   (`take_ready_probe`, which the look at the probe before a deadline uses too), and the owner
   takes a result that is ready in a step of its own right after, through the same translation
   as any probe result, so a success is a ready signal. Polling a probe the owner holds only
   reads a result (`owner_probe`): a `TCP_CONNECT` probe runs on a task of its own, aborted
   when the probe is dropped, and a `COMMAND` probe's invocation runs on the check driver, so
   the look neither starts a probe that was never polled nor moves one on to its next port. A
   probe whose result has not reached the owner by then is dropped, including one whose
   `onDaemonHealthCheck` process has exited but whose driver has not yet sent the result.
   Probing stops when the owner decides a failure (rule F), takes the exit, or begins to stop
   the daemon. Template Schemas §4.6 item 4 also counts a probe's success while the runtime
   cancels an instance; the owner stops probing when it cancels an instance for a failure, so
   it never has such a success, a difference from item 4 that RFC 0014's Prototype section
   states.
3. **Failure rule F**, for a failure decided while the instance runs (`openjd_fail`, the
   readiness timeout, `onDaemonRun`'s own timeout, UNHEALTHY): record the cause, cancel the
   instance with its cancelation method, stop probing; with no restarts left `Failed`, else a
   restart is used and the instance goes to `Failing` until its exit.
4. **The start of the exit** (`BeginExit`, item 6) cancels an instance that is not READY and
   goes to `Stopping`; a READY one goes to `Stopping` and runs on, unprobed, until `Stop`. A
   pending launch or relaunch is dropped. Nothing taken afterwards is a failure.
5. **Stopped events.** Once E has applied, the instance's later probe results, ready lines and
   deadlines change nothing; an `openjd_redacted_env` value is still redacted (its line's
   filter has registered it), an
   `openjd_fail` read with an unasked-for exit becomes the reason if no cause was decided
   before, and a ready line read with it, or a probe success taken after it, counts for the
   re-entry test of rule 2.
6. **Ends.** `Failed` and `Stopping` end the owner's task once the reader and the check have
   ended (the drain runs on, bounded, and no instance follows whose lines it could interleave
   with); `Reenter` once the drain has ended too; `Draining` moves to `Paused` then.
7. **Order of the owner's wait** (`next_raw`): the control requests first (the start of the
   exit, the stop, a kill limit and its deadline, the Session-wide cancel), inside
   `tokio::task::unconstrained`; then the reader's channel; then the probe result and the
   timers, inside `unconstrained`; then the ends of the check and the drain; and in `Pending`
   a change of an earlier daemon. After 64 reader events in a row the owner looks at the
   timers before the next one, since a reader on another worker can keep the channel full
   whatever the cooperative budget does. Before it takes a readiness or heartbeat deadline it
   yields once and takes what the reader and the check driver have forwarded in the
   meantime, at most 64 batches, so a ready line written, or a probe that succeeded, before
   the deadline wins; a control request made in the meantime is taken before the deadline.
   A control request is also taken before an event the owner already holds (a reader event
   met while it collected a batch, or the end of a drain that was never started).

## State and reason

The state is decided in the step that sees the exit; the reason of a FAILED daemon may still be
refined until the reader has ended, from the exit status to an `openjd_fail` line read with the
exit, or to `onDaemonRun`'s timeout when it came due during the read at the exit (rule 2). The
Session's record of the first daemon failure (`daemon_failed`, which a Service Session's
`onRun` driver watches) keeps the reason it had when it was recorded; `failed_daemon` reads the
daemon's current reason while its owner runs.

## Readers

Every party that decides on a daemon's state, other than its owner, reads it through
`effective`, which runs a copy of the same `Core` on the latest snapshot with the reader's own
kernel check (made while the snapshot is borrowed) and, when the Session has asked for the
start of the exit, that request: so a reader sees the state the owner's next step will
publish, never READY for an instance the kernel says has exited, and never a FAILED the owner
will not keep. The readers are the Session's gate before a Task, an Environment or an `onEnter`
(`wait_for_daemons`), a later daemon's launch test, `failed_daemon` (and through it
`refuse_after_daemon_failure`, `state()`, the reason of a failed `onEnter`) and `daemon_state`,
which `openjd run` reads for its ERROR line. The exceptions are a Service Session's `onRun`
driver, which is woken by the Session's record of the first failure, so a Service's own verdict
and a daemon's failure ready at one poll are ordered by that driver's poll order; and the
Session's read of the owner's final state after its task has ended (`DaemonHandle::published`,
in `stop_daemon` and the re-entry), when there is no later step for `effective` to anticipate.

The end of a Task or an `onEnter` (in `drive_action`, and the Service's `onEnter` in
`ServiceSession::run_foreground_action`) is a reader too: an action a FAILED daemon cancels
that ends `Success` while a daemon reads as FAILED fails (item 5), though it ended before the
owner could cancel it.

## Exit timing

A runtime learns of a daemon's exit, and of each other event, some time after it happens.
Where a process id is recorded, the owner and every reader ask the kernel first, so an exit is
taken first whenever it has happened by the time the runtime acts: never later than it was,
sometimes earlier (an exit just after the Session began to exit the Environment is then a
failure, and one just after the readiness deadline may be a re-entry). On the cross-user path,
which records no process id, and where the kernel cannot be asked, the reader's end is the
exit, and two events closer together than the runtime's latency are taken in the order the
owner sees them. The cross-user helper ends the reader at the daemon's process's exit, not at
the end of its output ([embedded-cross-user-helper.md](embedded-cross-user-helper.md)
"Wire Protocol", `"daemon": true`). Template Schemas §4.6 items 2, 3, 5, 6 and 11 state this rule.

Every published change bumps the Session's `daemon_changes` counter, which the Session waits
on.

## The wait

`Session::wait_for_daemons` holds back what item 2 lists. `enter_environment`, `run_task`,
and in a Service Session each Environment's entry, the Service's `onEnter` and every `launch`
of its `onRun` (`wait_for_daemons_ready`), call it first. A Service Session waits before it
asks its `action_check` about an Environment, so the check is asked just before the entry
begins, as for `onEnter` and `onRun` (`action_check_for_an_environment_follows_the_daemon_wait`).
A caller that logs an entry or a Task before it makes the call, as `openjd run` logs
"Entering Environment" and "Running Task", calls the public `Session::wait_for_daemon_gate`
first (`the_daemon_gate_wait_holds_and_cancels_the_next_call`): it runs the same wait and
returns how it ended ([The stop](#the-stop)), and a cancel of it is kept (`gate_canceled`) and
makes the next wait return canceled at once, so the call ends as if its own wait had been
canceled; `exit_environment` clears it. Each pass reads every daemon's state once, so a
change between two readings cannot be missed, and then:

- a `Failed` daemon fails the Session: the failure is kept (`daemon_failure`), the Session is
  made ending-only, and the call returns `SessionError::EnvironmentDaemonFailed`;
- a `Reenter` daemon is re-entered (`reenter_daemon_environment`): the Session waits for the
  owner's task to end, under its cancel slot, then reads the owner's final snapshot. If a
  cancel came during the wait, or the final state is `Stopping`, the re-entry is dropped and
  the wait returns as a canceled one (a stopped one after [the stop](#the-stop)). Otherwise the Session exits the Environment (its
  `onExit`, then the numbers are released), enters it again under the same identifier, with
  the stored Environment's symbol table and its stored Environment parameter entries put back
  into it (ENV_PARAMS), its profile and its `os_env_vars` (new numbers, variables, `let` and
  embedded files, `onEnter`), and starts a new owner with the restarts used so far. The Environment is always the innermost one, since nothing is entered after a daemon
  that has not been READY; should it not be, the daemon is recorded as FAILED instead. A
  failure of the re-entry's `onExit` or `onEnter` ends the wait with `ReentryFailed`, which the
  call's own wait returns as that call's error;
- an `Unready` daemon is waited for. The wait registers a token in the Session's cancel slot,
  so a cancel through `cancel_action` or a `SessionCancelHandle`, or of the Session-wide
  token, ends it: `run_task` then returns a `Canceled` result (`Failed` when the cancel marked
  it so) without running the Task, and an entry fails before it starts;
- otherwise (every daemon READY, or its exit begun) the wait is over.

A cancel that comes at the moment a daemon change wakes the wait, or an owner ends, can go to
a token the wait has already let go of, and is then lost. A stop is not; see [The
stop](#the-stop).

A daemon whose exit the Session has asked for reads as `Stopping` from that moment
(`effective`), unless it had already FAILED or its process had exited first.

## The stop

`SessionCancelHandle::stop_daemon_gate` stops the daemon gate for good, for a caller whose run
has failed (`openjd run` calls it when a Service becomes FAILED during the wait before an entry
or a Task, or during a Task in the Service's scope). It is a flag in the cancel slot
(`gate_stopped`) that no registration clears. This section is the one home of what it ends:

1. Every later wait for the daemons, of `wait_for_daemon_gate`, `enter_environment`,
   `run_task` and a Service Session, returns `DaemonGate::Stopped` (`DaemonWait::Stopped`), one
   with no daemon left included: the flag is read before anything else, at the start of each
   pass, after a re-entry's owner wait and after its `onExit`. `run_task` then ends `Canceled`
   without running the Task, and an entry fails before it starts.
2. The action registered when the stop comes is canceled if it is such a wait (the gate's own,
   or a re-entry's owner wait, both marked `gate_wait`) or an action a FAILED daemon cancels
   (a Task, or an `onEnter`, marked `cancel_on_daemon_failure`). An `onExit` is not: it runs to
   completion, and the Environment is not entered again.
3. A stop that comes between a wait's reading of the flag and its registration is not lost:
   the registration marks the wait and then reads the flag, under the lock the stop takes to
   set the flag and read the mark (`set_gate_wait_action`), and so does the mark of a Task or
   `onEnter` (`set_cancel_on_daemon_failure`), which then cancels it. The first of these is
   pinned at the slot (`a_stop_before_the_mark_is_seen_at_the_mark`).

`wait_for_daemon_gate` returns how the wait ended as a `DaemonWait`: `Clear`, `Canceled`,
`Stopped`, or `ReentryFailed` with a re-entry's `onExit` or `onEnter` error and whether a cancel
or the stop ended that action (`canceled`). `canceled` is read from the slot's
`canceled_on_request` once the action has ended: a cancel through a `SessionCancelHandle`
(`cancel` or the stop) reached the action, the Session-wide token is canceled, or the `onEnter`'s
own wait ended canceled or stopped; a daemon's FAILED that canceled an `onEnter` does not set
it. A re-entry's call refused before it began an action (the Session's action count,
`ActionStatusFields::begun`, has not moved) is an `Err`, as a FAILED daemon's refusal is, since
the Session's last action status is then an earlier action's
(`a_stop_of_the_daemon_gate_is_kept_and_lets_an_on_exit_finish`, which runs the race of a
daemon change and the stop 20 times).

## Failure

A FAILED daemon (item 5) fails the Session:

- The action running in the Session's main slot is canceled and fails if it is a Task or an
  `onEnter` (or the hook that wraps it), or a Service's `onEnter`: they are registered with
  `cancel_on_daemon_failure`, which also cancels the action at once when a daemon became FAILED
  between the wait and the registration. Such an action that ends `Success` once a daemon
  reads as FAILED fails too (see [Readers](#readers)). An `onExit` runs to completion. The
  Task's `fail_message` names the daemon (`note_daemon_failure_on_action`).
- `state()` reports `ReadyEnding` from then on, even once the daemon's Environment is exited.
  `enter_environment` and `run_task` return `SessionError::EnvironmentDaemonFailed`, and
  `clear_ending_only` refuses with it. Only `exit_environment` and `cleanup` remain.
- In a Service Session (item 11), a daemon that fails before the Service's `onRun` is launched
  fails `ServiceSession::enter` or `launch`; after it, the onRun driver, which watches the
  Session's first failure (`RunDriverInputs::daemon_failure`, polled inside
  `tokio::task::unconstrained`, so an `onRun` that floods its output does not hide it),
  publishes `ServiceHealth::DaemonFailed` and cancels `onRun` as on UNHEALTHY, and the exit is
  not a caller's cancel. `openjd run` relaunches the Service in a new Service Session
  ([../cli/run.md](../cli/run.md)).

## Exit

`exit_environment` stops the Environment's daemon, if it has one, and waits for its owner to
end (`stop_daemon`: the owner cancels the instance with its cancelation method and the health
check's invocation in flight), before its `onExit`. A daemon that reads as FAILED is recorded as
the Session's failure before the wait and again from the owner's final state after it, so a
dropped `exit_environment` future does not lose it. The numbers are
released once the `onExit` has run (`release_daemon_ports`). The wait is registered in the
Session's cancel slot, so a cancel through `cancel_action` or a `SessionCancelHandle` while
it runs reaches the daemon: its time limit goes to the owner (`DaemonHandle::kill_after`), which
kills the daemon's process trees when the limit ends, at once for an urgent cancel
(`Some(Duration::ZERO)`), as a cancel's limit ends any action's notify period. The cancel
applies to the stop only; the `onExit` that follows is a new action. If the
`exit_environment` future is dropped while it waits, the daemon's handle, already taken
from the Session, kills the process trees when it is dropped.

The **exit begins** (item 6) for one Environment's daemon when:

- the Session exits that Environment;
- `exit_environment` is called with `keep_session_running` false, for every daemon;
- the caller calls `Session::begin_environment_exit(identifier)`, for that Environment and
  every one entered after it, as `openjd run` does before it exits a run of Environments;
- the end of a Service Session is decided (`ServiceSession::decide_end`, which `end` calls
  before the Service's own actions are canceled, or a cancel of
  `ServiceSessionConfig::decide_end_on`), for every daemon of the Service Session, those it
  starts later included: each daemon's start of the exit is a child of the Service Session's
  end decision (`Session::begin_daemon_exit_on`, `SupervisorContext::exit_on`).

From then on the daemon is not supervised: its pending relaunch is dropped, probing stops,
nothing the owner learns of afterwards is a failure, and one that is not READY is canceled at
once. A daemon whose process had already exited when the exit began is FAILED (with no
restarts left) when the owner, or a reader, next asks the kernel, so its state may read
`Stopping` and then `Failed` ([Exit timing](#exit-timing)). A READY one runs on until its Environment is exited. A cancel of the Session-wide token
(`SessionConfig::cancel_token`) also begins the exit, but the owner cancels its instance at
once, READY or not, with its cancelation method, as the token cancels the Session's other
actions, an `onExit` included, rather than one exit at a time. A Session that exits only Environments
entered after a daemon's, without one of these, keeps it supervised.

`cleanup` kills the process trees of the daemons of Environments that were not exited, and
of their health checks' invocations, at once and without their cancelation method
(`DaemonHandle::kill_now`, from the process ids recorded in the current instance's slots), and
then releases their numbers; dropping the Session without `cleanup` does the same. The kill
marks the slots killed (`PidState::Killed`) and sets the owner's `killed` mark under the mutex
under which the owner makes each instance's slots, which it then makes killed, so an instance
spawned while the kill ran is killed as soon as its process id is recorded. The owner reads the
mark as a stop, so nothing after the kill is a failure.
A run's future dropped before its process was waited for, for example when the runtime
shuts down, kills the tree too (`PidGuard`). The kill reaches the process group, so a child
that left it (`setsid`) is not killed.

In a cross-user Session each instance runs through a helper process of its own, and no
process id is recorded, so `kill_now` only cancels the instance: the kill is left to the
instance's cancelation, and to the helper's own drop, which kills the `sudo` child. Whether
that reaches the daemon's process tree when the runtime is gone is not verified (no
cross-user test user on the development host). On POSIX the helper runs a daemon's `onDaemonRun`
with `"daemon": true`: it ends the run at the process's exit, ends the process group before
it reads what is left, and keeps reading cancel commands once the output has closed, so a
daemon that redirects its output stays cancelable (tested against the helper run as the
current user, `test_helper_daemon_*`). The Windows helper does the same with its process
tree, counting the bytes waiting with `PeekNamedPipe` and reading them without waiting, and
sends each line of the daemon's separate stderr pipe as a `late` line; its exit read
(`counted_pipe::take_at_exit`) is tested on every platform, and the whole path is not tested
on a Windows host.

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
2. port allocation and `TCP_CONNECT`, a `TCP_CONNECT` probe bounded by the readiness interval
   before READY and by the health interval after, also after a failed probe below the
   threshold (Linux), 10 ports and a check that names all 10, and the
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
ready with the exit after a longer block (a probe's success waiting when the exit, or an
`openjd_fail`, is taken still counts for the re-entry test), and floods on both runtimes; and, on a multi-thread
runtime, a reader polling `daemon_state` in a loop while the daemon exits, and `cleanup`
racing a relaunch and a health check. The flood tests of `test_daemons.rs` run on both
runtimes too, and `openjd run`'s `env_daemon` CLI tests cover a daemon that fails while its
Task, or its Service's `onRun`, floods its output. With `OPENJD_DAEMON_TEST_JITTER` set, the
daemon tests' Session helper starts a task that blocks the runtime for a random 0 to 50 ms
every 10 ms, for stress runs.

`src/daemon.rs`, `src/host_ports.rs`, `src/subprocess.rs` (`pid_guard`, the capped line read,
at the production cap and against the helper's framer) and `src/action_filter.rs` have unit
tests for the owner's state machine (one per rule, and a `proptest` property over random event
sequences that checks its invariants and that `effective` agrees with the owner's next step),
the owner stepped by hand with no process and no blocked runtime (a probe that has completed
when the exit, or an `openjd_fail`, is taken in the same poll, also with the task's
cooperative budget spent, and a `proptest` property that item 4's re-entry decision does not
depend on where a probe's success falls: alone before the instance's end, or waiting at it),
the states, the allocation, the pid slot, the line cap and the shared redaction set. The `ENV_DAEMON/jobs` conformance fixtures of openjd-specifications run
the README's job-run list through `openjd run` on every platform.
