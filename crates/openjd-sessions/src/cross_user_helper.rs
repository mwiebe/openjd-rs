// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Persistent cross-user helper process for subprocess execution.
//!
//! On POSIX, the helper is launched via `sudo -u <user> -i <helper_path>`.
//! On Windows, the helper is launched via `CreateProcessAsUserW` / `CreateProcessWithLogonW`.
//!
//! In both cases the helper communicates over newline-delimited JSON on stdin/stdout,
//! avoiding per-action login costs and enabling reliable cancellation from the
//! target user's context.

use std::io::Read;
use std::path::Path;

use crate::action::{ActionMessage, ActionState};
use crate::error::SessionError;
use crate::logging::LogContent;

/// Maximum bytes for a single JSON response line from the helper's stdout.
/// Matches the helper binary's own `MAX_LINE_LENGTH` (128 KB).
pub(crate) const MAX_RESPONSE_LINE_LENGTH: usize = 128 * 1024;
use crate::session_user::SessionUser;

/// Length of the shared auth token in characters.
///
/// Matches the helper's `AUTH_TOKEN_LEN` constant. The helper rejects
/// `--auth-token` values of any other length.
pub(crate) const AUTH_TOKEN_LEN: usize = 22;

/// 64-character URL-safe alphabet used to render the auth token.
///
/// Chosen so that `byte & 0x3F` is a uniform index with no rejection
/// sampling. The character set avoids `+` / `/` / `=` / whitespace so the
/// token is safe in argv, JSON, filenames, and log lines without quoting.
const AUTH_TOKEN_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Generate a fresh per-helper auth token: [`AUTH_TOKEN_LEN`] ASCII characters
/// drawn from [`AUTH_TOKEN_ALPHABET`]. Uses the OS CSPRNG via `getrandom::fill`.
///
/// Each character contributes 6 bits of entropy (64-char alphabet), so
/// 22 characters ≥ 128 bits of entropy.
pub(crate) fn generate_auth_token() -> Result<String, SessionError> {
    let mut raw = [0u8; AUTH_TOKEN_LEN];
    getrandom::fill(&mut raw).map_err(|e| {
        SessionError::HelperCommunication(format!("Failed to generate auth token: {e}"))
    })?;
    let mut out = String::with_capacity(AUTH_TOKEN_LEN);
    for b in raw {
        out.push(AUTH_TOKEN_ALPHABET[(b & 0x3F) as usize] as char);
    }
    Ok(out)
}

/// Return `cmd` extended with `"token": <auth_token>`.
///
/// `cmd` must be a JSON object, since every helper command is an object.
/// If the caller's map already contains a `"token"` entry, it is overwritten
/// — `augment_with_token` is the sole owner of that field in outgoing
/// commands.
fn augment_with_token(
    cmd: &serde_json::Value,
    auth_token: &str,
) -> Result<serde_json::Value, SessionError> {
    let serde_json::Value::Object(map) = cmd else {
        return Err(SessionError::HelperCommunication(format!(
            "helper command must be a JSON object, got: {cmd}"
        )));
    };
    let mut with_token = map.clone();
    with_token.insert(
        "token".to_string(),
        serde_json::Value::String(auth_token.to_string()),
    );
    Ok(serde_json::Value::Object(with_token))
}

// ── Async helper reader ──

/// Future type returned by `AsyncHelperReader::next_response`.
type NextResponseFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Option<Result<serde_json::Value, SessionError>>>
            + Send
            + 'a,
    >,
>;

/// Async stream of JSON responses from the helper's stdout.
/// Both platforms use a reader thread + async channel.
pub(crate) trait AsyncHelperReader: Send {
    /// Receive the next JSON response. Returns None when the helper exits.
    fn next_response(&mut self) -> NextResponseFuture<'_>;
    /// How many responses the reader thread has queued, ready without
    /// waiting.
    fn queued_responses(&self) -> usize;
    /// The next queued response, without waiting.
    fn try_next_response(&mut self) -> QueuedResponse;
}

/// What [`AsyncHelperReader::try_next_response`] found.
pub(crate) enum QueuedResponse {
    /// A response the reader thread had queued.
    Ready(Result<serde_json::Value, SessionError>),
    /// Nothing is queued, and the helper's stdout is still open.
    Empty,
    /// Nothing is queued, and the helper's stdout has closed: what
    /// [`AsyncHelperReader::next_response`] reports as `None`.
    Closed,
}

/// The reader thread's channel, shared by both platforms.
type ResponseReceiver =
    tokio::sync::mpsc::UnboundedReceiver<Result<serde_json::Value, SessionError>>;
/// The sending side of [`ResponseReceiver`].
type ResponseSender = tokio::sync::mpsc::UnboundedSender<Result<serde_json::Value, SessionError>>;

/// A reader thread's channel.
fn response_channel() -> (ResponseSender, ResponseReceiver) {
    tokio::sync::mpsc::unbounded_channel()
}

/// The most responses [`HelperResponses::handle_queued`] handles before
/// [`run_via_helper`] writes a timeout or token cancel.
const PRE_CANCEL_RESPONSE_LIMIT: usize = 1024;

/// [`AsyncHelperReader::queued_responses`] for the reader thread's channel,
/// shared by both platforms.
fn queued_response_count(rx: &ResponseReceiver) -> usize {
    rx.len()
}

/// [`AsyncHelperReader::try_next_response`] for the reader thread's channel,
/// shared by both platforms.
fn try_recv_response(rx: &mut ResponseReceiver) -> QueuedResponse {
    match rx.try_recv() {
        Ok(resp) => QueuedResponse::Ready(resp),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => QueuedResponse::Empty,
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => QueuedResponse::Closed,
    }
}

