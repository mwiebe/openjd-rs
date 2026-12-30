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
use crate::bounded_line::{BoundedLine, MAX_LINE_BYTES};
use crate::error::SessionError;
use crate::logging::LogContent;
use crate::runner::CancelMethod;
use crate::session_user::SessionUser;
use std::sync::Arc;

/// Grace time to drain the command's output after the command exits.
///
/// A descendant may inherit the stream and keep it open, so command exit starts a
/// bounded output drain. Output reaching EOF first does not start a command-exit timer:
/// the command keeps running until it exits, times out, or is canceled.
///
/// The same value bounds the final wait for the command when the read loop ended without
/// its exit status and without a terminate having been sent: at the drain deadline of a
/// `NotifyThenTerminate` cancel, or on an error waiting for the command. The command is
/// terminated after that wait.
///
/// Mirrors `helper/src/runner_common.rs::OUTPUT_DRAIN_AFTER_COMMAND_EXIT`; the
/// `helper_output_drain_grace_matches_subprocess` test pins the crate-local copies together.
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

/// Maximum line length for stdout reading: the cap of the [`BoundedLine`]
/// that [`read_line_capped`] keeps a line in, shared with the cross-user
/// helper's line framer.
pub(crate) const LOG_LINE_MAX_LENGTH: usize = MAX_LINE_BYTES;

/// A line's kept bytes, ready to decode.
///
/// `line` is a line [`read_line_capped`] read. Its [`BoundedLine`] holds at
/// most `LOG_LINE_MAX_LENGTH` bytes of it, by the cap rule the cross-user
/// helper's `LineFramer` also applies; this is where the two readers differ.
/// A line that was not cut loses a trailing `\r` (a Windows line ending). A
/// line cut at `LOG_LINE_MAX_LENGTH` keeps a `\r` at the cut, which is not its
/// end, and loses a UTF-8 character the cut split, so a line of valid UTF-8
/// decodes to the text [`truncate_line`] gives for the whole line, without a
/// `\xNN` escape for the part kept. `LineFramer` does neither.
fn kept_bytes(line: &BoundedLine) -> &[u8] {
    let bytes = line.bytes();
    if line.is_cut() {
        &bytes[..utf8_complete_prefix_len(bytes)]
    } else {
        bytes.strip_suffix(b"\r").unwrap_or(bytes)
    }
}

/// A line's text: its [kept bytes](kept_bytes) decoded with
/// [`decode_backslashreplace`] and cut by [`truncate_line`]. Leaves `line`
/// empty for the next one, reusing its buffer.
fn take_text(line: &mut BoundedLine) -> String {
    let text = truncate_line(&decode_backslashreplace(kept_bytes(line))).to_string();
    line.clear();
    text
}

/// The length of `bytes` without a UTF-8 character it ends partway through:
/// a lead byte at most three bytes from the end, followed only by
/// continuation bytes and fewer of them than it needs. Bytes that are not
/// valid UTF-8 for any other reason are kept, for `decode_backslashreplace`
/// to escape.
fn utf8_complete_prefix_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let byte = bytes[len - back];
        if byte & 0xC0 == 0x80 {
            continue; // a continuation byte: keep looking for its lead byte
        }
        let needed = match byte {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return len,
        };
        return if back < needed { len - back } else { len };
    }
    len
}

/// Read the next line of `reader` into `line`, keeping at most
/// `LOG_LINE_MAX_LENGTH` bytes of it and dropping the rest as it is read
/// (see [`BoundedLine`], which the cross-user helper's line framer also keeps
/// a line in). So a subprocess that writes a long run of output without a
/// newline holds at most that much memory here. `line` is kept between calls
/// so that a call dropped by `select!` loses nothing.
///
/// Returns `Ok(true)` when `line` holds a line: one that ended with a newline
/// (not kept), or the last one at EOF. Returns `Ok(false)` at EOF with no line
/// started. Cancel-safe: the only await is `fill_buf`, and the bytes it
/// returns are moved into `line` and consumed before the next await, so a
/// call dropped by `select!` loses nothing and the next call continues the
/// line.
async fn read_line_capped<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut BoundedLine,
) -> std::io::Result<bool> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(line.is_started());
        }
        match memchr::memchr(b'\n', available) {
            Some(newline) => {
                line.append(&available[..newline]);
                reader.consume(newline + 1);
                return Ok(true);
            }
            None => {
                let len = available.len();
                line.append(available);
                reader.consume(len);
            }
        }
    }
}

/// What [`read_line_capped_upto`] read.
#[derive(Debug, PartialEq, Eq)]
enum ReadUpTo {
    /// `line` holds a line that ended at its newline, and this many bytes
    /// were consumed for it (the newline included).
    Line(usize),
    /// EOF came after a line had started and before its newline: the part
    /// read is in `line`, and this many bytes were consumed for it in this
    /// call. [`read_line_capped`] returns such a part as a line; at a
    /// daemon's exit it is not one (Template Schemas §4.6 item 4 case 2: a
    /// line of the instance's own output ends at a newline).
    Tail(usize),
    /// The limit came before the line's newline: the part read is in
    /// `line`, which a later call, or [`read_line_capped`], continues.
    Limit,
    /// EOF with no line started, as [`read_line_capped`] returns
    /// `Ok(false)`.
    Eof,
}

/// As [`read_line_capped`], with the same [`BoundedLine`] steps, but
/// consuming at most `limit` bytes from `reader`: a daemon's exit reads
/// only the bytes it counted waiting in the pipe (see `run_subprocess`), so
/// that it never waits for more and never ends a line at a byte count. A
/// line whose newline comes after the limit is left in `line`, unfinished,
/// for [`drain_after_exit`]. With `limit` `usize::MAX` it reads what
/// [`read_line_capped`] reads (`read_line_capped_upto_matches_read_line_capped`).
async fn read_line_capped_upto<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut BoundedLine,
    limit: usize,
) -> std::io::Result<ReadUpTo> {
    let mut read = 0;
    loop {
        if read >= limit {
            return Ok(ReadUpTo::Limit);
        }
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if line.is_started() {
                ReadUpTo::Tail(read)
            } else {
                ReadUpTo::Eof
            });
        }
        let available = &available[..available.len().min(limit - read)];
        match memchr::memchr(b'\n', available) {
            Some(newline) => {
                line.append(&available[..newline]);
                reader.consume(newline + 1);
                return Ok(ReadUpTo::Line(read + newline + 1));
            }
            None => {
                let len = available.len();
                line.append(available);
                reader.consume(len);
                read += len;
            }
        }
    }
}

/// The read at a daemon's exit (RFC 0014, Template Schemas §4.6 item 4
/// case 2), once the rest of its process group is ended: each line that
/// ends, at its newline, within what `reader` can give at once is handed to
/// `emit`, in order, and at least the bytes the reader already holds plus
/// the first [`READ_AT_EXIT_MIN_BYTES`] of the pipe's are read.
///
/// - With `in_pipe` (the bytes counted waiting in the pipe: POSIX
///   `FIONREAD`, or on Windows a daemon's [`CountedPipe`](crate::counted_pipe::CountedPipe)),
///   it reads the bytes the reader holds and those counted, no more. Without
///   `wait_until` (POSIX) each read must complete at once; with it (Windows,
///   where the counted bytes reach the reader through a thread) each read
///   may wait until `wait_until`, and the read stops there, or, past the
///   minimum, once `end` says so. A line those bytes end inside is
///   left in `line`, unfinished, for [`drain_after_exit`], so it is never
///   filtered as two lines (a value to redact split in two would leak its
///   second part).
/// - Without a count (`None`: a failed `FIONREAD` or `PeekNamedPipe`, a
///   Windows count whose lock was not free in time, or a Windows pipe that
///   `CreatePipe` could not make), what can be read
///   at once is what comes without a pause: each line is waited for at most
///   [`EXIT_DRAIN_IDLE`], and the whole read for at most
///   [`STDOUT_GRACE_TIME`], the bounds a Service's `onRun` uses after its
///   exit (§4.6 item 4 case 2 allows reading for a bounded time past the
///   minimum). It stops at the first newline past the held bytes plus the
///   minimum.
///
/// Either way it takes at most the held bytes plus the minimum in lines,
/// since every line takes at least its newline, so the cap bounds the work
/// a flood of short lines costs before the run returns without stopping
/// short of the minimum. A part left after the last newline at EOF stays in
/// `line` and is not handed to `emit`: it is not the instance's own output
/// (case 2). Once `end` says so ([`ExitRead::ended`]: `onDaemonRun`'s
/// timeout came due during the read) it reads no line past the minimum, and the rest is left to the drain, as after a pause (the
/// uncounted read stops at the minimum anyway). Returns whether the output
/// closed (EOF or a read error).
async fn read_at_exit<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    line: &mut BoundedLine,
    in_pipe: Option<usize>,
    wait_until: Option<tokio::time::Instant>,
    end: Option<&ExitRead>,
    emit: &mut impl FnMut(&mut BoundedLine),
) -> bool {
    let held = reader.buffer().len();
    let minimum = held.saturating_add(READ_AT_EXIT_MIN_BYTES);
    let mut lines = minimum;
    match in_pipe {
        Some(n) => {
            let mut budget = held.saturating_add(n);
            let mut read_bytes = 0usize;
            while budget > 0 && lines > 0 {
                if read_bytes >= minimum && end.is_some_and(ExitRead::ended) {
                    return false;
                }
                // On POSIX the bytes counted are already there, so each read
                // completes at once; `unconstrained` keeps the task's
                // cooperative budget from cutting it short. A read that may
                // wait (Windows) stops at the minimum, so that a line that
                // crosses it is read on past the minimum, where an end
                // stops the wait.
                let below_minimum = minimum.saturating_sub(read_bytes);
                let cap = match wait_until {
                    Some(_) if below_minimum > 0 => budget.min(below_minimum),
                    _ => budget,
                };
                let read = tokio::task::unconstrained(read_line_capped_upto(reader, line, cap));
                let result = match wait_until {
                    None => futures_util::FutureExt::now_or_never(read),
                    Some(deadline) => {
                        let past_minimum = below_minimum == 0;
                        let ended = async {
                            loop {
                                if past_minimum && end.is_some_and(ExitRead::ended) {
                                    return;
                                }
                                tokio::time::sleep(EXIT_READ_END_RECHECK).await;
                            }
                        };
                        tokio::select! {
                            read = tokio::time::timeout_at(deadline, read) => read.ok(),
                            () = ended => None,
                        }
                    }
                };
                match result {
                    Some(Ok(ReadUpTo::Eof | ReadUpTo::Tail(_))) | Some(Err(_)) => return true,
                    // A waiting read reached the minimum inside a line: the
                    // line goes on, read past the minimum.
                    Some(Ok(ReadUpTo::Limit)) if cap < budget => {
                        budget -= cap;
                        read_bytes = read_bytes.saturating_add(cap);
                    }
                    Some(Ok(ReadUpTo::Limit)) | None => return false,
                    Some(Ok(ReadUpTo::Line(n))) => {
                        budget = budget.saturating_sub(n);
                        read_bytes = read_bytes.saturating_add(n);
                        lines -= 1;
                        emit(line);
                    }
                }
            }
            false
        }
        None => {
            // This read stops at the first newline past the minimum, so the
            // end has nothing beyond it to cut.
            let until = tokio::time::Instant::now() + STDOUT_GRACE_TIME;
            let mut wanted = minimum;
            while wanted > 0 && lines > 0 {
                let pause_ends = (tokio::time::Instant::now() + EXIT_DRAIN_IDLE).min(until);
                let read =
                    tokio::task::unconstrained(read_line_capped_upto(reader, line, usize::MAX));
                match tokio::time::timeout_at(pause_ends, read).await {
                    // A pause: the rest, if any, goes to the drain.
                    Err(_) | Ok(Ok(ReadUpTo::Limit)) => return false,
                    Ok(Ok(ReadUpTo::Eof | ReadUpTo::Tail(_))) | Ok(Err(_)) => return true,
                    Ok(Ok(ReadUpTo::Line(n))) => {
                        wanted = wanted.saturating_sub(n);
                        lines -= 1;
                        emit(line);
                    }
                }
            }
            false
        }
    }
}

/// A daemon's merged output pipe on Windows (RFC 0014), as an async reader:
/// a [`CountedPipe`](crate::counted_pipe::CountedPipe) reads it on a thread
/// and hands its chunks over a channel, and each byte this reader gives out
/// is marked handed on, so the `CountedPipe` counts, with the bytes still in
/// the pipe, exactly those not yet given out. With the bytes its
/// `BufReader` holds, those are what [`read_at_exit`] reads as the bytes
/// counted. Generic over the pipe so its tests run on every platform.
#[cfg(any(windows, test))]
struct CountedPipeReader<P> {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    pos: usize,
    pipe: crate::counted_pipe::CountedPipe<P>,
}

/// Chunks the reader thread may queue before it waits for this side: 16 of
/// at most 8 KiB, 128 KiB, so a slow reader holds the child back at its
/// pipe rather than growing memory.
#[cfg(any(windows, test))]
const COUNTED_PIPE_QUEUE_CHUNKS: usize = 16;

#[cfg(any(windows, test))]
impl<P: crate::counted_pipe::PipeEnd> CountedPipeReader<P> {
    /// Start reading `pipe`; returns the reader and the pipe's count.
    fn spawn(pipe: P) -> std::io::Result<(Self, crate::counted_pipe::CountedPipe<P>)> {
        let (tx, rx) = tokio::sync::mpsc::channel(COUNTED_PIPE_QUEUE_CHUNKS);
        // The reader thread is not a runtime thread, so it may block in
        // `blocking_send`; a closed channel (this reader dropped) ends it.
        let counted = crate::counted_pipe::CountedPipe::spawn(pipe, move |chunk| {
            tx.blocking_send(chunk).is_ok()
        })?;
        Ok((
            Self {
                rx,
                chunk: Vec::new(),
                pos: 0,
                pipe: counted.clone(),
            },
            counted,
        ))
    }
}

#[cfg(any(windows, test))]
impl<P: crate::counted_pipe::PipeEnd> tokio::io::AsyncRead for CountedPipeReader<P> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.pos >= this.chunk.len() {
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => {
                    this.chunk = chunk;
                    this.pos = 0;
                }
                // The thread ended: the end of the output.
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = (this.chunk.len() - this.pos).min(buf.remaining());
        buf.put_slice(&this.chunk[this.pos..this.pos + n]);
        this.pos += n;
        this.pipe.handed_on(n);
        Poll::Ready(Ok(()))
    }
}

/// The longest a daemon's exit read on Windows waits for its pipe's count
/// ([`CountedPipe::count_within`](crate::counted_pipe::CountedPipe::count_within)):
/// past it the read goes on uncounted.
#[cfg(windows)]
const COUNT_LOCK_WAIT: Duration = Duration::from_millis(100);

/// How often a counted exit read that waits ([`read_at_exit`] with
/// `wait_until`) looks whether its end has come.
const EXIT_READ_END_RECHECK: Duration = Duration::from_millis(10);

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

/// Terminate what is left of the process group (on Windows, the process
/// tree) of `pid`, a process [`run_subprocess`] has waited for, with
/// [`SubprocessConfig::end_at_exit`], or a daemon's ([`SubprocessConfig::daemon_process`],
/// before its output is read). Whether the terminate was sent: on
/// POSIX, whether the group still had a member; always `true` on Windows,
/// whose tree kill does not report it.
fn terminate_rest_of_group(pid: i32, root_identity: RootIdentity) -> bool {
    #[cfg(unix)]
    {
        let _ = root_identity;
        platform::terminate_process_group(pid).is_ok()
    }
    #[cfg(windows)]
    {
        send_terminate(pid, root_identity);
        true
    }
}

/// Whether a cancel or a timeout that `run_subprocess` finds due is not acted
/// on because the command's exit is due in the same poll: with
/// [`SubprocessConfig::end_at_exit`], before the read loop has collected the
/// exit (`exit_collected`), when the process is known to have exited
/// (`surely_exited`, which is called only then: [`surely_exited_in_poll`]).
/// Once the exit is collected the answer is `false` whatever
/// `surely_exited` would say, which on Windows still reads the collected
/// process as exited: a timeout then comes due during the drain and is acted
/// on (Template Schemas §5).
fn exit_is_due_with(
    end_at_exit: bool,
    exit_collected: bool,
    surely_exited: impl FnOnce() -> bool,
) -> bool {
    end_at_exit && !exit_collected && surely_exited()
}

