// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Integration tests for the helper binary protocol.
//! These run the helper as the current user (no cross-user setup needed).

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A token that matches the 22-character URL-safe alphabet used by the real
/// session. Content doesn't matter for most tests — only length and charset do.
const TEST_TOKEN: &str = "AbCdEfGhIjKlMnOpQrStUv";
/// A second valid-looking token that differs from TEST_TOKEN, for
/// "wrong-token" tests.
const WRONG_TOKEN: &str = "ZyXwVuTsRqPoNmLkJiHgFe";

fn helper_path() -> &'static std::path::Path {
    // Cargo builds the package's bin target before its integration tests and
    // passes its full path, including any `.exe` suffix. Don't derive it from
    // `current_exe()`: where Cargo puts test binaries isn't stable (Rust
    // 1.100 moved them out of `target/<profile>/deps/`).
    std::path::Path::new(env!("CARGO_BIN_EXE_openjd_helper"))
}

/// Spawn the helper with the given argv (beyond the binary path).
fn spawn_helper_with_args(extra_args: &[&str]) -> std::process::Child {
    Command::new(helper_path())
        .args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn helper")
}

/// Spawn the helper with a valid `--auth-token` argument.
fn spawn_helper_with_token(token: &str) -> std::process::Child {
    spawn_helper_with_args(&["--auth-token", token])
}

fn send_cmd(stdin: &mut impl Write, cmd: &str) {
    writeln!(stdin, "{}", cmd).unwrap();
    stdin.flush().unwrap();
}

fn read_line(reader: &mut BufReader<std::process::ChildStdout>) -> String {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    line
}

fn echo_cmd_json(token: &str) -> String {
    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .to_string();
    if cfg!(windows) {
        format!(
            r#"{{"token":"{}","command":"cmd","args":["/C","echo hello"],"cwd":"{}"}}"#,
            token,
            cwd.replace('\\', "\\\\"),
        )
    } else {
        format!(
            r#"{{"token":"{}","command":"echo","args":["hello"],"cwd":"{}"}}"#,
            token, cwd,
        )
    }
}

fn sleep_cmd_json(token: &str) -> String {
    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .to_string();
    if cfg!(windows) {
        format!(
            r#"{{"token":"{}","command":"powershell","args":["-Command","Start-Sleep 300"],"cwd":"{}"}}"#,
            token,
            cwd.replace('\\', "\\\\"),
        )
    } else {
        format!(
            r#"{{"token":"{}","command":"sleep","args":["300"],"cwd":"{}"}}"#,
            token, cwd
        )
    }
}

fn shutdown_json(token: &str) -> String {
    format!(r#"{{"token":"{}","shutdown":true}}"#, token)
}

#[test]
fn test_helper_echo_command() {
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_cmd(&mut stdin, &echo_cmd_json(TEST_TOKEN));

    // Read pid response
    let pid_line = read_line(&mut stdout);
    let pid_json: serde_json::Value = serde_json::from_str(&pid_line).unwrap();
    assert!(
        pid_json.get("pid").is_some(),
        "Expected pid response, got: {pid_line}"
    );

    // Read output line
    let out_line = read_line(&mut stdout);
    let out_json: serde_json::Value = serde_json::from_str(&out_line).unwrap();
    let output = out_json.get("out").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        output.contains("hello"),
        "Expected 'hello' in output, got: {output}"
    );

    // Read exit response
    let exit_line = read_line(&mut stdout);
    let exit_json: serde_json::Value = serde_json::from_str(&exit_line).unwrap();
    assert_eq!(exit_json.get("exited").and_then(|v| v.as_i64()), Some(0));

    // Shutdown
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
}