/// The reader thread's body on both platforms: parse each line of the
/// helper's stdout as one JSON response and send it to `tx`, until EOF, a
/// read error, or `tx` closing.
///
/// A line of [`MAX_RESPONSE_LINE_LENGTH`] bytes or more, not counting its
/// newline, is sent as an error and skipped. A final line with no newline is
/// a helper that exited while it wrote a response (the helper's
/// `protocol::send` writes the JSON, then the newline). It is sent if it
/// parses as a whole response. Otherwise it is dropped and the stream ends
/// as at EOF, so [`run_via_helper`] classifies the exit from its cancel and
/// timeout state rather than from a parse error.
fn relay_helper_responses<R: Read>(stdout: R, tx: &ResponseSender) {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match Read::take(&mut reader, MAX_RESPONSE_LINE_LENGTH as u64).read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => {
                if !line.ends_with('\n') {
                    if n < MAX_RESPONSE_LINE_LENGTH {
                        if let Ok(resp) = serde_json::from_str(&line) {
                            // The stream ends next either way, so a closed
                            // receiver changes nothing.
                            let _ = tx.send(Ok(resp));
                        }
                        break;
                    }
                    // Line exceeded limit — discard remainder and report error
                    let mut discard = Vec::new();
                    let _ = reader.read_until(b'\n', &mut discard);
                    let result = Err(SessionError::HelperCommunication(format!(
                        "response line exceeds {MAX_RESPONSE_LINE_LENGTH} byte limit"
                    )));
                    if tx.send(result).is_err() {
                        break;
                    }
                    continue;
                }
                let result = serde_json::from_str(line.trim_end())
                    .map_err(|e| SessionError::HelperCommunication(format!("parse error: {e}")));
                if tx.send(result).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// Unix: async reads using a reader thread + channel (same pattern as Windows).
/// While AsyncFd could theoretically provide zero-thread async reads on Unix,
/// it doesn't implement AsyncRead directly. The reader thread approach is
/// simple, uniform across platforms, and has negligible overhead.
#[cfg(unix)]
pub(crate) struct UnixAsyncHelperReader {
    rx: ResponseReceiver,
    _thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl UnixAsyncHelperReader {
    pub fn new(stdout: std::process::ChildStdout) -> Result<Self, SessionError> {
        let (tx, rx) = response_channel();
        let thread = std::thread::spawn(move || relay_helper_responses(stdout, &tx));
        Ok(Self {
            rx,
            _thread: Some(thread),
        })
    }
}

#[cfg(unix)]
impl AsyncHelperReader for UnixAsyncHelperReader {
    fn next_response(&mut self) -> NextResponseFuture<'_> {
        Box::pin(async { self.rx.recv().await })
    }
    fn queued_responses(&self) -> usize {
        queued_response_count(&self.rx)
    }
    fn try_next_response(&mut self) -> QueuedResponse {
        try_recv_response(&mut self.rx)
    }
}

/// Windows: reader thread relays lines from the sync pipe to an async channel.
#[cfg(windows)]
pub(crate) struct WindowsAsyncHelperReader {
    rx: ResponseReceiver,
    _thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl WindowsAsyncHelperReader {
    pub fn new(stdout: std::fs::File) -> Self {
        let (tx, rx) = response_channel();
        let thread = std::thread::spawn(move || relay_helper_responses(stdout, &tx));
        Self {
            rx,
            _thread: Some(thread),
        }
    }
}

#[cfg(windows)]
impl AsyncHelperReader for WindowsAsyncHelperReader {
    fn next_response(&mut self) -> NextResponseFuture<'_> {
        Box::pin(async { self.rx.recv().await })
    }
    fn queued_responses(&self) -> usize {
        queued_response_count(&self.rx)
    }
    fn try_next_response(&mut self) -> QueuedResponse {
        try_recv_response(&mut self.rx)
    }
}

/// Manages a long-lived helper process for cross-user command execution (POSIX).
///
/// On POSIX: launched via `sudo -u <user> -i <helper_path> --auth-token <TOKEN>`.
/// Communicates over newline-delimited JSON on stdin/stdout. Every request
/// carries the shared `auth_token` string; the helper rejects anything else.
#[cfg(unix)]
pub(crate) struct CrossUserHelper {
    child: std::process::Child,
    stdin: std::io::BufWriter<std::process::ChildStdin>,
    pub(crate) async_reader: UnixAsyncHelperReader,
    /// 22-char auth token shared with the helper. Included in every command
    /// sent over `stdin` and over the dup'd `cancel_writer`.
    auth_token: String,
}

/// Windows variant: the child is a raw process handle from `CreateProcessAsUserW`,
/// not a `std::process::Child`. We wrap stdin/stdout from the pipe handles.
#[cfg(windows)]
pub(crate) struct CrossUserHelperWin {
    process_handle: HelperProcessHandle,
    stdin: std::io::BufWriter<std::fs::File>,
    pub(crate) async_reader: WindowsAsyncHelperReader,
    /// 22-char auth token shared with the helper. Included in every command
    /// sent over `stdin` and over the dup'd `cancel_writer`.
    auth_token: String,
}

/// The helper's process handle from `win32::spawn_as_user_with_stdin`, owned by one
/// [`CrossUserHelperWin`], which closes it in `shutdown` or `Drop`.
///
/// `HANDLE` holds a raw pointer, so it is neither `Send` nor `Sync`, and
/// without this wrapper neither would be `CrossUserHelperWin`, the `Session`
/// that holds one, or a `ServiceSession`. The rest of the helper's fields are
/// `Send + Sync`, and the compiler checks that from their types.
#[cfg(windows)]
struct HelperProcessHandle(windows::Win32::Foundation::HANDLE);

// SAFETY: the handle is a process-wide kernel object handle, not memory the
// pointer refers to, so the thread that uses it doesn't matter: the only
// calls made with it are `WaitForSingleObject`, `TerminateProcess` and
// `CloseHandle`, which accept a handle from any thread of the process.
// `HANDLE` is `!Send` only because it holds a raw pointer.
#[cfg(windows)]
unsafe impl Send for HelperProcessHandle {}
// SAFETY: `&HelperProcessHandle` gives nothing to call: `CrossUserHelperWin`
// uses the handle only through `&mut self` (`shutdown`) and in `Drop`, so a
// shared reference on another thread cannot use or close it concurrently.
#[cfg(windows)]
unsafe impl Sync for HelperProcessHandle {}

#[cfg(unix)]
impl CrossUserHelper {
    /// Spawn the helper binary as the given user via sudo (POSIX).
    ///
    /// Generates a fresh per-helper auth token, passes it to the helper as
    /// `--auth-token <TOKEN>`, and stores it on the returned struct so every
    /// subsequent command can echo it back.
    ///
    /// Returns `(helper, cancel_writer)` where `cancel_writer` is a dup'd copy
    /// of the helper's stdin fd. This allows sending cancel commands even while
    /// the helper struct is moved to a runner during action execution.
    #[cfg(unix)]
    pub fn spawn(
        helper_path: &Path,
        user: &dyn SessionUser,
    ) -> Result<(Self, std::fs::File), SessionError> {
        let auth_token = generate_auth_token()?;
        let mut child = std::process::Command::new("sudo")
            .args([
                "-u",
                user.user(),
                "-i",
                &helper_path.to_string_lossy(),
                "--auth-token",
                &auth_token,
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|source| SessionError::SubprocessStart {
                // Don't include the token in error messages.
                command: format!(
                    "sudo -u {} -i {} --auth-token <redacted>",
                    user.user(),
                    helper_path.display()
                ),
                source,
            })?;

        let child_stdin = child.stdin.take().expect("stdin was piped");

        // Dup the stdin fd so we can write cancel commands from Session::cancel_action
        // while the helper is owned by a runner.
        use std::os::unix::io::{AsFd, FromRawFd, IntoRawFd};
        let dup_fd = nix::unistd::dup(child_stdin.as_fd()).map_err(|e| {
            SessionError::HelperCommunication(format!("Failed to dup helper stdin fd: {e}"))
        })?;
        let cancel_writer = unsafe { FromRawFd::from_raw_fd(dup_fd.into_raw_fd()) };

        let stdin = std::io::BufWriter::new(child_stdin);
        let async_reader =
            UnixAsyncHelperReader::new(child.stdout.take().expect("stdout was piped"))?;

        Ok((
            Self {
                child,
                stdin,
                async_reader,
                auth_token,
            },
            cancel_writer,
        ))
    }

    /// The shared auth token. Callers that write directly to the helper's
    /// stdin (like the cancel_writer path) must include this in every request.
    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// Send a JSON command to the helper, injecting the shared auth token.
    ///
    /// `cmd` must be a JSON object; the helper's protocol requires every
    /// command to be an object. The token is inserted as `"token"` before
    /// the line is written.
    pub fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError> {
        use std::io::Write;
        let payload = augment_with_token(cmd, &self.auth_token)?;
        serde_json::to_writer(&mut self.stdin, &payload).map_err(|e| {
            SessionError::HelperCommunication(format!("Failed to write to helper stdin: {e}"))
        })?;
        self.stdin.write_all(b"\n").map_err(|e| {
            SessionError::HelperCommunication(format!("Failed to write newline to helper: {e}"))
        })?;
        self.stdin.flush().map_err(|e| {
            SessionError::HelperCommunication(format!("Failed to flush helper stdin: {e}"))
        })?;
        Ok(())
    }

    /// Send a tokenized shutdown command and wait for the child to exit.
    pub fn shutdown(&mut self) {
        let _ = self.send_command(&serde_json::json!({"shutdown": true}));
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
impl Drop for CrossUserHelper {
    fn drop(&mut self) {
        // Safety net: kill the child if shutdown() wasn't called.
        if let Ok(None) = self.child.try_wait() {
            log::warn!(target: "openjd.sessions", "CrossUserHelper dropped without shutdown(), killing child process");
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(windows)]
impl CrossUserHelperWin {
    /// Spawn the helper binary as the given user via `CreateProcessAsUserW` (Windows).
    ///
    /// Generates a fresh per-helper auth token, passes it to the helper as
    /// `--auth-token <TOKEN>`, and stores it on the returned struct so every
    /// subsequent command can echo it back.
    ///
    /// Returns `(helper, cancel_writer)` where `cancel_writer` is a `DuplicateHandle`'d
    /// copy of the helper's stdin pipe. This allows sending cancel commands even while
    /// the helper struct is moved to a runner during action execution.
    pub fn spawn(
        helper_path: &Path,
        user: &dyn SessionUser,
    ) -> Result<(Self, std::fs::File), SessionError> {
        use crate::session_user::WindowsSessionUser;
        use std::collections::HashMap;
        use std::os::windows::io::FromRawHandle;
        use windows::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS};
        use windows::Win32::System::Threading::GetCurrentProcess;

        let wu = user
            .as_any()
            .downcast_ref::<WindowsSessionUser>()
            .ok_or_else(|| {
                SessionError::Runtime("Cross-user on Windows requires WindowsSessionUser".into())
            })?;

        let auth_token = generate_auth_token()?;

        let spawned = crate::win32::spawn_as_user_with_stdin(
            &[
                helper_path.to_string_lossy().to_string(),
                "--auth-token".to_string(),
                auth_token.clone(),
            ],
            &HashMap::new(),
            None, // working_dir — helper doesn't need one
            wu.password(),
            wu.user(),
            wu.logon_token(),
        )
        .map_err(|e| SessionError::SubprocessStart {
            // Don't include the token in error messages.
            command: format!(
                "spawn_as_user_with_stdin {} --auth-token <redacted>",
                helper_path.display()
            ),
            source: std::io::Error::other(e),
        })?;

        let stdin_write = spawned.stdin_write.ok_or_else(|| {
            SessionError::HelperCommunication(
                "spawn_as_user_with_stdin did not return stdin pipe".into(),
            )
        })?;

        // Convert OwnedHandle → File for stdin
        let stdin_file: std::fs::File = stdin_write.into();

        // DuplicateHandle to create a cancel_writer (like dup() on POSIX)
        let cancel_writer = unsafe {
            use std::os::windows::io::AsRawHandle;
            let current_process = GetCurrentProcess();
            let src_handle = windows::Win32::Foundation::HANDLE(stdin_file.as_raw_handle());
            let mut dup_handle = windows::Win32::Foundation::HANDLE::default();
            DuplicateHandle(
                current_process,
                src_handle,
                current_process,
                &mut dup_handle,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
            .map_err(|e| {
                SessionError::HelperCommunication(format!(
                    "DuplicateHandle for cancel_writer failed: {e}"
                ))
            })?;
            std::fs::File::from_raw_handle(dup_handle.0 as std::os::windows::io::RawHandle)
        };

        // Convert stdout OwnedHandle → File
        let stdout_file: std::fs::File = spawned.stdout_read.into();

        let stdin = std::io::BufWriter::new(stdin_file);
        let async_reader = WindowsAsyncHelperReader::new(stdout_file);

        Ok((
            Self {
                process_handle: HelperProcessHandle(spawned.process_handle),
                stdin,
                async_reader,
                auth_token,
            },
            cancel_writer,
        ))
    }

    /// The shared auth token. Callers that write directly to the helper's
    /// stdin (like the cancel_writer path) must include this in every request.
    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// Send a JSON command to the helper, injecting the shared auth token.
    pub fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError> {
        use std::io::Write;
        let payload = augment_with_token(cmd, &self.auth_token)?;
        serde_json::to_writer(&mut self.stdin, &payload).map_err(|e| {
            SessionError::HelperCommunication(format!("Failed to write to helper stdin: {e}"))
        })?;
        self.stdin.write_all(b"\n").map_err(|e| {
            SessionError::HelperCommunication(format!("Failed to write newline to helper: {e}"))
        })?;
        self.stdin.flush().map_err(|e| {
            SessionError::HelperCommunication(format!("Failed to flush helper stdin: {e}"))
        })?;
        Ok(())
    }

    /// Send a tokenized shutdown command and wait for the process to exit.
    pub fn shutdown(&mut self) {
        let _ = self.send_command(&serde_json::json!({"shutdown": true}));
        unsafe {
            let _ =
                windows::Win32::System::Threading::WaitForSingleObject(self.process_handle.0, 5000);
            let _ = windows::Win32::Foundation::CloseHandle(self.process_handle.0);
            self.process_handle.0 = windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        }
    }
}

#[cfg(windows)]
impl Drop for CrossUserHelperWin {
    fn drop(&mut self) {
        // Safety net: terminate the process if shutdown() wasn't called.
        if !self.process_handle.0.is_invalid() {
            log::warn!(target: "openjd.sessions", "CrossUserHelperWin dropped without shutdown(), terminating child process");
            unsafe {
                let _ =
                    windows::Win32::System::Threading::TerminateProcess(self.process_handle.0, 1);
                let _ = windows::Win32::Foundation::CloseHandle(self.process_handle.0);
            }
        }
    }
}

/// Trait for helpers that provide both async reading and sync command sending.
pub(crate) trait AsyncHelper: Send {
    fn async_reader(&mut self) -> &mut dyn AsyncHelperReader;
    fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError>;
}

#[cfg(unix)]
impl AsyncHelper for CrossUserHelper {
    fn async_reader(&mut self) -> &mut dyn AsyncHelperReader {
        &mut self.async_reader
    }
    fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError> {
        CrossUserHelper::send_command(self, cmd)
    }
}

#[cfg(windows)]
impl AsyncHelper for CrossUserHelperWin {
    fn async_reader(&mut self) -> &mut dyn AsyncHelperReader {
        &mut self.async_reader
    }
    fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError> {
        CrossUserHelperWin::send_command(self, cmd)
    }
}

/// Execute a subprocess via a CrossUserHelper, returning the result.
///
/// This is async — the helper stdout is read via `AsyncHelperReader`, allowing
/// `drive_action`'s select loop to process `ActionMessage`s (progress, status,
/// env vars) concurrently while the helper runs.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_via_helper(
    helper: &mut dyn AsyncHelper,
    config: &crate::subprocess::SubprocessConfig,
    filter: &mut crate::action_filter::ActionFilter,
    session_id: &str,
    message_tx: tokio::sync::mpsc::UnboundedSender<ActionMessage>,
    run_gate: Option<&HelperRunGate>,
    cancel_token: &tokio_util::sync::CancellationToken,
) -> Result<crate::subprocess::SubprocessResult, SessionError> {
    // Windows note: executable resolution happens inside the helper
    // (helper/src/runner_win.rs::locate_executable), which runs as the
    // target user — it can resolve executables in directories only that
    // user can read, and its PATH fallback is the target user's own
    // environment (matching what the workload actually runs under).
    // Resolution failures come back over the protocol as an error response
    // and are mapped to SessionError::SubprocessStart below.
    let args = &config.args;
    // Attribute every record about this action to it when it runs
    // concurrently with another action (Template Schemas §9.7.1 rule 3);
    // `None` otherwise.
    let action_tag: Option<String> = filter.action_tag().map(str::to_string);
    let session_tag: Option<String> = filter.session_tag().map(str::to_string);
    let tag = crate::logging::LogTag {
        session: session_tag.as_deref(),
        action: action_tag.as_deref(),
    };

    // Build the env map (only set values; unsets are excluded).
    let env: serde_json::Map<String, serde_json::Value> = config
        .env_vars
        .iter()
        .filter_map(|(k, v)| {
            v.as_ref()
                .map(|val| (k.clone(), serde_json::Value::String(val.clone())))
        })
        .collect();

    let mut cmd = serde_json::json!({
        "command": args[0],
        "args": &args[1..],
        "env": env,
        "cwd": config.working_dir,
    });
    // With `end_at_exit` the helper applies the end-at-exit rules itself, since
    // only it sees the order of the command's exit and a cancel
    // (embedded-cross-user-helper.md "Ending at the command's exit"). Without
    // it the Run line has no `endAtExit` field.
    if config.end_at_exit {
        cmd["endAtExit"] = serde_json::Value::Bool(true);
    }

    // Write Run through the action's gate, so a `cancel_action` /
    // `SessionCancelHandle` cancel that arrived before it is written to the
    // helper right after it. See [`HelperRunGate`]. Every cancel command
    // this function writes (the held one here, and the timeout and
    // bare-token ones below) goes through `send_command`, the helper's own
    // stdin, so none depends on a dup of the cancel pipe.
    // `pending_cancel_sent` records that the held one was written.
    let mut pending_cancel_sent = false;
    match run_gate {
        Some(gate) => gate.start_run(
            helper,
            |helper| helper.send_command(&cmd),
            |helper, time_limit| {
                // Run is already written, so a failure here doesn't fail the
                // action: the run loop goes on reading the helper's
                // responses, and a broken pipe surfaces there.
                if send_cancel_command(helper, &config.cancel_method, time_limit, session_id, tag) {
                    pending_cancel_sent = true;
                }
                Ok(())
            },
        )?,
        None => helper.send_command(&cmd)?,
    }

    // Log the actual command (not the helper protocol)
    crate::session_tagged_log!(
        info,
        session_id,
        tag,
        LogContent::FILE_PATH | LogContent::PROCESS_CONTROL,
        "Running command {}",
        crate::subprocess::format_command_for_log(args)
    );

    // Timeout as async future instead of OS thread
    let timeout_fut =
        crate::subprocess::action_timeout(config.timeout, config.timeout_disarm.clone());
    tokio::pin!(timeout_fut);
    let mut timed_out = false;
    // Latches so each one-shot cancel source fires once. `CancellationToken`'s
    // `cancelled()` future stays ready forever after the token is canceled, so
    // without `token_seen` its `select!` branch would spin.
    let mut token_seen = false;
    // Whether a cancel command has already reached the helper over the pipe:
    // from the timeout branch, the external-token branch, the pending cancel
    // written after Run above, or `cancel_action` / `SessionCancelHandle`
    // (which write it directly once Run is written). Prevents a second,
    // possibly conflicting, cancel command, except that with end-at-exit the
    // helper's report of the exit decides (the timeout branch's guard and the
    // follow-up `TERMINATE` below).
    let mut cancel_delivered = pending_cancel_sent;

    let mut responses = HelperResponses {
        command: &args[0],
        config,
        filter,
        session_id,
        tag,
        message_tx: &message_tx,
        stdout_collected: String::new(),
        saw_fail: false,
        child_exited: None,
        timed_out: false,
    };
    // With end-at-exit, the timeout's state ([`TimeoutState`]): whether it has
    // come due, whether a cancel was requested before it did, and what has
    // been written for it.
    let mut timeout = TimeoutState::default();
    // The slot holds the helper's report of the exit only while this action
    // runs, as `run_subprocess`'s guard clears it when it returns.
    let _slot_clear = SlotClear(config.pid_slot.as_ref());

    // A cancel reaches a cross-user action over either the watch channel
    // (`cancel_action` / `SessionCancelHandle`) or the session-wide/per-action
    // `CancellationToken` (an external `SessionConfig.cancel_token.cancel()`).
    // Mirror the same-user loop and count either. `pending_cancel_sent` makes
    // a held cancel count on its own. The canceller sends the watch value
    // before its gate call, so this is a guard for a canceller that doesn't,
    // not a case the session's cancellers produce.
    let cancel_requested = || {
        pending_cancel_sent
            || config
                .cancel_request_rx
                .as_ref()
                .is_some_and(|rx| rx.has_changed().unwrap_or(false))
            || cancel_token.is_cancelled()
    };

    loop {
        // Invariant S's decision, made once per pass whichever branch read the
        // helper's report (a response, the token branch's queue check or the
        // timeout's own), so no read of the report can bypass it.
        if timeout.due
            && timeout
                .next_write(responses.child_exited, &config.cancel_method)
                .is_some()
        {
            if let Some(result) =
                write_timeout_stop(helper, &mut responses, &mut timeout, &cancel_requested)?
            {
                return Ok(result);
            }
            timed_out = responses.timed_out;
            cancel_delivered |= timeout.written.is_some();
        }
        // From the helper's report of the exit (`childExited`, end-at-exit
        // only), a cancel is not acted on (subprocess.md invariant X).
        let exited = responses.child_exited;
        tokio::select! {
            // Cancel and timeout come before the helper's responses, as in
            // the same-user loop. While the command writes output faster
            // than this loop handles it, a response is ready on every poll
            // (`timeout_fires_while_output_floods`), and a branch polled
            // after the responses would not run until the output stopped.
            biased;
            _ = cancel_token.cancelled(), if !token_seen && exited.is_none() => {
                token_seen = true;
                // `cancel_action` / `SessionCancelHandle` fire the watch
                // channel (and write the pipe command themselves) before
                // canceling the token, so a watch that has already changed
                // means the command is on its way — don't send a second,
                // possibly conflicting, one. A bare external
                // `SessionConfig.cancel_token.cancel()` fires only the token:
                // this is the branch that signals the helper for it.
                let watch_fired = config
                    .cancel_request_rx
                    .as_ref()
                    .is_some_and(|rx| rx.has_changed().unwrap_or(false));
                if !cancel_delivered && !watch_fired {
                    let stop = crate::subprocess::stop_requested_state(timed_out || timeout.counts(), cancel_requested());
                    if let Some(result) = responses.handle_queued(helper.async_reader(), stop)? {
                        return Ok(result);
                    }
                    // A queued report of the exit turns the cancel off.
                    if responses.child_exited.is_none() {
                        send_cancel_command(helper, &config.cancel_method, None, session_id, tag);
                    }
                }
                cancel_delivered = true;
            }
            // Without end-at-exit: after a cancel has been delivered the
            // timeout can't fire, as in the same-user loop (`if
            // !cancel_requested && !timed_out`), so a cancel whose grace
            // period outlasts the timeout stays Canceled and the helper's
            // escalation deadline isn't reset. With end-at-exit the timeout
            // always comes due, and `TimeoutState::next_write` decides what
            // it does, from the order the session fixed (invariant S).
            _ = &mut timeout_fut, if !timed_out && !timeout.due && (config.end_at_exit || !cancel_delivered) => {
                if config.end_at_exit {
                    // Decided at the top of the next pass.
                    timeout.due = true;
                    timeout.after_cancel = cancel_requested();
                    continue;
                }
                timed_out = true;
                cancel_delivered = true;
                let stop = crate::subprocess::stop_requested_state(timed_out || timeout.counts(), cancel_requested());
                // A queued `exited` came before the timeout, so the timeout
                // is counted only after the queue is handled.
                if let Some(result) = responses.handle_queued(helper.async_reader(), stop)? {
                    return Ok(result);
                }
                responses.timed_out = true;
                send_cancel_command(helper, &config.cancel_method, None, session_id, tag);
            }
            resp = helper.async_reader().next_response() => {
                let stop = crate::subprocess::stop_requested_state(timed_out || timeout.counts(), cancel_requested());
                if let Some(result) = responses.handle(resp, stop)? {
                    return Ok(result);
                }
            }
        }
    }
}

/// With end-at-exit, what the session has seen of the action's timeout
/// (subprocess.md "Ending at the process's exit", invariant S).
#[derive(Default)]
struct TimeoutState {
    /// The timeout has come due.
    due: bool,
    /// A cancel was requested (the watch, the token or a held cancel) when the
    /// timeout came due: the cancel came first, and decides unless the helper
    /// reports it got it after the command's exit.
    after_cancel: bool,
    /// What has been written to the helper for the timeout: `Some(true)` a
    /// `TERMINATE`, `Some(false)` a `NOTIFY_THEN_TERMINATE`.
    written: Option<bool>,
}

impl TimeoutState {
    /// Whether the timeout counts for the action's state: it came due with no
    /// cancel first, or a cancel has been written for it. Every place that
    /// handles the helper's responses gives this stop, so the state doesn't
    /// depend on which of them reads `exited` (invariant S).
    fn counts(&self) -> bool {
        (self.due && !self.after_cancel) || self.written.is_some()
    }

    /// The cancel to write for the timeout now, given the helper's report of the
    /// exit so far (`child_exited`: `Some(canceled)`), as the method to write:
    ///
    /// - no report yet: the action's own method, unless a cancel came first (then
    ///   wait for the report) or one has been written;
    /// - the helper acted on a cancel before the exit (`Some(true)`): nothing;
    ///   that cancel decides, or, when it was the timeout's own, already has;
    /// - the helper acted on no cancel before the exit (`Some(false)`): a
    ///   `TERMINATE`, the one cancel the helper acts on after the exit, unless one
    ///   has been written.
    fn next_write(
        &self,
        child_exited: Option<bool>,
        method: &crate::runner::CancelMethod,
    ) -> Option<crate::runner::CancelMethod> {
        if !self.due {
            return None;
        }
        match child_exited {
            None if self.after_cancel || self.written.is_some() => None,
            None => Some(method.clone()),
            Some(true) => None,
            Some(false) if self.written == Some(true) => None,
            Some(false) => Some(crate::runner::CancelMethod::Terminate),
        }
    }
}

/// With end-at-exit, the one place [`run_via_helper`] writes a cancel for the
/// timeout: it handles the responses already queued first, so it never writes
/// behind a queued `exited` (the helper would get it while idle), then writes
/// what [`TimeoutState::next_write`] gives for the report as it now stands.
/// Returns the action's result when the queue ended it. Once a cancel is
/// written for the timeout, or the report shows the timeout applies, the
/// action counts as timed out (`HelperResponses::timed_out`).
fn write_timeout_stop(
    helper: &mut dyn AsyncHelper,
    responses: &mut HelperResponses<'_>,
    timeout: &mut TimeoutState,
    cancel_requested: &dyn Fn() -> bool,
) -> Result<Option<crate::subprocess::SubprocessResult>, SessionError> {
    // The same stop every other read of the responses gives
    // (`TimeoutState::counts`): a closed stdout in the queue ends the action
    // with it, as without end-at-exit; a queued `exited` gets it after
    // `childExited(canceled:true)`, and its own state after `canceled:false`
    // unless a cancel has been written for the timeout (`handle`).
    let stop = crate::subprocess::stop_requested_state(
        responses.timed_out || timeout.counts(),
        cancel_requested(),
    );
    if let Some(result) = responses.handle_queued(helper.async_reader(), stop)? {
        return Ok(Some(result));
    }
    let Some(method) = timeout.next_write(responses.child_exited, &responses.config.cancel_method)
    else {
        return Ok(None);
    };
    responses.timed_out = true;
    timeout.written = Some(wire_notify_period_secs(&method, None) == 0);
    send_cancel_command(helper, &method, None, responses.session_id, responses.tag);
    Ok(None)
}

/// Clears a [`PidSlot`](crate::subprocess::PidSlot) when [`run_via_helper`]
/// returns or its future is dropped.
struct SlotClear<'a>(Option<&'a crate::subprocess::PidSlot>);

impl Drop for SlotClear<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            slot.clear();
        }
    }
}

/// The part of [`run_via_helper`] that handles the helper's responses.
struct HelperResponses<'a> {
    /// The command the helper runs, for a start error.
    command: &'a str,
    config: &'a crate::subprocess::SubprocessConfig,
    filter: &'a mut crate::action_filter::ActionFilter,
    session_id: &'a str,
    /// The action's log tags, carried by every record about it
    /// (specs/sessions/logging.md).
    tag: crate::logging::LogTag<'a>,
    message_tx: &'a tokio::sync::mpsc::UnboundedSender<ActionMessage>,
    stdout_collected: String,
    saw_fail: bool,
    /// With end-at-exit, `Some(canceled)` once the helper has reported the
    /// command's exit (`childExited`): whether it had acted on a cancel
    /// before the exit.
    child_exited: Option<bool>,
    /// Whether the action's timeout has come due and counts: it is set
    /// after the responses queued when it came due are handled.
    timed_out: bool,
}

impl HelperResponses<'_> {
    /// Handles one response, or `None` for the helper's closed stdout.
    /// Returns the action's result once the action has ended. `stop` is the
    /// state a timeout or cancel gives it, if one was asked for
    /// ([`crate::subprocess::stop_requested_state`]).
    fn handle(
        &mut self,
        resp: Option<Result<serde_json::Value, SessionError>>,
        stop: Option<ActionState>,
    ) -> Result<Option<crate::subprocess::SubprocessResult>, SessionError> {
        let session_id = self.session_id;
        let tag = self.tag;
        let resp = match resp {
            // The helper exited without reporting the command's exit.
            // After a timeout or a cancel, that is classified as an
            // `exited` response would be, since the stop was asked
            // for. Otherwise the helper failed. Whether the command
            // itself has exited differs by platform; see
            // specs/sessions/embedded-cross-user-helper.md § Helper
            // exit during an action.
            None => {
                let Some(state) = stop else {
                    return Err(SessionError::HelperCommunication(
                        "Helper process closed stdout unexpectedly".into(),
                    ));
                };
                crate::session_tagged_log!(
                    warn,
                    session_id,
                    tag,
                    LogContent::PROCESS_CONTROL,
                    "Cross-user helper exited during the {} without reporting the command's exit code",
                    if state == ActionState::Timeout {
                        "timeout"
                    } else {
                        "cancel"
                    }
                );
                return Ok(Some(crate::subprocess::SubprocessResult {
                    state,
                    exit_code: None,
                    stdout: std::mem::take(&mut self.stdout_collected),
                }));
            }
            Some(r) => r?,
        };

        if let Some(pid) = resp.get("pid").and_then(|v| v.as_i64()) {
            crate::session_tagged_log!(
                info,
                session_id,
                tag,
                LogContent::PROCESS_CONTROL,
                "Command started as pid: {}",
                pid
            );
            return Ok(None);
        }

        if let Some(line) = resp.get("out").and_then(|v| v.as_str()) {
            let line = crate::subprocess::truncate_line(line);
            let (display, pass_through) = crate::subprocess::process_line(
                line,
                self.filter,
                session_id,
                self.message_tx,
                &mut self.saw_fail,
            );
            if pass_through && self.filter.min_log_level() <= 20 {
                crate::session_tagged_log!(
                    info,
                    session_id,
                    tag,
                    LogContent::COMMAND_OUTPUT,
                    "{}",
                    display
                );
            }
            if self.config.debug_collect_stdout {
                self.stdout_collected.push_str(&display);
                self.stdout_collected.push('\n');
            }
            return Ok(None);
        }

        if resp.get("childExited").is_some() {
            // The helper reports the exit before it drains what is left of
            // the output, so a caller learns of it from the process, not
            // the drain's end (How Jobs Are Run lifecycle constraint 10). It
            // sends one, for a Run with `endAtExit`, with a bool `canceled`;
            // anything else is a protocol error.
            let canceled = resp.get("canceled").and_then(|v| v.as_bool());
            let (true, Some(true), None, Some(canceled)) = (
                self.config.end_at_exit,
                resp.get("childExited").and_then(|v| v.as_bool()),
                self.child_exited,
                canceled,
            ) else {
                return Err(SessionError::HelperCommunication(format!(
                    "Unexpected helper response: {resp}"
                )));
            };
            self.child_exited = Some(canceled);
            if let Some(slot) = &self.config.pid_slot {
                slot.mark_exited();
            }
            crate::session_tagged_log!(
                info,
                session_id,
                tag,
                LogContent::PROCESS_CONTROL,
                "Process exited; reading its remaining output"
            );
            return Ok(None);
        }

        if let Some(code) = resp.get("exited").and_then(|v| v.as_i64()) {
            let exit_code = code as i32;
            crate::session_tagged_log!(
                info,
                session_id,
                tag,
                LogContent::PROCESS_CONTROL,
                "Process exit code: {}",
                exit_code
            );

            let own_state = if self.saw_fail || exit_code != 0 {
                ActionState::Failed
            } else {
                ActionState::Success
            };
            let state = match self.child_exited {
                // End-at-exit: a cancel the helper acted on before the exit
                // decides; otherwise a timeout during the drain does (Template
                // Schemas §5); otherwise the exit's own state. A cancel the
                // helper got after the exit was not acted on.
                Some(true) => stop.unwrap_or(ActionState::Canceled),
                Some(false) if self.timed_out => ActionState::Timeout,
                Some(false) => own_state,
                None => stop.unwrap_or(own_state),
            };
            return Ok(Some(crate::subprocess::SubprocessResult {
                state,
                exit_code: Some(exit_code),
                stdout: std::mem::take(&mut self.stdout_collected),
            }));
        }

        if let Some(msg) = resp.get("error").and_then(|v| v.as_str()) {
            return Err(SessionError::SubprocessStart {
                command: self.command.to_string(),
                source: std::io::Error::other(msg.to_string()),
            });
        }

        Err(SessionError::HelperCommunication(format!(
            "Unexpected helper response: {}",
            resp
        )))
    }

    /// Handles the responses the reader has already queued: as many as are
    /// queued when it is called, plus one more, which is a response that
    /// arrived since or the helper's closed stdout. Returns the action's
    /// result if they end the action.
    ///
    /// [`run_via_helper`] calls this before it writes a timeout or bare
    /// token cancel. After a queued `exited` the helper runs no command, so
    /// a cancel written now would reach an idle helper, which drops it. After a closed stdout the helper has
    /// exited and can't take a cancel. It handles at most
    /// [`PRE_CANCEL_RESPONSE_LIMIT`] responses, so a cancel is delayed by at
    /// most that much output however long the queue has grown; an `exited`
    /// behind more than that is not seen, and the cancel is written.
    fn handle_queued(
        &mut self,
        reader: &mut dyn AsyncHelperReader,
        stop: Option<ActionState>,
    ) -> Result<Option<crate::subprocess::SubprocessResult>, SessionError> {
        // One more than the count, so a closed stdout behind the queued
        // responses is seen too. Nothing is queued after a close, so the
        // extra pass can also take only a response that arrived since.
        let max = reader
            .queued_responses()
            .saturating_add(1)
            .min(PRE_CANCEL_RESPONSE_LIMIT);
        for _ in 0..max {
            let resp = match reader.try_next_response() {
                QueuedResponse::Ready(resp) => Some(resp),
                QueuedResponse::Closed => None,
                QueuedResponse::Empty => break,
            };
            if let Some(result) = self.handle(resp, stop)? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }
}

/// Build one cancel command for the cross-user helper, as a single JSON
/// object without the trailing newline.
///
/// This is the only place the session side writes a helper cancel command.
/// [`run_via_helper`]'s timeout and bare-token branches and its write of a
/// cancel [`HelperRunGate`] held until Run (all through
/// [`send_cancel_command`]), and `Session::cancel_action` /
/// `SessionCancelHandle::cancel`
/// (through `session.rs`'s `send_helper_cancel_command`) all call it, so one
/// action gets one answer for the same `time_limit` whichever way the cancel
/// arrives.
///
/// The wire method is chosen as the same-user loop chooses its signal
/// (`subprocess.rs`):
///
/// - `Terminate` gives `TERMINATE`, whatever the `time_limit`.
/// - `NotifyThenTerminate { terminate_delay }` uses the grace
///   `time_limit.map_or(terminate_delay, |l| l.min(terminate_delay))`.
///   The wire carries whole seconds (`notifyPeriodInSeconds` is a `u64`),
///   so the grace is truncated to whole seconds, never rounded up past the
///   caller's bound. A grace under one second, including `Some(0)`, gives
///   `TERMINATE`; otherwise it gives `NOTIFY_THEN_TERMINATE` with that many
///   seconds. The same-user loop keeps the sub-second grace (it sends the
///   notify signal and kills after the exact `Duration`), which the wire
///   can't express.
///
/// `token: None` omits the `"token"` field. [`send_cancel_command`] passes
/// `None` because `send_command` adds the token; otherwise only the
/// test-only injection path in `session.rs` (a cancel writer with no
/// helper) has no token. The token alphabet excludes `"` and `\`, so it is
/// embedded without escaping.
/// The notify period, in whole seconds, of the cancel command
/// [`helper_cancel_line`] writes for `method` and `time_limit`; 0 means the
/// command is `TERMINATE`.
fn wire_notify_period_secs(
    method: &crate::runner::CancelMethod,
    time_limit: Option<std::time::Duration>,
) -> u64 {
    match method {
        crate::runner::CancelMethod::Terminate => 0,
        crate::runner::CancelMethod::NotifyThenTerminate { terminate_delay } => time_limit
            .map_or(*terminate_delay, |limit| limit.min(*terminate_delay))
            .as_secs(),
    }
}

pub(crate) fn helper_cancel_line(
    token: Option<&str>,
    method: &crate::runner::CancelMethod,
    time_limit: Option<std::time::Duration>,
) -> String {
    let notify_period_secs = wire_notify_period_secs(method, time_limit);
    let token_field = match token {
        Some(t) => format!(r#""token":"{t}","#),
        None => String::new(),
    };
    if notify_period_secs == 0 {
        format!(r#"{{{token_field}"cancel":"TERMINATE"}}"#)
    } else {
        format!(
            r#"{{{token_field}"cancel":"NOTIFY_THEN_TERMINATE","notifyPeriodInSeconds":{notify_period_secs}}}"#
        )
    }
}

/// Send one cancel command, built by [`helper_cancel_line`] from the
/// action's `cancel_method` and `time_limit`, through the helper's own
/// stdin (`send_command`, which adds the auth token). [`run_via_helper`]
/// uses it for the cancel [`HelperRunGate`] held until Run and for its
/// timeout and bare-token branches. Returns whether the command was
/// written.
///
/// A failed write is logged and doesn't fail the action: Run is already
/// written, so the run loop goes on reading the helper's responses, and a
/// helper that has gone away shows there as closed stdout, which
/// [`run_via_helper`] classifies from its timeout and cancel state (see
/// [`crate::subprocess::stop_requested_state`]).
///
/// A bare token cancel and a timeout carry no `time_limit` (the same-user
/// loop reads `None` from the watch channel too), so they get the action's
/// own method. The same-user loop kills at once on a timeout instead; that
/// difference is known and not changed here.
///
/// The warning is a record about the action, so it carries the action's
/// `tag`, as its other records do (specs/sessions/logging.md).
fn send_cancel_command(
    helper: &mut dyn AsyncHelper,
    cancel_method: &crate::runner::CancelMethod,
    time_limit: Option<std::time::Duration>,
    session_id: &str,
    tag: crate::logging::LogTag<'_>,
) -> bool {
    let line = helper_cancel_line(None, cancel_method, time_limit);
    let sent = serde_json::from_str::<serde_json::Value>(&line)
        .map_err(|e| SessionError::HelperCommunication(e.to_string()))
        .and_then(|cancel| helper.send_command(&cancel));
    match sent {
        Ok(()) => true,
        Err(e) => {
            crate::session_tagged_log!(
                warn,
                session_id,
                tag,
                LogContent::PROCESS_CONTROL,
                "Failed to send a cancel command to the cross-user helper: {e}"
            );
            false
        }
    }
}

/// Orders a session-side cancel against one action's Run command on the
/// cross-user helper.
///
/// The helper applies a cancel only while it runs a command. With none
/// running, the helper drops it (the Unix helper's main loop,
/// `Command::Cancel { .. } => {}`; the Windows runner drops a cancel tagged
/// with an earlier Run).
/// `Session::cancel_action` and `SessionCancelHandle::cancel` find an action
/// as soon as it is registered (`CancelFields::set_action`), which is before
/// [`run_via_helper`] writes its Run command. Without this gate, a cancel
/// written in that window would be dropped on Unix, while
/// [`run_via_helper`]'s token branch would see the watch channel had fired
/// and send nothing, so the action would run to completion.
///
/// Each action gets a new gate when it is registered. Both sides take its
/// lock:
///
/// - The session side calls [`deliver_cancel`](Self::deliver_cancel). Once
///   Run is written, it writes the cancel command at once. Before that, it
///   holds the cancel's `time_limit` in the gate and writes nothing. A later
///   cancel before Run replaces it, as the same-user loop reads only the
///   watch channel's latest value.
/// - [`run_via_helper`] calls [`start_run`](Self::start_run), which writes
///   Run and then the held cancel, if any, before releasing the lock.
///
/// So in pipe order every session-side cancel follows Run, and it is written
/// once: by the canceller or by [`run_via_helper`], never both. As on the
/// same-user path, which spawns the process and then applies the cancel, the
/// action starts and is then cancelled by its own method. The lock also
/// stops a cancel line being written in the middle of a Run line longer
/// than the pipe's atomic write size.
///
/// The gate is never closed after Run: a cancel that lands after the action
/// exits is written to a helper with no command running, as before.
pub(crate) struct HelperRunGate {
    state: std::sync::Mutex<RunGateState>,
    /// Test-only: called by [`start_run`](Self::start_run) before it takes
    /// the lock, so a test can cancel deterministically in the window
    /// between registration and Run.
    #[cfg(any(test, feature = "test-utils"))]
    before_run: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

enum RunGateState {
    /// Run is not written yet. `Some(time_limit)` is a cancel held for it.
    BeforeRun(Option<Option<std::time::Duration>>),
    /// Run is written; cancels go to the helper at once.
    RunWritten,
}

impl HelperRunGate {
    /// A gate for a newly registered action, before its Run command.
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(RunGateState::BeforeRun(None)),
            #[cfg(any(test, feature = "test-utils"))]
            before_run: None,
        }
    }

    /// Like [`new`](Self::new), with a hook that
    /// [`start_run`](Self::start_run) calls before it takes the lock.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn with_before_run_hook(
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            before_run: hook,
            ..Self::new()
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RunGateState> {
        // Plain data with no invariant a panic could break mid-update.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Session side: deliver a cancel with `time_limit`. `write` writes the
    /// cancel command; it runs under the lock, and only if Run is written.
    /// Otherwise the cancel is held for [`start_run`](Self::start_run).
    pub(crate) fn deliver_cancel(
        &self,
        time_limit: Option<std::time::Duration>,
        write: impl FnOnce(),
    ) {
        let mut state = self.lock();
        match &mut *state {
            RunGateState::BeforeRun(held) => *held = Some(time_limit),
            RunGateState::RunWritten => write(),
        }
    }

    /// [`run_via_helper`] side: write the Run command with `write_run`, then,
    /// if a cancel was held, write it with `write_cancel(time_limit)`, both
    /// under the lock and both given `ctx` (the helper). If `write_run`
    /// fails, the gate stays before Run and any held cancel is kept.
    pub(crate) fn start_run<C: ?Sized, E>(
        &self,
        ctx: &mut C,
        write_run: impl FnOnce(&mut C) -> Result<(), E>,
        write_cancel: impl FnOnce(&mut C, Option<std::time::Duration>) -> Result<(), E>,
    ) -> Result<(), E> {
        #[cfg(any(test, feature = "test-utils"))]
        if let Some(hook) = &self.before_run {
            hook();
        }
        let mut state = self.lock();
        write_run(ctx)?;
        let held = match std::mem::replace(&mut *state, RunGateState::RunWritten) {
            RunGateState::BeforeRun(held) => held,
            RunGateState::RunWritten => None,
        };
        match held {
            Some(time_limit) => write_cancel(ctx, time_limit),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod run_gate_tests {
    use super::HelperRunGate;
    use std::cell::RefCell;
    use std::time::Duration;

    /// Records the order of writes the gate makes.
    fn run(gate: &HelperRunGate, log: &RefCell<Vec<String>>) {
        gate.start_run::<(), ()>(
            &mut (),
            |_| {
                log.borrow_mut().push("run".into());
                Ok(())
            },
            |_, limit| {
                log.borrow_mut().push(format!("held cancel {limit:?}"));
                Ok(())
            },
        )
        .unwrap();
    }

    fn cancel(gate: &HelperRunGate, limit: Option<Duration>, log: &RefCell<Vec<String>>) {
        gate.deliver_cancel(limit, || log.borrow_mut().push(format!("cancel {limit:?}")));
    }

    #[test]
    fn cancel_before_run_is_written_once_right_after_run() {
        let log = RefCell::new(Vec::new());
        let gate = HelperRunGate::new();
        cancel(&gate, Some(Duration::from_secs(3)), &log);
        assert!(log.borrow().is_empty(), "nothing is written before Run");
        run(&gate, &log);
        assert_eq!(*log.borrow(), ["run", "held cancel Some(3s)"]);
    }

    #[test]
    fn latest_cancel_before_run_wins() {
        let log = RefCell::new(Vec::new());
        let gate = HelperRunGate::new();
        cancel(&gate, Some(Duration::from_secs(3)), &log);
        cancel(&gate, None, &log);
        run(&gate, &log);
        assert_eq!(*log.borrow(), ["run", "held cancel None"]);
    }

    #[test]
    fn cancel_after_run_is_written_by_the_canceller() {
        let log = RefCell::new(Vec::new());
        let gate = HelperRunGate::new();
        run(&gate, &log);
        cancel(&gate, Some(Duration::ZERO), &log);
        assert_eq!(*log.borrow(), ["run", "cancel Some(0ns)"]);
    }

    #[test]
    fn no_cancel_writes_only_run() {
        let log = RefCell::new(Vec::new());
        let gate = HelperRunGate::new();
        run(&gate, &log);
        assert_eq!(*log.borrow(), ["run"]);
    }

    #[test]
    fn failed_run_write_keeps_the_held_cancel() {
        let log = RefCell::new(Vec::new());
        let gate = HelperRunGate::new();
        cancel(&gate, None, &log);
        assert_eq!(
            gate.start_run(
                &mut (),
                |_| Err("broken pipe"),
                |_, _| panic!("no cancel without Run")
            ),
            Err("broken pipe")
        );
        run(&gate, &log);
        assert_eq!(*log.borrow(), ["run", "held cancel None"]);
    }

    /// The lock is held across the held-cancel write, so a cancel that
    /// arrives after Run is written after the held one, not before it
    /// (which would leave the older time limit last).
    #[test]
    fn a_cancel_during_the_held_write_waits_for_it() {
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};
        let gate = Arc::new(HelperRunGate::new());
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        gate.deliver_cancel(Some(Duration::from_secs(3)), || panic!("before Run"));
        // A channel with timeouts rather than a barrier, so a gate that never
        // writes the held cancel fails the test instead of hanging it.
        let (in_write_tx, in_write_rx) = mpsc::channel::<()>();
        let canceller = {
            let (gate, log) = (gate.clone(), log.clone());
            std::thread::spawn(move || {
                if in_write_rx.recv_timeout(Duration::from_secs(10)).is_ok() {
                    gate.deliver_cancel(None, || log.lock().unwrap().push("later cancel".into()));
                }
            })
        };
        gate.start_run::<(), ()>(
            &mut (),
            |_| Ok(()),
            |_, _| {
                in_write_tx.send(()).unwrap();
                // Give the canceller time to try; it must block on the lock.
                std::thread::sleep(Duration::from_millis(100));
                log.lock().unwrap().push("held cancel".into());
                Ok(())
            },
        )
        .unwrap();
        drop(in_write_tx);
        canceller.join().unwrap();
        assert_eq!(*log.lock().unwrap(), ["held cancel", "later cancel"]);
    }

    #[test]
    fn hook_runs_before_run_without_the_lock() {
        let gate = std::sync::Arc::new(std::sync::OnceLock::<HelperRunGate>::new());
        let in_hook = gate.clone();
        let hook: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
            let gate = in_hook.get().unwrap();
            // try_lock, so a start_run that held the lock here fails the
            // test instead of deadlocking it.
            assert!(
                gate.state.try_lock().is_ok(),
                "the hook must run without the gate's lock"
            );
            gate.deliver_cancel(None, || panic!("Run is not written yet"));
        });
        let _ = gate.set(HelperRunGate::with_before_run_hook(Some(hook)));
        let log = RefCell::new(Vec::new());
        run(gate.get().unwrap(), &log);
        assert_eq!(*log.borrow(), ["run", "held cancel None"]);
    }
}

#[cfg(all(test, unix))]
mod send_command_concurrency_tests {
    //! The run loop's cancel commands go through the real
    //! [`CrossUserHelper::send_command`] (a `BufWriter` over the helper's
    //! stdin) while `cancel_action` and handles write theirs over the
    //! session's raw dup of the same pipe. This checks the two never tear
    //! each other's lines, with `cat` standing in for the helper.
    use super::*;
    use crate::runner::CancelMethod;
    use std::os::unix::io::AsFd;
    use std::time::Duration;

    const TOKEN: &str = "AbCdEfGhIjKlMnOpQrStUv";

    /// A `CrossUserHelper` over `cat`, and a raw dup of its stdin, as
    /// `spawn` makes for the session.
    fn helper_over_cat() -> (CrossUserHelper, std::sync::Arc<std::fs::File>) {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let child_stdin = child.stdin.take().unwrap();
        let raw = std::fs::File::from(nix::unistd::dup(child_stdin.as_fd()).unwrap());
        let async_reader = UnixAsyncHelperReader::new(child.stdout.take().unwrap()).unwrap();
        let helper = CrossUserHelper {
            child,
            stdin: std::io::BufWriter::new(child_stdin),
            async_reader,
            auth_token: TOKEN.into(),
        };
        (helper, std::sync::Arc::new(raw))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn send_command_and_raw_cancel_lines_stay_whole() {
        const N: usize = 5000;
        let (mut helper, raw) = helper_over_cat();
        let handles: Vec<_> = (0..2u64)
            .map(|i| {
                let raw = raw.clone();
                std::thread::spawn(move || {
                    let method = CancelMethod::NotifyThenTerminate {
                        terminate_delay: Duration::from_secs(30 + i),
                    };
                    for _ in 0..N {
                        crate::session::send_helper_cancel_command(
                            &raw,
                            Some(TOKEN),
                            Some(Duration::from_secs(7)),
                            Some(&method),
                        );
                    }
                })
            })
            .collect();
        let run_loop = std::thread::spawn(move || {
            let method = CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(99),
            };
            for _ in 0..N {
                assert!(send_cancel_command(
                    &mut helper,
                    &method,
                    None,
                    "s",
                    Default::default()
                ));
            }
            helper
        });
        for h in handles {
            h.join().unwrap();
        }
        let mut helper = run_loop.join().unwrap();
        let mut lines = 0;
        while lines < 3 * N {
            let line = tokio::time::timeout(
                Duration::from_secs(30),
                helper.async_reader().next_response(),
            )
            .await
            .expect("cat must echo every line")
            .expect("cat must not close stdout early")
            .unwrap_or_else(|e| panic!("torn cancel line: {e}"));
            serde_json::from_value::<crate::helper_protocol::Command>(line.clone())
                .unwrap_or_else(|e| panic!("mixed cancel line {line}: {e}"));
            lines += 1;
        }
        // Dropping the helper kills `cat`.
    }
}

#[cfg(test)]
mod run_via_helper_gate_tests {
    //! [`run_via_helper`] with a fake helper whose commands go to a file,
    //! so the file shows the order the helper would read them in.
    use super::*;
    use crate::runner::CancelMethod;
    use std::io::Write;
    use std::time::Duration;

    const TOKEN: &str = "AbCdEfGhIjKlMnOpQrStUv";

    struct FakeReader {
        rx: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        mode: ReaderMode,
        /// `Some(code)`: once a cancel is sent, the next response is the
        /// command's exit with `code`.
        exit_after_cancel: Option<i64>,
        /// Once a cancel is sent, these responses come first, before
        /// `exit_after_cancel`.
        after_cancel: std::collections::VecDeque<serde_json::Value>,
        /// Set by [`FakeHelper::send_command`] when it sends a cancel.
        cancel_sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
        /// The last Run command [`FakeHelper::send_command`] sent.
        last_run: Option<serde_json::Value>,
    }

    /// How a [`FakeReader`] answers before a cancel is sent.
    enum ReaderMode {
        /// Responses come from `rx`.
        Channel,
        /// Until a cancel is sent, `next_response` never answers, so the
        /// loop sees what is queued in `rx` only through
        /// `try_next_response`; then responses come from `rx`.
        Hold,
        /// Every response is an `out` line that is ready at once, and
        /// [`FLOOD_QUEUED`] are always queued.
        Flood,
        /// The first `next_response` cancels the token and moves the paused
        /// clock on by the duration, so the token and the timeout are both
        /// ready on the next poll; then it never answers.
        CancelTokenAndAdvance(tokio_util::sync::CancellationToken, Duration),
    }

    /// How many `out` responses a [`ReaderMode::Flood`] reader has queued.
    const FLOOD_QUEUED: usize = 1000;

    impl FakeReader {
        fn cancel_sent(&self) -> bool {
            self.cancel_sent.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl AsyncHelperReader for FakeReader {
        fn next_response(&mut self) -> NextResponseFuture<'_> {
            Box::pin(async move {
                if self.cancel_sent() {
                    if let Some(resp) = self.after_cancel.pop_front() {
                        return Some(Ok(resp));
                    }
                    if let Some(code) = self.exit_after_cancel.take() {
                        return Some(Ok(serde_json::json!({"exited": code})));
                    }
                }
                match &self.mode {
                    ReaderMode::Channel => self.rx.recv().await.map(Ok),
                    ReaderMode::Hold if self.cancel_sent() => self.rx.recv().await.map(Ok),
                    ReaderMode::Hold => std::future::pending().await,
                    ReaderMode::Flood => {
                        // A ready response charges the task's cooperative
                        // budget, as a receive from the real readers'
                        // channel does.
                        tokio::task::consume_budget().await;
                        Some(Ok(serde_json::json!({"out": "y"})))
                    }
                    ReaderMode::CancelTokenAndAdvance(token, by) => {
                        let (token, by) = (token.clone(), *by);
                        self.mode = ReaderMode::Hold;
                        token.cancel();
                        tokio::time::advance(by).await;
                        std::future::pending().await
                    }
                }
            })
        }
        fn queued_responses(&self) -> usize {
            match self.mode {
                ReaderMode::Flood if !self.cancel_sent() => FLOOD_QUEUED,
                _ => self.rx.len(),
            }
        }
        fn try_next_response(&mut self) -> QueuedResponse {
            if matches!(self.mode, ReaderMode::Flood) && !self.cancel_sent() {
                return QueuedResponse::Ready(Ok(serde_json::json!({"out": "y"})));
            }
            match self.rx.try_recv() {
                Ok(resp) => QueuedResponse::Ready(Ok(resp)),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => QueuedResponse::Empty,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => QueuedResponse::Closed,
            }
        }
    }

    struct FakeHelper {
        reader: FakeReader,
        pipe: std::fs::File,
        /// Fail every command after the Run command.
        fail_after_run: bool,
    }

    impl AsyncHelper for FakeHelper {
        fn async_reader(&mut self) -> &mut dyn AsyncHelperReader {
            &mut self.reader
        }
        /// A Run command is logged as `RUN <command>`; anything else (a
        /// cancel) as its JSON with the token added, as the real
        /// `send_command` sends it.
        fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError> {
            if cmd.get("command").is_none() {
                self.reader
                    .cancel_sent
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if self.fail_after_run && cmd.get("command").is_none() {
                return Err(SessionError::HelperCommunication("broken pipe".into()));
            }
            match cmd.get("command").and_then(|c| c.as_str()) {
                Some(command) => {
                    self.reader.last_run = Some(cmd.clone());
                    let args: Vec<&str> = cmd
                        .get("args")
                        .and_then(|a| a.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                        .unwrap_or_default();
                    if args.is_empty() {
                        writeln!(self.pipe, "RUN {command}").unwrap()
                    } else {
                        writeln!(self.pipe, "RUN {command} {}", args.join(" | ")).unwrap()
                    }
                }
                None => writeln!(self.pipe, "{}", augment_with_token(cmd, TOKEN)?).unwrap(),
            }
            Ok(())
        }
    }

    struct Setup {
        _tmp: tempfile::TempDir,
        path: std::path::PathBuf,
        helper: FakeHelper,
        responses: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        config: crate::subprocess::SubprocessConfig,
        cancel_tx: tokio::sync::watch::Sender<Option<Duration>>,
    }

    fn setup(method: CancelMethod, timeout: Option<Duration>) -> Setup {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("pipe.log");
        let pipe = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        let (responses, rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        Setup {
            helper: FakeHelper {
                reader: FakeReader {
                    rx,
                    mode: ReaderMode::Channel,
                    exit_after_cancel: None,
                    after_cancel: Default::default(),
                    cancel_sent: Default::default(),
                    last_run: None,
                },
                pipe,
                fail_after_run: false,
            },
            config: crate::subprocess::SubprocessConfig {
                args: vec!["work".into()],
                env_vars: Default::default(),
                working_dir: None,
                timeout,
                user: None,
                cancel_method: method,
                cancel_request_rx: Some(cancel_rx),
                debug_collect_stdout: false,
                pid_slot: None,
                timeout_disarm: None,
                end_at_exit: false,
            },
            path,
            _tmp: tmp,
            responses,
            cancel_tx,
        }
    }

    async fn run(
        s: &mut Setup,
        gate: Option<&HelperRunGate>,
        token: &tokio_util::sync::CancellationToken,
    ) -> crate::subprocess::SubprocessResult {
        let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        run_via_helper(&mut s.helper, &s.config, &mut filter, "s", tx, gate, token)
            .await
            .unwrap()
    }

    /// The pipe's lines, with each cancel command parsed so key order
    /// doesn't matter.
    fn pipe(s: &Setup) -> Vec<Line> {
        std::fs::read_to_string(&s.path)
            .unwrap()
            .lines()
            .map(|l| match l.strip_prefix("RUN ") {
                Some(command) => Line::Run(command.to_string()),
                None => Line::Cancel(serde_json::from_str(l).unwrap()),
            })
            .collect()
    }

    #[derive(Debug, PartialEq)]
    enum Line {
        Run(String),
        Cancel(serde_json::Value),
    }

    fn cancel(method: &CancelMethod, limit: Option<Duration>) -> Line {
        Line::Cancel(serde_json::from_str(&helper_cancel_line(Some(TOKEN), method, limit)).unwrap())
    }

    fn run_line() -> Line {
        Line::Run("work".into())
    }

    /// Wait up to 10 s for `watch` to say the command exited; fails the test
    /// otherwise, rather than hang it.
    async fn wait_for_exit(watch: &mut tokio::sync::watch::Receiver<bool>) {
        tokio::time::timeout(Duration::from_secs(10), watch.wait_for(|exited| *exited))
            .await
            .expect("the exit was never on the slot")
            .unwrap();
    }

    /// The helper's report of the command's exit, before its drain.
    fn child_exited(canceled: bool) -> serde_json::Value {
        serde_json::json!({"childExited": true, "canceled": canceled})
    }

    /// The Run line carries `"endAtExit": true` with `end_at_exit`, and has
    /// no such field without it.
    #[tokio::test]
    async fn run_carries_end_at_exit_only_with_it() {
        for end_at_exit in [true, false] {
            let mut s = setup(CancelMethod::Terminate, None);
            s.config.end_at_exit = end_at_exit;
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            if end_at_exit {
                s.responses.send(child_exited(false)).unwrap();
            }
            s.responses.send(serde_json::json!({"exited": 0})).unwrap();
            let r = run(&mut s, None, &Default::default()).await;
            assert_eq!(r.state, ActionState::Success);
            let run_cmd = s.helper.reader.last_run.take().unwrap();
            assert_eq!(
                run_cmd.get("endAtExit"),
                end_at_exit.then_some(&serde_json::Value::Bool(true)),
                "{run_cmd}"
            );
        }
    }

    /// `childExited` records the exit on the action's `pid_slot` while the
    /// helper still drains: `exited_watch` is `true` and
    /// `recorded_process_exited` reads it before `exited` ends the action.
    /// Once the action has returned the slot is idle again, and the watch
    /// stays `true`.
    #[tokio::test]
    async fn child_exited_marks_the_slot_before_the_action_ends() {
        let mut s = setup(CancelMethod::Terminate, None);
        s.config.end_at_exit = true;
        let slot = crate::subprocess::PidSlot::default();
        s.config.pid_slot = Some(slot.clone());
        s.responses.send(serde_json::json!({"pid": 7})).unwrap();
        s.responses.send(child_exited(false)).unwrap();
        let responses = s.responses.clone();
        let mut watch = slot.exited_watch();
        let check = {
            let slot = slot.clone();
            async move {
                wait_for_exit(&mut watch).await;
                let seen = crate::subprocess::recorded_process_exited(&slot);
                responses.send(serde_json::json!({"exited": 4})).unwrap();
                seen
            }
        };
        let token = tokio_util::sync::CancellationToken::new();
        let (r, seen_before_the_end) = tokio::join!(run(&mut s, None, &token), check);
        assert!(seen_before_the_end);
        assert_eq!((r.state, r.exit_code), (ActionState::Failed, Some(4)));
        assert!(!crate::subprocess::recorded_process_exited(&slot));
        assert!(*slot.exited_watch().borrow());
    }

    /// With end-at-exit the state at `exited` follows the helper's report:
    /// a cancel it acted on before the exit makes the action Canceled; a
    /// cancel asked for that it had not acted on before the exit (it came
    /// after) leaves the exit's own state, Failed from a nonzero code or an
    /// `openjd_fail` line, otherwise Success.
    #[tokio::test]
    async fn the_state_at_the_exit_follows_the_helper_s_cancel_flag() {
        // (canceled in childExited, cancel asked for, fail line, code, state)
        for (acted, asked, fail_line, code, state) in [
            (false, false, false, 0, ActionState::Success),
            (false, false, false, 3, ActionState::Failed),
            (false, false, true, 0, ActionState::Failed),
            (false, true, false, 0, ActionState::Success),
            (false, true, false, 3, ActionState::Failed),
            (true, true, false, 143, ActionState::Canceled),
            (true, true, false, 0, ActionState::Canceled),
        ] {
            let mut s = setup(ntt(5), None);
            s.config.end_at_exit = true;
            if asked {
                s.cancel_tx.send(None).unwrap();
            }
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            if fail_line {
                s.responses
                    .send(serde_json::json!({"out": "openjd_fail: broken"}))
                    .unwrap();
            }
            s.responses.send(child_exited(acted)).unwrap();
            s.responses
                .send(serde_json::json!({"exited": code}))
                .unwrap();
            let r = run(&mut s, None, &Default::default()).await;
            assert_eq!(
                (r.state, r.exit_code),
                (state, Some(code)),
                "{acted} {asked} {fail_line} {code}"
            );
            // The watch fired, so `cancel_action` wrote any cancel; this
            // loop writes none.
            assert_eq!(pipe(&s), [run_line()]);
        }
    }

    /// A bare token cancel that comes once the helper has reported the exit
    /// is not written: whether the report was read before the token fired,
    /// or is queued behind it. With the `exited` queued too, the action
    /// returns the exit's own state with end-at-exit, and Canceled without
    /// it, as for any action.
    #[tokio::test]
    async fn a_token_cancel_after_the_reported_exit_writes_nothing() {
        // The report read first, then the token.
        {
            let mut s = setup(ntt(5), None);
            s.config.end_at_exit = true;
            let slot = crate::subprocess::PidSlot::default();
            s.config.pid_slot = Some(slot.clone());
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            s.responses.send(child_exited(false)).unwrap();
            let token = tokio_util::sync::CancellationToken::new();
            let responses = s.responses.clone();
            let mut watch = slot.exited_watch();
            let later = {
                let token = token.clone();
                async move {
                    wait_for_exit(&mut watch).await;
                    token.cancel();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    responses.send(serde_json::json!({"exited": 0})).unwrap();
                }
            };
            let (r, ()) = tokio::join!(run(&mut s, None, &token), later);
            assert_eq!(pipe(&s), [run_line()]);
            assert_eq!(r.state, ActionState::Success);
        }
        // The token first, the report queued; `exited` comes later.
        {
            let mut s = setup(ntt(5), None);
            s.config.end_at_exit = true;
            let token = tokio_util::sync::CancellationToken::new();
            token.cancel();
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            s.responses.send(child_exited(false)).unwrap();
            let responses = s.responses.clone();
            let later = async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                responses.send(serde_json::json!({"exited": 3})).unwrap();
            };
            let (r, ()) = tokio::join!(run(&mut s, None, &token), later);
            assert_eq!(pipe(&s), [run_line()]);
            assert_eq!((r.state, r.exit_code), (ActionState::Failed, Some(3)));
        }
        // The token first, the report and `exited` both queued.
        for end_at_exit in [true, false] {
            let mut s = setup(ntt(5), None);
            s.config.end_at_exit = end_at_exit;
            let token = tokio_util::sync::CancellationToken::new();
            token.cancel();
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            if end_at_exit {
                s.responses.send(child_exited(false)).unwrap();
            }
            s.responses.send(serde_json::json!({"exited": 3})).unwrap();
            let r = run(&mut s, None, &token).await;
            assert_eq!(pipe(&s), [run_line()], "{end_at_exit}");
            let state = if end_at_exit {
                ActionState::Failed
            } else {
                ActionState::Canceled
            };
            assert_eq!((r.state, r.exit_code), (state, Some(3)), "{end_at_exit}");
        }
    }

    /// A timeout that comes due once the helper has reported the exit is
    /// acted on (Template Schemas §5: the timeout continues to apply during
    /// the drain): it is written as `TERMINATE`, whatever the action's
    /// method, the only cancel the helper acts on after the exit, and the
    /// action is a Timeout with the exit's code.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_during_the_drain_writes_terminate_and_is_a_timeout() {
        for method in [ntt(5), CancelMethod::Terminate] {
            let mut s = setup(method, Some(Duration::from_secs(1)));
            s.config.end_at_exit = true;
            s.helper.reader.exit_after_cancel = Some(0);
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            s.responses.send(child_exited(false)).unwrap();
            let r = run(&mut s, None, &Default::default()).await;
            assert_eq!(
                pipe(&s),
                [run_line(), cancel(&CancelMethod::Terminate, None)]
            );
            assert_eq!((r.state, r.exit_code), (ActionState::Timeout, Some(0)));
        }
    }

    /// The timeout after a cancel that was asked for before the helper
    /// reported the exit depends on whether the helper acted on that cancel:
    /// when it did (`"canceled":true`), the cancel decides and the timeout
    /// stays off, so nothing is written and the action is Canceled; when it
    /// did not (it reached the helper after the exit), the timeout applies
    /// during the drain, as with no cancel at all: `TERMINATE` is written and
    /// the action is a Timeout.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_after_a_cancel_follows_whether_the_helper_acted_on_it() {
        for acted in [true, false] {
            let mut s = setup(ntt(5), Some(Duration::from_secs(1)));
            s.config.end_at_exit = true;
            // `cancel_action` fired the watch and wrote the cancel itself, then
            // canceled the token, so this loop writes nothing for it.
            s.cancel_tx.send(None).unwrap();
            let token = tokio_util::sync::CancellationToken::new();
            token.cancel();
            s.helper.reader.exit_after_cancel = Some(0);
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            s.responses.send(child_exited(acted)).unwrap();
            let responses = s.responses.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                let _ = responses.send(serde_json::json!({"exited": 143}));
            });
            let r = run(&mut s, None, &token).await;
            if acted {
                assert_eq!(pipe(&s), [run_line()]);
                assert_eq!((r.state, r.exit_code), (ActionState::Canceled, Some(143)));
            } else {
                assert_eq!(
                    pipe(&s),
                    [run_line(), cancel(&CancelMethod::Terminate, None)]
                );
                assert_eq!((r.state, r.exit_code), (ActionState::Timeout, Some(0)));
            }
        }
    }

    /// A timeout whose cancel is written before the helper reports the exit
    /// is a Timeout whether the helper acted on it before the exit or got it
    /// after (the latter is a timeout during the drain). The cancel is the
    /// action's own method; when the helper reports it had not acted on a
    /// cancel before the exit, a `NOTIFY_THEN_TERMINATE` is followed by a
    /// `TERMINATE`, which the helper acts on after the exit, so the drain ends
    /// within a second; a `TERMINATE` needs none.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_before_the_reported_exit_is_a_timeout_either_way() {
        for (method, acted, followed) in [
            (ntt(5), true, false),
            (ntt(5), false, true),
            (CancelMethod::Terminate, false, false),
            (CancelMethod::Terminate, true, false),
        ] {
            let mut s = setup(method.clone(), Some(Duration::from_secs(1)));
            s.config.end_at_exit = true;
            s.helper.reader.mode = ReaderMode::Hold;
            s.helper.reader.after_cancel = [child_exited(acted)].into();
            s.helper.reader.exit_after_cancel = Some(143);
            let r = run(&mut s, None, &Default::default()).await;
            let mut expected = vec![run_line(), cancel(&method, None)];
            if followed {
                expected.push(cancel(&CancelMethod::Terminate, None));
            }
            assert_eq!(pipe(&s), expected, "{method:?} {acted}");
            assert_eq!(
                (r.state, r.exit_code),
                (ActionState::Timeout, Some(143)),
                "{method:?} {acted}"
            );
        }
    }

    /// A cancel the helper acted on before the exit decides the action even
    /// when the session reads the helper's report before its loop sees that
    /// cancel's token (the canceller writes the watch, then the helper command,
    /// and cancels the token last): the timeout stays off, nothing is written,
    /// and the action is Canceled.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_the_helper_acted_on_turns_the_timeout_off_before_its_token() {
        let mut s = setup(ntt(5), Some(Duration::from_secs(1)));
        s.config.end_at_exit = true;
        s.cancel_tx.send(None).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        s.responses.send(serde_json::json!({"pid": 7})).unwrap();
        s.responses.send(child_exited(true)).unwrap();
        let responses = s.responses.clone();
        let later_token = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            later_token.cancel();
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = responses.send(serde_json::json!({"exited": 143}));
        });
        let r = run(&mut s, None, &token).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!((r.state, r.exit_code), (ActionState::Canceled, Some(143)));
    }

    /// The `TERMINATE` the session writes for a timeout after the helper
    /// reported the exit is written once, however much output follows: each
    /// further one would push the helper's drain bound a second later.
    #[tokio::test(start_paused = true)]
    async fn the_timeout_s_terminate_after_the_exit_is_written_once() {
        // The timeout's NOTIFY went out before the report (the follow-up).
        {
            let mut s = setup(ntt(5), Some(Duration::from_secs(1)));
            s.config.end_at_exit = true;
            s.helper.reader.mode = ReaderMode::Hold;
            s.helper.reader.after_cancel = [
                child_exited(false),
                serde_json::json!({"out": "a"}),
                serde_json::json!({"out": "b"}),
                serde_json::json!({"out": "c"}),
            ]
            .into();
            s.helper.reader.exit_after_cancel = Some(0);
            let r = run(&mut s, None, &Default::default()).await;
            assert_eq!(
                pipe(&s),
                [
                    run_line(),
                    cancel(&ntt(5), None),
                    cancel(&CancelMethod::Terminate, None)
                ]
            );
            assert_eq!(r.state, ActionState::Timeout);
        }
        // The report read first, the timeout during the drain.
        {
            let mut s = setup(ntt(5), Some(Duration::from_secs(1)));
            s.config.end_at_exit = true;
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            s.responses.send(child_exited(false)).unwrap();
            s.helper.reader.after_cancel = [
                serde_json::json!({"out": "a"}),
                serde_json::json!({"out": "b"}),
            ]
            .into();
            s.helper.reader.exit_after_cancel = Some(0);
            let r = run(&mut s, None, &Default::default()).await;
            assert_eq!(
                pipe(&s),
                [run_line(), cancel(&CancelMethod::Terminate, None)]
            );
            assert_eq!(r.state, ActionState::Timeout);
        }
    }

    /// Invariant S's path table (subprocess.md "Ending at the process's
    /// exit"): with end-at-exit, what the timeout writes and the action's
    /// state, for each order of a cancel request (the watch, set before the
    /// timeout comes due, or not), the helper's report (`canceled` false or
    /// true) and when the report reaches the session (read before the timeout,
    /// queued when it comes due, or sent after it). The cancel the canceller
    /// writes itself is not on this pipe.
    #[tokio::test(start_paused = true)]
    async fn invariant_s_path_table() {
        #[derive(Debug, Clone, Copy)]
        enum When {
            Read,
            Queued,
            After,
        }
        let t = CancelMethod::Terminate;
        // (cancel before the timeout, method, report, when, written after Run, state)
        let rows: Vec<(
            bool,
            CancelMethod,
            bool,
            When,
            Vec<CancelMethod>,
            ActionState,
        )> = vec![
            // Path 8: the timeout after the report: one TERMINATE.
            (
                false,
                ntt(5),
                false,
                When::Read,
                vec![t.clone()],
                ActionState::Timeout,
            ),
            (
                false,
                ntt(5),
                false,
                When::Queued,
                vec![t.clone()],
                ActionState::Timeout,
            ),
            // Path 1: no report yet: the method; a TERMINATE follows a notify
            // the helper got after the exit (path 7, behind the queue check).
            (
                false,
                ntt(5),
                false,
                When::After,
                vec![ntt(5), t.clone()],
                ActionState::Timeout,
            ),
            (
                false,
                t.clone(),
                false,
                When::After,
                vec![t.clone()],
                ActionState::Timeout,
            ),
            // Path 12: the timeout comes due with no cancel first, and the
            // report, queued with it, says the helper acted on a cancel before
            // the exit (one that registered just after the due moment, whose
            // write is not on this pipe): nothing is written, and the timeout
            // counts wherever `exited` is read.
            (
                false,
                ntt(5),
                true,
                When::Queued,
                vec![],
                ActionState::Timeout,
            ),
            // The helper acted on the timeout's own cancel before the exit.
            (
                false,
                ntt(5),
                true,
                When::After,
                vec![ntt(5)],
                ActionState::Timeout,
            ),
            // Paths 2 and 3: a cancel came first and the helper acted on it.
            (
                true,
                ntt(5),
                true,
                When::Read,
                vec![],
                ActionState::Canceled,
            ),
            (
                true,
                ntt(5),
                true,
                When::Queued,
                vec![],
                ActionState::Canceled,
            ),
            (
                true,
                ntt(5),
                true,
                When::After,
                vec![],
                ActionState::Canceled,
            ),
            // A cancel came first but reached the helper after the exit: the
            // timeout during the drain applies.
            (
                true,
                ntt(5),
                false,
                When::Read,
                vec![t.clone()],
                ActionState::Timeout,
            ),
            (
                true,
                ntt(5),
                false,
                When::Queued,
                vec![t.clone()],
                ActionState::Timeout,
            ),
            (
                true,
                ntt(5),
                false,
                When::After,
                vec![t.clone()],
                ActionState::Timeout,
            ),
        ];
        for (cancel_first, method, canceled, when, written, state) in rows {
            let label = format!("{cancel_first} {method:?} {canceled} {when:?}");
            let timeout = match when {
                When::Queued => Duration::ZERO,
                _ => Duration::from_secs(1),
            };
            let mut s = setup(method.clone(), Some(timeout));
            s.config.end_at_exit = true;
            if cancel_first {
                s.cancel_tx.send(None).unwrap();
            }
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            let responses = s.responses.clone();
            match when {
                When::Read | When::Queued => s.responses.send(child_exited(canceled)).unwrap(),
                When::After => {
                    let r = responses.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        let _ = r.send(child_exited(canceled));
                    });
                }
            }
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                let _ = responses.send(serde_json::json!({"exited": 143}));
            });
            let token = tokio_util::sync::CancellationToken::new();
            let r = run(&mut s, None, &token).await;
            let mut expected = vec![run_line()];
            expected.extend(written.iter().map(|m| cancel(m, None)));
            assert_eq!(pipe(&s), expected, "{label}");
            assert_eq!((r.state, r.exit_code), (state, Some(143)), "{label}");
        }
    }

    /// Invariant S's paths 4 and 5 with end-at-exit: after a bare token cancel
    /// (written by the token branch) or a cancel held before Run, the timeout
    /// writes nothing when the helper reports it acted on that cancel, and the
    /// action is Canceled; when the helper reports it got the cancel after the
    /// exit, the timeout during the drain writes a `TERMINATE`.
    #[tokio::test(start_paused = true)]
    async fn paths_4_and_5_with_end_at_exit() {
        for (held, canceled) in [(false, true), (false, false), (true, true), (true, false)] {
            let label = format!("held {held} canceled {canceled}");
            let mut s = setup(ntt(8), Some(Duration::from_secs(1)));
            s.config.end_at_exit = true;
            let gate = HelperRunGate::new();
            let token = tokio_util::sync::CancellationToken::new();
            if held {
                gate.deliver_cancel(None, || panic!("before Run"));
            } else {
                token.cancel();
            }
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            let responses = s.responses.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = responses.send(child_exited(canceled));
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = responses.send(serde_json::json!({"exited": 143}));
            });
            let r = run(&mut s, Some(&gate), &token).await;
            let mut expected = vec![run_line(), cancel(&ntt(8), None)];
            if !canceled {
                expected.push(cancel(&CancelMethod::Terminate, None));
            }
            assert_eq!(pipe(&s), expected, "{label}");
            let state = if canceled {
                ActionState::Canceled
            } else {
                ActionState::Timeout
            };
            assert_eq!(r.state, state, "{label}");
        }
    }

    /// Once the timeout has come due with no cancel first, it counts for the
    /// action's state wherever `exited` is handled: a `canceled:true` report
    /// (here of the timeout's own cancel) followed by `exited`, whether queued
    /// behind the report or sent later, gives Timeout, and nothing more is
    /// written.
    #[test]
    fn the_timeout_counts_once_due_with_no_cancel_first() {
        let mut t = TimeoutState::default();
        assert!(!t.counts());
        t.due = true;
        assert!(t.counts());
        t.after_cancel = true;
        assert!(!t.counts());
        t.written = Some(true);
        assert!(t.counts());
    }

    /// With end-at-exit, a timeout that comes due when the helper's stdout has
    /// closed is a Timeout, as without it, not a helper error; with or without
    /// a report of the exit queued before the close.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_behind_a_closed_stdout_is_a_timeout_with_end_at_exit() {
        for (end_at_exit, report) in [(false, false), (true, false), (true, true)] {
            let mut s = setup(ntt(5), Some(Duration::ZERO));
            s.config.end_at_exit = end_at_exit;
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            if report {
                s.responses.send(child_exited(false)).unwrap();
            }
            // Move the queue to a channel whose sender is gone: the helper's
            // stdout is closed.
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let old = std::mem::replace(&mut s.helper.reader.rx, rx);
            let mut old = old;
            while let Ok(v) = old.try_recv() {
                tx.send(v).unwrap();
            }
            drop(tx);
            let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
            let (mtx, _mrx) = tokio::sync::mpsc::unbounded_channel();
            let token = tokio_util::sync::CancellationToken::new();
            let r = run_via_helper(
                &mut s.helper,
                &s.config,
                &mut filter,
                "s",
                mtx,
                None,
                &token,
            )
            .await;
            let r = r.unwrap_or_else(|e| panic!("{end_at_exit} {report}: {e:?}"));
            assert_eq!(r.state, ActionState::Timeout, "{end_at_exit} {report}");
            assert_eq!(pipe(&s), [run_line()], "{end_at_exit} {report}");
        }
    }

    /// A bare token cancel after the timeout's cancel went out writes nothing
    /// more: a second `NOTIFY_THEN_TERMINATE` would reset the helper's
    /// escalation deadline.
    #[tokio::test(start_paused = true)]
    async fn a_token_cancel_after_the_timeout_s_cancel_writes_nothing() {
        let mut s = setup(ntt(5), Some(Duration::from_secs(1)));
        s.config.end_at_exit = true;
        s.responses.send(serde_json::json!({"pid": 7})).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let responses = s.responses.clone();
        let later = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            later.cancel();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let _ = responses.send(child_exited(true));
            let _ = responses.send(serde_json::json!({"exited": 143}));
        });
        let r = run(&mut s, None, &token).await;
        assert_eq!(pipe(&s), [run_line(), cancel(&ntt(5), None)]);
        assert_eq!(r.state, ActionState::Timeout);
    }

    /// The timeout's follow-up `TERMINATE` is never written behind a queued
    /// `exited`: the helper would get it while idle.
    #[tokio::test(start_paused = true)]
    async fn the_timeout_writes_nothing_behind_a_queued_exited() {
        let mut s = setup(ntt(5), Some(Duration::from_secs(1)));
        s.config.end_at_exit = true;
        s.helper.reader.mode = ReaderMode::Hold;
        s.helper.reader.after_cancel = [].into();
        s.responses.send(serde_json::json!({"pid": 7})).unwrap();
        // Once the timeout's notify is written, the report and the exit are
        // both queued before the loop reads either.
        let responses = s.responses.clone();
        let sent = s.helper.reader.cancel_sent.clone();
        tokio::spawn(async move {
            while !sent.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let _ = responses.send(child_exited(false));
            let _ = responses.send(serde_json::json!({"exited": 0}));
        });
        let r = run(&mut s, None, &Default::default()).await;
        assert_eq!(pipe(&s), [run_line(), cancel(&ntt(5), None)]);
        assert_eq!(r.state, ActionState::Timeout);
    }

    /// A `childExited` the session can't account for is a protocol error:
    /// one for a Run without `endAtExit`, a second one, and one whose
    /// `childExited` or `canceled` is missing or not a bool.
    #[tokio::test]
    async fn an_unexpected_child_exited_is_a_protocol_error() {
        let cases: Vec<(bool, Vec<serde_json::Value>)> = vec![
            (false, vec![child_exited(false)]),
            (true, vec![child_exited(false), child_exited(true)]),
            (true, vec![serde_json::json!({"childExited": true})]),
            (
                true,
                vec![serde_json::json!({"childExited": true, "canceled": "yes"})],
            ),
            (
                true,
                vec![serde_json::json!({"childExited": 1, "canceled": false})],
            ),
            (
                true,
                vec![serde_json::json!({"childExited": false, "canceled": false})],
            ),
        ];
        for (end_at_exit, sent) in cases {
            let mut s = setup(CancelMethod::Terminate, None);
            s.config.end_at_exit = end_at_exit;
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            for v in &sent {
                s.responses.send(v.clone()).unwrap();
            }
            s.responses.send(serde_json::json!({"exited": 0})).unwrap();
            let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let token = tokio_util::sync::CancellationToken::new();
            let r =
                run_via_helper(&mut s.helper, &s.config, &mut filter, "s", tx, None, &token).await;
            assert!(
                matches!(r, Err(SessionError::HelperCommunication(_))),
                "{end_at_exit} {sent:?}: {r:?}"
            );
        }
    }

    /// A timeout that comes due while the command's `exited` is already
    /// queued comes after the action completed: nothing is written, and the
    /// action keeps the exit's own state with end-at-exit (an `openjd_fail`
    /// line read before the exit makes it Failed even with code 0), as
    /// without it it is a Timeout.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_behind_a_queued_exit_is_not_acted_on() {
        for (end_at_exit, fail_line, code, state) in [
            (true, false, 0, ActionState::Success),
            (true, true, 0, ActionState::Failed),
            (true, false, 3, ActionState::Failed),
            (false, false, 0, ActionState::Timeout),
        ] {
            let mut s = setup(ntt(5), Some(Duration::from_secs(1)));
            s.config.end_at_exit = end_at_exit;
            s.helper.reader.mode = ReaderMode::Hold;
            s.responses.send(serde_json::json!({"pid": 7})).unwrap();
            if fail_line {
                s.responses
                    .send(serde_json::json!({"out": "openjd_fail: broken"}))
                    .unwrap();
            }
            if end_at_exit {
                s.responses.send(child_exited(false)).unwrap();
            }
            s.responses
                .send(serde_json::json!({"exited": code}))
                .unwrap();
            let r = run(&mut s, None, &Default::default()).await;
            assert_eq!(pipe(&s), [run_line()], "{end_at_exit} {fail_line} {code}");
            assert_eq!(
                (r.state, r.exit_code),
                (state, Some(code)),
                "{end_at_exit} {fail_line} {code}"
            );
        }
    }

    fn ntt(secs: u64) -> CancelMethod {
        CancelMethod::NotifyThenTerminate {
            terminate_delay: Duration::from_secs(secs),
        }
    }

    /// A cancel held before Run is written right after Run, once, from the
    /// runner's method and the cancel's time limit, and the exit counts as
    /// Canceled from the held cancel alone (here neither the watch nor the
    /// token fires).
    #[tokio::test]
    async fn held_cancel_follows_run_with_the_runner_method_and_time_limit() {
        let mut s = setup(ntt(8), None);
        let gate = HelperRunGate::new();
        gate.deliver_cancel(Some(Duration::from_secs(2)), || panic!("before Run"));
        s.responses.send(serde_json::json!({"pid": 7})).unwrap();
        s.responses
            .send(serde_json::json!({"exited": 143}))
            .unwrap();
        let r = run(&mut s, Some(&gate), &Default::default()).await;
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&ntt(8), Some(Duration::from_secs(2)))]
        );
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// The canceller's watch send and token cancel that follow a held
    /// cancel don't make the token branch send a second command.
    #[tokio::test]
    async fn held_cancel_then_token_sends_one_command() {
        let mut s = setup(CancelMethod::Terminate, None);
        let gate = HelperRunGate::new();
        let token = tokio_util::sync::CancellationToken::new();
        gate.deliver_cancel(None, || panic!("before Run"));
        s.cancel_tx.send(None).unwrap();
        token.cancel();
        let responses = s.responses.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            responses.send(serde_json::json!({"exited": 137})).unwrap();
        });
        let r = run(&mut s, Some(&gate), &token).await;
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&CancelMethod::Terminate, None)]
        );
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// After a held cancel is written, the action's timeout can't fire a
    /// second command or relabel the action Timeout, as after any other
    /// delivered cancel.
    #[tokio::test]
    async fn held_cancel_disarms_the_timeout() {
        let mut s = setup(ntt(8), Some(Duration::from_millis(10)));
        let gate = HelperRunGate::new();
        gate.deliver_cancel(None, || panic!("before Run"));
        let responses = s.responses.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            responses.send(serde_json::json!({"exited": 143})).unwrap();
        });
        let r = run(&mut s, Some(&gate), &Default::default()).await;
        assert_eq!(pipe(&s), [run_line(), cancel(&ntt(8), None)]);
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// A bare token cancel (the watch channel hasn't fired) sends one
    /// command, from the action's method, through the helper's own stdin,
    /// so it doesn't depend on a dup of the cancel pipe.
    #[tokio::test]
    async fn bare_token_cancel_goes_through_the_helper() {
        let mut s = setup(ntt(8), None);
        let gate = HelperRunGate::new();
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let responses = s.responses.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            responses.send(serde_json::json!({"exited": 143})).unwrap();
        });
        let r = run(&mut s, Some(&gate), &token).await;
        assert_eq!(pipe(&s), [run_line(), cancel(&ntt(8), None)]);
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// A timeout sends one command, from the action's method, through the
    /// helper's own stdin, and a token cancel after it sends none.
    #[tokio::test]
    async fn timeout_goes_through_the_helper() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(10)));
        let token = tokio_util::sync::CancellationToken::new();
        let responses = s.responses.clone();
        let late_token = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            late_token.cancel();
            tokio::time::sleep(Duration::from_millis(100)).await;
            responses.send(serde_json::json!({"exited": 137})).unwrap();
        });
        let r = run(&mut s, Some(&HelperRunGate::new()), &token).await;
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&CancelMethod::Terminate, None)]
        );
        assert_eq!(r.state, ActionState::Timeout);
    }

    /// The bound on how long a flood test waits for `run_via_helper`: much
    /// longer than its timeout or cancel delay, so reaching it means the
    /// timeout or cancel never fired.
    const FLOOD_TEST_LIMIT: Duration = Duration::from_secs(20);

    /// A timeout fires while the helper's responses never stop arriving:
    /// one cancel command, and the action is Timeout.
    ///
    /// With `end_at_exit` too: the helper has not reported the command's
    /// exit (`childExited`), so the timeout's cancel is the action's own
    /// method, written while the output still floods.
    #[tokio::test]
    async fn timeout_fires_while_output_floods() {
        for end_at_exit in [false, true] {
            let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(200)));
            s.config.end_at_exit = end_at_exit;
            s.helper.reader.mode = ReaderMode::Flood;
            s.helper.reader.exit_after_cancel = Some(137);
            let token = tokio_util::sync::CancellationToken::new();
            let r = tokio::time::timeout(
                FLOOD_TEST_LIMIT,
                run(&mut s, Some(&HelperRunGate::new()), &token),
            )
            .await
            .expect("the 200 ms timeout must fire while the output floods");
            assert_eq!(
                pipe(&s),
                [run_line(), cancel(&CancelMethod::Terminate, None)],
                "end_at_exit {end_at_exit}"
            );
            assert_eq!(r.state, ActionState::Timeout, "end_at_exit {end_at_exit}");
        }
    }

    /// A bare token cancel fires while the helper's responses never stop
    /// arriving: one cancel command, and the action is Canceled.
    #[tokio::test]
    async fn bare_token_cancel_fires_while_output_floods() {
        let mut s = setup(ntt(8), None);
        s.helper.reader.mode = ReaderMode::Flood;
        s.helper.reader.exit_after_cancel = Some(143);
        let token = tokio_util::sync::CancellationToken::new();
        let late_token = token.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            late_token.cancel();
        });
        let r = tokio::time::timeout(
            FLOOD_TEST_LIMIT,
            run(&mut s, Some(&HelperRunGate::new()), &token),
        )
        .await
        .expect("the token cancel must reach the helper while the output floods");
        canceller.join().unwrap();
        assert_eq!(pipe(&s), [run_line(), cancel(&ntt(8), None)]);
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// A timeout that fires when the command's exit is already queued
    /// writes no cancel, since no command is running for it to stop: the
    /// queued output is handled, and the action is Timeout with the
    /// command's exit code, as in the same-user loop.
    #[tokio::test]
    async fn timeout_with_a_queued_exit_writes_no_cancel() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(50)));
        s.helper.reader.mode = ReaderMode::Hold;
        s.config.debug_collect_stdout = true;
        s.responses
            .send(serde_json::json!({"out": "last"}))
            .unwrap();
        s.responses.send(serde_json::json!({"exited": 0})).unwrap();
        let r = run(&mut s, Some(&HelperRunGate::new()), &Default::default()).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(r.state, ActionState::Timeout);
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.stdout, "last\n");
    }

    /// A bare token cancel that fires when the command's exit is already
    /// queued writes no cancel, and the action is Canceled.
    #[tokio::test]
    async fn bare_token_cancel_with_a_queued_exit_writes_no_cancel() {
        let mut s = setup(ntt(8), None);
        s.helper.reader.mode = ReaderMode::Hold;
        s.responses.send(serde_json::json!({"exited": 1})).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let r = run(&mut s, Some(&HelperRunGate::new()), &token).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(r.state, ActionState::Canceled);
        assert_eq!(r.exit_code, Some(1));
    }

    /// A timeout that fires when the helper's stdout has closed behind its
    /// queued responses writes no cancel, and the action is Timeout with no
    /// exit code, as for a helper that exits during a timeout.
    #[tokio::test]
    async fn timeout_with_a_queued_close_writes_no_cancel() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(50)));
        s.helper.reader.mode = ReaderMode::Hold;
        s.responses.send(serde_json::json!({"pid": 7})).unwrap();
        drop(std::mem::replace(
            &mut s.responses,
            tokio::sync::mpsc::unbounded_channel().0,
        ));
        let r = run(&mut s, Some(&HelperRunGate::new()), &Default::default()).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(r.state, ActionState::Timeout);
        assert_eq!(r.exit_code, None);
    }

    /// The drain before a cancel stops at [`PRE_CANCEL_RESPONSE_LIMIT`]
    /// responses: an `exited` queued behind more output than that is not
    /// reached, and the cancel is written.
    #[tokio::test]
    async fn the_pre_cancel_drain_stops_at_its_limit() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(50)));
        s.helper.reader.mode = ReaderMode::Hold;
        for _ in 0..PRE_CANCEL_RESPONSE_LIMIT {
            s.responses.send(serde_json::json!({"out": "y"})).unwrap();
        }
        s.responses.send(serde_json::json!({"exited": 0})).unwrap();
        let r = run(&mut s, Some(&HelperRunGate::new()), &Default::default()).await;
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&CancelMethod::Terminate, None)]
        );
        assert_eq!(r.state, ActionState::Timeout);
        assert_eq!(r.exit_code, Some(0));
    }

    /// A timeout that fires with output queued but no exit writes its
    /// cancel after that output.
    #[tokio::test]
    async fn timeout_with_queued_output_and_no_exit_writes_a_cancel() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(50)));
        s.helper.reader.mode = ReaderMode::Hold;
        s.helper.reader.exit_after_cancel = Some(137);
        s.config.debug_collect_stdout = true;
        s.responses.send(serde_json::json!({"out": "a"})).unwrap();
        s.responses.send(serde_json::json!({"out": "b"})).unwrap();
        let r = run(&mut s, Some(&HelperRunGate::new()), &Default::default()).await;
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&CancelMethod::Terminate, None)]
        );
        assert_eq!(r.state, ActionState::Timeout);
        assert_eq!(r.exit_code, Some(137));
        assert_eq!(r.stdout, "a\nb\n");
    }

    /// When a bare token cancel and the timeout are ready on the same poll,
    /// the token cancel is handled first: its command is written and the
    /// action is Canceled.
    ///
    /// Run 100 times, because without `biased` the `select!` picks its first
    /// branch at random and the token still wins in some runs.
    #[tokio::test(start_paused = true)]
    async fn token_cancel_comes_before_a_timeout_due_at_the_same_poll() {
        for run_index in 0..100 {
            let mut s = setup(ntt(8), Some(Duration::from_millis(50)));
            let token = tokio_util::sync::CancellationToken::new();
            s.helper.reader.mode =
                ReaderMode::CancelTokenAndAdvance(token.clone(), Duration::from_millis(60));
            s.helper.reader.exit_after_cancel = Some(143);
            let r = run(&mut s, Some(&HelperRunGate::new()), &token).await;
            assert_eq!(
                pipe(&s),
                [run_line(), cancel(&ntt(8), None)],
                "run {run_index}"
            );
            assert_eq!(r.state, ActionState::Canceled, "run {run_index}");
        }
    }

    /// A timeout disarmed before it elapses (`timeout_disarm`, a Service
    /// Session's end decision) sends no command, and the action ends as
    /// the process does.
    #[tokio::test]
    async fn a_disarmed_timeout_sends_no_command() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(50)));
        let disarm = tokio_util::sync::CancellationToken::new();
        disarm.cancel();
        s.config.timeout_disarm = Some(disarm);
        let token = tokio_util::sync::CancellationToken::new();
        let responses = s.responses.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            responses.send(serde_json::json!({"exited": 0})).unwrap();
        });
        let r = run(&mut s, Some(&HelperRunGate::new()), &token).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(r.state, ActionState::Success);
    }

    /// A bare token cancel disarms the timeout: one command, and the action
    /// stays Canceled.
    #[tokio::test]
    async fn token_cancel_disarms_the_timeout() {
        let mut s = setup(ntt(8), Some(Duration::from_millis(100)));
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let responses = s.responses.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            responses.send(serde_json::json!({"exited": 143})).unwrap();
        });
        let r = run(&mut s, Some(&HelperRunGate::new()), &token).await;
        assert_eq!(pipe(&s), [run_line(), cancel(&ntt(8), None)]);
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// When the canceller has fired the watch channel it writes the command
    /// itself, so the token branch sends none.
    #[tokio::test]
    async fn token_after_the_watch_sends_nothing() {
        let mut s = setup(CancelMethod::Terminate, None);
        let token = tokio_util::sync::CancellationToken::new();
        s.cancel_tx.send(None).unwrap();
        token.cancel();
        let responses = s.responses.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            responses.send(serde_json::json!({"exited": 137})).unwrap();
        });
        let r = run(&mut s, Some(&HelperRunGate::new()), &token).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// A failed timeout or token cancel send doesn't fail the action: the
    /// run loop goes on reading the helper's responses to the end.
    #[tokio::test]
    async fn failed_cancel_send_does_not_fail_the_action() {
        for via_timeout in [false, true] {
            let mut s = setup(
                CancelMethod::Terminate,
                via_timeout.then_some(Duration::from_millis(10)),
            );
            s.helper.fail_after_run = true;
            let token = tokio_util::sync::CancellationToken::new();
            if !via_timeout {
                token.cancel();
            }
            let responses = s.responses.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                responses.send(serde_json::json!({"exited": 0})).unwrap();
            });
            let r = run(&mut s, Some(&HelperRunGate::new()), &token).await;
            assert_eq!(pipe(&s), [run_line()], "via_timeout={via_timeout}");
            assert_eq!(r.exit_code, Some(0), "via_timeout={via_timeout}");
            let expected = if via_timeout {
                ActionState::Timeout
            } else {
                ActionState::Canceled
            };
            assert_eq!(r.state, expected, "via_timeout={via_timeout}");
        }
    }

    /// Run is written before the held cancel, so a failed held-cancel send
    /// doesn't fail the action: the run loop goes on reading the helper's
    /// responses to the end, and the helper's own stdin is where a broken
    /// pipe would show.
    #[tokio::test]
    async fn failed_held_cancel_send_does_not_fail_the_action() {
        let mut s = setup(CancelMethod::Terminate, None);
        s.helper.fail_after_run = true;
        let gate = HelperRunGate::new();
        gate.deliver_cancel(None, || panic!("before Run"));
        s.responses.send(serde_json::json!({"pid": 7})).unwrap();
        s.responses.send(serde_json::json!({"exited": 0})).unwrap();
        let r = run(&mut s, Some(&gate), &Default::default()).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(r.exit_code, Some(0));
    }

    /// With no cancel, only Run is written and the gate passes cancels
    /// straight to the pipe from then on.
    #[tokio::test]
    async fn without_a_cancel_only_run_is_written() {
        let mut s = setup(CancelMethod::Terminate, None);
        let gate = HelperRunGate::new();
        s.responses.send(serde_json::json!({"exited": 0})).unwrap();
        let r = run(&mut s, Some(&gate), &Default::default()).await;
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(r.state, ActionState::Success);
        let mut written = false;
        gate.deliver_cancel(None, || written = true);
        assert!(written, "after Run the canceller writes the command itself");
    }

    /// Send `responses`, then close the fake helper's stdout after `delay`,
    /// as a helper process that exits without an `exited` response does.
    fn helper_exits_after(s: &mut Setup, responses: &[serde_json::Value], delay: Duration) {
        for resp in responses {
            s.responses.send(resp.clone()).unwrap();
        }
        // Swap in a sender of another channel, so the task below holds the
        // reader's last sender and dropping it closes the stream.
        let (other, _) = tokio::sync::mpsc::unbounded_channel();
        let last_sender = std::mem::replace(&mut s.responses, other);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            drop(last_sender);
        });
    }

    async fn try_run(
        s: &mut Setup,
        gate: Option<&HelperRunGate>,
        token: &tokio_util::sync::CancellationToken,
    ) -> Result<crate::subprocess::SubprocessResult, SessionError> {
        let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        run_via_helper(&mut s.helper, &s.config, &mut filter, "s", tx, gate, token).await
    }

    /// The warnings `testing_logger` captured on this thread since
    /// `testing_logger::setup()`. A `#[tokio::test]` runs `run_via_helper`
    /// on the test's own thread, so these are that test's warnings alone.
    fn captured_warnings() -> Vec<String> {
        let warnings = std::cell::RefCell::new(Vec::new());
        testing_logger::validate(|logs| {
            *warnings.borrow_mut() = logs
                .iter()
                .filter(|l| l.level == log::Level::Warn)
                .map(|l| l.body.clone())
                .collect();
        });
        warnings.into_inner()
    }

    /// A helper that exits after `cancel_action` / `SessionCancelHandle`
    /// fired the watch channel ends the action Canceled, with no exit code
    /// and the output read before it exited, and logs one warning.
    #[tokio::test]
    async fn helper_exit_after_a_cancel_request_is_canceled() {
        let mut s = setup(ntt(8), None);
        s.config.debug_collect_stdout = true;
        s.cancel_tx.send(Some(Duration::from_secs(2))).unwrap();
        helper_exits_after(
            &mut s,
            &[
                serde_json::json!({"pid": 7}),
                serde_json::json!({"out": "partial"}),
            ],
            Duration::from_millis(50),
        );
        testing_logger::setup();
        let r = try_run(&mut s, Some(&HelperRunGate::new()), &Default::default())
            .await
            .unwrap();
        assert_eq!(r.state, ActionState::Canceled);
        assert_eq!(r.exit_code, None);
        assert_eq!(r.stdout, "partial\n");
        assert_eq!(
            captured_warnings(),
            ["Cross-user helper exited during the cancel without reporting the command's exit code"]
        );
    }

    /// A helper that exits after a bare token cancel ends the action
    /// Canceled; the token branch has sent its one command.
    #[tokio::test]
    async fn helper_exit_after_a_bare_token_cancel_is_canceled() {
        let mut s = setup(ntt(8), None);
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        helper_exits_after(&mut s, &[], Duration::from_millis(100));
        let r = try_run(&mut s, Some(&HelperRunGate::new()), &token)
            .await
            .unwrap();
        assert_eq!(pipe(&s), [run_line(), cancel(&ntt(8), None)]);
        assert_eq!(r.state, ActionState::Canceled);
        assert_eq!(r.exit_code, None);
    }

    /// A helper that exits after a cancel held before Run ends the action
    /// Canceled from the held cancel alone.
    #[tokio::test]
    async fn helper_exit_after_a_held_cancel_is_canceled() {
        let mut s = setup(CancelMethod::Terminate, None);
        let gate = HelperRunGate::new();
        gate.deliver_cancel(None, || panic!("before Run"));
        helper_exits_after(&mut s, &[], Duration::from_millis(50));
        let r = try_run(&mut s, Some(&gate), &Default::default())
            .await
            .unwrap();
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&CancelMethod::Terminate, None)]
        );
        assert_eq!(r.state, ActionState::Canceled);
    }

    /// A helper that exits after the action's timeout fired ends the action
    /// Timeout, as an `exited` response would, and logs one warning.
    #[tokio::test]
    async fn helper_exit_after_a_timeout_is_timeout() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(10)));
        helper_exits_after(&mut s, &[], Duration::from_millis(100));
        testing_logger::setup();
        let r = try_run(&mut s, Some(&HelperRunGate::new()), &Default::default())
            .await
            .unwrap();
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&CancelMethod::Terminate, None)]
        );
        assert_eq!(r.state, ActionState::Timeout);
        assert_eq!(r.exit_code, None);
        assert_eq!(
            captured_warnings(),
            ["Cross-user helper exited during the timeout without reporting the command's exit code"]
        );
    }

    /// The warning for a helper that exits during a cancel is a record
    /// about the action, so it carries the action's tags as the action's
    /// other records do (specs/sessions/logging.md): a Service's concurrent
    /// `onHealthCheck` run through the helper reads
    /// `[Service svc] [onHealthCheck] Cross-user helper exited …`.
    #[tokio::test]
    async fn helper_exit_warning_carries_the_actions_log_tags() {
        let mut s = setup(ntt(8), None);
        s.cancel_tx.send(Some(Duration::from_secs(2))).unwrap();
        helper_exits_after(
            &mut s,
            &[serde_json::json!({"pid": 7})],
            Duration::from_millis(50),
        );
        testing_logger::setup();
        let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
        filter.set_session_tag(Some("Service svc".into()));
        filter.set_action_tag(Some("onHealthCheck".into()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = HelperRunGate::new();
        let r = run_via_helper(
            &mut s.helper,
            &s.config,
            &mut filter,
            "s",
            tx,
            Some(&gate),
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(r.state, ActionState::Canceled);
        assert_eq!(
            captured_warnings(),
            [
                "[Service svc] [onHealthCheck] Cross-user helper exited during the cancel without \
              reporting the command's exit code"
            ]
        );
    }

    /// The warning for a cancel command the helper could not be sent is a
    /// record about the action, so it carries the action's tags as the
    /// action's other records do (specs/sessions/logging.md), for each of
    /// the three cancels `run_via_helper` writes: the one held until Run,
    /// the bare token's, and the timeout's.
    #[tokio::test]
    async fn failed_cancel_send_warning_carries_the_actions_log_tags() {
        for source in ["held", "token", "timeout"] {
            let mut s = setup(
                CancelMethod::Terminate,
                (source == "timeout").then_some(Duration::from_millis(10)),
            );
            s.helper.fail_after_run = true;
            let gate = HelperRunGate::new();
            if source == "held" {
                gate.deliver_cancel(None, || panic!("before Run"));
            }
            let token = tokio_util::sync::CancellationToken::new();
            if source == "token" {
                token.cancel();
            }
            let responses = s.responses.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                responses.send(serde_json::json!({"exited": 0})).unwrap();
            });
            testing_logger::setup();
            let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
            filter.set_session_tag(Some("Service svc".into()));
            filter.set_action_tag(Some("onHealthCheck".into()));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let r = run_via_helper(
                &mut s.helper,
                &s.config,
                &mut filter,
                "s",
                tx,
                Some(&gate),
                &token,
            )
            .await
            .unwrap();
            assert_eq!(r.exit_code, Some(0), "{source}");
            assert_eq!(
                captured_warnings(),
                [
                    "[Service svc] [onHealthCheck] Failed to send a cancel command to the \
                     cross-user helper: Cross-user helper error: broken pipe"
                ],
                "{source}"
            );
        }
    }

    /// A helper that exits after both the timeout and a cancel ends the
    /// action Timeout: Timeout comes first, as for an `exited` response.
    #[tokio::test]
    async fn helper_exit_after_a_timeout_and_a_cancel_is_timeout() {
        let mut s = setup(CancelMethod::Terminate, Some(Duration::from_millis(10)));
        let cancel_tx = s.cancel_tx.clone();
        helper_exits_after(&mut s, &[], Duration::from_millis(150));
        tokio::spawn(async move {
            // After the timeout has fired, as a cancel during its grace.
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel_tx.send(None).unwrap();
        });
        testing_logger::setup();
        let r = try_run(&mut s, Some(&HelperRunGate::new()), &Default::default())
            .await
            .unwrap();
        assert_eq!(
            pipe(&s),
            [run_line(), cancel(&CancelMethod::Terminate, None)]
        );
        assert_eq!(r.state, ActionState::Timeout);
        assert_eq!(
            captured_warnings(),
            ["Cross-user helper exited during the timeout without reporting the command's exit code"]
        );
    }

    /// A cancel held before Run counts only once it is written: if that
    /// write fails and the helper then exits, with no other cancel source,
    /// closed stdout is a helper failure.
    #[tokio::test]
    async fn helper_exit_after_a_failed_held_cancel_write_is_a_helper_error() {
        let mut s = setup(CancelMethod::Terminate, None);
        s.helper.fail_after_run = true;
        let gate = HelperRunGate::new();
        gate.deliver_cancel(None, || panic!("before Run"));
        helper_exits_after(&mut s, &[], Duration::from_millis(50));
        let err = try_run(&mut s, Some(&gate), &Default::default())
            .await
            .unwrap_err();
        assert_eq!(pipe(&s), [run_line()]);
        assert_eq!(
            err.to_string(),
            "Cross-user helper error: Helper process closed stdout unexpectedly"
        );
    }

    /// A helper that exits with no cancel requested is a helper failure, and
    /// logs no warning of its own: the error goes to the caller.
    #[tokio::test]
    async fn helper_exit_without_a_cancel_is_a_helper_error() {
        let mut s = setup(CancelMethod::Terminate, None);
        helper_exits_after(
            &mut s,
            &[serde_json::json!({"pid": 7})],
            Duration::from_millis(10),
        );
        testing_logger::setup();
        let err = try_run(&mut s, Some(&HelperRunGate::new()), &Default::default())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Cross-user helper error: Helper process closed stdout unexpectedly"
        );
        assert_eq!(captured_warnings(), Vec::<String>::new());
    }
}