/// [`process_surely_exited`] as the read loop's cancel and timeout branches
/// call it. In this crate's tests, `tests::READ_COLLECTED_AS_EXITED` makes it
/// read a collected process as exited, as Windows does, so a POSIX test can
/// reach the case [`exit_is_due_with`] guards for Windows. Test-only, the
/// hook has no effect on a build without `cfg(test)`.
fn surely_exited_in_poll(pid: i32, exit_collected: bool) -> bool {
    #[cfg(test)]
    if exit_collected && tests::READ_COLLECTED_AS_EXITED.with(std::cell::Cell::get) {
        return true;
    }
    let _ = exit_collected;
    process_surely_exited(pid)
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
    /// When set and canceled before `timeout` elapses, the timeout no longer
    /// fires; one that has fired stands. A Service's `onRun` driver sets it
    /// to the Service Session's end decision (service-session.md, invariant
    /// E). See [`action_timeout`].
    pub timeout_disarm: Option<CancellationToken>,
    /// When set, the action is a Service's `onRun` or an `onHealthCheck`
    /// invocation (How Jobs Are Run lifecycle constraint 10; Template
    /// Schemas §9.4 `COMMAND`), which ends at its process's exit with two
    /// rules beyond the base's (every action ends at its command's exit,
    /// with a drain of at most [`STDOUT_GRACE_TIME`]): the drain also ends
    /// once no line has come for [`EXIT_DRAIN_IDLE`], a cancel or a timeout
    /// due in the poll that sees the exit is not acted on, and a cancel that
    /// comes after the exit is not either. A timeout that comes due during
    /// the drain is acted on, as without `end_at_exit` (Template Schemas
    /// §5), and the action is a Timeout. When the process
    /// exited on its own, the rest of its process group (on Windows, its
    /// process tree) is then terminated; when it exited after a cancel, the
    /// cancelation method's own terminate of the group applies. `false`
    /// keeps the base behavior, which leaves a descendant running.
    pub end_at_exit: bool,
    /// The process is a daemon's action (RFC 0014). As every action, it may
    /// close its stdout and go on running, and the run waits for its exit;
    /// beyond that:
    /// - a cancel's drain does not end its run: the run waits for the exit;
    /// - its exit is seen while a child it started still holds the output
    ///   open, and [`run_subprocess`] returns then;
    /// - when it has exited, what is left of its process group (on Windows,
    ///   its process tree) is killed first, so a child it put in the
    ///   background does not outlive it (Template Schemas §4.6 item 4
    ///   case 5);
    /// - then what its output gives at once is read as its own output (see
    ///   `read_at_exit`, case 2), and the rest goes to a drain task (see
    ///   [`after_exit_drain`](Self::after_exit_drain)), whose lines are
    ///   logged but whose messages are not honored, except an
    ///   `openjd_redacted_env` (case 4).
    ///
    /// Its `onDaemonRun` does not take the drain every other action takes
    /// after its exit, with or without [`end_at_exit`](Self::end_at_exit):
    /// that drain ends the group only after it (or not at all), honors every
    /// line read for up to [`STDOUT_GRACE_TIME`], and counts a part after the
    /// last newline as a line. A daemon's `onDaemonHealthCheck` sets both:
    /// `end_at_exit` decides how its invocation ends.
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
    /// With `daemon_process`, for a daemon's `onDaemonRun`: the read of the
    /// instance's own output at its exit, which the run and the daemon's
    /// owner share (see [`ExitRead`]).
    pub exit_read: Option<std::sync::Arc<ExitRead>>,
}

/// The read of a daemon's own output at its exit (Template Schemas §4.6
/// item 4 cases 1 and 2), as [`run_subprocess`] and the daemon's owner see
/// it. `onDaemonRun`'s `timeout`, which the owner enforces, stays in force
/// during that read, and one that comes due then ends the reading past the
/// minimum and gives the failure its reason; the owner tells
/// whether its timer came due during the read by these instants, not by the
/// order in which it takes events.
#[derive(Debug, Default)]
pub(crate) struct ExitRead {
    /// Canceled by the owner when the timeout came due during the read:
    /// `read_at_exit` reads no line past case 2's minimum, and what is left
    /// goes to the drain task, which honors nothing. The group was already
    /// ended at the exit (case 5), so nothing is killed.
    pub(crate) end: CancellationToken,
    /// When `onDaemonRun`'s timeout comes due, if it has one: the same
    /// deadline as the owner's timer. `read_at_exit` reads no line past the
    /// minimum once it has passed, without waiting for the owner, so the
    /// reading stops when the timeout comes due however late the owner acts
    /// on [`ExitRead::end`].
    pub(crate) due: std::sync::OnceLock<tokio::time::Instant>,
    /// When the run collected the process's exit, which begins the read; on
    /// a path that does not read at the exit (the output had closed, or the
    /// cross-user helper ran it), when the run returned.
    pub(crate) collected_at: std::sync::OnceLock<tokio::time::Instant>,
    /// When `read_at_exit` returned: the read is over; on a path that does
    /// not read at the exit, when the run returned.
    pub(crate) over_at: std::sync::OnceLock<tokio::time::Instant>,
}

impl ExitRead {
    /// Whether the reading past the minimum is to stop: the owner ended it,
    /// or the timeout's deadline has passed.
    pub(crate) fn ended(&self) -> bool {
        self.end.is_cancelled()
            || self
                .due
                .get()
                .is_some_and(|due| tokio::time::Instant::now() >= *due)
    }

    /// Stamp both instants with now where they are not set: the run has
    /// returned.
    pub(crate) fn run_returned(&self) {
        let now = tokio::time::Instant::now();
        let _ = self.collected_at.set(now);
        let _ = self.over_at.set(now);
    }
}

/// With [`SubprocessConfig::end_at_exit`], the read after the process has
/// exited ends once no line has come for this long: the output a process
/// leaves in its pipe is readable at once, so a pause this long means what
/// is left is open to a descendant and idle.
pub(crate) const EXIT_DRAIN_IDLE: Duration = Duration::from_millis(50);

/// Completes when an action's `timeout` elapses, unless `disarm` is
/// canceled first ([`SubprocessConfig::timeout_disarm`]); never completes
/// without a timeout. Both [`run_subprocess`] and the cross-user helper's
/// loop wait on it.
pub(crate) async fn action_timeout(timeout: Option<Duration>, disarm: Option<CancellationToken>) {
    let Some(d) = timeout else {
        return std::future::pending().await;
    };
    match disarm {
        None => tokio::time::sleep(d).await,
        Some(disarm) => {
            tokio::select! {
                biased;
                () = disarm.cancelled() => std::future::pending().await,
                () = tokio::time::sleep(d) => {}
            }
        }
    }
}

/// See [`SubprocessConfig::after_exit_drain`].
pub(crate) type DrainSlot = std::sync::Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;

/// The least that is read, when a daemon's exit is seen, of the bytes its
/// stdout pipe can give at once, as the instance's own output (Template
/// Schemas §4.6 item 4 case 2): 65,536 bytes, besides what the reader
/// already holds (see [`read_at_exit`]). The cost is that the run's return,
/// and so every decision on the exit, waits for those lines to be filtered
/// and logged: well under a second for a full 64 KB pipe of one-byte lines
/// on a loaded host. What is left, and what a child writes later, goes to
/// the drain task.
const READ_AT_EXIT_MIN_BYTES: usize = 65_536;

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
/// `run_subprocess` has seen the exit ([`recorded_process_exited`]), and
/// whether it has collected the exit ([`exited_watch`](Self::exited_watch)),
/// or that may have to kill the process tree synchronously: a Session
/// cleaned up or dropped with a daemon still running (RFC 0014).
#[derive(Clone, Debug)]
pub(crate) struct PidSlot {
    state: std::sync::Arc<std::sync::Mutex<PidState>>,
    /// Set to `true`, and never back, once `run_subprocess` has collected
    /// the process's exit, for every action as soon as the loop has waited
    /// for it, while it may still read what is left of the output
    /// ([`PidState::Exited`]), or in the final wait.
    exited: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for PidSlot {
    fn default() -> Self {
        Self {
            state: std::sync::Arc::default(),
            exited: std::sync::Arc::new(tokio::sync::watch::Sender::new(false)),
        }
    }
}

impl PidSlot {
    /// A slot whose process has been waited for with `code`, as
    /// [`PidGuard::exited`] leaves it, for a test of a caller's kernel
    /// check without a process.
    #[cfg(test)]
    pub(crate) fn exited_for_test(code: Option<i32>) -> Self {
        let slot = Self::default();
        *lock_slot(&slot) = PidState::Exited(code);
        slot
    }

    /// A receiver that becomes `true` once `run_subprocess` has collected
    /// the recorded process's exit, whatever still holds its output, and
    /// before it returns the result.
    pub(crate) fn exited_watch(&self) -> tokio::sync::watch::Receiver<bool> {
        self.exited.subscribe()
    }
}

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
    /// (`None` when it was ended by a signal): set as soon as the run has
    /// waited for it, while it may still read what is left of the output
    /// ([`SubprocessConfig::end_at_exit`]), and kept until another process
    /// is recorded, so a caller that asks after the run has reaped the
    /// process still learns that it exited ([`recorded_exit`]).
    Exited(Option<i32>),
}

fn lock_slot(slot: &PidSlot) -> std::sync::MutexGuard<'_, PidState> {
    slot.state.lock().unwrap_or_else(|p| p.into_inner())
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
        // The slot records no identity: on Windows the tree kill pins the
        // process's identity now, while it still runs.
        send_terminate(pid, pin_root_identity(pid));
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
    root_identity: RootIdentity,
}

impl PidGuard {
    #[cfg(test)]
    fn new(slot: Option<PidSlot>, pid: i32, root_identity: RootIdentity) -> Self {
        Self::with_kill_on_drop(slot, pid, root_identity, true)
    }

    fn with_kill_on_drop(
        slot: Option<PidSlot>,
        pid: i32,
        root_identity: RootIdentity,
        kill_on_drop: bool,
    ) -> Self {
        if let Some(slot) = &slot {
            let mut state = lock_slot(slot);
            if *state == PidState::Killed {
                drop(state);
                send_terminate(pid, root_identity);
            } else {
                *state = PidState::Running(pid);
            }
        }
        Self {
            slot,
            kill_on_drop,
            root_identity,
        }
    }

    /// The process has been waited for, and exited with `code`: nothing to
    /// kill, and the slot keeps the exit ([`PidState::Exited`]) and shows it
    /// collected ([`PidSlot::exited_watch`]).
    fn finished(mut self, code: Option<i32>) {
        if let Some(slot) = self.slot.take() {
            let mut state = lock_slot(&slot);
            if matches!(*state, PidState::Running(_) | PidState::Exited(_)) {
                *state = PidState::Exited(code);
            }
            drop(state);
            slot.exited.send_replace(true);
        }
    }

    /// The process has exited with `code` and been waited for, while the
    /// run reads what is left of its output.
    fn exited(&self, code: Option<i32>) {
        if let Some(slot) = &self.slot {
            let mut state = lock_slot(slot);
            if matches!(*state, PidState::Running(_)) {
                *state = PidState::Exited(code);
            }
            drop(state);
            slot.exited.send_replace(true);
        }
    }

    /// The process has been waited for after its output closed: its exit is
    /// collected ([`PidSlot::exited_watch`]).
    fn waited(&self) {
        if let Some(slot) = &self.slot {
            slot.exited.send_replace(true);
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
                    send_terminate(pid, self.root_identity);
                }
            }
        }
    }
}