#[test]
fn test_helper_cancel_terminates_quickly() {
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_cmd(&mut stdin, &sleep_cmd_json(TEST_TOKEN));

    // Read pid response
    let pid_line = read_line(&mut stdout);
    let pid_json: serde_json::Value = serde_json::from_str(&pid_line).unwrap();
    assert!(
        pid_json.get("pid").is_some(),
        "Expected pid response, got: {pid_line}"
    );

    // Wait a moment for the process to start
    std::thread::sleep(Duration::from_millis(500));

    // Send terminate cancel
    let cancel_cmd = format!(r#"{{"token":"{}","cancel":"TERMINATE"}}"#, TEST_TOKEN);
    let start = Instant::now();
    send_cmd(&mut stdin, &cancel_cmd);

    // Read exit response — should come quickly
    let exit_line = read_line(&mut stdout);
    let elapsed = start.elapsed();
    let exit_json: serde_json::Value = serde_json::from_str(&exit_line).unwrap();
    assert!(
        exit_json.get("exited").is_some(),
        "Expected exited response, got: {exit_line}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "Cancel took {:?}, expected < 5s",
        elapsed
    );

    // Shutdown
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
}

#[test]
fn test_helper_nonexistent_command() {
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let cmd = format!(
        r#"{{"token":"{}","command":"nonexistentcommand12345","args":[],"cwd":"{}"}}"#,
        TEST_TOKEN,
        cwd.replace('\\', "\\\\")
    );
    send_cmd(&mut stdin, &cmd);

    // Should get an error response
    let resp_line = read_line(&mut stdout);
    let resp_json: serde_json::Value = serde_json::from_str(&resp_line).unwrap();
    assert!(
        resp_json.get("error").is_some(),
        "Expected error response for nonexistent command, got: {resp_line}"
    );

    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
}

// ── New token-focused tests ──

#[test]
fn test_helper_rejects_missing_auth_token_cli() {
    // Spawn with no --auth-token argument at all. Helper should exit non-zero
    // and produce no JSON on stdout (it prints a diagnostic on stderr before
    // exiting).
    let mut child = spawn_helper_with_args(&[]);
    // Close stdin so the helper can't block waiting for commands.
    drop(child.stdin.take());

    let status = child
        .wait_timeout_or_kill(Duration::from_secs(5))
        .expect("helper should exit quickly on missing --auth-token");
    assert!(
        !status.success(),
        "helper should exit non-zero on missing --auth-token"
    );

    // stdout should be empty (no JSON produced).
    let mut stdout_buf = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout_buf)
        .unwrap();
    assert!(
        stdout_buf.trim().is_empty(),
        "helper stdout should be empty on missing --auth-token, got: {stdout_buf:?}"
    );
}

#[test]
fn test_helper_rejects_malformed_auth_token() {
    // --auth-token argument present but with a value of the wrong length.
    // Helper should exit non-zero before reading stdin.
    let mut child = spawn_helper_with_args(&["--auth-token", "too-short"]);
    drop(child.stdin.take());

    let status = child
        .wait_timeout_or_kill(Duration::from_secs(5))
        .expect("helper should exit quickly on malformed --auth-token");
    assert!(
        !status.success(),
        "helper should exit non-zero on malformed --auth-token"
    );
}

#[test]
fn test_helper_rejects_missing_token_field() {
    // Valid CLI token, but the run command omits the "token" field.
    // Helper should emit {"error":"invalid token"} and stay alive.
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let bad_cmd = if cfg!(windows) {
        format!(
            r#"{{"command":"cmd","args":["/C","echo hello"],"cwd":"{}"}}"#,
            cwd.replace('\\', "\\\\"),
        )
    } else {
        format!(r#"{{"command":"echo","args":["hello"],"cwd":"{}"}}"#, cwd)
    };
    send_cmd(&mut stdin, &bad_cmd);

    let resp_line = read_line(&mut stdout);
    let resp_json: serde_json::Value = serde_json::from_str(&resp_line).unwrap();
    assert_eq!(
        resp_json.get("error").and_then(|v| v.as_str()),
        Some("invalid token"),
        "expected {{\"error\":\"invalid token\"}}, got: {resp_line}",
    );

    // Helper should still be alive and accept a correct-token request next.
    send_cmd(&mut stdin, &echo_cmd_json(TEST_TOKEN));
    let pid_line = read_line(&mut stdout);
    let pid_json: serde_json::Value = serde_json::from_str(&pid_line).unwrap();
    assert!(
        pid_json.get("pid").is_some(),
        "Expected pid response after recovery, got: {pid_line}"
    );
    // Drain echo output + exit
    let _out = read_line(&mut stdout);
    let exit_line = read_line(&mut stdout);
    let exit_json: serde_json::Value = serde_json::from_str(&exit_line).unwrap();
    assert_eq!(exit_json.get("exited").and_then(|v| v.as_i64()), Some(0));

    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
}

#[test]
fn test_helper_rejects_wrong_token() {
    // Valid CLI token, but the run command carries a different token.
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_cmd(&mut stdin, &echo_cmd_json(WRONG_TOKEN));

    let resp_line = read_line(&mut stdout);
    let resp_json: serde_json::Value = serde_json::from_str(&resp_line).unwrap();
    assert_eq!(
        resp_json.get("error").and_then(|v| v.as_str()),
        Some("invalid token"),
        "expected {{\"error\":\"invalid token\"}}, got: {resp_line}",
    );

    // Follow up with a correct-token request; helper must still be alive.
    send_cmd(&mut stdin, &echo_cmd_json(TEST_TOKEN));
    let pid_line = read_line(&mut stdout);
    assert!(serde_json::from_str::<serde_json::Value>(&pid_line)
        .unwrap()
        .get("pid")
        .is_some());
    let _out = read_line(&mut stdout);
    let exit_line = read_line(&mut stdout);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&exit_line)
            .unwrap()
            .get("exited")
            .and_then(|v| v.as_i64()),
        Some(0),
    );

    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
}

