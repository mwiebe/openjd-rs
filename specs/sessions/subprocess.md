# Async Subprocess Execution

## Overview

`subprocess.rs` implements async subprocess execution via `tokio::process::Command`. It
spawns a child process, streams stdout/stderr through the `ActionFilter` in real time,
sends parsed `ActionMessage` values through an mpsc channel, and handles cancelation,
timeout, and cross-user execution.

This document covers the internal `run_subprocess` function used by script runners. For
the public `Session::run_subprocess` method (ad-hoc subprocess execution for the worker
agent), see [session.md § Ad-hoc Subprocess](session.md#ad-hoc-subprocess).

## SubprocessConfig

```rust
pub struct SubprocessConfig {
    pub args: Vec<String>,              // Command + arguments
    pub env_vars: HashMap<String, Option<String>>, // Changes to the inherited environment (None = unset)
    pub working_dir: Option<PathBuf>,   // Working directory for the subprocess
    pub timeout: Option<Duration>,      // Action timeout (None = no timeout)
    pub user: Option<Arc<dyn SessionUser>>, // Cross-user execution target
    pub cancel_method: CancelMethod,    // Terminate vs NotifyThenTerminate
    pub cancel_request_rx: Option<tokio::sync::watch::Receiver<Option<Duration>>>,
    /// Whether to accumulate stdout into `SubprocessResult.stdout`.
    /// Intended for debugging only.
    pub debug_collect_stdout: bool,
    pub pid_slot: Option<PidSlot>,      // Records the process id while it runs (see below)
    pub timeout_disarm: Option<CancellationToken>, // Canceled: `timeout` no longer fires (see below)
    pub end_at_exit: bool,              // A Service's onRun / onHealthCheck: stricter end at exit (see below)
}
```

## run_subprocess

```rust
pub async fn run_subprocess(
    config: SubprocessConfig,
    filter: &mut ActionFilter,
    session_id: &str,
    message_tx: mpsc::UnboundedSender<ActionMessage>,
    cancel_token: CancellationToken,
) -> Result<SubprocessResult, SessionError>
```

### Child environment

The child inherits this process's environment with `env_vars` applied: a `Some` value
sets the variable and `None` removes it (`apply_env_vars`, through
`Command::env` and `Command::env_remove`). Every variable `env_vars` doesn't name
reaches the child unchanged, as the operating system holds it, including a name or
value that isn't valid Unicode, such as a `PWD` of a directory named with the byte
`0xff`. `std::process::Command` merges the changes into the inherited environment
when it spawns and compares names the way the platform does, case-insensitively on
Windows. The Python library passes such variables through too: `os.environ` holds
them with `surrogateescape`, and `Popen` encodes them back to the same bytes.

### Why it takes `message_tx` instead of a callback

The Python library passes a callback that fires on each directive. This works in Python
because the callback can close over mutable session state (GIL protects concurrent access).

In Rust, a callback that mutates `Session` would require `Arc<Mutex<Session>>` or similar
interior mutability. Instead, the subprocess sends `ActionMessage` values through an mpsc
channel, and the `Session::drive_action()` method receives them with `&mut self`. This
avoids shared mutable state entirely.

### The future is `Send`

`run_subprocess`'s future holds nothing non-`Send` across an await on any
platform, so it can be `tokio::spawn`ed. The RFC 0009 Service Session relies
on this to run a Service's `onRun` on a background task while the caller keeps
using the `ServiceSession` ([service-session.md](service-session.md)). The `Session` methods still box their
runner futures without a `+ Send` bound for the stack-size reason noted in
`session.rs`; that is independent of spawnability.

### Windows executable resolution

On Windows, `run_subprocess` resolves `args[0]` to an absolute path before
spawning, via `win32_locate::locate_windows_executable` (see
[win32-locate.md](win32-locate.md)): PATHEXT-aware search over
`{working_dir};{action PATH}`, earliest directory wins, hard
`SubprocessStart` error ("Could not find executable file: …") when there is
no match. This gives canonical Windows search semantics (a `.bat` earlier in
PATH beats an `.exe` later) and prevents `CreateProcessW`'s legacy fallback
search from silently resolving commands through the worker process's own
PATH, application directory, or system directories. The cross-user path
performs the same resolution inside the helper — as the target user — see
[win32-locate.md](win32-locate.md).

### Process Group Isolation

On POSIX, the subprocess is placed in its own process group via `setsid` in a `pre_exec`
hook:

```rust
unsafe {
    command.pre_exec(|| {
        nix::unistd::setsid().map_err(|e| std::io::Error::new(...))?;
        Ok(())
    });
}
```

This mirrors Python's `start_new_session=True` and ensures that signals sent to the
process group don't propagate to the parent (the session runtime). It also enables
killing the entire process tree via `killpg`.

For cross-user execution, `setsid` is not set in `pre_exec` because sudo's child creates
its own process group. The `setsid -w` flag in the sudo command handles this instead.

### Stderr Handling

Stderr is merged into stdout processing via `dup2` in a `pre_exec` hook:

```rust
unsafe {
    command.pre_exec(|| {
        nix::unistd::dup2(1, 2)?; // stderr → stdout
        Ok(())
    });
}
```

This matches the Python library's behavior and ensures all output flows through the
`ActionFilter` for directive parsing. A separate stderr pipe would require coordinating
two streams and deciding which gets priority — merging avoids this complexity.

### Stdout Streaming Loop

```rust
let stdout = child.stdout.take().unwrap();
let mut reader = BufReader::new(stdout);
let mut pending_line = BoundedLine::default();
let mut command_exit_status = None;   // the command's status once it has exited
let mut stdout_done = false;          // EOF or read error on stdout

loop {
    tokio::select! {
        biased;

        // Cancelation has highest priority
        _ = cancel_token.cancelled() => { /* send SIGTERM/SIGKILL */ }

        // Timeout has second priority (continues draining, does not break)
        _ = &mut timeout_sleep => { /* send SIGKILL, continue reading until EOF */ }

        // Command exit: ends the loop if stdout is already done, otherwise
        // starts the bounded drain of descendants that inherited stdout.
        status = &mut command_wait, if command_exit_status.is_none() => {
            command_exit_status = Some(status);
            if stdout_done { break; }
            command_exit_drain_deadline.reset(now + STDOUT_GRACE_TIME);
        }

        // Drain deadline after command exit: flush a partial line, end the action.
        _ = &mut command_exit_drain_deadline, if command_exit_status.is_some() => { break; }

        // Stdout processing: reads raw bytes, escapes undecodable ones
        // (see "64KB Line Length Limit")
        n = read_line_capped(&mut reader, &mut pending_line), if !stdout_done => {
            match n {
                // EOF with no line started. End the loop if the command has
                // exited; otherwise keep waiting for it while timeout and
                // cancelation remain selectable.
                Ok(false) => stdout_done = true,
                Ok(true) => {
                    // decoded and cut to 64KB, without its newline or a
                    // Windows \r (see below)
                    let line = take_text(&mut pending_line);
                    let (callbacks, pass_through, modified) = filter.filter_message(&line, session_id);
                    for cb in callbacks {
                        let msg = map_callback_to_message(cb);
                        let _ = message_tx.send(msg);
                    }
                    if pass_through {
                        session_log!(info, session_id, LogContent::COMMAND_OUTPUT, "{}", modified);
                    }
                }
                Err(_) => stdout_done = true,
            }
        }
    }
}
```

The loop runs until the command has exited and its stdout is settled, or until the
drain deadline that a cancel or a timeout arms ends it (`STDOUT_DRAIN_AFTER_KILL`, see
"Final Wait After a Cancel or Timeout"). The cancel and the timeout stay selectable
until one of them fires, whichever of the command and its stdout finishes first. If
stdout reaches EOF first, the loop keeps waiting for the command; EOF alone does not
terminate it. If the command exits first, the bounded drain described under "Command
Exit and Output Drain" settles stdout. `Child::wait` is cancel-safe, so the pinned
`command_wait` future survives other branches winning the select, and `read_line_capped`
keeps the bytes it read in `pending_line` when another branch wins (see "64KB Line
Length Limit"), so a final newline-less line is emitted at each exit that ends reading
without a read error: at EOF, at the command-exit drain deadline, and at the cancel
drain deadline when a descendant outside the process group still holds stdout. "64KB
Line Length Limit" says what a read error does with that line.

### Why `biased` in select!

The `tokio::select!` macro is `biased`, meaning branches are checked in order rather than
randomly. This ensures:

1. Cancel requests are processed immediately, even if stdout has buffered data
2. Timeouts fire promptly, not delayed by a burst of stdout lines
3. Stdout is processed only when no higher-priority event is pending

Without `biased`, a flood of stdout could starve cancel/timeout handling due to tokio's
random branch selection.

Each line the loop reads also charges the task's cooperative budget
(`tokio::task::consume_budget`). A line taken from the reader's buffer does not touch the
pipe, so without the charge an action that floods its output with short lines would poll
for up to 1 MB of output (128 buffer refills) without yielding, holding up the runtime's
timers, process reaping and the Session's other work, such as a Service's readiness timeout
and health checks ([service-session.md](service-session.md)), on a current-thread runtime
(`a_flooding_action_does_not_starve_the_runtime`). The loop yields only when the budget (128
units) is spent, so an action that writes little output never yields because of it.

When `SubprocessConfig::pid_slot` is set, the process's id is recorded in it (`PidSlot`,
`PidState::Running`) from the spawn until the process has been waited for; then the slot keeps
the exit and its code (`PidState::Exited`) until another process is recorded in it. The loop
records the exit as soon as it has waited for the process, for every action, while it may still
read what is left of the output. A future
dropped before the wait kills the process tree of a daemon process and leaves the slot `Idle`. A slot marked
`Killed` (`terminate_recorded`) kills a process recorded in it at once. Two functions ask
whether the recorded process has exited without waiting for it, both through one kernel call
(`wait_nowait`: on POSIX a `waitid(P_PID, WEXITED | WNOHANG | WNOWAIT)`, which leaves the exit
for this loop's own wait to collect, with the exit code from `si_status`; on Windows its exit
code is not `STILL_ACTIVE`, a process that cannot be opened or queried reading as exited, and
the code not read):

- `recorded_process_exited`, which a Service's `onRun` driver uses to hold a verdict that comes
  due once `onRun`'s process has exited for that exit ([service-session.md](service-session.md)
  invariant H; `a_recorded_exit_is_seen_without_reaping_it`). A child the kernel no longer knows
  reads as running: the run is its only waiter, and its slot says `Exited` once it has waited.