#[cfg(test)]
mod relay_helper_responses_tests {
    //! [`relay_helper_responses`], the reader thread's body on both
    //! platforms, over in-memory helper output.
    use super::*;

    /// What the reader sends for `output`, until the stream ends.
    fn relay(output: &[u8]) -> Vec<Result<serde_json::Value, String>> {
        let (tx, mut rx) = response_channel();
        relay_helper_responses(output, &tx);
        drop(tx);
        let mut sent = Vec::new();
        while let Ok(r) = rx.try_recv() {
            sent.push(r.map_err(|e| e.to_string()));
        }
        sent
    }

    #[test]
    fn whole_lines_are_parsed_responses() {
        assert_eq!(
            relay(b"{\"pid\":7}\n{\"exited\":0}\n"),
            [
                Ok(serde_json::json!({"pid": 7})),
                Ok(serde_json::json!({"exited": 0}))
            ]
        );
    }

    /// A helper that exits partway through a line ends the stream there, as
    /// EOF does, instead of sending a parse error.
    #[test]
    fn a_final_line_with_no_newline_ends_the_stream() {
        assert_eq!(
            relay(b"{\"pid\":7}\n{\"out\":\"par"),
            [Ok(serde_json::json!({"pid": 7}))]
        );
    }

    /// A torn line one byte under the limit, the longest a real helper's
    /// `out` response can be torn to (its `fit_out_payload` keeps the whole
    /// line, newline included, within the limit), also ends the stream
    /// rather than counting as an over-long line.
    #[test]
    fn a_torn_line_just_under_the_limit_ends_the_stream() {
        let mut output = b"{\"out\":\"".to_vec();
        output.resize(MAX_RESPONSE_LINE_LENGTH - 1, b'x');
        assert_eq!(relay(&output), []);
    }