#[test]
fn test_helper_cancel_rejects_wrong_token() {
    // Start a long-running command, send a cancel with the wrong token
    // (which must NOT kill the child), then cancel with the right token
    // and verify the child exits.
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_cmd(&mut stdin, &sleep_cmd_json(TEST_TOKEN));

    let pid_line = read_line(&mut stdout);
    assert!(serde_json::from_str::<serde_json::Value>(&pid_line)
        .unwrap()
        .get("pid")
        .is_some());

    std::thread::sleep(Duration::from_millis(500));

    // Cancel with the WRONG token.
    send_cmd(
        &mut stdin,
        &format!(r#"{{"token":"{}","cancel":"TERMINATE"}}"#, WRONG_TOKEN),
    );

    // Expect {"error":"invalid token"} and the child is still running.
    let err_line = read_line(&mut stdout);
    let err_json: serde_json::Value = serde_json::from_str(&err_line).unwrap();
    assert_eq!(
        err_json.get("error").and_then(|v| v.as_str()),
        Some("invalid token"),
        "wrong-token cancel should produce invalid token error, got: {err_line}",
    );

    // Now cancel with the correct token.
    let start = Instant::now();
    send_cmd(
        &mut stdin,
        &format!(r#"{{"token":"{}","cancel":"TERMINATE"}}"#, TEST_TOKEN),
    );

    let exit_line = read_line(&mut stdout);
    let exit_json: serde_json::Value = serde_json::from_str(&exit_line).unwrap();
    assert!(
        exit_json.get("exited").is_some(),
        "Expected exited after correct-token cancel, got: {exit_line}",
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "Correct-token cancel took too long",
    );

    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
}

#[test]
fn test_helper_shutdown_requires_token() {
    // A shutdown object with the wrong token must NOT stop the helper.
    // A shutdown object with the right token must.
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // Wrong-token shutdown → invalid-token error, helper stays alive.
    send_cmd(&mut stdin, &shutdown_json(WRONG_TOKEN));
    let err_line = read_line(&mut stdout);
    let err_json: serde_json::Value = serde_json::from_str(&err_line).unwrap();
    assert_eq!(
        err_json.get("error").and_then(|v| v.as_str()),
        Some("invalid token"),
        "wrong-token shutdown should produce invalid token error, got: {err_line}",
    );

    // Now issue a correct-token echo and verify the helper is still serving.
    send_cmd(&mut stdin, &echo_cmd_json(TEST_TOKEN));
    let pid_line = read_line(&mut stdout);
    assert!(serde_json::from_str::<serde_json::Value>(&pid_line)
        .unwrap()
        .get("pid")
        .is_some());
    let _out = read_line(&mut stdout);
    let _exit = read_line(&mut stdout);

    // Correct-token shutdown → process exits.
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    let status = child
        .wait_timeout_or_kill(Duration::from_secs(5))
        .expect("helper should exit on correct-token shutdown");
    assert!(status.success(), "helper should exit cleanly on shutdown");
}

// ── Arguments that aren't valid Unicode ──

/// An argument that isn't valid Unicode: invalid UTF-8 on Unix, an unpaired
/// surrogate on Windows. `prefix` and `suffix` are kept around it.
fn non_unicode(prefix: &str, suffix: &str) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.push(0xff);
        bytes.extend_from_slice(suffix.as_bytes());
        std::ffi::OsString::from_vec(bytes)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let mut wide: Vec<u16> = prefix.encode_utf16().collect();
        wide.push(0xD800);
        wide.extend(suffix.encode_utf16());
        std::ffi::OsString::from_wide(&wide)
    }
}

/// Runs the helper with `args` and stdin closed, and returns its exit code,
/// stdout and stderr.
fn run_helper_to_exit(args: &[std::ffi::OsString]) -> (Option<i32>, String, String) {
    let mut child = Command::new(helper_path())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn helper");
    drop(child.stdin.take());
    let status = child
        .wait_timeout_or_kill(Duration::from_secs(5))
        .expect("helper should exit quickly on a bad argument");
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status.code(), stdout, stderr)
}

