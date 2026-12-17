// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Async subprocess execution with real-time message streaming.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::action::ActionMessage;
use crate::action::ActionState;
use crate::action_filter::{ActionFilter, ActionMessageKind, ActionMessageValue};
use crate::error::SessionError;
use crate::logging::LogContent;
use crate::runner::CancelMethod;
use crate::session_user::SessionUser;
use std::sync::Arc;

/// Grace time to wait for `c.wait()` to reap the child when the stdout
/// read loop exited through a non-kill path (natural EOF, read error) or
/// after a `NotifyThenTerminate` cancellation where the process may still
/// be winding down gracefully in response to the notify signal. Used
/// when no terminate has been issued yet from inside the stdout-read
/// loop.
pub(crate) const STDOUT_GRACE_TIME: Duration = Duration::from_secs(5);

/// Grace time to wait for `c.wait()` to reap the child after we have
/// already issued `send_terminate` from inside the stdout-read loop
/// (timeout fired, urgent cancel with `time_limit=0`, or
/// `CancelMethod::Terminate`).
///
/// `send_terminate` resolves to SIGKILL on Unix and `TerminateProcess`
/// (via `kill_process_tree`) on Windows. In these cases the process
/// tree was killed at least `STDOUT_DRAIN_AFTER_KILL` (1s) ago — by
/// the time the drain deadline fires and we get here, `c.wait()`
/// should reap the already-dead child almost immediately. Two seconds
/// is a generous bound for runtime scheduling delay (especially on
/// loaded Windows CI) while still being much tighter than the 5s we
/// allow on graceful-exit paths.
///
/// A shorter bound here means the three "timeout should have fired
/// quickly" integration tests in `tests/test_session.rs` don't pick up
/// 3-4s of dead time on every run, which in turn means their 10s
/// assertion holds with comfortable margin on slow CI.
const STDOUT_GRACE_TIME_POST_TERMINATE: Duration = Duration::from_secs(2);

/// Grace time to drain stdout after sending a kill signal.
const STDOUT_DRAIN_AFTER_KILL: Duration = Duration::from_secs(1);

/// Maximum line length for stdout reading.
pub(crate) const LOG_LINE_MAX_LENGTH: usize = 64 * 1024;

/// How many bytes of one output line are kept while it is read: the rest of
/// the line is discarded as it arrives, so a process that writes without a
/// newline (a daemon's `\r` progress output, for the whole Session) does
/// not grow the buffer. Four more than `LOG_LINE_MAX_LENGTH`, so that the
/// line decoded and truncated to `LOG_LINE_MAX_LENGTH` is the same as if
/// all of it had been kept: a character cut at the end decodes past the
/// truncation point.
const LINE_READ_MAX_LENGTH: usize = LOG_LINE_MAX_LENGTH + 4;

/// Read one line into `buf` as `read_until(b'\n', ..)` does, keeping at
/// most `max` bytes of it and discarding the rest up to its newline, which
/// is kept. Returns the number of bytes read, 0 at the end of the output.
/// `discarding` records, across calls, that the line in `buf` reached
/// `max`. Cancel-safe in `select!` as `read_until` is: every byte consumed
/// is in `buf` or was discarded, and the state is in the caller's `buf`
/// and `discarding`.
///
/// The cross-user helper caps its lines too, in its own crate
/// (`helper/src/framer.rs`, `LineFramer` and `MAX_LINE_BYTES`). The two
/// keep the same 64 KB but cut differently: this path keeps
/// [`LINE_READ_MAX_LENGTH`] bytes and truncates the decoded line on a
/// character boundary ([`truncate_line`]), while the helper cuts the raw
/// bytes, so a character that straddles the cap is dropped here and
/// escaped there. `helper_framer_decode_matches_subprocess_decode` pins the
/// caps and that difference.
async fn read_line_capped<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    discarding: &mut bool,
    max: usize,
) -> std::io::Result<usize> {
    read_line_capped_upto(reader, buf, discarding, max, usize::MAX).await
}

/// As [`read_line_capped`], but consuming at most `limit` bytes: when the
/// limit comes before the newline, the part read so far is in `buf`
/// without one, and the call returns the bytes read (`discarding` keeps
/// its state for the rest of the line).
async fn read_line_capped_upto<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    discarding: &mut bool,
    max: usize,
    limit: usize,
) -> std::io::Result<usize> {
    let mut read = 0;
    loop {
        if read >= limit {
            return Ok(read);
        }
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            *discarding = false;
            return Ok(read);
        }
        let available = &available[..available.len().min(limit - read)];
        let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..=i], true),
            None => (available, false),
        };
        let used = chunk.len();
        if !*discarding {
            let room = max.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..room.min(used)]);
            *discarding = used > room;
        }
        if done && *discarding {
            buf.push(b'\n');
        }
        reader.consume(used);
        read += used;
        if done {
            *discarding = false;
            return Ok(read);
        }
    }
}

/// Truncate a line to at most `LOG_LINE_MAX_LENGTH` bytes on a valid UTF-8 char boundary.
pub(crate) fn truncate_line(line: &str) -> &str {
    if line.len() > LOG_LINE_MAX_LENGTH {
        &line[..line.floor_char_boundary(LOG_LINE_MAX_LENGTH)]
    } else {
        line
    }
}

/// Lowercase hex digits, indexed by nibble value.
const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

/// Decode subprocess output as UTF-8, escaping every byte that is not valid
/// UTF-8 as `\xNN` with lowercase hex.
///
/// This mirrors CPython's `bytes.decode("utf-8", errors="backslashreplace")`,
/// which `openjd-sessions-for-python` uses when reading subprocess output. A
/// subprocess can emit bytes that are not valid UTF-8, for example a Windows
/// DCC application writing its output in the system code page, such as Unreal
/// Engine emitting the cp1252 em dash `0x97`. Escaping those bytes rather than
/// replacing them with U+FFFD preserves the original byte values in the session
/// log, which helps identify the code page the subprocess is emitting.
///
/// Valid UTF-8, including multi-byte sequences, passes through unmodified, and a
/// borrowed string is returned without allocating when the whole input is
/// already valid.
pub(crate) fn decode_backslashreplace(bytes: &[u8]) -> Cow<'_, str> {
    // Fast path: the overwhelmingly common case is fully valid UTF-8, which
    // needs no allocation.
    if let Ok(valid) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(valid);
    }

    // `utf8_chunks` splits the input into (valid UTF-8 prefix, invalid byte
    // sequence) pairs, so the valid parts need no re-validation and the invalid
    // sequences are delimited exactly as UTF-8 validation defines them.
    // CPython escapes every byte of an undecodable sequence individually, so a
    // 3-byte invalid sequence becomes three `\xNN` escapes.
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for &byte in chunk.invalid() {
            out.push('\\');
            out.push('x');
            // Both indices are nibbles, so they are always < 16.
            out.push(HEX_DIGITS[(byte >> 4) as usize] as char);
            out.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
        }
    }
    Cow::Owned(out)
}

/// Result of running a subprocess action.
#[derive(Debug)]
#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub struct SubprocessResult {
    pub state: ActionState,
    pub exit_code: Option<i32>,
    pub stdout: String,
}

/// The state of an action that ended after its timeout fired or a cancel
/// was requested, or `None` when neither happened.
///
/// The same-user loop ([`run_subprocess`]) and the cross-user loop
/// (`cross_user_helper::run_via_helper`, for an `exited` response and for a
/// helper that exits without one) both classify through it. Timeout comes
/// before Canceled: a cancel that lands while a timed-out action is still
/// exiting doesn't relabel it.
pub(crate) fn stop_requested_state(timed_out: bool, cancel_requested: bool) -> Option<ActionState> {
    if timed_out {
        Some(ActionState::Timeout)
    } else if cancel_requested {
        Some(ActionState::Canceled)
    } else {
        None
    }
}

/// Configuration for running a subprocess.
pub struct SubprocessConfig {
    pub args: Vec<String>,
    pub env_vars: HashMap<String, Option<String>>,
    pub working_dir: Option<PathBuf>,
    pub timeout: Option<Duration>,
    pub user: Option<Arc<dyn SessionUser>>,
    pub cancel_method: CancelMethod,
    pub cancel_request_rx: Option<tokio::sync::watch::Receiver<Option<Duration>>>,
    /// Whether to accumulate all stdout into `SubprocessResult.stdout`.
    /// Intended for debugging only — production callers should leave this
    /// `false` and observe output through the real-time callback.
    /// Default is `false` — lines are still streamed through the filter and
    /// callback in real time, but the collected string stays empty.
    pub debug_collect_stdout: bool,
    /// Whether a `NOTIFY_THEN_TERMINATE` cancel writes `cancel_info.json`
    /// to `working_dir` before the notify signal (Template Schemas §5.3.2).
    /// `false` for a daemon's actions (RFC 0014, §4.6 item 8), which the
    /// Session's Tasks may be reading for their own cancelation.
    pub write_cancel_info: bool,
    /// When set, the process's id while it runs, so the caller can tell
    /// whether it has exited before this future has seen the exit (a
    /// Service's `onRun` driver deciding a verdict that came due with the
    /// exit, service-session.md), and so the Session can kill a daemon's
    /// process tree without the runtime (RFC 0014); the tree is killed if
    /// this future is dropped before the process has been waited for. See
    /// [`PidSlot`].
    pub pid_slot: Option<PidSlot>,
    /// The process is a daemon's action (RFC 0014), whose exit is watched
    /// on its own rather than inferred from the end of its output:
    /// - it may close its stdout and go on running, as a daemon that
    ///   redirects its output does: at the end of its output, the loop waits
    ///   for it, still honoring a cancel and the timeout, rather than give it
    ///   [`STDOUT_GRACE_TIME`] and kill it;
    /// - its exit is seen while a child it started still holds the output
    ///   open, and [`run_subprocess`] returns then: the lines already
    ///   waiting (see `READY_AT_EXIT_LINES`) are read as output
    ///   from before the exit, and the rest goes to a drain task (see
    ///   [`after_exit_drain`](Self::after_exit_drain)), whose lines are
    ///   logged but whose messages are not honored, except an
    ///   `openjd_redacted_env` (§4.6 item 2: nothing observed after the exit
    ///   makes it READY);
    /// - when it has exited, what is left of its process group is killed
    ///   (on POSIX), so a child it put in the background does not outlive
    ///   it.
    pub daemon_process: bool,
    /// With `daemon_process`: where the run puts the task that drains, for
    /// at most [`STDOUT_DRAIN_AFTER_KILL`], the output a child still holds
    /// open when the process exits (RFC 0014, a daemon's actions); without
    /// a slot the drain task runs on its own.
    /// [`run_subprocess`] returns at the daemon's exit, so every caller
    /// decides on the exit when it happens; the drain task only logs and
    /// redacts the lines it reads (Template Schemas §4.6 item 2: nothing
    /// read after the exit is honored, except that an
    /// `openjd_redacted_env` value is still redacted). The caller waits for
    /// it before it runs the action again, so the runs' lines do not
    /// interleave.
    pub after_exit_drain: Option<DrainSlot>,
}

/// See [`SubprocessConfig::after_exit_drain`].
pub(crate) type DrainSlot = std::sync::Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;

/// What is read, when a daemon's exit is seen, as output from before the
/// exit: the bytes that were written by then, those in the reader's buffer
/// and in the pipe (POSIX: `FIONREAD`), and of them at most
/// `READY_AT_EXIT_LINES` lines (enough for a default 64 KB pipe of
/// two-byte lines), ending at a newline: a line the counted bytes end
/// inside goes to the drain task whole. The cost is that the run's return,
/// and so every decision on the exit, waits for those lines to be filtered
/// and logged: well under a second for a full 64 KB pipe of two-byte lines
/// on a loaded host, bounded by the pipe's capacity and the line count. Each line is filtered and logged before the
/// run returns, so the line count bounds that work when a child has filled
/// the pipe with short lines; what is left, and what a child writes later,
/// goes to the drain task. Where the bytes in the pipe cannot be known,
/// only the lines already in the reader's buffer and in reads that
/// complete at once are taken, up to `READY_AT_EXIT_FALLBACK_LINES`.
const READY_AT_EXIT_LINES: usize = 65536;
/// See [`READY_AT_EXIT_LINES`].
const READY_AT_EXIT_FALLBACK_LINES: usize = 32;