    /// A whole response whose newline the helper didn't write before it
    /// exited is still sent.
    #[test]
    fn a_whole_final_response_with_no_newline_is_sent() {
        assert_eq!(
            relay(b"{\"pid\":7}\n{\"exited\":0}"),
            [
                Ok(serde_json::json!({"pid": 7})),
                Ok(serde_json::json!({"exited": 0}))
            ]
        );
    }

    #[test]
    fn a_malformed_whole_line_is_a_parse_error() {
        assert_eq!(
            relay(b"{\"out\":\"par\n{\"exited\":0}\n"),
            [
                Err("Cross-user helper error: parse error: EOF while parsing a string at line 1 column 11".to_string()),
                Ok(serde_json::json!({"exited": 0}))
            ]
        );
    }

    #[test]
    fn a_line_over_the_limit_is_an_error_and_is_skipped() {
        let mut output = vec![b'x'; MAX_RESPONSE_LINE_LENGTH + 10];
        output.extend_from_slice(b"\n{\"exited\":0}\n");
        assert_eq!(
            relay(&output),
            [
                Err(format!(
                    "Cross-user helper error: response line exceeds {MAX_RESPONSE_LINE_LENGTH} byte limit"
                )),
                Ok(serde_json::json!({"exited": 0}))
            ]
        );
    }
}