#[test]
fn test_helper_rejects_non_unicode_argument() {
    let (code, stdout, stderr) = run_helper_to_exit(&[non_unicode("--x", "y")]);
    assert_eq!(code, Some(2), "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert_eq!(stderr, "openjd_helper: unknown argument: --x\u{FFFD}y\n");
}

#[test]
fn test_helper_rejects_auth_token_without_value() {
    let (code, stdout, stderr) = run_helper_to_exit(&["--auth-token".into()]);
    assert_eq!(code, Some(2), "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert_eq!(stderr, "openjd_helper: --auth-token requires a value\n");
}

#[test]
fn test_helper_rejects_non_unicode_auth_token() {
    let (code, stdout, stderr) = run_helper_to_exit(&[
        "--auth-token".into(),
        non_unicode("AbCdEfGhIjKlMnOpQrStU", ""),
    ]);
    assert_eq!(code, Some(2), "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "openjd_helper: --auth-token must be exactly 22 characters (got a value that isn't valid Unicode)\n"
    );
}

/// The helper's own path, its `argv[0]`, isn't valid UTF-8 when the directory
/// it is installed in isn't. The helper still starts and serves commands.
/// macOS file systems refuse such names, so the case can't arise there.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn test_helper_runs_from_non_utf8_path() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("helper-argv0-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let link = dir.join(non_unicode("openjd_helper_", ""));
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(helper_path(), &link).unwrap();
    let mut child = Command::new(&link)
        .args(["--auth-token", TEST_TOKEN])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn helper");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    send_cmd(&mut stdin, &echo_cmd_json(TEST_TOKEN));
    let pid_line = read_line(&mut stdout);
    assert!(
        serde_json::from_str::<serde_json::Value>(&pid_line)
            .ok()
            .and_then(|v| v.get("pid").cloned())
            .is_some(),
        "Expected pid response, got: {pid_line:?}"
    );
    let _out = read_line(&mut stdout);
    let exit_line = read_line(&mut stdout);
    let exit_json: serde_json::Value = serde_json::from_str(&exit_line).unwrap();
    assert_eq!(exit_json.get("exited").and_then(|v| v.as_i64()), Some(0));
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    let status = child
        .wait_timeout_or_kill(Duration::from_secs(5))
        .expect("helper should exit on shutdown");
    assert!(status.success());
    std::fs::remove_file(&link).unwrap();
    std::fs::remove_dir(&dir).unwrap();
}

// ── A tiny wait-with-timeout helper that avoids pulling in wait-timeout crate ──

trait ChildWaitExt {
    fn wait_timeout_or_kill(&mut self, timeout: Duration) -> Option<std::process::ExitStatus>;
}

impl ChildWaitExt for std::process::Child {
    fn wait_timeout_or_kill(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let start = Instant::now();
        loop {
            match self.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        let _ = self.kill();
                        let _ = self.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        }
    }
}

/// A Run command for `script` (POSIX `sh -c`, Windows `cmd /C`) in the current
/// directory, with `"endAtExit"` set as given.
fn script_cmd_json(token: &str, posix: &str, windows: &str, end_at_exit: bool) -> String {
    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let (command, args) = if cfg!(windows) {
        ("cmd", vec!["/C".to_string(), windows.to_string()])
    } else {
        ("/bin/sh", vec!["-c".to_string(), posix.to_string()])
    };
    serde_json::json!({
        "token": token,
        "command": command,
        "args": args,
        "cwd": cwd,
        "endAtExit": end_at_exit,
    })
    .to_string()
}

/// The responses up to and including the one with an `exited` or `error` key.
fn responses_to_exit(reader: &mut BufReader<std::process::ChildStdout>) -> Vec<serde_json::Value> {
    let mut seen = Vec::new();
    loop {
        let line = read_line(reader);
        assert!(
            !line.is_empty(),
            "the helper closed its output after {seen:?}"
        );
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        let done = v.get("exited").is_some() || v.get("error").is_some();
        seen.push(v);
        if done {
            return seen;
        }
    }
}

/// With `endAtExit` the helper sends `{"childExited":true,"canceled":false}`
/// once, after `pid` and before `exited`; without it, never.
#[test]
fn test_helper_reports_child_exited_only_with_end_at_exit() {
    for end_at_exit in [true, false] {
        let mut child = spawn_helper_with_token(TEST_TOKEN);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        send_cmd(
            &mut stdin,
            &script_cmd_json(TEST_TOKEN, "exit 3", "exit 3", end_at_exit),
        );
        let seen = responses_to_exit(&mut stdout);
        let reports: Vec<_> = seen
            .iter()
            .filter(|v| v.get("childExited").is_some())
            .collect();
        if end_at_exit {
            assert_eq!(
                reports,
                [&serde_json::json!({"childExited": true, "canceled": false})],
                "{seen:?}"
            );
            assert!(seen[0].get("pid").is_some(), "{seen:?}");
        } else {
            assert!(reports.is_empty(), "{seen:?}");
        }
        assert_eq!(
            seen.last()
                .and_then(|v| v.get("exited"))
                .and_then(|v| v.as_i64()),
            Some(3)
        );
        send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
        child.wait().unwrap();
    }
}

/// With `endAtExit`, `childExited` says whether a cancel was acted on before
/// the exit: a `TERMINATE` while the command runs gives `"canceled":true`.
#[test]
fn test_helper_child_exited_says_a_cancel_came_first() {
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let cmd = script_cmd_json(
        TEST_TOKEN,
        "sleep 300",
        "powershell -Command Start-Sleep 300",
        true,
    );
    send_cmd(&mut stdin, &cmd);
    let pid_line = read_line(&mut stdout);
    assert!(pid_line.contains("pid"), "{pid_line}");
    std::thread::sleep(Duration::from_millis(300));
    send_cmd(
        &mut stdin,
        &format!(r#"{{"token":"{TEST_TOKEN}","cancel":"TERMINATE"}}"#),
    );
    let seen = responses_to_exit(&mut stdout);
    assert!(
        seen.contains(&serde_json::json!({"childExited": true, "canceled": true})),
        "{seen:?}"
    );
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
}

/// With `endAtExit` the drain after the exit ends once the output has been
/// idle for a moment, though a descendant still holds it, and what the
/// command left running in its process group is killed; without it, the drain
/// lasts its 5 s bound and the descendant is left running.
#[cfg(unix)]
#[test]
fn test_helper_end_at_exit_ends_an_idle_drain_and_kills_the_group() {
    for end_at_exit in [true, false] {
        let dir = std::env::temp_dir().join(format!(
            "openjd-helper-test-{}-{end_at_exit}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let mut child = spawn_helper_with_token(TEST_TOKEN);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let script = format!("sleep 30 & echo $! > '{}'; exit 0", pid_file.display());
        let start = Instant::now();
        send_cmd(
            &mut stdin,
            &script_cmd_json(TEST_TOKEN, &script, "", end_at_exit),
        );
        responses_to_exit(&mut stdout);
        let elapsed = start.elapsed();
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // A killed process nobody has reaped yet (in a PID namespace whose PID 1
        // doesn't reap) is a zombie, and counts as gone.
        let alive = || {
            let running = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            running
                && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .is_ok_and(|stat| stat.contains(") Z "))
        };
        // The kill is sent before `exited`; give the kernel a moment.
        let deadline = Instant::now() + Duration::from_secs(2);
        while end_at_exit && alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survived = alive();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_file(&pid_file);
        let _ = std::fs::remove_dir(&dir);
        send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
        child.wait().unwrap();
        if end_at_exit {
            assert!(!survived, "the descendant outlived the action");
            assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        } else {
            assert!(survived, "the descendant was killed without endAtExit");
            assert!(elapsed >= Duration::from_secs(4), "{elapsed:?}");
        }
    }
}

/// With `endAtExit` on Windows, what the command left running in its process
/// tree is killed at the drain's end.
#[cfg(windows)]
#[test]
fn test_helper_end_at_exit_kills_the_tree_on_windows() {
    let dir = std::env::temp_dir().join(format!("openjd-helper-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid.txt");
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let script = format!(
        "powershell -NoProfile -Command \"$p = Start-Process -PassThru -NoNewWindow ping -ArgumentList '-n','60','127.0.0.1'; $p.Id | Out-File -Encoding ascii '{}'; exit 1\"",
        pid_file.display()
    );
    send_cmd(&mut stdin, &script_cmd_json(TEST_TOKEN, "", &script, true));
    let seen = responses_to_exit(&mut stdout);
    assert_eq!(
        seen.last()
            .and_then(|v| v.get("exited"))
            .and_then(|v| v.as_i64()),
        Some(1),
        "{seen:?}"
    );
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    let alive = || {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&pid)
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let survived = alive();
    if survived {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid])
            .output();
    }
    let _ = std::fs::remove_file(&pid_file);
    let _ = std::fs::remove_dir(&dir);
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    child.wait().unwrap();
    assert!(!survived, "the descendant {pid} outlived the action");
}

/// The helper's CPU time in clock ticks (user plus system), from
/// `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    // Fields after the command name, which is in parentheses.
    let rest = &stat[stat.rfind(')').unwrap() + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // utime and stime are fields 14 and 15 of the whole line, 12 and 13 here.
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

/// Once the session closes the helper's stdin during a run, the helper stops
/// polling it rather than spinning on its POLLHUP: over a second of a command
/// that sleeps, it uses next to no CPU time.
#[cfg(target_os = "linux")]
#[test]
fn test_helper_does_not_spin_after_its_stdin_closes() {
    for end_at_exit in [false, true] {
        let mut child = spawn_helper_with_token(TEST_TOKEN);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        send_cmd(
            &mut stdin,
            &script_cmd_json(TEST_TOKEN, "sleep 1.5", "", end_at_exit),
        );
        let pid_line = read_line(&mut stdout);
        assert!(pid_line.contains("pid"), "{pid_line}");
        drop(stdin);
        std::thread::sleep(Duration::from_millis(200));
        let before = cpu_ticks(child.id());
        std::thread::sleep(Duration::from_secs(1));
        let used = cpu_ticks(child.id()) - before;
        let _ = responses_to_exit(&mut stdout);
        child.wait().unwrap();
        // A spin uses about 100 ticks a second.
        assert!(used < 20, "endAtExit {end_at_exit}: {used} ticks in 1 s");
    }
}

/// The helper's responses on a thread, so a test can wait for them with a
/// deadline rather than block on a helper that never answers.
#[cfg(unix)]
fn responses_on_a_thread(
    stdout: std::process::ChildStdout,
) -> std::sync::mpsc::Receiver<serde_json::Value> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let line = read_line(&mut reader);
            if line.is_empty() {
                return;
            }
            let Ok(v) = serde_json::from_str(&line) else {
                return;
            };
            if tx.send(v).is_err() {
                return;
            }
        }
    });
    rx
}

/// The responses up to `exited`, each within `limit` of the start; `None`
/// when the deadline passes first.
#[cfg(unix)]
fn responses_to_exit_within(
    rx: &std::sync::mpsc::Receiver<serde_json::Value>,
    limit: Duration,
) -> Option<Vec<serde_json::Value>> {
    let deadline = Instant::now() + limit;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let v = rx.recv_timeout(left).ok()?;
        let done = v.get("exited").is_some() || v.get("error").is_some();
        seen.push(v);
        if done {
            return Some(seen);
        }
    }
}