/// Whether the process recorded in `slot` has exited, without waiting for
/// it: the exit is left for [`run_subprocess`] to collect. `true` once
/// `run_subprocess` has collected it while it reads the remaining output
/// ([`PidState::Exited`]); `false` when no process is recorded. On POSIX a non-reaping `waitid(WNOWAIT)`. On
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
    #[cfg_attr(
        windows,
        allow(
            dead_code,
            reason = "Windows' wait_nowait reads a process's exit code, not the child table"
        )
    )]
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

    /// The pinned identity of the command process. POSIX kills address the process
    /// group, which `setsid` gave the command, so there is nothing to pin.
    #[derive(Clone, Copy)]
    pub struct RootIdentity;

    /// Pin the command's identity right after spawn. A no-op on POSIX.
    pub fn pin_root_identity(_pid: i32) -> RootIdentity {
        RootIdentity
    }

    /// Send SIGKILL to the process group.
    pub fn send_terminate(pid: i32, _root_identity: RootIdentity) {
        let _ = terminate_process_group(pid);
    }

    /// Whether child `pid` is known to have exited, without reaping it: on
    /// POSIX the same as [`process_exited`], which reads as running when it
    /// cannot tell.
    pub fn process_surely_exited(pid: i32) -> bool {
        process_exited(pid)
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
    pub fn send_notify(pid: i32, _root_identity: RootIdentity) {
        let _ = notify_process_group(pid);
    }

    /// Spawn a delayed SIGKILL after a grace period.
    pub fn spawn_delayed_terminate(pid: i32, delay: Duration, _root_identity: RootIdentity) {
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

    /// Whether process `pid` is known to have exited: its exit code was
    /// read and is not `STILL_ACTIVE`. A process that cannot be opened or
    /// queried, or that exited with code 259, reads as running, so a caller
    /// that would skip a cancel for an exit errs towards acting on it.
    pub fn process_surely_exited(pid: i32) -> bool {
        let Ok(pid) = u32::try_from(pid) else {
            return false;
        };
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_INFORMATION, false, pid) else {
                return false;
            };
            let mut code = 0u32;
            let read = GetExitCodeProcess(h, &mut code).is_ok();
            let _ = CloseHandle(h);
            read && code != STILL_ACTIVE.0 as u32
        }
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

    /// The command's creation time, read right after spawn while the live `Child`
    /// pins its PID. Tree kills pass it as the root identity so they still find the
    /// command's descendants after the command has exited and been reaped (a reaped
    /// `tokio::process::Child` no longer holds the process handle). `None` means the
    /// query was denied, for example for a protected process. See
    /// specs/sessions/subprocess.md § Root identity.
    pub type RootIdentity = Option<u64>;

    /// Pin the command's identity right after spawn.
    pub fn pin_root_identity(pid: i32) -> RootIdentity {
        super::process_tree_win::process_creation_time(pid as u32)
    }

    /// Terminate: kill the entire process tree.
    pub fn send_terminate(pid: i32, root_identity: RootIdentity) {
        kill_process_tree(pid as u32, root_identity);
    }

    /// Notify: send CTRL_BREAK_EVENT for graceful shutdown.
    pub fn send_notify(pid: i32, root_identity: RootIdentity) {
        if !send_ctrl_break(pid as u32) {
            log::warn!(target: "openjd.sessions", "Failed to send CTRL_BREAK to pid {pid}, falling back to terminate");
            send_terminate(pid, root_identity);
        }
    }

    /// Delayed terminate: kill the process tree after a grace period, validated
    /// against the identity pinned at spawn so a PID recycled during the grace
    /// period is never walked.
    pub fn spawn_delayed_terminate(pid: i32, delay: Duration, root_identity: RootIdentity) {
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            match root_identity {
                Some(ct) => {
                    // collect_tree_validated re-reads the root and walks
                    // nothing unless it still reports `ct`, or seeds the walk
                    // with `ct` when the root has exited.
                    kill_process_tree(pid as u32, Some(ct));
                }
                None => {
                    // With nothing to pin, don't walk the tree.
                    log::warn!(target: "openjd.sessions", "Delayed terminate for pid {pid}: root creation time could not be queried at spawn (access denied?); no identity to validate against, so the tree will not be walked after the grace period");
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
        merged_output_pipe(cmd).map(|read_std| {
            Box::new(tokio::fs::File::from_std(read_std))
                as Box<dyn tokio::io::AsyncRead + Unpin + Send>
        })
    }

    /// The merged output's async reader.
    type OutputReader = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

    /// [`configure_command`] for a daemon's `onDaemonRun` (RFC 0014): the
    /// merged pipe is read through a [`CountedPipe`](crate::counted_pipe::CountedPipe),
    /// so the read at its exit can count the bytes waiting
    /// ([`read_at_exit`](super::read_at_exit)), as `FIONREAD` does on POSIX.
    /// The `CountedPipe` is returned with the reader; `None` for it when
    /// the pipe could not be merged (the caller then reads `stdout`
    /// uncounted). An error when the reader's thread cannot start.
    pub fn configure_daemon_command(
        cmd: &mut Command,
    ) -> std::io::Result<(
        Option<OutputReader>,
        Option<crate::counted_pipe::CountedPipe<std::fs::File>>,
    )> {
        // SAFETY: only Win32 pipe and handle calls on handles it creates.
        match unsafe { merged_output_pipe(cmd) } {
            Some(read_std) => {
                let (reader, counted) = super::CountedPipeReader::spawn(read_std)?;
                Ok((Some(Box::new(reader)), Some(counted)))
            }
            None => Ok((None, None)),
        }
    }

    /// Set CREATE_NEW_PROCESS_GROUP and point the child's stdout and stderr
    /// at the write end of one new pipe; return its read end. `None` when
    /// the pipe cannot be created: the child then gets a stdout and a
    /// stderr pipe of its own, as `Stdio::piped()`.
    ///
    /// # Safety
    /// Win32 calls on the handles it creates; no pre_exec.
    unsafe fn merged_output_pipe(cmd: &mut Command) -> Option<std::fs::File> {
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
        let read_owned = OwnedHandle::from_raw_handle(read_handle.0);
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
            return Some(std::fs::File::from(read_owned));
        }
        let write_owned_dup = OwnedHandle::from_raw_handle(write_handle_dup.0);
        let write_stdio_stderr = std::process::Stdio::from(write_owned_dup);

        cmd.stdout(write_stdio_stdout);
        cmd.stderr(write_stdio_stderr);

        Some(std::fs::File::from(read_owned))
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

/// Give `cmd` this process's environment with `env_vars` applied: a `Some`
/// value sets the variable, and `None` removes it.
///
/// The child inherits every variable `env_vars` doesn't name unchanged, as
/// the operating system holds it, including names and values that aren't
/// valid Unicode. `std::process::Command` merges the changes into the
/// inherited environment when it spawns, comparing names the way the
/// platform does (case-insensitively on Windows).
fn apply_env_vars(cmd: &mut Command, env_vars: &HashMap<String, Option<String>>) {
    for (name, value) in env_vars {
        match value {
            Some(value) => {
                cmd.env(name, value);
            }
            None => {
                cmd.env_remove(name);
            }
        }
    }
}

/// Run a subprocess asynchronously with real-time stdout streaming through an ActionFilter.
///
/// Spawns the process with `config.env_vars` applied to this process's environment
/// (see `apply_env_vars`), streams stdout line-by-line through the ActionFilter,
/// supports cancellation and timeout, and uses process groups (setsid) for proper
/// signal delivery. The command's exit decides the action's status.
/// After that exit, stdout is drained for at most `STDOUT_GRACE_TIME` before this
/// function returns the result, so a descendant that inherited stdout cannot hold the
/// action open. If stdout reaches EOF first, the command keeps running until it exits,
/// times out, or is canceled.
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
    // A daemon's merged pipe on Windows, read through a `CountedPipe` so
    // its exit read can count what is waiting (`read_at_exit`).
    #[cfg(windows)]
    let exit_count: Option<crate::counted_pipe::CountedPipe<std::fs::File>>;
    #[allow(unused_mut)]
    let (mut child, pid, stdout_for_reading): (
        Option<tokio::process::Child>,
        i32,
        Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>,
    ) = {
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..]);
        apply_env_vars(&mut cmd, &config.env_vars);
        if let Some(dir) = &config.working_dir {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        let merged_reader = if config.daemon_process && !config.end_at_exit {
            let (reader, count) = configure_daemon_command(&mut cmd).map_err(|e| {
                crate::session_tagged_log!(
                    info,
                    session_id,
                    tag,
                    LogContent::EXCEPTION_INFO | LogContent::PROCESS_CONTROL,
                    "Process failed to start: '{}': could not start its output reader: {}",
                    args[0],
                    e
                );
                SessionError::SubprocessStart {
                    command: args[0].clone(),
                    source: e,
                }
            })?;
            exit_count = count;
            reader
        } else {
            exit_count = None;
            unsafe { configure_command(&mut cmd, true) }
        };
        #[cfg(not(windows))]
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
    let root_identity = pin_root_identity(pid);
    let pid_guard = PidGuard::with_kill_on_drop(
        config.pid_slot.clone(),
        pid,
        root_identity,
        config.daemon_process,
    );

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
    let mut command_exit_status = None;
    // With `end_at_exit`, whether the read loop has seen the command exit:
    // from then on a cancel is not acted on.
    let mut exited_at_end = false;
    // With `end_at_exit`, whether the timeout came due in the poll that
    // also saw the command exit, before the exit was collected: the exit
    // won, and the timeout, already due, is not acted on.
    let mut timeout_due_at_exit = false;
    // The cancel's time limit, watched after the first cancel so that a
    // later, shorter one (an urgent cancel) still applies.
    let mut cancel_limit_rx = config.cancel_request_rx.clone();
    // When the drain of the remaining output ends, once one is due: after a
    // cancel, a timeout, or the exit of a canceled action. A later event can
    // only bring it forward.
    let mut drain_at: Option<tokio::time::Instant> = None;
    // A daemon's `onDaemonRun`, whose exit `read_at_exit` reads; a daemon's
    // `onDaemonHealthCheck` also ends at its exit, by `end_at_exit`.
    let daemon_run = config.daemon_process && !config.end_at_exit;

    if let Some(stdout) = stdout_for_reading {
        let mut reader = BufReader::new(stdout);
        let mut pending_line = BoundedLine::default();

        // Create timeout future once, pin it for reuse across loop iterations
        let timeout_fut = action_timeout(config.timeout, config.timeout_disarm.clone());
        tokio::pin!(timeout_fut);

        // Grace period for stdout to drain after process termination.
        // On Windows, killed processes (especially MSYS2 sh.exe) may leave
        // inherited pipe handles open in orphaned child processes, preventing
        // EOF. This deadline ensures we don't hang forever.
        let drain_deadline = tokio::time::sleep(Duration::MAX);
        tokio::pin!(drain_deadline);

        // The loop ends after the command has exited and its output is settled. If the
        // command exits first, `command_exit_drain_deadline` bounds how long output is
        // drained from descendants that inherited the stream. If stdout reaches EOF
        // first, the loop keeps waiting for command exit while cancel and timeout remain
        // selectable. `Child::wait` is cancel-safe, so the pinned future survives other
        // branches winning the select.
        let have_child = child.is_some();
        let command_wait = async {
            match child.as_mut() {
                Some(command) => command.wait().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(command_wait);
        let command_exit_drain_deadline = tokio::time::sleep(Duration::MAX);
        tokio::pin!(command_exit_drain_deadline);
        // `end_at_exit`: once the command has exited, the drain also ends
        // when `exit_idle` passes with no line read.
        let exit_idle = tokio::time::sleep(Duration::MAX);
        tokio::pin!(exit_idle);
        let mut stdout_done = false;
        let collect = config.debug_collect_stdout;

        loop {
            tokio::select! {
                biased;

                // A daemon's action ends at its exit (below), never by a drain.
                _ = &mut drain_deadline, if drain_at.is_some() && !config.daemon_process => {
                    // A descendant outside the process group can still hold stdout
                    // here; flush the newline-less final line like the other exits.
                    if pending_line.is_started() {
                        emit_line(&mut pending_line, filter, session_id, tag, &message_tx, &mut saw_fail, collect.then_some(&mut stdout_collected));
                    }
                    crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL,
                        "Stdout drain grace period expired, stopping read loop");
                    break;
                }

                _ = cancel_token.cancelled(), if !cancel_requested && !exited_at_end => {
                    // With `end_at_exit`, an exit that is due with the cancel
                    // is the action's end (lifecycle constraint 10: the
                    // action has exited once its process has, whoever still
                    // holds its output): the cancel is not acted on, and the
                    // exit branch below collects the exit.
                    if exit_is_due_with(
                        config.end_at_exit,
                        command_exit_status.is_some(),
                        || surely_exited_in_poll(pid, command_exit_status.is_some()),
                    ) {
                        exited_at_end = true;
                        continue;
                    }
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
                            send_terminate(pid, root_identity);
                            terminate_sent = true;
                        }
                        (CancelMethod::Terminate, _) => {
                            crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Sending SIGKILL to process group {}", pid);
                            send_terminate(pid, root_identity);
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
                            send_notify(pid, root_identity);
                            spawn_delayed_terminate(pid, delay, root_identity);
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
                }, if cancel_requested && !terminate_sent && cancel_limit_rx.is_some() && !exited_at_end => {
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
                                send_terminate(pid, root_identity);
                                terminate_sent = true;
                            } else {
                                crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Cancel time limit shortened to {:?}", limit);
                                spawn_delayed_terminate(pid, limit, root_identity);
                            }
                            drain_at = Some(at);
                            drain_deadline.as_mut().reset(at);
                        }
                    }
                }

                _ = &mut timeout_fut, if !cancel_requested && !timed_out && !timeout_due_at_exit => {
                    // As for the cancel: with `end_at_exit`, an exit due with
                    // the timeout, and not yet collected, is the action's
                    // end. A timeout that comes due once the exit has been
                    // collected, during the drain, is acted on as before the
                    // exit (Template Schemas §5: the Action's timeout
                    // continues to apply during the drain): the group is
                    // terminated, and the drain deadline it arms ends the
                    // read. See `exit_is_due_with`.
                    if exit_is_due_with(
                        config.end_at_exit,
                        command_exit_status.is_some(),
                        || surely_exited_in_poll(pid, command_exit_status.is_some()),
                    ) {
                        exited_at_end = true;
                        timeout_due_at_exit = true;
                        continue;
                    }
                    timed_out = true;
                    cancel_requested = true;
                    let at = tokio::time::Instant::now() + STDOUT_DRAIN_AFTER_KILL;
                    drain_at = Some(at);
                    drain_deadline.as_mut().reset(at);
                    crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL, "Action timed out, sending SIGKILL to process group");
                    send_terminate(pid, root_identity);
                    terminate_sent = true;
                }

                status = &mut command_wait, if command_exit_status.is_none() => {
                    match status {
                        Ok(status) => {
                            command_exit_status = Some(status);
                            pid_guard.exited(status.code());
                            // With `end_at_exit`, from the exit on a cancel is
                            // not acted on; the timeout still is.
                            if config.end_at_exit {
                                exited_at_end = true;
                            }
                            // §4.6 item 4 case 5: what is left of the daemon's
                            // process group (on Windows, its process tree) is ended
                            // before its output is read, so a child it left in the
                            // background neither outlives it, holding its output
                            // and its ports, nor writes into the read below.
                            if daemon_run && terminate_rest_of_group(pid, root_identity) {
                                crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL,
                                    "Sent a terminate to what was left of process group {} after the process exited", pid);
                            }
                            if stdout_done {
                                // A daemon whose output had closed reads
                                // nothing at its exit: the read is over now.
                                if let Some(r) = config.exit_read.as_deref().filter(|_| daemon_run) {
                                    r.run_returned();
                                }
                                break;
                            }
                            if daemon_run {
                                // The run ends at the daemon's exit. What its pipe
                                // gives at once counts as its own output (§4.6 item 4
                                // case 2); what a child writes later goes to the
                                // drain task.
                                #[cfg(unix)]
                                let (in_pipe, wait_until) = (pipe_bytes_waiting(stdout_fd), None);
                                // On Windows the counted bytes reach the reader
                                // through its thread, so the read waits for them,
                                // for as long as an uncounted read may take.
                                #[cfg(windows)]
                                let (in_pipe, wait_until) = {
                                    let n = exit_count.as_ref().and_then(|c| c.count_within(COUNT_LOCK_WAIT));
                                    (n, n.map(|_| tokio::time::Instant::now() + STDOUT_GRACE_TIME))
                                };
                                #[cfg(not(any(unix, windows)))]
                                let (in_pipe, wait_until): (Option<usize>, Option<tokio::time::Instant>) = (None, None);
                                let mut emit = |line: &mut BoundedLine| {
                                    emit_line(line, filter, session_id, tag, &message_tx, &mut saw_fail, collect.then_some(&mut stdout_collected));
                                };
                                let exit_read = config.exit_read.as_deref();
                                if let Some(r) = exit_read {
                                    let _ = r.collected_at.set(tokio::time::Instant::now());
                                }
                                stdout_done |= read_at_exit(&mut reader, &mut pending_line, in_pipe, wait_until, exit_read, &mut emit).await;
                                if let Some(r) = exit_read {
                                    let _ = r.over_at.set(tokio::time::Instant::now());
                                }
                                if stdout_done && pending_line.is_started() {
                                    // A part after the last newline at EOF is not the
                                    // instance's own output (case 2): logged, and
                                    // redacted, but not honored.
                                    log_line_unhonored(&mut pending_line, filter, session_id, tag);
                                }
                                if !stdout_done {
                                    let drain = tokio::spawn(drain_after_exit(
                                        reader,
                                        std::mem::take(&mut pending_line),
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
                            let now = tokio::time::Instant::now();
                            command_exit_drain_deadline.as_mut().reset(now + STDOUT_GRACE_TIME);
                            if config.end_at_exit {
                                exit_idle.as_mut().reset(now + EXIT_DRAIN_IDLE);
                            }
                            // After a cancel, the rest of the output is drained
                            // for a short time, however long the cancel's notify
                            // period was.
                            if cancel_requested {
                                let at = now + STDOUT_DRAIN_AFTER_KILL;
                                if drain_at.is_none_or(|current| at < current) {
                                    drain_at = Some(at);
                                    drain_deadline.as_mut().reset(at);
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }

                _ = &mut command_exit_drain_deadline, if command_exit_status.is_some() => {
                    if pending_line.is_started() {
                        emit_line(&mut pending_line, filter, session_id, tag, &message_tx, &mut saw_fail, collect.then_some(&mut stdout_collected));
                    }
                    crate::session_tagged_log!(warn, session_id, tag, LogContent::PROCESS_CONTROL,
                        "Command exited but stdout is still open after {:?}; ending action",
                        STDOUT_GRACE_TIME);
                    break;
                }

                // `read_line_capped_upto` with no limit reads what
                // `read_line_capped` reads, and tells a part ended by EOF
                // (`Tail`) from a line ended by its newline.
                n = read_line_capped_upto(&mut reader, &mut pending_line, usize::MAX), if !stdout_done => {
                    let n = match n {
                        // A daemon's line ends only at its newline (Template
                        // Schemas §4.6 item 4 case 2): a part EOF ends is
                        // logged, but its message is not honored, whether
                        // EOF is read before or after the exit is seen.
                        Ok(ReadUpTo::Tail(_)) if daemon_run => {
                            log_line_unhonored(&mut pending_line, filter, session_id, tag);
                            Ok(false)
                        }
                        Ok(ReadUpTo::Line(_) | ReadUpTo::Tail(_)) => Ok(true),
                        // `Limit` does not come with no limit.
                        Ok(ReadUpTo::Eof | ReadUpTo::Limit) => Ok(false),
                        Err(e) => Err(e),
                    };
                    match n {
                        // A line: one that ended with a newline, or the final,
                        // newline-less one at EOF.
                        Ok(true) => {
                            emit_line(&mut pending_line, filter, session_id, tag, &message_tx, &mut saw_fail, collect.then_some(&mut stdout_collected));
                            if exited_at_end {
                                exit_idle.as_mut().reset(tokio::time::Instant::now() + EXIT_DRAIN_IDLE);
                            }
                        }
                        // EOF with no line started.
                        Ok(false) => stdout_done = true,
                        Err(_) => stdout_done = true,
                    }
                    if stdout_done && (command_exit_status.is_some() || !have_child) {
                        break;
                    }
                    // A line read from the reader's buffer does not touch the
                    // pipe, so it costs no cooperative budget: charge it here,
                    // so an action that floods its output yields to the
                    // runtime's timers (the drain deadlines above), process
                    // reaping and other actions.
                    tokio::task::consume_budget().await;
                }

                _ = &mut exit_idle, if exited_at_end => {
                    if pending_line.is_started() {
                        emit_line(&mut pending_line, filter, session_id, tag, &message_tx, &mut saw_fail, collect.then_some(&mut stdout_collected));
                    }
                    crate::session_tagged_log!(info, session_id, tag, LogContent::PROCESS_CONTROL,
                        "The process has exited and its output is still open; stopping read loop");
                    break;
                }
            }
        }
    }

    // The loop above returns the command's status unless it ended early on a wait error
    // or a cancelation drain deadline. Reap the command here in those cases.
    let exit_status = if command_exit_status.is_some() {
        if config.end_at_exit && !cancel_requested && terminate_rest_of_group(pid, root_identity) {
            // The process exited on its own: what it left running is ended
            // now (How Jobs Are Run "Service failure and restart" step 3,
            // lifecycle constraint 7). After a cancel, the cancelation
            // method's own terminate of the group applies (lifecycle
            // constraint 10: canceling reaches a descendant only as the
            // cancelation method in use says).
            crate::session_tagged_log!(
                info,
                session_id,
                tag,
                LogContent::PROCESS_CONTROL,
                "Sent a terminate to what was left of process group {} after the process exited",
                pid
            );
        }
        command_exit_status
    } else if let Some(ref mut c) = child {
        let status = match tokio::time::timeout(final_wait_grace(terminate_sent), c.wait()).await {
            Ok(Ok(s)) => Some(s),
            Ok(Err(_)) => {
                send_terminate(pid, root_identity);
                None
            }
            Err(_) => {
                send_terminate(pid, root_identity);
                c.wait().await.ok()
            }
        };
        pid_guard.waited();
        status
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

    // A cancel that comes once the process has exited, with `end_at_exit`,
    // is not acted on: the action keeps its own exit.
    let canceled = cancel_requested || (!exited_at_end && cancel_token.is_cancelled());
    let state = if let Some(state) = stop_requested_state(timed_out, canceled) {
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

/// How long the final wait of `run_subprocess` gives the command to exit before it is
/// terminated. If the read loop already issued `send_terminate` (timeout, urgent
/// cancel, or `Terminate` cancel), the child should be dead and only needs to be
/// reaped, so the short `STDOUT_GRACE_TIME_POST_TERMINATE` is plenty. Otherwise the
/// command gets `STDOUT_GRACE_TIME` to accommodate graceful shutdown
/// (`NotifyThenTerminate`).
fn final_wait_grace(terminate_sent: bool) -> Duration {
    if terminate_sent {
        STDOUT_GRACE_TIME_POST_TERMINATE
    } else {
        STDOUT_GRACE_TIME
    }
}

/// Handle one line the read loop has read into `line`: take its text
/// ([`take_text`], which leaves `line` empty), filter it (messages go to
/// `message_tx`), log it, and collect it when `collected` is given.
fn emit_line(
    line: &mut BoundedLine,
    filter: &mut ActionFilter,
    session_id: &str,
    tag: crate::logging::LogTag<'_>,
    message_tx: &mpsc::UnboundedSender<ActionMessage>,
    saw_fail: &mut bool,
    collected: Option<&mut String>,
) {
    let line = take_text(line);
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

/// Handle one line of a daemon's output that is not its own output (Template
/// Schemas §4.6 item 4 cases 2 and 4): filter it, so an
/// `openjd_redacted_env` value in it is registered and redacted, and log it
/// under the action's tags, but honor none of its messages.
fn log_line_unhonored(
    line: &mut BoundedLine,
    filter: &mut ActionFilter,
    session_id: &str,
    tag: crate::logging::LogTag<'_>,
) {
    let (message_tx, mut message_rx) = mpsc::unbounded_channel::<ActionMessage>();
    let mut saw_fail = false;
    emit_line(
        line,
        filter,
        session_id,
        tag,
        &message_tx,
        &mut saw_fail,
        None,
    );
    // The messages are not honored; the filter has already registered a
    // value to redact.
    while message_rx.try_recv().is_ok() {}
}

/// Read what a daemon's output still carries after its exit, for at most
/// [`STDOUT_DRAIN_AFTER_KILL`] (see [`SubprocessConfig::after_exit_drain`]):
/// each line is filtered (so it is redacted) and logged under the action's
/// tags, and no message is honored: the value of an `openjd_redacted_env`
/// is redacted because `filter` registers it as it filters the line, in its
/// own values and in the Session's [`SharedRedactions`](crate::action_filter::SharedRedactions).
/// `line` is the read loop's partial line.
async fn drain_after_exit<R: tokio::io::AsyncRead + Unpin>(
    mut reader: BufReader<R>,
    mut line: BoundedLine,
    mut filter: ActionFilter,
    session_id: String,
) {
    let action_tag = filter.action_tag().map(str::to_string);
    let session_tag = filter.session_tag().map(str::to_string);
    let tag = crate::logging::LogTag {
        session: session_tag.as_deref(),
        action: action_tag.as_deref(),
    };
    let deadline = tokio::time::sleep(STDOUT_DRAIN_AFTER_KILL);
    tokio::pin!(deadline);
    let emit = |line: &mut BoundedLine, filter: &mut ActionFilter| {
        log_line_unhonored(line, filter, &session_id, tag);
    };
    loop {
        tokio::select! {
            biased;
            _ = &mut deadline => break,
            n = read_line_capped(&mut reader, &mut line) => {
                match n {
                    Ok(false) | Err(_) => break,
                    Ok(true) => {
                        emit(&mut line, &mut filter);
                        tokio::task::consume_budget().await;
                    }
                }
            }
        }
    }
    // A partial last line, without its newline when the drain ends, is
    // logged too, rather than dropped.
    if line.is_started() {
        emit(&mut line, &mut filter);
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
    /// `line`'s kept bytes, leaving it empty for the next line.
    fn taken(line: &mut BoundedLine) -> Vec<u8> {
        let bytes = kept_bytes(line).to_vec();
        line.clear();
        bytes
    }

    /// A limit before a line's newline leaves the part read in `line`, and
    /// the next read, limited or not, continues the same line; a limit at
    /// or after the newline returns the line with the bytes consumed for
    /// it, its newline included.
    #[tokio::test]
    async fn read_line_capped_upto_stops_at_the_limit_mid_line() {
        let input = b"abc\ndefgh\nij\n";
        let mut reader = tokio::io::BufReader::with_capacity(3, &input[..]);
        let mut line = BoundedLine::default();
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 4)
                .await
                .unwrap(),
            ReadUpTo::Line(4)
        );
        assert_eq!(taken(&mut line), b"abc");
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 2)
                .await
                .unwrap(),
            ReadUpTo::Limit
        );
        assert_eq!(line.bytes(), b"de");
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 2)
                .await
                .unwrap(),
            ReadUpTo::Limit
        );
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(taken(&mut line), b"defgh");
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 100)
                .await
                .unwrap(),
            ReadUpTo::Line(3)
        );
        assert_eq!(taken(&mut line), b"ij");
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 100)
                .await
                .unwrap(),
            ReadUpTo::Eof
        );
    }

    /// A line longer than `LOG_LINE_MAX_LENGTH` inside the limit is
    /// consumed whole, up to its newline, and keeps the first
    /// `LOG_LINE_MAX_LENGTH` bytes, as `read_line_capped` keeps them; the
    /// next line is read whole.
    #[tokio::test]
    async fn read_line_capped_upto_cuts_a_long_line_inside_the_limit() {
        let mut input = vec![b'a'; 200_000];
        input.extend_from_slice(b"\nnext\n");
        let mut reader = tokio::io::BufReader::with_capacity(1000, &input[..]);
        let mut line = BoundedLine::default();
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, input.len())
                .await
                .unwrap(),
            ReadUpTo::Line(200_001)
        );
        assert!(line.is_cut());
        assert_eq!(taken(&mut line), vec![b'a'; LOG_LINE_MAX_LENGTH]);
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, usize::MAX)
                .await
                .unwrap(),
            ReadUpTo::Line(5)
        );
        assert_eq!(taken(&mut line), b"next");
    }

    /// A last part without a newline is returned at EOF as a `Tail`, with
    /// the bytes this call consumed for it, also when the limit is exactly
    /// its length, and when an earlier limited call started it.
    #[tokio::test]
    async fn read_line_capped_upto_returns_a_final_part_without_a_newline_as_a_tail() {
        let mut reader = tokio::io::BufReader::new(&b"tail"[..]);
        let mut line = BoundedLine::default();
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 2)
                .await
                .unwrap(),
            ReadUpTo::Limit
        );
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 2)
                .await
                .unwrap(),
            ReadUpTo::Limit
        );
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 2)
                .await
                .unwrap(),
            ReadUpTo::Tail(0)
        );
        assert_eq!(taken(&mut line), b"tail");
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 2)
                .await
                .unwrap(),
            ReadUpTo::Eof
        );
    }

    /// What `read_at_exit` hands on from `reader` with `in_pipe` bytes
    /// counted: the lines, whether the output closed, and the line left
    /// unfinished.
    async fn at_exit<R: tokio::io::AsyncRead + Unpin>(
        reader: &mut BufReader<R>,
        in_pipe: Option<usize>,
    ) -> (Vec<Vec<u8>>, bool, Vec<u8>) {
        let mut line = BoundedLine::default();
        let mut lines = Vec::new();
        let closed = read_at_exit(reader, &mut line, in_pipe, None, None, &mut |l| {
            lines.push(taken(l))
        })
        .await;
        (lines, closed, line.bytes().to_vec())
    }

    /// The Windows exit read of a daemon, driven here through a POSIX pipe:
    /// a [`CountedPipeReader`] counts the bytes its `BufReader` has not
    /// framed, and `read_at_exit`, waiting for them with `wait_until`,
    /// reads those and no byte written after the count. With "a\nb" read
    /// into the `BufReader` and "c\nd\n" waiting, then "e\n" written after
    /// the count, the lines are `a`, `bc` and `d`, and `e` stays unread.
    #[tokio::test]
    async fn a_counted_pipe_exit_read_takes_the_counted_bytes_only() {
        use std::io::Write;
        let (pipe_reader, mut writer) = crate::counted_pipe::test_pipe();
        let (reader, counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        let mut reader = BufReader::new(reader);
        writer.write_all(b"a\nb").unwrap();
        // Take "a\n" as a line read before the exit, leaving "b" partly read.
        let mut line = BoundedLine::default();
        assert_eq!(
            read_line_capped_upto(&mut reader, &mut line, 2)
                .await
                .unwrap(),
            ReadUpTo::Line(2)
        );
        assert_eq!(taken(&mut line), b"a");
        writer.write_all(b"c\nd\n").unwrap();
        let in_pipe = counted.count().unwrap();
        let held = reader.buffer().len();
        assert_eq!(held + in_pipe, 5, "held {held}, counted {in_pipe}");
        writer.write_all(b"e\n").unwrap();
        let mut lines = Vec::new();
        let wait_until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let closed = read_at_exit(
            &mut reader,
            &mut line,
            Some(in_pipe),
            Some(wait_until),
            None,
            &mut |l| lines.push(taken(l)),
        )
        .await;
        assert_eq!(lines, [b"bc".to_vec(), b"d".to_vec()]);
        assert!(!closed);
        assert!(!line.is_started());
        // "e\n" is left for the drain.
        assert_eq!(counted.count().unwrap() + reader.buffer().len(), 2);
    }

    /// Past the minimum, an end that comes while a counted read waits stops
    /// the wait: with the minimum and 7 more bytes counted, 100 more that
    /// never come, and `due` 200 ms in, the read returns at `due`, not at
    /// `wait_until` 30 s in.
    #[tokio::test(start_paused = true)]
    async fn a_counted_exit_read_that_waits_stops_when_its_end_comes() {
        use std::io::Write;
        let (pipe_reader, mut writer) = crate::counted_pipe::test_pipe();
        let (reader, counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        let mut reader = BufReader::new(reader);
        let input = b"x\n".repeat(READ_AT_EXIT_MIN_BYTES / 2 + 3);
        let writing = std::thread::spawn(move || {
            writer.write_all(&input).unwrap();
            writer
        });
        let started = tokio::time::Instant::now();
        // Wait for the writer in real time: paused tokio time does not move.
        let writer = writing.join().unwrap();
        let in_pipe = counted.count().unwrap() + 100;
        let end = ExitRead::default();
        end.due
            .set(started + std::time::Duration::from_millis(200))
            .unwrap();
        let mut line = BoundedLine::default();
        let mut lines = 0;
        let wait_until = started + std::time::Duration::from_secs(30);
        let closed = read_at_exit(
            &mut reader,
            &mut line,
            Some(in_pipe),
            Some(wait_until),
            Some(&end),
            &mut |l| {
                taken(l);
                lines += 1;
            },
        )
        .await;
        assert!(!closed);
        assert!(lines >= READ_AT_EXIT_MIN_BYTES / 2, "{lines}");
        let took = tokio::time::Instant::now() - started;
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
        drop(writer);
    }

    /// Below the minimum, an end that has come does not stop a counted read
    /// that waits: with the end already canceled and the minimum's lines
    /// counted, half of them written 300 ms later, all of them are read.
    #[tokio::test]
    async fn a_counted_exit_read_below_its_minimum_waits_though_its_end_came() {
        use std::io::Write;
        let (pipe_reader, mut writer) = crate::counted_pipe::test_pipe();
        let (reader, _counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        let mut reader = BufReader::new(reader);
        let half = b"x\n".repeat(READ_AT_EXIT_MIN_BYTES / 4);
        writer.write_all(&half).unwrap();
        let second = half.clone();
        let writing = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            writer.write_all(&second).unwrap();
            writer
        });
        let end = ExitRead::default();
        end.end.cancel();
        let mut line = BoundedLine::default();
        let mut lines = 0;
        let wait_until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let closed = read_at_exit(
            &mut reader,
            &mut line,
            Some(READ_AT_EXIT_MIN_BYTES),
            Some(wait_until),
            Some(&end),
            &mut |l| {
                taken(l);
                lines += 1;
            },
        )
        .await;
        assert!(!closed);
        assert_eq!(lines, READ_AT_EXIT_MIN_BYTES / 2);
        drop(writing.join().unwrap());
    }

    /// A line that crosses the minimum is read on past it, where an end
    /// stops the wait: one line of the minimum plus 50 bytes with no
    /// newline, 100 more counted that never come, and `due` 200 ms in: the
    /// read returns at `due` with the line still open, not at `wait_until`.
    #[tokio::test(start_paused = true)]
    async fn a_line_that_crosses_the_minimum_stops_when_its_end_comes() {
        use std::io::Write;
        let (pipe_reader, mut writer) = crate::counted_pipe::test_pipe();
        let (reader, counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        let mut reader = BufReader::new(reader);
        let input = vec![b'x'; READ_AT_EXIT_MIN_BYTES + 50];
        let writing = std::thread::spawn(move || {
            writer.write_all(&input).unwrap();
            writer
        });
        let started = tokio::time::Instant::now();
        let writer = writing.join().unwrap();
        let end = ExitRead::default();
        end.due
            .set(started + std::time::Duration::from_millis(200))
            .unwrap();
        let mut line = BoundedLine::default();
        let wait_until = started + std::time::Duration::from_secs(30);
        let closed = read_at_exit(
            &mut reader,
            &mut line,
            Some(READ_AT_EXIT_MIN_BYTES + 150),
            Some(wait_until),
            Some(&end),
            &mut |l| {
                taken(l);
            },
        )
        .await;
        assert!(!closed);
        assert!(line.is_started());
        // The line was read on past the minimum: none of it is left.
        assert_eq!(counted.count().unwrap() + reader.buffer().len(), 0);
        let took = tokio::time::Instant::now() - started;
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
        drop(writer);
    }

    /// A line that crosses the minimum is still bounded by the count: with
    /// the minimum plus 50 bytes and a newline counted, and "after\n" past
    /// the count, the long line is read and `after` is not.
    #[tokio::test]
    async fn a_line_that_crosses_the_minimum_ends_at_the_count() {
        use std::io::Write;
        let (pipe_reader, mut writer) = crate::counted_pipe::test_pipe();
        let (reader, counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        let mut reader = BufReader::new(reader);
        let mut input = vec![b'x'; READ_AT_EXIT_MIN_BYTES + 50];
        input.extend_from_slice(b"\nafter\n");
        let writing = std::thread::spawn(move || {
            writer.write_all(&input).unwrap();
            writer
        });
        let writer = writing.join().unwrap();
        let mut line = BoundedLine::default();
        let mut lines = 0;
        let wait_until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let closed = read_at_exit(
            &mut reader,
            &mut line,
            Some(READ_AT_EXIT_MIN_BYTES + 51),
            Some(wait_until),
            None,
            &mut |l| {
                taken(l);
                lines += 1;
            },
        )
        .await;
        assert!(!closed);
        assert_eq!(lines, 1);
        assert!(!line.is_started());
        assert_eq!(counted.count().unwrap() + reader.buffer().len(), 6);
        drop(writer);
    }

    /// When the counted bytes do not arrive by `wait_until`, the read stops
    /// there: a count larger than the pipe gives ends at the deadline with
    /// the lines it has.
    #[tokio::test(start_paused = true)]
    async fn a_counted_exit_read_that_waits_stops_at_its_deadline() {
        let (pipe_reader, writer) = crate::counted_pipe::test_pipe();
        let (reader, _counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        let mut reader = BufReader::new(reader);
        let mut line = BoundedLine::default();
        let mut lines = 0;
        let wait_until = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let closed = read_at_exit(
            &mut reader,
            &mut line,
            Some(100),
            Some(wait_until),
            None,
            &mut |l| {
                taken(l);
                lines += 1;
            },
        )
        .await;
        assert_eq!(lines, 0);
        assert!(!closed);
        assert!(tokio::time::Instant::now() >= wait_until);
        drop(writer);
    }

    /// A read smaller than a chunk takes the chunk in parts, in order, and
    /// marks each part handed on: 10 bytes read 3 at a time.
    #[tokio::test]
    async fn a_counted_pipe_reader_gives_a_chunk_out_in_parts() {
        use std::io::Write;
        use tokio::io::AsyncReadExt;
        let (pipe_reader, mut writer) = crate::counted_pipe::test_pipe();
        let (mut reader, counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        writer.write_all(b"0123456789").unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 3];
        while got.len() < 10 {
            let n = reader.read(&mut buf).await.unwrap();
            assert!(n > 0 && n <= 3, "{n}");
            got.extend_from_slice(&buf[..n]);
            assert_eq!(counted.count(), Some(10 - got.len()));
        }
        assert_eq!(got, b"0123456789");
    }

    /// A `CountedPipeReader` gives out every byte in order and reports the
    /// end when the write end closes.
    #[tokio::test]
    async fn a_counted_pipe_reader_reads_to_the_end() {
        use std::io::Write;
        use tokio::io::AsyncReadExt;
        let (pipe_reader, mut writer) = crate::counted_pipe::test_pipe();
        let (mut reader, counted) = CountedPipeReader::spawn(pipe_reader).unwrap();
        let data: Vec<u8> = (0..40_000u32).map(|i| (i % 253) as u8).collect();
        let to_write = data.clone();
        let writing = std::thread::spawn(move || {
            writer.write_all(&to_write).unwrap();
        });
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        writing.join().unwrap();
        assert_eq!(got, data);
        assert_eq!(counted.count(), Some(0));
    }

    /// With the bytes counted, an end canceled by the owner, or a timeout
    /// deadline already passed, stops the read once the minimum has been
    /// read, never inside it: with the minimum in two-byte
    /// lines and 100 more counted, a canceled end reads exactly the
    /// minimum's lines, and an end not canceled reads all of them.
    #[tokio::test]
    async fn read_at_exit_reads_nothing_past_the_minimum_once_its_end_is_canceled() {
        let input = b"x\n".repeat(READ_AT_EXIT_MIN_BYTES / 2 + 100);
        // (canceled by the owner, or the timeout's deadline already passed)
        for (canceled, due_passed) in [(false, false), (true, false), (false, true)] {
            let mut reader = BufReader::new(&input[..]);
            let end = ExitRead::default();
            if canceled {
                end.end.cancel();
            }
            if due_passed {
                end.due.set(tokio::time::Instant::now()).unwrap();
            }
            let canceled = canceled || due_passed;
            let mut line = BoundedLine::default();
            let mut lines = 0;
            let closed = read_at_exit(
                &mut reader,
                &mut line,
                Some(input.len()),
                None,
                Some(&end),
                &mut |l| {
                    taken(l);
                    lines += 1;
                },
            )
            .await;
            let expected = if canceled {
                READ_AT_EXIT_MIN_BYTES / 2
            } else {
                READ_AT_EXIT_MIN_BYTES / 2 + 100
            };
            assert_eq!(lines, expected, "canceled {canceled}");
            assert!(!closed);
        }
    }

    /// The bytes the reader already holds count with those in the pipe, and
    /// no line past them is read: with "b\n" held and the 2 bytes "c\n"
    /// counted, `b` and `c` are read and `d` is not.
    #[tokio::test]
    async fn read_at_exit_reads_the_held_and_the_counted_bytes_only() {
        let input = b"a\nb\nc\nd\n";
        let mut reader = BufReader::with_capacity(4, &input[..]);
        let mut line = BoundedLine::default();
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(taken(&mut line), b"a");
        assert_eq!(reader.buffer(), b"b\n");
        assert_eq!(
            at_exit(&mut reader, Some(2)).await,
            (vec![b"b".to_vec(), b"c".to_vec()], false, Vec::new())
        );
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(taken(&mut line), b"d");
    }

    /// The minimum holds for the shortest lines: with 8 KiB of one-byte
    /// lines held by the reader and `READ_AT_EXIT_MIN_BYTES` more counted
    /// in the pipe, every one of them is read, and the line cap stops the
    /// read at the held bytes plus the minimum however many more are
    /// counted.
    #[tokio::test]
    async fn read_at_exit_reads_the_minimum_of_one_byte_lines() {
        let held = 8192;
        let input = b"\n".repeat(held + READ_AT_EXIT_MIN_BYTES + 100);
        let mut reader = BufReader::with_capacity(held, &input[..]);
        let mut line = BoundedLine::default();
        // Fill the reader's buffer without consuming it.
        tokio::io::AsyncBufReadExt::fill_buf(&mut reader)
            .await
            .unwrap();
        assert_eq!(reader.buffer().len(), held);
        let (lines, closed, rest) = at_exit(&mut reader, Some(input.len() - held)).await;
        assert_eq!(lines.len(), held + READ_AT_EXIT_MIN_BYTES);
        assert!(!closed && rest.is_empty());
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
    }

    /// A line the counted bytes end inside is left in `line` for the
    /// drain; a part after the last newline at EOF is not a line: it is
    /// left in `line`, not handed on, and EOF is reported as closed.
    #[tokio::test]
    async fn read_at_exit_leaves_a_line_the_count_ends_inside() {
        let mut reader = BufReader::new(&b"ab\ncdef\n"[..]);
        assert_eq!(
            at_exit(&mut reader, Some(5)).await,
            (vec![b"ab".to_vec()], false, b"cd".to_vec())
        );
        let mut reader = BufReader::new(&b"x\ny"[..]);
        assert_eq!(
            at_exit(&mut reader, Some(10)).await,
            (vec![b"x".to_vec()], true, b"y".to_vec())
        );
        let mut reader = BufReader::new(&b"x\ny"[..]);
        assert_eq!(
            at_exit(&mut reader, None).await,
            (vec![b"x".to_vec()], true, b"y".to_vec())
        );
    }

    /// Without a count, the lines that come without a pause are read up to
    /// the minimum (and the first newline past it); a pause of
    /// `EXIT_DRAIN_IDLE` ends the read, leaving a line it ends inside in
    /// `line`, and a pause at the start reads nothing.
    #[tokio::test]
    async fn read_at_exit_without_a_count_reads_what_comes_without_a_pause() {
        let mut input = b"z\n".repeat(READ_AT_EXIT_MIN_BYTES / 2 + 10);
        input.extend_from_slice(b"more\n");
        let mut reader = BufReader::new(&input[..]);
        let (lines, closed, rest) = at_exit(&mut reader, None).await;
        assert_eq!(lines.len(), READ_AT_EXIT_MIN_BYTES / 2);
        assert!(!closed && rest.is_empty());

        let (mut writer, pipe) = tokio::io::duplex(64);
        tokio::io::AsyncWriteExt::write_all(&mut writer, b"a\nb\npart")
            .await
            .unwrap();
        let mut reader = BufReader::new(pipe);
        let started = tokio::time::Instant::now();
        assert_eq!(
            at_exit(&mut reader, None).await,
            (vec![b"a".to_vec(), b"b".to_vec()], false, b"part".to_vec())
        );
        let waited = started.elapsed();
        assert!(waited >= EXIT_DRAIN_IDLE, "{waited:?}");
        assert!(waited < STDOUT_GRACE_TIME, "{waited:?}");

        let (_writer, empty) = tokio::io::duplex(64);
        let mut reader = BufReader::new(empty);
        assert_eq!(
            at_exit(&mut reader, Some(5)).await,
            (Vec::new(), false, Vec::new())
        );
        assert_eq!(
            at_exit(&mut reader, None).await,
            (Vec::new(), false, Vec::new())
        );
    }

    /// Without a count, a writer that never pauses does not hold the read:
    /// with one-byte lines it stops at the minimum, well within
    /// `STDOUT_GRACE_TIME`.
    #[tokio::test]
    async fn read_at_exit_without_a_count_stops_at_the_minimum() {
        let (mut writer, pipe) = tokio::io::duplex(4096);
        let feeder = tokio::spawn(async move {
            let chunk = b"\n".repeat(1024);
            while tokio::io::AsyncWriteExt::write_all(&mut writer, &chunk)
                .await
                .is_ok()
            {}
        });
        let mut reader = BufReader::new(pipe);
        let started = tokio::time::Instant::now();
        let (lines, closed, _) = at_exit(&mut reader, None).await;
        assert_eq!(lines.len(), READ_AT_EXIT_MIN_BYTES);
        assert!(!closed);
        assert!(
            started.elapsed() < STDOUT_GRACE_TIME,
            "{:?}",
            started.elapsed()
        );
        feeder.abort();
    }

    /// With no limit, `read_line_capped_upto` reads the lines
    /// `read_line_capped` reads, whatever the reader's buffer size, and
    /// the bytes it reports consuming add up to the input.
    #[tokio::test]
    async fn read_line_capped_upto_matches_read_line_capped() {
        let mut long = vec![b'x'; LOG_LINE_MAX_LENGTH + 7];
        long.extend_from_slice(b"\r\n\n\r\n");
        let inputs: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"\n".to_vec(),
            b"a\r\nb\n\nc".to_vec(),
            b"\xe2\x82\xac\n\xff".to_vec(),
            long,
        ];
        for input in &inputs {
            for capacity in [1, 3, 4096] {
                let mut plain = tokio::io::BufReader::with_capacity(capacity, &input[..]);
                let mut expected = Vec::new();
                let mut line = BoundedLine::default();
                while read_line_capped(&mut plain, &mut line).await.unwrap() {
                    expected.push(taken(&mut line));
                }
                let mut limited = tokio::io::BufReader::with_capacity(capacity, &input[..]);
                let (mut got, mut consumed) = (Vec::new(), 0);
                loop {
                    match read_line_capped_upto(&mut limited, &mut line, usize::MAX)
                        .await
                        .unwrap()
                    {
                        ReadUpTo::Line(n) => {
                            consumed += n;
                            got.push(taken(&mut line));
                        }
                        ReadUpTo::Tail(n) => {
                            consumed += n;
                            got.push(taken(&mut line));
                            break;
                        }
                        ReadUpTo::Eof => break,
                        ReadUpTo::Limit => unreachable!("no limit"),
                    }
                }
                assert_eq!(got, expected, "{input:?} in reads of {capacity}");
                assert_eq!(consumed, input.len(), "{input:?} in reads of {capacity}");
            }
        }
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
            *slot.state.lock().unwrap()
        }

        /// Dropped before the run finished, the guard kills the process
        /// group and leaves the slot idle.
        #[test]
        fn a_dropped_guard_kills_the_process_group() {
            let mut child = spawn_group();
            let pid = child.id() as i32;
            let slot = PidSlot::default();
            let guard = PidGuard::new(
                Some(slot.clone()),
                pid,
                crate::subprocess::platform::pin_root_identity(pid),
            );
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
                crate::subprocess::platform::pin_root_identity(child.id() as i32),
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
            PidGuard::new(
                Some(slot.clone()),
                child.id() as i32,
                crate::subprocess::platform::pin_root_identity(child.id() as i32),
            )
            .finished(Some(3));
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
            let guard = PidGuard::new(
                Some(slot.clone()),
                first.id() as i32,
                crate::subprocess::platform::pin_root_identity(first.id() as i32),
            );
            terminate_recorded(&slot);
            assert!(exits_within(&mut first, Duration::from_secs(2)));
            assert_eq!(state(&slot), PidState::Killed);
            guard.finished(None);
            assert_eq!(state(&slot), PidState::Killed);

            let mut late = spawn_group();
            let guard = PidGuard::new(
                Some(slot.clone()),
                late.id() as i32,
                crate::subprocess::platform::pin_root_identity(late.id() as i32),
            );
            assert!(exits_within(&mut late, Duration::from_secs(2)));
            assert_eq!(state(&slot), PidState::Killed);
            drop(guard);
            assert_eq!(state(&slot), PidState::Killed);
        }
    }

    #[allow(unused_imports)]
    use super::*;

    thread_local! {
        /// See [`surely_exited_in_poll`]: `true` makes the read loop's
        /// cancel and timeout branches read a collected process as exited,
        /// as `process_surely_exited` does on Windows.
        pub(super) static READ_COLLECTED_AS_EXITED: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        })
    }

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

    /// Runs `sh -c <script>` with the given timeout and a cancel hook, returning the
    /// result, the elapsed time, and the pid the script wrote to `$OPENJD_TEST_BG_PID_FILE`.
    #[cfg(unix)]
    async fn run_background_script(
        script: &str,
        timeout: Option<Duration>,
        cancel_after: Option<Duration>,
    ) -> (SubprocessResult, Duration, Option<i32>) {
        run_background_script_with(script, timeout, cancel_after, CancelMethod::Terminate).await
    }

    #[cfg(unix)]
    async fn run_background_script_with(
        script: &str,
        timeout: Option<Duration>,
        cancel_after: Option<Duration>,
        cancel_method: CancelMethod,
    ) -> (SubprocessResult, Duration, Option<i32>) {
        let run = run_background_script_canceled_at(
            script,
            timeout,
            cancel_after.map(CancelAt::After),
            cancel_method,
        )
        .await;
        (run.result, run.elapsed, run.pid)
    }

    /// Runs `sh -c <script>` and cancels it once the script has created
    /// `$OPENJD_TEST_BG_READY_FILE`, so the cancel finds the script's processes in the
    /// state the test needs however long they took to start. Returns the result, the
    /// time from the cancel to the end of the action, and the pid the script wrote to
    /// `$OPENJD_TEST_BG_PID_FILE`.
    #[cfg(unix)]
    async fn run_background_script_canceled_when_ready(
        script: &str,
        cancel_method: CancelMethod,
    ) -> (SubprocessResult, Duration, Option<i32>) {
        let run =
            run_background_script_canceled_at(script, None, Some(CancelAt::Ready), cancel_method)
                .await;
        let since_cancel = run
            .since_cancel
            .expect("the script signals that it is ready and is then canceled");
        (run.result, since_cancel, run.pid)
    }

    /// When `run_background_script_canceled_at` cancels the action.
    #[cfg(unix)]
    enum CancelAt {
        /// A fixed delay after the action starts.
        After(Duration),
        /// Once the script has created `$OPENJD_TEST_BG_READY_FILE`.
        Ready,
    }

    /// What `run_background_script_canceled_at` observed.
    #[cfg(unix)]
    struct BackgroundRun {
        result: SubprocessResult,
        /// From the start of the action to its end.
        elapsed: Duration,
        /// From the cancel to the end of the action; `None` if the action ended first.
        since_cancel: Option<Duration>,
        /// The pid the script wrote to `$OPENJD_TEST_BG_PID_FILE`.
        pid: Option<i32>,
    }

    /// Runs `sh -c <script>` with the given timeout and cancels it as `cancel_at` says.
    /// `$OPENJD_TEST_BG_PID_FILE`, `$OPENJD_TEST_BG_READY_FILE` and
    /// `$OPENJD_TEST_BG_DETACHED_FILE` name files the script can create in a temporary
    /// directory.
    #[cfg(unix)]
    async fn run_background_script_canceled_at(
        script: &str,
        timeout: Option<Duration>,
        cancel_at: Option<CancelAt>,
        cancel_method: CancelMethod,
    ) -> BackgroundRun {
        let (msg_tx, _) = mpsc::unbounded_channel();
        let mut filter = ActionFilter::new("test", true, false);
        let token = CancellationToken::new();
        let tempdir = tempfile::tempdir().unwrap();
        let pid_file = tempdir.path().join("background.pid");
        let ready_file = tempdir.path().join("ready");
        let detached_file = tempdir.path().join("detached");
        let mut env_vars = HashMap::new();
        for (name, path) in [
            ("OPENJD_TEST_BG_PID_FILE", &pid_file),
            ("OPENJD_TEST_BG_READY_FILE", &ready_file),
            ("OPENJD_TEST_BG_DETACHED_FILE", &detached_file),
        ] {
            env_vars.insert(name.into(), Some(path.to_string_lossy().into_owned()));
        }
        let config = SubprocessConfig {
            args: vec!["sh".into(), "-c".into(), script.into()],
            env_vars,
            working_dir: None,
            timeout,
            user: None,
            cancel_method,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: false,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        };
        let cancel_task = cancel_at.map(|cancel_at| {
            let t = token.clone();
            tokio::spawn(async move {
                match cancel_at {
                    CancelAt::After(delay) => tokio::time::sleep(delay).await,
                    CancelAt::Ready => {
                        while !ready_file.exists() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                }
                t.cancel();
                std::time::Instant::now()
            })
        });

        let start = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            run_subprocess(config, &mut filter, "test", msg_tx, token),
        )
        .await
        .expect("the action should finish within the test bound")
        .unwrap();
        let end = std::time::Instant::now();
        let since_cancel = match cancel_task {
            Some(task) if task.is_finished() => task
                .await
                .ok()
                .map(|canceled_at| end.saturating_duration_since(canceled_at)),
            Some(task) => {
                task.abort();
                None
            }
            None => None,
        };
        let pid = std::fs::read_to_string(pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        BackgroundRun {
            result,
            elapsed: end.duration_since(start),
            since_cancel,
            pid,
        }
    }

    /// Read the state field from `/proc/<pid>/stat` on Linux.
    #[cfg(target_os = "linux")]
    fn linux_process_state(pid: i32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // "pid (comm) S ...": read after ')' because comm can contain spaces.
        stat.rsplit(')')
            .next()
            .and_then(|rest| rest.trim_start().chars().next())
    }

    /// Whether `pid` is running. A container's PID 1 may leave a killed orphan as a
    /// zombie, so Linux treats `Z` as exited instead of waiting for the pid to disappear.
    #[cfg(unix)]
    fn process_is_alive(pid: i32) -> bool {
        let nix_pid = nix::unistd::Pid::from_raw(pid);
        for _ in 0..40 {
            if nix::sys::signal::kill(nix_pid, None).is_err() {
                return false;
            }
            #[cfg(target_os = "linux")]
            if linux_process_state(pid) == Some('Z') {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    /// A zombie still responds to signal 0 but is not running; this is the state a
    /// container can leave a killed orphan in when PID 1 does not reap promptly.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_process_is_alive_treats_zombie_as_exited() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn child");
        let pid = child.id() as i32;
        for _ in 0..100 {
            if linux_process_state(pid) == Some('Z') {
                assert!(!process_is_alive(pid));
                child.wait().expect("reap child");
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.wait();
        panic!("child {pid} did not become a zombie before being reaped");
    }

    #[cfg(unix)]
    fn terminate(pid: i32) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGTERM,
        );
    }

    /// SIGKILL a descendant the action left running outside the command's process group.
    #[cfg(unix)]
    fn kill(pid: i32) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    /// A 30-second sleep in its own session, so it survives the kill of the command's
    /// process group and keeps the inherited stdout open. It creates
    /// `$OPENJD_TEST_BG_DETACHED_FILE` once it has left the group. Uses Python's
    /// `os.setsid` because macOS has no `setsid(1)`.
    #[cfg(unix)]
    const DETACHED_SLEEP: &str = r#"python3 -c 'import os, pathlib; os.setsid(); pathlib.Path(os.environ["OPENJD_TEST_BG_DETACHED_FILE"]).touch(); os.execvp("sleep", ["sleep", "30"])'"#;

    /// Shell text that waits until `DETACHED_SLEEP` has left the command's process group.
    #[cfg(unix)]
    const WAIT_UNTIL_DETACHED: &str =
        r#"while [ ! -e "$OPENJD_TEST_BG_DETACHED_FILE" ]; do sleep 0.01; done"#;

    /// Shell text that tells `run_background_script_canceled_when_ready` to cancel.
    #[cfg(unix)]
    const SIGNAL_READY: &str = r#": > "$OPENJD_TEST_BG_READY_FILE""#;

    /// The command exits while a descendant holds stdout open: the action ends after
    /// the grace period with the command's own exit status and the descendant alive.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_ends_when_command_exits_with_stdout_still_open() {
        let (result, elapsed, pid) = run_background_script(
            r#"(sleep 1; printf descendant_tail; sleep 30) & echo $! > "$OPENJD_TEST_BG_PID_FILE"; echo command_done; exit 7"#,
            Some(Duration::from_secs(12)),
            None,
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Failed);
        assert_eq!(
            result.exit_code,
            Some(7),
            "the command's own status is reported"
        );
        assert_eq!(result.stdout, "command_done\ndescendant_tail\n");
        // The command exits as soon as it starts, and the output drain ends the action
        // five seconds later: sooner, or a second or more later, fails here.
        assert!(
            elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(6),
            "took {elapsed:?}"
        );
        assert!(
            process_is_alive(pid),
            "a descendant that outlives the command is left running"
        );
        terminate(pid);
    }

    /// The command writes a newline-less line and exits while a descendant holds stdout;
    /// the line is flushed when the drain deadline ends the action.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_flushes_trailing_output_at_drain_deadline() {
        let (result, elapsed, pid) = run_background_script(
            r#"sleep 30 & echo $! > "$OPENJD_TEST_BG_PID_FILE"; printf command_done"#,
            None,
            None,
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Success);
        assert_eq!(result.stdout, "command_done\n");
        assert!(elapsed >= STDOUT_GRACE_TIME, "took {elapsed:?}");
        terminate(pid);
    }

    /// The same loop exit with nothing buffered: no empty line is emitted.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_drain_deadline_emits_no_empty_line() {
        let (result, elapsed, pid) = run_background_script(
            r#"sleep 30 & echo $! > "$OPENJD_TEST_BG_PID_FILE"; echo command_done"#,
            None,
            None,
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Success);
        assert_eq!(result.stdout, "command_done\n", "no spurious empty line");
        assert!(elapsed >= STDOUT_GRACE_TIME, "took {elapsed:?}");
        terminate(pid);
    }

    /// A cancel's drain deadline ends the loop while a descendant outside the process
    /// group still holds stdout: the newline-less line buffered before the cancel is
    /// flushed at that exit too. The cancel waits until the descendant has left the
    /// group and the command has written the line. The deadline is one second after the
    /// cancel: a loop that ends sooner, or a second or more later, fails here.
    /// `cancel_drain_and_final_wait_durations` pins the exact value.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_flushes_trailing_output_at_cancel_drain_deadline() {
        let (result, since_cancel, pid) = run_background_script_canceled_when_ready(
            &format!(
                r#"{DETACHED_SLEEP} & echo $! > "$OPENJD_TEST_BG_PID_FILE"; {WAIT_UNTIL_DETACHED}; printf partial_line; {SIGNAL_READY}; sleep 30"#
            ),
            CancelMethod::Terminate,
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Canceled);
        assert_eq!(
            result.stdout, "partial_line\n",
            "the buffered line is flushed when the cancel drain deadline ends the loop"
        );
        assert!(
            since_cancel >= Duration::from_secs(1) && since_cancel < Duration::from_secs(2),
            "took {since_cancel:?} after the cancel"
        );
        kill(pid);
    }

    /// An action timeout arms the same drain deadline as a cancel. The timeout kills the
    /// command's process group while a descendant outside the group still holds stdout,
    /// so the loop ends at the drain deadline one second after the timeout, with the
    /// buffered newline-less line flushed. An action that ends sooner, or a second or
    /// more later, fails here; `cancel_drain_and_final_wait_durations` pins the exact
    /// value. The three-second timeout leaves `python3` time to start: a descendant
    /// that had not left the group by then would be killed with it, and the action
    /// would end at EOF, before the lower bound.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_timeout_drain_deadline_ends_loop_after_one_second() {
        let timeout = Duration::from_secs(3);
        let (result, elapsed, pid) = run_background_script(
            &format!(
                r#"{DETACHED_SLEEP} & echo $! > "$OPENJD_TEST_BG_PID_FILE"; {WAIT_UNTIL_DETACHED}; printf partial_line; sleep 30"#
            ),
            Some(timeout),
            None,
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");
        // The timeout kills the command's group, not this descendant's new group.
        kill(pid);

        assert_eq!(result.state, ActionState::Timeout);
        assert_eq!(
            result.stdout, "partial_line\n",
            "the buffered line is flushed when the timeout's drain deadline ends the loop"
        );
        assert!(
            elapsed >= timeout + Duration::from_secs(1)
                && elapsed < timeout + Duration::from_secs(2),
            "took {elapsed:?}"
        );
    }

    /// The same loop exit with nothing buffered: no empty line is emitted.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_cancel_drain_deadline_emits_no_empty_line() {
        let (result, since_cancel, pid) = run_background_script_canceled_when_ready(
            &format!(
                r#"{DETACHED_SLEEP} & echo $! > "$OPENJD_TEST_BG_PID_FILE"; {WAIT_UNTIL_DETACHED}; echo marker; {SIGNAL_READY}; sleep 30"#
            ),
            CancelMethod::Terminate,
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Canceled);
        assert_eq!(result.stdout, "marker\n", "no spurious empty line");
        assert!(
            since_cancel >= STDOUT_DRAIN_AFTER_KILL,
            "the cancel drain deadline ended the loop, took {since_cancel:?} after the cancel"
        );
        kill(pid);
    }

    /// The descendant closes stdout within the grace period: the newline-less line that
    /// `read_line_capped` had buffered when the command-exit branch won is handed on at
    /// EOF, and the action ends at EOF rather than at the drain deadline.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_flushes_trailing_output_at_eof_after_command_exit() {
        let (result, elapsed, _) =
            run_background_script("sleep 1 & printf command_done", None, None).await;

        assert_eq!(result.state, ActionState::Success);
        assert_eq!(result.stdout, "command_done\n");
        assert!(
            elapsed >= Duration::from_millis(900) && elapsed < STDOUT_GRACE_TIME,
            "took {elapsed:?}"
        );
    }

    /// A timeout that fires during the post-exit drain still terminates the descendant
    /// and reports Timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_timeout_during_drain_kills_descendant() {
        let (result, elapsed, pid) = run_background_script(
            r#"sleep 30 & echo $! > "$OPENJD_TEST_BG_PID_FILE"; echo command_done"#,
            Some(Duration::from_secs(1)),
            None,
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Timeout);
        assert!(result.stdout.contains("command_done"));
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
        assert!(!process_is_alive(pid), "timeout kills the process group");
    }

    /// A cancel that arrives during the post-exit drain still terminates the descendant
    /// and reports Canceled.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_cancel_during_drain_kills_descendant() {
        let (result, elapsed, pid) = run_background_script(
            r#"sleep 30 & echo $! > "$OPENJD_TEST_BG_PID_FILE"; echo command_done"#,
            None,
            Some(Duration::from_millis(500)),
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Canceled);
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
        assert!(!process_is_alive(pid), "cancel kills the process group");
    }

    /// A notify cancel that arrives during the post-exit drain reports Canceled and the
    /// delayed terminate kills a descendant that ignored the notify signal. The cancel
    /// waits until the descendant ignores SIGTERM.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_notify_cancel_during_drain_kills_descendant_after_delay() {
        let (result, since_cancel, pid) = run_background_script_canceled_when_ready(
            r#"python3 -c 'import os, pathlib, signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); pathlib.Path(os.environ["OPENJD_TEST_BG_READY_FILE"]).touch(); time.sleep(30)' & echo $! > "$OPENJD_TEST_BG_PID_FILE"; echo command_done"#,
            CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(2),
            },
        )
        .await;
        let pid = pid.expect("the script records the descendant pid");

        assert_eq!(result.state, ActionState::Canceled);
        assert!(
            since_cancel < Duration::from_secs(6),
            "took {since_cancel:?} after the cancel"
        );
        // The delayed terminate fires two seconds after the cancel.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !process_is_alive(pid),
            "the delayed terminate kills the descendant that ignored SIGTERM"
        );
    }

    /// The command closes stdout and keeps running: the timeout still applies while the
    /// runtime waits for it to exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_timeout_still_applies_after_stdout_eof() {
        let (result, elapsed, _) = run_background_script(
            "exec >/dev/null 2>&1; sleep 30",
            Some(Duration::from_secs(1)),
            None,
        )
        .await;

        assert_eq!(result.state, ActionState::Timeout);
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
    }

    /// The command closes stdout and keeps running: a cancel is still acted on at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_cancel_still_applies_after_stdout_eof() {
        let (result, elapsed, _) = run_background_script(
            "exec >/dev/null 2>&1; sleep 30",
            None,
            Some(Duration::from_millis(500)),
        )
        .await;

        assert_eq!(result.state, ActionState::Canceled);
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
    }

    /// The command closes stdout and keeps working, with no timeout or cancel: the action
    /// waits for it and ends with its own exit status. The command works for longer than
    /// `STDOUT_GRACE_TIME`, the bound that applies in the other order, and reports that
    /// it reached its end through `$OPENJD_TEST_BG_PID_FILE`. Unix only, like the other
    /// tests here that run `sh`;
    /// `test_run_subprocess_waits_for_command_that_redirected_its_output` in
    /// `tests/integration/test_session.rs` covers this case on every platform.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_waits_for_command_that_closed_stdout() {
        let work = STDOUT_GRACE_TIME + Duration::from_secs(1);
        let (result, elapsed, finished) = run_background_script(
            &format!(
                r#"exec >/dev/null 2>&1; sleep {}; echo 1 > "$OPENJD_TEST_BG_PID_FILE"; exit 7"#,
                work.as_secs()
            ),
            None,
            None,
        )
        .await;

        assert_eq!(result.state, ActionState::Failed);
        assert_eq!(
            result.exit_code,
            Some(7),
            "the command's own status is reported"
        );
        assert_eq!(finished, Some(1), "the command ran to its end");
        // The action ends when the command exits. The upper bound is below
        // `work + STDOUT_GRACE_TIME`, where an output drain started at that exit would
        // end it.
        assert!(
            elapsed >= work && elapsed < work + STDOUT_GRACE_TIME - Duration::from_secs(1),
            "took {elapsed:?}"
        );
    }

    /// A notify cancel after the command closed stdout: the command exits on its own in
    /// response to the notification and the action reports its exit code. The command
    /// takes four seconds to exit, which is past the cancel's drain deadline
    /// (`STDOUT_DRAIN_AFTER_KILL`) plus `STDOUT_GRACE_TIME_POST_TERMINATE`: the final
    /// wait gives a notified command `STDOUT_GRACE_TIME`.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_notify_cancel_after_stdout_eof_lets_command_exit() {
        let (result, elapsed, _) = run_background_script_with(
            "exec >/dev/null 2>&1; trap 'sleep 4; exit 3' TERM; while :; do sleep 0.1; done",
            None,
            Some(Duration::from_millis(500)),
            CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(20),
            },
        )
        .await;

        assert_eq!(result.state, ActionState::Canceled);
        assert_eq!(
            result.exit_code,
            Some(3),
            "the notified command exits on its own"
        );
        assert!(
            elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(8),
            "took {elapsed:?}"
        );
    }

    /// A command that ignores the notify signal keeps its whole 12-second notify period:
    /// the cancel's drain deadline is armed one second after the notify period ends, and
    /// the scheduled terminate at the period's end kills the command, whose exit ends the
    /// loop. An action that ends more than half a second before the 12 seconds, or at the
    /// drain deadline or later, fails here. The cancel waits until the command ignores
    /// SIGTERM.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_command_that_ignores_notify_keeps_its_notify_period() {
        let (result, since_cancel, _) = run_background_script_canceled_when_ready(
            r#"exec python3 -c 'import os, pathlib, signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); pathlib.Path(os.environ["OPENJD_TEST_BG_READY_FILE"]).touch(); time.sleep(30)'"#,
            CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(12),
            },
        )
        .await;

        assert_eq!(result.state, ActionState::Canceled);
        assert_eq!(
            result.exit_code, None,
            "the command is killed; it does not exit on its own"
        );
        assert!(
            since_cancel >= Duration::from_millis(11_500) && since_cancel < Duration::from_secs(13),
            "took {since_cancel:?} after the cancel"
        );
    }

    /// The exact durations that `specs/sessions/subprocess.md` gives for the drain after
    /// a cancel or timeout and for the two arms of the final wait. This checks the
    /// constant and the selector only. The tests that run a command check where they
    /// are used, with a tolerance: the drain after a cancel and after a timeout, and the
    /// final wait after a notify cancel. No test reaches the final wait after a
    /// terminate with a command that is still running.
    #[test]
    fn cancel_drain_and_final_wait_durations() {
        assert_eq!(STDOUT_DRAIN_AFTER_KILL, Duration::from_secs(1));
        assert_eq!(final_wait_grace(true), Duration::from_secs(2));
        assert_eq!(final_wait_grace(false), Duration::from_secs(5));
    }

    #[test]
    fn helper_exit_read_minimum_matches_subprocess() {
        assert_eq!(
            crate::helper_runner_common::READ_AT_EXIT_MIN_BYTES,
            READ_AT_EXIT_MIN_BYTES
        );
    }

    #[test]
    fn helper_output_drain_grace_matches_subprocess() {
        assert_eq!(
            crate::helper_runner_common::OUTPUT_DRAIN_AFTER_COMMAND_EXIT,
            STDOUT_GRACE_TIME
        );
    }

    /// `sh -c script` with `end_at_exit` as given and the output collected.
    #[cfg(unix)]
    fn run_sh(script: &str, end_at_exit: bool) -> SubprocessResult {
        run_with_config(SubprocessConfig {
            args: vec!["sh".into(), "-c".into(), script.into()],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        })
        .0
    }

    /// With `end_at_exit`, the action ends when its process exits: a
    /// descendant holding the output open, idle, does not keep it running
    /// (the drain ends 50 ms after the last line), what the process wrote
    /// before it exited is read, its exit code is kept, and the descendant
    /// is terminated, since the process exited on its own.
    #[cfg(unix)]
    #[test]
    fn an_action_that_ends_at_exit_is_not_held_by_a_descendant() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let started = std::time::Instant::now();
        let r = run_sh(
            &format!(
                "sleep 30 & echo $! > '{}'; echo before-exit; exit 3",
                pid_file.display()
            ),
            true,
        );
        let elapsed = started.elapsed();
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let pid: i32 = pid.trim().parse().unwrap();
        // The descendant was killed and, orphaned, reaped by init; give
        // the kernel a moment.
        let mut gone = false;
        for _ in 0..100 {
            if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !gone {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        assert_eq!(r.exit_code, Some(3));
        assert_eq!(r.state, ActionState::Failed);
        assert!(r.stdout.contains("before-exit"), "{}", r.stdout);
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        assert!(gone, "the descendant {pid} still runs");
    }

    /// Runs `sh -c script` on a current-thread runtime that is blocked from
    /// 0.3 s to 1.5 s, so that the command's exit at about 0.6 s and, when
    /// `cancel` is set, a cancel triggered at 0.4 s are both ready in the
    /// first poll after the block. The cancel comes through a socket a
    /// thread writes, so the driver sees it in the same turn as the exit.
    /// Returns the state and exit code.
    #[cfg(unix)]
    fn run_with_a_shared_poll(
        script: &str,
        end_at_exit: bool,
        timeout: Option<Duration>,
        cancel: bool,
    ) -> (ActionState, Option<i32>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let token = CancellationToken::new();
            let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                use std::io::Write;
                let _ = (&a).write_all(b"x");
            });
            b.set_nonblocking(true).unwrap();
            let b = tokio::net::UnixStream::from_std(b).unwrap();
            let t = token.clone();
            let canceller = tokio::spawn(async move {
                if cancel {
                    let _ = b.readable().await;
                    t.cancel();
                }
            });
            let script = script.to_string();
            let run = tokio::spawn(async move {
                let (msg_tx, _msg_rx) = mpsc::unbounded_channel();
                let mut filter = ActionFilter::new("test", true, false);
                let config = SubprocessConfig {
                    args: vec!["sh".into(), "-c".into(), script],
                    env_vars: HashMap::new(),
                    working_dir: None,
                    timeout,
                    user: None,
                    cancel_method: CancelMethod::Terminate,
                    cancel_request_rx: None,
                    debug_collect_stdout: false,
                    pid_slot: None,
                    timeout_disarm: None,
                    end_at_exit,
                    write_cancel_info: true,
                    daemon_process: false,
                    after_exit_drain: None,
                    exit_read: None,
                };
                run_subprocess(config, &mut filter, "test", msg_tx, token)
                    .await
                    .unwrap()
            });
            // Block the runtime's only thread across the exit and the
            // cancel's trigger.
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::thread::sleep(Duration::from_millis(1200));
            let r = run.await.unwrap();
            canceller.abort();
            writer.join().unwrap();
            (r.state, r.exit_code)
        })
    }

    /// With `end_at_exit`, an exit and a cancel ready in the same poll, the
    /// output closed first: the exit is the action's end (invariant X).
    /// Without the exit check in the cancel branch this gives
    /// `(Canceled, Some(3))`, so the poll is shared.
    #[cfg(unix)]
    #[test]
    fn an_exit_with_a_cancel_in_the_same_poll_after_eof_is_the_exit() {
        let r = run_with_a_shared_poll("exec >/dev/null 2>&1; sleep 0.6; exit 3", true, None, true);
        assert_eq!(r, (ActionState::Failed, Some(3)));
    }

    /// Without `end_at_exit`, the base's order stands: an exit and a timeout
    /// ready in the same poll, the output closed first, is the timeout.
    #[cfg(unix)]
    #[test]
    fn without_end_at_exit_a_timeout_in_the_same_poll_as_the_exit_wins() {
        let r = run_with_a_shared_poll(
            "exec >/dev/null 2>&1; sleep 0.6; exit 0",
            false,
            Some(Duration::from_secs(1)),
            false,
        );
        assert_eq!(r, (ActionState::Timeout, Some(0)));
        // With `end_at_exit`, the same race is the exit.
        let r = run_with_a_shared_poll(
            "exec >/dev/null 2>&1; sleep 0.6; exit 0",
            true,
            Some(Duration::from_secs(1)),
            false,
        );
        assert_eq!(r, (ActionState::Success, Some(0)));
    }

    /// Whether `pid` is gone within 2 s; SIGKILLs it when it is not, so a
    /// test leaves nothing behind.
    #[cfg(unix)]
    fn gone_or_killed(pid: i32) -> bool {
        for _ in 0..100 {
            if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
        false
    }

    /// With `end_at_exit`, a process that closed its output before it
    /// exited still has what it left running terminated at its exit: the
    /// loop keeps waiting for the exit after EOF, and the exit, its own,
    /// ends the rest of the group. Without `end_at_exit` the base leaves the
    /// descendant running.
    #[cfg(unix)]
    #[test]
    fn a_descendant_is_terminated_at_the_exit_after_the_output_closed() {
        for end_at_exit in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let pid_file = dir.path().join("pid");
            let r = run_sh(
                &format!(
                    "echo before-close; exec >/dev/null 2>&1; sleep 30 & echo $! > '{}'; sleep 0.3; exit 0",
                    pid_file.display()
                ),
                end_at_exit,
            );
            let pid: i32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let gone = gone_or_killed(pid);
            assert_eq!(r.exit_code, Some(0));
            assert_eq!(r.state, ActionState::Success);
            assert!(r.stdout.contains("before-close"), "{}", r.stdout);
            assert_eq!(
                gone, end_at_exit,
                "end_at_exit {end_at_exit}: descendant {pid}"
            );
        }
    }

    /// With `end_at_exit`, a descendant that keeps writing to the output
    /// once the process has exited is read for at most `STDOUT_GRACE_TIME`.
    #[cfg(unix)]
    #[test]
    fn the_drain_after_the_exit_is_bounded() {
        let started = std::time::Instant::now();
        let r = run_sh("yes > /dev/stdout & sleep 0.2; exit 0", true);
        let elapsed = started.elapsed();
        assert_eq!(r.exit_code, Some(0));
        assert!(elapsed >= STDOUT_GRACE_TIME, "{elapsed:?}");
        assert!(
            elapsed < STDOUT_GRACE_TIME + Duration::from_secs(5),
            "{elapsed:?}"
        );
    }

    /// With `end_at_exit`, a timeout that comes due during the drain after
    /// the exit is acted on (Template Schemas §5, openjd-specifications
    /// #244: the Action's timeout continues to apply during the drain): the
    /// process exits 0 0.3 s in while three descendants flood the output, the
    /// 2 s timeout comes due while the drain reads it, and the drain ends
    /// then, well before its 5 s bound, as a Timeout with the exit's code.
    #[cfg(unix)]
    #[test]
    fn a_timeout_during_the_drain_after_the_exit_is_a_timeout_under_section_5() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let started = std::time::Instant::now();
        let r = run_with_config(SubprocessConfig {
            args: vec![
                "sh".into(),
                "-c".into(),
                // The three `yes` flood the output (the pause lets them fill
                // the pipe, so the drain does not go idle under load);
                // `sleep`, silent, is in the group too, so only the group
                // kill ends it (`yes` would also end on SIGPIPE once the
                // read stops).
                format!(
                    "yes & yes & yes & sleep 30 & echo $! > '{}'; sleep 0.3; exit 0",
                    pid_file.display()
                ),
            ],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: Some(Duration::from_secs(2)),
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: false,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: true,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        })
        .0;
        let elapsed = started.elapsed();
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The group is terminated, as on any timeout.
        assert!(gone_or_killed(pid), "silent descendant {pid}");
        assert_eq!((r.state, r.exit_code), (ActionState::Timeout, Some(0)));
        assert!(elapsed >= Duration::from_secs(2), "took {elapsed:?}");
        assert!(elapsed < STDOUT_GRACE_TIME, "took {elapsed:?}");
    }

    /// With `end_at_exit`, a timeout during the drain after the exit ends
    /// the drain within `STDOUT_DRAIN_AFTER_KILL` of the timeout, even when
    /// the descendants that flood the output are outside the process group,
    /// so the group kill does not stop the flood: here the 2 s timeout comes
    /// due during the drain (the exit is 0.3 s in; the margin keeps it
    /// first on a loaded host), and the run returns about 3 s in, not at the
    /// drain's 5 s bound, about 5.3 s in.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_timeout_during_the_drain_ends_it_after_the_kill_drain() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let started = std::time::Instant::now();
        let r = run_with_config(SubprocessConfig {
            args: vec![
                "sh".into(),
                "-c".into(),
                // Three floods, and a pause for them to fill the pipe before
                // the exit, so the drain does not go idle under load.
                format!(
                    "setsid yes & echo $! > '{p}'; setsid yes & echo $! >> '{p}'; setsid yes & echo $! >> '{p}'; sleep 0.3; exit 0",
                    p = pid_file.display()
                ),
            ],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: Some(Duration::from_secs(2)),
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: false,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: true,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        })
        .0;
        let elapsed = started.elapsed();
        // Outside the group, they end on SIGPIPE once the read stops.
        for pid in std::fs::read_to_string(&pid_file).unwrap().lines() {
            gone_or_killed(pid.trim().parse().unwrap());
        }
        assert_eq!((r.state, r.exit_code), (ActionState::Timeout, Some(0)));
        assert!(
            elapsed
                < Duration::from_secs(2) + STDOUT_DRAIN_AFTER_KILL + Duration::from_millis(1500),
            "took {elapsed:?}"
        );
    }

    /// [`exit_is_due_with`] on every combination: only an exit not yet
    /// collected, known to have happened, with `end_at_exit`, wins the poll.
    /// The collected row is the one Windows reaches (there
    /// `process_surely_exited` still reads the collected process as
    /// exited), so this pins it on every platform.
    #[test]
    fn an_exit_is_due_with_a_cancel_or_timeout_only_before_it_is_collected() {
        // (end_at_exit, exit_collected, surely_exited, expected)
        for (end_at_exit, exit_collected, surely_exited, expected) in [
            (true, false, true, true),
            (true, false, false, false),
            (true, true, true, false),
            (true, true, false, false),
            (false, false, true, false),
            (false, false, false, false),
            (false, true, true, false),
            (false, true, false, false),
        ] {
            assert_eq!(
                exit_is_due_with(end_at_exit, exit_collected, || surely_exited),
                expected,
                "{end_at_exit} {exit_collected} {surely_exited}"
            );
        }
    }

    /// A timeout during the drain is still a Timeout when the read loop reads
    /// the collected process as exited, as `process_surely_exited` does on
    /// Windows (`READ_COLLECTED_AS_EXITED`): the branch takes the exit as
    /// collected and does not let it win the poll. This runs the Windows
    /// case of [`exit_is_due_with`]'s timeout call site on every POSIX host.
    /// The cancel call site never sees a collected exit: its branch is off
    /// once the exit is collected (`exited_at_end`).
    #[cfg(unix)]
    #[test]
    fn a_timeout_during_the_drain_is_a_timeout_where_a_collected_process_reads_as_exited() {
        READ_COLLECTED_AS_EXITED.with(|c| c.set(true));
        let r = run_with_config(SubprocessConfig {
            args: vec![
                "sh".into(),
                "-c".into(),
                "yes & yes & yes & sleep 0.3; exit 0".into(),
            ],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: Some(Duration::from_secs(2)),
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: false,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: true,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        })
        .0;
        READ_COLLECTED_AS_EXITED.with(|c| c.set(false));
        assert_eq!((r.state, r.exit_code), (ActionState::Timeout, Some(0)));
    }

    /// A daemon's exit read through `run_subprocess`, with an `openjd_fail`
    /// line waiting at the exit past case 2's minimum (the runtime blocked
    /// across the exit; the daemon raises its pipe to 1 MiB so that 70,000
    /// bytes fit before the line): with the read's end already canceled
    /// ([`ExitRead::end`], as the owner does when `onDaemonRun`'s timeout
    /// came due during the read), nothing past the minimum is the instance's
    /// own output, so the line is not honored and the run keeps the exit's
    /// state; without it the line is honored. Either way the run stamps when
    /// it collected the exit and when the read ended.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_daemons_exit_read_reads_nothing_past_the_minimum_once_its_end_is_canceled() {
        for canceled in [false, true] {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let exit_read = std::sync::Arc::new(ExitRead::default());
            if canceled {
                exit_read.end.cancel();
            }
            let r = rt.block_on(async {
                let (msg_tx, _msg_rx) = mpsc::unbounded_channel();
                let mut filter = ActionFilter::new("test", true, false);
                let drain = DrainSlot::default();
                let blocker = tokio::spawn(async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    // The process writes its line and exits while the
                    // runtime is blocked, so the exit branch reads it.
                    std::thread::sleep(Duration::from_millis(1000));
                });
                let config = SubprocessConfig {
                    args: vec![
                        "sh".into(),
                        "-c".into(),
                        r#"python3 -c "import fcntl, sys, time; fcntl.fcntl(1, 1031, 1 << 20); time.sleep(0.3); sys.stdout.write('x\\n' * 35000 + 'openjd_fail: past the minimum\\n'); sys.stdout.flush()"; exit 0"#.into(),
                    ],
                    env_vars: HashMap::new(),
                    working_dir: None,
                    timeout: None,
                    user: None,
                    cancel_method: CancelMethod::Terminate,
                    cancel_request_rx: None,
                    debug_collect_stdout: true,
                    write_cancel_info: false,
                    pid_slot: None,
                    timeout_disarm: None,
                    end_at_exit: false,
                    daemon_process: true,
                    after_exit_drain: Some(drain.clone()),
                    exit_read: Some(exit_read.clone()),
                };
                let r = run_subprocess(
                    config,
                    &mut filter,
                    "test",
                    msg_tx,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
                blocker.await.unwrap();
                let handle = drain.lock().unwrap().take();
                if let Some(handle) = handle {
                    handle.await.unwrap();
                }
                r
            });
            let expected = if canceled {
                ActionState::Success
            } else {
                ActionState::Failed
            };
            assert_eq!(r.state, expected, "canceled {canceled}");
            assert_eq!(
                r.stdout.contains("openjd_fail: past the minimum"),
                !canceled,
                "canceled {canceled}"
            );
            let (collected, over) = (exit_read.collected_at.get(), exit_read.over_at.get());
            assert!(
                collected.is_some_and(|c| over.is_some_and(|o| c <= o)),
                "{collected:?} {over:?}"
            );
        }
    }

    /// On Windows a daemon's run ends at its process's exit, though a child
    /// in its tree holds the merged pipe open: the tree is ended and the
    /// lines its counted exit read takes are its output, well before the
    /// 5 s drain every other action gets.
    #[cfg(windows)]
    #[test]
    fn a_windows_daemon_ends_at_its_exit_with_its_counted_output() {
        let exit_read = std::sync::Arc::new(ExitRead::default());
        let started = std::time::Instant::now();
        let r = run_with_config(SubprocessConfig {
            args: vec![
                "cmd".into(),
                "/C".into(),
                "(start /b ping -n 7 127.0.0.1 >nul)&(echo first)&(echo second)&exit 3".into(),
            ],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            write_cancel_info: false,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: true,
            after_exit_drain: None,
            exit_read: Some(exit_read.clone()),
        })
        .0;
        assert_eq!(r.exit_code, Some(3));
        assert_eq!(
            r.stdout.lines().map(str::trim_end).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(exit_read.collected_at.get().is_some() && exit_read.over_at.get().is_some());
    }

    /// A daemon that closed its output before its exit reads nothing at the
    /// exit: the run still stamps the read's instants when it returns, so
    /// the daemon's owner does not take a timeout due later as one due during
    /// the read.
    #[cfg(unix)]
    #[test]
    fn a_daemon_whose_output_closed_stamps_the_read_at_its_exit() {
        let exit_read = std::sync::Arc::new(ExitRead::default());
        let r = run_with_config(SubprocessConfig {
            args: vec![
                "sh".into(),
                "-c".into(),
                "exec >/dev/null 2>&1; sleep 0.3; exit 3".into(),
            ],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: false,
            write_cancel_info: false,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: true,
            after_exit_drain: None,
            exit_read: Some(exit_read.clone()),
        })
        .0;
        assert_eq!(r.exit_code, Some(3));
        assert!(exit_read.collected_at.get().is_some() && exit_read.over_at.get().is_some());
    }

    /// A daemon's part after its last newline, with the exit and the EOF
    /// waiting together (the runtime blocked across them), is logged but not
    /// honored (Template Schemas §4.6 item 4 case 2): its `openjd_fail` does
    /// not fail the run, which ends with the exit. On POSIX the exit read
    /// stops at the counted bytes before it sees the EOF, so the part goes
    /// to the drain, which logs it; without a count the exit read sees the
    /// EOF and logs it itself.
    #[cfg(unix)]
    #[test]
    fn a_daemons_tail_read_at_the_exit_is_logged_not_honored() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        testing_logger::setup();
        let r = rt.block_on(async {
            let (msg_tx, _msg_rx) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let drain = DrainSlot::default();
            let blocker = tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                // The process writes its tail and exits while the
                // runtime is blocked, so the exit branch reads the tail.
                std::thread::sleep(Duration::from_millis(1000));
            });
            let config = SubprocessConfig {
                args: vec![
                    "sh".into(),
                    "-c".into(),
                    "sleep 0.3; printf 'openjd_fail: tail'; exit 0".into(),
                ],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: None,
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: true,
                write_cancel_info: false,
                pid_slot: None,
                timeout_disarm: None,
                end_at_exit: false,
                daemon_process: true,
                after_exit_drain: Some(drain.clone()),
                exit_read: None,
            };
            let r = run_subprocess(
                config,
                &mut filter,
                "test",
                msg_tx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            blocker.await.unwrap();
            let handle = drain.lock().unwrap().take();
            if let Some(handle) = handle {
                handle.await.unwrap();
            }
            r
        });
        assert_eq!((r.state, r.exit_code), (ActionState::Success, Some(0)));
        assert_eq!(r.stdout, "");
        testing_logger::validate(|logs| {
            assert!(
                logs.iter().any(|l| l.body == "openjd_fail: tail"),
                "{:?}",
                logs.iter().map(|l| &l.body).collect::<Vec<_>>()
            );
        });
    }

    /// With `end_at_exit`, a cancel that comes once the process has exited
    /// is not acted on: the action keeps its own exit, not Canceled.
    #[cfg(unix)]
    #[test]
    fn a_cancel_after_the_exit_is_not_acted_on() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let r = rt.block_on(async {
            let (msg_tx, _msg_rx) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let token = CancellationToken::new();
            let canceler = {
                let token = token.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    token.cancel();
                })
            };
            let config = SubprocessConfig {
                args: vec!["sh".into(), "-c".into(), "yes & sleep 0.2; exit 0".into()],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: None,
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: false,
                pid_slot: None,
                timeout_disarm: None,
                end_at_exit: true,
                write_cancel_info: true,
                daemon_process: false,
                after_exit_drain: None,
                exit_read: None,
            };
            let r = run_subprocess(config, &mut filter, "test", msg_tx, token)
                .await
                .unwrap();
            canceler.await.unwrap();
            r
        });
        assert_eq!((r.state, r.exit_code), (ActionState::Success, Some(0)));
    }

    /// With `end_at_exit`, the slot's `exited_watch` becomes `true` at the
    /// process's exit, while a descendant still writes to the output and
    /// before the run returns (the drain runs to its bound here), and stays
    /// `true` once it has returned.
    #[cfg(unix)]
    #[test]
    fn the_exit_is_on_the_slot_before_the_drain_ends() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (msg_tx, _msg_rx) = mpsc::unbounded_channel();
            let mut filter = ActionFilter::new("test", true, false);
            let slot = PidSlot::default();
            let mut exited = slot.exited_watch();
            assert!(!*exited.borrow());
            let config = SubprocessConfig {
                args: vec!["sh".into(), "-c".into(), "yes & sleep 0.2; exit 0".into()],
                env_vars: HashMap::new(),
                working_dir: None,
                timeout: None,
                user: None,
                cancel_method: CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: false,
                pid_slot: Some(slot.clone()),
                timeout_disarm: None,
                end_at_exit: true,
                write_cancel_info: true,
                daemon_process: false,
                after_exit_drain: None,
                exit_read: None,
            };
            let started = std::time::Instant::now();
            let run = run_subprocess(config, &mut filter, "test", msg_tx, CancellationToken::new());
            tokio::pin!(run);
            tokio::select! {
                r = &mut run => panic!("the run returned before the exit was on the slot: {:?}", r.map(|r| r.state)),
                r = exited.wait_for(|e| *e) => { r.unwrap(); }
            }
            let at_exit = started.elapsed();
            assert!(at_exit < Duration::from_secs(3), "{at_exit:?}");
            let r = run.await.unwrap();
            assert_eq!(r.exit_code, Some(0));
            assert!(started.elapsed() >= STDOUT_GRACE_TIME);
            assert!(*slot.exited_watch().borrow());
        });
    }

    /// Without `end_at_exit` the slot records the exit too, and its
    /// `exited_watch` is `true` once the run returns.
    #[cfg(unix)]
    #[test]
    fn the_exit_is_on_the_slot_without_end_at_exit() {
        let slot = PidSlot::default();
        let r = run_with_config(SubprocessConfig {
            args: vec!["sh".into(), "-c".into(), "exit 3".into()],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: false,
            pid_slot: Some(slot.clone()),
            timeout_disarm: None,
            end_at_exit: false,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        })
        .0;
        assert_eq!(r.exit_code, Some(3));
        assert!(*slot.exited_watch().borrow());
    }

    /// Without `end_at_exit` the base behavior stands: after the exit, the
    /// drain has no idle end, so a descendant holding the output keeps the
    /// action until it closes the output (within `STDOUT_GRACE_TIME`).
    #[cfg(unix)]
    #[test]
    fn an_action_that_does_not_end_at_exit_drains_until_eof() {
        let started = std::time::Instant::now();
        let r = run_sh("sleep 1.5 & exit 0", false);
        let elapsed = started.elapsed();
        assert_eq!(r.exit_code, Some(0));
        assert!(elapsed >= Duration::from_millis(1400), "{elapsed:?}");
        assert!(elapsed < STDOUT_GRACE_TIME, "{elapsed:?}");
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
                timeout_disarm: None,
                end_at_exit: false,
                daemon_process: false,
                after_exit_drain: None,
                exit_read: None,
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
                timeout_disarm: None,
                end_at_exit: false,
                daemon_process: false,
                after_exit_drain: None,
                exit_read: None,
            };
            run_subprocess(config, &mut filter, "test", msg_tx, token).await
        });
        assert!(err.is_err());
        assert!(
            err.unwrap_err().to_string().contains("No command"),
            "expected empty args error"
        );
    }

    /// A timeout disarmed before it elapses (`timeout_disarm`, a Service
    /// Session's end decision) does not fire: the process runs to its own
    /// exit. One disarmed after it fired stands (the action is Timeout).
    #[cfg(unix)]
    #[test]
    fn a_disarmed_timeout_does_not_fire() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for disarm_after in [Duration::ZERO, Duration::from_millis(600)] {
            let r = rt.block_on(async {
                let (msg_tx, _msg_rx) = mpsc::unbounded_channel();
                let mut filter = ActionFilter::new("test", true, false);
                let disarm = CancellationToken::new();
                let later = disarm.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(disarm_after).await;
                    later.cancel();
                });
                let config = SubprocessConfig {
                    args: vec!["sh".into(), "-c".into(), "sleep 1; exit 4".into()],
                    env_vars: HashMap::new(),
                    working_dir: None,
                    timeout: Some(Duration::from_millis(300)),
                    user: None,
                    cancel_method: CancelMethod::Terminate,
                    cancel_request_rx: None,
                    debug_collect_stdout: false,
                    pid_slot: None,
                    timeout_disarm: Some(disarm),
                    end_at_exit: false,
                    write_cancel_info: true,
                    daemon_process: false,
                    after_exit_drain: None,
                    exit_read: None,
                };
                run_subprocess(
                    config,
                    &mut filter,
                    "test",
                    msg_tx,
                    CancellationToken::new(),
                )
                .await
                .unwrap()
            });
            if disarm_after.is_zero() {
                assert_eq!((r.state, r.exit_code), (ActionState::Failed, Some(4)));
            } else {
                assert_eq!(r.state, ActionState::Timeout);
            }
        }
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
                timeout_disarm: None,
                end_at_exit: false,
                daemon_process: false,
                after_exit_drain: None,
                exit_read: None,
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
                timeout_disarm: None,
                end_at_exit: false,
                daemon_process: false,
                after_exit_drain: None,
                exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
                timeout_disarm: None,
                end_at_exit: false,
                daemon_process: false,
                after_exit_drain: None,
                exit_read: None,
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

    /// `line`'s kept bytes, leaving it empty for the next line.
    fn take_bytes(line: &mut BoundedLine) -> Vec<u8> {
        let bytes = kept_bytes(line).to_vec();
        line.clear();
        bytes
    }

    /// An `AsyncRead` that yields `len` bytes of `a` with no newline, in
    /// reads of at most `chunk` bytes, then `tail`.
    struct NewlineFreeRun {
        left: usize,
        chunk: usize,
        tail: &'static [u8],
    }

    impl tokio::io::AsyncRead for NewlineFreeRun {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.left > 0 {
                let n = self.left.min(self.chunk).min(buf.remaining());
                buf.put_slice(&vec![b'a'; n]);
                self.left -= n;
            } else {
                let n = self.tail.len().min(buf.remaining());
                buf.put_slice(&self.tail[..n]);
                self.tail = &self.tail[n..];
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// The line is cut at `LOG_LINE_MAX_LENGTH` while it is read: after
    /// 64 MiB with no newline, the line holds 64 KiB and has allocated no
    /// more than twice that. The next line is read whole.
    #[tokio::test]
    async fn read_line_capped_caps_the_line_while_reading() {
        let mut reader = BufReader::new(NewlineFreeRun {
            left: 64 * 1024 * 1024,
            chunk: 1024,
            tail: b"\nEND\n",
        });
        let mut line = BoundedLine::default();
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(line.bytes().len(), LOG_LINE_MAX_LENGTH);
        assert!(
            line.capacity() <= 2 * LOG_LINE_MAX_LENGTH,
            "capacity {}",
            line.capacity()
        );
        assert_eq!(take_bytes(&mut line), vec![b'a'; LOG_LINE_MAX_LENGTH]);
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(take_bytes(&mut line), b"END");
        assert!(!read_line_capped(&mut reader, &mut line).await.unwrap());
    }

    /// `take_text` decodes the kept bytes and empties the line without
    /// freeing its buffer, so the next line reuses the allocation.
    #[tokio::test]
    async fn take_text_reuses_the_line_buffer() {
        let mut input = vec![b'a'; LOG_LINE_MAX_LENGTH + 5];
        input.extend_from_slice(b"\nb\xff\r\n");
        let mut reader = BufReader::new(&input[..]);
        let mut line = BoundedLine::default();
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(take_text(&mut line), "a".repeat(LOG_LINE_MAX_LENGTH));
        assert!(!line.is_started());
        assert!(line.capacity() >= LOG_LINE_MAX_LENGTH);
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(take_text(&mut line), "b\\xff");
        assert!(line.capacity() >= LOG_LINE_MAX_LENGTH);
    }

    /// `take_text` cuts the decoded text to the limit again: escaping
    /// lengthens each undecodable byte to four characters, so 64 KiB of
    /// `\xff` bytes decodes to 256 KiB of text.
    #[tokio::test]
    async fn take_text_cuts_an_escaped_line_to_the_limit() {
        let mut input = vec![0xff; LOG_LINE_MAX_LENGTH + 10];
        input.push(b'\n');
        let mut reader = BufReader::new(&input[..]);
        let mut line = BoundedLine::default();
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(
            take_text(&mut line),
            "\\xff".repeat(LOG_LINE_MAX_LENGTH / 4)
        );
    }

    /// A last line with no newline is returned at EOF, cut to the limit if
    /// it is longer; EOF with nothing read returns `false`.
    #[tokio::test]
    async fn read_line_capped_returns_a_final_line_without_a_newline() {
        for len in [3, LOG_LINE_MAX_LENGTH + 10] {
            let mut reader = BufReader::new(NewlineFreeRun {
                left: len,
                chunk: 4096,
                tail: b"",
            });
            let mut line = BoundedLine::default();
            assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
            assert_eq!(
                take_bytes(&mut line).len(),
                len.min(LOG_LINE_MAX_LENGTH),
                "len {len}"
            );
            assert!(!read_line_capped(&mut reader, &mut line).await.unwrap());
        }
        let mut empty = BufReader::new(&b""[..]);
        assert!(!read_line_capped(&mut empty, &mut BoundedLine::default())
            .await
            .unwrap());
    }

    /// A call dropped while it waits for more output loses nothing: the
    /// next call continues the same line, as `select!` relies on.
    #[tokio::test]
    async fn read_line_capped_is_cancel_safe() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, read_half) = tokio::io::duplex(64);
        let mut reader = BufReader::new(read_half);
        let mut line = BoundedLine::default();
        writer.write_all(b"first ").await.unwrap();
        let waited = tokio::time::timeout(
            Duration::from_millis(50),
            read_line_capped(&mut reader, &mut line),
        )
        .await;
        assert!(waited.is_err(), "no newline yet, so the read waits");
        writer.write_all(b"half\nsecond\n").await.unwrap();
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(take_bytes(&mut line), b"first half");
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        assert_eq!(take_bytes(&mut line), b"second");
    }

    /// A cut that splits a UTF-8 character drops the part kept, so the line
    /// decodes as `truncate_line` cuts the whole line; other bytes that are
    /// not valid UTF-8 stay, to be escaped.
    #[test]
    fn utf8_complete_prefix_len_drops_only_a_split_character() {
        assert_eq!(utf8_complete_prefix_len(b"ab"), 2);
        assert_eq!(utf8_complete_prefix_len(b""), 0);
        // "€" is E2 82 AC.
        assert_eq!(utf8_complete_prefix_len(b"a\xe2"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xe2\x82"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xe2\x82\xac"), 4);
        // "😀" is F0 9F 98 80.
        assert_eq!(utf8_complete_prefix_len(b"a\xf0\x9f\x98"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xc3"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xc3\xa9"), 3);
        // The edges of each lead-byte range.
        assert_eq!(utf8_complete_prefix_len(b"a\xc2"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xdf"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xe0"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xef\xbf"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xf4\x8f\xbf"), 1);
        // An overlong E0 80 and a surrogate ED A0 can never be valid, but the
        // test is on the kept bytes alone, so they are dropped too.
        assert_eq!(utf8_complete_prefix_len(b"a\xe0\x80"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xed\xa0"), 1);
        // Not the start of a character: kept for decode_backslashreplace.
        assert_eq!(utf8_complete_prefix_len(b"a\x97"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xff"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xc0"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xc1"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xf5"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xf7\x80"), 3);
        assert_eq!(utf8_complete_prefix_len(b"\x82\x82\x82\x82"), 4);
    }

    /// A line of multi-byte characters longer than the limit gives the same
    /// text as `truncate_line` of the whole line, with no escape for a
    /// character the byte cut split.
    #[tokio::test]
    async fn a_cut_line_of_multibyte_characters_matches_truncate_line() {
        let whole = "€".repeat(LOG_LINE_MAX_LENGTH);
        let mut input = whole.clone().into_bytes();
        input.push(b'\n');
        let mut reader = BufReader::new(&input[..]);
        let mut line = BoundedLine::default();
        assert!(read_line_capped(&mut reader, &mut line).await.unwrap());
        let kept = take_bytes(&mut line);
        let decoded = decode_backslashreplace(&kept);
        assert_eq!(truncate_line(&decoded), truncate_line(&whole));
    }

    /// What `read_line_capped` and `kept_bytes` give for `input`, read in reads of
    /// at most `chunk` bytes.
    fn capped_lines(input: &[u8], chunk: usize) -> Vec<Vec<u8>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut reader = BufReader::with_capacity(chunk, input);
            let mut line = BoundedLine::default();
            let mut lines = Vec::new();
            while read_line_capped(&mut reader, &mut line).await.unwrap() {
                lines.push(take_bytes(&mut line));
            }
            lines
        })
    }

    /// A line that is not cut keeps an incomplete UTF-8 sequence at its end
    /// (for `decode_backslashreplace` to escape) and loses a trailing `\r`;
    /// a cut line keeps a `\r` at the cut.
    #[test]
    fn kept_bytes_drop_a_split_character_and_keep_a_cr_only_at_a_cut() {
        assert_eq!(
            capped_lines(b"abc\xe2\nde\r\nf\r", 4096),
            [b"abc\xe2".to_vec(), b"de".to_vec(), b"f".to_vec()]
        );
        let mut cr_at_cut = vec![b'a'; LOG_LINE_MAX_LENGTH - 1];
        cr_at_cut.extend_from_slice(b"\rbbbb\n");
        let mut kept = vec![b'a'; LOG_LINE_MAX_LENGTH - 1];
        kept.push(b'\r');
        assert_eq!(capped_lines(&cr_at_cut, 4096), [kept]);
        let mut crlf_at_limit = vec![b'a'; LOG_LINE_MAX_LENGTH - 1];
        crlf_at_limit.extend_from_slice(b"\r\n");
        assert_eq!(
            capped_lines(&crlf_at_limit, 4096),
            [vec![b'a'; LOG_LINE_MAX_LENGTH - 1]]
        );
    }

    /// The same-user reader and the helper's `LineFramer` keep each line in a
    /// `BoundedLine`, so they keep the same bytes of it. They differ only in
    /// what they do with them: `kept_bytes` strips a Windows `\r` from a line
    /// that was not cut and drops a UTF-8 character the cut split, and the
    /// framer does neither.
    #[test]
    fn session_lines_differ_from_the_helper_framer_only_in_cr_and_split_character() {
        let max = LOG_LINE_MAX_LENGTH;
        let framed_in_chunks_of = |input: &[u8], chunk: usize| {
            let mut framer = crate::helper_framer::LineFramer::new();
            let mut lines = Vec::new();
            for chunk in input.chunks(chunk) {
                framer.push(chunk, &mut |l| lines.push(l));
            }
            framer.finish(&mut |l| lines.push(l));
            lines
        };
        let session_in_reads_of = |input: &[u8], read: usize| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async {
                let mut reader = BufReader::with_capacity(read, input);
                let mut line = BoundedLine::default();
                let mut lines = Vec::new();
                while read_line_capped(&mut reader, &mut line).await.unwrap() {
                    lines.push(take_text(&mut line));
                }
                lines
            })
        };
        let session = |input: &[u8]| session_in_reads_of(input, 8192);
        let framed = |input: &[u8]| framed_in_chunks_of(input, 8192);

        let mut long = vec![b'x'; 3 * max];
        long.extend_from_slice(b"\nEND");
        let same = "x".repeat(max);
        for size in [1, 7, 4096, 100_000] {
            assert_eq!(session_in_reads_of(&long, size), [same.as_str(), "END"]);
            assert_eq!(framed_in_chunks_of(&long, size), [same.as_str(), "END"]);
        }

        assert_eq!(session(b"a\r\nb\r"), ["a", "b"]);
        assert_eq!(framed(b"a\r\nb\r"), ["a\r", "b\r"]);

        let mut split = vec![b'x'; max - 1];
        split.extend_from_slice("€\n".as_bytes());
        assert_eq!(session(&split), ["x".repeat(max - 1)]);
        // The framer escapes the split character's lead byte as `\xe2` and
        // then cuts the text to the limit, which keeps only the backslash.
        assert_eq!(framed(&split), [format!("{}\\", "x".repeat(max - 1))]);
    }

    /// A timeout partway through a line still hands on what was read of it:
    /// the line is kept outside the read's future, so the read's next call
    /// returns it at EOF. Unix only, as the rest of this tier.
    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_timeout_keeps_a_partial_line() {
        let (r, _) = run_with_config(SubprocessConfig {
            args: vec!["sh".into(), "-c".into(), "printf partial; sleep 5".into()],
            env_vars: HashMap::new(),
            working_dir: None,
            timeout: Some(Duration::from_millis(500)),
            user: None,
            cancel_method: CancelMethod::Terminate,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: false,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
        });
        assert_eq!(r.state, ActionState::Timeout);
        assert_eq!(r.stdout, "partial\n");
    }

    /// Through `run_subprocess`, a newline-free run of 1 MiB is one output
    /// line of exactly the 64 KiB prefix, and the line after it streams.
    /// Unix only, as the rest of this tier (`run_simple` runs `sh`); the
    /// read loop it covers has no platform branch.
    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_long_line_is_one_capped_line() {
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "head -c 1048576 /dev/zero | tr '\\0' 'a'; printf '\\nEND\\n'".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        let lines: Vec<&str> = r.stdout.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "lines: {:?}",
            lines.iter().map(|l| l.len()).collect::<Vec<_>>()
        );
        assert_eq!(lines[0], "a".repeat(LOG_LINE_MAX_LENGTH));
        assert_eq!(lines[1], "END");
    }

    /// Through `run_subprocess`, a line whose `\r` falls exactly at the
    /// 64 KiB cut keeps the `\r`: it is not the line's end, so only the
    /// line's newline and the bytes after the cut are dropped. Unix only, as
    /// the rest of this tier.
    #[cfg(unix)]
    #[test]
    fn test_run_subprocess_keeps_a_cr_at_the_cut() {
        let (r, _) = run_simple(vec![
            "sh".into(),
            "-c".into(),
            "head -c 65535 /dev/zero | tr '\\0' 'a'; printf '\\rbbb\\nEND\\n'".into(),
        ]);
        assert_eq!(r.state, ActionState::Success);
        let mut first = "a".repeat(LOG_LINE_MAX_LENGTH - 1);
        first.push('\r');
        assert_eq!(r.stdout, format!("{first}\nEND\n"));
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
    /// one so they cannot drift, and pin the helper's copy of the response line
    /// cap to `cross_user_helper`'s. (The line cap itself is one constant,
    /// `bounded_line::MAX_LINE_BYTES`.) Runs on every platform, because
    /// `crate::helper_framer` is included under `#[cfg(test)]` everywhere.
    #[test]
    fn helper_framer_decode_matches_subprocess_decode() {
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
            timeout_disarm: None,
            end_at_exit: false,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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
            timeout_disarm: None,
            end_at_exit: false,
            write_cancel_info: true,
            daemon_process: false,
            after_exit_drain: None,
            exit_read: None,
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

    /// On Windows `process_surely_exited` reads a running child as running
    /// and an exited one as exited; a negative pid, and pid 0, which
    /// `OpenProcess` refuses, read as running.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_windows_child_is_surely_exited_only_once_it_has_exited() {
        let mut child = tokio::process::Command::new("cmd")
            .args(["/C", "ping -n 2 127.0.0.1 >NUL & exit 7"])
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as i32;
        assert!(!process_surely_exited(pid));
        let started = std::time::Instant::now();
        while !process_surely_exited(pid) {
            assert!(started.elapsed() < Duration::from_secs(20), "never exited");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(child.wait().await.unwrap().code(), Some(7));
        assert!(!process_surely_exited(-1));
        assert!(!process_surely_exited(0));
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
        let guard = PidGuard::new(
            Some(slot.clone()),
            child.id().unwrap() as i32,
            crate::subprocess::platform::pin_root_identity(child.id().unwrap() as i32),
        );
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
