// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Ending the processes these tests leave behind (T6).
//!
//! A Service's `onRun` runs in a process group and session of its own, so a
//! test that fails before it cancels `onRun`, or a test process that a
//! mutation-testing run kills at its timeout, would leave it running. The
//! Service tests' Session configurations (`session_config` in
//! `test_service_session.rs` and `test_environment_profile.rs`), and the
//! daemon tests' (`session_config` in `test_daemons.rs`,
//! `session_with_token` in `test_daemon_ordering.rs`; a daemon's
//! `onDaemonRun` also runs in a process group of its own), give every
//! Session [`TOKEN_VAR`] set to this test process's token, which every
//! process the Session starts inherits. On Linux the first Session starts a
//! reaper, a `sh` in a process group of its own that reads its stdin until
//! this test process exits (its write end is held here and closed by the
//! exit, however the process ends, SIGKILL included), then kills every
//! process carrying the token. The openjd-cli tests do the same for the
//! `openjd` they start (`cli_tests.rs`, `orphans`).

use std::sync::LazyLock;

/// The variable that marks every process these tests' Sessions start.
pub(crate) const TOKEN_VAR: &str = "OPENJD_SESSIONS_TEST_TOKEN";

/// This test process's token, unique on the host: its process id and the
/// time it first asked. Starts the reaper on first use.
pub(crate) fn run_token() -> &'static str {
    static TOKEN: LazyLock<String> = LazyLock::new(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let token = format!("{}-{nanos}", std::process::id());
        #[cfg(target_os = "linux")]
        start_reaper(&token);
        token
    });
    &TOKEN
}

/// The reaper: once its stdin closes, kills every process whose
/// environment holds `$1=$2`, in up to 20 passes, 0.2 s apart, until
/// none is left. One `grep` and one `kill` per pass.
#[cfg(target_os = "linux")]
const REAPER_SCRIPT: &str = r#"
cat > /dev/null
i=0
while [ "$i" -lt 20 ]; do
  pids=$(grep -l -s -z -x -F -e "$1=$2" /proc/[0-9]*/environ | sed -e 's|^/proc/||' -e 's|/environ$||')
  [ -z "$pids" ] && exit 0
  kill -9 $pids 2>/dev/null
  sleep 0.2
  i=$((i + 1))
done
"#;

/// Starts a reaper for the processes marked `var=value`, with its stdin
/// piped from this process.
#[cfg(target_os = "linux")]
pub(crate) fn spawn_reaper(var: &str, value: &str) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("sh")
        .args(["-c", REAPER_SCRIPT, "reaper", var, value])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
}

#[cfg(target_os = "linux")]
fn start_reaper(token: &str) {
    match spawn_reaper(TOKEN_VAR, token) {
        // The write end of its stdin stays open until this process
        // exits (it is close-on-exec, so no Session's process inherits
        // it).
        Ok(reaper) => std::mem::forget(reaper),
        Err(e) => eprintln!("could not start the orphan reaper: {e}"),
    }
}

/// The reaper ends every process marked with its token once its
/// stdin closes, which is what happens when this test process exits however
/// it ends, and leaves a process marked with another token alone.
#[cfg(target_os = "linux")]
#[test]
fn the_reaper_ends_the_marked_processes_when_its_stdin_closes() {
    use std::os::unix::process::CommandExt;
    let token = format!("{}-reaper-test", run_token());
    let start = |value: &str| {
        std::process::Command::new("sleep")
            .arg("120")
            .env(TOKEN_VAR, value)
            .process_group(0)
            .spawn()
            .unwrap()
    };
    let mut mine = start(&token);
    let mut other = start(&format!("{token}x"));
    let mut reaper = spawn_reaper(TOKEN_VAR, &token).unwrap();
    // While its stdin is open the reaper waits.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let waiting = reaper.try_wait().unwrap().is_none();
    drop(reaper.stdin.take());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut reaped = None;
    while std::time::Instant::now() < deadline {
        if let Some(status) = reaper.try_wait().unwrap() {
            reaped = Some(status);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mine_ended = mine.try_wait().unwrap();
    let other_running = other.try_wait().unwrap().is_none();
    for child in [&mut mine, &mut other, &mut reaper] {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(waiting, "the reaper did not wait for its stdin to close");
    assert!(reaped.is_some(), "the reaper did not finish");
    assert!(mine_ended.is_some(), "the marked process was left running");
    assert!(
        other_running,
        "the reaper killed a process of another token"
    );
}