/// A cancel that arrives in the same write as its Run command sits in the
/// helper's stdin reader, not in the pipe, so `poll(2)` won't report it; the
/// runner must read it from the buffer. A `TERMINATE` sent that way ends a
/// `sleep 300` at once, with and without `endAtExit`.
#[cfg(unix)]
#[test]
fn test_helper_acts_on_a_cancel_buffered_with_its_run() {
    for end_at_exit in [false, true] {
        let mut child = spawn_helper_with_token(TEST_TOKEN);
        let mut stdin = child.stdin.take().unwrap();
        let rx = responses_on_a_thread(child.stdout.take().unwrap());
        let both = format!(
            "{}\n{{\"token\":\"{TEST_TOKEN}\",\"cancel\":\"TERMINATE\"}}\n",
            script_cmd_json(TEST_TOKEN, "sleep 300", "", end_at_exit)
        );
        stdin.write_all(both.as_bytes()).unwrap();
        stdin.flush().unwrap();
        let seen = responses_to_exit_within(&rx, Duration::from_secs(5));
        if seen.is_none() {
            let _ = child.kill();
        }
        drop(stdin);
        let _ = child.wait();
        assert!(
            seen.is_some(),
            "endAtExit {end_at_exit}: the buffered cancel was not read"
        );
    }
}