- `recorded_exit`, which a daemon's owner and every reader of a daemon's state use
  ([daemons.md](daemons.md#the-state-machine)): a recorded child the kernel no longer knows
  reads as exited, with its code unknown, since only an exit lets it be reaped. With the slot's
  kept exit, once any caller has seen the exit every later one does too.

When `SubprocessConfig::timeout_disarm` is set and canceled before `timeout` elapses, the
timeout no longer fires, and the process runs until it exits or is canceled; a timeout that
has fired stands. `action_timeout` is the timeout future, shared with the cross-user
helper's loop (`run_via_helper`), so both behave the same. A Service's `onRun` driver sets
it to the Service Session's end decision ([service-session.md](service-session.md),
invariant E; `a_disarmed_timeout_does_not_fire`, and
`cross_user_helper::run_via_helper_gate_tests::a_disarmed_timeout_sends_no_command`).

### 64KB Line Length Limit

Lines longer than 64KB (`LOG_LINE_MAX_LENGTH`) are truncated, while they are read.
`read_line_capped` reads the pipe through the `BufReader`'s buffer and keeps at most
64KB of a line's bytes in a `BoundedLine`; once a line reaches that, the rest of it, up to
its newline, is read and dropped, and the line is handed on once, at its newline (or at
EOF), with the same timing as any other line. So a subprocess that writes a long run of
output without a newline holds at most 64KB of it here, in a buffer that may have
allocated up to twice that, plus the `BufReader`'s 8KB buffer
(`read_line_capped_caps_the_line_while_reading`).

`BoundedLine` (`helper/src/bounded_line.rs`, included here with `#[path]`) holds the cap
rule, and the cross-user helper's line framer (`helper/src/framer.rs`) keeps each line in
one too, so both readers keep the same bytes of a line; `LOG_LINE_MAX_LENGTH` is its
`MAX_LINE_BYTES`. What happens to the bytes next differs: `kept_bytes` strips a trailing
`\r` from a line that was not cut (a `\r` at a cut is not the line's end and stays), and
from a cut line drops a UTF-8 character the cut split, while the framer keeps both
(`session_lines_differ_from_the_helper_framer_only_in_cr_and_split_character`).

The cap counts raw bytes. Dropping the split character means a line of valid UTF-8 decodes
to the same text `truncate_line` gives for the whole line
(`a_cut_line_of_multibyte_characters_matches_truncate_line`). The test is on the kept bytes
alone (`utf8_complete_prefix_len`): a lead byte in the last three, followed only by fewer
continuation bytes than it needs, is dropped even when the whole line shows the sequence
is not valid UTF-8 (an overlong `E0 80`, a surrogate `ED A0`, or `E2` followed after the
cut by `a`), where escaping the whole line would have left part of a `\xNN` escape.
`take_text` decodes the kept bytes, cuts the text to 64KB again with
`truncate_line`, since escaping can lengthen it (below), and empties the `BoundedLine`
for the next line, keeping its buffer. `read_line_capped` finds the newline with
`memchr`.

The Python library splits a long line instead: it reads with `readline(64000)`, so a
150,000-character line becomes lines of 64,000, 64,000 and 22,000 characters. This
implementation keeps the first 64KB as one line and drops the rest.

`read_line_capped` is cancel-safe, as the `select!` loop needs: its only await is
`fill_buf`, and the bytes that returns are moved into the `BoundedLine` and consumed
before the next await, so a call dropped for another branch loses nothing and the next
call continues the line (`read_line_capped_is_cancel_safe`). So when a timeout or cancel
stops the subprocess partway through a line, the part read is still handed on at EOF
(`test_run_subprocess_timeout_keeps_a_partial_line`), as the cross-user helper's framer
flushes it and as the Python library processes it. It is processed like any other line,
including as an `openjd_*` directive (see [action-filter.md](action-filter.md)). Every
directive kind takes effect with the text read before the stop, for example
(`test_session.rs`, `*_mid_line_*`):

- `openjd_fail: half` sets the action's failure message to `half`.
- `openjd_env: FOO`, cut off before its `=`, is a malformed directive: it sets the
  malformed-command failure message, and after a cancel ends the action Failed instead
  of Canceled.
- `openjd_env: FOO=trunc` sets `FOO` to `trunc`, the value read so far.
- `openjd_redacted_env: TOK=supers` redacts `supers`, a prefix of the value the action
  meant to set, and not the rest of it.

When the loop ends without EOF at a drain deadline, after a cancel or after the command
exited while a process that inherited the pipe still holds it, a line still being read is
handed on then. A read error stops reading without handing that line on; only a cancel
drain deadline that ends the loop afterwards still hands it on.

A daemon's output (RFC 0014) is read the same way, so a daemon that writes without a
newline, such as `\r` progress output for the whole Session, holds at most 64KB of it. At
the daemon's exit, `read_at_exit` reads with `read_line_capped_upto`, which takes the same
`BoundedLine` steps but consumes at most a given number of bytes, and reports a part that EOF
ends before its newline as a `Tail`, not a line: a line whose newline comes after the bytes
read stays unfinished in the `BoundedLine` and goes to the drain, never cut in two, and a
line longer than 64KB within them is read to its newline and keeps its first 64KB (see
"Daemon processes" below; `read_at_exit_*`). With no limit `read_line_capped_upto` reads what
`read_line_capped` reads, a `Tail` being its last line
(`read_line_capped_upto_matches_read_line_capped`).

### Decoding Undecodable Output Bytes

A subprocess can write bytes that are not valid UTF-8. The common case is a Windows
DCC application emitting its output in the system code page: for example Unreal
Engine writing the cp1252 em dash `0x97`, which is not a valid UTF-8 start byte.

`decode_backslashreplace` decodes each line as UTF-8 and escapes every byte that is
not valid UTF-8 as `\xNN`, using lowercase hex. Valid UTF-8, including multi-byte
sequences, passes through unmodified, and a fully valid line is returned borrowed
without allocating.

This matches the Python library, which decodes subprocess output with
`errors="backslashreplace"`. Escaping rather than replacing preserves the original
byte values in the session log, which helps identify the code page the subprocess is
emitting. CPython escapes each byte of an undecodable sequence individually, so a
3-byte invalid sequence such as an encoded surrogate produces three escapes
(`\xed\xa0\x80`); the Rust implementation matches this, and the conformance table in
`subprocess.rs` pins the expected output against values generated by CPython.

Escaping expands each undecodable byte from 1 byte to 4 characters, so a line
consisting largely of undecodable bytes can grow up to fourfold before
`truncate_line` cuts it to 64KB.

### Command Exit and Output Drain

Command exit determines the Action's completion status. The output stream can settle
before or after it:

- If stdout reaches EOF first, the runtime keeps waiting for the command to exit. Closing
  stdout does not terminate the command or start a command-exit timeout. The Action's own
  timeout and cancelation remain active, and either still terminates the process tree.
- If the command exits first, the runtime drains stdout for up to 5 seconds
  (`STDOUT_GRACE_TIME`, the value of the Python reference's
  `STDOUT_END_GRACETIME_SECONDS`) and then ends the Action with the command's exit
  status. A background descendant that inherited stdout is left running; its open
  stream cannot hold the Action open indefinitely.

Both cases stay inside the select loop, so cancelation or an Action timeout is acted on at
once. A `NotifyThenTerminate` cancel that arrives during the output drain, after the
command has exited, does not hold the Action open past the drain: its terminate is
scheduled by `spawn_delayed_terminate` as a tokio task and fires at the notify deadline
whether or not the Action has already ended, provided the runtime is still alive then; a
runtime dropped before the deadline loses it. The Python reference's grace timer likewise
kills the remaining group at a notify deadline that falls before its drain ends, and never
after the Action ended: `_on_process_exit` cancels the timer and `terminate()` is a no-op
once `run()` cleared `_process`. The helper runners follow the same rule with a detached
thread that lives as long as the helper process (see embedded-cross-user-helper.md).

This implements the Template Schemas §5 rule that an Action completes when its command
exits. It supports both a command that redirects or closes its output before finishing
and an environment action that starts background daemons for later actions while still
forwarding output already in flight. A background process that should continue producing
logs must redirect them independently; its output after the bounded post-command-exit
drain is not part of the completed Action.

Python reference: the completion rule is the same, with these intentional differences.
Python waits one second after the command exits for buffered output to clear before
starting its 5-second grace, so an Action whose descendant holds stdout ends about 6
seconds after the command exits there and about 5 seconds here. Python's cancel and
timeout run on separate threads. Python's `notify()` is a no-op once the command has
exited (it is gated on `proc.poll() is None`), where the three Rust runners still send
the notify signal to the remaining group; all of them kill that group at the notify
deadline when it falls before the Action ends, and the Rust runners also do so after the
Action ended while their runtime or helper is still alive (see above).

### Ending at the process's exit

With `end_at_exit` (set only for a Service's `onRun`, each `onHealthCheck` invocation and each
`onDaemonHealthCheck` invocation, [service-session.md](service-session.md) "`onRun` exits when its
process exits"; a daemon's `onDaemonRun` does not set it, and ends at its exit as "Daemon
processes" below says), the action ends at its process's exit as every action does, above, with
these rules beyond it (How Jobs Are Run lifecycle constraint 10; Template Schemas §9.4 `COMMAND`):

1. the exit wins a poll in which a cancel or the timeout is also due: before acting on either
   while the exit is not yet collected, the branch checks whether the process is known to have
   exited (`process_surely_exited`, which does not reap it and, on Windows, reads a process it
   cannot open or query as running), and if it has, it is not acted on (the timeout branch then
   stays off, `timeout_due_at_exit`) and the `command_wait` branch collects the exit. Without
   `end_at_exit` the base's order stands: the cancel and timeout branches come before
   `command_wait`, so a timeout due in the poll that also sees the exit after EOF is acted on
   (`without_end_at_exit_a_timeout_in_the_same_poll_as_the_exit_wins`);
2. the drain also ends once no line has come for `EXIT_DRAIN_IDLE` (50 ms), since output a
   process leaves in its pipe is readable at once, so a pause that long means what is left is
   open to a descendant and idle; it still ends at EOF or after `STDOUT_GRACE_TIME` (5 s);
3. from the exit on, the cancel branch is off: the action has already exited, and a cancel that
   comes now does not change its state, which is its exit's
   (`a_cancel_after_the_exit_is_not_acted_on`). The timeout branch stays on during the drain, as
   without `end_at_exit` (Template Schemas §5, openjd-specifications #244: "The Action's timeout
   continues to apply during this drain"): a timeout that comes due after the exit and before the
   drain ends is acted on as any timeout is, the process group SIGKILLed (on Windows, the tree
   killed with the root identity pinned at spawn) and the drain deadline armed, so the drain ends
   at EOF, after `EXIT_DRAIN_IDLE`, at `STDOUT_DRAIN_AFTER_KILL` (1 s) after the timeout, or at the
   drain's own `STDOUT_GRACE_TIME` bound from the exit, whichever is first, and the action is a
   Timeout with the exit's code
   (`a_timeout_during_the_drain_after_the_exit_is_a_timeout_under_section_5`,
   `a_timeout_during_the_drain_ends_it_after_the_kill_drain`). The same-poll check of rule 1 applies
   only while the exit is not yet collected (`exit_is_due_with`), because on Windows
   `process_surely_exited` still reads the collected process as exited
   (`an_exit_is_due_with_a_cancel_or_timeout_only_before_it_is_collected`; on POSIX,
   `a_timeout_during_the_drain_is_a_timeout_where_a_collected_process_reads_as_exited` makes the
   loop read it so, through `surely_exited_in_poll`). In the biased order the
   timeout is polled before the drain's two ends, so a timeout due in the poll in which the drain
   would end is acted on;
4. when the process exited on its own (no cancel was requested before it exited), what is left
   of its process group (on Windows, its process tree) is terminated once the drain ends:
   `killpg(SIGKILL)` on POSIX, the tree kill on Windows with the root identity pinned at spawn.
   When it exited after a cancel, the cancelation method's own handling of the group applies
   (the scheduled terminate of `NotifyThenTerminate`, or the immediate one of `Terminate`), so a
   descendant gets the grace the method gives. After a timeout during the drain, rule 3's kill of
   the group at the timeout takes the place of this terminate.

A cross-user action runs through the helper, which leaves the child's process group running
after an exit it was not asked to stop, and whose exit `run_via_helper` learns only from the
helper's report. On POSIX, with `end_at_exit`, `run_via_helper` has the helper run a second
command, as the same user, that SIGKILLs the reported child's process group
(`end_rest_of_group`; never for a pid below 2), in these cases:

1. the helper reports the exit and no cancel or timeout was asked for: the action gets the exit's
   own state;
2. a cancel or the timeout comes while the report is already queued, before any cancel is
   written to the helper (`exited_before_the_stop`, through `handle_queued`): the action gets the
   exit's own state;
3. a cancel that is written to the helper as `TERMINATE` (`terminate_is_sent`: the method is
   `TERMINATE`, or its notify period limited by the cancel's latest time limit is under a second
   and, after a timeout, whose cancel carries no time limit, also without one): the
   action is Canceled or Timeout (even when the cancel reached the helper after the child exited);
   the helper killed the group already if the cancel reached it before it reported the exit, and
   ignores one that came after.

It does not kill the group after a cancel written as `NOTIFY_THEN_TERMINATE`, whose grace the
helper's own escalation ends at the notify deadline. So these cases leave the group running and
report a stop, not the exit's own state: such a cancel that reaches the helper after it reported
the exit, either written by `cancel_action` before `run_via_helper` read the report (including a
`TERMINATE` cancel followed by a `NOTIFY_THEN_TERMINATE` one, since the last cancel's method
decides), or written by `run_via_helper` itself when more than `PRE_CANCEL_RESPONSE_LIMIT`
responses were queued ahead of the report. After a timeout whose cancel is a
`NOTIFY_THEN_TERMINATE`, a `TERMINATE` cancel from `cancel_action` that reaches the helper after
the report does not lead to a kill either: the group keeps the timeout's notify period, or, when
that cancel came after the report too, keeps running. An idle helper ignores a cancel. On Windows a cross-user action's descendants are not
ended at its exit, except a daemon's: the helper's Windows runner ends what is left of a daemon's
process tree before its exit read (Template Schemas §4.6 item 4 case 5).

**Invariant X: with `end_at_exit`, once the command has exited, `run_subprocess` returns within
`STDOUT_GRACE_TIME` of the exit (plus the group terminate), and the exit is on the `pid_slot`
before it returns. It returns its exit's own state, unless the timeout comes due after the exit and
before the drain ends: then it returns Timeout, with the exit's code, within
`STDOUT_DRAIN_AFTER_KILL` of the timeout, and the group is terminated as on any timeout.** A
cancel or timeout due in the poll that sees the exit, before the exit is collected, and a cancel
first due after the exit, change nothing; one acted on before the exit decides the state as it does
for any action. A cross-user action returns its exit's own state only in cases 1 and 2 above, and
there `run_via_helper` learns of the exit only from the helper's report, which the helper sends
once its own drain has ended: a timeout before the report is acted on (Timeout), and one behind a
queued report (case 2) comes after the Action completed. Without `end_at_exit` the base's rule
holds unchanged: the run ends within `STDOUT_GRACE_TIME` of the exit, a cancel or timeout during
the drain is acted on, and a descendant is left running.

The paths X must hold on, and the test of each:

| Path | What happens | Test |
|------|--------------|------|
| EOF, then the exit | `stdout_done`, then `command_wait` breaks; the group is terminated (`end_at_exit`, no cancel) | `a_descendant_is_terminated_at_the_exit_after_the_output_closed` |
| The exit, then EOF | the drain reads to EOF; group terminated | `an_action_that_ends_at_exit_is_not_held_by_a_descendant` (the leader's own lines) |
| The exit, a descendant holds the output idle | `exit_idle` after 50 ms; group terminated | `an_action_that_ends_at_exit_is_not_held_by_a_descendant` |
| The exit, a descendant floods | `command_exit_drain_deadline`, ahead of the read in the biased order, after 5 s; `consume_budget` lets the timer fire | `the_drain_after_the_exit_is_bounded`, `a_flooding_action_does_not_starve_the_runtime` |
| The exit and a cancel or the timeout in one poll, the exit not yet collected | the cancel or timeout branch sees the exit (`exit_is_due_with`, `process_surely_exited`), sets `exited_at_end` (the timeout also `timeout_due_at_exit`, which keeps its branch off) and is not acted on; `command_wait` then collects the exit | `an_exit_with_a_cancel_in_the_same_poll_after_eof_is_the_exit`, `without_end_at_exit_a_timeout_in_the_same_poll_as_the_exit_wins`, `an_exit_is_due_with_a_cancel_or_timeout_only_before_it_is_collected` |
| A cancel after the exit | the branch is off (`exited_at_end`) | `a_cancel_after_the_exit_is_not_acted_on` |
| The timeout during the drain, a descendant floods | acted on: SIGKILL of the group, the cancel drain deadline (1 s) armed; the drain ends at EOF, `exit_idle`, that deadline or the 5 s bound; state Timeout, the exit's code | `a_timeout_during_the_drain_after_the_exit_is_a_timeout_under_section_5` (a silent group member is gone), `a_timeout_during_the_drain_ends_it_after_the_kill_drain` (a flood outside the group: the 1 s deadline ends it); for a `COMMAND` probe, `a_command_invocation_whose_drain_runs_past_its_timeout_fails_the_probe` (service-session) |
| The timeout and the drain's end (`exit_idle` or the 5 s bound) in one poll | the timeout, polled first in the biased order, is acted on | (none) |
| The timeout during the drain after `timeout_disarm` fired (a Service Session whose end is decided, [service-session.md](service-session.md) invariant E) | the timeout never fires; the drain runs to EOF, `exit_idle` or its 5 s bound; the exit's own state | (invariant E's tests) |
| A cancel before the exit | the cancel branch; the exit, if it comes in the loop, does not terminate the group; state Canceled | `a_canceled_on_run_s_descendant_gets_the_cancelation_grace` (service-session) |
| The timeout before the exit | SIGKILL of the group; the cancel drain deadline (1 s) ends the loop; state Timeout | `test_run_subprocess_*` timeout tests (base) |
| `Child::wait` fails | the loop ends; the final wait collects or terminates | (base) |
| No `end_at_exit`, a descendant holds the output | the base drain: EOF or 5 s, no idle end, descendant kept | `an_action_that_does_not_end_at_exit_drains_until_eof`, `test_run_subprocess_ends_when_command_exits_with_stdout_still_open` |
| The exit on the slot | `PidGuard::exited` at the `command_wait` branch, for every action; `waited` after the final wait | `the_exit_is_on_the_slot_before_the_drain_ends`, `the_exit_is_on_the_slot_without_end_at_exit` |
| Cross-user (POSIX), the exit on its own | `end_rest_of_group` through the helper | `an_end_at_exit_command_s_group_is_killed_after_its_own_exit`, `real_helper_group_kill_tests::*` |
| Cross-user, the timeout before the helper reports the exit (the helper still drains, or the command still runs) | the timeout's cancel is written; state Timeout. The helper kills the group (or, for `NOTIFY_THEN_TERMINATE`, notifies it), but its own drain still ends at EOF or 5 s after the exit, not 1 s after the timeout | `timeout_fires_while_output_floods` (with and without `end_at_exit`) |
| Cross-user, a cancel or the timeout behind a queued exit (case 2) | `exited_before_the_stop` | `a_cancel_behind_a_queued_exit_is_not_acted_on_with_end_at_exit`, `a_timeout_behind_a_queued_exit_is_not_acted_on_with_end_at_exit` |
| Cross-user, a cancel written as `TERMINATE` (case 3) | `terminate_is_sent`, then `end_rest_of_group` | `an_end_at_exit_command_s_group_is_killed_after_its_own_exit` (the cancel rows) |

Every action records its exit in the `pid_slot`, when one is set, as the loop sees it
(`PidState::Exited`), so `recorded_process_exited` reports it while the rest is read, and the
slot's `exited_watch` becomes `true`, for a caller that must not take the action as running from
then on (a Service Session's `run_process_exit_watch`, [service-session.md](service-session.md)).
When the loop ends before it has seen the exit (after a cancel's drain deadline, or on a wait
error), the final wait below collects it, and `exited_watch` becomes `true` then; it stays `true`
after the run returns. Each record about the action carries its tag (`session_tagged_log!`), and
each line read costs cooperative budget (`consume_budget`), so an action that floods its output
from the reader's buffer still yields to the runtime's timers, the drain deadlines among them.

### Final Wait After a Cancel or Timeout

A cancel or a timeout arms a drain deadline one second (`STDOUT_DRAIN_AFTER_KILL`) after
the kill: after the cancel itself for a timeout, a `Terminate` cancel or an urgent one, and
after the notify period for a `NotifyThenTerminate` cancel (see
[CancelMethod::NotifyThenTerminate](#cancelmethodnotifythenterminate)). That deadline ends the
loop whether or not the command has exited; a command that exits first brings it forward to one
second after its exit. When the loop
ends without the command's exit status, at that deadline or because waiting for the
command returned an error, `run_subprocess` waits for the command once more. If the
command has not exited when this final wait ends, or the wait fails, its process tree is
terminated with `send_terminate`. The wait lasts (`final_wait_grace`; the test
`cancel_drain_and_final_wait_durations` pins these durations and the drain's):

- 2 seconds (`STDOUT_GRACE_TIME_POST_TERMINATE`) when the loop already sent a terminate:
  after a timeout, a `Terminate` cancel, or a cancel with a time limit of zero. At the
  drain deadline the tree was killed a second ago, so the wait only has to reap the
  command.
- 5 seconds (`STDOUT_GRACE_TIME`) otherwise, which is the case after a
  `NotifyThenTerminate` cancel. A command that is shutting down in response to the
  notify signal gets this long to exit with its own status
  (`test_run_subprocess_notify_cancel_after_stdout_eof_lets_command_exit`).

So on the same-user path a command that ignores the notify signal keeps its whole notify
period and is terminated when it ends, as in the cross-user helper runners
(`test_helper_notify_after_output_eof_keeps_notify_period` for the POSIX helper) and the
Python reference.

## Signal Delivery

### Same-user

| Signal | Method | Purpose |
|--------|--------|---------|
| SIGTERM | `nix::sys::signal::killpg(pgid, SIGTERM)` | Notify (graceful shutdown) |
| SIGKILL | `nix::sys::signal::killpg(pgid, SIGKILL)` | Terminate (forced kill) |

Signals are sent to the process group (`killpg`), not the individual process. This
ensures child processes spawned by the action are also signaled.

### Cross-user

Cross-user signal delivery is handled entirely by the embedded cross-user helper
(see `cross-user.md` and `embedded-cross-user-helper.md`). The helper process runs
as the target user and signals its child's process group locally via `killpg`,
so the worker-agent process never needs to deliver cross-user signals and no
special capabilities (e.g. `CAP_KILL`) are required.

## Cancelation Flow

### CancelMethod::Terminate

Immediate SIGKILL to the process group. Used for actions with `TerminateCancelMethod`.

### CancelMethod::NotifyThenTerminate

1. Write `cancel_info.json` to the session working directory (per
   [§5.3.2 `<CancelationMethodNotifyThenTerminate>`](https://github.com/OpenJobDescription/openjd-specifications/wiki/2023-09-Template-Schemas#532-cancelationmethodnotifythenterminate)):
   ```json
   {"NotifyEnd": "<yyyy>-<mm>-<dd>T<hh>:<mm>:<ss>Z"}
   ```
   The `NotifyEnd` value is an ISO 8601 UTC timestamp indicating when the notify
   period will end and the process will be forcefully terminated.
2. Send SIGTERM to the process (or process group)
3. Start a grace period timer (default: 120s for `onRun`, 30s for env scripts)
4. If the process doesn't exit within the grace period, send SIGKILL

The `cancel_info.json` file allows the action script to read the deadline and perform
graceful shutdown (save state, flush buffers, etc.).

After a cancel the read loop drains the output for `STDOUT_DRAIN_AFTER_KILL` (1 s) after
the kill: after the cancel itself for a `Terminate` (or an urgent cancel), and after the
notify period for `NotifyThenTerminate`, so a process that keeps its output open while it
shuts down has its whole notify period, and one that exits in response is done 1 s after its
exit, even when a descendant that left its process group holds the output. A later cancel with a shorter time limit (an urgent
cancel, `Some(Duration::ZERO)`) still applies: the loop watches the time limit after the
first cancel, and a shorter one kills at once, or schedules an earlier kill and drain.

Each line the loop reads also charges the task's cooperative budget
(`tokio::task::consume_budget`). A line taken from the reader's buffer does not touch the
pipe, so without the charge an action that floods its output with short lines would poll
for up to 1 MB of output (128 buffer refills) without yielding, holding up the runtime's
timers, process reaping and the Session's other actions, such as a daemon beside a Task, on
a current-thread runtime. An action whose output does not flood never exhausts the budget, so
it is unaffected.

### Daemon processes (`daemon_process`)

A daemon's actions (RFC 0014, [daemons.md](daemons.md)) set `SubprocessConfig::daemon_process`.
Like every action's, its exit is seen while a child it started still holds its output open, and
at the end of its output the loop waits for it, so a daemon may redirect its output and go on
running. `onDaemonHealthCheck` also sets `end_at_exit`, whose read ("Ending at the process's
exit") ends its invocations. Beyond that:

1. for both actions, a cancel's drain deadline does not end the loop: the loop waits for the
   exit, which the cancelation method's terminate brings;
2. for `onDaemonRun`, once the process has exited, the rest of its process group (on
   Windows, its process tree) is killed before its output is read (Template Schemas §4.6 item 4 case 5), so a child it
   left in the background does not outlive it or write into that read, and the run returns
   (below). A line read
   after the exit is logged, but its message is not honored (Template Schemas §4.6 item 4 case 4),
   except that an `openjd_redacted_env` value is still redacted. The group is signaled by
   the reaped leader's pid; a pid is not reused while a group with that id has members.

For a daemon process `run_subprocess` returns at the exit. Once the group is ended (item 2),
`read_at_exit` reads what the pipe gives at once as the instance's own output (Template
Schemas §4.6 item 4 case 2), at least the bytes the reader's buffer holds plus the first
65,536 of the pipe's (`READ_AT_EXIT_MIN_BYTES`), and at most that many lines, since every line
takes at least its newline:

- on POSIX, the bytes in the reader's buffer and those counted in the pipe (`FIONREAD`), each
  read completing at once, and none past them, so a child that keeps writing cannot add to it;
  a line the counted bytes end inside goes to the drain whole;
- on Windows, the bytes in the reader's buffer and those a `CountedPipe`
  (`helper/src/counted_pipe.rs`, shared with the helper's Windows runner) counts, each read
  completing at once, as on POSIX. The merged pipe of a daemon's `onDaemonRun` is read on a
  thread that reads only the bytes `PeekNamedPipe` reports waiting and hands each chunk over
  an unbounded channel (`CountedPipeReader`) under the lock its count takes; it reads no more
  while 128 KiB it handed on are not yet taken. When nothing is waiting it sleeps, 1 ms at
  first and doubling to at most 16 ms (`MAX_IDLE`). At the exit, `CountedPipe::exit_count`
  takes the lock, reads the pipe dry once (the bytes `PeekNamedPipe` reports then, and no
  more, and at most `READ_AT_EXIT_MIN_BYTES` of them, the rest left for the drain) into the
  channel, and returns the bytes not yet given to the reader, so every byte counted is
  already queued and none is waited for. The bytes queued before the count are in hand (case
  1): `read_at_exit_after` reads them whole, as the reader's buffer, and counts the minimum
  and the line cap past them. The count waits for the lock only while
  the thread finishes the look it is in, a read of bytes the pipe reported waiting; the thread
  takes the lock again only after the count. Where `PeekNamedPipe` fails, the bytes still in
  the pipe are not counted. Taking bytes (`handed_on`) never waits for the lock. The thread
  ends once its pipe ends or a look at or read of it fails (which the reader takes as the end
  of the output, where a failed `FIONREAD` on POSIX falls back to the uncounted read), its
  receiver has gone, or every handle to it has been dropped.
  Every other action's pipe is read through tokio's blocking pool;
- where the pipe's bytes cannot be counted (a failed `FIONREAD`, or on Windows a daemon's
  merged pipe that `CreatePipe` could not make), the lines that come without a pause: each is waited
  for at most `EXIT_DRAIN_IDLE` (50 ms) and the whole read for at most `STDOUT_GRACE_TIME`
  (5 s), the bounds of a Service's `onRun` after its exit, which case 2 allows past the
  minimum; it stops at the first newline past the minimum.

The run shares the read with the daemon's owner through `SubprocessConfig::exit_read`
(`ExitRead`): it stamps when it collected the exit (`collected_at`) and when `read_at_exit`
returned (`over_at`), which the owner uses to tell whether `onDaemonRun`'s own timeout, which
it enforces, came due during the read ([daemons.md](daemons.md#the-state-machine) rule 2).
When it did, the owner cancels `ExitRead::end`: `read_at_exit` then reads no line past the
minimum (the uncounted read stops at the minimum anyway), and what is left goes to the drain
below. The counted read also stops past the minimum on its own once the timeout's deadline
(`ExitRead::due`) has passed, since on a current-thread runtime the owner cannot cancel it
while it runs. A daemon whose output had closed before its exit reads nothing and stamps both
instants when the run returns. The group was
already ended at the exit, so nothing is killed.

A line ends only at a newline: a part EOF ends is logged and redacted but not honored
(`log_line_unhonored`), whether EOF is read at the exit or before it is seen
(`an_openjd_fail_without_a_newline_before_the_exit_is_not_honored`). If a child still holds
the output, a drain task (`drain_after_exit`, its handle in `SubprocessConfig::after_exit_drain`
when the caller gives a slot) reads the rest for at most `STDOUT_DRAIN_AFTER_KILL`, logging and
redacting each line under the action's tags with a fork of the filter, which shares the
Session's redaction set, so an `openjd_redacted_env` value is still redacted; it honors no
message, and logs
a partial last line when it ends. So a daemon's `onDaemonRun` does not take the drain of
"Command Exit and Output Drain": every other action returns after its output has ended or its
drain has expired, as described above.

## Cross-User Subprocess Launch

When `SubprocessConfig.user` is set and the user differs from the process user:

1. Generate a shell script wrapper:
   ```bash
   #!/bin/sh
   export VAR1='value1'
   export VAR2='value2'
   cd '/path/to/working/dir'
   exec /path/to/command arg1 arg2
   ```
2. Write the script to a randomized path in the helpers directory
   (`<helpers_dir>/_run_<uuid>.sh`). The helpers directory is 0o750
   (owner rwx, group r-x), preventing the job user from modifying
   scripts between write and execution.
3. Set permissions to allow the target user to execute it
4. Launch via `sudo -u <user> -i setsid -w <script_path>`

### Why a shell script wrapper

Environment variables can't be passed directly through `sudo -i` because the login shell
resets the environment. The Python library uses the same approach — generating a script
that exports env vars, changes directory, and execs the command.

The `shlex` crate is used to safely quote values in the generated script, preventing
shell injection.

## SubprocessResult

```rust
pub struct SubprocessResult {
    pub state: ActionState,    // Success, Failed, Canceled, Timeout
    pub exit_code: Option<i32>,
    pub stdout: String,        // Captured stdout (for non-streaming callers)
}
```

When `SubprocessConfig.debug_collect_stdout` is `false` (the default), the `stdout` field is
always empty — lines are still streamed through the filter and channel in real time.

## Internal Helper Functions

### format_command_for_log

```rust
pub(crate) fn format_command_for_log(args: &[String]) -> String
```

Formats a command argument list for log output using `shlex::try_join` for proper
quoting. Redacts any `openjd_redacted_env` values that appear in the command line
before logging, preventing secrets from appearing in log output.

### process_line

```rust
pub(crate) fn process_line(
    line: &str,
    filter: &mut ActionFilter,
    session_id: &str,
    message_tx: &UnboundedSender<ActionMessage>,
    saw_fail: &mut bool,
) -> (String, bool)
```

Processes a single stdout line through the `ActionFilter`, maps `FilterCallback` values
to `ActionMessage` variants, and sends them through the mpsc channel. Returns the
(possibly redacted) display string and whether the line should be passed through to
logging. Sets `saw_fail` when an `openjd_fail` directive is encountered.

This function is shared between `run_subprocess` (async path) and `run_via_helper`
(cross-user synchronous path).

## Windows Signal Delivery

### CTRL_BREAK_EVENT

Windows has no POSIX signals. For graceful cancellation (`NotifyThenTerminate`), the
subprocess module sends `CTRL_BREAK_EVENT` via the Win32 console API:

1. Detach from the current console (`FreeConsole`)
2. Attach to the target process's console (`AttachConsole(pid)`)
3. Send `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid)`
4. Detach and re-attach to the parent console

When running as a Windows service (Session 0), console APIs don't work reliably.
The code detects this via `is_session_zero()` and falls back to immediate termination.

### Process Tree Killing

Windows doesn't have process groups like POSIX. Termination uses
`CreateToolhelp32Snapshot` to enumerate all processes, find descendants of the target
PID, and kill them leaf-to-root via `TerminateProcess`. This mirrors Python's
`_windows_process_killer.py`.

Two Windows tree kills follow the rules below: the in-process one
(`platform::kill_process_tree` in `subprocess.rs`) and the cross-user helper's
(`runner_win.rs`, see
[windows-cross-user-helper.md](../windows-cross-user-helper.md)). Both call the
same `kill_process_tree` in `src/helper/src/process_tree_win.rs` (see
[Shared implementation](#shared-implementation)). In the helper the Job Object
is the backstop for anything the walk misses.

#### Why the walk validates against PID reuse

`th32ParentProcessID` is recorded when a child is created and is never updated
when the parent exits, and Windows reuses PIDs. Without validation, a live
process whose dead creator's PID now belongs to a process in the tree looks like
a descendant and would be killed. Reuse can also make the recorded parent graph
cyclic, when a dead ancestor's PID is reused by one of its descendants. An
earlier recursive walk had no cycle guard and overflowed its thread's stack
(`0xc00000fd`) on such a cycle.

The validation mirrors the PID-reuse guard in psutil's `Process.children()`,
which the Python implementation relies on and the first Rust port dropped.

Every rule here **fails closed**: when a process's identity can't be
established, it is not killed. The failure mode the rules accept is an
under-kill (a descendant left running), never terminating an unrelated process.

#### Snapshot and stamp

The walk reads one `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` as a list of
`(pid, ppid)` pairs, and takes a wall-clock stamp right after the call returns,
before enumerating it. The snapshot copies the process list at call time and
`Process32FirstW`/`Process32NextW` iterate that frozen copy, so every listed
process was created before the stamp. Taking the stamp before the enumeration,
not after, keeps the window in which a reused PID can pass the
[edge check](#edge-validation) as small as it can soundly be. A failed snapshot
yields no pairs and a stamp of 0.

The stamp is in `FILETIME` ticks (100 ns since 1601-01-01 UTC), the base
`GetProcessTimes` reports creation times in, so the two compare directly. It is
computed from `std::time::SystemTime` rather than `GetSystemTimeAsFileTime`,
which reads the same UTC clock and needs no extra `windows` crate feature.

#### Root identity

`collect_tree_validated(root_pid, parents, snapshot_time, expected_root_ct,
creation_time)` first settles the root's creation time. `expected_root_ct` is a
pinned identity read before the call; `None` means the caller pins the PID
another way.

| `expected_root_ct` | Fresh root read | Result |
|---|---|---|
| `Some(exp)` | `Some(exp)` | Walk from the root, recorded with `exp`. |
| `Some(exp)` | `Some(other)` | Empty: the PID was reassigned. |
| `Some(exp)` | `None` | Walk from the root, recorded with `exp`. |
| `None` | `Some(rc)` | Walk from the root, recorded with `rc`. |
| `None` | `None` | Empty: nothing to validate against. |

- **Mismatch aborts instead of seeding.** When the fresh read differs from the
  pin, the PID belongs to a new live process. Its children were created after
  `exp` and before the snapshot, so they would pass every edge check, and
  seeding the walk would kill them. Aborting only leaks our own orphans.
- **Exited root seeds the walk.** A pinned root that has exited reads `None`.
  Reaping its orphaned descendants is the point of the delayed kill, so the
  walk is seeded with `exp`. The kill itself no-ops on the dead root.
- **The root is exempt from the stamp.** Its identity never comes from a
  recorded parent edge, which is what the stamp guards: it is pinned by a live
  `Child` handle or matched against `exp`. A stamp check on the root couldn't
  catch reuse, and under a backward clock step it would reject the root and turn
  a legitimate cancel into a no-op that leaves the session waiting on a live
  tree. Descendants still obey the stamp.

Callers:

- `run_subprocess` reads the root's creation time right after spawn
  (`pin_root_identity`), while the live `Child` pins its PID, and every kill it
  issues passes that value: `send_terminate` (immediate), `send_notify`'s
  terminate fallback, and `spawn_delayed_terminate` after its delay. A cancel or
  timeout can arrive after the command has exited and been reaped, during the
  bounded output drain, when a reaped `tokio::process::Child` no longer holds the
  process handle; the pinned identity is what still lets the kill seed the walk
  with the exited root and reach its descendants. It also keeps a PID recycled
  during a notify grace period from being walked. A `None` means the query was
  denied at spawn (for example a protected process); the immediate kill then
  behaves as an unpinned kill, and the delayed kill does not walk the tree at
  all; it logs a warning and returns.
- The cross-user helper's Windows runner pins the same value at spawn and passes
  it to every kill (`handle_cancel` and escalation). Its detached
  escalation runs after `run_command` dropped the `Child`, so nothing pins the PID
  then; like the same-user delayed kill, it does not walk the tree at all when the
  identity is `None` (the helper has no log to warn in).

#### Edge validation

The walk is breadth-first from the root, with a visited set that is its cycle
and duplicate guard: each PID is considered once. A pair `(child, ppid)` is
considered only when `ppid` is a node already accepted. A child whose creation
time can be read is accepted when

    parent.creation_time <= child_ct <= snapshot_time

and recorded with `child_ct`.

- A true child is never older than its parent, so a child older than its
  recorded parent marks a stale edge whose parent PID was reused. Equal times
  are accepted.
- A child newer than the stamp marks a PID that was reused after the snapshot:
  the edge was genuine when captured, the child exited, and an unrelated process
  took its PID before its creation time was read.
- A rejected child is not traversed, so its whole subtree is pruned.

Breadth-first order lists every parent before its children, so killing in
reverse order kills leaves before their ancestors.

#### Unreadable children

A child under an accepted parent whose creation time can't be read is kept as a
traversable node, recorded with its parent's creation time, which is a sound
lower bound for its own children. This keeps a live subtree under a dead
intermediate reachable (`cmd` → `sh` → renderer, where `sh` exits first). The
node itself is never terminated, because the [kill-time
check](#kill-time-revalidation) can't open or match it. Its readable children
are validated against the inherited bound like any other.

#### Kill-time revalidation

Between collecting the tree and terminating it, a collected PID could be reused.
`kill_process_checked` opens each process with
`PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE`, re-reads its creation
time on that handle, and calls `TerminateProcess` on the same handle only when
the time equals the recorded one (`process_identity_matches`). Because the check
and the kill share a handle, the PID can't change between them. If the open
fails or the times differ, the process is skipped.

Requesting both rights in one `OpenProcess` is all-or-nothing: a process whose
DACL grants terminate but not query can't be killed, though a
terminate-only open would succeed. That is deliberate, because giving up
the same-handle read reopens the gap it closes. Protected (PPL) processes can
also refuse the query and are skipped.

When `collect_tree_validated` returns empty, nothing is killed. A raw-PID kill
of the root would risk a reused PID, and wouldn't reliably widen coverage, for
the reason above.

#### Logging skipped kills

The shared kill logs nothing. It returns each collected PID with a
`KillOutcome` (`Terminated`, `OpenFailed`, `Mismatch`, `Unreadable` or
`TerminateFailed`), in kill order, and returns nothing at all when the root's
identity couldn't be established. The in-process kill turns each skipped
process (`OpenFailed`, `Mismatch`, `Unreadable`), and an empty result, into a
line at `info` on `openjd.sessions` after the kill pass, so misfires in the
field can be diagnosed. The cross-user helper ignores the outcomes: on Windows its stderr is merged into the stdout
pipe that carries JSON responses, and the session's reader treats any line that
isn't JSON as a protocol error.

#### Clock adjustments

Creation times and the stamp are wall-clock, not monotonic, so the rules are
exact only while the clock moves forward. An NTP step-back, a manual change or
a VM resume between a parent's and its child's creation can make a true child
read older than its parent. One between a child's creation and the stamp can
make it read newer than the stamp. Either prunes the child's subtree, which is
an under-kill. The root's [stamp exemption](#root-identity) means a backward step
never stops the root itself from being killed.

#### Residual windows

Two narrow cases can still terminate a process that isn't ours. Both are left
for a rework that tracks the workload with a Job Object instead of walking PIDs,
which removes them structurally.

- **Interim holder of a dead PID.** Seeding an exited root and traversing
  unreadable intermediates follows recorded edges of PIDs that have been freed.
  Children of a process that held such a PID in the meantime pass validation if
  their creation times fall in `[exp, snapshot_time]`. The window is bounded and
  no wider than the walk without validation.
- **Unreadable but alive child of a reused parent PID.** If a recorded parent
  PID was freed and reassigned to our root, a process that denies the query and
  carries that stale parent becomes a child of the root. Because it is
  unreadable it skips the age check, and its own children can fall inside the
  window. Telling a dead PID (`OpenProcess` fails with
  `ERROR_INVALID_PARAMETER`) from a denied one (`ERROR_ACCESS_DENIED`) would
  close this, but needs a richer `creation_time` callback.

#### Shared implementation

The rules above live in two files under `src/helper/src/`, both compiled by the
helper and by `openjd-sessions`:

- `process_tree.rs` holds the walk, `collect_tree_validated`, and
  `process_identity_matches`. It uses only `std` and makes no Windows calls:
  callers supply the snapshot and a creation-time callback. So its unit tests
  run on every platform, and both crates include it under
  `cfg(any(windows, test))`.
- `process_tree_win.rs` holds the Windows calls around it: the snapshot and
  stamp, the creation-time read, `kill_process_checked` and `kill_process_tree`.
  Both crates include it under `cfg(windows)`. It reaches the walk as
  `super::process_tree`, so each crate declares the two modules side by side.

When each crate had its own copy, the PID-reuse fix reached only one of them.
The helper is a separate Cargo workspace (`Cargo.bundled.toml`) that `build.rs`
builds on its own, so neither crate can depend on the other. Like
`win32_locate.rs` with `win32_which.rs`, `openjd-sessions` includes the files
with `#[path]`, and the helper builds them as ordinary modules. This only works
while both manifests enable the `windows` crate features the files use
(`Win32_Foundation`, `Win32_System_Threading` and
`Win32_System_Diagnostics_ToolHelp`) on the same `windows` version, and while
the files reference nothing else from either crate.

## Windows Cross-User Execution

On Windows, cross-user subprocess execution uses `CreateProcessAsUserW` (when a logon
token is available) or `CreateProcessWithLogonW` (username + password). The
`win32.rs` module handles:

- Logon token acquisition via `LogonUserW`
- Environment block construction for the target user
- Stdin/stdout pipe creation with inheritable handles
- Process creation with `CREATE_NEW_PROCESS_GROUP` flag

### CreateEnvironmentBlock profile-unload race

`environment_for_user()` retries `CreateEnvironmentBlock` on transient
profile-unload-race errors. The API reads from the user's registry hive at
`HKEY_USERS\<SID>`; Windows unloads that hive asynchronously when the
profile's refcount drops to zero. Back-to-back logons for the same user can
race with an in-progress unload and surface as:

- `0x800703FA` `ERROR_KEY_DELETED` — "Illegal operation attempted on a
  registry key that has been marked for deletion" (the symptom observed in
  the cross-user integration tests).
- `0x80070005` `E_ACCESSDENIED` — documented by Microsoft as a related
  symptom of the same race.

Retries are bounded at 5 attempts with geometric backoff (20/40/80/160 ms,
worst-case ~300 ms total). Non-transient errors return immediately so real
failures aren't hidden. The upstream Python implementation has a first-hand
comment describing this same class of error in `_win32/_locate_executable.py`
but uses a different mitigation (forcing handle cleanup between calls).