/// The bytes waiting in the pipe `fd` reads from (`FIONREAD`), or `None`
/// when that cannot be known.
#[cfg(unix)]
fn pipe_bytes_waiting(fd: Option<std::os::fd::RawFd>) -> Option<usize> {
    let fd = fd?;
    let mut n: nix::libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int to the pointer, which is valid for
    // the call; `fd` is the read end of the child's stdout, owned by the
    // reader that is alive for this call.
    let r = unsafe { nix::libc::ioctl(fd, nix::libc::FIONREAD, &mut n) };
    (r == 0).then(|| usize::try_from(n).ok()).flatten()
}

/// Where [`run_subprocess`] records the id of the process it runs while it
/// runs, for a caller that must tell whether the process has exited before
/// `run_subprocess` has seen the exit ([`recorded_process_exited`]), or
/// that may have to kill the process tree synchronously: a Session cleaned
/// up or dropped with a daemon still running (RFC 0014).
pub(crate) type PidSlot = std::sync::Arc<std::sync::Mutex<PidState>>;

/// What a [`PidSlot`] holds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PidState {
    /// No process runs.
    #[default]
    Idle,
    /// This process runs, and has not been waited for.
    Running(i32),
    /// The owner killed the slot ([`terminate_recorded`]): a process
    /// recorded in it from now on is killed at once. A spawn that raced the
    /// kill therefore does not survive it.
    Killed,
    /// The process recorded last has been waited for, with this exit code
    /// (`None` when it was ended by a signal). Kept until another process
    /// is recorded, so a caller that asks after the run has reaped the
    /// process still learns that it exited ([`recorded_exit`]).
    Exited(Option<i32>),
}

fn lock_slot(slot: &PidSlot) -> std::sync::MutexGuard<'_, PidState> {
    slot.lock().unwrap_or_else(|p| p.into_inner())
}

/// Whether the process recorded in `slot` has exited, and its exit code if
/// it has (`Some(None)` when the code is not known: ended by a signal, or
/// reaped before the kernel was asked), without reaping it: a non-reaping
/// `waitid(WNOWAIT)` on POSIX, so `run_subprocess` still collects the exit.
/// For a decision that must know whether a daemon's action was still
/// running at the moment it is taken (RFC 0014), rather than infer it from
/// the order in which two events that are ready together are seen. A slot
/// whose process has been waited for keeps its exit ([`PidState::Exited`]),
/// and a recorded process the kernel no longer knows as a child (`ECHILD`:
/// reaped between the two reads) reads as exited, so once any caller has
/// seen the exit every later one does too. `None` when no process is
/// recorded (the cross-user helper path records none) or the slot was
/// killed. Unlike [`recorded_process_exited`], which a Service's driver
/// uses while its run is the only waiter.
pub(crate) fn recorded_exit(slot: &PidSlot) -> Option<Option<i32>> {
    let state = *lock_slot(slot);
    match state {
        PidState::Running(pid) => match wait_nowait(pid) {
            NoWait::Running => None,
            NoWait::Exited(code) => Some(code),
            NoWait::NoChild => Some(None),
        },
        PidState::Exited(code) => Some(code),
        PidState::Idle | PidState::Killed => None,
    }
}

/// Kill the process tree recorded in `slot`, if any, at once, and mark the
/// slot killed so that a process recorded later is killed too.
pub(crate) fn terminate_recorded(slot: &PidSlot) {
    let previous = std::mem::replace(&mut *lock_slot(slot), PidState::Killed);
    if let PidState::Running(pid) = previous {
        send_terminate(pid);
    }
}

/// Records a running process in a [`PidSlot`] and clears it when the run
/// ends. A slot already killed kills the process at once. Dropped before
/// [`PidGuard::finished`] — the run's future was dropped with the process
/// still running — it leaves the slot `Idle`, and for a daemon process
/// ([`SubprocessConfig::daemon_process`]) it kills the process tree: a
/// Service's `onRun` is left running, as a dropped `ServiceSession`
/// documents.
struct PidGuard {
    slot: Option<PidSlot>,
    kill_on_drop: bool,
}

impl PidGuard {
    #[cfg(test)]
    fn new(slot: Option<PidSlot>, pid: i32) -> Self {
        Self::with_kill_on_drop(slot, pid, true)
    }

    fn with_kill_on_drop(slot: Option<PidSlot>, pid: i32, kill_on_drop: bool) -> Self {
        if let Some(slot) = &slot {
            let mut state = lock_slot(slot);
            if *state == PidState::Killed {
                drop(state);
                send_terminate(pid);
            } else {
                *state = PidState::Running(pid);
            }
        }
        Self { slot, kill_on_drop }
    }

    /// The process has been waited for, and exited with `code`: nothing to
    /// kill, and the slot keeps the exit ([`PidState::Exited`]).
    fn finished(mut self, code: Option<i32>) {
        if let Some(slot) = self.slot.take() {
            let mut state = lock_slot(&slot);
            if matches!(*state, PidState::Running(_)) {
                *state = PidState::Exited(code);
            }
        }
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            let mut state = lock_slot(slot);
            if let PidState::Running(pid) = *state {
                *state = PidState::Idle;
                drop(state);
                if self.kill_on_drop {
                    send_terminate(pid);
                }
            }
        }
    }
}

/// Whether the process recorded in `slot` has exited, without waiting for
/// it: the exit is left for [`run_subprocess`] to collect. `false` when no
/// process is recorded. On POSIX a non-reaping `waitid(WNOWAIT)`. On
/// Windows the process's exit code: an exit with code 259 (`STILL_ACTIVE`)
/// reads as running, and a process that cannot be opened or queried reads
/// as exited.
pub(crate) fn recorded_process_exited(slot: &PidSlot) -> bool {
    match *lock_slot(slot) {
        PidState::Running(pid) => process_exited(pid),
        PidState::Exited(_) => true,
        PidState::Idle | PidState::Killed => false,
    }
}

/// What the kernel says of a recorded child, asked without reaping it
/// (`platform::wait_nowait`).
pub(crate) enum NoWait {
    /// It runs.
    Running,
    /// It has exited, with this exit code (`None` when ended by a signal,
    /// or not known on this platform).
    Exited(Option<i32>),
    /// The kernel knows no such child: it has been reaped.
    NoChild,
}

// ---------------------------------------------------------------------------
// Platform-specific signal / process-group helpers
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod platform {
    use super::*;

    /// Send SIGTERM to the process group.
    pub fn notify_process_group(pgid: i32) -> Result<(), std::io::Error> {
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGTERM,
        )
        .map_err(std::io::Error::other)
    }

    /// Send SIGKILL to the process group.
    pub fn terminate_process_group(pgid: i32) -> Result<(), std::io::Error> {
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        )
        .map_err(std::io::Error::other)
    }

    /// Send SIGKILL to the process group.
    pub fn send_terminate(pid: i32) {
        let _ = terminate_process_group(pid);
    }

    /// Whether child `pid` has exited, without reaping it. An error (no
    /// such child) reads as running: a recorded process is waited for only
    /// by `run_subprocess`, which marks the slot before it returns.
    pub fn process_exited(pid: i32) -> bool {
        matches!(wait_nowait(pid), NoWait::Exited(_))
    }

    /// Ask the kernel whether child `pid` has exited, without reaping it.
    pub fn wait_nowait(pid: i32) -> NoWait {
        let Ok(id) = nix::libc::id_t::try_from(pid) else {
            return NoWait::Running;
        };
        // SAFETY: `info` is a zeroed, writable `siginfo_t`; `waitid` writes
        // it and reads nothing else. WNOWAIT leaves the child waitable, so
        // the run's own wait still collects it.
        unsafe {
            let mut info: nix::libc::siginfo_t = std::mem::zeroed();
            let rc = nix::libc::waitid(
                nix::libc::P_PID,
                id,
                &mut info,
                nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
            );
            if rc != 0 {
                return NoWait::NoChild;
            }
            // WNOHANG with no exited child leaves `info` zeroed.
            if info.si_signo == 0 {
                return NoWait::Running;
            }
            let code = (info.si_code == nix::libc::CLD_EXITED).then(|| info.si_status());
            NoWait::Exited(code)
        }
    }

    /// Send SIGTERM to the process group.
    pub fn send_notify(pid: i32) {
        let _ = notify_process_group(pid);
    }

    /// Spawn a delayed SIGKILL after a grace period.
    pub fn spawn_delayed_terminate(pid: i32, delay: Duration) {
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = terminate_process_group(pid);
        });
    }

    /// Configure the Command for POSIX: setsid + dup2 stderr→stdout via pre_exec.
    ///
    /// Returns `None` — on POSIX the merge happens in the child via dup2,
    /// so the caller reads from `child.stdout` as normal.
    ///
    /// # Safety
    /// Calls `pre_exec` which runs in the forked child before exec.
    pub unsafe fn configure_command(
        cmd: &mut Command,
        use_setsid: bool,
    ) -> Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
        cmd.pre_exec(move || {
            // Redirect stderr to stdout so output ordering is preserved
            if nix::libc::dup2(1, 2) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if use_setsid {
                nix::libc::setsid();
            }
            Ok(())
        });
        None
    }
}