#[cfg(all(test, unix))]
mod torn_line_after_cancel_tests {
    //! [`run_via_helper`] over the real [`UnixAsyncHelperReader`], fed by a
    //! shell that stands in for a helper killed while writing a line.
    //!
    //! Unix only, because it needs `sh` and the Unix reader. The Windows
    //! reader's thread runs the same [`relay_helper_responses`], which
    //! `relay_helper_responses_tests` covers on every platform.
    use super::*;

    struct ShellHelper(UnixAsyncHelperReader);

    impl AsyncHelper for ShellHelper {
        fn async_reader(&mut self) -> &mut dyn AsyncHelperReader {
            &mut self.0
        }
        fn send_command(&mut self, _: &serde_json::Value) -> Result<(), SessionError> {
            Ok(())
        }
    }

    async fn run_over(script: &str, cancel: bool) -> Result<ActionState, String> {
        let mut child = std::process::Command::new("sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let reader = UnixAsyncHelperReader::new(child.stdout.take().unwrap()).unwrap();
        let mut helper = ShellHelper(reader);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        if cancel {
            cancel_tx.send(None).unwrap();
        }
        let config = crate::subprocess::SubprocessConfig {
            args: vec!["work".into()],
            env_vars: Default::default(),
            working_dir: None,
            timeout: None,
            user: None,
            cancel_method: crate::runner::CancelMethod::Terminate,
            cancel_request_rx: Some(cancel_rx),
            debug_collect_stdout: false,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: false,
        };
        let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let r = run_via_helper(
            &mut helper,
            &config,
            &mut filter,
            "s",
            tx,
            None,
            &Default::default(),
        )
        .await;
        child.wait().unwrap();
        r.map(|r| r.state).map_err(|e| e.to_string())
    }

    /// The real reader counts the responses its thread has queued, and
    /// hands them out without waiting, then reports the closed stdout.
    #[tokio::test]
    async fn queued_responses_are_counted_and_taken_without_waiting() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", r#"printf '{"pid":7}\n{"out":"a"}\n{"exited":0}\n'"#])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = UnixAsyncHelperReader::new(child.stdout.take().unwrap()).unwrap();
        child.wait().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while reader.queued_responses() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the reader thread queued {} of 3 responses",
                reader.queued_responses()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(reader.queued_responses(), 3);
        for expected in [
            serde_json::json!({"pid": 7}),
            serde_json::json!({"out": "a"}),
            serde_json::json!({"exited": 0}),
        ] {
            match reader.try_next_response() {
                QueuedResponse::Ready(Ok(resp)) => assert_eq!(resp, expected),
                QueuedResponse::Ready(Err(e)) => panic!("error response: {e}"),
                QueuedResponse::Empty => panic!("empty before {expected}"),
                QueuedResponse::Closed => panic!("closed before {expected}"),
            }
        }
        assert_eq!(reader.queued_responses(), 0);
        // The thread ends once it reads EOF, which closes the channel.
        loop {
            match reader.try_next_response() {
                QueuedResponse::Closed => break,
                QueuedResponse::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the channel never closed"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                QueuedResponse::Ready(r) => panic!("unexpected response: {:?}", r.ok()),
            }
        }
    }