/// After a `TERMINATE`, the helper flushes a last line that has no newline,
/// which the command wrote before it was killed.
#[cfg(unix)]
#[test]
fn test_helper_flushes_a_partial_line_after_a_terminate() {
    for end_at_exit in [false, true] {
        let mut child = spawn_helper_with_token(TEST_TOKEN);
        let mut stdin = child.stdin.take().unwrap();
        let rx = responses_on_a_thread(child.stdout.take().unwrap());
        send_cmd(
            &mut stdin,
            &script_cmd_json(
                TEST_TOKEN,
                "printf partial; exec sleep 300",
                "",
                end_at_exit,
            ),
        );
        std::thread::sleep(Duration::from_millis(500));
        send_cmd(
            &mut stdin,
            &format!(r#"{{"token":"{TEST_TOKEN}","cancel":"TERMINATE"}}"#),
        );
        let seen = responses_to_exit_within(&rx, Duration::from_secs(5));
        if seen.is_none() {
            let _ = child.kill();
        }
        send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
        let _ = child.wait();
        let seen = seen.expect("no exit after the terminate");
        assert!(
            seen.contains(&serde_json::json!({"out": "partial"})),
            "endAtExit {end_at_exit}: {seen:?}"
        );
    }
}

/// With `endAtExit`, the output a command leaves in its pipe at its exit still
/// reaches the session before `exited`: the drain does not end the moment the
/// exit is seen.
#[cfg(unix)]
#[test]
fn test_helper_end_at_exit_forwards_the_output_left_at_the_exit() {
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let rx = responses_on_a_thread(child.stdout.take().unwrap());
    let script = "i=0; while [ $i -lt 200 ]; do echo line$i; i=$((i+1)); done; exit 0";
    send_cmd(&mut stdin, &script_cmd_json(TEST_TOKEN, script, "", true));
    let seen = responses_to_exit_within(&rx, Duration::from_secs(10));
    if seen.is_none() {
        let _ = child.kill();
    }
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    let _ = child.wait();
    let seen = seen.expect("no exit");
    let outs: Vec<&str> = seen
        .iter()
        .filter_map(|v| v.get("out").and_then(|o| o.as_str()))
        .collect();
    assert_eq!(outs.len(), 200, "{outs:?}");
    assert_eq!(outs.last(), Some(&"line199"));
}

/// With `endAtExit`, the escalation at the end of a notify period acted on
/// before the exit bounds the drain to a second from then, even while a process
/// outside the command's group keeps writing to the output: here the notify
/// period is 1 s, so the action ends about 2 s after the cancel, not at the
/// 5 s bound.
#[cfg(unix)]
#[test]
fn test_helper_end_at_exit_escalation_bounds_the_drain() {
    let dir = std::env::temp_dir().join(format!("openjd-helper-esc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid");
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let rx = responses_on_a_thread(child.stdout.take().unwrap());
    let script = format!(
        "trap 'exit 0' TERM; setsid sh -c 'echo $$ > \"{}\"; while :; do echo x; sleep 0.01; done' & \
         while :; do sleep 0.05; done",
        pid_file.display()
    );
    send_cmd(&mut stdin, &script_cmd_json(TEST_TOKEN, &script, "", true));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pid_file.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    let canceled_at = Instant::now();
    send_cmd(
        &mut stdin,
        &format!(
            r#"{{"token":"{TEST_TOKEN}","cancel":"NOTIFY_THEN_TERMINATE","notifyPeriodInSeconds":1}}"#
        ),
    );
    let seen = responses_to_exit_within(&rx, Duration::from_secs(10));
    let took = canceled_at.elapsed();
    if let Ok(text) = std::fs::read_to_string(&pid_file) {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", text.trim()])
            .stderr(Stdio::null())
            .status();
    }
    let _ = std::fs::remove_file(&pid_file);
    let _ = std::fs::remove_dir(&dir);
    if seen.is_none() {
        let _ = child.kill();
    }
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    let _ = child.wait();
    let seen = seen.expect("no exit");
    assert!(
        seen.contains(&serde_json::json!({"childExited": true, "canceled": true})),
        "{:?}",
        seen.iter()
            .filter(|v| v.get("out").is_none())
            .collect::<Vec<_>>()
    );
    assert!(
        took >= Duration::from_millis(1500) && took < Duration::from_millis(3500),
        "the action ended {took:?} after the cancel"
    );
}

/// Whether process `pid` is a zombie: it has exited and not been reaped.
#[cfg(target_os = "linux")]
fn is_zombie(pid: u64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let rest = &stat[stat.rfind(')')? + 2..];
            rest.split_whitespace().next().map(|state| state == "Z")
        })
        .unwrap_or(false)
}