#[cfg(windows)]
mod platform {
    use super::*;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, CREATE_NEW_PROCESS_GROUP, PROCESS_QUERY_INFORMATION,
    };

    /// Send CTRL_BREAK_EVENT to a process group for graceful cancellation.
    ///
    /// Mirrors Python's `_signal_win_subprocess.py`: detach from current console,
    /// attach to the target's console, send CTRL_BREAK, then re-attach to our own.
    ///
    /// Note: When running as a Windows service (Session 0), console manipulation
    /// doesn't work reliably. In that case we return false so the caller falls
    /// back to terminate (immediate kill).
    fn send_ctrl_break(pid: u32) -> bool {
        use windows::Win32::System::Console::{
            AttachConsole, FreeConsole, GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT,
        };

        // Console APIs don't work from Session 0 (Windows services).
        // Fall back to terminate for reliable cancellation.
        if crate::win32::is_session_zero() {
            log::info!(target: "openjd.sessions", "Running in Session 0, skipping CTRL_BREAK (will fall back to terminate)");
            return false;
        }

        unsafe {
            // Detach from our console
            let _ = FreeConsole();
            // Attach to the target process's console
            if AttachConsole(pid).is_err() {
                // Re-attach to parent if we can't attach to target
                let _ = AttachConsole(u32::MAX); // ATTACH_PARENT_PROCESS
                return false;
            }
            let ok = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid).is_ok();
            // Detach from target and re-attach to parent
            let _ = FreeConsole();
            let _ = AttachConsole(u32::MAX);
            ok
        }
    }

    /// Whether process `pid` has exited, without waiting for it.
    pub fn process_exited(pid: i32) -> bool {
        u32::try_from(pid).is_ok_and(|pid| !is_process_alive(pid))
    }

    /// As on POSIX; the exit code is not read here.
    pub fn wait_nowait(pid: i32) -> NoWait {
        if process_exited(pid) {
            NoWait::Exited(None)
        } else {
            NoWait::Running
        }
    }

    /// Check if a process is still alive.
    fn is_process_alive(pid: u32) -> bool {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_INFORMATION, false, pid);
            if let Ok(h) = handle {
                let mut code = 0u32;
                let _ = GetExitCodeProcess(h, &mut code);
                let _ = CloseHandle(h);
                code == STILL_ACTIVE.0 as u32
            } else {
                false
            }
        }
    }

    /// Kill a process tree with the shared PID-reuse-safe kill, logging each
    /// skipped kill and an empty tree. `expected_root_ct` is the pinned root
    /// identity, if any. See specs/sessions/subprocess.md § Process Tree
    /// Killing and § Logging skipped kills.
    fn kill_process_tree(root_pid: u32, expected_root_ct: Option<u64>) {
        let outcomes = super::process_tree_win::kill_process_tree(root_pid, expected_root_ct);
        if outcomes.is_empty() {
            log::info!(target: "openjd.sessions", "Not terminating tree for pid {root_pid}: root identity could not be established (process exited or protected), skipping kill");
            return;
        }
        for (pid, outcome) in outcomes {
            let reason = match outcome {
                KillOutcome::Terminated | KillOutcome::TerminateFailed => continue,
                KillOutcome::OpenFailed => "could not read creation time (open failed), PID likely reused or process exited",
                KillOutcome::Mismatch => "creation time mismatch, PID likely reused",
                KillOutcome::Unreadable => "could not read creation time",
            };
            log::info!(target: "openjd.sessions", "Not terminating pid {pid}: {reason}");
        }
    }

    /// Terminate: kill the entire process tree.
    pub fn send_terminate(pid: i32) {
        // The caller's live `Child` pins the root's PID, so pass no identity.
        kill_process_tree(pid as u32, None);
    }

    /// Notify: send CTRL_BREAK_EVENT for graceful shutdown.
    pub fn send_notify(pid: i32) {
        if !send_ctrl_break(pid as u32) {
            log::warn!(target: "openjd.sessions", "Failed to send CTRL_BREAK to pid {pid}, falling back to terminate");
            send_terminate(pid);
        }
    }

    /// Delayed terminate: kill the process tree after a grace period.
    ///
    /// Reads the root's creation time now, while the caller's live `Child`
    /// pins the PID, and passes it to the kill as the pinned identity. See
    /// specs/sessions/subprocess.md § Root identity.
    pub fn spawn_delayed_terminate(pid: i32, delay: Duration) {
        let root_identity = super::process_tree_win::process_creation_time(pid as u32);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            match root_identity {
                Some(ct) => {
                    // collect_tree_validated re-reads the root and walks
                    // nothing unless it still reports `ct`.
                    kill_process_tree(pid as u32, Some(ct));
                }
                None => {
                    // The held `Child` keeps the creation time readable, so
                    // `None` means the query was denied. With nothing to pin,
                    // don't walk the tree.
                    log::warn!(target: "openjd.sessions", "Delayed terminate for pid {pid}: root creation time could not be queried at schedule time (access denied?); no identity to validate against, so the tree will not be walked after the grace period");
                }
            }
        });
    }

    /// Configure the Command for Windows: CREATE_NEW_PROCESS_GROUP + merge stderr into stdout.
    ///
    /// Creates a single OS pipe and sets both stdout and stderr to the write end,
    /// mirroring POSIX `dup2(1, 2)`. Returns the read end as an async reader.
    ///
    /// # Safety
    /// This function is safe on Windows (no pre_exec).
    pub unsafe fn configure_command(
        cmd: &mut Command,
        _use_setsid: bool,
    ) -> Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows::Win32::Security::SECURITY_ATTRIBUTES;
        use windows::Win32::System::Pipes::CreatePipe;

        // CREATE_NEW_PROCESS_GROUP is required for CTRL_BREAK_EVENT to work
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP.0);

        // Create an anonymous pipe: read_handle for us, write_handle for the child
        let mut read_handle = HANDLE::default();
        let mut write_handle = HANDLE::default();
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            bInheritHandle: true.into(),
            lpSecurityDescriptor: std::ptr::null_mut(),
        };
        if CreatePipe(&mut read_handle, &mut write_handle, Some(&sa), 0).is_err() {
            // Fall back to separate pipes
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            return None;
        }

        // Convert write handle to Stdio for the child process.
        // We need two copies: one for stdout, one for stderr.
        let write_owned = OwnedHandle::from_raw_handle(write_handle.0);
        let write_stdio_stdout = std::process::Stdio::from(write_owned);

        // Duplicate the write handle for stderr
        use windows::Win32::Foundation::DuplicateHandle;
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut write_handle_dup = HANDLE::default();
        let current_process = GetCurrentProcess();
        if DuplicateHandle(
            current_process,
            write_handle,
            current_process,
            &mut write_handle_dup,
            0,
            true, // bInheritHandle
            windows::Win32::Foundation::DUPLICATE_SAME_ACCESS,
        )
        .is_err()
        {
            // Fall back: just use the one handle for stdout, pipe stderr separately
            cmd.stdout(write_stdio_stdout);
            cmd.stderr(std::process::Stdio::piped());
            let read_owned = OwnedHandle::from_raw_handle(read_handle.0);
            let read_std: std::fs::File = std::fs::File::from(read_owned);
            let read_tokio = tokio::fs::File::from_std(read_std);
            return Some(Box::new(read_tokio));
        }
        let write_owned_dup = OwnedHandle::from_raw_handle(write_handle_dup.0);
        let write_stdio_stderr = std::process::Stdio::from(write_owned_dup);

        cmd.stdout(write_stdio_stdout);
        cmd.stderr(write_stdio_stderr);

        // Convert read handle to an async reader
        let read_owned = OwnedHandle::from_raw_handle(read_handle.0);
        let read_std: std::fs::File = std::fs::File::from(read_owned);
        let read_tokio = tokio::fs::File::from_std(read_std);
        Some(Box::new(read_tokio))
    }
}

use platform::*;

// The PID-reuse-safe tree walk, shared with the cross-user helper. See
// specs/sessions/subprocess.md § Shared implementation.
#[cfg(any(windows, test))]
#[path = "helper/src/process_tree.rs"]
mod process_tree;
// Its Windows calls, also shared with the helper.
#[cfg(windows)]
#[path = "helper/src/process_tree_win.rs"]
mod process_tree_win;
#[cfg(windows)]
use process_tree_win::KillOutcome;

/// Write cancel_info.json to the working directory as required by the OpenJD spec
/// for NotifyThenTerminate cancelation.
fn write_cancel_info(working_dir: &Path, terminate_delay: Duration) {
    let notify_end = std::time::SystemTime::now() + terminate_delay;
    let secs = notify_end
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Format as ISO 8601 UTC
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    let total_days = secs / 86400;
    // Simple date calculation from days since epoch
    let (y, mo, d) = days_to_ymd(total_days);
    let timestamp = format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z");
    let info = serde_json::json!({ "NotifyEnd": timestamp });
    let path = working_dir.join("cancel_info.json");
    let _ = std::fs::write(&path, serde_json::to_string(&info).unwrap_or_default());
}