    /// The real reader, with each response it hands out costing
    /// [`SlowReader::COST`] first, as a slow log callback makes each line
    /// cost: more than the reader thread takes to queue one.
    struct SlowReader(UnixAsyncHelperReader);

    impl SlowReader {
        const COST: std::time::Duration = std::time::Duration::from_micros(20);

        fn spend() {
            let start = std::time::Instant::now();
            while start.elapsed() < Self::COST {
                std::hint::spin_loop();
            }
        }
    }

    impl AsyncHelperReader for SlowReader {
        fn next_response(&mut self) -> NextResponseFuture<'_> {
            Box::pin(async {
                let resp = self.0.next_response().await;
                Self::spend();
                resp
            })
        }
        fn queued_responses(&self) -> usize {
            self.0.queued_responses()
        }
        fn try_next_response(&mut self) -> QueuedResponse {
            let resp = self.0.try_next_response();
            if matches!(resp, QueuedResponse::Ready(_)) {
                Self::spend();
            }
            resp
        }
    }

    /// Stands in for a helper whose command floods its output: a cancel
    /// kills the child, and records when it came and how many responses
    /// were queued then. The child `exec`s the flood, so killing it closes
    /// the pipe.
    struct FloodingShellHelper {
        reader: SlowReader,
        child: std::process::Child,
        start: std::time::Instant,
        cancel: Option<(std::time::Duration, usize)>,
    }

    impl AsyncHelper for FloodingShellHelper {
        fn async_reader(&mut self) -> &mut dyn AsyncHelperReader {
            &mut self.reader
        }
        fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError> {
            if cmd.get("command").is_none() && self.cancel.is_none() {
                self.cancel = Some((self.start.elapsed(), self.reader.queued_responses()));
                let _ = self.child.kill();
            }
            Ok(())
        }
    }

    /// Over the real reader, with each response costing more to handle
    /// than the reader thread takes to queue it, the queue grows during a
    /// flood, and the timeout's cancel is still written within 500 ms of
    /// the timeout: the drain before it handles at most
    /// [`PRE_CANCEL_RESPONSE_LIMIT`] responses.
    #[tokio::test]
    async fn real_reader_flood_writes_the_timeout_cancel_on_time() {
        let timeout = std::time::Duration::from_millis(500);
        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                r#"exec yes '{"out":"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"}'"#,
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let reader = UnixAsyncHelperReader::new(child.stdout.take().unwrap()).unwrap();
        let mut helper = FloodingShellHelper {
            reader: SlowReader(reader),
            child,
            start: std::time::Instant::now(),
            cancel: None,
        };
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        let config = crate::subprocess::SubprocessConfig {
            args: vec!["work".into()],
            env_vars: Default::default(),
            working_dir: None,
            timeout: Some(timeout),
            user: None,
            cancel_method: crate::runner::CancelMethod::Terminate,
            cancel_request_rx: Some(cancel_rx),
            debug_collect_stdout: false,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit: false,
        };
        let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            run_via_helper(
                &mut helper,
                &config,
                &mut filter,
                "s",
                tx,
                None,
                &Default::default(),
            ),
        )
        .await;
        let _ = helper.child.kill();
        let _ = helper.child.wait();
        let r = r.expect("the action must end once its cancel kills the flood");
        assert_eq!(r.map(|r| r.state).ok(), Some(ActionState::Timeout));
        let (cancel_at, _) = helper.cancel.expect("the timeout writes a cancel");
        assert!(
            cancel_at < timeout + std::time::Duration::from_millis(500),
            "the cancel came {cancel_at:?} after the start, for a {timeout:?} timeout"
        );
    }

    const TORN: &str = r#"printf '{"pid":7}\n'; sleep 0.2; printf '{"out":"par'"#;

    #[tokio::test]
    async fn a_torn_last_line_after_a_cancel_is_canceled() {
        assert_eq!(run_over(TORN, true).await, Ok(ActionState::Canceled));
    }

    #[tokio::test]
    async fn a_torn_last_line_without_a_cancel_is_a_helper_error() {
        assert_eq!(
            run_over(TORN, false).await,
            Err("Cross-user helper error: Helper process closed stdout unexpectedly".to_string())
        );
    }
}