/// With `endAtExit`, a cancel written once the command has exited (it is a
/// zombie, which the helper keeps until its drain ends) is not taken for one
/// before the exit, even when it arrives in the same pass of the helper's loop:
/// `childExited` says `canceled:false`. A descendant keeps the drain going.
#[cfg(target_os = "linux")]
#[test]
fn test_helper_a_cancel_just_after_the_exit_is_after_it() {
    for cancel in [
        format!(r#"{{"token":"{TEST_TOKEN}","cancel":"TERMINATE"}}"#),
        format!(
            r#"{{"token":"{TEST_TOKEN}","cancel":"NOTIFY_THEN_TERMINATE","notifyPeriodInSeconds":5}}"#
        ),
    ] {
        for _ in 0..5 {
            let mut child = spawn_helper_with_token(TEST_TOKEN);
            let mut stdin = child.stdin.take().unwrap();
            let rx = responses_on_a_thread(child.stdout.take().unwrap());
            let script = "(while :; do echo x; sleep 0.01; done) & sleep 0.3; exit 0";
            send_cmd(&mut stdin, &script_cmd_json(TEST_TOKEN, script, "", true));
            let pid = rx
                .recv_timeout(Duration::from_secs(10))
                .ok()
                .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
                .expect("no pid");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !is_zombie(pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            send_cmd(&mut stdin, &cancel);
            let seen = responses_to_exit_within(&rx, Duration::from_secs(10));
            if seen.is_none() {
                let _ = child.kill();
            }
            send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
            let _ = child.wait();
            let seen = seen.expect("no exit");
            assert!(
                seen.contains(&serde_json::json!({"childExited": true, "canceled": false})),
                "{cancel}: {:?}",
                seen.iter()
                    .filter(|v| v.get("out").is_none())
                    .collect::<Vec<_>>()
            );
        }
    }
}

/// A cancel the helper reads after a Run has ended, before the next Run, is
/// dropped: it does not apply to the next Run. On POSIX the idle main loop drops
/// it; on Windows each cancel is tagged with the Run it follows.
#[test]
fn test_helper_a_cancel_between_two_runs_does_not_reach_the_second() {
    for end_at_exit in [false, true] {
        let mut child = spawn_helper_with_token(TEST_TOKEN);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        send_cmd(
            &mut stdin,
            &script_cmd_json(TEST_TOKEN, "exit 0", "exit 0", end_at_exit),
        );
        responses_to_exit(&mut stdout);
        send_cmd(
            &mut stdin,
            &format!(r#"{{"token":"{TEST_TOKEN}","cancel":"TERMINATE"}}"#),
        );
        // Give the helper time to read the cancel before the next Run.
        std::thread::sleep(Duration::from_millis(300));
        send_cmd(
            &mut stdin,
            &script_cmd_json(
                TEST_TOKEN,
                "sleep 0.5; exit 5",
                "ping -n 2 127.0.0.1 >nul & exit 5",
                end_at_exit,
            ),
        );
        let seen = responses_to_exit(&mut stdout);
        send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
        child.wait().unwrap();
        assert_eq!(
            seen.last()
                .and_then(|v| v.get("exited"))
                .and_then(|v| v.as_i64()),
            Some(5),
            "endAtExit {end_at_exit}: the second Run was canceled: {seen:?}"
        );
    }
}

/// A line on stdin that isn't UTF-8 is not a command, and stdin stays open:
/// a `TERMINATE` after it still ends the run.
#[cfg(unix)]
#[test]
fn test_helper_a_cancel_after_a_non_utf8_line_is_read() {
    for end_at_exit in [false, true] {
        let mut child = spawn_helper_with_token(TEST_TOKEN);
        let mut stdin = child.stdin.take().unwrap();
        let rx = responses_on_a_thread(child.stdout.take().unwrap());
        send_cmd(
            &mut stdin,
            &script_cmd_json(TEST_TOKEN, "sleep 30", "", end_at_exit),
        );
        let _ = rx.recv_timeout(Duration::from_secs(10));
        stdin.write_all(b"\xff\xfe not utf-8\n").unwrap();
        stdin.flush().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        send_cmd(
            &mut stdin,
            &format!(r#"{{"token":"{TEST_TOKEN}","cancel":"TERMINATE"}}"#),
        );
        let seen = responses_to_exit_within(&rx, Duration::from_secs(5));
        if seen.is_none() {
            let _ = child.kill();
        }
        drop(stdin);
        let _ = child.wait();
        assert!(
            seen.is_some(),
            "endAtExit {end_at_exit}: the cancel was lost"
        );
    }
}

/// A `TERMINATE` after the exit ends a notify period still pending from a cancel
/// before the exit, so what is in the command's group at the drain's end is
/// SIGKILLed then, not left to a detached escalation at the end of the notify
/// period. Here a process leaves the group before the `TERMINATE`, keeps the
/// drain going, and rejoins the group after it.
#[cfg(target_os = "linux")]
#[test]
fn test_helper_a_terminate_after_the_exit_ends_a_pending_notify_period() {
    let dir = std::env::temp_dir().join(format!("openjd-helper-rejoin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid");
    let script_file = dir.join("rejoin.py");
    std::fs::write(
        &script_file,
        "import os, signal, sys, time\n\
         signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
         signal.signal(signal.SIGPIPE, signal.SIG_IGN)\n\
         group = os.getpgid(0)\n\
         os.setpgid(0, 0)\n\
         open(sys.argv[1], 'w').write(str(os.getpid()))\n\
         end = time.time() + 20\n\
         rejoined = False\n\
         start = time.time()\n\
         while time.time() < end:\n\
         \x20   try:\n\
         \x20       os.write(1, b'x\\n')\n\
         \x20   except OSError:\n\
         \x20       pass\n\
         \x20   if not rejoined and time.time() - start > 1.2:\n\
         \x20       os.setpgid(0, group)\n\
         \x20       rejoined = True\n\
         \x20   time.sleep(0.01)\n",
    )
    .unwrap();
    let script = format!(
        "trap 'exit 0' TERM; python3 '{}' '{}' & while :; do sleep 0.05; done",
        script_file.display(),
        pid_file.display()
    );
    let mut child = spawn_helper_with_token(TEST_TOKEN);
    let mut stdin = child.stdin.take().unwrap();
    let rx = responses_on_a_thread(child.stdout.take().unwrap());
    send_cmd(&mut stdin, &script_cmd_json(TEST_TOKEN, &script, "", true));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pid_file.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // A notify with a long period; the command exits on it.
    send_cmd(
        &mut stdin,
        &format!(
            r#"{{"token":"{TEST_TOKEN}","cancel":"NOTIFY_THEN_TERMINATE","notifyPeriodInSeconds":30}}"#
        ),
    );
    std::thread::sleep(Duration::from_millis(400));
    send_cmd(
        &mut stdin,
        &format!(r#"{{"token":"{TEST_TOKEN}","cancel":"TERMINATE"}}"#),
    );
    let seen = responses_to_exit_within(&rx, Duration::from_secs(10));
    let alive = |pid: i32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| !s.contains(") Z "))
            .unwrap_or(false)
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let survived = alive(pid);
    if survived {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    let _ = std::fs::remove_file(&pid_file);
    let _ = std::fs::remove_file(&script_file);
    let _ = std::fs::remove_dir(&dir);
    if seen.is_none() {
        let _ = child.kill();
    }
    send_cmd(&mut stdin, &shutdown_json(TEST_TOKEN));
    let _ = child.wait();
    assert!(seen.is_some(), "no exit");
    assert!(
        !survived,
        "the process that rejoined the group outlived the action"
    );
}