/// Convert days since Unix epoch to (year, month, day).
fn days_to_ymd(total_days: u64) -> (u64, u64, u64) {
    // Algorithm from http://howardhinnant.github.io/date_algorithms.html
    let z = total_days + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Format a command argument list for logging, applying redaction for any
/// `openjd_redacted_env:` tokens that may appear in the arguments.
pub(crate) fn format_command_for_log(args: &[String]) -> String {
    let joined =
        shlex::try_join(args.iter().map(|s| s.as_str())).unwrap_or_else(|_| args.join(" "));
    crate::action_filter::redact_openjd_redacted_env_requests(&joined)
}

/// Run a subprocess asynchronously with real-time stdout streaming through an ActionFilter.
///
/// Spawns the process with merged environment variables, streams stdout line-by-line
/// through the ActionFilter, supports cancellation and timeout, uses process groups
/// (setsid) for proper signal delivery, and handles stdout grace time for detached
/// grandchild processes.
///
/// Parsed `ActionMessage` values are sent through `message_tx` in real-time as
/// stdout lines are processed.
pub async fn run_subprocess(
    config: SubprocessConfig,
    filter: &mut ActionFilter,
    session_id: &str,
    message_tx: mpsc::UnboundedSender<ActionMessage>,
    cancel_token: CancellationToken,
) -> Result<SubprocessResult, SessionError> {
    let args = &config.args;
    if args.is_empty() {
        return Err(SessionError::Runtime("No command specified".into()));
    }
    // Attribute every record about this action to it when it runs
    // concurrently with another action (Template Schemas §9.7.1 rule 3);
    // `None` otherwise.
    let action_tag: Option<String> = filter.action_tag().map(str::to_string);
    let session_tag: Option<String> = filter.session_tag().map(str::to_string);
    let tag = crate::logging::LogTag {
        session: session_tag.as_deref(),
        action: action_tag.as_deref(),
    };

    // Cross-user execution must go through the helper binary.
    if config.user.as_deref().is_some_and(|u| !u.is_process_user()) {
        return Err(SessionError::Runtime(
            "Cross-user subprocess execution requires the helper binary. \
             Use run_via_helper instead of run_subprocess for cross-user actions."
                .into(),
        ));
    }

    // Windows: resolve the command to an absolute path with canonical
    // search semantics (PATHEXT-aware, working_dir first, action PATH) so
    // the spawn below cannot fall back to CreateProcessW's legacy search.
    // See win32_locate.rs. Mirrors Python's locate_windows_executable call
    // in _runner_base.py.
    #[cfg(windows)]
    let args = &{
        let wd = config
            .working_dir
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        crate::win32_locate::locate_windows_executable(args, Some(&config.env_vars), &wd).map_err(
            |msg| {
                crate::session_tagged_log!(
                    info,
                    session_id,
                    tag,
                    LogContent::EXCEPTION_INFO | LogContent::PROCESS_CONTROL,
                    "{}",
                    msg
                );
                SessionError::SubprocessStart {
                    command: args[0].clone(),
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, msg),
                }
            },
        )?
    };

    // Build merged environment
    let mut merged: HashMap<String, String> = std::env::vars().collect();
    for (k, v) in &config.env_vars {
        match v {
            Some(val) => {
                merged.insert(k.clone(), val.clone());
            }
            None => {
                merged.remove(k);
            }
        }
    }

    // Log the command line (redacting any openjd_redacted_env tokens)
    crate::session_tagged_log!(
        info,
        session_id,
        tag,
        LogContent::FILE_PATH | LogContent::PROCESS_CONTROL,
        "Running command {}",
        format_command_for_log(args)
    );

    // Spawn the process via tokio::process::Command (same-user only;
    // cross-user was rejected above). Nothing non-`Send` is held across an
    // await here, so this future can be `tokio::spawn`ed — the Service
    // Session runtime relies on that to run a Service's `onRun` in the
    // background (RFC 0009).

    #[cfg(unix)]
    let stdout_fd: Option<std::os::fd::RawFd>;
    #[allow(unused_mut)]
    let (mut child, pid, stdout_for_reading): (
        Option<tokio::process::Child>,
        i32,
        Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>,
    ) = {
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..]);
        cmd.env_clear();
        for (k, v) in &merged {
            cmd.env(k, v);
        }
        if let Some(dir) = &config.working_dir {
            cmd.current_dir(dir);
        }
        let merged_reader = unsafe { configure_command(&mut cmd, true) };
        if merged_reader.is_none() {
            cmd.stdout(std::process::Stdio::piped());
        }
        let mut c = cmd.spawn().map_err(|e| {
            crate::session_tagged_log!(
                info,
                session_id,
                tag,
                LogContent::EXCEPTION_INFO | LogContent::PROCESS_CONTROL,
                "Process failed to start: '{}': {}",
                args[0],
                e
            );
            SessionError::SubprocessStart {
                command: args[0].clone(),
                source: e,
            }
        })?;
        let p = c.id().unwrap_or(0) as i32;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            stdout_fd = c.stdout.as_ref().map(|s| s.as_raw_fd());
        }
        let stdout = merged_reader.or_else(|| {
            c.stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)
        });
        (Some(c), p, stdout)
    };
    let pid_guard =
        PidGuard::with_kill_on_drop(config.pid_slot.clone(), pid, config.daemon_process);

    crate::session_tagged_log!(
        info,
        session_id,
        tag,
        LogContent::PROCESS_CONTROL,
        "Command started as pid: {}",
        pid
    );
    crate::session_tagged_log!(
        info,
        session_id,
        tag,
        LogContent::BANNER | LogContent::COMMAND_OUTPUT,
        "Output:"
    );

    // Read merged stdout+stderr from the child
    let mut cancel_requested = false;
    let mut timed_out = false;
    // True once we've issued `send_terminate` on the process tree from
    // inside the stdout read loop (timeout path, urgent cancel, or
    // `CancelMethod::Terminate`). `send_terminate` is the crate's
    // platform-agnostic "kill now" — SIGKILL on Unix, `TerminateProcess`
    // via `kill_process_tree` on Windows.
    //
    // Stays false for `NotifyThenTerminate` cancel — there the terminate
    // is only scheduled (via `spawn_delayed_terminate`), so the process
    // may still be winding down gracefully in response to the notify
    // signal when the loop exits and needs the longer `STDOUT_GRACE_TIME`
    // on the final `c.wait()`.
    let mut terminate_sent = false;
    let mut stdout_collected = String::new();
    let mut saw_fail = false;
    // With `daemon_process`: the output ended and the loop now waits for
    // the process itself, whose exit status it records.
    let mut stdout_closed = false;
    // The process has been waited for inside the loop, with this exit
    // status: a daemon's at any time, another action's after a cancel.
    let mut daemon_exit: Option<Option<std::process::ExitStatus>> = None;
    // The cancel's time limit, watched after the first cancel so that a
    // later, shorter one (an urgent cancel) still applies.
    let mut cancel_limit_rx = config.cancel_request_rx.clone();
    // When the drain of the remaining output ends, once one is due: after a
    // cancel, a timeout, or the exit of a daemon or a canceled action. A
    // later event can only bring it forward.
    let mut drain_at: Option<tokio::time::Instant> = None;

    if let Some(stdout) = stdout_for_reading {
        let mut reader = BufReader::new(stdout);
        let mut line_buf = Vec::new();
        let mut discarding = false;

        // Create timeout future once, pin it for reuse across loop iterations
        let timeout_fut = async {
            match config.timeout {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(timeout_fut);

        // Grace period for stdout to drain after process termination.
        // On Windows, killed processes (especially MSYS2 sh.exe) may leave
        // inherited pipe handles open in orphaned child processes, preventing
        // EOF. This deadline ensures we don't hang forever.
        let drain_deadline = tokio::time::sleep(Duration::MAX);
        tokio::pin!(drain_deadline);

        loop {
            tokio::select! {
                biased;

                // A daemon's run ends at its exit (below), never by a drain.
                _ = &mut drain_deadline, if drain_at.is_some() && !config.daemon_process => {
                    crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL,
                        "Stdout drain grace period expired, stopping read loop");
                    break;
                }

                _ = cancel_token.cancelled(), if !cancel_requested => {
                    cancel_requested = true;
                    let time_limit = cancel_limit_rx.as_mut()
                        .and_then(|rx| *rx.borrow_and_update());
                    // The output is drained for STDOUT_DRAIN_AFTER_KILL
                    // after the kill: after the notify period, for
                    // NOTIFY_THEN_TERMINATE (Template Schemas §5.3.2: the
                    // process has the whole period to exit).
                    let notify_period = match (&config.cancel_method, time_limit) {
                        (_, Some(limit)) if limit.is_zero() => Duration::ZERO,
                        (CancelMethod::NotifyThenTerminate { terminate_delay }, limit) => {
                            limit.map_or(*terminate_delay, |l| l.min(*terminate_delay))
                        }
                        (CancelMethod::Terminate, _) => Duration::ZERO,
                    };
                    let at = tokio::time::Instant::now() + notify_period + STDOUT_DRAIN_AFTER_KILL;
                    drain_at = Some(at);
                    drain_deadline.as_mut().reset(at);

                    match (&config.cancel_method, time_limit) {
                        (_, Some(limit)) if limit.is_zero() => {
                            crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Urgent cancel (time_limit=0), sending SIGKILL to process group {}", pid);
                            send_terminate(pid);
                            terminate_sent = true;
                        }
                        (CancelMethod::Terminate, _) => {
                            crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Sending SIGKILL to process group {}", pid);
                            send_terminate(pid);
                            terminate_sent = true;
                        }
                        (CancelMethod::NotifyThenTerminate { terminate_delay }, _) => {
                            let delay = match time_limit {
                                Some(limit) => limit.min(*terminate_delay),
                                None => *terminate_delay,
                            };
                            if let Some(dir) = config.working_dir.as_ref().filter(|_| config.write_cancel_info) {
                                write_cancel_info(dir, delay);
                            }
                            crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Sending SIGTERM to process group {} (grace period: {:?})", pid, delay);
                            send_notify(pid);
                            spawn_delayed_terminate(pid, delay);
                            // Deliberately do NOT set terminate_sent here —
                            // the terminate is only scheduled (via
                            // `spawn_delayed_terminate`), not yet delivered.
                            // The process may still be exiting gracefully in
                            // response to the notify signal, and the final
                            // `c.wait()` should get the longer
                            // `STDOUT_GRACE_TIME`.
                        }
                    }
                }

                // A later cancel with a shorter time limit than the notify
                // period left (Session::cancel_action's urgent cancel).
                changed = async {
                    match cancel_limit_rx.as_mut() {
                        Some(rx) => rx.changed().await.is_ok(),
                        None => false,
                    }
                }, if cancel_requested && !terminate_sent && cancel_limit_rx.is_some() => {
                    let limit = if changed {
                        cancel_limit_rx.as_mut().and_then(|rx| *rx.borrow_and_update())
                    } else {
                        // The sender is gone: no later cancel can come.
                        cancel_limit_rx = None;
                        None
                    };
                    if let Some(limit) = limit {
                        let at = tokio::time::Instant::now() + limit + STDOUT_DRAIN_AFTER_KILL;
                        if drain_at.is_none_or(|current| at < current) {
                            if limit.is_zero() {
                                crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Urgent cancel (time_limit=0), sending SIGKILL to process group {}", pid);
                                send_terminate(pid);
                                terminate_sent = true;
                            } else {
                                crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Cancel time limit shortened to {:?}", limit);
                                spawn_delayed_terminate(pid, limit);
                            }
                            drain_at = Some(at);
                            drain_deadline.as_mut().reset(at);
                        }
                    }
                }

                _ = &mut timeout_fut, if !cancel_requested && !timed_out => {
                    timed_out = true;
                    cancel_requested = true;
                    let at = tokio::time::Instant::now() + STDOUT_DRAIN_AFTER_KILL;
                    drain_at = Some(at);
                    drain_deadline.as_mut().reset(at);
                    crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Action timed out, sending SIGKILL to process group");
                    send_terminate(pid);
                    terminate_sent = true;
                }

                status = async {
                    match child.as_mut() {
                        Some(c) => c.wait().await.ok(),
                        None => None,
                    }
                }, if (config.daemon_process || cancel_requested) && daemon_exit.is_none() => {
                    daemon_exit = Some(status);
                    // A child a daemon left in the background would outlive
                    // it, holding its output and its ports.
                    #[cfg(unix)]
                    if config.daemon_process {
                        send_terminate(pid);
                    }
                    if stdout_closed {
                        break;
                    }
                    if config.daemon_process {
                        // The run ends at the daemon's exit. The lines
                        // already waiting were written before it was seen,
                        // and count as before the exit; what a child writes
                        // later goes to the drain task.
                        #[cfg(unix)]
                        let in_pipe = pipe_bytes_waiting(stdout_fd);
                        #[cfg(not(unix))]
                        let in_pipe: Option<usize> = None;
                        let (mut budget, mut lines) = match in_pipe {
                            Some(n) => (reader.buffer().len().saturating_add(n), READY_AT_EXIT_LINES),
                            None => (usize::MAX, READY_AT_EXIT_FALLBACK_LINES),
                        };
                        while budget > 0 && lines > 0 {
                            // The bytes counted are already there, so each
                            // read completes at once; `unconstrained` keeps
                            // the task's cooperative budget from cutting it
                            // short.
                            let read = tokio::task::unconstrained(read_line_capped_upto(&mut reader, &mut line_buf, &mut discarding, LINE_READ_MAX_LENGTH, budget));
                            match futures_util::FutureExt::now_or_never(read) {
                                Some(Ok(0)) | Some(Err(_)) => {
                                    stdout_closed = true;
                                    break;
                                }
                                Some(Ok(n)) => {
                                    let at_limit = n >= budget;
                                    budget = budget.saturating_sub(n);
                                    // A line the counted bytes end inside
                                    // is left whole for the drain, so it is
                                    // never filtered as two lines (a value
                                    // to redact split in two would leak its
                                    // second part).
                                    if at_limit && line_buf.last() != Some(&b'\n') {
                                        break;
                                    }
                                    lines -= 1;
                                    emit_line(&mut line_buf, filter, session_id, tag, &message_tx, &mut saw_fail, config.debug_collect_stdout.then_some(&mut stdout_collected));
                                }
                                None => break,
                            }
                        }
                        if !stdout_closed {
                            let drain = tokio::spawn(drain_after_exit(
                                reader,
                                std::mem::take(&mut line_buf),
                                discarding,
                                filter.fork(),
                                session_id.to_string(),
                            ));
                            // Without a slot the drain runs on its own; it
                            // ends within STDOUT_DRAIN_AFTER_KILL.
                            if let Some(slot) = &config.after_exit_drain {
                                *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(drain);
                            }
                        }
                        break;
                    }
                    // The rest of the output is drained for a short time,
                    // however long the cancel's notify period was.
                    let at = tokio::time::Instant::now() + STDOUT_DRAIN_AFTER_KILL;
                    if drain_at.is_none_or(|current| at < current) {
                        drain_at = Some(at);
                        drain_deadline.as_mut().reset(at);
                    }
                }

                n = read_line_capped(&mut reader, &mut line_buf, &mut discarding, LINE_READ_MAX_LENGTH), if !stdout_closed => {
                    match n {
                        // A daemon's output may end long before it does; a
                        // canceled action's, before its notify period has.
                        Ok(0) | Err(_) if (config.daemon_process || cancel_requested) && daemon_exit.is_none() => {
                            crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL,
                                "Output closed; waiting for the process to exit");
                            stdout_closed = true;
                        }
                        Ok(0) => break, // EOF
                        Ok(_) => {
                            emit_line(&mut line_buf, filter, session_id, tag, &message_tx, &mut saw_fail, config.debug_collect_stdout.then_some(&mut stdout_collected));
                            // A line read from the reader's buffer does not
                            // touch the pipe, so it costs no cooperative
                            // budget: charge it here, so an action that
                            // floods its output yields to the runtime's
                            // timers, process reaping and other actions.
                            tokio::task::consume_budget().await;
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }

    // Wait for process to exit
    let exit_status = if let Some(status) = daemon_exit {
        status
    } else if let Some(ref mut c) = child {
        // If we already issued `send_terminate` from inside the read loop
        // (timeout, urgent cancel, or Terminate cancel), the child should
        // be dead and `c.wait()` just needs to reap it — a short bound
        // is plenty. Otherwise give the full 5s to accommodate graceful
        // shutdown (natural EOF or `NotifyThenTerminate`).
        let grace = if terminate_sent {
            STDOUT_GRACE_TIME_POST_TERMINATE
        } else {
            STDOUT_GRACE_TIME
        };
        match tokio::time::timeout(grace, c.wait()).await {
            Ok(Ok(s)) => Some(s),
            Ok(Err(_)) => {
                send_terminate(pid);
                None
            }
            Err(_) => {
                send_terminate(pid);
                c.wait().await.ok()
            }
        }
    } else {
        // Unreachable in practice: the spawn block above always yields a
        // child (cross-user execution was rejected before it).
        None
    };
    pid_guard.finished(exit_status.and_then(|s| s.code()));

    let exit_code = exit_status.and_then(|s| s.code());
    crate::session_tagged_log!(
        info,
        session_id,
        tag,
        LogContent::PROCESS_CONTROL,
        "Process exit code: {}",
        exit_code.map_or("N/A".to_string(), |c| c.to_string())
    );

    let state = if let Some(state) =
        stop_requested_state(timed_out, cancel_requested || cancel_token.is_cancelled())
    {
        state
    } else if saw_fail {
        ActionState::Failed
    } else if exit_status.is_some_and(|s| s.success()) {
        ActionState::Success
    } else {
        ActionState::Failed
    };

    Ok(SubprocessResult {
        state,
        exit_code,
        stdout: stdout_collected,
    })
}

/// Handle one line the read loop has read into `line_buf`: strip its line
/// ending, decode and truncate it, filter it (messages go to `message_tx`),
/// log it, and collect it when `collected` is given. Clears `line_buf`.
fn emit_line(
    line_buf: &mut Vec<u8>,
    filter: &mut ActionFilter,
    session_id: &str,
    tag: crate::logging::LogTag<'_>,
    message_tx: &mpsc::UnboundedSender<ActionMessage>,
    saw_fail: &mut bool,
    collected: Option<&mut String>,
) {
    // Strip trailing newline (and \r on Windows)
    if line_buf.last() == Some(&b'\n') {
        line_buf.pop();
    }
    if line_buf.last() == Some(&b'\r') {
        line_buf.pop();
    }
    let line = decode_backslashreplace(line_buf);
    let line = truncate_line(&line).to_string();
    line_buf.clear();
    let (display, pass_through) = process_line(&line, filter, session_id, message_tx, saw_fail);
    if pass_through && filter.min_log_level() <= 20 {
        crate::session_tagged_log!(
            info,
            session_id,
            tag,
            LogContent::COMMAND_OUTPUT,
            "{}",
            display
        );
    }
    if let Some(collected) = collected {
        collected.push_str(&display);
        collected.push('\n');
    }
}

/// Read what a daemon's output still carries after its exit, for at most
/// [`STDOUT_DRAIN_AFTER_KILL`] (see [`SubprocessConfig::after_exit_drain`]):
/// each line is filtered (so it is redacted) and logged under the action's
/// tags, and the only message honored is `openjd_redacted_env`, whose value
/// goes on the Session's live list of values to redact, which `filter`
/// holds. `line_buf` and `discarding` are the read loop's partial line.
async fn drain_after_exit<R: tokio::io::AsyncRead + Unpin>(
    mut reader: BufReader<R>,
    mut line_buf: Vec<u8>,
    mut discarding: bool,
    mut filter: ActionFilter,
    session_id: String,
) {
    let action_tag = filter.action_tag().map(str::to_string);
    let session_tag = filter.session_tag().map(str::to_string);
    let tag = crate::logging::LogTag {
        session: session_tag.as_deref(),
        action: action_tag.as_deref(),
    };
    let (message_tx, mut message_rx) = mpsc::unbounded_channel::<ActionMessage>();
    let deadline = tokio::time::sleep(STDOUT_DRAIN_AFTER_KILL);
    tokio::pin!(deadline);
    let mut emit = |line_buf: &mut Vec<u8>, filter: &mut ActionFilter| {
        let mut saw_fail = false;
        emit_line(
            line_buf,
            filter,
            &session_id,
            tag,
            &message_tx,
            &mut saw_fail,
            None,
        );
        while let Ok(msg) = message_rx.try_recv() {
            if let ActionMessage::RedactedEnv { value, .. } = msg {
                filter.push_live_redaction(value);
            }
        }
    };
    loop {
        tokio::select! {
            biased;
            _ = &mut deadline => break,
            n = read_line_capped(&mut reader, &mut line_buf, &mut discarding, LINE_READ_MAX_LENGTH) => {
                match n {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        emit(&mut line_buf, &mut filter);
                        tokio::task::consume_budget().await;
                    }
                }
            }
        }
    }
    // A partial last line, without its newline when the drain ends, is
    // logged too, rather than dropped.
    if !line_buf.is_empty() {
        emit(&mut line_buf, &mut filter);
    }
}

pub(crate) fn process_line(
    line: &str,
    filter: &mut ActionFilter,
    session_id: &str,
    message_tx: &mpsc::UnboundedSender<ActionMessage>,
    saw_fail: &mut bool,
) -> (String, bool) {
    let (callbacks, pass_through, display) = filter.filter_message(line, session_id);
    for cb in callbacks {
        let cancel = cb.cancel;
        let msg = match cb.kind {
            ActionMessageKind::Progress => {
                if let ActionMessageValue::Float(v) = cb.value {
                    Some(ActionMessage::Progress(v))
                } else {
                    None
                }
            }
            ActionMessageKind::Status => {
                if let ActionMessageValue::String(s) = cb.value {
                    Some(ActionMessage::Status(s))
                } else {
                    None
                }
            }
            ActionMessageKind::Fail => {
                if let ActionMessageValue::String(s) = cb.value {
                    *saw_fail = true;
                    Some(ActionMessage::Fail(s))
                } else {
                    None
                }
            }
            ActionMessageKind::Env => {
                if let ActionMessageValue::EnvVar { name, value } = cb.value {
                    Some(ActionMessage::SetEnv { name, value })
                } else {
                    None
                }
            }
            ActionMessageKind::UnsetEnv => {
                // A malformed `openjd_unset_env` arrives as a cancel callback
                // whose string is the parse error, not a variable name.
                if let (ActionMessageValue::String(name), false) = (cb.value, cancel) {
                    Some(ActionMessage::UnsetEnv { name })
                } else {
                    None
                }
            }
            ActionMessageKind::RedactedEnv => {
                if let ActionMessageValue::EnvVar { name, value } = cb.value {
                    Some(ActionMessage::RedactedEnv { name, value })
                } else {
                    None
                }
            }
            ActionMessageKind::ServiceReady => {
                if let ActionMessageValue::String(s) = cb.value {
                    Some(ActionMessage::ServiceReady(s))
                } else {
                    None
                }
            }
            ActionMessageKind::SessionRuntimeLoglevel => None,
        };
        if let Some(msg) = msg {
            let _ = message_tx.send(msg);
        }
        if cancel {
            let fail_msg = "Action canceled due to malformed command".to_string();
            let _ = message_tx.send(ActionMessage::CancelMarkFailed {
                fail_message: fail_msg,
            });
        }
    }
    (display, pass_through)
}

#[cfg(test)]
mod tests {
    /// A line longer than the cap is cut to it and the rest of it up to
    /// its newline discarded, however it arrives; the next line is read
    /// whole.
    #[tokio::test]
    async fn a_long_line_is_capped_while_it_is_read() {
        let mut input = vec![b'a'; 200_000];
        input.extend_from_slice(b"\nnext\n");
        // A small reader buffer, so the long line arrives in many chunks.
        let mut reader = tokio::io::BufReader::with_capacity(1000, &input[..]);
        let mut buf = Vec::new();
        let mut discarding = false;
        let n = super::read_line_capped(&mut reader, &mut buf, &mut discarding, 100)
            .await
            .unwrap();
        assert_eq!(n, 200_001);
        assert_eq!(buf.len(), 101);
        assert!(buf[..100].iter().all(|&b| b == b'a'));
        assert_eq!(buf[100], b'\n');
        buf.clear();
        let n = super::read_line_capped(&mut reader, &mut buf, &mut discarding, 100)
            .await
            .unwrap();
        assert_eq!((n, buf.as_slice()), (5, &b"next\n"[..]));
        buf.clear();
        let n = super::read_line_capped(&mut reader, &mut buf, &mut discarding, 100)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }

    /// The line the read loop builds from a capped read, decoded and
    /// truncated, is the same as if the whole line had been kept, for a
    /// character that straddles the 64 KB cut; and a line far longer than
    /// the cap keeps at most `LINE_READ_MAX_LENGTH` bytes of it. The
    /// cross-user helper's framer, which cuts the raw bytes, escapes the
    /// straddling character instead (see `read_line_capped`).
    #[tokio::test]
    async fn a_capped_line_is_truncated_as_the_whole_line_would_be() {
        let mut line = vec![b'a'; LOG_LINE_MAX_LENGTH - 1];
        line.extend_from_slice("€bbbb".as_bytes());
        let whole = truncate_line(&decode_backslashreplace(&line)).to_string();
        let mut input = line.clone();
        input.push(b'\n');
        let mut reader = tokio::io::BufReader::with_capacity(1000, &input[..]);
        let mut buf = Vec::new();
        let mut discarding = false;
        read_line_capped(&mut reader, &mut buf, &mut discarding, LINE_READ_MAX_LENGTH)
            .await
            .unwrap();
        assert_eq!(buf.pop(), Some(b'\n'));
        let capped = truncate_line(&decode_backslashreplace(&buf)).to_string();
        assert_eq!(capped, whole);
        assert_eq!(capped.len(), LOG_LINE_MAX_LENGTH - 1);

        let mut framed = Vec::new();
        let mut framer = crate::helper_framer::LineFramer::new();
        framer.push(&input, &mut |l| framed.push(l));
        framer.finish(&mut |l| framed.push(l));
        assert_eq!(framed.len(), 1);
        // The helper keeps the raw bytes up to the cut and escapes what is
        // left of the character: a longer line with the same start.
        assert!(framed[0].starts_with(&capped) && framed[0] != capped);

        let mut long = vec![b'x'; 400_000];
        long.push(b'\n');
        let mut reader = tokio::io::BufReader::with_capacity(4096, &long[..]);
        let mut buf = Vec::new();
        let n = read_line_capped(&mut reader, &mut buf, &mut discarding, LINE_READ_MAX_LENGTH)
            .await
            .unwrap();
        assert_eq!((n, buf.len()), (400_001, LINE_READ_MAX_LENGTH + 1));
    }

    #[cfg(unix)]
    mod pid_guard {
        use super::super::{terminate_recorded, PidGuard, PidSlot, PidState};
        use std::time::Duration;

        fn spawn_group() -> std::process::Child {
            use std::os::unix::process::CommandExt;
            std::process::Command::new("sleep")
                .arg("600")
                .process_group(0)
                .spawn()
                .unwrap()
        }

        /// Whether the child exits within `within`.
        fn exits_within(child: &mut std::process::Child, within: Duration) -> bool {
            let deadline = std::time::Instant::now() + within;
            while std::time::Instant::now() < deadline {
                if child.try_wait().unwrap().is_some() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        }

        fn state(slot: &PidSlot) -> PidState {
            *slot.lock().unwrap()
        }

        /// Dropped before the run finished, the guard kills the process
        /// group and leaves the slot idle.
        #[test]
        fn a_dropped_guard_kills_the_process_group() {
            let mut child = spawn_group();
            let pid = child.id() as i32;
            let slot = PidSlot::default();
            let guard = PidGuard::new(Some(slot.clone()), pid);
            assert_eq!(state(&slot), PidState::Running(pid));
            drop(guard);
            assert!(exits_within(&mut child, Duration::from_secs(2)));
            assert_eq!(state(&slot), PidState::Idle);
        }

        /// A guard that does not kill on drop (a Service's `onRun`) leaves
        /// the process running and the slot idle.
        #[test]
        fn a_guard_without_kill_on_drop_leaves_the_process() {
            let mut child = spawn_group();
            let slot = PidSlot::default();
            drop(PidGuard::with_kill_on_drop(
                Some(slot.clone()),
                child.id() as i32,
                false,
            ));
            assert_eq!(state(&slot), PidState::Idle);
            assert!(!exits_within(&mut child, Duration::from_millis(300)));
            child.kill().unwrap();
            child.wait().unwrap();
        }

        /// A finished guard leaves the slot with the exit and kills
        /// nothing, even when it is dropped afterwards.
        #[test]
        fn a_finished_guard_kills_nothing() {
            let mut child = spawn_group();
            let slot = PidSlot::default();
            PidGuard::new(Some(slot.clone()), child.id() as i32).finished(Some(3));
            assert_eq!(state(&slot), PidState::Exited(Some(3)));
            assert_eq!(super::super::recorded_exit(&slot), Some(Some(3)));
            assert!(!exits_within(&mut child, Duration::from_millis(300)));
            child.kill().unwrap();
            child.wait().unwrap();
        }

        /// `terminate_recorded` kills the recorded process and marks the
        /// slot killed; a process recorded afterwards (a spawn that raced
        /// the kill) is killed at once, and finishing it keeps the mark.
        #[test]
        fn a_killed_slot_kills_what_is_recorded_later() {
            let mut first = spawn_group();
            let slot = PidSlot::default();
            let guard = PidGuard::new(Some(slot.clone()), first.id() as i32);
            terminate_recorded(&slot);
            assert!(exits_within(&mut first, Duration::from_secs(2)));
            assert_eq!(state(&slot), PidState::Killed);
            guard.finished(None);
            assert_eq!(state(&slot), PidState::Killed);

            let mut late = spawn_group();
            let guard = PidGuard::new(Some(slot.clone()), late.id() as i32);
            assert!(exits_within(&mut late, Duration::from_secs(2)));
            assert_eq!(state(&slot), PidState::Killed);
            drop(guard);
            assert_eq!(state(&slot), PidState::Killed);
        }
    }

    #[allow(unused_imports)]
    use super::*;

    /// A malformed `openjd_unset_env` cancels the action; its parse error
    /// must not reach the session as an `UnsetEnv` of a variable named after
    /// the error message. Found by the `sessions_directives` fuzz target.
    #[test]
    fn malformed_unset_env_is_not_an_unset() {
        for line in ["openjd_unset_env: foo=bar", "openjd_unset_env: 1F"] {
            let mut filter = ActionFilter::new("s", true, false);
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut saw_fail = false;
            process_line(line, &mut filter, "s", &tx, &mut saw_fail);
            drop(tx);
            let mut messages = Vec::new();
            while let Ok(m) = rx.try_recv() {
                messages.push(m);
            }
            assert!(
                !messages
                    .iter()
                    .any(|m| matches!(m, ActionMessage::UnsetEnv { .. })),
                "{line:?} produced {messages:?}"
            );
            assert!(
                messages.iter().any(|m| matches!(
                    m,
                    ActionMessage::CancelMarkFailed { fail_message }
                        if fail_message == "Action canceled due to malformed command"
                )),
                "{line:?} produced {messages:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cancel_ntt_with_zero_time_limit_is_immediate() {
        use tokio_util::sync::CancellationToken;

        let token = CancellationToken::new();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        let (msg_tx, _msg_rx) = tokio::sync::mpsc::unbounded_channel();

        let config = SubprocessConfig {
            args: vec!["sleep".into(), "30".into()],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(60),
            },
            cancel_request_rx: Some(cancel_rx),
            debug_collect_stdout: false,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        };

        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = _cancel_tx.send(Some(Duration::ZERO));
            t.cancel();
        });

        let mut filter = crate::action_filter::ActionFilter::new("test", true, false);
        let start = std::time::Instant::now();
        let result = run_subprocess(config, &mut filter, "test", msg_tx, token)
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(result.state, ActionState::Canceled);
        assert!(
            elapsed < Duration::from_secs(5),
            "took {:?}, expected < 5s",
            elapsed
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cancel_ntt_without_time_limit_uses_default() {
        use tokio_util::sync::CancellationToken;

        let token = CancellationToken::new();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        let (msg_tx, _msg_rx) = tokio::sync::mpsc::unbounded_channel();

        // Use python3 to reliably ignore SIGTERM in a single process. Using
        // `sh -c 'trap "" TERM; sleep 30'` is fragile: some sh implementations
        // install a userspace handler for the trap instead of SIG_IGN, so the
        // SIG_IGN inheritance rule does not protect the child `sleep`, and
        // killpg(SIGTERM) kills `sleep` — terminating the script within ms
        // rather than waiting for the 1s SIGKILL.
        //
        // The script writes a sentinel file after installing the handler so
        // the test can wait for readiness before canceling — avoiding a race
        // where SIGTERM arrives before SIG_IGN is installed.
        let ready_dir = tempfile::tempdir().unwrap();
        let ready_path = ready_dir.path().join("ready");
        let py_script = format!(
            "import signal, time, pathlib; signal.signal(signal.SIGTERM, signal.SIG_IGN); pathlib.Path('{}').write_text('ok'); time.sleep(30)",
            ready_path.display()
        );
        let config = SubprocessConfig {
            args: vec!["python3".into(), "-c".into(), py_script],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(1),
            },
            cancel_request_rx: Some(cancel_rx),
            debug_collect_stdout: false,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        };

        let t = token.clone();
        let ready_path_clone = ready_path.clone();
        tokio::spawn(async move {
            // Wait for the python process to install its SIGTERM handler
            for _ in 0..100 {
                if ready_path_clone.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            t.cancel();
        });

        let mut filter = crate::action_filter::ActionFilter::new("test", true, false);
        let start = std::time::Instant::now();
        let result = run_subprocess(config, &mut filter, "test", msg_tx, token)
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(result.state, ActionState::Canceled);
        // After cancel, the 1s terminate_delay must elapse before SIGKILL
        assert!(
            elapsed >= Duration::from_millis(800),
            "took {:?}, expected >= 800ms",
            elapsed
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "took {:?}, expected < 10s",
            elapsed
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cancel_terminate_ignores_time_limit() {
        use tokio_util::sync::CancellationToken;

        let token = CancellationToken::new();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        let (msg_tx, _msg_rx) = tokio::sync::mpsc::unbounded_channel();

        let config = SubprocessConfig {
            args: vec!["sleep".into(), "30".into()],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: Some(cancel_rx),
            debug_collect_stdout: false,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        };

        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = _cancel_tx.send(Some(Duration::from_secs(10)));
            t.cancel();
        });

        let mut filter = crate::action_filter::ActionFilter::new("test", true, false);
        let start = std::time::Instant::now();
        let result = run_subprocess(config, &mut filter, "test", msg_tx, token)
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(result.state, ActionState::Canceled);
        assert!(
            elapsed < Duration::from_secs(2),
            "took {:?}, expected < 2s",
            elapsed
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_cancel_terminate_on_windows() {
        use tokio_util::sync::CancellationToken;

        let token = CancellationToken::new();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        let (msg_tx, _msg_rx) = tokio::sync::mpsc::unbounded_channel();

        // Use powershell sleep which is a real process (not a shell builtin)
        let config = SubprocessConfig {
            args: vec![
                "powershell".into(),
                "-Command".into(),
                "Start-Sleep 30".into(),
            ],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: Some(cancel_rx),
            debug_collect_stdout: false,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        };

        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            t.cancel();
        });

        let mut filter = crate::action_filter::ActionFilter::new("test", true, false);
        let start = std::time::Instant::now();
        let result = run_subprocess(config, &mut filter, "test", msg_tx, token)
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(result.state, ActionState::Canceled);
        assert!(
            elapsed < Duration::from_secs(5),
            "Cancel took {:?}, expected < 5s — process was not killed promptly",
            elapsed
        );
    }

    #[test]
    fn test_format_command_for_log_simple() {
        let args = vec!["echo".to_string(), "hello".to_string(), "world".to_string()];
        let result = format_command_for_log(&args);
        assert_eq!(result, "echo hello world");
    }

    #[test]
    fn test_format_command_for_log_with_spaces() {
        let args = vec!["echo".to_string(), "hello world".to_string()];
        let result = format_command_for_log(&args);
        // Should be shell-quoted
        assert!(result.contains("hello world"), "got: {result}");
    }

    #[test]
    fn test_format_command_for_log_redacts_secret() {
        let args = vec![
            "python".to_string(),
            "-c".to_string(),
            "print('openjd_redacted_env: PASSWORD=secret123')".to_string(),
        ];
        let result = format_command_for_log(&args);
        assert!(!result.contains("secret123"), "secret leaked in: {result}");
        assert!(
            result.contains("openjd_redacted_env:"),
            "token missing in: {result}"
        );
        assert!(
            result.contains("********"),
            "redaction missing in: {result}"
        );
    }

    #[test]
    fn test_format_command_for_log_no_redaction_needed() {
        let args = vec![
            "python".to_string(),
            "-c".to_string(),
            "print('hello')".to_string(),
        ];
        let result = format_command_for_log(&args);
        assert!(
            result.contains("print('hello')") || result.contains("print"),
            "got: {result}"
        );
        assert!(!result.contains("********"));
    }

    // ── Tier 1: Pure function tests ──────────────────────────────────

    #[test]
    fn test_days_to_ymd_epoch() {
        assert_eq!(days_to_ymd(0), (1970, 1, 1));
    }

    #[test]
    fn test_days_to_ymd_known_date() {
        // 2024-02-29 is a leap day. Days since epoch = 19782
        assert_eq!(days_to_ymd(19782), (2024, 2, 29));
    }

    #[test]
    fn test_days_to_ymd_end_of_year() {
        // 2023-12-31 = day 19722
        assert_eq!(days_to_ymd(19722), (2023, 12, 31));
    }

    #[test]
    fn test_days_to_ymd_y2k() {
        // 2000-01-01 = day 10957
        assert_eq!(days_to_ymd(10957), (2000, 1, 1));
    }

    #[test]
    fn test_write_cancel_info_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        write_cancel_info(dir.path(), Duration::from_secs(30));
        let path = dir.path().join("cancel_info.json");
        assert!(path.exists());
        let content: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let ts = content["NotifyEnd"].as_str().unwrap();
        assert!(ts.ends_with('Z'), "Expected UTC timestamp, got: {ts}");
        assert!(ts.contains('T'), "Expected ISO 8601, got: {ts}");
    }

    #[test]
    fn test_process_line_plain_text() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let mut saw_fail = false;
        let (display, pass_through) =
            process_line("hello world", &mut filter, "test", &tx, &mut saw_fail);
        assert!(pass_through);
        assert_eq!(display, "hello world");
        assert!(!saw_fail);
    }

    #[test]
    fn test_process_line_progress() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let mut saw_fail = false;
        let (_display, _pass_through) = process_line(
            "openjd_progress: 0.5",
            &mut filter,
            "test",
            &tx,
            &mut saw_fail,
        );
        assert!(!saw_fail);
        match rx.try_recv().unwrap() {
            ActionMessage::Progress(v) => assert!((v - 0.5).abs() < f64::EPSILON),
            other => panic!("Expected Progress, got: {other:?}"),
        }
    }

    #[test]
    fn test_process_line_status() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let mut saw_fail = false;
        process_line(
            "openjd_status: rendering frame 42",
            &mut filter,
            "test",
            &tx,
            &mut saw_fail,
        );
        assert!(!saw_fail);
        match rx.try_recv().unwrap() {
            ActionMessage::Status(s) => assert_eq!(s, "rendering frame 42"),
            other => panic!("Expected Status, got: {other:?}"),
        }
    }

    #[test]
    fn test_process_line_fail() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let mut saw_fail = false;
        process_line(
            "openjd_fail: out of memory",
            &mut filter,
            "test",
            &tx,
            &mut saw_fail,
        );
        assert!(saw_fail);
        match rx.try_recv().unwrap() {
            ActionMessage::Fail(s) => assert_eq!(s, "out of memory"),
            other => panic!("Expected Fail, got: {other:?}"),
        }
    }

    #[test]
    fn test_process_line_env() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let mut saw_fail = false;
        process_line(
            "openjd_env: MY_VAR=my_value",
            &mut filter,
            "test",
            &tx,
            &mut saw_fail,
        );
        match rx.try_recv().unwrap() {
            ActionMessage::SetEnv { name, value } => {
                assert_eq!(name, "MY_VAR");
                assert_eq!(value, "my_value");
            }
            other => panic!("Expected SetEnv, got: {other:?}"),
        }
    }

    #[test]
    fn test_process_line_unset_env() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let mut saw_fail = false;
        process_line(
            "openjd_unset_env: MY_VAR",
            &mut filter,
            "test",
            &tx,
            &mut saw_fail,
        );
        match rx.try_recv().unwrap() {
            ActionMessage::UnsetEnv { name } => assert_eq!(name, "MY_VAR"),
            other => panic!("Expected UnsetEnv, got: {other:?}"),
        }
    }

    #[test]
    fn test_process_line_redacted_env() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let mut saw_fail = false;
        process_line(
            "openjd_redacted_env: SECRET=hunter2",
            &mut filter,
            "test",
            &tx,
            &mut saw_fail,
        );
        match rx.try_recv().unwrap() {
            ActionMessage::RedactedEnv { name, value } => {
                assert_eq!(name, "SECRET");
                assert_eq!(value, "hunter2");
            }
            other => panic!("Expected RedactedEnv, got: {other:?}"),
        }
    }

    // ── Tier 2: Same-user integration tests ──────────────────────────

    #[cfg(unix)]
    fn run_simple(args: Vec<String>) -> (SubprocessResult, Vec<ActionMessage>) {
        run_with_config(SubprocessConfig {
            args,
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        })
    }

    #[cfg(unix)]
    fn run_with_config(config: SubprocessConfig) -> (SubprocessResult, Vec<ActionMessage>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let token = CancellationToken::new();
            let result = run_subprocess(config, &mut filter, "test", msg_tx, token)
                .await
                .unwrap();
            let mut msgs = Vec::new();
            while let Ok(m) = msg_rx.try_recv() {
                msgs.push(m);
            }
            (result, msgs)
        })
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_success() {
        let (r, _) = run_simple(vec!["echo".into(), "hello".into()]);
        assert_eq!(r.state, ActionState::Success);
        assert_eq!(r.exit_code, Some(0));
        assert!(r.stdout.contains("hello"), "stdout: {}", r.stdout);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_failure_exit_code() {
        let (r, _) = run_simple(vec!["sh".into(), "-c".into(), "exit 42".into()]);
        assert_eq!(r.state, ActionState::Failed);
        assert_eq!(r.exit_code, Some(42));
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_command_not_found() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(async {
            let (msg_tx, _) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let token = CancellationToken::new();
            let config = SubprocessConfig {
                args: vec!["/nonexistent/binary_xyz".into()],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: None,
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: false,
                write_cancel_info: true,
                pid_slot: None,
                daemon_process: false,
                after_exit_drain: None,
            };
            run_subprocess(config, &mut filter, "test", msg_tx, token).await
        });
        assert!(err.is_err());
        let msg = err.unwrap_err().to_string();
        assert!(msg.contains("/nonexistent/binary_xyz"), "error: {msg}");
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_empty_args() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(async {
            let (msg_tx, _) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let token = CancellationToken::new();
            let config = SubprocessConfig {
                args: vec![],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: None,
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: false,
                write_cancel_info: true,
                pid_slot: None,
                daemon_process: false,
                after_exit_drain: None,
            };
            run_subprocess(config, &mut filter, "test", msg_tx, token).await
        });
        assert!(err.is_err());
        assert!(
            err.unwrap_err().to_string().contains("No command"),
            "expected empty args error"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_timeout() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (r, _) = rt.block_on(async {
            let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let token = CancellationToken::new();
            let config = SubprocessConfig {
                args: vec!["sleep".into(), "30".into()],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: Some(Duration::from_millis(500)),
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: false,
                write_cancel_info: true,
                pid_slot: None,
                daemon_process: false,
                after_exit_drain: None,
            };
            let r = run_subprocess(config, &mut filter, "test", msg_tx, token)
                .await
                .unwrap();
            let mut msgs = Vec::new();
            while let Ok(m) = msg_rx.try_recv() {
                msgs.push(m);
            }
            (r, msgs)
        });
        assert_eq!(r.state, ActionState::Timeout);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_timeout_drains_stdout() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (r, _) = rt.block_on(async {
            let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let token = CancellationToken::new();
            let config = SubprocessConfig {
                args: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo before_timeout; sleep 30".into(),
                ],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: Some(Duration::from_millis(500)),
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: true,
                write_cancel_info: true,
                pid_slot: None,
                daemon_process: false,
                after_exit_drain: None,
            };
            let r = run_subprocess(config, &mut filter, "test", msg_tx, token)
                .await
                .unwrap();
            let mut msgs = Vec::new();
            while let Ok(m) = msg_rx.try_recv() {
                msgs.push(m);
            }
            (r, msgs)
        });
        assert_eq!(r.state, ActionState::Timeout);
        assert!(
            r.stdout.contains("before_timeout"),
            "output before timeout should be captured: {:?}",
            r.stdout
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_env_vars() {
        let mut env = HashMap::new();
        env.insert("OPENJD_TEST_VAR".into(), Some("test_value_42".into()));
        let (r, _) = run_with_config(SubprocessConfig {
            args: vec!["sh".into(), "-c".into(), "echo $OPENJD_TEST_VAR".into()],
            env_vars: env,
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        });
        assert_eq!(r.state, ActionState::Success);
        assert!(r.stdout.contains("test_value_42"), "stdout: {}", r.stdout);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_env_var_unset() {
        // Set a var then unset it — should not appear in child
        std::env::set_var("OPENJD_UNSET_TEST", "should_be_gone");
        let mut env = HashMap::new();
        env.insert("OPENJD_UNSET_TEST".into(), None);
        let (r, _) = run_with_config(SubprocessConfig {
            args: vec![
                "sh".into(),
                "-c".into(),
                "echo VAL=${OPENJD_UNSET_TEST:-UNSET}".into(),
            ],
            env_vars: env,
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        });
        assert_eq!(r.state, ActionState::Success);
        assert!(r.stdout.contains("VAL=UNSET"), "stdout: {}", r.stdout);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_working_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (r, _) = run_with_config(SubprocessConfig {
            args: vec!["pwd".into()],
            env_vars: HashMap::new(),
            working_dir: Some(dir.path().to_path_buf()),
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        });
        assert_eq!(r.state, ActionState::Success);
        // Resolve symlinks for comparison (macOS /tmp -> /private/tmp)
        let expected = dir.path().canonicalize().unwrap();
        let actual = PathBuf::from(r.stdout.trim()).canonicalize().unwrap();
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_openjd_progress() {
        let (r, msgs) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "echo 'openjd_progress: 0.75'".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(
            msgs.iter().any(
                |m| matches!(m, ActionMessage::Progress(v) if (*v - 0.75).abs() < f64::EPSILON)
            ),
            "Expected Progress(0.75), got: {msgs:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_openjd_status() {
        let (r, msgs) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "echo 'openjd_status: rendering'".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, ActionMessage::Status(s) if s == "rendering")),
            "Expected Status(rendering), got: {msgs:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_openjd_fail_sets_failed() {
        let (r, msgs) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "echo 'openjd_fail: something broke'".into(),
        ]);
        assert_eq!(
            r.state,
            ActionState::Failed,
            "openjd_fail should cause Failed state even with exit 0"
        );
        assert!(
            msgs.iter()
                .any(|m| matches!(m, ActionMessage::Fail(s) if s == "something broke")),
            "Expected Fail message, got: {msgs:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_openjd_env() {
        let (r, msgs) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "echo 'openjd_env: FOO=bar'".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(msgs.iter().any(|m| matches!(m, ActionMessage::SetEnv { name, value } if name == "FOO" && value == "bar")),
            "Expected SetEnv, got: {msgs:?}");
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_stderr_merged() {
        // stderr should be merged into stdout
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "echo stdout_line; echo stderr_line >&2".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(r.stdout.contains("stdout_line"), "stdout: {}", r.stdout);
        assert!(
            r.stdout.contains("stderr_line"),
            "stderr should be merged into stdout: {}",
            r.stdout
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_multiline_output() {
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "echo line1; echo line2; echo line3".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(r.stdout.contains("line1\n"), "stdout: {:?}", r.stdout);
        assert!(r.stdout.contains("line2\n"), "stdout: {:?}", r.stdout);
        assert!(r.stdout.contains("line3\n"), "stdout: {:?}", r.stdout);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_debug_collect_stdout_false_by_default() {
        let (r, _) = run_simple(vec!["echo".into(), "hello".into()]);
        // run_simple sets debug_collect_stdout: true, so stdout is captured
        assert!(r.stdout.contains("hello"));

        // With debug_collect_stdout: false (default), stdout should be empty
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let r = rt.block_on(async {
            let (msg_tx, _) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let token = CancellationToken::new();
            let config = SubprocessConfig {
                args: vec!["echo".into(), "hello".into()],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: None,
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: false,
                write_cancel_info: true,
                pid_slot: None,
                daemon_process: false,
                after_exit_drain: None,
            };
            run_subprocess(config, &mut filter, "test", msg_tx, token)
                .await
                .unwrap()
        });
        assert_eq!(r.state, ActionState::Success);
        assert!(
            r.stdout.is_empty(),
            "stdout should be empty when debug_collect_stdout is false: {:?}",
            r.stdout
        );
    }

    #[test]
    fn test_truncate_line_multibyte_boundary() {
        // '€' is 3 bytes in UTF-8. LOG_LINE_MAX_LENGTH (65536) % 3 == 1,
        // so the byte boundary falls inside a multi-byte character.
        let s = "€".repeat(LOG_LINE_MAX_LENGTH); // 3 * LOG_LINE_MAX_LENGTH bytes
        let truncated = truncate_line(&s);
        assert!(truncated.len() <= LOG_LINE_MAX_LENGTH);
        // Must be valid UTF-8 (the fact that we can call .chars() without panic proves it)
        assert!(truncated.chars().count() > 0);
    }

    #[test]
    fn test_truncate_line_short_line_unchanged() {
        let s = "hello";
        assert_eq!(truncate_line(s), "hello");
    }

    /// Conformance table for [`decode_backslashreplace`].
    ///
    /// Every expected value was generated by CPython's
    /// `bytes.decode("utf-8", errors="backslashreplace")`, which is what
    /// `openjd-sessions-for-python` uses. These pin byte-for-byte parity with
    /// the Python implementation, including how many escapes a multi-byte
    /// invalid sequence produces (CPython escapes each byte individually).
    #[test]
    fn test_decode_backslashreplace_matches_cpython() {
        let cases: &[(&[u8], &str)] = &[
            // The customer's byte: 0x97 is the cp1252 em dash (Unreal Engine on Windows).
            (
                &[0x62, 0x61, 0x64, 0x20, 0x97, 0x20, 0x62, 0x79, 0x74, 0x65],
                r"bad \x97 byte",
            ),
            // 0xff is never valid anywhere in UTF-8.
            (
                &[0x62, 0x61, 0x64, 0x20, 0xff, 0x20, 0x62, 0x79, 0x74, 0x65],
                r"bad \xff byte",
            ),
            // Consecutive invalid bytes are escaped separately.
            (
                &[
                    0x62, 0x61, 0x64, 0x20, 0xc7, 0xff, 0x20, 0x62, 0x79, 0x74, 0x65, 0x73,
                ],
                r"bad \xc7\xff bytes",
            ),
            // A cp1252 text run ("Çé"), invalid as UTF-8.
            (
                &[
                    0x62, 0x61, 0x64, 0x20, 0xc7, 0xe9, 0x20, 0x74, 0x65, 0x78, 0x74,
                ],
                r"bad \xc7\xe9 text",
            ),
            // Truncated 3-byte sequence followed by valid ASCII.
            (
                &[
                    0x74, 0x72, 0x75, 0x6e, 0x63, 0x61, 0x74, 0x65, 0x64, 0x20, 0xe4, 0xbd, 0x20,
                    0x74, 0x68, 0x65, 0x6e, 0x20, 0x6f, 0x6b,
                ],
                r"truncated \xe4\xbd then ok",
            ),
            // Truncated sequence at end of input: `Utf8Error::error_len()` is
            // `None` here, so this pins the unterminated-sequence path.
            (
                &[0x74, 0x61, 0x69, 0x6c, 0x20, 0xe4, 0xbd],
                r"tail \xe4\xbd",
            ),
            // A lone continuation byte with no lead byte.
            (
                &[0x80, 0x20, 0x6c, 0x65, 0x61, 0x64, 0x69, 0x6e, 0x67],
                r"\x80 leading",
            ),
            // Valid 2- and 3-byte sequences pass through unmodified.
            (
                &[
                    0x68, 0xc3, 0xa9, 0x6c, 0x6c, 0x6f, 0x20, 0x77, 0xc3, 0xb6, 0x72, 0x6c, 0x64,
                    0x20, 0xc3, 0x87, 0x20, 0xe6, 0x98, 0x9f, 0xe6, 0x9c, 0x9f, 0xe4, 0xba, 0x94,
                ],
                "h\u{e9}llo w\u{f6}rld \u{c7} \u{661f}\u{671f}\u{4e94}",
            ),
            // Valid 4-byte sequence (emoji) passes through unmodified.
            (
                &[
                    0x6f, 0x6b, 0x20, 0xf0, 0x9f, 0x98, 0x80, 0x20, 0x64, 0x6f, 0x6e, 0x65,
                ],
                "ok \u{1f600} done",
            ),
            // A UTF-8-encoded surrogate half: all three bytes are escaped.
            (
                &[0x73, 0x20, 0xed, 0xa0, 0x80, 0x20, 0x65],
                r"s \xed\xa0\x80 e",
            ),
            // An overlong encoding of '/': both bytes are escaped.
            (&[0x6f, 0x20, 0xc0, 0xaf, 0x20, 0x65], r"o \xc0\xaf e"),
            // A lead byte beyond the Unicode maximum: all four bytes are escaped.
            (
                &[0x72, 0x20, 0xf5, 0x80, 0x80, 0x80, 0x20, 0x65],
                r"r \xf5\x80\x80\x80 e",
            ),
            (&[], ""),
            (
                &[
                    0x70, 0x6c, 0x61, 0x69, 0x6e, 0x20, 0x61, 0x73, 0x63, 0x69, 0x69,
                ],
                "plain ascii",
            ),
            // Invalid bytes at both edges of the input.
            (&[0xff, 0x6d, 0x69, 0x64, 0xfe], r"\xffmid\xfe"),
            // A backslash already in the output is not doubled: only
            // undecodable bytes are escaped.
            (
                &[
                    0x43, 0x3a, 0x5c, 0x70, 0x61, 0x74, 0x68, 0x5c, 0x78, 0x34, 0x31, 0x20, 0x97,
                ],
                r"C:\path\x41 \x97",
            ),
            // NUL and tab are valid UTF-8 and pass through unescaped.
            (&[0x61, 0x00, 0x62, 0x09, 0x63], "a\0b\tc"),
        ];

        for (input, expected) in cases {
            assert_eq!(
                decode_backslashreplace(input),
                *expected,
                "input bytes: {input:02x?}"
            );
        }
    }

    #[test]
    fn test_decode_backslashreplace_borrows_valid_input() {
        // Fully valid input must not allocate: the common case is a hot path
        // running once per line of subprocess output.
        assert!(matches!(
            decode_backslashreplace("valid \u{661f} text".as_bytes()),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            decode_backslashreplace(&[0x62, 0x61, 0x64, 0x20, 0x97]),
            Cow::Owned(_)
        ));
    }

    #[test]
    fn test_decode_backslashreplace_escapes_use_lowercase_hex() {
        // CPython emits lowercase hex; an uppercase escape would be a visible
        // divergence in the logs.
        assert_eq!(decode_backslashreplace(&[0xab, 0xcd]), r"\xab\xcd");
    }

    /// Pin the helper's copy of `decode_backslashreplace` byte-for-byte to this
    /// one so they cannot drift, and pin the mirrored line caps. Runs on every
    /// platform, because `crate::helper_framer` is included under `#[cfg(test)]`
    /// everywhere.
    #[test]
    fn helper_framer_decode_matches_subprocess_decode() {
        // Pin the mirrored line caps together.
        assert_eq!(crate::helper_framer::MAX_LINE_BYTES, LOG_LINE_MAX_LENGTH);
        assert_eq!(
            LINE_READ_MAX_LENGTH,
            crate::helper_framer::MAX_LINE_BYTES + 4
        );
        assert_eq!(
            crate::helper_framer::MAX_RESPONSE_LINE_LENGTH,
            crate::cross_user_helper::MAX_RESPONSE_LINE_LENGTH
        );
        // Compare both decoders byte-for-byte across exhaustive inputs.
        let mut cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"plain".to_vec(),
            b"a\x97b".to_vec(),
            b"\xE2\x82".to_vec(),
            b"\xE2\x82\xAC".to_vec(),
            b"\xFF\xFE\x00".to_vec(),
        ];
        // Every single byte 0x00..=0xFF on its own.
        for b in 0u8..=255 {
            cases.push(vec![b]);
        }
        // Valid and truncated 2-, 3-, and 4-byte UTF-8 sequences.
        cases.extend([
            b"\xC3\xA9".to_vec(),         // valid 2-byte: é
            b"\xC3".to_vec(),             // truncated 2-byte (1 of 2)
            b"\xE2\x82\xAC".to_vec(),     // valid 3-byte: €
            b"\xE2\x82".to_vec(),         // truncated 3-byte (2 of 3)
            b"\xE2".to_vec(),             // truncated 3-byte (1 of 3)
            b"\xF0\x9F\x98\x80".to_vec(), // valid 4-byte: 😀
            b"\xF0\x9F\x98".to_vec(),     // truncated 4-byte (3 of 4)
            b"\xF0\x9F".to_vec(),         // truncated 4-byte (2 of 4)
            b"\xF0".to_vec(),             // truncated 4-byte (1 of 4)
        ]);
        // Mixed buffer: ASCII, multibyte, invalid bytes, and a truncated tail.
        cases.push(b"ok \xE2\x82\xAC then \x97\xFF raw \xF0\x9F\x98\x80 end \xE4\xBD".to_vec());

        for c in &cases {
            assert_eq!(
                crate::helper_framer::decode_backslashreplace(c),
                decode_backslashreplace(c).as_ref(),
                "mismatch for bytes: {c:02x?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_invalid_utf8_continues() {
        // printf outputs raw bytes: valid line, then 0xFF (invalid UTF-8), then another valid line.
        // All lines including those after invalid bytes must be captured.
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            r#"echo before; printf '\xff\n'; echo after"#.into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(
            r.stdout.contains("before"),
            "line before invalid UTF-8 should be captured: {:?}",
            r.stdout
        );
        assert!(
            r.stdout.contains("after"),
            "line after invalid UTF-8 should be captured: {:?}",
            r.stdout
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_invalid_utf8_is_escaped() {
        // Undecodable bytes in subprocess output must be escaped as `\xNN`,
        // preserving the original byte values in the session log rather than
        // collapsing them to U+FFFD. 0x97 is the cp1252 em dash, the byte a
        // customer's Unreal Engine renderer emitted on Windows.
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            r#"printf 'bad \x97 byte!\n'"#.into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(
            r.stdout.contains(r"bad \x97 byte!"),
            "undecodable byte should be escaped as \\x97, preserving its value: {:?}",
            r.stdout
        );
        assert!(
            !r.stdout.contains('\u{fffd}'),
            "the replacement character must not appear; the byte value must be preserved: {:?}",
            r.stdout
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_valid_utf8_not_escaped() {
        // Valid multi-byte UTF-8 must pass through unmodified. Negative control
        // against over-escaping.
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "printf 'h\u{e9}llo w\u{f6}rld \u{661f}\u{671f}\u{4e94}\\n'".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        assert!(
            r.stdout
                .contains("h\u{e9}llo w\u{f6}rld \u{661f}\u{671f}\u{4e94}"),
            "valid UTF-8 should pass through unmodified: {:?}",
            r.stdout
        );
        assert!(
            !r.stdout.contains(r"\x"),
            "valid UTF-8 must not be escaped: {:?}",
            r.stdout
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_progress_error_in_stdout() {
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "echo 'openjd_progress: 200.0'".into(),
        ]);
        assert!(
            r.stdout.contains("ERROR"),
            "out-of-range progress error should appear in stdout: {:?}",
            r.stdout
        );
    }

    /// When a process exits with non-zero and the cancel token has been
    /// cancelled, the result should be `Canceled` not `Failed`.
    ///
    /// This covers the pyo3 binding's cancel path where the cross-user helper
    /// kills the process (non-zero exit) while the token is cancelled, but the
    /// select loop's cancel branch may not have fired (so `cancel_requested`
    /// could be false). The `is_cancelled()` check in state determination
    /// ensures the correct result regardless of select ordering.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_cancel_token_set_but_process_killed_externally() {
        use tokio_util::sync::CancellationToken;

        let token = CancellationToken::new();
        let (msg_tx, _msg_rx) = tokio::sync::mpsc::unbounded_channel();

        // Process that exits immediately with non-zero
        let config = SubprocessConfig {
            args: vec!["sh".into(), "-c".into(), "exit 42".into()],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: false,
            write_cancel_info: true,
            pid_slot: None,
            daemon_process: false,
            after_exit_drain: None,
        };

        // Cancel from OS thread — simulates the pyo3 binding's cancel path
        let token_clone = token.clone();
        std::thread::spawn(move || {
            token_clone.cancel();
        });

        // Small yield to let the OS thread run
        tokio::time::sleep(Duration::from_millis(1)).await;

        let mut filter = crate::action_filter::ActionFilter::new("test", true, false);
        let result = run_subprocess(config, &mut filter, "test", msg_tx, token)
            .await
            .unwrap();

        // The token is cancelled and the process exited non-zero.
        // The result must be Canceled, not Failed.
        assert_eq!(
            result.state,
            ActionState::Canceled,
            "Non-zero exit with cancelled token should be Canceled, not {:?}",
            result.state
        );
    }

    /// An action that floods its output still yields to the runtime: on a
    /// current-thread runtime, a timer task beside it wakes about on time.
    /// Each line the read loop takes from the reader's buffer is charged to
    /// the task's cooperative budget; without the charge one poll of the
    /// run would read up to 128 buffer refills (about 1 MB of `y` lines)
    /// before yielding.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_flooding_action_does_not_starve_the_runtime() {
        use tokio_util::sync::CancellationToken;

        let token = CancellationToken::new();
        let (msg_tx, _msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let config = SubprocessConfig {
            args: vec!["yes".into()],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: false,
            pid_slot: None,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
        };

        // A ticker that wakes every 10 ms for 2 s, records the longest gap
        // between wakes, then cancels the action.
        let t = token.clone();
        let ticker = tokio::spawn(async move {
            let mut longest = Duration::ZERO;
            let started = std::time::Instant::now();
            let mut last = started;
            while started.elapsed() < Duration::from_secs(2) {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let now = std::time::Instant::now();
                longest = longest.max(now - last);
                last = now;
            }
            t.cancel();
            longest
        });

        let mut filter = crate::action_filter::ActionFilter::new("test", true, false);
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            run_subprocess(config, &mut filter, "test", msg_tx, token),
        )
        .await
        .expect("the flooding action was canceled")
        .unwrap();
        assert_eq!(result.state, ActionState::Canceled);
        let longest = ticker.await.unwrap();
        assert!(
            longest < Duration::from_millis(250),
            "the ticker waited {longest:?} between wakes"
        );
    }

    /// `recorded_process_exited` reads a recorded child's exit without
    /// reaping it: false while it runs (and for an empty slot), true once it
    /// has exited, and the child's own wait still collects its status.
    #[tokio::test]
    async fn a_recorded_exit_is_seen_without_reaping_it() {
        let slot = PidSlot::default();
        assert!(!recorded_process_exited(&slot));
        #[cfg(unix)]
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "sleep 0.3; exit 7"])
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut child = tokio::process::Command::new("cmd")
            .args(["/C", "ping -n 2 127.0.0.1 >NUL & exit 7"])
            .spawn()
            .unwrap();
        let guard = PidGuard::new(Some(slot.clone()), child.id().unwrap() as i32);
        assert!(!recorded_process_exited(&slot));
        let started = std::time::Instant::now();
        while !recorded_process_exited(&slot) {
            assert!(started.elapsed() < Duration::from_secs(20), "never exited");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        #[cfg(unix)]
        assert_eq!(recorded_exit(&slot), Some(Some(7)));
        // Still waitable: the check did not reap it.
        assert_eq!(child.wait().await.unwrap().code(), Some(7));
        // Reaped and still recorded as running: the kernel no longer knows
        // the child, which the daemon's check reads as an exit and a
        // Service's as running.
        #[cfg(unix)]
        {
            assert_eq!(recorded_exit(&slot), Some(None));
            assert!(!recorded_process_exited(&slot));
        }
        guard.finished(Some(7));
        assert_eq!(*lock_slot(&slot), PidState::Exited(Some(7)));
        assert!(recorded_process_exited(&slot));
        assert_eq!(recorded_exit(&slot), Some(Some(7)));
    }
}