#[cfg(all(test, windows))]
mod windows_reader_tests {
    //! [`WindowsAsyncHelperReader`] over a file standing in for the helper's
    //! stdout pipe: its thread reads to EOF, as at a closed pipe.
    use super::*;

    /// The Windows reader counts the responses its thread has queued, and
    /// hands them out without waiting, then reports the closed stdout.
    #[tokio::test]
    async fn queued_responses_are_counted_and_taken_without_waiting() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("stdout");
        std::fs::write(&path, b"{\"pid\":7}\n{\"out\":\"a\"}\n{\"exited\":0}\n").unwrap();
        let mut reader = WindowsAsyncHelperReader::new(std::fs::File::open(&path).unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while reader.queued_responses() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the reader thread queued {} of 3 responses",
                reader.queued_responses()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(reader.queued_responses(), 3);
        for expected in [
            serde_json::json!({"pid": 7}),
            serde_json::json!({"out": "a"}),
            serde_json::json!({"exited": 0}),
        ] {
            match reader.try_next_response() {
                QueuedResponse::Ready(Ok(resp)) => assert_eq!(resp, expected),
                QueuedResponse::Ready(Err(e)) => panic!("error response: {e}"),
                QueuedResponse::Empty => panic!("empty before {expected}"),
                QueuedResponse::Closed => panic!("closed before {expected}"),
            }
        }
        assert_eq!(reader.queued_responses(), 0);
        loop {
            match reader.try_next_response() {
                QueuedResponse::Closed => break,
                QueuedResponse::Empty => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the channel never closed"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                QueuedResponse::Ready(r) => panic!("unexpected response: {:?}", r.ok()),
            }
        }
    }
}

#[cfg(test)]
mod cancel_line_tests {
    use super::helper_cancel_line;
    use crate::helper_protocol::{CancelMethod as WireMethod, Command};
    use crate::runner::CancelMethod;
    use std::time::Duration;

    const TOKEN: &str = "AbCdEfGhIjKlMnOpQrStUv";

    /// What the helper must receive: `None` for TERMINATE, `Some(n)` for
    /// NOTIFY_THEN_TERMINATE with `n` seconds.
    type Wire = Option<u64>;

