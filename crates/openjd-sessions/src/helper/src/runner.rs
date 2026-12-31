// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

use super::protocol::{
    constant_time_eq, send, CancelMethod, Command as HelperCommand, Response, RunCommand,
};
use super::runner_common::{DRAIN_AFTER_KILL, EXIT_DRAIN_IDLE, OUTPUT_DRAIN_AFTER_COMMAND_EXIT};
use crate::framer::{fit_out_payload, LineFramer};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use std::io::BufRead;
use std::os::unix::io::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::Instant;

/// Run a command, reading cancel commands from the provided stdin reader.
/// The stdin reader must be the same one used by main() to avoid buffering conflicts.
///
/// `expected_token` is the raw byte string the main loop verified at startup.
/// Every cancel command read from stdin during the run is verified against it
/// the same way a run command would be; cancels with the wrong token are
/// reported as `{"error":"invalid token"}` and do not affect the running child.
///
/// With `cmd.end_at_exit` the run follows the end-at-exit rules ([`run_to_exit`]);
/// otherwise the rules every action has ([`run_until_drained`]).
pub fn run_command(
    cmd: &RunCommand,
    stdin_buf: &mut std::io::BufReader<std::io::StdinLock<'_>>,
    expected_token: &str,
) -> Result<i32, String> {
    let mut child = unsafe {
        Command::new(&cmd.command)
            .args(&cmd.args)
            .envs(&cmd.env)
            .current_dir(&cmd.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .pre_exec(|| {
                nix::libc::dup2(1, 2);
                Ok(())
            })
            .process_group(0)
            .spawn()
            .map_err(|e| e.to_string())?
    };

    send(&Response::Pid { pid: child.id() });

    let child_stdout = child.stdout.take().unwrap();
    let mut io = RunIo::new(stdin_buf, expected_token, child_stdout);
    if cmd.end_at_exit {
        run_to_exit(&mut child, &mut io)
    } else {
        run_until_drained(&mut child, &mut io)
    }
}

/// What one read of the helper's stdin gave during a run.
enum StdinRead {
    /// A cancel command with the right token.
    Cancel(CancelMethod),
    /// The session closed the helper's stdin.
    Eof,
    /// Anything else: a partial line, a line that is not a command, a command
    /// with the wrong token (answered with `{"error":"invalid token"}`), or a
    /// Run or Shutdown command, which only the main loop acts on.
    Nothing,
}

/// The descriptors one run reads, and what it has read of them.
struct RunIo<'a, 'b> {
    stdin_buf: &'a mut std::io::BufReader<std::io::StdinLock<'b>>,
    expected_token: &'a str,
    stdin_raw: RawFd,
    /// Set once stdin reads EOF. Stdin is then left out of the poll set: a closed
    /// pipe reports POLLHUP on every `poll(2)`, so keeping it there would make the
    /// loop spin.
    stdin_eof: bool,
    child_raw: RawFd,
    child_buf: std::io::BufReader<ChildStdout>,
    /// Set once child stdout reached EOF or hung up. The loop then polls only stdin, so a
    /// cancel still reaches a command that closed its output and kept running. Output EOF
    /// alone does not terminate the command: it runs until it exits or a cancel arrives.
    /// The parent sends a cancel when the action times out.
    stdout_done: bool,
    // A bounded framer rather than read_line: non-UTF-8 does not abort the run,
    // per-line memory is bounded, and cancel is not starved by a blocking read.
    framer: LineFramer,
}

/// What one pass's `poll(2)` reported.
struct Ready {
    stdin: bool,
    /// The child's output has data (POLLIN).
    child_in: bool,
    /// The child's output hung up or failed (POLLHUP or POLLERR).
    child_hup: bool,
}

/// Single emit path for all read sites: trim_end drops trailing whitespace;
/// fit_out_payload holds Response::Out within the 128 KiB response limit.
fn emit_out(line: String) {
    let trimmed = line.trim_end();
    send(&Response::Out {
        out: fit_out_payload(trimmed).to_string(),
    });
}

impl<'a, 'b> RunIo<'a, 'b> {
    fn new(
        stdin_buf: &'a mut std::io::BufReader<std::io::StdinLock<'b>>,
        expected_token: &'a str,
        child_stdout: ChildStdout,
    ) -> Self {
        let stdin_raw = stdin_buf.get_ref().as_raw_fd();
        let child_raw = child_stdout.as_raw_fd();
        Self {
            stdin_buf,
            expected_token,
            stdin_raw,
            stdin_eof: false,
            child_raw,
            child_buf: std::io::BufReader::new(child_stdout),
            stdout_done: false,
            framer: LineFramer::new(),
        }
    }

    /// Wait up to `timeout_ms` for stdin or the child's output, and say which is
    /// ready. Stdin is polled until it reads EOF and the child's output until it is
    /// done. When the stdin reader already holds data from an earlier read, nothing is
    /// polled: the data is in userspace, where `poll(2)` on the raw fd won't see it.
    fn poll(&self, timeout_ms: u16) -> Ready {
        if !self.stdin_eof && !self.stdin_buf.buffer().is_empty() {
            return Ready {
                stdin: true,
                child_in: false,
                child_hup: false,
            };
        }
        // SAFETY: both descriptors stay open for the whole run: stdin is the
        // helper's own, and the child's output is owned by `child_buf`.
        let mut fds = Vec::with_capacity(2);
        let stdin_at = (!self.stdin_eof).then(|| {
            fds.push(PollFd::new(
                unsafe { BorrowedFd::borrow_raw(self.stdin_raw) },
                PollFlags::POLLIN,
            ));
            fds.len() - 1
        });
        let child_at = (!self.stdout_done).then(|| {
            fds.push(PollFd::new(
                unsafe { BorrowedFd::borrow_raw(self.child_raw) },
                PollFlags::POLLIN,
            ));
            fds.len() - 1
        });
        let _ = poll(&mut fds, PollTimeout::from(timeout_ms));
        let revents = |at: Option<usize>| {
            at.and_then(|i| fds[i].revents())
                .unwrap_or(PollFlags::empty())
        };
        let hup = PollFlags::POLLHUP | PollFlags::POLLERR;
        let (stdin, child) = (revents(stdin_at), revents(child_at));
        Ready {
            // A hang-up is read too, so that its EOF is seen.
            stdin: stdin.intersects(PollFlags::POLLIN | hup),
            child_in: child.contains(PollFlags::POLLIN),
            child_hup: child.intersects(hup),
        }
    }

    /// Read one line of stdin, which [`poll`](Self::poll) said is ready.
    fn read_stdin(&mut self) -> StdinRead {
        let mut line = String::new();
        if self.stdin_buf.read_line(&mut line).unwrap_or(0) == 0 {
            self.stdin_eof = true;
            return StdinRead::Eof;
        }
        let Ok(parsed_cmd) = serde_json::from_str::<HelperCommand>(&line) else {
            return StdinRead::Nothing;
        };
        // Every cancel command must carry the shared token. Cancels with a
        // wrong/missing token are rejected with an error response and must not
        // affect the running child.
        if !constant_time_eq(
            parsed_cmd.token().as_bytes(),
            self.expected_token.as_bytes(),
        ) {
            send(&Response::Error {
                error: "invalid token".into(),
            });
            return StdinRead::Nothing;
        }
        match parsed_cmd {
            HelperCommand::Cancel { method, .. } => StdinRead::Cancel(method),
            // Run/Shutdown lines received mid-run are ignored here — only Cancel is
            // meaningful inside the runner.
            _ => StdinRead::Nothing,
        }
    }

    /// Forward what the child's output holds after `ready`, and record its end. Returns
    /// whether anything was read.
    fn read_output(&mut self, ready: &Ready) -> Result<bool, String> {
        if self.stdout_done {
            return Ok(false);
        }
        if ready.child_in {
            // Non-blocking: one fill_buf per POLLIN, framed, then back to
            // poll() so cancel is never starved by a partial line.
            let data = match self.child_buf.fill_buf() {
                Ok(d) => d,
                // EINTR: retry via the poll loop, matching read_line's old behavior.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(false),
                Err(e) => return Err(e.to_string()),
            };
            if data.is_empty() {
                // EOF: flush the partial line. The direct command's exit, not EOF,
                // ends the action; the loop keeps polling it and servicing cancel.
                self.framer.finish(&mut emit_out);
                self.stdout_done = true;
                return Ok(false);
            }
            let n = data.len();
            self.framer.push(data, &mut emit_out);
            self.child_buf.consume(n);
            return Ok(true);
        }
        if ready.child_hup {
            // Drain buffered output through the framer, then flush the partial
            // line. POLLHUP fires only after all writers closed, so EOF is
            // guaranteed and this loop terminates.
            // POLLERR can also enter this path and does not imply all writers
            // closed; the drain stops on EOF or a read error either way.
            drain_child_output(&mut self.child_buf, &mut self.framer, &mut emit_out);
            self.framer.finish(&mut emit_out);
            self.stdout_done = true;
            return Ok(true);
        }
        Ok(false)
    }

    /// Drain what the child's output holds, until EOF, and flush the partial line.
    fn drain_to_eof(&mut self) {
        if !self.stdout_done {
            drain_child_output(&mut self.child_buf, &mut self.framer, &mut emit_out);
        }
        self.framer.finish(&mut emit_out);
    }
}

/// The run of an action without `endAtExit`: the action ends at the command's exit
/// once its output settled (EOF, or `OUTPUT_DRAIN_AFTER_COMMAND_EXIT` after the exit),
/// and a descendant that outlives it is left running.
fn run_until_drained(child: &mut Child, io: &mut RunIo<'_, '_>) -> Result<i32, String> {
    let child_pid = Pid::from_raw(child.id() as i32);
    let mut child_killed = false;
    let mut escalation_deadline: Option<Instant> = None;
    let mut command_exit_status: Option<ExitStatus> = None;
    let mut command_exit_deadline: Option<Instant> = None;

    loop {
        if let Some(status) = command_exit_status {
            // The action ends once the command's output settled: EOF, or the drain
            // deadline while a descendant still holds stdout. A notify period still
            // pending at that point continues as a detached escalation, as the
            // same-user path's delayed terminate does.
            let drain_over =
                command_exit_deadline.is_some_and(|deadline| Instant::now() >= deadline);
            if io.stdout_done || drain_over {
                if let Some(deadline) = escalation_deadline {
                    spawn_detached_escalation(child_pid, deadline);
                }
                io.framer.finish(&mut emit_out);
                return Ok(status.code().unwrap_or(-1));
            }
        }
        if let Some(deadline) = escalation_deadline {
            if Instant::now() >= deadline {
                // Notify period over — escalate now.
                let _ = killpg(child_pid, Signal::SIGKILL);
                child_killed = true;
                escalation_deadline = None;
            }
        }

        // The direct command's exit produces no fd event while a descendant holds
        // stdout, or once stdout is done, so the loop must wake periodically to poll it
        // with try_wait.
        let ready = io.poll(poll_timeout_ms(
            child_killed,
            &[escalation_deadline, command_exit_deadline],
            Instant::now(),
        ));

        if ready.stdin {
            if let StdinRead::Cancel(method) = io.read_stdin() {
                match method {
                    CancelMethod::Terminate => {
                        let _ = killpg(child_pid, Signal::SIGKILL);
                        child_killed = true;
                    }
                    CancelMethod::NotifyThenTerminate {
                        notify_period_in_seconds,
                    } => {
                        let _ = killpg(child_pid, Signal::SIGTERM);
                        escalation_deadline = Some(
                            Instant::now()
                                + std::time::Duration::from_secs(notify_period_in_seconds),
                        );
                    }
                }
            }
        }

        io.read_output(&ready)?;

        // After a hard kill (Terminate or the escalation), poll for the child's exit
        // even without fd events, then drain and return. An exit after a notify is
        // recorded below like any other exit: the remaining group keeps its notify
        // period, the loop head ends the action at EOF or the drain deadline, and the
        // escalation fires at its deadline, in the loop or detached, as in the same-user
        // path and the Windows runner.
        if command_exit_status.is_none() && child_killed {
            if let Ok(Some(status)) = child.try_wait() {
                // Kill the child's process group first so write ends held by
                // group members close and the drain below normally reaches EOF
                // quickly. A grandchild that left the group (setsid) can still
                // hold the pipe open and stall this drain — a pre-existing
                // limitation, unchanged here. Buffered data survives, so
                // nothing written is lost.
                let _ = killpg(child_pid, Signal::SIGKILL);
                // Drain buffered output through the framer, then flush the
                // trailing partial line.
                io.drain_to_eof();
                return Ok(status.code().unwrap_or(-1));
            }
        } else if command_exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    command_exit_status = Some(status);
                    command_exit_deadline = Some(Instant::now() + OUTPUT_DRAIN_AFTER_COMMAND_EXIT);
                }
                Ok(None) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

/// The run of an action with `endAtExit` (embedded-cross-user-helper.md "Ending at the
/// command's exit", invariant C there):
///
/// 1. the exit is found without reaping the command ([`exited_unreaped`]), and
///    `childExited` is sent at once, with whether a cancel was acted on before it;
/// 2. the drain after the exit ends at EOF, after `EXIT_DRAIN_IDLE` with no output,
///    `OUTPUT_DRAIN_AFTER_COMMAND_EXIT` after the exit, or `DRAIN_AFTER_KILL` after a
///    hard kill, whichever is first;
/// 3. from the exit on, a `NOTIFY_THEN_TERMINATE` cancel is not acted on, and a
///    `TERMINATE` cancel kills the group and so ends the drain within `DRAIN_AFTER_KILL`;
/// 4. at the drain's end, what is left of the process group is SIGKILLed, unless the
///    notify period of a cancel acted on before the exit is still pending, which then
///    continues as a detached escalation; only then is the command reaped, so the
///    group's id cannot have been reused by the kill.
fn run_to_exit(child: &mut Child, io: &mut RunIo<'_, '_>) -> Result<i32, String> {
    let child_pid = Pid::from_raw(child.id() as i32);
    // Whether a cancel was acted on before the exit.
    let mut canceled = false;
    let mut escalation_deadline: Option<Instant> = None;
    // The drain's bound after a hard kill, before or after the exit.
    let mut kill_drain_deadline: Option<Instant> = None;
    let mut exit_at: Option<Instant> = None;
    let mut last_output_at: Option<Instant> = None;

    loop {
        let now = Instant::now();
        note_exit(child_pid, &mut exit_at, canceled)?;
        if let Some(at) = exit_at {
            if drain_over(now, at, last_output_at, io.stdout_done, kill_drain_deadline) {
                io.framer.finish(&mut emit_out);
                match escalation_deadline {
                    Some(deadline) => spawn_detached_escalation(child_pid, deadline),
                    None => {
                        let _ = killpg(child_pid, Signal::SIGKILL);
                    }
                }
                let status = child.wait().map_err(|e| e.to_string())?;
                return Ok(status.code().unwrap_or(-1));
            }
        }
        if escalation_deadline.is_some_and(|deadline| now >= deadline) {
            // Notify period over — escalate now.
            let _ = killpg(child_pid, Signal::SIGKILL);
            escalation_deadline = None;
            kill_drain_deadline = Some(now + DRAIN_AFTER_KILL);
        }

        // The exit produces no fd event while a descendant holds the output, or once
        // it is done, so the loop wakes at least every 50 ms to look for it.
        let idle_deadline =
            exit_at.map(|at| last_output_at.map_or(at, |t| t.max(at)) + EXIT_DRAIN_IDLE);
        let ready = io.poll(poll_timeout_ms(
            false,
            &[
                escalation_deadline,
                exit_at.map(|at| at + OUTPUT_DRAIN_AFTER_COMMAND_EXIT),
                idle_deadline,
                kill_drain_deadline,
            ],
            Instant::now(),
        ));

        if ready.stdin {
            if let StdinRead::Cancel(method) = io.read_stdin() {
                // The exit wins over a cancel read in the same pass: look for it
                // again before acting, so a cancel that came after the exit is not
                // taken for one before it (rule 3).
                note_exit(child_pid, &mut exit_at, canceled)?;
                let now = Instant::now();
                match (method, exit_at.is_some()) {
                    (CancelMethod::Terminate, exited) => {
                        let _ = killpg(child_pid, Signal::SIGKILL);
                        // A terminate ends a pending notify period.
                        escalation_deadline = None;
                        kill_drain_deadline = Some(now + DRAIN_AFTER_KILL);
                        canceled |= !exited;
                    }
                    // A notify after the exit is not acted on.
                    (CancelMethod::NotifyThenTerminate { .. }, true) => {}
                    (
                        CancelMethod::NotifyThenTerminate {
                            notify_period_in_seconds,
                        },
                        false,
                    ) => {
                        let _ = killpg(child_pid, Signal::SIGTERM);
                        escalation_deadline =
                            Some(now + std::time::Duration::from_secs(notify_period_in_seconds));
                        canceled = true;
                    }
                }
            }
        }

        if io.read_output(&ready)? {
            last_output_at = Some(Instant::now());
        }
    }
}

/// If the command has exited and `exit_at` is not yet set, set it to now and send
/// `childExited` with `canceled`, whether a cancel was acted on before the exit.
fn note_exit(pid: Pid, exit_at: &mut Option<Instant>, canceled: bool) -> Result<(), String> {
    if exit_at.is_none() && exited_unreaped(pid)? {
        *exit_at = Some(Instant::now());
        send(&Response::ChildExited {
            child_exited: true,
            canceled,
        });
    }
    Ok(())
}

/// Whether the end-at-exit drain is over at `now` (rule 2 of [`run_to_exit`]): the
/// output reached EOF; `OUTPUT_DRAIN_AFTER_COMMAND_EXIT` has passed since the exit at
/// `exit_at`; `EXIT_DRAIN_IDLE` has passed with no output since the later of the exit
/// and the last output read (`last_output_at`); or the bound after a hard kill
/// (`kill_drain_deadline`) has passed.
fn drain_over(
    now: Instant,
    exit_at: Instant,
    last_output_at: Option<Instant>,
    stdout_done: bool,
    kill_drain_deadline: Option<Instant>,
) -> bool {
    let idle_from = last_output_at.map_or(exit_at, |t| t.max(exit_at));
    stdout_done
        || now >= exit_at + OUTPUT_DRAIN_AFTER_COMMAND_EXIT
        || now >= idle_from + EXIT_DRAIN_IDLE
        || kill_drain_deadline.is_some_and(|d| now >= d)
}

/// Whether the command `pid` has exited, without reaping it: a `waitid(WNOWAIT)`, so the
/// command stays a zombie, its process id and process group id stay reserved, and a
/// later `killpg` cannot reach another process's group.
fn exited_unreaped(pid: Pid) -> Result<bool, String> {
    let id = nix::libc::id_t::try_from(pid.as_raw()).map_err(|e| e.to_string())?;
    // SAFETY: `info` is a zeroed, writable `siginfo_t`; `waitid` writes it and
    // reads nothing else. WNOWAIT leaves the child waitable, so the run's own
    // `wait` still collects it.
    unsafe {
        let mut info: nix::libc::siginfo_t = std::mem::zeroed();
        let rc = nix::libc::waitid(
            nix::libc::P_PID,
            id,
            &mut info,
            nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
        );
        if rc != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // WNOHANG with no exited child leaves `info` zeroed.
        Ok(info.si_signo != 0)
    }
}

/// How long one pass of the runner's loop may block in `poll(2)`, in milliseconds: 100
/// after a hard kill; otherwise 50, or the time left until the nearest of `deadlines`
/// when that is shorter, and never less than 1.
fn poll_timeout_ms(child_killed: bool, deadlines: &[Option<Instant>], now: Instant) -> u16 {
    if child_killed {
        return 100;
    }
    let nearest = deadlines
        .iter()
        .flatten()
        .map(|deadline| deadline.saturating_duration_since(now))
        .min();
    nearest
        .map_or(50, |remaining| remaining.as_millis().min(50) as u16)
        .max(1)
}

/// SIGKILL the command's process group at `deadline` from a detached thread.
///
/// Used when an action ends while a notify period is still pending: the remaining
/// group keeps its notify period, and the helper delivers the escalation without
/// holding the action open, provided it is still running at the deadline. A
/// helper shutdown before then ends this thread with the process and leaves the
/// group alone, as the same-user `spawn_delayed_terminate` task does when its
/// runtime is dropped.
fn spawn_detached_escalation(child_pid: Pid, deadline: Instant) {
    std::thread::spawn(move || {
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        let _ = killpg(child_pid, Signal::SIGKILL);
    });
}

/// Drain all currently-available buffered child output through the framer,
/// stopping at EOF (an empty read) or a read error. `EINTR` is retried rather
/// than surfaced, matching the behavior `read_line` provided before it was
/// replaced by `fill_buf`. Does not flush the trailing partial line — the
/// caller does that via [`LineFramer::finish`].
fn drain_child_output(
    reader: &mut impl BufRead,
    framer: &mut LineFramer,
    emit: &mut impl FnMut(String),
) {
    loop {
        let data = match reader.fill_buf() {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue, // EINTR: retry
            Err(_) => break,
        };
        if data.is_empty() {
            break;
        }
        let n = data.len();
        framer.push(data, emit);
        reader.consume(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    /// Reader that returns `EINTR` on its first read, one line on its second,
    /// then EOF — proving the drain retries an interrupted read instead of
    /// aborting or dropping the line.
    struct InterruptThenData {
        step: usize,
    }

    impl std::io::Read for InterruptThenData {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.step += 1;
            match self.step {
                1 => Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
                2 => {
                    buf[..6].copy_from_slice(b"hello\n");
                    Ok(6)
                }
                _ => Ok(0),
            }
        }
    }

    /// The timeout passed to `poll(2)` is normally 50 ms, 100 ms after a hard
    /// kill, and shorter when a pending deadline is nearer.
    #[test]
    fn poll_timeout_is_50_ms_capped_by_the_nearest_deadline() {
        let now = Instant::now();
        let after = |ms: u64| Some(now + std::time::Duration::from_millis(ms));

        assert_eq!(poll_timeout_ms(false, &[None, None], now), 50);
        assert_eq!(poll_timeout_ms(false, &[after(10_000), None], now), 50);
        assert_eq!(poll_timeout_ms(false, &[after(10_000), after(20)], now), 20);
        assert_eq!(poll_timeout_ms(false, &[after(7), after(20)], now), 7);
        assert_eq!(
            poll_timeout_ms(false, &[None, after(30), None, after(9)], now),
            9
        );
        // A deadline that is due still polls for a millisecond.
        assert_eq!(poll_timeout_ms(false, &[Some(now), None], now), 1);
        assert_eq!(poll_timeout_ms(true, &[None, None], now), 100);
        assert_eq!(poll_timeout_ms(true, &[after(7), None], now), 100);
    }

    #[test]
    fn drain_survives_interrupted_read() {
        let mut reader = BufReader::new(InterruptThenData { step: 0 });
        let mut framer = LineFramer::new();
        let mut lines: Vec<String> = Vec::new();
        drain_child_output(&mut reader, &mut framer, &mut |line| lines.push(line));
        framer.finish(&mut |line| lines.push(line));
        assert_eq!(lines, vec!["hello".to_string()]);
    }

    /// `exited_unreaped` sees a child's exit and leaves it a zombie, so `wait`
    /// still collects its status afterwards.
    #[test]
    fn an_exit_is_seen_without_reaping_the_child() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .spawn()
            .expect("spawn sh");
        let pid = Pid::from_raw(child.id() as i32);
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while !exited_unreaped(pid).unwrap() {
            assert!(Instant::now() < deadline, "the exit was never seen");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Still a zombie: the status is there to collect.
        assert!(exited_unreaped(pid).unwrap());
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    /// The end-at-exit drain ends at EOF, 5 s after the exit, 50 ms with no output
    /// counted from the later of the exit and the last output, or at the bound after
    /// a hard kill; and not before any of these.
    #[test]
    fn the_drain_ends_at_the_first_of_its_bounds() {
        let at = Instant::now();
        let ms = |n: u64| std::time::Duration::from_millis(n);
        // Nothing is due just after the exit.
        assert!(!drain_over(at + ms(10), at, None, false, None));
        assert!(drain_over(at + ms(10), at, None, true, None));
        // Idle from the exit when the last output came before it.
        assert!(!drain_over(
            at + ms(49),
            at,
            Some(at - ms(1000)),
            false,
            None
        ));
        assert!(drain_over(
            at + ms(50),
            at,
            Some(at - ms(1000)),
            false,
            None
        ));
        // Idle from the last output when it came after the exit.
        assert!(!drain_over(at + ms(80), at, Some(at + ms(40)), false, None));
        assert!(drain_over(at + ms(90), at, Some(at + ms(40)), false, None));
        // Output that keeps coming is cut at 5 s.
        assert!(!drain_over(
            at + ms(4999),
            at,
            Some(at + ms(4990)),
            false,
            None
        ));
        assert!(drain_over(
            at + ms(5000),
            at,
            Some(at + ms(4999)),
            false,
            None
        ));
        // The bound after a kill.
        let kill = Some(at + ms(1000));
        assert!(!drain_over(
            at + ms(999),
            at,
            Some(at + ms(990)),
            false,
            kill
        ));
        assert!(drain_over(
            at + ms(1000),
            at,
            Some(at + ms(999)),
            false,
            kill
        ));
    }

    /// A running child reads as not exited.
    #[test]
    fn a_running_child_is_not_exited() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .expect("spawn sh");
        let pid = Pid::from_raw(child.id() as i32);
        assert!(!exited_unreaped(pid).unwrap());
        let _ = child.kill();
        let _ = child.wait();
    }
}