    fn ntt(d: Duration) -> CancelMethod {
        CancelMethod::NotifyThenTerminate { terminate_delay: d }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// The full matrix: each method (Terminate, and NotifyThenTerminate with
    /// 0 s, a sub-second, and n s), without a time limit and with one that
    /// is zero, sub-second, smaller, equal and larger.
    fn matrix() -> Vec<(CancelMethod, Option<Duration>, Wire)> {
        vec![
            // Terminate ignores the time limit.
            (CancelMethod::Terminate, None, None),
            (CancelMethod::Terminate, Some(secs(0)), None),
            (CancelMethod::Terminate, Some(ms(500)), None),
            (CancelMethod::Terminate, Some(secs(5)), None),
            (CancelMethod::Terminate, Some(secs(600)), None),
            // A zero grace has nothing to notify for.
            (ntt(secs(0)), None, None),
            (ntt(secs(0)), Some(secs(0)), None),
            (ntt(secs(0)), Some(secs(5)), None),
            // A sub-second grace truncates to zero whole seconds.
            (ntt(ms(999)), None, None),
            (ntt(ms(999)), Some(ms(500)), None),
            (ntt(ms(999)), Some(ms(999)), None),
            (ntt(ms(999)), Some(secs(5)), None),
            // n s, truncated: 10.9 s goes out as 10.
            (ntt(secs(10)), None, Some(10)),
            (ntt(ms(10_900)), None, Some(10)),
            (ntt(secs(10)), Some(secs(0)), None),
            (ntt(secs(10)), Some(ms(500)), None),
            (ntt(secs(10)), Some(ms(1500)), Some(1)),
            (ntt(secs(10)), Some(secs(3)), Some(3)),
            (ntt(secs(10)), Some(secs(10)), Some(10)),
            (ntt(secs(10)), Some(secs(60)), Some(10)),
        ]
    }

    #[test]
    fn helper_cancel_line_matrix_exact_json() {
        for (method, limit, wire) in matrix() {
            let line = helper_cancel_line(Some(TOKEN), &method, limit);
            let expected = match wire {
                None => format!(r#"{{"token":"{TOKEN}","cancel":"TERMINATE"}}"#),
                Some(n) => format!(
                    r#"{{"token":"{TOKEN}","cancel":"NOTIFY_THEN_TERMINATE","notifyPeriodInSeconds":{n}}}"#
                ),
            };
            assert_eq!(line, expected, "{method} with time_limit {limit:?}");
        }
    }

    #[test]
    fn helper_cancel_line_without_token_omits_the_field() {
        assert_eq!(
            helper_cancel_line(None, &CancelMethod::Terminate, None),
            r#"{"cancel":"TERMINATE"}"#
        );
        assert_eq!(
            helper_cancel_line(None, &ntt(secs(7)), None),
            r#"{"cancel":"NOTIFY_THEN_TERMINATE","notifyPeriodInSeconds":7}"#
        );
    }

    /// Every line the builder produces parses with the helper's own
    /// deserializer (`helper/src/protocol.rs`) into the expected
    /// `Command::Cancel`, carrying the token.
    #[test]
    fn helper_cancel_line_round_trips_through_helper_protocol() {
        for (method, limit, wire) in matrix() {
            let line = helper_cancel_line(Some(TOKEN), &method, limit);
            let cmd: Command = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("helper rejected {line}: {e}"));
            match (cmd, wire) {
                (
                    Command::Cancel {
                        token,
                        method: WireMethod::Terminate,
                    },
                    None,
                ) => assert_eq!(token, TOKEN),
                (
                    Command::Cancel {
                        token,
                        method:
                            WireMethod::NotifyThenTerminate {
                                notify_period_in_seconds,
                            },
                    },
                    Some(n),
                ) => {
                    assert_eq!(token, TOKEN);
                    assert_eq!(notify_period_in_seconds, n, "{line}");
                }
                (other, _) => panic!(
                    "{method} with time_limit {limit:?}: {line} parsed as {other:?}, \
                     expected {wire:?}"
                ),
            }
        }
        // Without a token the helper still parses it (as an empty token,
        // which its constant-time check then rejects).
        let cmd: Command =
            serde_json::from_str(&helper_cancel_line(None, &CancelMethod::Terminate, None))
                .unwrap();
        assert_eq!(cmd.token(), "");
    }
}

#[cfg(test)]
mod token_tests {
    use super::*;

    #[test]
    fn token_is_22_chars_from_url_safe_alphabet() {
        for _ in 0..100 {
            let t = generate_auth_token().unwrap();
            assert_eq!(
                t.len(),
                AUTH_TOKEN_LEN,
                "token should be {AUTH_TOKEN_LEN} chars",
            );
            assert!(t.is_ascii(), "token must be ASCII");
            for c in t.bytes() {
                assert!(
                    AUTH_TOKEN_ALPHABET.contains(&c),
                    "token contains non-alphabet byte: {c:#x}",
                );
            }
        }
    }

    #[test]
    fn generated_tokens_differ() {
        // This could technically collide, but the probability over two
        // 128-bit draws is astronomically small. If this ever flakes, the
        // CSPRNG is broken.
        let a = generate_auth_token().unwrap();
        let b = generate_auth_token().unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn augment_with_token_inserts_token() {
        let cmd = serde_json::json!({"command": "echo", "args": ["hi"]});
        let out = augment_with_token(&cmd, "T-O-K-E-N").unwrap();
        assert_eq!(out.get("token").and_then(|v| v.as_str()), Some("T-O-K-E-N"),);
        assert_eq!(out.get("command").and_then(|v| v.as_str()), Some("echo"));
    }

    #[test]
    fn augment_rejects_non_object() {
        let err = augment_with_token(&serde_json::json!("shutdown"), "tok").unwrap_err();
        assert!(err.to_string().contains("must be a JSON object"));
    }

    #[test]
    fn augment_overrides_caller_supplied_token() {
        // augment_with_token is the sole owner of the "token" field on
        // outgoing commands — a caller-supplied one must be overwritten
        // so callers can't accidentally (or intentionally) poison it.
        let cmd = serde_json::json!({"token": "bad", "command": "x"});
        let out = augment_with_token(&cmd, "good").unwrap();
        assert_eq!(
            out.get("token").and_then(|v| v.as_str()),
            Some("good"),
            "augment_with_token must not let the caller override the token",
        );
    }
}

#[cfg(all(test, unix))]
mod real_helper_end_at_exit_tests {
    //! [`run_via_helper`] over the real helper binary, run as the current
    //! user: with `end_at_exit`, the helper reports the exit before its drain
    //! and kills what the command left running at the drain's end; without
    //! it, a descendant is left running, as for any action.
    use super::*;
    use std::time::Duration;

    struct RealHelper {
        child: std::process::Child,
        stdin: std::process::ChildStdin,
        reader: UnixAsyncHelperReader,
    }

    const TOKEN: &str = "RealHelperGroupKillTok";

    impl RealHelper {
        fn spawn() -> Self {
            let mut child = std::process::Command::new(env!("OPENJD_HELPER_BINARY_PATH"))
                .args(["--auth-token", TOKEN])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn the helper");
            let stdin = child.stdin.take().unwrap();
            let reader = UnixAsyncHelperReader::new(child.stdout.take().unwrap()).unwrap();
            Self {
                child,
                stdin,
                reader,
            }
        }
    }

    impl Drop for RealHelper {
        fn drop(&mut self) {
            let _ = self.send_command(&serde_json::json!({"shutdown": true}));
            let _ = self.child.wait();
        }
    }

    impl AsyncHelper for RealHelper {
        fn async_reader(&mut self) -> &mut dyn AsyncHelperReader {
            &mut self.reader
        }
        fn send_command(&mut self, cmd: &serde_json::Value) -> Result<(), SessionError> {
            use std::io::Write;
            let line = augment_with_token(cmd, TOKEN)?;
            writeln!(self.stdin, "{line}")
                .and_then(|()| self.stdin.flush())
                .map_err(|e| SessionError::HelperCommunication(e.to_string()))
        }
    }

    /// Whether `pid` is gone within 2 s (a zombie counts as gone). When it is
    /// not, SIGKILLs it, but only if it is still the `sleep` the test started.
    fn gone_or_killed(pid: i32) -> bool {
        let running_sleep = || {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok();
            match (stat, cmdline) {
                (Some(stat), Some(cmdline)) => {
                    !stat.contains(") Z ") && cmdline.starts_with(b"sleep\0")
                }
                _ => false,
            }
        };
        for _ in 0..100 {
            if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
                return true;
            }
            if std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| stat.contains(") Z "))
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if running_sleep() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        false
    }

    /// Wait up to 10 s for `watch` to say the command exited; fails the test
    /// otherwise, rather than hang it.
    async fn wait_for_exit(watch: &mut tokio::sync::watch::Receiver<bool>) {
        tokio::time::timeout(Duration::from_secs(10), watch.wait_for(|exited| *exited))
            .await
            .expect("the exit was never on the slot")
            .unwrap();
    }

    /// A config that runs `/bin/sh -c script` in `dir`.
    fn sh_config(
        script: String,
        dir: &std::path::Path,
        cancel_method: crate::runner::CancelMethod,
        end_at_exit: bool,
    ) -> crate::subprocess::SubprocessConfig {
        crate::subprocess::SubprocessConfig {
            args: vec!["/bin/sh".into(), "-c".into(), script],
            env_vars: Default::default(),
            working_dir: Some(dir.to_path_buf()),
            timeout: Some(Duration::from_secs(60)),
            user: None,
            cancel_method,
            cancel_request_rx: None,
            debug_collect_stdout: true,
            pid_slot: None,
            timeout_disarm: None,
            end_at_exit,
        }
    }

    async fn run_real(
        helper: &mut RealHelper,
        config: &crate::subprocess::SubprocessConfig,
        token: &tokio_util::sync::CancellationToken,
    ) -> crate::subprocess::SubprocessResult {
        let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        run_via_helper(helper, config, &mut filter, "s", tx, None, token)
            .await
            .unwrap()
    }

    /// The process id a script wrote to `path`, waiting up to 10 s for it.
    async fn read_pid(path: &std::path::Path) -> i32 {
        for _ in 0..500 {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no pid in {}", path.display());
    }

    /// A second writer to the helper's stdin, as `cancel_action` is.
    fn cancel_writer(helper: &RealHelper) -> std::fs::File {
        use std::os::fd::AsFd;
        std::fs::File::from(helper.stdin.as_fd().try_clone_to_owned().unwrap())
    }

    fn write_cancel(writer: &mut std::fs::File, method: &crate::runner::CancelMethod) {
        use std::io::Write;
        writeln!(writer, "{}", helper_cancel_line(Some(TOKEN), method, None)).unwrap();
        writer.flush().unwrap();
    }

    /// With end-at-exit the exit is on the `pid_slot` as soon as the command
    /// exits, though a descendant holds its output, and the action returns
    /// soon after (the drain's idle end), with the descendant gone. Lifecycle
    /// constraint 10: the scheduler learns of the exit from the process.
    #[tokio::test]
    async fn the_exit_is_on_the_slot_while_a_descendant_holds_the_output() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let mut helper = RealHelper::spawn();
        let mut config = sh_config(
            format!("sleep 30 & echo $! > '{}'; exit 1", pid_file.display()),
            dir.path(),
            crate::runner::CancelMethod::Terminate,
            true,
        );
        let slot = crate::subprocess::PidSlot::default();
        config.pid_slot = Some(slot.clone());
        let mut watch = slot.exited_watch();
        let started = std::time::Instant::now();
        let seen = async {
            wait_for_exit(&mut watch).await;
            started.elapsed()
        };
        let no_token = tokio_util::sync::CancellationToken::new();
        let (r, seen_after) = tokio::join!(run_real(&mut helper, &config, &no_token), seen);
        let returned_after = started.elapsed();
        let pid = read_pid(&pid_file).await;
        assert!(gone_or_killed(pid), "descendant {pid} survived the exit");
        assert_eq!((r.state, r.exit_code), (ActionState::Failed, Some(1)));
        assert!(
            seen_after < Duration::from_millis(1500),
            "the exit was on the slot after {seen_after:?}"
        );
        assert!(
            returned_after < Duration::from_millis(2500),
            "the action returned after {returned_after:?}"
        );
    }

    /// A `NOTIFY_THEN_TERMINATE` cancel that reaches the helper after it has
    /// reported the exit, while a descendant keeps the drain going, is not
    /// acted on (the descendant's TERM trap never runs), and no descendant
    /// survives the drain's end. The action keeps the exit's own state.
    #[tokio::test]
    async fn a_notify_cancel_after_the_exit_is_not_acted_on_and_leaves_no_descendant() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let marker = dir.path().join("got-term");
        let mut helper = RealHelper::spawn();
        let mut config = sh_config(
            format!(
                "(trap 'echo x > \"{}\"' TERM; while :; do echo x; sleep 0.02; done) & echo $! > '{}'; exit 0",
                marker.display(),
                pid_file.display()
            ),
            dir.path(),
            crate::runner::CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(30),
            },
            true,
        );
        config.debug_collect_stdout = false;
        let slot = crate::subprocess::PidSlot::default();
        config.pid_slot = Some(slot.clone());
        let mut writer = cancel_writer(&helper);
        let mut watch = slot.exited_watch();
        let cancel_after_exit = async {
            wait_for_exit(&mut watch).await;
            write_cancel(
                &mut writer,
                &crate::runner::CancelMethod::NotifyThenTerminate {
                    terminate_delay: Duration::from_secs(30),
                },
            );
        };
        let started = std::time::Instant::now();
        let no_token = tokio_util::sync::CancellationToken::new();
        let (r, ()) = tokio::join!(run_real(&mut helper, &config, &no_token), cancel_after_exit);
        let pid = read_pid(&pid_file).await;
        assert!(gone_or_killed(pid), "descendant {pid} survived the drain");
        assert!(!marker.exists(), "the notify after the exit was acted on");
        assert_eq!((r.state, r.exit_code), (ActionState::Success, Some(0)));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
    }

    /// A `TERMINATE` cancel after the reported exit ends the drain within a
    /// second, even while a descendant outside the command's process group
    /// keeps writing to the output.
    #[tokio::test]
    async fn a_terminate_after_the_exit_ends_the_drain_within_a_second() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let mut helper = RealHelper::spawn();
        let mut config = sh_config(
            format!(
                "setsid sh -c 'echo $$ > \"{}\"; while :; do echo x; sleep 0.02; done' & sleep 0.5; exit 0",
                pid_file.display()
            ),
            dir.path(),
            crate::runner::CancelMethod::Terminate,
            true,
        );
        config.debug_collect_stdout = false;
        let slot = crate::subprocess::PidSlot::default();
        config.pid_slot = Some(slot.clone());
        let mut writer = cancel_writer(&helper);
        let mut watch = slot.exited_watch();
        let cancel_after_exit = async {
            wait_for_exit(&mut watch).await;
            let at = std::time::Instant::now();
            write_cancel(&mut writer, &crate::runner::CancelMethod::Terminate);
            at
        };
        let no_token = tokio_util::sync::CancellationToken::new();
        let (r, canceled_at) =
            tokio::join!(run_real(&mut helper, &config, &no_token), cancel_after_exit);
        let after_cancel = canceled_at.elapsed();
        // The descendant left the group, so only this test can end it.
        let pid = read_pid(&pid_file).await;
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
        assert_eq!((r.state, r.exit_code), (ActionState::Success, Some(0)));
        assert!(
            after_cancel < Duration::from_millis(1800),
            "the drain ended {after_cancel:?} after the terminate"
        );
    }

    /// A `NOTIFY_THEN_TERMINATE` cancel acted on before the exit keeps the
    /// method's grace for what is left: a descendant that ignores the
    /// notify is still running when the action returns, and is killed at the
    /// end of the notify period.
    #[tokio::test]
    async fn a_notify_cancel_before_the_exit_keeps_its_grace() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let mut helper = RealHelper::spawn();
        let config = sh_config(
            format!(
                "trap 'exit 0' TERM; (trap '' TERM; exec >/dev/null 2>&1; sleep 30) & echo $! > '{}'; while :; do sleep 0.05; done",
                pid_file.display()
            ),
            dir.path(),
            crate::runner::CancelMethod::NotifyThenTerminate {
                terminate_delay: Duration::from_secs(2),
            },
            true,
        );
        let token = tokio_util::sync::CancellationToken::new();
        let cancel = async {
            let pid = read_pid(&pid_file).await;
            token.cancel();
            pid
        };
        let (r, pid) = tokio::join!(run_real(&mut helper, &config, &token), cancel);
        let returned = std::time::Instant::now();
        assert_eq!(r.state, ActionState::Canceled);
        let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        // The escalation runs in the helper, so it stays up until then.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let gone = gone_or_killed(pid);
        assert!(alive, "the descendant lost its grace");
        assert!(gone, "the descendant outlived the notify period");
        assert!(returned.elapsed() >= Duration::from_millis(2500));
        drop(helper);
    }

    #[tokio::test]
    async fn a_descendant_of_an_end_at_exit_command_is_killed_after_its_exit() {
        for end_at_exit in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let pid_file = dir.path().join("pid");
            let mut helper = RealHelper::spawn();
            let config = crate::subprocess::SubprocessConfig {
                args: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!(
                        "echo before-close; exec >/dev/null 2>&1; sleep 30 & echo $! > '{}'; exit 4",
                        pid_file.display()
                    ),
                ],
                env_vars: Default::default(),
                working_dir: Some(dir.path().to_path_buf()),
                timeout: Some(Duration::from_secs(60)),
                user: None,
                cancel_method: crate::runner::CancelMethod::Terminate,
                cancel_request_rx: None,
                debug_collect_stdout: true,
                pid_slot: None,
                timeout_disarm: None,
                end_at_exit,
            };
            let mut filter = crate::action_filter::ActionFilter::new("s", true, false);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let r = run_via_helper(
                &mut helper,
                &config,
                &mut filter,
                "s",
                tx,
                None,
                &Default::default(),
            )
            .await
            .unwrap();
            let pid: i32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let gone = gone_or_killed(pid);
            assert_eq!(r.exit_code, Some(4));
            assert_eq!(r.state, ActionState::Failed);
            assert!(r.stdout.contains("before-close"), "{}", r.stdout);
            assert_eq!(
                gone, end_at_exit,
                "end_at_exit {end_at_exit}: descendant {pid}"
            );
        }
    }
}
