// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Port of Python openjd-cli unit tests to Rust integration tests.
//! Tests the `openjd` binary via `Command` invocations.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

fn openjd_bin() -> PathBuf {
    // Use cargo to find the binary
    let mut path = PathBuf::from(env!("CARGO_BIN_EXE_openjd"));
    if !path.exists() {
        // Fallback
        path = PathBuf::from("target/debug/openjd");
    }
    path
}

fn templates_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/templates")
}

/// Ending the processes that the `openjd` commands of these tests leave
/// behind (T6).
///
/// A Service's `onRun` runs in a process group and session of its own, so it
/// outlives an `openjd` that is killed, and a test that fails, or that a
/// mutation-testing run stops at its timeout, would leave it running.
/// [`cli_command`] gives every `openjd` it builds [`TOKEN_VAR`] set to
/// `<run token>.<n>`, unique to that command, and every process the `openjd`
/// starts inherits it. On Linux:
///
/// - [`kill_tree`] kills an `openjd` the test spawned and every process
///   carrying its token; the tests call it wherever they would kill one.
/// - The first command starts a reaper, a `sh` in a process group of its own
///   that reads its stdin until this test process exits (its write end is
///   held here and closed by the exit, however the process ends, SIGKILL
///   included), then kills every process carrying the run token.
///
/// Elsewhere [`kill_tree`] kills the `openjd` alone and there is no reaper.
/// The openjd-sessions Service tests mark and reap their processes the same
/// way (`crates/openjd-sessions/tests/integration/orphans.rs`).
mod orphans {
    use std::sync::atomic::AtomicU64;
    use std::sync::LazyLock;

    /// The variable that marks an `openjd` these tests start and every
    /// process it starts.
    pub(crate) const TOKEN_VAR: &str = "OPENJD_CLI_TEST_TOKEN";

    /// The `<n>` of the next command's token.
    pub(crate) static NEXT_COMMAND: AtomicU64 = AtomicU64::new(0);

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
    /// environment holds `$1=$2.` (a command token of run token `$2`), in up
    /// to 20 passes, 0.2 s apart, until none is left. One `grep` and one
    /// `kill` per pass.
    #[cfg(target_os = "linux")]
    pub(crate) const REAPER_SCRIPT: &str = r#"
cat > /dev/null
i=0
while [ "$i" -lt 20 ]; do
  pids=$(grep -l -s -z -F -e "$1=$2." /proc/[0-9]*/environ | sed -e 's|^/proc/||' -e 's|/environ$||')
  [ -z "$pids" ] && exit 0
  kill -9 $pids 2>/dev/null
  sleep 0.2
  i=$((i + 1))
done
"#;

    /// Starts a reaper for the processes marked `var=<prefix>.<n>`, with its
    /// stdin piped from this process.
    #[cfg(target_os = "linux")]
    pub(crate) fn spawn_reaper(var: &str, prefix: &str) -> std::io::Result<std::process::Child> {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sh")
            .args(["-c", REAPER_SCRIPT, "reaper", var, prefix])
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
            // exits (it is close-on-exec, so no `openjd` inherits it).
            Ok(reaper) => std::mem::forget(reaper),
            Err(e) => eprintln!("could not start the orphan reaper: {e}"),
        }
    }

    /// The `var=` value in the environment of process `pid`.
    #[cfg(target_os = "linux")]
    fn env_value(pid: u32, var: &str) -> Option<String> {
        let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        let prefix = format!("{var}=");
        environ.split(|b| *b == 0).find_map(|entry| {
            let entry = std::str::from_utf8(entry).ok()?;
            entry.strip_prefix(&prefix).map(str::to_string)
        })
    }

    /// The processes whose environment has `var` set to exactly `value`.
    #[cfg(target_os = "linux")]
    pub(crate) fn marked(var: &str, value: &str) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| env_value(*pid, var).as_deref() == Some(value))
            .collect()
    }

    /// Kills every process marked `var=value`, in up to 20 passes, 50 ms
    /// apart, until none is left (a process may start another while the
    /// pass runs).
    #[cfg(target_os = "linux")]
    pub(crate) fn kill_marked(var: &str, value: &str) {
        for _ in 0..20 {
            let pids = marked(var, value);
            if pids.is_empty() {
                return;
            }
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .args(pids.iter().map(u32::to_string))
                .stderr(std::process::Stdio::null())
                .status();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Kills `child`, an `openjd` built by [`cli_command`](super::cli_command),
    /// waits for it, and on Linux kills every process it started that is
    /// still running. The token is read from the `openjd`'s environment, which
    /// an `openjd` that has already exited no longer has: what that one left
    /// running is ended by the reaper when this test process exits.
    pub(crate) fn kill_tree(child: &mut std::process::Child) {
        #[cfg(target_os = "linux")]
        let token = env_value(child.id(), TOKEN_VAR);
        let _ = child.kill();
        let _ = child.wait();
        #[cfg(target_os = "linux")]
        if let Some(token) = token {
            kill_marked(TOKEN_VAR, &token);
        }
    }
}
use orphans::kill_tree;

/// Resolve a shim directory to prepend to `PATH` so every template's
/// `command: python` works regardless of what the host happens to
/// provide. The resolution order is:
///
/// 1. If `OPENJD_TEST_PYTHON` is set in the environment, use it as the
///    target interpreter. This lets CI or developers override the
///    interpreter explicitly (e.g. a specific venv's python).
/// 2. Otherwise, check the host `PATH` for the first of `python`,
///    `python3`, `python3.13`, `python3.12`, `python3.11`, `python3.10`,
///    `python3.9` that exists as an executable. The probe order favors
///    the canonical name `python` first so no shim is created when the
///    host already provides it.
///
/// If a shim is needed, a persistent temp directory is created (leaked
/// via `Box::leak` — tests run once per process, the OS reclaims the
/// dir when the process exits) and a `python` symlink or wrapper script
/// is placed inside pointing at the resolved interpreter. Returns
/// `None` when `python` is already directly available on `PATH` so the
/// caller can short-circuit.
///
/// This keeps the YAML fixtures portable (`command: python`) while
/// surviving hosts that only install `python3`.
fn python_shim_dir() -> Option<PathBuf> {
    static SHIM: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
        // Fail fast with a clear message: a Python interpreter is required for
        // the CLI tests, so a failure to find one should not be silently
        // swallowed into a confusing downstream test failure.
        let target = resolve_python_interpreter().expect("Failed to find a Python interpreter");
        // If the interpreter is literally named `python` we don't need a shim —
        // its parent directory is already on `PATH` (that's how `which` found
        // it, transitively). Detect this by comparing the file-name component.
        let fname = target.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // On Windows, `python.exe` is the canonical name.
        let is_canonical = if cfg!(windows) {
            fname.eq_ignore_ascii_case("python.exe")
        } else {
            fname == "python"
        };
        if is_canonical {
            return None;
        }
        let shim_dir =
            std::env::temp_dir().join(format!("openjd-cli-tests-python-{}", std::process::id()));
        // A shim was needed but we failed to set it up — fail fast with a
        // descriptive message rather than returning `None`, which would make
        // the downstream test fail in a way that's hard to diagnose.
        std::fs::create_dir_all(&shim_dir)
            .unwrap_or_else(|e| panic!("Failed to create shim_dir {shim_dir:?}: {e}"));
        let shim_path = shim_dir.join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        });

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Write a small shell script rather than a symlink — a symlink to
            // `python3` breaks when that binary itself inspects `argv[0]` to
            // decide behavior (rare, but some venv wrappers do this).
            let script = format!("#!/bin/sh\nexec {:?} \"$@\"\n", target);
            std::fs::write(&shim_path, script)
                .unwrap_or_else(|e| panic!("Failed to write python shim {shim_path:?}: {e}"));
            let mut perms = std::fs::metadata(&shim_path)
                .unwrap_or_else(|e| panic!("Failed to stat python shim {shim_path:?}: {e}"))
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&shim_path, perms).unwrap_or_else(|e| {
                panic!("Failed to set permissions on python shim {shim_path:?}: {e}")
            });
        }
        #[cfg(windows)]
        {
            // On Windows, hard-link the real interpreter as `python.exe` so
            // it resolves correctly under PATHEXT semantics without the
            // argument-mangling issues of a .cmd/.bat wrapper. Hard link
            // avoids a ~5 MB copy and works as long as source and dest are on
            // the same volume (both are under %TEMP% / %LOCALAPPDATA%).
            std::fs::hard_link(&target, &shim_path).unwrap_or_else(|_| {
                std::fs::copy(&target, &shim_path).unwrap_or_else(|e| {
                    panic!("Failed to copy python interpreter to {shim_path:?}: {e}")
                });
            });
        }
        Some(shim_dir)
    });
    SHIM.clone()
}

/// Locate a usable Python interpreter on the host `PATH`, or return the
/// value of `OPENJD_TEST_PYTHON` if set. Returns `None` if none of the
/// candidate names exists — the caller should let the underlying test
/// fail with a clear message in that case.
fn resolve_python_interpreter() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("OPENJD_TEST_PYTHON") {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return Some(p);
        }
    }
    // Candidate names in priority order. `python` first so we early-exit
    // without creating a shim on hosts that already provide it.
    let candidates: &[&str] = &[
        "python",
        "python3",
        "python3.13",
        "python3.12",
        "python3.11",
        "python3.10",
        "python3.9",
    ];
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in candidates {
            let exe = if cfg!(windows) {
                dir.join(format!("{name}.exe"))
            } else {
                dir.join(name)
            };
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn cli_command(args: &[&str]) -> Command {
    let mut cmd = Command::new(openjd_bin());
    cmd.args(args).env("RUSTUP_TOOLCHAIN", "1.98.0");
    // Mark the `openjd` and every process it starts (a Service's `onRun`
    // runs in a session of its own, so killing `openjd` does not end it),
    // so that `kill_tree` and the reaper can find them.
    cmd.env(
        orphans::TOKEN_VAR,
        format!(
            "{}.{}",
            orphans::run_token(),
            orphans::NEXT_COMMAND.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ),
    );
    if let Some(shim) = python_shim_dir() {
        // Only rewrite PATH when it's actually defined. If PATH is unset
        // (extremely rare), skip — prepending the shim to an empty PATH would
        // add an empty entry that searches the current directory for
        // executables, which we don't want.
        if let Some(existing) = std::env::var_os("PATH") {
            let joined =
                std::env::join_paths(std::iter::once(shim).chain(std::env::split_paths(&existing)))
                    .expect("join_paths");
            cmd.env("PATH", joined);
        }
    }
    cmd
}

/// Runs `openjd run` on the `BareStep` step of `job_with_test_steps.yaml`
/// with `--timestamp-format <format>` and `TZ` set to `tz`, then asserts that
/// every timestamped log line (each line holding a tab) starts with a
/// wall-clock timestamp in the zone `offset_seconds` east of UTC, falling
/// within the run. The prefix must be `YYYY-MM-DDTHH:MM:SS.mmm`, followed by
/// `Z` when `utc` is true and by nothing when it is false.
fn assert_wall_clock_timestamps(format: &str, tz: &str, offset_seconds: i32, utc: bool) {
    let tdir = templates_dir();
    let before = jiff::Timestamp::now();
    let output = cli_command(&[
        "run",
        tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
        "--step",
        "BareStep",
        "--timestamp-format",
        format,
        "--extensions",
        "",
    ])
    .env("TZ", tz)
    .output()
    .expect("failed to execute openjd");
    let after = jiff::Timestamp::now();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let shape = if utc {
        "dddd-dd-ddTdd:dd:dd.dddZ"
    } else {
        "dddd-dd-ddTdd:dd:dd.ddd"
    };
    let zone = jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(offset_seconds).unwrap());
    // Timestamps are truncated to milliseconds, so allow one second of slack
    // on each side of the run.
    let earliest = before - jiff::SignedDuration::from_secs(1);
    let latest = after + jiff::SignedDuration::from_secs(1);
    let prefixes: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(ts, _)| ts))
        .collect();
    assert!(
        !prefixes.is_empty(),
        "no timestamped lines, stdout: {stdout}"
    );
    for ts in prefixes {
        let matches = ts.len() == shape.len()
            && ts.chars().zip(shape.chars()).all(|(c, want)| match want {
                'd' => c.is_ascii_digit(),
                _ => c == want,
            });
        assert!(
            matches,
            "timestamp {ts:?} does not match {shape}, stdout: {stdout}"
        );
        let civil: jiff::civil::DateTime = ts.trim_end_matches('Z').parse().unwrap();
        let instant = civil.to_zoned_datetime(zone.clone()).unwrap().timestamp();
        assert!(
            earliest <= instant && instant <= latest,
            "timestamp {ts:?} at UTC offset {offset_seconds}s is {instant}, \
             outside the run [{before}, {after}], stdout: {stdout}"
        );
    }
}

fn run_cli(args: &[&str]) -> (i32, String, String) {
    let output = cli_command(args)
        .output()
        .expect("failed to execute openjd");
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

// ============================================================
// Group 1: CLI Entrypoint / Argument Parsing (test_main.py)
// ============================================================

mod cli_entrypoint {
    use super::*;

    #[test]
    fn test_cli_check_success() {
        let template = templates_dir().join("basic.yaml");
        let (code, stdout, _stderr) = run_cli(&["check", template.to_str().unwrap()]);
        assert_eq!(code, 0, "check should succeed");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_cli_run_success_base() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "base run should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("All actions completed successfully!"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_cli_run_success_with_params() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "First",
            "-p",
            "J=value1",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "run with params should succeed. stderr: {stderr}");
    }

    #[test]
    fn test_cli_run_success_with_multiple_params() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "First",
            "-p",
            "J=value1",
            "--run-dependencies",
            "--extensions",
            "",
        ]);
        assert_eq!(
            code, 0,
            "run with multiple options should succeed. stderr: {stderr}"
        );
    }

    #[test]
    fn test_cli_argument_errors_no_command() {
        let (code, _stdout, _stderr) = run_cli(&[]);
        assert_ne!(code, 0, "no command should fail");
    }

    #[test]
    fn test_cli_argument_errors_nonexistent_command() {
        let (code, _stdout, _stderr) = run_cli(&["notarealcommand"]);
        assert_ne!(code, 0, "nonexistent command should fail");
    }

    #[test]
    fn test_cli_argument_errors_check_no_args() {
        let (code, _stdout, _stderr) = run_cli(&["check"]);
        assert_ne!(code, 0, "check with no args should fail");
    }

    #[test]
    fn test_cli_argument_errors_run_no_step_arg_value() {
        let tdir = templates_dir();
        let (code, _stdout, _stderr) =
            run_cli(&["run", tdir.join("basic.yaml").to_str().unwrap(), "--step"]);
        assert_ne!(code, 0, "missing step value should fail");
    }
}

// ============================================================
// Group 2: Check Command (test_check_command.py)
// ============================================================

mod check_command {
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn test_do_check_file_success_json() {
        let mut f = NamedTempFile::with_suffix(".template.json").unwrap();
        write!(
            f,
            r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "test",
            "steps": [{{"name": "s1", "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}}}]
        }}"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "JSON check should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_do_check_file_success_yaml() {
        let mut f = NamedTempFile::with_suffix(".template.yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "YAML check should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_do_check_file_error_nonexistent() {
        let (code, _stdout, stderr) = run_cli(&["check", "error-file.json"]);
        assert_ne!(code, 0, "nonexistent file should fail");
        assert!(stderr.contains("does not exist"), "stderr: {stderr}");
    }

    #[test]
    fn test_do_check_bundle_error_directory() {
        let dir = TempDir::new().unwrap();
        let (code, _stdout, stderr) = run_cli(&["check", dir.path().to_str().unwrap()]);
        assert_ne!(code, 0, "directory should fail");
        assert!(stderr.contains("not a file"), "stderr: {stderr}");
    }

    #[test]
    fn test_do_check_file_success_ojdt() {
        let mut f = NamedTempFile::with_suffix(".ojdt").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(
            code, 0,
            ".ojdt check should succeed (parsed as YAML). stderr: {stderr}"
        );
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_do_run_file_success_ojdt() {
        let mut f = NamedTempFile::with_suffix(".ojdt").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args: ["ojdt works"]
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, ".ojdt run should succeed. stderr: {stderr}");
        assert!(stdout.contains("ojdt works"), "stdout: {stdout}");
    }

    #[test]
    fn test_do_summary_file_success_ojdt() {
        let mut f = NamedTempFile::with_suffix(".ojdt").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: OjdtJob
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, ".ojdt summary should succeed. stderr: {stderr}");
        assert!(stdout.contains("OjdtJob"), "stdout: {stdout}");
    }

    /// Embedded files named `x` and `x.y` in one step script: `check`
    /// reports the invalid name and exits 1, rather than panicking (exit
    /// 101) when `Task.File.x.y` meets the value `Task.File.x` binds.
    #[test]
    fn test_check_embedded_files_x_and_x_dot_y_reports_name_error() {
        let mut f = NamedTempFile::with_suffix(".template.yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: jobtemplate-2023-09
name: Test
steps:
- name: S
  script:
    actions: {{onRun: {{command: foo}}}}
    embeddedFiles: [{{name: x, type: TEXT, data: a}}, {{name: x.y, type: TEXT, data: b}}]
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(
            stderr,
            "ERROR: Model validation error: 1 validation error for JobTemplate\n\
             steps[0] -> script -> embeddedFiles[1] -> name:\n\t'x.y' is not a valid identifier.\n"
        );
    }

    /// A `let` named `WrappedAction` in an Environment with wrap hooks:
    /// `check` reports the invalid name and exits 1, rather than panicking
    /// (exit 101) when the hook scope's `WrappedAction.*` meets the value
    /// the binding holds.
    #[test]
    fn test_check_let_named_wrapped_action_reports_name_error() {
        let mut f = NamedTempFile::with_suffix(".template.yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS]
name: Test
jobEnvironments:
- name: E
  script:
    let: ["WrappedAction = 1"]
    actions:
      onWrapEnvEnter: {{command: echo}}
      onWrapTaskRun: {{command: "{{{{WrappedAction.Command}}}}"}}
      onWrapEnvExit: {{command: echo}}
steps:
- name: S
  script:
    actions: {{onRun: {{command: foo}}}}
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(
            stderr,
            "ERROR: Model validation error: 1 validation error for JobTemplate\n\
             jobEnvironments[0] -> script -> let[0]:\n\t\
             name 'WrappedAction' must start with lowercase letter or underscore.\n"
        );
    }
}

// ============================================================
// Group 3: Common Utilities — Parameter Parsing (test_common.py)
// ============================================================

mod common_params {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    // Test parameter parsing via the run command (since Rust doesn't expose internal functions directly)
    // We test that parameters are correctly parsed by running a template that echoes them.

    #[test]
    fn test_params_from_key_value_pair() {
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, stdout, stderr) =
            run_cli(&["run", template.to_str().unwrap(), "-p", "J=TestValue"]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("DoTask TestValue"), "stdout: {stdout}");
    }

    #[test]
    fn test_params_from_file() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{"J": "FromFile"}}"#).unwrap();
        let file_arg = format!("file://{}", f.path().display());
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap(), "-p", &file_arg]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("DoTask FromFile"), "stdout: {stdout}");
    }

    /// A template that echoes FLOAT, STRING, INT and LIST[FLOAT] parameters.
    fn number_params_template() -> NamedTempFile {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: test
parameterDefinitions:
  - {{name: F, type: FLOAT}}
  - {{name: S, type: STRING}}
  - {{name: I, type: INT}}
  - {{name: L, type: "LIST[FLOAT]"}}
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args: ["F={{{{Param.F}}}} S={{{{Param.S}}}} I={{{{Param.I}}}} L={{{{Param.L}}}}"]
"#
        )
        .unwrap();
        f
    }

    #[test]
    fn test_params_json_numbers_are_numbers() {
        // A FLOAT given as a JSON or YAML number is written as CPython's `repr`
        // writes it, as a computed float is (Expression Language §1.3.4); the
        // Python CLI passes the number itself to job creation, too. A STRING
        // given a number gets that number's text, `str(1e20)` in Python.
        let template = number_params_template();
        let template = template.path().to_str().unwrap();
        let expected = "F=2.0 S=1e+20 I=3 L=[2.0, 1e-05]";
        let inline = r#"{"F": 2, "S": 1e20, "I": 3, "L": [2, 0.00001]}"#;
        let mut json = NamedTempFile::with_suffix(".json").unwrap();
        write!(json, "{inline}").unwrap();
        let mut yaml = NamedTempFile::with_suffix(".yaml").unwrap();
        writeln!(yaml, "{{F: 2, S: 1e20, I: 3, L: [2, 0.00001]}}").unwrap();
        for arg in [
            inline.to_string(),
            format!("file://{}", json.path().display()),
            format!("file://{}", yaml.path().display()),
        ] {
            let (code, stdout, stderr) = run_cli(&["run", template, "-p", &arg]);
            assert_eq!(code, 0, "{arg}: stderr: {stderr}");
            assert!(stdout.contains(expected), "{arg}: stdout: {stdout}");
        }
        for (number, text) in [
            ("0.00001", "1e-05"),
            ("1e-7", "1e-07"),
            ("1e16", "1e+16"),
            ("1e15", "1000000000000000.0"),
            ("-0.0", "0.0"),
            ("1.4757395258967641e+20", "1.4757395258967641e+20"),
            // Integers outside the signed 64-bit range: serde_json holds the
            // first two as a u64 and reads the third as a float.
            ("9223372036854775808", "9.223372036854776e+18"),
            ("18446744073709551615", "1.8446744073709552e+19"),
            ("-9223372036854775809", "-9.223372036854776e+18"),
        ] {
            let arg = format!(r#"{{"F": {number}, "S": "s", "I": 1, "L": [{number}]}}"#);
            let (code, stdout, stderr) = run_cli(&["run", template, "-p", &arg]);
            assert_eq!(code, 0, "{arg}: stderr: {stderr}");
            assert!(
                stdout.contains(&format!("F={text} S=s I=1 L=[{text}]")),
                "{arg}: stdout: {stdout}"
            );
        }
    }

    #[test]
    fn test_params_large_integer_reaches_a_float_by_every_route() {
        // An integer of 2^63 or more is the only number whose text depends on
        // the CLI knowing the parameter is a FLOAT: a smaller one is an INT
        // value that a FLOAT widens to the same float. So it checks that the
        // FLOAT names reach the parser from the job template and from an
        // environment template, through inline JSON and `file://` JSON and
        // YAML, for `run` and `summary`.
        let mut env = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            env,
            r#"specificationVersion: environment-2023-09
parameterDefinitions:
  - {{name: EF, type: FLOAT}}
environment:
  name: Env
  script:
    actions:
      onEnter:
        command: echo
        args: ["EF={{{{Param.EF}}}}"]
"#
        )
        .unwrap();
        let template = number_params_template();
        let template = template.path().to_str().unwrap();
        let env = env.path().to_str().unwrap();
        let values =
            r#"{"F": 18446744073709551615, "EF": 9223372036854775808, "S": "s", "I": 1, "L": []}"#;
        let mut json = NamedTempFile::with_suffix(".json").unwrap();
        write!(json, "{values}").unwrap();
        let mut yaml = NamedTempFile::with_suffix(".yaml").unwrap();
        writeln!(yaml, "{values}").unwrap();
        for arg in [
            values.to_string(),
            format!("file://{}", json.path().display()),
            format!("file://{}", yaml.path().display()),
        ] {
            let (code, stdout, stderr) =
                run_cli(&["run", template, "--environment", env, "-p", &arg]);
            assert_eq!(code, 0, "{arg}: stderr: {stderr}");
            for want in ["F=1.8446744073709552e+19 S=s", "EF=9.223372036854776e+18"] {
                assert!(stdout.contains(want), "{arg}: {want}: stdout: {stdout}");
            }
            let (code, stdout, stderr) =
                run_cli(&["summary", template, "--environment", env, "-p", &arg]);
            assert_eq!(code, 0, "{arg}: stderr: {stderr}");
            assert!(
                stdout.contains("F (FLOAT): 1.8446744073709552e+19"),
                "{arg}: stdout: {stdout}"
            );
        }
    }

    #[test]
    fn test_params_json_numbers_for_other_types_read_as_their_text() {
        // Only a FLOAT changes when a number stays a number: every other type
        // reads a JSON number as it reads the number's text.
        let template = number_params_template();
        let template = template.path().to_str().unwrap();
        for (args, expected) in [
            // A STRING gets the text Python's `str` gives.
            (r#"{"F": 1, "S": 2, "I": 3, "L": []}"#, "S=2 I=3"),
            (r#"{"F": 1, "S": 0.00001, "I": 3, "L": []}"#, "S=1e-05 I=3"),
            (r#"{"F": 1, "S": -0.0, "I": 3, "L": []}"#, "S=-0.0 I=3"),
            (
                r#"{"F": 1, "S": 18446744073709551615, "I": 3, "L": []}"#,
                "S=18446744073709551615 I=3",
            ),
        ] {
            let (code, stdout, stderr) = run_cli(&["run", template, "-p", args]);
            assert_eq!(code, 0, "{args}: stderr: {stderr}");
            assert!(stdout.contains(expected), "{args}: stdout: {stdout}");
        }
        // An INT given a float, or an integer outside the signed 64-bit range,
        // is refused, and the error quotes the number as written.
        for (number, quoted) in [
            ("3.0", "3.0"),
            ("1e2", "100.0"),
            ("9223372036854775808", "9223372036854775808"),
            ("-9223372036854775809", "-9.223372036854776e+18"),
        ] {
            let args = format!(r#"{{"F": 1, "S": "s", "I": {number}, "L": []}}"#);
            let (code, stdout, stderr) = run_cli(&["run", template, "-p", &args]);
            assert_ne!(code, 0, "{args}: stdout: {stdout}");
            let want = format!("Value '{quoted}' is not a valid integer or integer string.");
            assert!(
                stdout.contains(&want) || stderr.contains(&want),
                "{args}: stdout: {stdout} stderr: {stderr}"
            );
        }
    }

    #[test]
    fn test_params_string_values_keep_their_spelling() {
        // A FLOAT given as a string keeps its spelling (Template Schemas §7.5),
        // from Key=Value or as a JSON string.
        let template = number_params_template();
        let template = template.path().to_str().unwrap();
        for args in [
            vec![
                "-p",
                "F=2",
                "-p",
                "S=1e20",
                "-p",
                "I=3",
                "-p",
                "L=[2, \"1e20\"]",
            ],
            vec![
                "-p",
                r#"{"F": "2", "S": "1e20", "I": "3", "L": [2, "1e20"]}"#,
            ],
        ] {
            let mut cli_args = vec!["run", template];
            cli_args.extend(&args);
            let (code, stdout, stderr) = run_cli(&cli_args);
            assert_eq!(code, 0, "{args:?}: stderr: {stderr}");
            assert!(
                stdout.contains("F=2 S=1e20 I=3 L=[2.0, 1e20]"),
                "{args:?}: stdout: {stdout}"
            );
        }
    }

    #[test]
    fn test_params_value_with_equals() {
        // Create a template that accepts a STRING param and echoes it
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: MyParam
    type: STRING
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args: ["{{{{Param.MyParam}}}}"]
"#
        )
        .unwrap();
        let (code, stdout, stderr) =
            run_cli(&["run", f.path().to_str().unwrap(), "-p", "MyParam=One=Two"]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("One=Two"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_error_nonexistent_template() {
        let (code, _stdout, stderr) = run_cli(&["run", "some-file.json"]);
        assert_ne!(code, 0, "nonexistent file should fail");
        assert!(stderr.contains("does not exist"), "stderr: {stderr}");
    }

    #[test]
    fn test_params_yaml_file() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        writeln!(f, "J: YamlValue").unwrap();
        let file_arg = format!("file://{}", f.path().display());
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap(), "-p", &file_arg]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("YamlValue"), "stdout: {stdout}");
    }

    #[test]
    fn test_params_combination_kvp_and_file() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{"J": "FromFile"}}"#).unwrap();
        let file_arg = format!("file://{}", f.path().display());
        // Use a template with two params: J and an extra one
        let mut tmpl = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            tmpl,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: J
    type: STRING
  - name: Extra
    type: STRING
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args: ["{{{{Param.J}}}} {{{{Param.Extra}}}}"]
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tmpl.path().to_str().unwrap(),
            "-p",
            &file_arg,
            "-p",
            "Extra=ExtraVal",
        ]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("FromFile"), "stdout: {stdout}");
        assert!(stdout.contains("ExtraVal"), "stdout: {stdout}");
    }

    #[test]
    fn test_params_bad_json_file() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, "{{bad json}}").unwrap();
        let file_arg = format!("file://{}", f.path().display());
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, _stdout, stderr) =
            run_cli(&["run", template.to_str().unwrap(), "-p", &file_arg]);
        assert_ne!(code, 0, "bad JSON should fail");
        assert!(!stderr.is_empty(), "stderr: {stderr}");
    }

    #[test]
    fn test_params_non_dict_json_file() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"["not", "a", "dict"]"#).unwrap();
        let file_arg = format!("file://{}", f.path().display());
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, _stdout, stderr) =
            run_cli(&["run", template.to_str().unwrap(), "-p", &file_arg]);
        assert_ne!(code, 0, "non-dict JSON should fail");
        assert!(stderr.contains("dictionary"), "stderr: {stderr}");
    }

    #[test]
    fn test_params_directory_as_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let file_arg = format!("file://{}", dir.path().display());
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, _stdout, stderr) =
            run_cli(&["run", template.to_str().unwrap(), "-p", &file_arg]);
        assert_ne!(code, 0, "directory as param file should fail");
        assert!(!stderr.is_empty(), "stderr: {stderr}");
    }

    #[test]
    fn test_params_not_json_string() {
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, _stdout, stderr) =
            run_cli(&["run", template.to_str().unwrap(), "-p", "- not json -"]);
        assert_ne!(code, 0, "non-json non-kvp should fail");
        assert!(
            stderr.contains("not formatted correctly") || stderr.contains("format"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_params_json_array_string() {
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (code, _stdout, stderr) =
            run_cli(&["run", template.to_str().unwrap(), "-p", r#"["a", "b"]"#]);
        assert_ne!(code, 0, "JSON array string should fail");
        assert!(
            stderr.contains("not formatted correctly") || stderr.contains("format"),
            "stderr: {stderr}"
        );
    }
}

// ============================================================
// Group 9: Run with Environment Templates (test_run_with_env.py)
// ============================================================

mod run_with_env {
    use super::*;

    #[test]
    fn test_run_job_with_env_default_params() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("simple_with_j_param.yaml").to_str().unwrap(),
            "-p",
            "J=Jvalue",
            "--env",
            tdir.join("env_with_param.yaml").to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("EnvWithParam Enter DefaultForEnvParam"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("DoTask Jvalue"), "stdout: {stdout}");
        assert!(
            stdout.contains("EnvWithParam Exit DefaultForEnvParam"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_job_with_env_provide_env_param() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("simple_with_j_param.yaml").to_str().unwrap(),
            "-p",
            "J=Jvalue",
            "-p",
            "EnvParam=EnvParamValue",
            "--env",
            tdir.join("env_with_param.yaml").to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("EnvWithParam Enter EnvParamValue"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("DoTask Jvalue"), "stdout: {stdout}");
        assert!(
            stdout.contains("EnvWithParam Exit EnvParamValue"),
            "stdout: {stdout}"
        );
    }

    /// `run` and `summary` preprocess the Job Parameters with each
    /// `--environment` template attached and labelled with its path, so a
    /// conflict between two of them names each by its path, as job creation
    /// does.
    #[test]
    fn test_a_parameter_conflict_between_environments_names_each_document() {
        use std::io::Write;
        use tempfile::NamedTempFile;
        let env = |ty: &str| {
            let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
            write!(
                f,
                "specificationVersion: environment-2023-09\n\
                 parameterDefinitions: [{{name: N, type: {ty}}}]\n\
                 environment: {{name: E, variables: {{V: v}}}}\n"
            )
            .unwrap();
            f
        };
        let (a, b) = (env("INT"), env("STRING"));
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (template, a, b) = (
            template.to_str().unwrap(),
            a.path().to_str().unwrap(),
            b.path().to_str().unwrap(),
        );
        let expected = format!(
            "Compatibility error: Parameter 'N' has conflicting types: 'INT' in {a} and 'STRING' \
             in {b}"
        );
        for command in ["run", "summary"] {
            let (code, _, stderr) = run_cli(&[
                command, template, "-p", "J=j", "-p", "N=1", "--env", a, "--env", b,
            ]);
            assert_ne!(code, 0, "{command}: stderr: {stderr}");
            assert!(stderr.contains(&expected), "{command}: stderr: {stderr}");
        }
    }

    /// `run` and `summary` preprocess the Job Parameters with every
    /// `--environment` template: a value for a parameter only the first one
    /// defines and one only the second defines are both accepted.
    #[test]
    fn test_every_environment_reaches_preprocessing() {
        use std::io::Write;
        use tempfile::NamedTempFile;
        let env = |definitions: &str| {
            let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
            write!(
                f,
                "specificationVersion: environment-2023-09\n\
                 {definitions}\
                 environment: {{name: E, variables: {{V: v}}}}\n"
            )
            .unwrap();
            f
        };
        let (a, b) = (
            env("parameterDefinitions: [{name: L, type: INT}]\n"),
            env("parameterDefinitions: [{name: M, type: INT}]\n"),
        );
        let template = templates_dir().join("simple_with_j_param.yaml");
        let (template, a, b) = (
            template.to_str().unwrap(),
            a.path().to_str().unwrap(),
            b.path().to_str().unwrap(),
        );
        for command in ["run", "summary"] {
            let (code, _, stderr) = run_cli(&[
                command, template, "-p", "J=j", "-p", "L=2", "-p", "M=3", "--env", a, "--env", b,
            ]);
            assert_eq!(code, 0, "{command}: stderr: {stderr}");
        }
    }
}

// ============================================================
// Group 10: Feature Bundle 1 (test_feature_bundle_1.py)
// ============================================================

mod feature_bundle_1 {
    use super::*;

    #[test]
    fn test_python_syntax_sugar() {
        let template = templates_dir().join("feature_bundle_1_python.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("Hello from Python!"), "stdout: {stdout}");
    }

    #[test]
    fn test_bash_syntax_sugar() {
        let template = templates_dir().join("feature_bundle_1_bash.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("Hello from Bash!"), "stdout: {stdout}");
    }

    #[test]
    fn test_format_string_timeout() {
        let template = templates_dir().join("feature_bundle_1_timeout.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("Running with timeout 5s"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_format_string_amount_minmax() {
        let template = templates_dir().join("feature_bundle_1_amount_minmax.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("Amount min/max works!"), "stdout: {stdout}");
    }

    #[test]
    fn test_format_string_notify_period() {
        let template = templates_dir().join("feature_bundle_1_notify_period.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("Notify period works!"), "stdout: {stdout}");
    }

    #[test]
    fn test_extended_step_name() {
        let template = templates_dir().join("feature_bundle_1_long_name.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("Long step name works!"), "stdout: {stdout}");
    }

    #[test]
    fn test_end_of_line_lf() {
        let template = templates_dir().join("feature_bundle_1_eol_lf.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("310a 6c69 6e65 320a 6c69"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_end_of_line_crlf() {
        let template = templates_dir().join("feature_bundle_1_eol_crlf.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("310d 0a6c 696e 6532 0d0a"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_end_of_line_auto() {
        let template = templates_dir().join("feature_bundle_1_eol_auto.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        if cfg!(windows) {
            // On Windows, AUTO should produce CRLF
            assert!(
                stdout.contains("310d 0a6c 696e 6532 0d0a"),
                "stdout: {stdout}"
            );
        } else {
            // On Linux/macOS, AUTO should produce LF
            assert!(
                stdout.contains("310a 6c69 6e65 320a 6c69"),
                "stdout: {stdout}"
            );
        }
    }

    #[test]
    fn test_check_validates_extension() {
        let template = templates_dir().join("feature_bundle_1_python.yaml");
        let (code, stdout, _stderr) = run_cli(&["check", template.to_str().unwrap()]);
        assert_eq!(code, 0, "check should succeed");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }
}

// ============================================================
// Group 12: Redacted Environment Variables (test_redacted_env.py)
// ============================================================

mod redacted_env {
    use super::*;

    #[test]
    fn test_run_job_with_redacted_env() {
        let template = templates_dir().join("redacted_env.yaml");
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(stdout.contains("Setting redacted vars"), "stdout: {stdout}");
        // Verify the openjd_redacted_env protocol lines are not leaked
        assert!(
            !stdout.contains("openjd_redacted_env: SECRETVAR=SECRETVAL"),
            "should not leak protocol. stdout: {stdout}"
        );
        assert!(
            !stdout.contains("openjd_redacted_env: KEYSPACE =SECRETVAL"),
            "should not leak protocol. stdout: {stdout}"
        );
        assert!(
            !stdout.contains("openjd_redacted_env: VALSPACE= SPACEVAL"),
            "should not leak protocol. stdout: {stdout}"
        );
    }
}

// ============================================================
// Group 6: Run Command (test_run_command.py)
// ============================================================

mod run_command {
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    /// The session's own errors reach stdout, not only command output: here
    /// the "Action failed to run" error for a command that cannot start.
    #[test]
    fn test_run_prints_session_errors() {
        let command = "openjd-cli-test-no-such-command";
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: NoStart
steps:
  - name: S
    script:
      actions:
        onRun:
          command: {command}
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap()]);
        assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
        let prefix = format!("Action failed to run: Failed to start subprocess '{command}': ");
        let line = stdout
            .lines()
            .filter_map(|l| l.split_once('\t').map(|(_, msg)| msg))
            .find(|msg| msg.starts_with(&prefix));
        let Some(line) = line else {
            panic!("expected a line starting {prefix:?} in stdout: {stdout}");
        };
        // The reason after the prefix comes from the OS, except on Windows,
        // where openjd looks the command up itself.
        if cfg!(windows) {
            assert_eq!(
                line,
                format!("{prefix}Could not find executable file: {command}")
            );
        }
    }

    // --- test_do_run_success parametrized cases ---

    #[test]
    fn test_run_first_step() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "First",
            "-p",
            "J=Jvalue",
            "--run-dependencies",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("J1 Enter"), "stdout: {stdout}");
        assert!(stdout.contains("J2 Enter"), "stdout: {stdout}");
        assert!(stdout.contains("J=Jvalue"), "stdout: {stdout}");
        assert!(stdout.contains("Foo=1. Bar=Bar1"), "stdout: {stdout}");
        assert!(stdout.contains("Foo=1. Bar=Bar2"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_second_step_with_dep() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic_dependency_job.yaml").to_str().unwrap(),
            "--step",
            "Second",
            "-p",
            "J=Jvalue",
            "--run-dependencies",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("J=Jvalue Fuz=1"), "stdout: {stdout}");
        assert!(stdout.contains("J=Jvalue Fuz=2"), "stdout: {stdout}");
        // Should also run First step (dependency)
        assert!(stdout.contains("Foo=1. Bar=Bar1"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_second_step_no_dep() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic_dependency_job.yaml").to_str().unwrap(),
            "--step",
            "Second",
            "-p",
            "J=Jvalue",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("J=Jvalue Fuz=1"), "stdout: {stdout}");
        // Should NOT run First step
        assert!(
            !stdout.contains("Foo=1. Bar=Bar1"),
            "should not run dep. stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_with_one_env() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "First",
            "-p",
            "J=Jvalue",
            "--run-dependencies",
            "--environment",
            tdir.join("env_1.yaml").to_str().unwrap(),
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Env1 Enter"), "stdout: {stdout}");
        assert!(stdout.contains("Env1 Exit"), "stdout: {stdout}");
        assert!(stdout.contains("J=Jvalue"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_with_two_envs() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "First",
            "-p",
            "J=Jvalue",
            "--run-dependencies",
            "--environment",
            tdir.join("env_1.yaml").to_str().unwrap(),
            "--environment",
            tdir.join("env_2.yaml").to_str().unwrap(),
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Env1 Enter"), "stdout: {stdout}");
        assert!(stdout.contains("Env2 Enter"), "stdout: {stdout}");
        assert!(stdout.contains("Env2 Exit"), "stdout: {stdout}");
        assert!(stdout.contains("Env1 Exit"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_error_nonexistent_template() {
        let (code, _stdout, stderr) = run_cli(&["run", "some-file.json"]);
        assert_ne!(code, 0);
        assert!(stderr.contains("does not exist"), "stderr: {stderr}");
    }

    #[test]
    fn test_run_nonexistent_step() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "FakeStep",
            "-p",
            "J=Jvalue",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0);
        assert!(
            stderr.contains("No Step with name 'FakeStep'"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_preserve_option() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(
            f,
            r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "TestJob",
            "steps": [{{
                "name": "TestStep",
                "script": {{"actions": {{"onRun": {{"command": "echo", "args": ["hello"]}}}}}}
            }}]
        }}"#
        )
        .unwrap();
        // The kept directory goes in a root this test owns, so a failing
        // run leaves nothing behind.
        let root = TempDir::new().unwrap();
        let mut cmd = cli_command(&["run", f.path().to_str().unwrap(), "--preserve"]);
        cmd.env(
            if cfg!(windows) {
                "PROGRAMDATA"
            } else {
                "TMPDIR"
            },
            root.path(),
        );
        let output = cmd.output().expect("failed to execute openjd");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
        assert!(
            stdout.contains("Working directory preserved at"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_path_mapping_rules() {
        let mut template_f = NamedTempFile::with_suffix(".json").unwrap();
        let (source_format, source_path, dest_path, param_value, expected) = if cfg!(windows) {
            (
                "WINDOWS",
                r"D:\\home\\work",
                r"E:\\mnt\\work",
                r"D:\home\work",
                r"Mapped:E:\mnt\work",
            )
        } else {
            (
                "POSIX",
                "/home/test",
                "/mnt/test",
                "/home/test",
                "Mapped:/mnt/test",
            )
        };
        write!(template_f, r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "Job",
            "parameterDefinitions": [{{"name": "TestPath", "type": "PATH"}}],
            "steps": [{{
                "name": "TestStep",
                "script": {{"actions": {{"onRun": {{"command": "python", "args": ["-c", "print('Mapped:{{{{Param.TestPath}}}}')"]}}}}}}
            }}]
        }}"#).unwrap();

        let mut rules_f = NamedTempFile::with_suffix(".rules.json").unwrap();
        write!(
            rules_f,
            r#"{{
            "version": "pathmapping-1.0",
            "path_mapping_rules": [{{
                "source_path_format": "{source_format}",
                "source_path": "{source_path}",
                "destination_path": "{dest_path}"
            }}]
        }}"#
        )
        .unwrap();

        let rules_arg = format!("file://{}", rules_f.path().display());
        let param_arg = format!("TestPath={param_value}");
        let (code, stdout, stderr) = run_cli(&[
            "run",
            template_f.path().to_str().unwrap(),
            "-p",
            &param_arg,
            "--path-mapping-rules",
            &rules_arg,
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains(expected), "stdout: {stdout}");
    }

    /// RFC 0009: a Service Session gets the run's path-mapping rules, so a
    /// PATH parameter in a Service action is mapped as in a Task.
    #[test]
    fn test_run_path_mapping_rules_apply_to_a_service() {
        let mut template_f = NamedTempFile::with_suffix(".json").unwrap();
        let (source_format, source_path, dest_path, param_value, expected) = if cfg!(windows) {
            (
                "WINDOWS",
                r"D:\\home\\work",
                r"E:\\mnt\\work",
                r"D:\home\work",
                r"SvcMapped:E:\mnt\work",
            )
        } else {
            (
                "POSIX",
                "/home/test",
                "/mnt/test",
                "/home/test",
                "SvcMapped:/mnt/test",
            )
        };
        write!(template_f, r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
            "name": "Job",
            "parameterDefinitions": [{{"name": "TestPath", "type": "PATH"}}],
            "services": [{{
                "name": "S",
                "ports": [{{"name": "main"}}],
                "healthCheck": {{"type": "STDOUT"}},
                "script": {{"actions": {{"onRun": {{"command": "python", "args": ["-c", "import time; print('SvcMapped:{{{{Param.TestPath}}}}'); print('openjd_service_ready: up', flush=True); time.sleep(60)"], "cancelation": {{"mode": "TERMINATE"}}}}}}}}
            }}],
            "steps": [{{
                "name": "TestStep",
                "dependencies": [{{"service": "S"}}],
                "script": {{"actions": {{"onRun": {{"command": "python", "args": ["-c", "print('task')"]}}}}}}
            }}]
        }}"#).unwrap();

        let mut rules_f = NamedTempFile::with_suffix(".rules.json").unwrap();
        write!(
            rules_f,
            r#"{{
            "version": "pathmapping-1.0",
            "path_mapping_rules": [{{
                "source_path_format": "{source_format}",
                "source_path": "{source_path}",
                "destination_path": "{dest_path}"
            }}]
        }}"#
        )
        .unwrap();

        let rules_arg = format!("file://{}", rules_f.path().display());
        let param_arg = format!("TestPath={param_value}");
        let (code, stdout, stderr) = run_cli(&[
            "run",
            template_f.path().to_str().unwrap(),
            "-p",
            &param_arg,
            "--path-mapping-rules",
            &rules_arg,
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains(expected), "stdout: {stdout}");
    }

    /// RFC 0009 with ENV_PARAMS: a Job Environment's parameter values travel
    /// in the symbol table it is entered with (`Env.RawParam.*`, and
    /// `Env.Param.*` path-mapped by the Session), written onto the symbol
    /// table it would be entered with otherwise. Both kinds of Session that
    /// enter it keep the rest of that symbol table: `Job.Name` from its own
    /// `resolved_symtab` and the `Service.X.main.port` of the Service it
    /// lists, layered on by the caller. The Service Session of Y enters it
    /// with Y's own value of `Mode`, the Task Session with the default.
    #[test]
    fn test_run_environment_parameter_values_reach_service_and_task_sessions() {
        let (source_format, source_path, dest_path, dir, mapped) = if cfg!(windows) {
            (
                "WINDOWS",
                r"D:\home\work",
                r"E:\mnt\work",
                r"D:\home\work\data",
                r"E:\mnt\work\data",
            )
        } else {
            (
                "POSIX",
                "/home/test",
                "/mnt/test",
                "/home/test/data",
                "/mnt/test/data",
            )
        };
        let python_service = |tag: &str| {
            serde_json::json!({"onRun": {
                "command": "python",
                "args": ["-c", format!("import time; print('{tag}_UP'); print('openjd_service_ready: up', flush=True); time.sleep(60)")],
                "cancelation": {"mode": "TERMINATE"}
            }})
        };
        let template = serde_json::json!({
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["SERVICE", "ENV_PARAMS", "EXPR"],
            "name": "EnvValuesJob",
            "jobEnvironments": [{
                "name": "Uses",
                "envParameterDefinitions": [
                    {"name": "Dir", "type": "PATH", "default": dir},
                    {"name": "Mode", "type": "STRING", "default": "task"}
                ],
                "dependencies": [{"service": "X"}],
                "script": {"actions": {"onEnter": {
                    "command": "python",
                    "args": ["-c", "print('USES_ENTER', r'{{Env.Param.Mode}}', r'DIR={{Env.Param.Dir}}', r'RAW={{Env.RawParam.Dir}}', 'PORT_OK=' + str({{Service.X.main.port}} > 0), r'JOB={{Job.Name}}')"]
                }}}
            }],
            "services": [
                {
                    "name": "X",
                    "dependencies": [{"environment": "Uses", "enableIf": false}],
                    "ports": [{"name": "main"}],
                    "healthCheck": {"type": "STDOUT"},
                    "script": {"actions": python_service("X")}
                },
                {
                    "name": "Y",
                    "dependencies": [{"environment": "Uses", "parameters": {"Mode": "svc"}}],
                    "ports": [{"name": "main"}],
                    "healthCheck": {"type": "STDOUT"},
                    "script": {"actions": python_service("Y")}
                }
            ],
            "steps": [{
                "name": "Use",
                "dependencies": [{"service": "Y"}],
                "script": {"actions": {"onRun": {"command": "python", "args": ["-c", "print('TASK_RAN')"]}}}
            }]
        });
        let mut template_f = NamedTempFile::with_suffix(".json").unwrap();
        write!(template_f, "{template}").unwrap();
        let mut rules_f = NamedTempFile::with_suffix(".rules.json").unwrap();
        let rules = serde_json::json!({
            "version": "pathmapping-1.0",
            "path_mapping_rules": [{
                "source_path_format": source_format,
                "source_path": source_path,
                "destination_path": dest_path
            }]
        });
        write!(rules_f, "{rules}").unwrap();
        let rules_arg = format!("file://{}", rules_f.path().display());
        let (code, stdout, stderr) = run_cli(&[
            "run",
            template_f.path().to_str().unwrap(),
            "--path-mapping-rules",
            &rules_arg,
        ]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        for mode in ["svc", "task"] {
            let expected =
                format!("USES_ENTER {mode} DIR={mapped} RAW={dir} PORT_OK=True JOB=EnvValuesJob");
            assert!(
                stdout.contains(&expected),
                "missing {expected:?} in stdout: {stdout}"
            );
        }
        assert!(stdout.contains("TASK_RAN"), "stdout: {stdout}");
    }

    // --- Run local session tests ---

    #[test]
    fn test_run_bare_step() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("All actions completed successfully!"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_normal_step() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "NormalStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Hello, world!"), "stdout: {stdout}");
        assert!(
            stdout.contains("All actions completed successfully!"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_dependent_step_with_deps() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "DependentStep",
            "--run-dependencies",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Running step 'BareStep'"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("Running step 'DependentStep'"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("All actions completed successfully!"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_dependent_step_no_deps() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "DependentStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            !stdout.contains("Running step 'BareStep'"),
            "should not run dep. stdout: {stdout}"
        );
        assert!(stdout.contains("I am dependent!"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_extra_dependent_step() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "ExtraDependentStep",
            "--run-dependencies",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Running step 'BareStep'"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("Running step 'DependentStep'"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("Running step 'TaskParamStep'"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("Running step 'ExtraDependentStep'"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_task_param_step() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("1.Hi!"), "stdout: {stdout}");
        assert!(
            stdout.contains("All actions completed successfully!"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_bad_command() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BadCommand",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "bad command should fail");
        assert!(
            !stderr.is_empty() || !_stdout.is_empty(),
            "should have error output"
        );
    }

    #[test]
    fn test_step_dep_has_step_env() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "StepDepHasStepEnv",
            "--run-dependencies",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Running step 'NormalStep'"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("Running step 'StepDepHasStepEnv'"),
            "stdout: {stdout}"
        );
    }

    // --- Env/task failure tests (from test_do_run_success parametrized cases) ---

    #[test]
    fn test_enter_env_fails() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("simple_with_j_param.yaml").to_str().unwrap(),
            "-p",
            "J=Jvalue",
            "--environment",
            tdir.join("env_fails_enter.yaml").to_str().unwrap(),
        ]);
        assert_ne!(code, 0, "should fail when env enter fails");
        assert!(stdout.contains("EnvEnterFail Enter"), "stdout: {stdout}");
        // Should not run the task
        assert!(
            !stdout.contains("DoTask"),
            "should not run task. stdout: {stdout}"
        );
    }

    #[test]
    fn test_task_fails_still_exits_env() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("simple_with_j_param_exit_1.yaml")
                .to_str()
                .unwrap(),
            "-p",
            "J=Jvalue",
            "--environment",
            tdir.join("env_1.yaml").to_str().unwrap(),
        ]);
        assert_ne!(code, 0, "should fail when task exits 1");
        assert!(stdout.contains("Env1 Enter"), "stdout: {stdout}");
        assert!(stdout.contains("DoTask"), "stdout: {stdout}");
        assert!(stdout.contains("Env1 Exit"), "stdout: {stdout}");
    }

    #[test]
    fn test_env_exit_fails() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("simple_with_j_param.yaml").to_str().unwrap(),
            "-p",
            "J=Jvalue",
            "--environment",
            tdir.join("env_fails_exit.yaml").to_str().unwrap(),
        ]);
        // Task should still run even if env exit fails
        assert!(stdout.contains("EnvExitFail Enter"), "stdout: {stdout}");
        assert!(stdout.contains("DoTask"), "stdout: {stdout}");
        let _ = code; // exit code may vary
    }

    // --- Step let bindings ---

    #[test]
    fn test_step_let_bindings_in_step_env() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("step_let_in_step_env.yaml").to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("ENTER_VAL:21"), "stdout: {stdout}");
        assert!(stdout.contains("ENTER_LABEL:item_21"), "stdout: {stdout}");
        assert!(stdout.contains("ENV_VAL:21"), "stdout: {stdout}");
        assert!(stdout.contains("ENV_LABEL:item_21"), "stdout: {stdout}");
        assert!(stdout.contains("TASK_VAL:21"), "stdout: {stdout}");
        assert!(stdout.contains("EXIT_VAL:21"), "stdout: {stdout}");
        assert!(stdout.contains("EXIT_LABEL:item_21"), "stdout: {stdout}");
    }

    // --- Job Environments see job-level symbols ---

    #[test]
    fn test_job_env_variables_and_actions_see_job_name() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_env_job_name.yaml").to_str().unwrap(),
            "-p",
            "Tag=t2",
        ]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("ENTER:JobEnv-t2:t2"), "stdout: {stdout}");
        assert!(stdout.contains("TASK_VAR:JobEnv-t2/t2"), "stdout: {stdout}");
        assert!(stdout.contains("EXIT:JobEnv-t2:t2"), "stdout: {stdout}");
    }

    #[test]
    fn test_job_env_variable_referencing_job_name() {
        let mut f = tempfile::NamedTempFile::with_suffix(".json").unwrap();
        std::io::Write::write_all(
            &mut f,
            br#"{"specificationVersion":"jobtemplate-2023-09","extensions":["EXPR"],"name":"TJ","jobEnvironments":[{"name":"JE","variables":{"V":"{{Job.Name}}"}}],"steps":[{"name":"S","script":{"actions":{"onRun":{"command":"python","args":["-c","import os; print('V=' + os.environ['V'])"]}}}}]}"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("V=TJ"), "stdout: {stdout}");
    }

    /// A step environment's script `let` bindings that reference job
    /// parameters and a step-level binding, directly and through a chain,
    /// resolve when the environment is entered.
    #[test]
    fn test_step_env_script_let_bindings_see_params() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("step_env_script_let_param.yaml")
                .to_str()
                .unwrap(),
        ]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("ENTER_X:14|"), "stdout: {stdout}");
        assert!(stdout.contains("ENTER_Y:15|"), "stdout: {stdout}");
        assert!(stdout.contains("ENTER_Z:108|"), "stdout: {stdout}");
        assert!(stdout.contains("RAN"), "stdout: {stdout}");
    }

    #[test]
    fn test_task_timeout() {
        // Action-level timeout is enforced: the task should be killed before
        // printing EXIT_NORMAL.
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("job_sleep_exit_normal.yaml").to_str().unwrap(),
            "--step",
            "Timeout",
            "-p",
            "J=x",
        ]);
        assert!(
            stdout.contains("SLEEP"),
            "should print SLEEP. stdout: {stdout}"
        );
        assert!(
            !stdout.contains("EXIT_NORMAL"),
            "should NOT print EXIT_NORMAL (killed by timeout). stdout: {stdout}"
        );
        assert_ne!(code, 0, "task should fail due to timeout");
    }

    /// Regression test: NaN / Infinity values for a FLOAT task parameter must
    /// produce a clean error rather than panicking inside `Float64::new`.
    /// See the 2026-05-06 security review ("[LOW] Potential Panic via unwrap()
    /// on Float64::new() with NaN Input").
    #[test]
    fn test_run_task_param_float_rejects_nan_and_infinity() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: float-task-param
steps:
  - name: s1
    parameterSpace:
      taskParameterDefinitions:
        - name: MyFloat
          type: FLOAT
          range: [1.0, 2.0, 3.0]
    script:
      actions:
        onRun:
          command: python
          args: ["-c", "print('{{{{Task.Param.MyFloat}}}}')"]
"#
        )
        .unwrap();
        let path = f.path().to_str().unwrap();

        for bad in ["NaN", "inf", "-inf", "infinity"] {
            let tasks = format!(r#"[{{"MyFloat":"{bad}"}}]"#);
            let (code, _stdout, stderr) =
                run_cli(&["run", path, "--step", "s1", "--tasks", &tasks]);
            assert_ne!(
                code, 0,
                "expected non-zero exit for '{bad}', stderr: {stderr}"
            );
            // Must not be a Rust panic — check for our friendly error message.
            assert!(
                !stderr.contains("panicked"),
                "must not panic on '{bad}'; stderr: {stderr}"
            );
            assert!(
                stderr.contains("must be finite"),
                "expected 'must be finite' error for '{bad}'; stderr: {stderr}"
            );
        }
    }
}

// ============================================================
// Group 3 continued: Common Utilities — Error Cases
// ============================================================

mod common_errors {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_check_job_template_parsing_error_json() {
        let mut f = NamedTempFile::with_suffix(".template.json").unwrap();
        write!(f, r#"{{ "specificationVersion": "jobtemplate-2023-09" }}"#).unwrap();
        let (code, _stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_ne!(code, 0, "should fail validation");
        assert!(
            stderr.contains("validation") || stderr.contains("missing") || stderr.contains("error"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_check_job_template_parsing_error_yaml() {
        let mut f = NamedTempFile::with_suffix(".template.yaml").unwrap();
        writeln!(f, "specificationVersion: \"jobtemplate-2023-09\"").unwrap();
        let (code, _stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_ne!(code, 0, "should fail validation");
        assert!(
            stderr.contains("validation") || stderr.contains("missing") || stderr.contains("error"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_check_env_template_parsing_error() {
        let mut f = NamedTempFile::with_suffix(".template.yaml").unwrap();
        writeln!(f, "specificationVersion: \"environment-2023-09\"").unwrap();
        let (code, _stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_ne!(code, 0, "should fail validation");
        assert!(
            stderr.contains("validation") || stderr.contains("missing") || stderr.contains("error"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_run_extra_params_error() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, _stdout, stderr) =
            run_cli(&["run", f.path().to_str().unwrap(), "-p", "ExtraParam=value"]);
        assert_ne!(code, 0, "extra params should fail");
        assert!(
            stderr.contains("not defined") || stderr.contains("parameter"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_run_missing_required_params_error() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: Required
    type: INT
    minValue: 3
    maxValue: 8
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, _stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap()]);
        assert_ne!(code, 0, "missing params should fail");
        assert!(
            stderr.contains("missing") || stderr.contains("required") || stderr.contains("Values"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_run_invalid_param_type_error() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: Count
    type: INT
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, _stdout, stderr) =
            run_cli(&["run", f.path().to_str().unwrap(), "-p", "Count=notanumber"]);
        assert_ne!(code, 0, "invalid type should fail");
        assert!(
            stderr.contains("integer") || stderr.contains("INT") || stderr.contains("error"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_run_param_constraint_violation() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: Title
    type: STRING
    minLength: 3
  - name: Required
    type: INT
    minValue: 3
    maxValue: 8
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            f.path().to_str().unwrap(),
            "-p",
            "Title=a",
            "-p",
            "Required=5",
        ]);
        assert_ne!(code, 0, "constraint violation should fail");
        assert!(
            stderr.contains("length")
                || stderr.contains("characters")
                || stderr.contains("at least"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_run_param_file_nonexistent() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: P
    type: STRING
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            f.path().to_str().unwrap(),
            "-p",
            "file:///nonexistent/params.json",
        ]);
        assert_ne!(code, 0, "nonexistent param file should fail");
        assert!(
            stderr.to_lowercase().contains("no such file")
                || stderr.to_lowercase().contains("cannot read")
                || stderr.to_lowercase().contains("not found")
                || stderr.to_lowercase().contains("does not exist"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_run_invalid_param_format() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            f.path().to_str().unwrap(),
            "-p",
            "bad format no equals",
        ]);
        assert_ne!(code, 0, "badly formatted param should fail");
        assert!(
            stderr.contains("Invalid parameter format") || stderr.contains("not formatted"),
            "stderr: {stderr}"
        );
    }

    /// Regression test: `file://` parameter files larger than
    /// `MAX_FILE_INPUT_SIZE` must be rejected with a clear error rather
    /// than being fully read into memory.
    /// See the 2026-05-06 security review ("[LOW] Unbounded File Read via
    /// `file://` Parameter Paths").
    #[test]
    fn test_run_job_param_file_size_limit() {
        // 11 MiB sparse file — exceeds the 10 MiB cap. Uses set_len so the
        // test doesn't actually write gigabytes of data.
        let oversized = NamedTempFile::with_suffix(".json").unwrap();
        oversized
            .as_file()
            .set_len(11 * 1024 * 1024)
            .expect("set_len should succeed");
        let file_arg = format!("file://{}", oversized.path().display());

        let mut tpl = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            tpl,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();

        let (code, _stdout, stderr) =
            run_cli(&["run", tpl.path().to_str().unwrap(), "-p", &file_arg]);
        assert_ne!(code, 0, "oversized param file should be rejected");
        assert!(stderr.contains("exceeds maximum size"), "stderr: {stderr}");
    }

    /// Regression test: oversized `file://` tasks files are also rejected.
    #[test]
    fn test_run_tasks_file_size_limit() {
        let oversized = NamedTempFile::with_suffix(".json").unwrap();
        oversized
            .as_file()
            .set_len(11 * 1024 * 1024)
            .expect("set_len should succeed");
        let tasks_arg = format!("file://{}", oversized.path().display());

        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--tasks",
            &tasks_arg,
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "oversized tasks file should be rejected");
        assert!(stderr.contains("exceeds maximum size"), "stderr: {stderr}");
    }

    /// Regression test: oversized `file://` path-mapping-rules files are
    /// also rejected.
    #[test]
    fn test_run_path_mapping_rules_file_size_limit() {
        let oversized = NamedTempFile::with_suffix(".json").unwrap();
        oversized
            .as_file()
            .set_len(11 * 1024 * 1024)
            .expect("set_len should succeed");
        let rules_arg = format!("file://{}", oversized.path().display());

        let mut tpl = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            tpl,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();

        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tpl.path().to_str().unwrap(),
            "--path-mapping-rules",
            &rules_arg,
        ]);
        assert_ne!(code, 0, "oversized path-mapping file should be rejected");
        assert!(stderr.contains("exceeds maximum size"), "stderr: {stderr}");
    }

    /// A path mapping rule with a relative source path is rejected when the
    /// rules are loaded, naming the rule. The template's required parameter
    /// has no value, so a later check would report that instead.
    #[test]
    fn test_run_path_mapping_rules_relative_source_rejected() {
        let mut tpl = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            tpl,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: Required
    type: PATH
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let rules = r#"{"version": "pathmapping-1.0", "path_mapping_rules": [
            {"source_path_format": "POSIX", "source_path": "/ok", "destination_path": "/a"},
            {"source_path_format": "POSIX", "source_path": "home/user", "destination_path": "/b"}
        ]}"#;

        let (code, stdout, stderr) = run_cli(&[
            "run",
            tpl.path().to_str().unwrap(),
            "--path-mapping-rules",
            rules,
        ]);
        assert_ne!(code, 0, "relative source path should be rejected");
        assert!(
            stderr.contains(
                "Invalid path mapping rules: path mapping rule 1: source_path 'home/user' \
                 must be an absolute POSIX path, starting with '/'"
            ),
            "stderr: {stderr}"
        );
        assert!(!stdout.contains("Session start"), "stdout: {stdout}");
    }
}

// ============================================================
// Group 11: Chunked Job (test_chunked_job.py)
// ============================================================

mod chunked_job {
    use super::*;

    #[test]
    fn test_check_chunked_job_default() {
        let template = templates_dir().join("chunked_job.yaml");
        let (code, stdout, _stderr) = run_cli(&["check", template.to_str().unwrap()]);
        assert_eq!(code, 0, "check should succeed with default extensions");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_check_chunked_job_no_extensions() {
        let template = templates_dir().join("chunked_job.yaml");
        let (code, _stdout, stderr) =
            run_cli(&["check", template.to_str().unwrap(), "--extensions", ""]);
        assert_ne!(code, 0, "should fail without TASK_CHUNKING extension");
        assert!(
            stderr.contains("TASK_CHUNKING")
                || stderr.contains("extension")
                || stderr.contains("Unsupported"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_check_chunked_job_with_extension() {
        let template = templates_dir().join("chunked_job.yaml");
        let (code, stdout, _stderr) = run_cli(&[
            "check",
            template.to_str().unwrap(),
            "--extensions",
            "TASK_CHUNKING",
        ]);
        assert_eq!(code, 0, "check should succeed with TASK_CHUNKING");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_chunked_job_default_options() {
        let template = templates_dir().join("chunked_job.yaml");
        let (code, stdout, stderr) =
            run_cli(&["run", template.to_str().unwrap(), "--step", "Chunked Step"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        // Should run 4 chunks of 10 items each (1-10, 11-20, 21-30, 31-40)
        assert!(stdout.contains("1-10"), "stdout: {stdout}");
        assert!(stdout.contains("11-20"), "stdout: {stdout}");
        assert!(stdout.contains("21-30"), "stdout: {stdout}");
        assert!(stdout.contains("31-40"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_chunked_job_maximum_task_count() {
        let template = templates_dir().join("chunked_job.yaml");
        let (code, stdout, stderr) = run_cli(&[
            "run",
            template.to_str().unwrap(),
            "--step",
            "Chunked Step",
            "-p",
            "ChunkSize=3",
            "-p",
            "TargetRuntime=0",
            "--maximum-tasks",
            "3",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        // Should only run 3 chunks
        assert!(stdout.contains("Chunks run: 3"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_chunked_job_adaptive_chunking() {
        let template = templates_dir().join("chunked_job.yaml");
        let (code, stdout, stderr) = run_cli(&[
            "run",
            template.to_str().unwrap(),
            "--step",
            "Chunked Step",
            "-p",
            "ChunkSize=1",
            "-p",
            "TargetRuntime=10000",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        // With TargetRuntime very high and ChunkSize=1, adaptive chunking should
        // produce first chunk of 1 item, then remainder in second chunk
        assert!(stdout.contains("1"), "stdout: {stdout}");
        assert!(stdout.contains("2-40"), "stdout: {stdout}");
    }

    /// A one-step template with one CHUNK[INT] parameter `Item`, whose task
    /// does nothing; `chunks` is the YAML body of its `chunks` field.
    fn write_chunk_template(dir: &std::path::Path, range: &str, chunks: &str) -> PathBuf {
        let template = dir.join("chunks.yaml");
        std::fs::write(
            &template,
            format!(
                r#"specificationVersion: 'jobtemplate-2023-09'
extensions: [TASK_CHUNKING]
name: Chunks
steps:
- name: S
  parameterSpace:
    taskParameterDefinitions:
    - name: Item
      type: CHUNK[INT]
      range: "{range}"
      chunks: {{{chunks}}}
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "pass"]
"#
            ),
        )
        .unwrap();
        template
    }

    /// `run_cli`, failing if the CLI has not exited within `limit`. A CLI that
    /// lists the values of a huge range runs out of memory or never finishes;
    /// the limit turns the second into a failure.
    fn run_cli_within(args: &[&str], limit: std::time::Duration) -> (i32, String, String) {
        let mut child = cli_command(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to execute openjd");
        // Drain both pipes while waiting, so a CLI that writes more than a
        // pipe buffer holds is not mistaken for one that does not finish.
        let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut text = String::new();
                if let Some(mut pipe) = pipe {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut text);
                }
                text
            })
        };
        let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
        let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
        let started = std::time::Instant::now();
        while child.try_wait().expect("try_wait").is_none() {
            if started.elapsed() > limit {
                kill_tree(&mut child);
                panic!(
                    "openjd {args:?} did not finish within {limit:?}: is it expanding the values?"
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let status = child.wait().expect("wait");
        (
            status.code().unwrap_or(-1),
            stdout.join().expect("stdout reader"),
            stderr.join().expect("stderr reader"),
        )
    }

    #[test]
    fn test_run_adaptive_chunk_size_beyond_usize_takes_the_rest() {
        // A huge targetRuntimeSeconds over a quick task makes the adaptive
        // chunk size saturate at usize::MAX, which the next chunk's end used
        // to overflow on. The next chunk is all the values that remain.
        let dir = tempfile::TempDir::new().unwrap();
        let template = write_chunk_template(
            dir.path(),
            "1-10",
            "defaultTaskCount: 1, targetRuntimeSeconds: 9223372036854775807, \
             rangeConstraint: NONCONTIGUOUS",
        );
        let (code, stdout, stderr) = run_cli_within(
            &["run", template.to_str().unwrap()],
            std::time::Duration::from_secs(120),
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("Item(CHUNK[INT]) = 1\n"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("Item(CHUNK[INT]) = 2-10\n"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_chunks_of_huge_ranges_are_built_without_listing_values() {
        // Each case lists a trillion values (or walks half a trillion
        // intervals) if any chunking path expands the range.
        let dir = tempfile::TempDir::new().unwrap();
        let limit = std::time::Duration::from_secs(60);
        for (range, chunks, extra, want) in [
            (
                "1-1000000000000",
                "defaultTaskCount: 500000000000, rangeConstraint: NONCONTIGUOUS",
                vec!["--maximum-tasks", "1"],
                "Item(CHUNK[INT]) = 1-500000000000\n",
            ),
            (
                "1-1000000000000",
                "defaultTaskCount: 2, targetRuntimeSeconds: 1, rangeConstraint: NONCONTIGUOUS",
                vec!["--maximum-tasks", "1"],
                "Item(CHUNK[INT]) = 1,2\n",
            ),
            (
                "1-1000000000000",
                "defaultTaskCount: 2, targetRuntimeSeconds: 1, rangeConstraint: CONTIGUOUS",
                vec!["--maximum-tasks", "1"],
                "Item(CHUNK[INT]) = 1-2\n",
            ),
            (
                "1-1000000000000:2",
                "defaultTaskCount: 1, rangeConstraint: CONTIGUOUS",
                vec!["--maximum-tasks", "1"],
                "Item(CHUNK[INT]) = 1-1\n",
            ),
            (
                "1-1000000000000:2",
                "defaultTaskCount: 1, rangeConstraint: CONTIGUOUS",
                vec!["-t", "Item=999999999999-999999999999"],
                "Item = 999999999999-999999999999\n",
            ),
        ] {
            let template = write_chunk_template(dir.path(), range, chunks);
            let mut args = vec!["run", template.to_str().unwrap()];
            args.extend(extra);
            let (code, stdout, stderr) = run_cli_within(&args, limit);
            assert_eq!(
                code, 0,
                "{range} {chunks}\nstdout: {stdout}\nstderr: {stderr}"
            );
            assert!(
                stdout.contains(want),
                "{range} {chunks}: want {want:?}, stdout: {stdout}"
            );
        }

        // `summary` counts a stepped range's contiguous chunks: one per value.
        let template = write_chunk_template(
            dir.path(),
            "1-1000000000000:2",
            "defaultTaskCount: 1, rangeConstraint: CONTIGUOUS",
        );
        let (code, stdout, stderr) =
            run_cli_within(&["summary", template.to_str().unwrap()], limit);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("500000000000"), "stdout: {stdout}");
    }

    #[test]
    fn test_contiguous_chunk_task_param_written_n_dash_m() {
        // A CONTIGUOUS chunk is always written <N>-<M> (Template Schemas
        // §3.4.1.5), including one given with --task-param; a
        // NONCONTIGUOUS one is written in canonical form.
        let dir = tempfile::TempDir::new().unwrap();
        for (constraint, value, want) in [
            ("CONTIGUOUS", "5-6", "P:[5-6] R:[5-6]"),
            ("NONCONTIGUOUS", "5-6", "P:[5,6] R:[5,6]"),
        ] {
            let template = dir.path().join(format!("{constraint}.yaml"));
            std::fs::write(
                &template,
                format!(
                    r#"specificationVersion: 'jobtemplate-2023-09'
extensions: [TASK_CHUNKING]
name: Chunk Form
steps:
- name: S
  parameterSpace:
    taskParameterDefinitions:
    - name: Frame
      type: CHUNK[INT]
      range: "1-10"
      chunks:
        defaultTaskCount: 2
        rangeConstraint: {constraint}
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "print('P:[{{{{Task.Param.Frame}}}}] R:[{{{{Task.RawParam.Frame}}}}]')"]
"#
                ),
            )
            .unwrap();
            let task_param = format!("Frame={value}");
            let (code, stdout, stderr) = run_cli(&[
                "run",
                template.to_str().unwrap(),
                "--step",
                "S",
                "-t",
                &task_param,
            ]);
            assert_eq!(code, 0, "{constraint} {value} stderr: {stderr}");
            assert!(
                stdout.contains(want),
                "{constraint} {value}: want {want}, stdout: {stdout}"
            );
        }
    }

    #[test]
    fn test_chunked_job_bad_task_param_out_of_range() {
        // Item=0 is outside the 1-40 range — the CLI now validates task param
        // values against the parameter space range.
        let template = templates_dir().join("chunked_job.yaml");
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            template.to_str().unwrap(),
            "--step",
            "Chunked Step",
            "-t",
            "Item=0",
        ]);
        assert_ne!(code, 0, "should reject out-of-range task param value");
        assert!(
            stderr.contains("not in the parameter space") || stderr.contains("not a valid chunk"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_chunked_job_bad_task_param_not_range_expr() {
        // "1;2" is not a valid range expression — the CLI rejects it at parse time
        let template = templates_dir().join("chunked_job.yaml");
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            template.to_str().unwrap(),
            "--step",
            "Chunked Step",
            "-t",
            "Item=1;2",
        ]);
        assert_ne!(code, 0, "task should fail with invalid range expression");
        assert!(
            stderr.contains("invalid range expression"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_chunked_job_bad_task_param_interval_out_of_range() {
        // Item=30-41 extends beyond the 1-40 range — the CLI now validates
        // task param values against the parameter space range.
        let template = templates_dir().join("chunked_job.yaml");
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            template.to_str().unwrap(),
            "--step",
            "Chunked Step",
            "-t",
            "Item=30-41",
        ]);
        assert_ne!(
            code, 0,
            "should reject out-of-range interval task param values"
        );
        assert!(
            stderr.contains("not in the parameter space")
                || stderr.contains("not a valid chunk")
                || stderr.contains("not a subset"),
            "stderr: {stderr}"
        );
    }
}

// ============================================================
// Group 7: Context-Aware Help (test_help_formatter.py + TestContextAwareHelp)
// ============================================================

mod context_aware_help {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_help_with_yaml_template() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "-h",
        ]);
        assert_eq!(code, 0);
        assert!(stdout.contains("Job: my-job"), "stdout: {stdout}");
        assert!(
            stdout.contains("Job Parameters (-p/--job-param PARAM_NAME=VALUE):"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("Message (STRING)"), "stdout: {stdout}");
        assert!(
            stdout.contains("[default: 'Hello, world!']"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_help_with_long_flag() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) =
            run_cli(&["run", tdir.join("basic.yaml").to_str().unwrap(), "--help"]);
        assert_eq!(code, 0);
        assert!(stdout.contains("Job: Job"), "stdout: {stdout}");
        assert!(stdout.contains("J (STRING)"), "stdout: {stdout}");
        assert!(stdout.contains("[required]"), "stdout: {stdout}");
    }

    #[test]
    fn test_help_with_description() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(
            f,
            r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "TestJob",
            "description": "This is a test job with a description",
            "steps": [{{
                "name": "TestStep",
                "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}
            }}]
        }}"#
        )
        .unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_eq!(code, 0);
        assert!(stdout.contains("Job: TestJob"), "stdout: {stdout}");
        assert!(
            stdout.contains("This is a test job with a description"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_help_shows_a_list_default_as_its_json_text() {
        // A list default displays as the JSON text `-p` accepts. A LIST[FLOAT] item
        // written as a numeric string keeps its spelling as a JSON string.
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(
            f,
            r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "extensions": ["EXPR"],
            "name": "ListDefaults",
            "parameterDefinitions": [
                {{"name": "LF", "type": "LIST[FLOAT]", "default": [1.50, " 2.50"]}},
                {{"name": "LI", "type": "LIST[INT]", "default": [" 1", 2]}}
            ],
            "steps": [{{"name": "S", "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}}}]
        }}"#
        )
        .unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "--help"]);
        assert_eq!(code, 0);
        assert!(
            stdout.contains(r#"LF (LIST[FLOAT]) [default: [1.5,"2.50"]]"#),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("LI (LIST[INT]) [default: [1,2]]"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_help_with_multiple_parameters() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "MultiParamJob",
            "parameterDefinitions": [
                {{"name": "StringParam", "type": "STRING", "default": "hello", "description": "A string parameter"}},
                {{"name": "IntParam", "type": "INT", "minValue": 1, "maxValue": 10}},
                {{"name": "FloatParam", "type": "FLOAT", "default": 3.14}},
                {{"name": "PathParam", "type": "PATH"}}
            ],
            "steps": [{{
                "name": "TestStep",
                "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}
            }}]
        }}"#).unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "--help"]);
        assert_eq!(code, 0);
        assert!(
            stdout.contains("StringParam (STRING) [default: 'hello']"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("A string parameter"), "stdout: {stdout}");
        assert!(
            stdout.contains("IntParam (INT) [required]"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("range: 1 to 10"), "stdout: {stdout}");
        assert!(
            stdout.contains("FloatParam (FLOAT) [default: 3.14]"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("PathParam (PATH) [required]"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_help_writes_float_numbers_as_repr() {
        // A FLOAT default and range given as numbers are written as a float
        // value is, CPython's `repr`; a default given as a string keeps its
        // spelling.
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: FloatHelp
parameterDefinitions:
  - {{name: A, type: FLOAT, default: 2, minValue: 0, maxValue: 1e20}}
  - {{name: B, type: FLOAT, default: "2.50", minValue: 0.00001}}
  - {{name: C, type: FLOAT, maxValue: 1}}
steps:
  - name: s
    script: {{actions: {{onRun: {{command: echo}}}}}}
"#
        )
        .unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "--help"]);
        assert_eq!(code, 0);
        for want in [
            "A (FLOAT) [default: 2.0] (range: 0.0 to 1e+20)",
            "B (FLOAT) [default: 2.50] (minimum: 1e-05)",
            "C (FLOAT) [required] (maximum: 1.0)",
        ] {
            assert!(stdout.contains(want), "{want}: stdout: {stdout}");
        }
    }

    #[test]
    fn test_help_includes_standard_options() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) =
            run_cli(&["run", tdir.join("basic.yaml").to_str().unwrap(), "-h"]);
        assert_eq!(code, 0);
        assert!(stdout.contains("Standard Options:"), "stdout: {stdout}");
        assert!(stdout.contains("--job-param"), "stdout: {stdout}");
        assert!(stdout.contains("--environment"), "stdout: {stdout}");
        assert!(stdout.contains("--verbose"), "stdout: {stdout}");
        assert!(
            stdout.contains("leave out template to list all options"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_help_without_template_shows_standard_help() {
        let (code, stdout, _stderr) = run_cli(&["run", "--help"]);
        assert_eq!(code, 0);
        assert!(
            !stdout.contains("Job:"),
            "should not show job info. stdout: {stdout}"
        );
        assert!(
            !stdout.contains("Job Parameters"),
            "should not show params. stdout: {stdout}"
        );
    }

    /// RFC 0009 §Security Considerations: `openjd run --help` says who can
    /// reach a Service, and so does the template help of a template with
    /// Services, but not of one without.
    #[test]
    fn test_help_says_any_local_user_can_reach_a_service() {
        let note = "Services (SERVICE extension): openjd run gives each Service the loopback \
                    address (127.0.0.1) to bind and adds no authentication, so any user or \
                    process on this host can connect to a Service's ports while it runs, and a \
                    Service that binds another address may be reachable from other hosts.";
        let (code, stdout, _stderr) = run_cli(&["run", "--help"]);
        assert_eq!(code, 0);
        assert!(stdout.contains(note), "stdout: {stdout}");
        let (code, stdout, _stderr) = run_cli(&["run", "-h"]);
        assert_eq!(code, 0);
        assert!(stdout.contains(note), "stdout: {stdout}");

        let mut f = NamedTempFile::with_suffix(".template.yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: WithService
services:
  - name: S
    ports: [{{ name: main }}]
    script: {{ actions: {{ onRun: {{ command: serve }} }} }}
steps:
  - name: A
    dependencies: [{{ service: S }}]
    script: {{ actions: {{ onRun: {{ command: echo }} }} }}
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap(), "--help"]);
        assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
        assert!(stdout.contains(note), "stdout: {stdout}");

        // A template that only requires a Service runs one too.
        let mut requiring = NamedTempFile::with_suffix(".template.yaml").unwrap();
        write!(
            requiring,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: RequiresService
externalServices:
  - {{ name: S, ports: [{{ name: main }}] }}
steps:
  - name: A
    dependencies: [{{ service: S }}]
    script: {{ actions: {{ onRun: {{ command: echo }} }} }}
"#
        )
        .unwrap();
        let (code, stdout, stderr) =
            run_cli(&["run", requiring.path().to_str().unwrap(), "--help"]);
        assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
        assert!(stdout.contains(note), "stdout: {stdout}");

        let mut plain = NamedTempFile::with_suffix(".template.yaml").unwrap();
        write!(
            plain,
            r#"specificationVersion: jobtemplate-2023-09
name: Plain
steps:
  - name: A
    script: {{ actions: {{ onRun: {{ command: echo }} }} }}
"#
        )
        .unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", plain.path().to_str().unwrap(), "--help"]);
        assert_eq!(code, 0, "stdout: {stdout}");
        assert!(!stdout.contains(note), "stdout: {stdout}");
    }

    #[test]
    fn test_help_with_nonexistent_template() {
        let (code, _stdout, stderr) = run_cli(&["run", "nonexistent_template.json", "-h"]);
        assert_ne!(code, 0);
        assert!(stderr.contains("Error:"), "stderr: {stderr}");
        assert!(
            stderr.contains("not found") || stderr.contains("does not exist"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_help_with_invalid_json_template() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, "{{invalid json content").unwrap();
        let (code, _stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_ne!(code, 0);
        assert!(stderr.contains("Error:"), "stderr: {stderr}");
    }

    #[test]
    fn test_help_with_schema_validation_failure() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{ "specificationVersion": "jobtemplate-2023-09" }}"#).unwrap();
        let (code, _stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_ne!(code, 0);
        assert!(stderr.contains("Error:"), "stderr: {stderr}");
        assert!(
            stderr.contains("Invalid job template") || stderr.contains("validation"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_help_error_messages_are_user_friendly() {
        let (code, _stdout, stderr) = run_cli(&["run", "does_not_exist.json", "--help"]);
        assert_ne!(code, 0);
        assert!(stderr.contains("Error:"), "stderr: {stderr}");
        assert!(
            !stderr.contains("Traceback"),
            "should not show traceback. stderr: {stderr}"
        );
        assert!(
            !stderr.contains("panicked"),
            "should not show panic. stderr: {stderr}"
        );
    }

    #[test]
    fn test_help_with_constraints() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "constraint-job",
            "description": "Job with various constraints",
            "parameterDefinitions": [
                {{"name": "Environment", "type": "STRING", "default": "dev", "allowedValues": ["dev", "staging", "prod"]}},
                {{"name": "Ratio", "type": "FLOAT", "default": 0.5, "minValue": 0.0, "maxValue": 1.0}},
                {{"name": "Username", "type": "STRING", "default": "user", "minLength": 3, "maxLength": 20}}
            ],
            "steps": [{{
                "name": "Step1",
                "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}
            }}]
        }}"#).unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_eq!(code, 0);
        assert!(
            stdout.contains("Environment (STRING) [default: 'dev']"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("allowed: 'dev', 'staging', 'prod'"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("Ratio (FLOAT) [default: 0.5]"),
            "stdout: {stdout}"
        );
        // Written as a float value is (specs/cli/help.md).
        assert!(stdout.contains("range: 0.0 to 1.0"), "stdout: {stdout}");
        assert!(
            stdout.contains("Username (STRING) [default: 'user']"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("length: 3 to 20 characters"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_normal_execution_unaffected() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("simple_with_j_param.yaml").to_str().unwrap(),
            "-p",
            "J=TestValue",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0);
        assert!(stdout.contains("DoTask"), "stdout: {stdout}");
        assert!(
            !stdout.contains("Job Parameters"),
            "should not show help. stdout: {stdout}"
        );
    }

    #[test]
    fn test_no_params_template_no_params_section() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(
            f,
            r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "no-params-job",
            "description": "A job without parameters",
            "steps": [{{
                "name": "Step1",
                "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}
            }}]
        }}"#
        )
        .unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_eq!(code, 0);
        assert!(stdout.contains("Job: no-params-job"), "stdout: {stdout}");
        assert!(
            stdout.contains("A job without parameters"),
            "stdout: {stdout}"
        );
        assert!(
            !stdout.contains("Job Parameters"),
            "should not show params section. stdout: {stdout}"
        );
        assert!(stdout.contains("Standard Options:"), "stdout: {stdout}");
    }

    #[test]
    fn test_job_info_before_standard_options() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "-h",
        ]);
        assert_eq!(code, 0);
        let job_idx = stdout.find("Job: my-job").unwrap();
        let params_idx = stdout.find("Job Parameters").unwrap();
        let options_idx = stdout.find("Standard Options:").unwrap();
        assert!(job_idx < params_idx, "job name should come before params");
        assert!(
            params_idx < options_idx,
            "params should come before standard options"
        );
    }

    /// specs/cli/help.md "Standard Options Block": the block is the same for every
    /// template, so a template without SERVICE also describes `--environment`
    /// as giving Environments and Services.
    #[test]
    fn test_standard_options_block_names_environments_and_services() {
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "-h",
        ]);
        assert_eq!(code, 0);
        assert!(
            stdout.ends_with(
                "\nStandard Options:\n\
                 \x20 -p, --job-param <KEY=VALUE>  Job parameters (Key=Value, file://path, or inline JSON)\n\
                 \x20 --environment <PATH>       Environment template files (Environments and Services)\n\
                 \x20 --verbose                  Enable verbose logging\n\
                 \x20 -h, --help                 Print help (leave out template to list all options)\n"
            ),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_help_with_invalid_yaml_template() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(f, "invalid: yaml: content: [unclosed").unwrap();
        let (code, _stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_ne!(code, 0);
        assert!(stderr.contains("Error"), "stderr: {stderr}");
    }

    #[test]
    fn test_required_vs_optional_parameters() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(
            f,
            r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "ReqOptTest",
            "parameterDefinitions": [
                {{"name": "RequiredParam", "type": "STRING"}},
                {{"name": "OptionalParam", "type": "STRING", "default": "default_value"}},
                {{"name": "Count", "type": "INT", "default": 0}},
                {{"name": "Message", "type": "STRING", "default": ""}}
            ],
            "steps": [{{"name": "S1", "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}}}]
        }}"#
        )
        .unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_eq!(code, 0);
        assert!(stdout.contains("RequiredParam"), "stdout: {stdout}");
        assert!(stdout.contains("[required]"), "stdout: {stdout}");
        assert!(stdout.contains("OptionalParam"), "stdout: {stdout}");
        assert!(stdout.contains("default_value"), "stdout: {stdout}");
        assert!(stdout.contains("Count"), "stdout: {stdout}");
        assert!(
            stdout.contains("[default: 0]"),
            "Count with default=0 should show as default. stdout: {stdout}"
        );
        assert!(stdout.contains("Message"), "stdout: {stdout}");
        assert!(
            stdout.contains("[default: '']"),
            "Message with default='' should show as default. stdout: {stdout}"
        );
    }

    #[test]
    fn test_string_parameter_with_multiline_default() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "MultilineTest",
            "parameterDefinitions": [
                {{"name": "Script", "type": "STRING", "default": "echo 'Hello'\necho 'World'\nls -la", "description": "A bash script to run"}}
            ],
            "steps": [{{"name": "S1", "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}}}]
        }}"#).unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_eq!(code, 0);
        assert!(stdout.contains("Script"), "stdout: {stdout}");
        assert!(stdout.contains("A bash script to run"), "stdout: {stdout}");
        assert!(stdout.contains("echo 'Hello'"), "stdout: {stdout}");
        assert!(stdout.contains("echo 'World'"), "stdout: {stdout}");
        assert!(stdout.contains("ls -la"), "stdout: {stdout}");
    }

    #[test]
    fn test_path_parameter_with_multiline_default() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "PathMultilineTest",
            "parameterDefinitions": [
                {{"name": "ConfigFile", "type": "PATH", "default": "/path/to/file1\n/path/to/file2"}}
            ],
            "steps": [{{"name": "S1", "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}}}]
        }}"#).unwrap();
        let (code, stdout, _stderr) = run_cli(&["run", f.path().to_str().unwrap(), "-h"]);
        assert_eq!(code, 0);
        assert!(stdout.contains("ConfigFile"), "stdout: {stdout}");
        assert!(stdout.contains("/path/to/file1"), "stdout: {stdout}");
        assert!(stdout.contains("/path/to/file2"), "stdout: {stdout}");
    }

    #[test]
    fn test_missing_parameters_shows_help() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"{{
            "specificationVersion": "jobtemplate-2023-09",
            "name": "TestJob",
            "description": "A test job with required parameters",
            "parameterDefinitions": [
                {{"name": "RequiredParam1", "type": "STRING", "description": "First required parameter"}},
                {{"name": "RequiredParam2", "type": "INT", "description": "Second required parameter"}}
            ],
            "steps": [{{"name": "S", "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}}}}]
        }}"#).unwrap();
        let (code, stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap()]);
        assert_ne!(code, 0, "should fail with missing params");
        let output = format!("{stdout}{stderr}");
        // Should show the missing params error
        assert!(
            output.contains("missing") || output.contains("Missing"),
            "should mention missing params. output: {output}"
        );
        // Should also show context-aware help with job info
        assert!(
            output.contains("Job: TestJob"),
            "should show job name. output: {output}"
        );
        assert!(
            output.contains("A test job with required parameters"),
            "should show job description. output: {output}"
        );
        assert!(
            output.contains("Job Parameters"),
            "should show parameters section. output: {output}"
        );
        assert!(
            output.contains("RequiredParam1")
                && output.contains("STRING")
                && output.contains("[required]"),
            "should show RequiredParam1 info. output: {output}"
        );
        assert!(
            output.contains("First required parameter"),
            "should show param1 description. output: {output}"
        );
        assert!(
            output.contains("RequiredParam2")
                && output.contains("INT")
                && output.contains("[required]"),
            "should show RequiredParam2 info. output: {output}"
        );
        assert!(
            output.contains("Second required parameter"),
            "should show param2 description. output: {output}"
        );
    }
}

// ============================================================
// Group 9 continued: EXPR extension in env
// ============================================================

mod run_with_env_expr {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_run_job_with_env_expr_extension() {
        let mut job_f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            job_f,
            r#"specificationVersion: jobtemplate-2023-09
name: TestJob
extensions:
  - FEATURE_BUNDLE_1
steps:
  - name: TestStep
    bash:
      script: echo "Task ran"
"#
        )
        .unwrap();

        let mut env_f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            env_f,
            r#"specificationVersion: environment-2023-09
extensions:
  - EXPR
environment:
  name: ExprEnv
  script:
    actions:
      onEnter:
        command: echo
        args:
          - "Enter {{{{ 1 + 2 }}}}"
      onExit:
        command: echo
        args:
          - "Exit"
"#
        )
        .unwrap();

        let (code, stdout, stderr) = run_cli(&[
            "run",
            job_f.path().to_str().unwrap(),
            "--environment",
            env_f.path().to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Enter 3"),
            "EXPR should evaluate. stdout: {stdout}"
        );
    }
}

mod new_cli_options {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_run_task_param_explicit() {
        // --task-param should run a single task with explicit values
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--task-param",
            "TaskNumber=1",
            "--task-param",
            "TaskMessage=Hi!",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Running Task"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_tasks_inline_json() {
        // --tasks with inline JSON array
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--tasks",
            r#"[{"TaskNumber": "1", "TaskMessage": "Hi!"}]"#,
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Running Task"), "stdout: {stdout}");
    }

    /// `Task.RawParam.<name>` of a PATH task parameter is a string when the
    /// value comes from `--task-param` or `--tasks`, as `openjd check` types
    /// it and as it is when the CLI computes the tasks itself. The value has
    /// no separator, so the host's path format writes it the same on every
    /// host.
    #[test]
    fn test_run_task_param_path_raw_param_is_a_string() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: raw-path
steps:
  - name: s1
    parameterSpace:
      taskParameterDefinitions:
        - {{name: P, type: PATH, range: ["a.b"]}}
    script:
      actions:
        onRun:
          command: echo
          args: ["RAW={{{{ Task.RawParam.P.upper() }}}}"]
"#
        )
        .unwrap();
        let path = f.path().to_str().unwrap();
        let (code, _stdout, stderr) = run_cli(&["check", path]);
        assert_eq!(code, 0, "check stderr: {stderr}");
        for args in [
            vec!["--task-param", "P=a.b"],
            vec!["--tasks", r#"[{"P": "a.b"}]"#],
            vec![],
        ] {
            let mut cmd = vec!["run", path, "--step", "s1"];
            cmd.extend(args.iter().copied());
            let (code, stdout, stderr) = run_cli(&cmd);
            assert_eq!(code, 0, "{args:?}: stdout: {stdout} stderr: {stderr}");
            assert!(stdout.contains("RAW=A.B"), "{args:?}: stdout: {stdout}");
        }
    }

    #[test]
    fn test_run_verbose_flag() {
        // --verbose should be accepted without error
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--verbose",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
    }

    #[test]
    fn test_run_timestamp_format_utc() {
        // A non-UTC zone, so printing local time instead of UTC would fail.
        assert_wall_clock_timestamps("utc", "<+0545>-5:45", 0, true);
    }

    #[test]
    fn test_run_timestamp_format_local() {
        // POSIX rule for a fixed UTC+05:45 zone, which jiff resolves from
        // `TZ` on every platform without a time zone database. Printing UTC
        // instead of local time would fall outside the run.
        assert_wall_clock_timestamps("local", "<+0545>-5:45", 5 * 3600 + 45 * 60, false);
    }

    #[test]
    fn test_run_output_json() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--output",
            "json",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains(r#""status": "success""#),
            "Expected JSON output, stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_output_yaml() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--output",
            "yaml",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("status: success"), "stdout: {stdout}");
        assert!(stdout.contains("job_name:"), "stdout: {stdout}");
        assert!(stdout.contains("duration:"), "stdout: {stdout}");
        assert!(stdout.contains("chunks_run: 1"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_auto_select_single_step() {
        // Job with one step should auto-select it without --step
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: SingleStepJob
steps:
  - name: OnlyStep
    script:
      actions:
        onRun:
          command: echo
          args: ["auto-selected"]
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("auto-selected"), "stdout: {stdout}");
    }

    #[test]
    fn test_run_task_param_conflicts_with_maximum_tasks() {
        let tdir = templates_dir();
        let (code, _stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--task-param",
            "TaskNumber=1",
            "--maximum-tasks",
            "5",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "conflicting options should fail");
    }

    #[test]
    fn test_run_inline_json_params() {
        // -p with inline JSON
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: Greeting
    type: STRING
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args: ["{{{{Param.Greeting}}}}"]
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            f.path().to_str().unwrap(),
            "-p",
            r#"{"Greeting": "HelloJSON"}"#,
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("HelloJSON"), "stdout: {stdout}");
    }

    /// The text after `prefix` on the first stdout line that contains it.
    fn value_after<'a>(stdout: &'a str, prefix: &str) -> &'a str {
        let line = stdout
            .lines()
            .find(|l| l.contains(prefix))
            .unwrap_or_else(|| panic!("no line with {prefix:?}, stdout: {stdout}"));
        line.split_once(prefix).unwrap().1.trim()
    }

    /// Step `S` of the `--preserve` jobs: it writes `marker.txt` in the
    /// Session working directory, prints the path of its embedded file `F`
    /// as `EMBEDDED=<path>`, and exits with `EXIT`.
    const PRESERVE_STEP_S: &str = r#"- name: S
  script:
    embeddedFiles:
    - name: F
      type: TEXT
      data: kept
    actions:
      onRun:
        command: python
        args:
        - -c
        - "import sys; open(r'{{Session.WorkingDirectory}}/marker.txt', 'w').write('x'); print('EMBEDDED=' + r'{{Task.File.F}}'); sys.exit(EXIT)"
"#;

    /// Run the job whose steps are `steps` with `--preserve` and `extra`
    /// arguments. The Session root is a temporary directory (`TMPDIR` on
    /// POSIX, `PROGRAMDATA` on Windows), returned so nothing is left behind.
    /// Returns the exit code, stdout and the printed working directory,
    /// after checking that directory lies under that root.
    fn run_preserved(steps: &str, extra: &[&str]) -> (i32, String, PathBuf, tempfile::TempDir) {
        let root = tempfile::TempDir::new().unwrap();
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        let template =
            format!("specificationVersion: jobtemplate-2023-09\nname: Preserve\nsteps:\n{steps}");
        f.write_all(template.as_bytes()).unwrap();
        let mut args = vec!["run", f.path().to_str().unwrap(), "--preserve"];
        args.extend_from_slice(extra);
        let mut cmd = cli_command(&args);
        if cfg!(windows) {
            cmd.env("PROGRAMDATA", root.path());
        } else {
            cmd.env("TMPDIR", root.path());
        }
        let output = cmd.output().expect("failed to execute openjd");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let code = output.status.code().unwrap_or(-1);
        let prefix = "Working directory preserved at: ";
        let printed: Vec<&str> = stdout
            .lines()
            .filter_map(|l| l.strip_prefix(prefix))
            .collect();
        assert_eq!(
            printed.len(),
            1,
            "want one {prefix:?} line, stdout: {stdout}, stderr: {stderr}"
        );
        let dir = PathBuf::from(printed[0].trim());
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        assert!(
            dir.starts_with(root.path()) || dir.starts_with(&canonical_root),
            "{} is not under the session root {}, stdout: {stdout}, stderr: {stderr}",
            dir.display(),
            root.path().display()
        );
        (code, stdout, dir, root)
    }

    /// `--preserve` keeps the working directory it prints, with the file a
    /// Task wrote there and the Task's embedded file, on each way a run ends:
    /// success, a failed Task, and an error after Step `S` ran but before the
    /// summary (Step `B`'s Task parameter value is out of range).
    #[test]
    fn test_run_preserve_keeps_working_dir() {
        let step_b = r#"- name: B
  dependencies: [{dependsOn: S}]
  parameterSpace:
    taskParameterDefinitions: [{name: T, type: INT, range: "1-2"}]
  script: {actions: {onRun: {command: python, args: ["-c", "print('B')"]}}}
"#;
        let error_steps = format!("{}{step_b}", PRESERVE_STEP_S.replace("EXIT", "0"));
        let cases: [(&str, String, &[&str], i32); 3] = [
            ("success", PRESERVE_STEP_S.replace("EXIT", "0"), &[], 0),
            ("failed task", PRESERVE_STEP_S.replace("EXIT", "1"), &[], 1),
            (
                "error before summary",
                error_steps,
                &["--step", "B", "--run-dependencies", "--task-param", "T=9"],
                1,
            ),
        ];
        for (case, steps, extra, want_code) in cases {
            let (code, stdout, dir, _root) = run_preserved(&steps, extra);
            assert_eq!(code, want_code, "{case}: stdout: {stdout}");
            assert!(dir.is_dir(), "{case}: preserved {} is gone", dir.display());
            assert!(
                dir.join("marker.txt").is_file(),
                "{case}: marker.txt is gone from {}",
                dir.display()
            );
            let embedded = PathBuf::from(value_after(&stdout, "EMBEDDED="));
            assert!(
                embedded.starts_with(&dir),
                "{case}: {} is not in {}",
                embedded.display(),
                dir.display()
            );
            assert_eq!(
                std::fs::read_to_string(&embedded).unwrap_or_default(),
                "kept",
                "{case}: embedded file {} is gone",
                embedded.display()
            );
        }
    }

    #[test]
    fn test_run_task_params_require_step_for_multistep() {
        // --task-param without --step on a multi-step job should error
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--task-param",
            "TaskNumber=1",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "should fail without --step on multi-step job");
        assert!(
            stderr.contains("requires a specified step") || stderr.contains("single step"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_task_param_value_with_equals() {
        // TaskParamStep has TaskNumber(INT) and TaskMessage(STRING)
        // Pass a value containing '=' to verify split_once behavior
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "-t",
            "TaskNumber=1",
            "-t",
            "TaskMessage=One=Two",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("One=Two"), "stdout: {stdout}");
    }

    #[test]
    fn test_task_param_bad_format() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "-t",
            "NoEquals",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "bad format should fail");
        assert!(
            stderr.contains("defined incorrectly") || stderr.contains("format"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_task_param_duplicate() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "-t",
            "TaskNumber=1",
            "-t",
            "TaskNumber=2",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "duplicate should fail");
        assert!(
            stderr.contains("more than once") || stderr.contains("duplicate"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_task_param_numeric_values_ignore_white_space() {
        // INT and FLOAT task parameter values are numeric strings: white
        // space around the number (Unicode `White_Space`) is ignored
        // (Template Schemas §7.5), from --task-param and from --tasks alike.
        // White space inside the number, and characters that are not
        // `White_Space`, are still errors, quoted as given.
        let mut tmpl = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            tmpl,
            r#"specificationVersion: jobtemplate-2023-09
name: Padded
steps:
- name: S
  parameterSpace:
    taskParameterDefinitions:
    - name: I
      type: INT
      range: [7]
    - name: F
      type: FLOAT
      range: [2.5]
    - name: S
      type: STRING
      range: [abc]
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "print('VALUES=[{{{{Task.Param.I}}}}][{{{{Task.Param.F}}}}][{{{{Task.Param.S}}}}]')"]
"#
        )
        .unwrap();
        let path = tmpl.path().to_str().unwrap();
        // The whole -t argument is trimmed before it is split, so the STRING
        // value has no outer spaces either.
        let (code, stdout, stderr) = run_cli(&[
            "run",
            path,
            "-t",
            "I=\t7",
            "-t",
            "F=\u{a0}2.5",
            "-t",
            " S=abc ",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("VALUES=[7][2.5][abc]"), "stdout: {stdout}");
        for tasks in [
            r#"[{"I": " 7\n", "F": "\t2.5 ", "S": "abc"}]"#,
            r#"[{"I": "\u3000 7", "F": "2.5\u2028", "S": "abc"}]"#,
        ] {
            let (code, stdout, stderr) =
                run_cli(&["run", path, "--tasks", tasks, "--extensions", ""]);
            assert_eq!(code, 0, "{tasks}: stderr: {stderr}");
            assert!(
                stdout.contains("VALUES=[7][2.5][abc]"),
                "{tasks}: stdout: {stdout}"
            );
        }
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            path,
            "-t",
            "I=7 0",
            "-t",
            "F=2.5",
            "-t",
            "S=abc",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "white space inside the number should fail");
        assert!(
            stderr
                .lines()
                .any(|l| l == "ERROR: Task parameter 'I': expected INT, got '7 0'"),
            "stderr: {stderr}"
        );
        // Inline JSON, so the value keeps white space at both ends.
        for (i, f, expected) in [
            (
                " 7 0 ",
                "2.5",
                "Task parameter 'I': expected INT, got ' 7 0 '",
            ),
            (
                "\\u001c7",
                "2.5",
                "Task parameter 'I': expected INT, got '\u{1c}7'",
            ),
            (
                "\\u200b7",
                "2.5",
                "Task parameter 'I': expected INT, got '\u{200b}7'",
            ),
            (
                "7",
                " 2.5x\\t",
                "Task parameter 'F': expected FLOAT, got ' 2.5x\t'",
            ),
            (
                "7",
                "2.5\\u001f",
                "Task parameter 'F': expected FLOAT, got '2.5\u{1f}'",
            ),
            (
                "7",
                "\\ufeff2.5",
                "Task parameter 'F': expected FLOAT, got '\u{feff}2.5'",
            ),
            (
                "7",
                " inf ",
                "Task parameter 'F': value must be finite, got ' inf '",
            ),
        ] {
            let tasks = format!(r#"[{{"I": "{i}", "F": "{f}", "S": "abc"}}]"#);
            let (code, _stdout, stderr) =
                run_cli(&["run", path, "--tasks", &tasks, "--extensions", ""]);
            assert_ne!(code, 0, "{tasks} should fail");
            let expected = format!("ERROR: {expected}");
            assert!(
                stderr.lines().any(|l| l == expected),
                "{tasks}: stderr: {stderr}"
            );
        }
    }

    #[test]
    fn test_job_param_numeric_values_ignore_white_space() {
        // A string value for an INT or FLOAT job parameter is a numeric
        // string (Template Schemas §7.5). `-p K=V` trims the whole argument
        // before it splits it, so its error quotes the value without the
        // trailing white space; inline JSON keeps the value as given.
        let mut tmpl = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            tmpl,
            r#"specificationVersion: jobtemplate-2023-09
name: Padded
parameterDefinitions:
- name: N
  type: INT
- name: F
  type: FLOAT
steps:
- name: S
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "print('VALUES=[{{{{Param.N}}}}][{{{{Param.F}}}}]')"]
"#
        )
        .unwrap();
        let path = tmpl.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            path,
            "-p",
            "N=\u{3000}7",
            "-p",
            r#"{"F": " 2.50\t"}"#,
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("VALUES=[7][2.50]"), "stdout: {stdout}");
        // A parameter file keeps the value as given, too.
        let mut params = NamedTempFile::with_suffix(".json").unwrap();
        write!(params, r#"{{"N": " 7x "}}"#).unwrap();
        let params_arg = format!("file://{}", params.path().display());
        for (n, quoted) in [
            (" N= 7x ", "' 7x'"),
            (r#"{"N": " 7x "}"#, "' 7x '"),
            (params_arg.as_str(), "' 7x '"),
        ] {
            let (code, _stdout, stderr) =
                run_cli(&["run", path, "-p", n, "-p", "F=2.5", "--extensions", ""]);
            assert_ne!(code, 0, "{n} should fail");
            let expected = format!(
                "ERROR: Validation error: Parameter 'N': Value {quoted} is not a valid integer or integer string."
            );
            assert!(
                stderr.lines().any(|l| l == expected),
                "{n}: stderr: {stderr}"
            );
        }
    }

    #[test]
    fn test_tasks_from_json_file() {
        let mut f = NamedTempFile::with_suffix(".json").unwrap();
        write!(f, r#"[{{"TaskNumber": "1", "TaskMessage": "Hi!"}}]"#).unwrap();
        let tasks_arg = format!("file://{}", f.path().display());
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--tasks",
            &tasks_arg,
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Running Task"), "stdout: {stdout}");
    }

    #[test]
    fn test_tasks_from_yaml_file() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(f, "- TaskNumber: \"1\"\n  TaskMessage: \"Hi!\"\n").unwrap();
        let tasks_arg = format!("file://{}", f.path().display());
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--tasks",
            &tasks_arg,
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Running Task"), "stdout: {stdout}");
    }

    #[test]
    fn test_tasks_not_a_list() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--tasks",
            r#"{"TaskNumber": "1"}"#,
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "non-list should fail");
        assert!(
            stderr.contains("list") || stderr.contains("must be"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_tasks_not_list_of_dicts() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--tasks",
            "[1, 2, 3]",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0, "non-dict items should fail");
        assert!(
            stderr.contains("maps") || stderr.contains("must be"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_tasks_numeric_values_coerced() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--tasks",
            r#"[{"TaskNumber": 1, "TaskMessage": "Hi!"}]"#,
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "numeric coercion should succeed. stderr: {stderr}");
        assert!(stdout.contains("Running Task"), "stdout: {stdout}");
    }
}

mod summary_command {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_summary_basic_job() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: TestJob
steps:
  - name: Step1
    script:
      actions:
        onRun:
          command: echo
          args: ["hello"]
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Summary for 'TestJob'"), "stdout: {stdout}");
        assert!(stdout.contains("Total steps: 1"), "stdout: {stdout}");
        assert!(stdout.contains("Total tasks: 1"), "stdout: {stdout}");
        assert!(
            stdout.contains("'Step1' (1 total Tasks)"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_summary_with_parameters() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: ParamJob
parameterDefinitions:
  - name: Greeting
    type: STRING
    default: Hello
steps:
  - name: S1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Greeting (STRING): Hello"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_summary_with_task_params() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: TaskParamJob
steps:
  - name: Render
    parameterSpace:
      taskParameterDefinitions:
        - name: Frame
          type: INT
          range: "1-10"
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("10 total Tasks"), "stdout: {stdout}");
        assert!(stdout.contains("Frame (INT)"), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_step_filter() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "summary",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Summary for Step 'TaskParamStep'"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("Total tasks:"), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_nonexistent_step() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "summary",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "NoSuchStep",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0);
        assert!(stderr.contains("does not exist"), "stderr: {stderr}");
    }

    #[test]
    fn test_summary_json_output() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: JsonJob
steps:
  - name: S1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) =
            run_cli(&["summary", f.path().to_str().unwrap(), "--output", "json"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains(r#""status": "success""#),
            "stdout: {stdout}"
        );
        assert!(stdout.contains(r#""name": "JsonJob""#), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_counts_tasks_beyond_2_pow_32() {
        // Task counts are u64 on every target; 5e9 is past what a 32-bit
        // usize can count. The range is text, so nothing lists its values.
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [TASK_CHUNKING]
name: BigJob
steps:
  - name: S1
    parameterSpace:
      taskParameterDefinitions:
        - name: F
          type: CHUNK[INT]
          range: "1-5000000000"
          chunks:
            defaultTaskCount: 1000000000
            rangeConstraint: CONTIGUOUS
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Total tasks: 5000000000\n"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("'S1' (5000000000 total Tasks)"),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) =
            run_cli(&["summary", f.path().to_str().unwrap(), "--output", "json"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(json["total_tasks"], 5_000_000_000u64, "stdout: {stdout}");
        assert_eq!(json["steps"][0]["total_tasks"], 5_000_000_000u64);
    }

    #[test]
    fn test_summary_rejects_a_total_beyond_u64() {
        // Two steps of (2^63 - 1) * 2 tasks: each count fits a u64, the
        // total does not. A wrapped sum printed 18446744073709551612.
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        let step = |name: &str| {
            format!(
                r#"  - name: {name}
    parameterSpace:
      taskParameterDefinitions:
        - name: A
          type: INT
          range: "1-9223372036854775807"
        - name: B
          type: INT
          range: "1-2"
    script:
      actions:
        onRun:
          command: echo
"#
            )
        };
        write!(
            f,
            "specificationVersion: \"jobtemplate-2023-09\"\nname: HugeJob\nsteps:\n{}{}",
            step("S1"),
            step("S2")
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_ne!(code, 0, "stdout: {stdout}");
        assert!(
            stderr.contains(
                "Job 'HugeJob' has more than 18446744073709551615 tasks in total, \
                 so the total cannot be reported."
            ),
            "stderr: {stderr}"
        );
        // One step alone is reported exactly.
        let (code, stdout, stderr) =
            run_cli(&["summary", f.path().to_str().unwrap(), "--step", "S1"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Total tasks: 18446744073709551614\n"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_summary_rejects_a_step_beyond_u64() {
        // 9 chunks x 3 values is a valid job, but one task per value is
        // about 2.77e19 tasks, past u64::MAX. The count must not wrap to 1.
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [TASK_CHUNKING]
name: HugeStep
steps:
  - name: S
    parameterSpace:
      taskParameterDefinitions:
        - name: F
          type: CHUNK[INT]
          range: "-4611686018427387903-4611686018427387903"
          chunks:
            defaultTaskCount: 4611686018427387903
            rangeConstraint: CONTIGUOUS
        - name: G
          type: INT
          range: "1-3"
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let want = "ERROR: Step 'S': Validation error: Total parameter space size \
                    overflow: the product of parameter dimensions is too large.";
        for args in [vec![], vec!["--step", "S"]] {
            let mut cmd = vec!["summary", f.path().to_str().unwrap()];
            cmd.extend(args);
            let (code, stdout, stderr) = run_cli(&cmd);
            assert_ne!(code, 0, "stdout: {stdout}");
            assert!(stderr.contains(want), "stderr: {stderr}");
        }
    }

    #[test]
    fn test_summary_yaml_output() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: YamlJob
parameterDefinitions:
  - name: Greeting
    type: STRING
    default: Hello
steps:
  - name: S1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) =
            run_cli(&["summary", f.path().to_str().unwrap(), "--output", "yaml"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("status: success"), "stdout: {stdout}");
        assert!(stdout.contains("name: YamlJob"), "stdout: {stdout}");
        assert!(stdout.contains("total_steps: 1"), "stdout: {stdout}");
        assert!(stdout.contains("total_tasks: 1"), "stdout: {stdout}");
        // Should include structured step data (not just top-level keys)
        assert!(
            stdout.contains("- name: S1"),
            "steps should be structured. stdout: {stdout}"
        );
    }

    #[test]
    fn test_summary_with_dependencies() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "summary",
            tdir.join("basic_dependency_job.yaml").to_str().unwrap(),
            "-p",
            "J=hello",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("dependencies"), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_with_environments() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: EnvJob
steps:
  - name: S1
    stepEnvironments:
      - name: MyEnv
        description: "A test environment"
        script:
          actions:
            onEnter:
              command: echo
              args: ["entering"]
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Total environments: 1"), "stdout: {stdout}");
        assert!(stdout.contains("MyEnv (from 'S1')"), "stdout: {stdout}");
        assert!(stdout.contains("A test environment"), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_missing_required_param() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: test
parameterDefinitions:
  - name: Required
    type: STRING
steps:
  - name: S1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, _stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_ne!(code, 0);
        assert!(
            stderr.contains("missing") || stderr.contains("Required"),
            "stderr: {stderr}"
        );
    }

    #[test]
    fn test_summary_step_with_params() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "summary",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "TaskParamStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Total tasks: 9"), "stdout: {stdout}");
        assert!(
            stdout.contains("Total task parameters: 2"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn test_summary_step_bare() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "summary",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Total tasks: 1"), "stdout: {stdout}");
        assert!(stdout.contains("Total environments: 0"), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_with_combination_expr() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: ComboJob
steps:
  - name: ComboStep
    parameterSpace:
      taskParameterDefinitions:
        - name: A
          type: INT
          range: "1-3"
        - name: B
          type: INT
          range: "1-3"
        - name: C
          type: INT
          range: "1-2"
      combination: "(A, B) * C"
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("ComboStep"), "stdout: {stdout}");
        assert!(stdout.contains("A (INT)"), "stdout: {stdout}");
        assert!(stdout.contains("B (INT)"), "stdout: {stdout}");
        assert!(stdout.contains("C (INT)"), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_job_with_root_envs() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
name: RootEnvJob
jobEnvironments:
  - name: GlobalEnv
    variables:
      FOO: bar
steps:
  - name: S1
    script:
      actions:
        onRun:
          command: echo
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("Total environments: 1"), "stdout: {stdout}");
        assert!(stdout.contains("GlobalEnv"), "stdout: {stdout}");
    }

    #[test]
    fn test_summary_step_and_params() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "summary",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "-p",
            "Message=CustomMsg",
            "--step",
            "TaskParamStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("TaskParamStep"), "stdout: {stdout}");
        assert!(stdout.contains("Total tasks: 9"), "stdout: {stdout}");
    }

    /// A Service selects Environments exactly as a Step does, so the summary
    /// lists a Service's disabled and superseded Environments and its
    /// optional entries that named nothing in the same form as a Step's.
    #[test]
    fn test_summary_shows_a_services_disabled_superseded_and_not_found_entries() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
  - name: Skip
    enableIf: "Job.Name == 'other'"
    variables: {{K: v}}
  - name: G1
    exclusiveGroup: g
    variables: {{K: v}}
  - name: G2
    exclusiveGroup: g
    variables: {{K: v}}
services:
  - name: X
    dependencies: [{{environment: Missing, required: false}}]
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
steps:
  - name: A
    dependencies: [{{service: X}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
"#
        )
        .unwrap();
        let path = f.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", path]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let expected = "\
    Session environments:
      - G1 (JobTemplate)
    Disabled environments:
      - Skip (JobTemplate): disabled
      - G2 (JobTemplate): superseded by G1 (JobTemplate)
    Optional entries not found:
      - dependencies[0]: Missing
";
        let services = &stdout[stdout.find("--- Services in 'J' ---").expect(&stdout)..];
        assert!(services.contains(expected), "stdout: {stdout}");
    }

    /// Template Schemas §9 items 4 and 5: the summary shows the Job
    /// Environments a Service's Sessions enter, the one it declines (Client,
    /// which lists it, so entering it would be a cycle), its combined host
    /// requirements, its own with those of each Environment, resolved with
    /// the Service's values, and those effective values, as it does for a
    /// Step.
    #[test]
    fn test_summary_shows_a_services_environments_and_combined_host_requirements() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]
name: J
jobEnvironments:
  - name: E
    envParameterDefinitions: [{{name: M, type: INT, default: 1024}}]
    hostRequirements: {{amounts: [{{name: amount.worker.memory, min: "{{{{Env.Param.M}}}}"}}]}}
    variables: {{K: v}}
  - name: Client
    dependencies: [{{service: X}}]
    variables: {{K: v}}
services:
  - name: X
    # Client waits for X to be READY, so X's Sessions decline it.
    dependencies: [{{environment: E, parameters: {{M: 2048}}}}, {{environment: Client, enableIf: false}}]
    hostRequirements: {{attributes: [{{name: attr.worker.preemptible, anyOf: ["false"]}}]}}
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
steps:
  - name: A
    script: {{actions: {{onRun: {{command: run}}}}}}
"#
        )
        .unwrap();
        let path = f.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", path]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let expected = "\
--- Services in 'J' ---
  - X (scope: every Step)
    Ports: main (TCP)
    Health check: TCP_CONNECT
    Restart policy: maxRestarts 0, completedTasks none
    Session environments:
      - E (JobTemplate)
    Declined environments:
      - Client (JobTemplate)
    Host requirements:
      - amount.worker.memory: min 2048
      - attr.worker.preemptible: anyOf false
    Environment parameters:
      E (JobTemplate):
        - M (INT): 2048
";
        assert!(stdout.contains(expected), "stdout: {stdout}");
        // The Step enters both Environments with the default.
        assert!(
            stdout.contains(
                "  Session environments:\n    - E (JobTemplate)\n    - Client (JobTemplate)\n  \
                 Host requirements:\n    - amount.worker.memory: min 1024\n"
            ),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) = run_cli(&["summary", path, "--output", "json"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            value["services"][0]["session_environments"],
            serde_json::json!([{"name": "E", "source": "JobTemplate"}])
        );
        assert_eq!(
            value["services"][0]["host_requirements"],
            serde_json::json!({
                "amounts": [{"name": "amount.worker.memory", "min": 2048.0}],
                "attributes": [{"name": "attr.worker.preemptible", "anyOf": ["false"]}]
            })
        );
        assert_eq!(
            value["services"][0]["environment_parameters"],
            serde_json::json!([{
                "environment": "E",
                "document": "JobTemplate",
                "values": [{"name": "M", "type": "INT", "value": "2048"}]
            }])
        );
    }

    /// RFC 0010 §3.3 for a Service (Template Schemas §9 item 5): a
    /// requirement of the Service's own, or of an Environment it enters,
    /// that resolves to nothing is discarded, and the summary lists it
    /// under the Service as it does for a Step.
    #[test]
    fn test_summary_lists_a_services_discarded_host_requirements() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]
name: J
jobEnvironments:
  - name: E
    envParameterDefinitions: [{{name: G, type: INT, default: 1}}]
    hostRequirements: {{amounts: [{{name: amount.worker.gpu, min: "{{{{ Env.Param.G if Env.Param.G > 0 else None }}}}"}}]}}
    variables: {{K: v}}
services:
  - name: X
    dependencies: [{{environment: E, parameters: {{G: 0}}}}]
    hostRequirements: {{attributes: [{{name: "custom:attr.a", anyOf: "{{{{ None }}}}"}}]}}
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
  - name: Y
    hostRequirements: {{attributes: [{{name: "custom:attr.y", anyOf: "{{{{ None }}}}"}}]}}
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
steps:
  - name: A
    dependencies: [{{service: X}}, {{service: Y}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
"#
        )
        .unwrap();
        let path = f.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", path]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let expected = "\
    Session environments:
      - E (JobTemplate)
    Discarded host requirements:
      - attribute custom:attr.a (Service)
      - amount amount.worker.gpu (Environment E, JobTemplate)
";
        assert!(stdout.contains(expected), "stdout: {stdout}");
        let (code, stdout, stderr) = run_cli(&["summary", path, "--output", "json"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert!(
            value["services"][0].get("host_requirements").is_none(),
            "{stdout}"
        );
        assert_eq!(
            value["services"][0]["discarded_host_requirements"],
            serde_json::json!([
                {"kind": "attribute", "name": "custom:attr.a"},
                {"kind": "amount", "name": "amount.worker.gpu",
                 "environment": {"name": "E", "source": "JobTemplate"}},
            ])
        );
        // Each Service lists its own: Y, the second, enters E with G = 1.
        assert_eq!(
            value["services"][1]["discarded_host_requirements"],
            serde_json::json!([{"kind": "attribute", "name": "custom:attr.y"}])
        );
    }

    /// RFC 0010 §3.2 (last paragraph) with Template Schemas §3.2, the
    /// paragraph before constraint 10: `check --environment` applies constraint 7 to a Service as
    /// to a Step, with the message job creation (`summary`) gives.
    #[test]
    fn test_check_environment_applies_constraint_7_to_a_service() {
        let mut job = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            job,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: J
services:
  - name: X
    dependencies: [{{environment: Q}}]
    ports: [{{name: main}}]
    healthCheck: {{type: STDOUT}}
    script: {{actions: {{onRun: {{command: run}}}}}}
steps:
  - name: A
    dependencies: [{{service: X}}, {{environment: Q, parameters: {{R: s}}}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
"#
        )
        .unwrap();
        let mut env = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            env,
            r#"specificationVersion: "environment-2023-09"
extensions: [ENV_PARAMS, EXPR]
environment:
  name: Q
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: R, type: STRING}}]
  variables: {{K: "{{{{Env.Param.R}}}}"}}
"#
        )
        .unwrap();
        let job_path = job.path().to_str().unwrap();
        let env_path = env.path().to_str().unwrap();
        let expected = format!(
            "Model validation error: 1 validation error for Submission\nJobTemplate -> \
             services[0]:\n\tService 'X' does not supply required parameter 'R' of Environment \
             'Q' ({env_path}). In an 'environment:' dependency, a Service must supply every \
             parameter without a default of each Environment that applies to it (every attached \
             Environment with activation ALWAYS, each one with activation BY_DEFAULT that the \
             Service does not decline, and each one with activation ON_REQUEST that the Service \
             requests; Template Schemas §3.2.1 and §3.2, the paragraph before constraint 10), \
             whatever that Environment's own enableIf is."
        );
        let (code, _stdout, stderr) = run_cli(&["check", job_path, "--environment", env_path]);
        assert_ne!(code, 0);
        assert!(stderr.contains(&expected), "stderr: {stderr}");
        let (code, _stdout, stderr) = run_cli(&["summary", job_path, "--environment", env_path]);
        assert_ne!(code, 0);
        assert!(stderr.contains(&expected), "stderr: {stderr}");
    }

    /// RFC 0009: a Job Template's `services` are listed with their scope,
    /// ports (with protocol and any pinned number), health check type and
    /// restart policy; a Step's dependency count tells Steps from Services
    /// and names the Services; an `externalServices` entry is listed with
    /// its ports and the attachment that satisfies it.
    #[test]
    fn test_summary_lists_services_and_requirements() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: ServiceJob
externalServices:
  - name: Cache
    ports:
      - name: main
      - name: stats
        protocol: UDP
services:
  - name: Coord
    description: Hands out work items.
    dependencies:
      - dependsOn: Prepare
    ports:
      - name: api
      - name: metrics
        port: 9100
    healthCheck:
      type: STDOUT
    restartPolicy:
      maxRestarts: 2
      completedTasks: KEEP
    script:
      actions:
        onRun:
          command: coord
steps:
  - name: Prepare
    script:
      actions:
        onRun:
          command: prep
  - name: Work
    dependencies:
      - dependsOn: Prepare
      - service: "Coord"
      - service: "Cache"
    script:
      actions:
        onRun:
          command: work
          args: ["{{{{ Service.Coord.api.port }}}}", "{{{{ Service.Cache.main.port }}}}"]
"#
        )
        .unwrap();
        let path = f.path().to_str().unwrap();
        // Without an Environment Template that declares `Cache`, job
        // creation rejects the requirement (Template Schemas §1.2.2 item 2),
        // and the CLI says how to supply one.
        let (code, stdout, stderr) = run_cli(&["summary", path]);
        assert_ne!(code, 0, "stdout: {stdout}");
        assert!(
            stderr.contains(
                "externalServices[0]:\n\trequired Service 'Cache' is not provided: no Environment \
                 Template is attached (Template Schemas §1.2.2 item 2).\n\
                 The Job Template requires the external Service(s) 'Cache': attach an Environment \
                 Template that declares each with --environment."
            ),
            "stderr: {stderr}"
        );
        let mut provider = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            provider,
            r#"specificationVersion: "environment-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
services:
  - name: Cache
    ports:
      - name: main
      - name: stats
        protocol: UDP
    healthCheck:
      type: STDOUT
    script:
      actions:
        onRun:
          command: cache
"#
        )
        .unwrap();
        let provider = provider.path().to_str().unwrap();
        let with = |extra: &[&str]| {
            run_cli(&[&["summary", path, "--environment", provider][..], extra].concat())
        };
        let (code, stdout, stderr) = with(&[]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let expected_steps = "\
2. 'Work' (1 total Tasks)
  3 dependencies (1 Step, 2 Service)
    Services: 'Coord', 'Cache'
";
        assert!(stdout.contains(expected_steps), "stdout: {stdout}");
        let expected_services = format!(
            "\
--- Services in 'ServiceJob' ---
  - Cache (from {provider}) (scope: Step Work)
    Ports: main (TCP), stats (UDP)
    Health check: STDOUT
    Restart policy: maxRestarts 0, completedTasks none
    Session environments:
      (none)
  - Coord (scope: Step Work)
    Hands out work items.
    Ports: api (TCP), metrics (TCP, port 9100)
    Health check: STDOUT
    Restart policy: maxRestarts 2, completedTasks KEEP
    Dependencies: 'Prepare'
    Session environments:
      (none)

--- Required Services in 'ServiceJob' ---
  - Cache (ports: main (TCP), stats (UDP)) — satisfied by {provider}
"
        );
        assert!(stdout.contains(&expected_services), "stdout: {stdout}");

        // The Step summary names Service dependencies and the Services in
        // the Step's scope.
        let (code, stdout, stderr) = with(&["--step", "Work"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains(&format!(
                "Dependencies (3):\n- 'Prepare'\n- Service 'Coord'\n- Service 'Cache'\n\n\
                 Services in scope (2):\n- 'Cache' (from {provider})\n- 'Coord'\n"
            )),
            "stdout: {stdout}"
        );

        // JSON: the same data, structured.
        let (code, stdout, stderr) = with(&["--output", "json"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(value["services"][0]["name"], "Cache", "{value}");
        assert_eq!(value["services"][0]["document"], provider, "{value}");
        assert_eq!(
            value["services"][1],
            serde_json::json!({
                "name": "Coord",
                "description": "Hands out work items.",
                "scope": "Step Work",
                "ports": [
                    {"name": "api", "protocol": "TCP"},
                    {"name": "metrics", "protocol": "TCP", "port": 9100}
                ],
                "health_check": "STDOUT",
                "restart_policy": {"max_restarts": 2, "completed_tasks": "KEEP"},
                "dependencies": [{"step_name": "Prepare"}],
                "session_environments": []
            }),
            "{value}"
        );
        assert_eq!(
            value["external_services"],
            serde_json::json!([{
                "name": "Cache",
                "ports": [
                    {"name": "main", "protocol": "TCP"},
                    {"name": "stats", "protocol": "UDP"}
                ],
                "satisfied_by": provider
            }]),
            "{value}"
        );
        assert_eq!(value["steps"][1]["dependencies"], 3, "{value}");
        assert_eq!(
            value["steps"][1]["service_dependencies"],
            serde_json::json!(["Coord", "Cache"]),
            "{value}"
        );
        let (code, stdout, _) = with(&["--step", "Work", "--output", "json"]);
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            value["dependencies"],
            serde_json::json!([
                {"step_name": "Prepare"},
                {"service_name": "Coord"},
                {"service_name": "Cache"}
            ]),
            "{value}"
        );
        assert_eq!(
            value["services"],
            serde_json::json!(["Cache", "Coord"]),
            "{value}"
        );
        assert_eq!(
            value["services_in_scope"],
            serde_json::json!([{"name": "Cache", "document": provider}, {"name": "Coord"}]),
            "{value}"
        );
    }

    /// The Step summary labels an attached Service with its document, as
    /// the job summary does, so two Services named alike from different
    /// documents are told apart; JSON gives each in `services_in_scope` as
    /// `{"name", "document"?}`, the keys of a job summary `services` entry.
    #[test]
    fn test_step_summary_labels_same_named_services_by_document() {
        let tdir = templates_dir();
        let job = tdir.join("service_same_name_job.yaml");
        let env = tdir.join("service_same_name_queue_cache.yaml");
        let (job, env) = (job.to_str().unwrap(), env.to_str().unwrap());
        let args = [
            "summary",
            job,
            "--environment",
            env,
            "--step",
            "ProcessFrames",
        ];
        let (code, stdout, stderr) = run_cli(&args);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains(&format!(
                "Services in scope (2):\n- 'Cache' (from {env})\n- 'Cache'\n\n"
            )),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) = run_cli(&[&args[..], &["--output", "json"]].concat());
        assert_eq!(code, 0, "stderr: {stderr}");
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            value["services"],
            serde_json::json!(["Cache", "Cache"]),
            "{value}"
        );
        assert_eq!(
            value["services_in_scope"],
            serde_json::json!([{"name": "Cache", "document": env}, {"name": "Cache"}]),
            "{value}"
        );
    }

    /// With `--environment`, the summary is of the combined Job: the
    /// attached Service appears with its document, and the requirement it
    /// satisfies says so.
    #[test]
    fn test_summary_with_environment_binds_requirements() {
        let consumer = templates_dir().join("service_required_consumer.yaml");
        let provider = templates_dir().join("service_required_provider.yaml");
        let (code, stdout, stderr) = run_cli(&[
            "summary",
            consumer.to_str().unwrap(),
            "--environment",
            provider.to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains(&format!(
                "  - R (from {}) (scope: every Step)\n",
                provider.display()
            )),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "  - R (ports: main (TCP)) — satisfied by {}\n",
                provider.display()
            )),
            "stdout: {stdout}"
        );
        let (code, stdout, _) = run_cli(&[
            "summary",
            consumer.to_str().unwrap(),
            "--environment",
            provider.to_str().unwrap(),
            "--output",
            "json",
        ]);
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            value["external_services"][0]["satisfied_by"],
            serde_json::json!(provider.display().to_string()),
            "{value}"
        );
        assert_eq!(
            value["services"][0]["document"],
            serde_json::json!(provider.display().to_string()),
            "{value}"
        );
    }

    /// An attached Service's enabled `required: false` entry that names no
    /// Environment it can see (no Environment Template is attached before
    /// its own) is listed under `Optional entries not found:`, as a Step's
    /// is (Template Schemas §1.2 item 6 constraint 5, §3.2.1 item 2).
    #[test]
    fn test_summary_lists_an_attached_services_optional_entry_that_names_nothing() {
        let mut job = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            job,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: J
externalServices:
  - name: Cache
    ports: [{{name: main}}]
steps:
  - name: A
    dependencies: [{{service: Cache}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
"#
        )
        .unwrap();
        let mut env = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            env,
            r#"specificationVersion: "environment-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
services:
  - name: Cache
    dependencies: [{{environment: Tools, required: false}}]
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: serve}}}}}}
"#
        )
        .unwrap();
        let job_path = job.path().to_str().unwrap();
        let env_path = env.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", job_path, "--environment", env_path]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(!stderr.contains("WARNING"), "stderr: {stderr}");
        let expected = format!(
            "\
  - Cache (from {env_path}) (scope: Step A)
    Ports: main (TCP)
    Health check: TCP_CONNECT
    Restart policy: maxRestarts 0, completedTasks none
    Session environments:
      (none)
    Optional entries not found:
      - dependencies[0]: Tools
"
        );
        assert!(stdout.contains(&expected), "stdout: {stdout}");
    }

    /// Template Schemas §4 item 8 with `--environment`:
    /// each Service of the combined Job is summarized with its own
    /// Environment statuses, the Job Template's Service X (which declines
    /// D, has Skip disabled and an optional entry that names nothing) as
    /// well as the attached Service C bound through `externalServices`
    /// (which declines its own document's Environment), in text and JSON.
    #[test]
    fn test_summary_with_environment_shows_each_services_own_environment_statuses() {
        let mut job = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            job,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: J
externalServices:
  - name: C
    ports: [{{name: main}}]
jobEnvironments:
  - name: Skip
    enableIf: "Job.Name == 'other'"
    variables: {{K: v}}
  - name: D
    variables: {{K: v}}
services:
  - name: X
    dependencies: [{{environment: D, enableIf: false}}, {{environment: Missing, required: false}}]
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
steps:
  - name: A
    dependencies: [{{service: X}}, {{service: C}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
"#
        )
        .unwrap();
        let mut env = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            env,
            r#"specificationVersion: "environment-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
services:
  - name: C
    dependencies: [{{environment: Own, enableIf: false}}]
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: serve}}}}}}
environment:
  name: Own
  variables: {{V: v}}
"#
        )
        .unwrap();
        let job_path = job.path().to_str().unwrap();
        let env_path = env.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", job_path, "--environment", env_path]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let expected = format!(
            "\
--- Services in 'J' ---
  - C (from {env_path}) (scope: Step A)
    Ports: main (TCP)
    Health check: TCP_CONNECT
    Restart policy: maxRestarts 0, completedTasks none
    Session environments:
      (none)
    Declined environments:
      - Own ({env_path})
  - X (scope: Step A)
    Ports: main (TCP)
    Health check: TCP_CONNECT
    Restart policy: maxRestarts 0, completedTasks none
    Session environments:
      - Own ({env_path})
    Disabled environments:
      - Skip (JobTemplate): disabled
    Declined environments:
      - D (JobTemplate)
    Optional entries not found:
      - dependencies[1]: Missing

"
        );
        assert!(stdout.contains(&expected), "stdout: {stdout}");

        let (code, stdout, stderr) = run_cli(&[
            "summary",
            job_path,
            "--environment",
            env_path,
            "--output",
            "json",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let c = &value["services"][0];
        assert_eq!(c["name"], "C", "{value}");
        assert_eq!(c["session_environments"], serde_json::json!([]), "{value}");
        assert_eq!(
            c["declined_environments"],
            serde_json::json!([{"name": "Own", "source": env_path}]),
            "{value}"
        );
        assert_eq!(c.get("disabled_environments"), None, "{value}");
        assert_eq!(c.get("optional_entries_not_found"), None, "{value}");
        let x = &value["services"][1];
        assert_eq!(x["name"], "X", "{value}");
        assert_eq!(
            x["session_environments"],
            serde_json::json!([{"name": "Own", "source": env_path}]),
            "{value}"
        );
        assert_eq!(
            x["disabled_environments"],
            serde_json::json!([{"name": "Skip", "source": "JobTemplate", "status": "disabled"}]),
            "{value}"
        );
        assert_eq!(
            x["declined_environments"],
            serde_json::json!([{"name": "D", "source": "JobTemplate"}]),
            "{value}"
        );
        assert_eq!(
            x["optional_entries_not_found"],
            serde_json::json!([{"step_template_dependency_index": 1, "environment": "Missing"}]),
            "{value}"
        );
    }

    /// RFC 0009: a Step whose `dependencies` are all `service:` entries has
    /// its dependency count marked `(all Services)`, in the job summary.
    #[test]
    fn test_summary_counts_a_step_with_only_service_dependencies() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: J
services:
  - name: X
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
  - name: Z
    ports: [{{name: main}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
steps:
  - name: A
    dependencies: [{{service: X}}, {{service: Z}}]
    script: {{actions: {{onRun: {{command: run}}}}}}
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["summary", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains(
                "1. 'A' (1 total Tasks)\n  2 dependencies (all Services)\n    Services: 'X', 'Z'\n"
            ),
            "stdout: {stdout}"
        );
    }
}

// ============================================================
// Group: All-steps topological sort
// ============================================================

mod all_steps_topo_sort {
    use super::*;

    #[test]
    fn test_all_steps_respects_dependency_order() {
        // Template defines StepC (depends on StepB), StepB (depends on StepA), StepA
        // Without topo sort, they'd run in definition order: C, B, A (wrong).
        // With topo sort, they must run: A, B, C.
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("reverse_dependency_order.yaml").to_str().unwrap(),
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let a_pos = stdout
            .find("Running step 'StepA'")
            .expect("StepA should run");
        let b_pos = stdout
            .find("Running step 'StepB'")
            .expect("StepB should run");
        let c_pos = stdout
            .find("Running step 'StepC'")
            .expect("StepC should run");
        assert!(
            a_pos < b_pos,
            "StepA must run before StepB. stdout: {stdout}"
        );
        assert!(
            b_pos < c_pos,
            "StepB must run before StepC. stdout: {stdout}"
        );
    }
}

// ============================================================
// Python CLI Compatibility Tests
// ============================================================

mod python_compat {
    use super::*;

    #[test]
    fn test_job_param_long_flag_accepted() {
        // Python uses --job-param; Rust should accept it too
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "First",
            "--job-param",
            "J=value1",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
    }

    #[test]
    fn test_job_param_short_flag_p() {
        // Both Python and Rust use -p
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--step",
            "First",
            "-p",
            "J=value1",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
    }

    #[test]
    fn test_summary_job_param_long_flag() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "summary",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--job-param",
            "J=value1",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
    }

    #[test]
    fn test_task_param_tp_short_flag() {
        // Python uses -tp; Rust should recognize it as --task-param before
        // rejecting the selected step's missing parameter space.
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "-tp",
            "Foo=bar",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0);
        assert_eq!(
            stderr.trim(),
            "ERROR: Step 'BareStep' does not define a parameterSpace; --task-param cannot be used."
        );
    }

    #[test]
    fn test_tasks_rejected_for_step_without_parameter_space() {
        let tdir = templates_dir();
        let (code, _stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--tasks",
            "[]",
            "--extensions",
            "",
        ]);
        assert_ne!(code, 0);
        assert_eq!(
            stderr.trim(),
            "ERROR: Step 'BareStep' does not define a parameterSpace; --tasks cannot be used."
        );
    }

    #[test]
    fn test_run_json_output_uses_chunks_run() {
        // Python uses "chunks_run" in JSON output; Rust should match
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--output",
            "json",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("\"chunks_run\""),
            "JSON output should use 'chunks_run' to match Python CLI. stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_yaml_output_uses_chunks_run() {
        // Python uses "chunks_run" in YAML output; Rust should match
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--output",
            "yaml",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("chunks_run:"),
            "YAML output should use 'chunks_run' to match Python CLI. stdout: {stdout}"
        );
    }

    #[test]
    fn test_run_human_output_uses_chunks_run() {
        // Python uses "Chunks run:" in human output; Rust should match
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("job_with_test_steps.yaml").to_str().unwrap(),
            "--step",
            "BareStep",
            "--extensions",
            "",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("Chunks run:"),
            "Human output should say 'Chunks run:' to match Python CLI. stdout: {stdout}"
        );
    }

    #[test]
    fn test_context_help_shows_job_param() {
        // Context-aware help should show --job-param, not --parameter
        let tdir = templates_dir();
        let (code, stdout, _stderr) = run_cli(&[
            "run",
            tdir.join("basic.yaml").to_str().unwrap(),
            "--extensions",
            "",
            "-h",
        ]);
        assert_eq!(code, 0);
        assert!(
            stdout.contains("--job-param"),
            "Context help should show --job-param. stdout: {stdout}"
        );
    }
}

// ============================================================
// Group: Interruption (SIGINT / Ctrl+Break) handling
// ============================================================

/// Deliver an interruption to the CLI process only (not the whole
/// test-process group).
///
/// Unix: SIGINT via `kill`. Windows: CTRL_BREAK_EVENT via
/// `GenerateConsoleCtrlEvent` — the CLI is spawned with
/// CREATE_NEW_PROCESS_GROUP so the event reaches only its group, and
/// because that flag disables Ctrl+C for the child, Ctrl+Break is the
/// only console event that can interrupt it.
fn send_interrupt(child: &std::process::Child) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        use windows::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()).is_ok() }
    }
}

/// Spawn `openjd run <template> <args…>` with piped stdout, in its own
/// process group on Windows so a console control event reaches it alone.
fn spawn_run_piped(template: &std::path::Path, extra: &[&str]) -> std::process::Child {
    let mut args = vec!["run", template.to_str().unwrap()];
    args.extend_from_slice(extra);
    let mut cmd = cli_command(&args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn openjd")
}

mod interruption {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;

    /// End-to-end coverage for the RESULTS-phase rule "treat any observed
    /// interruption as a failed run" (specs/cli/run.md): an interrupted run
    /// must cancel the in-flight task, print the interruption message and
    /// failure summary, and exit with code 1.
    #[test]
    fn test_interrupt_during_task_fails_run() {
        let tdir = templates_dir();
        let template = tdir.join("job_interruptible_sleep.yaml");
        let mut cmd = cli_command(&["run", template.to_str().unwrap()]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn openjd");

        // Stream stdout from a thread so the wait below can time out instead
        // of blocking forever if the interruption is never acted on.
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel::<String>();
        let reader_thread = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        /// Collect lines until the marker appears (`Marker`), the sender
        /// disconnects because the CLI exited and closed stdout (`Eof`),
        /// or 60s pass without a line (`TimedOut`).
        #[derive(PartialEq, Debug)]
        enum RecvEnd {
            Marker,
            Eof,
            TimedOut,
        }
        fn recv_until(
            rx: &mpsc::Receiver<String>,
            collected: &mut String,
            marker: Option<&str>,
        ) -> RecvEnd {
            loop {
                match rx.recv_timeout(Duration::from_secs(60)) {
                    Ok(line) => {
                        collected.push_str(&line);
                        collected.push('\n');
                        if marker.is_some_and(|m| line.contains(m)) {
                            return RecvEnd::Marker;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return RecvEnd::Eof,
                    Err(mpsc::RecvTimeoutError::Timeout) => return RecvEnd::TimedOut,
                }
            }
        }

        // Interrupt only once the task subprocess is demonstrably running:
        // the signal handler is installed before any action starts.
        let mut collected = String::new();
        assert_eq!(
            recv_until(&rx, &mut collected, Some("READY_FOR_SIGNAL")),
            RecvEnd::Marker,
            "task never signaled readiness. output so far:\n{collected}"
        );
        if !send_interrupt(&child) {
            kill_tree(&mut child);
            // On Windows, console ctrl events cannot be generated without a
            // console (e.g. some service contexts). Skip rather than fail.
            #[cfg(windows)]
            {
                eprintln!("SKIPPED: no console available to deliver CTRL_BREAK_EVENT");
                return;
            }
            #[cfg(not(windows))]
            panic!("failed to deliver SIGINT to the CLI process");
        }

        // Drain the remaining output; EOF means the process closed stdout.
        if recv_until(&rx, &mut collected, None) != RecvEnd::Eof {
            kill_tree(&mut child);
            panic!("CLI did not exit within 60s of interruption. output:\n{collected}");
        }
        reader_thread.join().expect("reader thread panicked");
        let status = child.wait().expect("failed to wait for openjd");

        assert_eq!(
            status.code(),
            Some(1),
            "an interrupted run must exit with code 1. output:\n{collected}"
        );
        assert!(
            collected.contains("Interruption signal received."),
            "missing interruption message. output:\n{collected}"
        );
        assert!(
            collected.contains("Session ended with errors."),
            "an interrupted run must report failure. output:\n{collected}"
        );
        assert!(
            !collected.contains("EXIT_NORMAL"),
            "the task must be canceled, not run to completion. output:\n{collected}"
        );
    }
}

// ============================================================
// Group: RFC 0008 wrap actions (session-level rules + env params)
// ============================================================

mod wrap_actions {
    use super::*;

    /// RFC 0008 review finding F11: a wrap environment template's own
    /// `parameterDefinitions` must resolve inside its wrap hooks. The CLI
    /// converts env-template environments with the preprocessed parameter
    /// symtab so the frozen `resolved_symtab` carries `Param.*` values the
    /// hooks reference; `Session::run_task`'s step-filtered symbol table
    /// cannot supply them.
    #[test]
    fn test_run_wrap_env_template_parameters_resolve_in_hooks() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("wrap_simple_job.yaml").to_str().unwrap(),
            "--env",
            tdir.join("wrap_env_with_param.yaml").to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "should succeed. stderr: {stderr}");
        assert!(
            stdout.contains("WrapParam Task FROM_ENV_PARAM"),
            "wrap hook must resolve the env template's own parameter. stdout: {stdout}"
        );
        assert!(
            !stdout.contains("TaskBody Ran"),
            "the wrapped task body must be replaced by the wrap hook. stdout: {stdout}"
        );
    }

    /// RFC 0008 review finding F8: the single-layer rule must hold across
    /// separately-supplied environment templates. Template validation sees
    /// one template at a time, so job creation rejects the second
    /// wrap-defining environment over each Step's Environment set, before
    /// any Session starts.
    #[test]
    fn test_run_two_wrap_env_templates_rejected() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("wrap_simple_job.yaml").to_str().unwrap(),
            "--env",
            tdir.join("wrap_env_with_param.yaml").to_str().unwrap(),
            "--env",
            tdir.join("wrap_env_second.yaml").to_str().unwrap(),
        ]);
        assert_ne!(code, 0, "two wrap env templates must fail the run");
        let combined = format!("{stdout}\n{stderr}");
        assert!(
            combined.contains("at most one Environment defining wrap hooks"),
            "expected the RFC 0008 single-layer rejection; got:\n{combined}"
        );
        assert!(
            !stdout.contains("WrapB Task") && !stdout.contains("TaskBody Ran"),
            "no task may run in a session with two wrap layers. stdout: {stdout}"
        );
    }

    /// RFC 0008 "Lifecycle and cleanup guarantees", scenario row 1: a
    /// failed `onWrapEnvEnter` for an inner environment still runs that
    /// environment's `onWrapEnvExit` and the wrapping environment's own
    /// `onExit` before the run ends, and the failing hook's exit code is
    /// the one surfaced for the failure.
    #[test]
    fn test_run_failed_wrap_enter_still_runs_wrap_exit_and_own_exit() {
        let tdir = templates_dir();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            tdir.join("wrap_job_with_inner_env.yaml").to_str().unwrap(),
            "--env",
            tdir.join("wrap_env_failing_enter.yaml").to_str().unwrap(),
        ]);
        assert_ne!(code, 0, "the failed enter must fail the run");
        let combined = format!("{stdout}\n{stderr}");
        for expected in [
            "WrapEnv Own Enter",
            "Wrap Enter Failing",
            "Process exited with code: 7",
            "Wrap Exit Ran for InnerEnv",
            "WrapEnv Own Exit",
        ] {
            assert!(
                combined.contains(expected),
                "expected '{expected}' in output; got:\n{combined}"
            );
        }
        for forbidden in ["TaskBody Ran", "Inner Enter Body", "Inner Exit Body"] {
            assert!(
                !combined.contains(forbidden),
                "'{forbidden}' must not run after the failed enter; got:\n{combined}"
            );
        }
    }
}

/// The CLI's opinionated resolved-argument cap: `openjd check` rejects a
/// template whose argument is guaranteed to exceed the CLI's uniform 32K
/// default (see `common::DEFAULT_MAX_ARG_LEN`), while the library
/// default applies no cap.
mod check_resolved_arg_cap {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    /// Mirror of `common::DEFAULT_MAX_ARG_LEN` (the binary crate's
    /// internals are not linkable from an integration test).
    const DEFAULT_MAX_ARG_LEN: usize = 32 * 1024;

    fn template_with_arg(arg: &str) -> NamedTempFile {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: test
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args:
            - "{arg}"
"#
        )
        .unwrap();
        f
    }

    #[test]
    fn check_rejects_arg_over_default_cap() {
        // 2,000,000 characters is far over the CLI's uniform 32K default.
        let f = template_with_arg("{{ 'A' * 2000000 }}");
        let (code, _stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_ne!(code, 0, "over-cap arg must fail check");
        let expected = format!(
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tresolves to at least 2000000 characters, exceeding the maximum of {DEFAULT_MAX_ARG_LEN}."
        );
        assert!(
            stderr.contains(&expected),
            "expected {expected:?} in stderr:\n{stderr}"
        );
    }

    /// `summary` and `run` create the Job with `common::submission_context`,
    /// which carries the CLI's caller limits: an argument that only the Job
    /// Parameter values make too long is rejected at job creation.
    #[test]
    fn summary_and_run_apply_the_cli_caller_limits_at_job_creation() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: test
parameterDefinitions: [{{name: N, type: INT, default: 1}}]
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args: ["{{{{ 'A' * Param.N }}}}"]
"#
        )
        .unwrap();
        let path = f.path().to_str().unwrap();
        let (code, _stdout, stderr) = run_cli(&["summary", path, "-p", "N=40000"]);
        assert_ne!(code, 0, "over-cap arg must fail summary");
        let expected = format!(
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tresolves to at least 40000 characters, exceeding the maximum of {DEFAULT_MAX_ARG_LEN}."
        );
        assert!(
            stderr.contains(&expected),
            "expected {expected:?} in stderr:\n{stderr}"
        );
        let (code, _stdout, stderr) = run_cli(&["summary", path, "-p", "N=4"]);
        assert_eq!(code, 0, "{stderr}");
        let (code, stdout, stderr) = run_cli(&["run", path, "-p", "N=40000"]);
        assert_ne!(code, 0, "over-cap arg must fail run");
        assert!(
            stderr.contains(&expected),
            "expected {expected:?} in stderr:\n{stderr}\nstdout:\n{stdout}"
        );
        assert!(!stdout.contains("Session start"), "{stdout}");
    }

    #[test]
    fn check_accepts_arg_under_default_cap() {
        let f = template_with_arg("{{ 'A' * 1000 }}");
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "under-cap arg must pass check. stderr: {stderr}");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }
}

/// A literal path in a host-scope field is resolved by the worker, in its
/// own path format, so `check` and `run`'s validation don't fold it in
/// POSIX: `C:\a\5` has the name `5` on Windows (openjd-rs#377).
mod host_scope_literal_paths {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn template() -> NamedTempFile {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR]
name: J
steps:
  - name: S
    script:
      actions:
        onRun:
          command: python
          args: ["-c", "print('VALUE:{{{{ int(path(\"C:\\\\a\\\\5\").name) }}}}')"]
"#
        )
        .unwrap();
        f
    }

    #[test]
    fn check_accepts_a_windows_path_literal() {
        let f = template();
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn run_resolves_a_path_literal_in_the_worker_format() {
        let f = template();
        let (code, stdout, stderr) = run_cli(&["run", f.path().to_str().unwrap()]);
        if cfg!(windows) {
            assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
            assert!(stdout.contains("VALUE:5"), "stdout: {stdout}");
        } else {
            // A POSIX worker reads `C:\a\5` as one component, so the run
            // fails; validation passed.
            assert_ne!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
            assert!(
                !stderr.contains("validation error"),
                "stdout: {stdout}\nstderr: {stderr}"
            );
            assert!(
                stdout.contains(
                    "Action failed to run: Failed to resolve argument: Cannot convert \
                     'C:\\a\\5' to int\n  int(path(\"C:\\\\a\\\\5\").name)\n  \
                     ^~~~~~~~~~~~~~~~~~~~~~~~~~\n"
                ),
                "stdout: {stdout}\nstderr: {stderr}"
            );
        }
    }
}

/// Every YAML document the CLI reads goes through openjd-model's YAML parser
/// (specs/model/parsing.md, "Pass 1: Raw Parsing"): it takes an anchor
/// aliased any number of times in job and environment templates for
/// `check`, `summary`, `run` and `run --help`, and in job parameter files,
/// and the depth budget of 128 levels in job parameter and `--tasks` files.
/// `run::params`' unit tests cover `--tasks` files further.
mod yaml_aliases {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn yaml_file(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    /// The shape PyYAML `safe_dump` writes for openjd-rs#451: 200 steps
    /// share one `stepEnvironments` list through one anchor and 199 aliases.
    fn job_template_sharing_step_environments() -> NamedTempFile {
        let mut doc = String::from("name: J\nspecificationVersion: jobtemplate-2023-09\nsteps:\n");
        for i in 0..200 {
            doc.push_str(&format!(
                "- name: S{i}\n  script:\n    actions:\n      onRun:\n        command: 'true'\n"
            ));
            doc.push_str(if i == 0 {
                "  stepEnvironments: &id001\n  - name: E\n    script:\n      actions:\n        \
                 onEnter:\n          command: 'true'\n"
            } else {
                "  stepEnvironments: *id001\n"
            });
        }
        yaml_file(&doc)
    }

    /// One step that echoes `shared` 151 times: one anchored argument and 150
    /// aliases of it.
    fn job_template_echoing_aliased_args() -> NamedTempFile {
        let mut doc = String::from(
            "specificationVersion: jobtemplate-2023-09\nname: J\nsteps:\n- name: S\n  script:\n    \
             actions:\n      onRun:\n        command: echo\n        args:\n        - &a shared\n",
        );
        for _ in 0..150 {
            doc.push_str("        - *a\n");
        }
        yaml_file(&doc)
    }

    /// An environment template whose 151 variables share one anchored value.
    fn environment_template_sharing_a_value() -> NamedTempFile {
        let mut doc = String::from(
            "specificationVersion: environment-2023-09\nenvironment:\n  name: E\n  variables:\n    \
             V0: &v shared\n",
        );
        for i in 1..=150 {
            doc.push_str(&format!("    V{i}: *v\n"));
        }
        yaml_file(&doc)
    }

    #[test]
    fn check_accepts_a_job_template_with_one_anchor_aliased_by_199_steps() {
        let template = job_template_sharing_step_environments();
        let path = template.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["check", path]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert_eq!(
            stdout.trim(),
            format!("Template at '{path}' passes validation checks.")
        );
    }

    #[test]
    fn check_accepts_an_environment_template_with_one_anchor_aliased_150_times() {
        let template = environment_template_sharing_a_value();
        let path = template.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["check", path]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert_eq!(
            stdout.trim(),
            format!("Template at '{path}' passes validation checks.")
        );
    }

    #[test]
    fn summary_accepts_aliased_job_and_environment_templates() {
        let template = job_template_sharing_step_environments();
        let env = environment_template_sharing_a_value();
        let (code, stdout, stderr) = run_cli(&[
            "summary",
            template.path().to_str().unwrap(),
            "--environment",
            env.path().to_str().unwrap(),
            "--output",
            "json",
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let summary: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(summary["total_steps"], 200, "stdout: {stdout}");
    }

    #[test]
    fn run_accepts_aliased_job_and_environment_templates() {
        let template = job_template_echoing_aliased_args();
        let env = environment_template_sharing_a_value();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            template.path().to_str().unwrap(),
            "--environment",
            env.path().to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "stderr: {stderr}");
        let expected = vec!["shared"; 151].join(" ");
        assert!(stdout.contains(&expected), "stdout: {stdout}");
        assert!(
            stdout.contains("Entering Environment: E"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn run_help_accepts_an_aliased_job_template() {
        let template = job_template_sharing_step_environments();
        let (code, stdout, stderr) = run_cli(&["run", template.path().to_str().unwrap(), "--help"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("\nJob: J\n"), "stdout: {stdout}");
    }

    /// A tasks file whose one task is built from 126 nested merge keys is 128
    /// levels of YAML source, within the depth budget, and runs that task;
    /// 127 merges breach the budget.
    #[test]
    fn run_tasks_file_with_nested_merge_keys_up_to_the_depth_budget() {
        let template = yaml_file(
            "specificationVersion: jobtemplate-2023-09\nname: T\nsteps:\n- name: S\n  \
             parameterSpace:\n    taskParameterDefinitions:\n    - {name: Frame, type: INT, \
             range: \"1\"}\n  script:\n    actions:\n      onRun: {command: echo, args: \
             [\"F={{Task.Param.Frame}}\"]}\n",
        );
        let template = template.path().to_str().unwrap();
        let tasks = |merges: usize| {
            yaml_file(&format!(
                "- {}{{Frame: 1}}{}\n",
                "{<<: ".repeat(merges),
                "}".repeat(merges)
            ))
        };
        let within = tasks(126);
        let arg = format!("file://{}", within.path().display());
        let (code, stdout, stderr) = run_cli(&["run", template, "--tasks", &arg]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("F=1"), "stdout: {stdout}");

        let past = tasks(127);
        let arg = format!("file://{}", past.path().display());
        let (code, _stdout, stderr) = run_cli(&["run", template, "--tasks", &arg]);
        assert_ne!(code, 0);
        let first_line = stderr.lines().next().unwrap_or_default();
        assert_eq!(
            first_line,
            format!(
                "ERROR: Tasks file '{}' is formatted incorrectly: Validation error: The document \
                 is not a valid YAML document. error: line 1 column 638: budget breached: Depth \
                 {{ depth: 129 }}",
                past.path().display()
            )
        );
    }

    /// A job parameter file takes the templates' depth budget: its mapping
    /// built from 127 nested merge keys is 128 levels and runs, and 128
    /// merges breach the budget, which the CLI reports as a file that is not
    /// a dictionary.
    #[test]
    fn run_job_parameter_file_with_nested_merge_keys_up_to_the_depth_budget() {
        let template = templates_dir().join("simple_with_j_param.yaml");
        let template = template.to_str().unwrap();
        let params = |merges: usize| {
            yaml_file(&format!(
                "{}{{J: Merged}}{}\n",
                "{<<: ".repeat(merges),
                "}".repeat(merges)
            ))
        };
        let within = params(127);
        let arg = format!("file://{}", within.path().display());
        let (code, stdout, stderr) = run_cli(&["run", template, "-p", &arg]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stdout.contains("DoTask Merged"), "stdout: {stdout}");

        let past = params(128);
        let arg = format!("file://{}", past.path().display());
        let (code, _stdout, stderr) = run_cli(&["run", template, "-p", &arg]);
        assert_ne!(code, 0);
        assert_eq!(
            stderr.trim(),
            format!("ERROR: Job parameter file '{arg}' should contain a dictionary.")
        );
    }

    #[test]
    fn run_accepts_a_job_parameter_file_with_one_anchor_aliased_150_times() {
        let template = yaml_file(
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: test
parameterDefinitions:
  - {name: L, type: "LIST[STRING]"}
steps:
  - name: s1
    script:
      actions:
        onRun:
          command: echo
          args: ["N={{ len(Param.L) }} L0={{ Param.L[0] }} L150={{ Param.L[150] }}"]
"#,
        );
        let mut params = String::from("L:\n- &v shared\n");
        for _ in 0..150 {
            params.push_str("- *v\n");
        }
        let params = yaml_file(&params);
        let params_arg = format!("file://{}", params.path().display());
        let (code, stdout, stderr) =
            run_cli(&["run", template.path().to_str().unwrap(), "-p", &params_arg]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(
            stdout.contains("N=151 L0=shared L150=shared"),
            "stdout: {stdout}"
        );
    }
}

// ============================================================
// Group: Async runtime (threads per command)
// ============================================================

/// `check` and `summary` start no runtime, `run` starts `RUN_WORKER_THREADS`
/// workers unless `TOKIO_WORKER_THREADS` sets the count, and a runtime that
/// cannot be built is a reported error. Threads are counted from
/// `/proc/<pid>/task` while the process waits on a FIFO.
#[cfg(target_os = "linux")]
mod runtime_threads {
    use super::*;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    const MINIMAL: &str = r#"specificationVersion: "jobtemplate-2023-09"
name: Minimal
steps:
  - name: S
    script:
      actions:
        onRun:
          command: echo
"#;

    fn mkfifo(path: &Path) {
        let status = Command::new("mkfifo").arg(path).status().expect("mkfifo");
        assert!(status.success(), "mkfifo {}", path.display());
    }

    /// Runs `f` on a thread and fails the test as soon as `child` exits or
    /// 30 s pass without `f` finishing, so a FIFO nobody opens cannot hang
    /// the suite.
    fn within<T: Send + 'static>(
        child: &mut std::process::Child,
        what: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(value) = rx.recv_timeout(Duration::from_millis(50)) {
                return value;
            }
            if let Some(status) = child.try_wait().expect("try_wait") {
                panic!("openjd exited ({status}) before {what}");
            }
            if std::time::Instant::now() > deadline {
                kill_tree(child);
                panic!("timed out: {what}");
            }
        }
    }

    fn thread_names(pid: u32) -> Vec<String> {
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .expect("read /proc/<pid>/task")
            .map(|e| {
                let comm = e.expect("task entry").path().join("comm");
                std::fs::read_to_string(comm)
                    .expect("read comm")
                    .trim()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn test_check_and_summary_start_no_threads() {
        for cmd in ["check", "summary"] {
            let dir = tempfile::TempDir::new().unwrap();
            let fifo = dir.path().join("template.yaml");
            mkfifo(&fifo);
            let mut child = cli_command(&[cmd, fifo.to_str().unwrap()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn openjd");
            // Opening the FIFO for writing returns once openjd has opened it
            // to read the template, after any start-up threads exist.
            let writer_path = fifo.clone();
            let writer = within(&mut child, "openjd opening the template", move || {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(writer_path)
                    .expect("open FIFO")
            });
            let names = thread_names(child.id());
            drop(writer_with(writer, MINIMAL));
            let status = child.wait().expect("wait");
            assert_eq!(
                names,
                vec!["openjd".to_string()],
                "{cmd}: threads {names:?}"
            );
            assert!(status.success(), "{cmd}: {status}");
        }
    }

    fn writer_with(mut f: std::fs::File, text: &str) -> std::fs::File {
        use std::io::Write;
        f.write_all(text.as_bytes()).expect("write template");
        f
    }

    /// Blocking-pool threads share the worker name; `run` starts none on
    /// Linux, so the count is the workers. On a 2-core host one worker per
    /// core also gives 2, so the unset case only tells the two apart on
    /// other core counts.
    #[test]
    fn test_run_starts_two_workers_unless_tokio_worker_threads_is_set() {
        for (setting, expected) in [(None, 2), (Some("3"), 3)] {
            let dir = tempfile::TempDir::new().unwrap();
            let ready = dir.path().join("ready");
            let release = dir.path().join("release");
            mkfifo(&ready);
            mkfifo(&release);
            // The task signals on `ready`, then waits until `release` is opened.
            let template = dir.path().join("t.yaml");
            std::fs::write(
                &template,
                format!(
                    r#"specificationVersion: "jobtemplate-2023-09"
name: Wait
steps:
  - name: S
    script:
      actions:
        onRun:
          command: /bin/sh
          args: ["-c", "printf x > '{}'; cat '{}' > /dev/null"]
"#,
                    ready.display(),
                    release.display()
                ),
            )
            .unwrap();
            let mut cmd = cli_command(&["run", template.to_str().unwrap()]);
            match setting {
                Some(n) => cmd.env("TOKIO_WORKER_THREADS", n),
                None => cmd.env_remove("TOKIO_WORKER_THREADS"),
            };
            let mut child = cmd
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn openjd");
            let ready_path = ready.clone();
            within(&mut child, "the task starting", move || {
                std::fs::read(ready_path).expect("read ready FIFO")
            });
            let workers = thread_names(child.id())
                .into_iter()
                .filter(|n| n == "tokio-rt-worker")
                .count();
            let release_path = release.clone();
            within(&mut child, "releasing the task", move || {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(release_path)
                    .expect("open release FIFO")
            });
            let status = child.wait().expect("wait");
            assert_eq!(workers, expected, "TOKIO_WORKER_THREADS={setting:?}");
            assert!(status.success(), "{status}");
        }
    }

    /// A runtime that cannot be built is reported as an error, not a panic.
    /// Building it fails only when file descriptors run out, and the limit at
    /// which that happens depends on how many the dynamic loader, libc and
    /// tokio's drivers open: with too few the loader fails before `main`, and
    /// with a few more tokio panics in its signal driver. So the test tries
    /// each limit from 4 to 10 and checks every run that reaches the CLI's
    /// error path. It passes, with a note, when no limit reaches it on this
    /// host. Descriptors inherited from the test harness count against the
    /// limit, so the shell closes them first.
    #[test]
    fn test_run_reports_a_runtime_that_cannot_be_built() {
        const PREFIX: &str = "ERROR: Failed to start the async runtime: ";
        let mut f = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        std::io::Write::write_all(&mut f, MINIMAL.as_bytes()).unwrap();
        let mut reported = Vec::new();
        for limit in 4..=10 {
            let output = Command::new("bash")
                .args([
                    "-c",
                    "for fd in $(ls /proc/$$/fd); do if [ \"$fd\" -gt 2 ]; then exec {fd}>&-; fi; done; \
                     ulimit -n \"$2\" && exec \"$0\" run \"$1\"",
                    openjd_bin().to_str().unwrap(),
                    f.path().to_str().unwrap(),
                    &limit.to_string(),
                ])
                .output()
                .expect("run openjd");
            let stderr = String::from_utf8_lossy(&output.stderr);
            // A run that fails before `main` (the loader) or inside tokio (a
            // panic in its signal driver) never reaches the CLI's error path.
            if !stderr.contains("Failed to start the async runtime") {
                continue;
            }
            assert_eq!(output.status.code(), Some(1), "limit {limit}: {output:?}");
            assert!(
                stderr.starts_with(PREFIX) && stderr.ends_with('\n') && stderr.lines().count() == 1,
                "limit {limit}: stderr {stderr:?}"
            );
            reported.push(limit);
        }
        if reported.is_empty() {
            eprintln!("no descriptor limit from 4 to 10 reached the runtime error path here");
        }
    }
}

/// `ENV_PARAMS` end to end; see the module.
#[path = "cli_tests/env_params.rs"]
mod env_params;

// ============================================================
// Group: RFC 0009 Services (openjd run orchestrates Service Sessions)
// ============================================================

mod services {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;
    use std::time::Duration;
    use tempfile::TempDir;

    fn run_service_template(name: &str, extra: &[&str]) -> (i32, String, String) {
        let template = templates_dir().join(name);
        let mut args = vec!["run", template.to_str().unwrap()];
        args.extend_from_slice(extra);
        run_cli(&args)
    }

    fn read_trace(path: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Byte offset of `needle` in `haystack`, panicking with the output when
    /// absent — used to assert the relative order of log lines.
    fn pos(haystack: &str, needle: &str) -> usize {
        haystack
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?} in output:\n{haystack}"))
    }

    /// RFC 0009 Basic Example "A Valkey store shared across a Job's Tasks":
    /// a Service listed by both Steps (scope Steps First, Second, §9.1)
    /// with a TCP_CONNECT health check is READY before the first Task, is
    /// reached by Tasks of two Steps through
    /// `Service.Store.main.connectAddress` / `.port`, and is stopped after
    /// the last Step (constraints 1, 3, 6).
    #[test]
    fn test_job_service_tcp_consumed_by_two_steps() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_job_tcp.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'Store' (scope: Steps First, Second) endpoints: main -> 127.0.0.1:"
            ),
            "{stdout}"
        );
        assert!(stdout.contains("Service 'Store' is READY"), "{stdout}");
        assert!(stdout.contains("TASK_REPLY ECHO:First-1"), "{stdout}");
        assert!(stdout.contains("TASK_REPLY ECHO:First-2"), "{stdout}");
        assert!(stdout.contains("TASK_REPLY ECHO:Second"), "{stdout}");
        assert!(
            pos(&stdout, "Starting Service: Store") < pos(&stdout, "Running step 'First'")
                && pos(&stdout, "Service 'Store' is READY") < pos(&stdout, "TASK_REPLY"),
            "the Service starts when Step First is about to run (before its Job \
             Environments and its `Running step` line) and is READY before any Task:\n{stdout}"
        );
        assert!(
            pos(&stdout, "Running step 'Second'") < pos(&stdout, "Stopping Service: Store"),
            "the Service must outlive every Step in its scope:\n{stdout}"
        );
        assert!(stdout.contains("Service 'Store' stopped"), "{stdout}");
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
        assert_eq!(
            read_trace(&trace),
            vec!["task First-1 ECHO:First-1", "task First-2 ECHO:First-2"]
        );
    }

    /// Template Schemas §9.3 item 3 / §9 item 7 (conformance
    /// `service-udp-port-echo`): a Service whose only port is UDP is
    /// allocated a UDP port on loopback, reported with a `/udp` suffix in
    /// the endpoints line, becomes READY through its STDOUT check, and is
    /// reached by the Tasks with datagrams to `connectAddress`:`port`.
    #[test]
    fn test_job_service_udp_echo() {
        let (code, stdout, stderr) = run_service_template("service_job_udp.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let line = stdout
            .lines()
            .find(|l| l.contains("Service 'Udp' (scope: Step Ping) endpoints: "))
            .unwrap_or_else(|| panic!("no endpoints line in:\n{stdout}"));
        assert!(
            line.contains("dgram -> 127.0.0.1:") && line.trim_end().ends_with("/udp"),
            "the UDP port is suffixed /udp: {line}"
        );
        assert!(stdout.contains("UDP_BOUND"), "{stdout}");
        assert!(stdout.contains("Service 'Udp' is READY"), "{stdout}");
        assert!(stdout.contains("TASK_REPLY udp-echo:Ping-1"), "{stdout}");
        assert!(stdout.contains("TASK_REPLY udp-echo:Ping-2"), "{stdout}");
        assert!(
            pos(&stdout, "Service 'Udp' is READY") < pos(&stdout, "TASK_REPLY"),
            "{stdout}"
        );
        assert!(stdout.contains("Service 'Udp' stopped"), "{stdout}");
        assert!(stdout.contains("Chunks run: 2"), "{stdout}");
    }

    /// A metrics sink with a UDP ingest port: a Service with
    /// a UDP port and a TCP port and no `healthCheck` becomes READY
    /// through the default TCP_CONNECT, which probes the TCP port only
    /// (§9 item 7, §9.4 item 2). The endpoints line suffixes only the UDP
    /// port; the Task reaches both ports.
    #[test]
    fn test_job_service_mixed_tcp_udp_default_health_check_probes_tcp_only() {
        let (code, stdout, stderr) = run_service_template("service_job_tcp_udp.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let line = stdout
            .lines()
            .find(|l| l.contains("Service 'Metrics' (scope: Step Report) endpoints: "))
            .unwrap_or_else(|| panic!("no endpoints line in:\n{stdout}"));
        let (ingest, api) = line
            .split_once("endpoints: ")
            .unwrap()
            .1
            .split_once(", ")
            .unwrap();
        assert!(
            ingest.starts_with("ingest -> 127.0.0.1:") && ingest.trim_end().ends_with("/udp"),
            "{line}"
        );
        assert!(
            api.starts_with("api -> 127.0.0.1:") && !api.contains("/udp"),
            "{line}"
        );
        assert!(stdout.contains("SINK_LISTENING"), "{stdout}");
        assert!(stdout.contains("Service 'Metrics' is READY"), "{stdout}");
        assert!(
            stdout.contains("TASK_REPLY COUNT=2 frame-1,frame-2"),
            "{stdout}"
        );
        assert!(stdout.contains("Chunks run: 1"), "{stdout}");
    }

    /// RFC 0009 Basic Example "A coordinator that owns one Step's state": a Service
    /// scoped to one Step with a STDOUT health check starts (onEnter, onRun) before the
    /// Step's first Task and stops (onExit) once the Step's three Tasks are done, before
    /// the next Step runs (constraints 3, 6, 7).
    #[test]
    fn test_step_service_stdout_lifecycle_brackets_the_step() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_step_stdout.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'Coordinator' is READY: coordinator listening"),
            "{stdout}"
        );
        assert_eq!(
            read_trace(&trace),
            vec![
                "service enter",
                "service run",
                "task 1 assignment 1",
                "task 2 assignment 2",
                "task 3 assignment 3",
                "service exit",
                "after task",
            ]
        );
        assert!(
            pos(&stdout, "Stopping Service: Coordinator") < pos(&stdout, "Running step 'After'"),
            "{stdout}"
        );
        assert!(stdout.contains("Chunks run: 4"), "{stdout}");
    }

    /// COMMAND health check, phase 1: `onHealthCheck` runs concurrently with
    /// `onRun` (tagged `[onHealthCheck]`), fails while the connection is
    /// refused, and makes the Service READY when it exits 0.
    #[test]
    fn test_command_health_check() {
        let (code, stdout, stderr) = run_service_template("service_command_health_check.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "health check: COMMAND (readinessTimeoutSeconds 60, readinessIntervalSeconds 1, \
                 healthIntervalSeconds 30, failureThreshold 3)"
            ),
            "{stdout}"
        );
        // Every line of the Service Session carries the Service tag; the
        // concurrent check's lines carry its action tag after it (Template
        // Schemas §9.7.1 rule 3), while onRun's carry the Service tag
        // alone.
        assert!(
            stdout.contains("[Service Slow] [onHealthCheck] CHECK_OK"),
            "{stdout}"
        );
        assert!(
            stdout.contains("\t[Service Slow] SLOW_LISTENING"),
            "{stdout}"
        );
        assert!(stdout.contains("Service 'Slow' is READY"), "{stdout}");
        assert!(
            pos(&stdout, "SLOW_LISTENING") < pos(&stdout, "Service 'Slow' is READY"),
            "{stdout}"
        );
        assert!(stdout.contains("TASK_GOT hello"), "{stdout}");
    }

    /// Template Schemas §9.4 after READY and How Jobs Are Run "Service
    /// failure and restart" step 2: a COMMAND probe fails
    /// `failureThreshold` times after Task 1 makes the service sick; the
    /// instance is UNHEALTHY, `onRun` is canceled, and with `maxRestarts:
    /// 1` / `KEEP` a second instance is relaunched in the same Service
    /// Session and serves Tasks 2 and 3. Task 1 completes against instance
    /// 1 (conformance
    /// `service-health-command-fails-after-ready-relaunches`).
    #[test]
    fn test_health_command_fails_after_ready_relaunches() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_health_command_fails.yaml",
            &["-p", &format!("MarkerDir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let unhealthy =
            "Service 'Store' (scope: Step Work) is UNHEALTHY: 2 consecutive health probes \
                         failed (failureThreshold: 2); last probe: onHealthCheck exit code: 1";
        assert!(stdout.contains(unhealthy), "{stdout}");
        assert!(
            stdout.contains(
                "Service 'Store' (scope: Step Work) is UNREADY: instance UNHEALTHY: 2 consecutive \
                 health probes failed (failureThreshold: 2); last probe: onHealthCheck exit \
                 code: 1 (completedTasks: KEEP)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Relaunching Service 'Store' onRun in its Service Session (relaunch 1 of 1): \
                 instance UNHEALTHY"
            ),
            "{stdout}"
        );
        // The Session's own lines: the probe failures and the forced cancel.
        assert!(
            stdout.contains("[Service Store] [onHealthCheck] CHECK_UNHEALTHY"),
            "{stdout}"
        );
        assert!(!stdout.contains("Canceling the running Task"), "{stdout}");
        for needle in [
            "INSTANCE 1 LISTENING",
            "TASK 1 GOT INSTANCE 1",
            "TASK 1 INSTANCE 1 DONE",
            "INSTANCE 2 LISTENING",
            "TASK 2 INSTANCE 2 DONE",
            "TASK 3 INSTANCE 2 DONE",
        ] {
            assert!(stdout.contains(needle), "missing {needle}: {stdout}");
        }
        assert!(!stdout.contains("TASK 2 GOT INSTANCE 1"), "{stdout}");
        assert!(
            pos(&stdout, unhealthy) < pos(&stdout, "INSTANCE 2 LISTENING"),
            "{stdout}"
        );
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
    }

    /// Template Schemas §9.4 item 6: two failures below a
    /// `failureThreshold` of 3, then a success, leave the instance READY;
    /// nothing is relaunched and every Task is served by instance 1
    /// (conformance `service-health-threshold-tolerates-blips`).
    #[test]
    fn test_health_threshold_tolerates_blips() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_health_threshold_blips.yaml",
            &[
                "--verbose",
                "-p",
                &format!("MarkerDir={}", dir.path().display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        for needle in [
            "[Service Store] [onHealthCheck] CHECK_BLIP 1",
            "[Service Store] [onHealthCheck] CHECK_BLIP 2",
            "[Service Store] [onHealthCheck] CHECK_OK 3",
            // --verbose: the probe timeline, as the runtime counts it.
            "[Service Store] Service 'Store' health probe failed (1 of 3): onHealthCheck exit code: 1",
            "[Service Store] Service 'Store' health probe failed (2 of 3): onHealthCheck exit code: 1",
            "[Service Store] Service 'Store' health probe ok; failure count reset from 2",
            "[Service Store] Service 'Store' health probe ok",
            "TASK 1 INSTANCE 1 DONE",
            "TASK 2 INSTANCE 1 DONE",
            "TASK 3 INSTANCE 1 DONE",
        ] {
            assert!(stdout.contains(needle), "missing {needle}: {stdout}");
        }
        assert!(!stdout.contains("INSTANCE 2"), "{stdout}");
        assert!(!stdout.contains("UNHEALTHY"), "{stdout}");
        assert!(!stdout.contains("Relaunching"), "{stdout}");
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
    }

    /// With `--verbose`, a READY message or an `openjd_fail` reason
    /// that holds a health probe phrase prints exactly the lines a plain
    /// one does: the runtime's tagged READY and `openjd_fail` records are
    /// not probe results, so they are not printed beside the CLI's own
    /// lines.
    #[test]
    fn test_verbose_prints_service_text_holding_a_probe_phrase_once() {
        let dir = TempDir::new().unwrap();
        let lines_with_mark = |msg: &str| {
            let marker = dir.path().join(format!("go-{}", msg.len()));
            let (code, stdout, stderr) = run_service_template(
                "service_probe_phrase_in_service_text.yaml",
                &[
                    "--verbose",
                    "-p",
                    &format!("Msg={msg}"),
                    "-p",
                    &format!("Marker={}", marker.display()),
                ],
            );
            assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
            assert_eq!(
                stdout.matches(&format!("is READY: {msg}")).count(),
                1,
                "{stdout}"
            );
            assert!(
                !stdout.contains("[Service S] Canceling Service 'S'"),
                "{stdout}"
            );
            // Each line holding the message, without its timestamp and with
            // the message replaced, so runs with different messages compare.
            let mut lines: Vec<String> = stdout
                .lines()
                .filter(|l| l.contains("MARK"))
                .map(|l| {
                    l.split_once('\t')
                        .map_or(l, |(_, t)| t)
                        .replace(msg, "<MSG>")
                })
                .collect();
            lines.sort();
            lines
        };
        let plain = lines_with_mark("plain MARK");
        assert!(
            plain.iter().any(|l| l.contains("is READY: <MSG>"))
                && plain.iter().any(|l| l.contains("openjd_fail: <MSG>")),
            "{plain:?}"
        );
        for msg in [
            "health probe ok MARK",
            "health probe failed (1 of 2): MARK",
            "is not yet READY: MARK",
        ] {
            assert_eq!(lines_with_mark(msg), plain, "{msg}");
        }
    }

    /// `--verbose` shows every probe record of an attached Service
    /// whose tag, from its `--environment` label, holds `] `, quotes and
    /// spaces; the prefix the CLI removes to recognize a probe result is
    /// the record's own.
    #[test]
    fn test_verbose_shows_probe_records_of_a_service_whose_label_holds_brackets() {
        let probes = TempDir::new().unwrap();
        let labels = TempDir::new().unwrap();
        // Windows file names cannot hold `"`.
        let odd = labels.path().join(if cfg!(windows) {
            "a] [b it's"
        } else {
            "a] [b \"q\" it's"
        });
        std::fs::create_dir(&odd).unwrap();
        let env_path = odd.join("env.yaml");
        std::fs::copy(
            templates_dir().join("service_probe_records_env.yaml"),
            &env_path,
        )
        .unwrap();
        let env_path = env_path.to_str().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_probe_records_consumer.yaml",
            &[
                "--verbose",
                "--environment",
                env_path,
                "-p",
                &format!("ProbeDir={}", probes.path().display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("TASK_SAW_PROBES"), "{stdout}");
        let tag = format!("[Service Probed (from {env_path})] Service 'Probed' ");
        for shape in [
            "is not yet READY: onHealthCheck exit code: 1",
            "health probe failed (1 of 3): onHealthCheck exit code: 1",
            "health probe ok; failure count reset from 1",
        ] {
            assert_eq!(
                stdout.matches(&format!("\t{tag}{shape}\n")).count(),
                1,
                "missing {shape}: {stdout}"
            );
        }
        assert!(
            stdout.contains(&format!("\t{tag}health probe ok\n")),
            "{stdout}"
        );
    }

    /// TCP_CONNECT after READY: the service closes its listener and hangs.
    /// Two refused connections make the instance UNHEALTHY; `onRun` is
    /// canceled; with `maxRestarts` 0 the Service is FAILED and the Job
    /// fails before Task 2; `onExit` still runs (conformance
    /// `service-health-tcp-port-closed-while-process-hangs`).
    #[test]
    fn test_health_tcp_port_closed_while_process_hangs_fails_the_job() {
        let (code, stdout, stderr) =
            run_service_template("service_health_tcp_port_closed.yaml", &["--verbose"]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        for needle in [
            "STORE_LISTENING",
            "TASK 1 GOT hello",
            "STORE_LISTENER_CLOSED",
            "STORE_EXIT_RAN",
        ] {
            assert!(stdout.contains(needle), "missing {needle}: {stdout}");
        }
        assert!(!stdout.contains("TASK 2 GOT"), "{stdout}");
        assert!(
            stdout.contains(
                "Service 'Store' (scope: Step Work) is UNHEALTHY: 2 consecutive health probes failed \
                 (failureThreshold: 2); last probe: TCP connect to port 'main' (127.0.0.1:"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'Store' (scope: Step Work) is FAILED: instance UNHEALTHY: 2 consecutive"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains("0 of 0 relaunch(es) used (restartPolicy.maxRestarts)"),
            "{stdout}"
        );
        // The terminal failure is stated once in the log (`is FAILED`) and
        // once in the Results; it is not echoed to stderr.
        assert!(!stderr.contains("ERROR: Service 'Store'"), "{stderr}");
        assert_eq!(
            stdout
                .matches("Service 'Store' (scope: Step Work) failed: instance UNHEALTHY")
                .count(),
            1,
            "{stdout}"
        );
        assert!(stdout.contains("Session ended with errors."), "{stdout}");
        // The launch line names the probed ports; the canceled instance's
        // exit is logged after UNHEALTHY and before the FAILED verdict.
        assert!(
            stdout.contains(
                "health check: TCP_CONNECT on main (readinessTimeoutSeconds 60, \
                 readinessIntervalSeconds 1, healthIntervalSeconds 1, failureThreshold 2)"
            ),
            "{stdout}"
        );
        let canceled = "Service 'Store' onRun (launch 1) canceled; exit code: N/A";
        assert!(
            pos(&stdout, "is UNHEALTHY") < pos(&stdout, canceled)
                && pos(&stdout, canceled) < pos(&stdout, "is FAILED"),
            "{stdout}"
        );
        // One `Starting Service` banner — the CLI's framed one — and the
        // Session's working directory on it.
        assert_eq!(
            stdout.matches("--------- Starting Service: Store").count(),
            1,
            "{stdout}"
        );
        assert!(
            !stdout.contains("[Service Store] --------- Starting Service"),
            "{stdout}"
        );
        assert!(
            !stdout.contains("[Service Store] --------- Ending Service"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'Store' working directory: "),
            "{stdout}"
        );
        // --verbose: every TCP_CONNECT probe result, attributed to the
        // Service Session — the refused connection before READY, then the
        // refused connections after the listener closed.
        assert!(
            stdout.contains(
                "[Service Store] Service 'Store' is not yet READY: TCP connect to port 'main' \
                 (127.0.0.1:"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "[Service Store] Service 'Store' health probe failed (1 of 2): TCP connect to \
                 port 'main' (127.0.0.1:"
            ),
            "{stdout}"
        );
        // Without --verbose the probe timeline is not printed.
        let (_, quiet, _) = run_service_template("service_health_tcp_port_closed.yaml", &[]);
        assert!(!quiet.contains("health probe ok"), "{quiet}");
        assert!(!quiet.contains("health probe failed"), "{quiet}");
    }

    /// STDOUT with `healthIntervalSeconds`: the heartbeat stops after Task
    /// 1; two silent intervals make the instance UNHEALTHY and, with
    /// `maxRestarts` 0, fail the Job (conformance
    /// `service-health-stdout-heartbeat-missed`).
    #[test]
    fn test_health_stdout_heartbeat_missed_fails_the_job() {
        let (code, stdout, stderr) = run_service_template(
            "service_health_stdout_heartbeat_missed.yaml",
            &["--verbose"],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        // --verbose: each silent interval is a failed probe, attributed to
        // the Service Session. (The heartbeat stops with Task 1, before a
        // post-READY beat could count as a passing probe.)
        assert!(
            stdout.contains(
                "[Service Store] Service 'Store' health probe failed (1 of 2): no \
                 openjd_service_ready line within 1s"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "health check: STDOUT (readinessTimeoutSeconds 60, healthIntervalSeconds 1, \
                 failureThreshold 2)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'Store' is READY: beat"),
            "{stdout}"
        );
        for needle in [
            "TASK 1 GOT hello",
            "STORE_HEARTBEAT_STOPPED",
            "STORE_EXIT_RAN",
        ] {
            assert!(stdout.contains(needle), "missing {needle}: {stdout}");
        }
        assert!(!stdout.contains("TASK 2 GOT"), "{stdout}");
        assert!(
            stdout.contains(
                "Service 'Store' (scope: Step Work) is UNHEALTHY: 2 consecutive health probes failed \
                 (failureThreshold: 2); last probe: no openjd_service_ready line within 1s"
            ),
            "{stdout}"
        );
        // The verdict is printed once, by the CLI: the runtime's tagged
        // UNHEALTHY record is not a probe result, so --verbose does not
        // show it as well.
        assert_eq!(stdout.matches("is UNHEALTHY").count(), 1, "{stdout}");
        assert!(
            stdout.contains("Failed Service: Store (scope: Step Work): instance UNHEALTHY"),
            "{stdout}"
        );
    }

    /// STDOUT without `healthIntervalSeconds`: no heartbeat is expected, so
    /// a service that prints `openjd_service_ready` once and is then silent
    /// stays READY for every Task (conformance
    /// `service-health-stdout-no-heartbeat-configured`).
    #[test]
    fn test_health_stdout_no_heartbeat_configured_runs_every_task() {
        let (code, stdout, stderr) =
            run_service_template("service_health_stdout_no_heartbeat.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "health check: STDOUT (readinessTimeoutSeconds 60, no heartbeat after READY)"
            ),
            "{stdout}"
        );
        for needle in [
            "STORE_READY_ONCE",
            "TASK 1 SERVED AS 1",
            "TASK 2 SERVED AS 2",
            "TASK 3 SERVED AS 3",
        ] {
            assert!(stdout.contains(needle), "missing {needle}: {stdout}");
        }
        assert!(!stdout.contains("UNHEALTHY"), "{stdout}");
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
    }

    /// Constraint 2: a Service that lists `service:Back` and reads Back's
    /// endpoint starts only once Back is READY, and sees its endpoint.
    #[test]
    fn test_service_depending_on_an_earlier_service_starts_after_it() {
        let (code, stdout, stderr) = run_service_template("service_reference_chain.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            pos(&stdout, "Service 'Back' is READY") < pos(&stdout, "Starting Service: Front"),
            "Front must not start before Back is READY:\n{stdout}"
        );
        assert!(
            stdout.contains("FRONT_GOT_FROM_BACK BACK_VALUE"),
            "{stdout}"
        );
        assert!(stdout.contains("TASK_GOT front:BACK_VALUE"), "{stdout}");
        // Constraint 4: stopped in reverse start order.
        assert!(
            pos(&stdout, "Stopping Service: Front") < pos(&stdout, "Stopping Service: Back"),
            "{stdout}"
        );
    }

    /// Template Schemas §9.1 rule 1 / constraints 3 and 6: an opaque
    /// consumer. Step Use lists `service:Sidecar` and never references
    /// `Service.Sidecar.*`; the dependency alone puts it in the scope. The
    /// Sidecar is READY before Use's Task runs and is stopped (onExit run)
    /// once Use completes, before Unrelated runs.
    #[test]
    fn test_step_depending_on_a_service_without_referencing_it_is_in_its_scope() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("sidecar.up");
        let (code, stdout, stderr) = run_service_template(
            "service_dependency_without_reference.yaml",
            &["-p", &format!("MarkerFile={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'Sidecar' (scope: Step Use) endpoints: main -> "),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Service 'Sidecar' is READY") < pos(&stdout, "TASK_SEES_SIDECAR True"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "TASK_SEES_SIDECAR True") < pos(&stdout, "Stopping Service: Sidecar")
                && pos(&stdout, "[Service Sidecar] SIDECAR_EXIT")
                    < pos(&stdout, "Service 'Sidecar' stopped")
                && pos(&stdout, "Service 'Sidecar' stopped")
                    < pos(&stdout, "Running step 'Unrelated'"),
            "the Sidecar stops once Use completes, before Unrelated:\n{stdout}"
        );
        assert!(stdout.contains("UNRELATED_SEES_SIDECAR False"), "{stdout}");
        assert!(!marker.exists(), "onExit removed the marker");
    }

    /// §9 item 4 / constraints 2 and 4 / §9.1 rule 2: a Service -> Service
    /// dependency chain declared with no `Service.*` reference. Front lists
    /// service:Mid, Mid lists service:Back, Use lists service:Front. Scope
    /// flows through the chain (every Service is scoped to Step Use), Back
    /// is READY before Mid starts and Mid before Front, and they stop in
    /// reverse: Front, Mid, Back.
    #[test]
    fn test_service_dependency_chain_without_references_orders_start_and_stop() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_dependency_chain_no_reference.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        for svc in ["Back", "Mid", "Front"] {
            assert!(
                stdout.contains(&format!(
                    "Service '{svc}' (scope: Step Use) endpoints: main -> "
                )),
                "{svc} is scoped to Use through the chain:\n{stdout}"
            );
        }
        assert!(
            pos(&stdout, "Service 'Back' is READY") < pos(&stdout, "Starting Service: Mid")
                && pos(&stdout, "Service 'Mid' is READY") < pos(&stdout, "Starting Service: Front")
                && pos(&stdout, "Service 'Front' is READY") < pos(&stdout, "TASK_RAN"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Stopping Service: Front") < pos(&stdout, "Stopping Service: Mid")
                && pos(&stdout, "Stopping Service: Mid") < pos(&stdout, "Stopping Service: Back"),
            "{stdout}"
        );
        assert_eq!(
            read_trace(&trace),
            [
                "back launch",
                "mid launch",
                "front launch",
                "task",
                "front exit",
                "mid exit",
                "back exit",
            ]
        );
    }

    /// Template Schemas §3.2 (RFC 0009): a dependency names a Step with
    /// `dependsOn` or a Service with `service`, so `:` is an ordinary
    /// character in a Step name even with SERVICE declared; `Use` lists a
    /// Step named `Layer: Beauty` and the Service and runs after both.
    #[test]
    fn test_colon_in_step_name_is_allowed_with_service() {
        let (code, stdout, stderr) =
            run_service_template("service_colon_step_name_allowed.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            pos(&stdout, "BEAUTY_STEP_RAN") < pos(&stdout, "USE_STEP_RAN"),
            "{stdout}"
        );
        assert!(stdout.contains("Running step 'Layer: Beauty'"), "{stdout}");
        // `check` and `summary` agree.
        let template = templates_dir().join("service_colon_step_name_allowed.yaml");
        let (code, _stdout, stderr) = run_cli(&["check", template.to_str().unwrap()]);
        assert_eq!(code, 0, "{stderr}");
        let (code, stdout, stderr) =
            run_cli(&["summary", template.to_str().unwrap(), "--step", "Use"]);
        assert_eq!(code, 0, "{stderr}");
        assert!(
            stdout.contains("Dependencies (2):\n- 'Layer: Beauty'\n- Service 'Store'\n"),
            "{stdout}"
        );
    }

    /// Template Schemas §3.2 item 4: without SERVICE the `service` key is
    /// gated like every other SERVICE property.
    #[test]
    fn test_service_key_without_service_is_gated() {
        let template = templates_dir().join("service_key_without_service_invalid.yaml");
        let (code, stdout, stderr) = run_cli(&["check", template.to_str().unwrap()]);
        assert_ne!(code, 0, "stdout:\n{stdout}");
        assert!(
            stderr.contains(
                "steps[1] -> dependencies[0] -> service:\n\tservice requires the SERVICE \
                 extension."
            ),
            "{stderr}"
        );
    }

    /// Template Schemas §3.2: an entry giving both keys is rejected.
    #[test]
    fn test_dependency_with_both_keys_is_rejected() {
        let template = templates_dir().join("service_dependency_both_keys_invalid.yaml");
        let (code, stdout, stderr) = run_cli(&["check", template.to_str().unwrap()]);
        assert_ne!(code, 0, "stdout:\n{stdout}");
        assert!(
            stderr.contains(
                "steps[1] -> dependencies[0]:\n\tmust have exactly one of 'dependsOn', 'step', \
                 'service', or 'environment', not both 'dependsOn' and 'service'."
            ),
            "{stderr}"
        );
    }

    /// Template Schemas §9 scope rule 3: a Step that references
    /// a Service it does not list in `dependencies` is rejected, and the
    /// message names the missing entry.
    #[test]
    fn test_reference_without_dependency_is_rejected_naming_the_missing_entry() {
        let template = templates_dir().join("service_reference_without_dependency_invalid.yaml");
        let (code, stdout, stderr) = run_cli(&["check", template.to_str().unwrap()]);
        assert_ne!(code, 0, "stdout:\n{stdout}");
        assert!(
            stderr.contains(
                "steps[1] -> script -> actions -> onRun -> args[2]:\n\tFailed to parse \
                 interpolation expression at [0, 29]. Step 'Render' references \
                 Service.Cache.main.port but does not list service: Cache in dependencies."
            ),
            "{stderr}"
        );
    }

    /// Constraint 2: Services neither of which depends on the other start
    /// concurrently — each takes ~2 s to become READY and both launch before
    /// either is READY.
    #[test]
    fn test_independent_services_start_concurrently() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_concurrent_start.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let lines = read_trace(&trace);
        let stamp = |event: &str| -> f64 {
            lines
                .iter()
                .find(|l| l.starts_with(event))
                .and_then(|l| l.rsplit(' ').next())
                .and_then(|t| t.parse().ok())
                .unwrap_or_else(|| panic!("missing {event:?} in trace {lines:?}"))
        };
        assert!(
            stamp("Beta launch") < stamp("Alpha ready")
                && stamp("Alpha launch") < stamp("Beta ready"),
            "launches must overlap: {lines:?}"
        );
        assert!(stdout.contains("TASK_RAN"), "{stdout}");
    }

    /// RFC 0009 Basic Example "A queue-supplied cache with client
    /// configuration": an external Service from an Environment Template
    /// attached with `--environment`, published to Tasks of a Job Template
    /// that does not use SERVICE through a TASK-scoped Environment's
    /// variables; the template's own parameter reaches the Service.
    #[test]
    fn test_external_service_from_environment_template() {
        let tdir = templates_dir();
        let env_path = tdir.join("service_external_cache.yaml");
        let env_path = env_path.to_str().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_external_consumer.yaml",
            &[
                "--environment",
                env_path,
                "-p",
                "CachePayload=from-the-queue",
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        // An external Service is logged with its document.
        assert!(
            pos(
                &stdout,
                &format!("Service 'Cache' (from {env_path}) is READY")
            ) < pos(&stdout, "Entering Environment: CacheClient"),
            "{stdout}"
        );
        assert!(
            stdout.contains("FRAME 1 CACHE_SAYS from-the-queue"),
            "{stdout}"
        );
        // An external Service's lines are tagged with its document too.
        assert!(
            stdout.contains(&format!(
                "\t[Service Cache (from {env_path})] CACHE_LISTENING"
            )),
            "{stdout}"
        );
        assert!(
            stdout.contains("FRAME 2 CACHE_SAYS from-the-queue"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Exiting Environment: CacheClient")
                < pos(
                    &stdout,
                    &format!("Stopping Service: Cache (from {env_path})")
                ),
            "{stdout}"
        );
    }

    /// Exploratory report bug B1 / Template Schemas §1.2 item 3: an attached
    /// Environment Template's strings are evaluated under *its* extensions.
    /// The queue's client Environment composes `KV_ADDR` with
    /// `join_host_port` (a `SERVICE` function) in `variables`, `onEnter`,
    /// and `onExit`; the Job Template declares no extensions at all. Before
    /// the fix the run failed with `Failed to resolve env var 'KV_ADDR':
    /// Unknown function: 'join_host_port'`.
    #[test]
    fn test_attached_environment_uses_its_own_extensions_not_the_jobs() {
        let tdir = templates_dir();
        let env_path = tdir.join("service_external_kv_join.yaml");
        let env_path = env_path.to_str().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_external_kv_consumer.yaml",
            &["--environment", env_path],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            !stderr.contains("Unknown function: 'join_host_port'"),
            "stderr:\n{stderr}"
        );
        // variables, onEnter, and onExit of the attached Environment all
        // resolved `join_host_port`, and the Task read the composed value.
        let port_of = |needle: &str| -> String {
            let at = pos(&stdout, needle) + needle.len();
            stdout[at..]
                .trim_start()
                .split(['\n', '\r'])
                .next()
                .unwrap()
                .rsplit(':')
                .next()
                .unwrap()
                .to_string()
        };
        let enter_port = port_of("KVCLIENT_ENTER 127.0.0.1:");
        let exit_port = port_of("KVCLIENT_EXIT 127.0.0.1:");
        assert_eq!(enter_port, exit_port, "{stdout}");
        assert!(
            enter_port.parse::<u16>().is_ok(),
            "port in {enter_port:?}:\n{stdout}"
        );
        assert!(stdout.contains("TASK_GOT KV_SAYS hello"), "{stdout}");
        assert!(
            pos(&stdout, &format!("Service 'Kv' (from {env_path}) is READY"))
                < pos(&stdout, "Entering Environment: KvClient"),
            "{stdout}"
        );
        assert!(stdout.contains("Chunks run: 1"), "{stdout}");
    }

    /// The inverse of the previous test: a Job Template that declares
    /// `SERVICE` attaches a plain `[EXPR]`-only Environment Template. The
    /// attached Environment is evaluated under its own profile (its `upper()`
    /// works), the Job's Service and Tasks under the Job's, and the Service
    /// Session enters the attached Job Environment too (it is `ALWAYS`: a
    /// document without `ENV_PARAMS` has only `ALWAYS` Environments).
    #[test]
    fn test_plain_environment_template_attached_to_a_service_job() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let tdir = templates_dir();
        let env_path = tdir.join("env_plain_expr_greeting.yaml");
        let env_path = env_path.to_str().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_tcp.yaml",
            &[
                "--environment",
                env_path,
                "-p",
                &format!("TraceFile={}", trace.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        // Entered once in the Service Session (before the Service is READY)
        // and once in the Task Session. Store's scope is Steps First, Second,
        // so its Service Session opens once Step First is about to run —
        // after the Task Session entered the Job Environments.
        assert_eq!(
            stdout
                .matches("GREETING_ENTER HELLO FROM THE QUEUE")
                .count(),
            2,
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Starting Service: Store")
                < pos(&stdout, "[Service Store] GREETING_ENTER")
                && pos(&stdout, "[Service Store] GREETING_ENTER")
                    < pos(&stdout, "Service 'Store' is READY"),
            "{stdout}"
        );
        assert!(stdout.contains("TASK_REPLY ECHO:Second"), "{stdout}");
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
    }

    /// Exploratory report stumble S6: a Service's `onEnter` prints
    /// `openjd_redacted_env: SECRET=hunter2` but the Job Template declares no
    /// `REDACTED_ENV_VARS`. The directive is dropped, and the run log says
    /// so with one warning in the Service Session's output stream (tagged
    /// `[Service Vault]`, naming `SECRET` and never `hunter2`), the Service's
    /// own `onRun` sees `SECRET` unset while the plain `openjd_env` next to
    /// it is honored, and the Task — which never sees a Service's variables —
    /// sees it unset too.
    #[test]
    fn test_service_on_enter_redacted_env_without_the_extension_warns() {
        let (code, stdout, stderr) =
            run_service_template("service_redacted_env_no_extension.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let warning = "[Service Vault] Received openjd_redacted_env for 'SECRET' but the \
                       REDACTED_ENV_VARS extension is not declared; the variable is not set.";
        assert_eq!(stdout.matches(warning).count(), 1, "{stdout}");
        // The warning comes with the redacted directive line, before onRun.
        assert!(
            pos(&stdout, warning)
                < pos(
                    &stdout,
                    "[Service Vault] openjd_redacted_env: SECRET=********"
                )
                && pos(&stdout, warning) < pos(&stdout, "VAULT_SECRET UNSET"),
            "{stdout}"
        );
        assert!(!stdout.contains("hunter2"), "{stdout}");
        assert!(!stderr.contains("hunter2"), "{stderr}");
        assert!(
            stdout.contains("[Service Vault] VAULT_SECRET UNSET"),
            "{stdout}"
        );
        assert!(
            stdout.contains("[Service Vault] VAULT_NOTE set-in-onEnter"),
            "{stdout}"
        );
        assert!(stdout.contains("TASK_SECRET UNSET"), "{stdout}");
        assert!(stdout.contains("Chunks run: 1"), "{stdout}");
    }

    /// Template Schemas §1.2.2 item 3: Service names are scoped to their
    /// document. The RFC's Valkey Job Template (inline Service `Cache`) is
    /// submitted with the RFC's queue-cache attachment (external Service
    /// `Cache`): both start, on different ports, and each consumer reaches
    /// its own document's Service — the Task through `Service.Cache.*` (the
    /// Job Template's), the attached client Environment's `VALKEY_HOST` /
    /// `VALKEY_PORT` through the external one.
    #[test]
    fn test_same_named_services_in_two_documents_stay_distinct() {
        let tdir = templates_dir();
        let env_path = tdir.join("service_same_name_queue_cache.yaml");
        let env_path = env_path.to_str().unwrap();
        let (code, stdout, stderr) =
            run_service_template("service_same_name_job.yaml", &["--environment", env_path]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");

        // Two Services named Cache, each labeled by its document in the log.
        // Neither depends on the other, so they start concurrently and the
        // order of their endpoint lines is not fixed.
        let external = format!("Service 'Cache' (from {env_path})");
        assert!(
            stdout.contains(&format!(
                "{external} (scope: every Step) endpoints: main -> 127.0.0.1:"
            )),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'Cache' (scope: Step ProcessFrames) endpoints: main -> 127.0.0.1:"
            ),
            "{stdout}"
        );
        assert!(stdout.contains(&format!("{external} is READY")), "{stdout}");
        assert!(stdout.contains("\tService 'Cache' is READY"), "{stdout}");
        assert_eq!(
            stdout.matches("is READY").count(),
            2,
            "exactly two Services became READY: {stdout}"
        );
        assert!(
            stdout.contains(&format!("Starting Service: Cache (from {env_path})")),
            "{stdout}"
        );
        assert!(stdout.contains("Starting Service: Cache\n"), "{stdout}");

        // Each listener announced its own port; the Task reached each one
        // through its own document's Service and the ports differ.
        let port_after = |marker: &str| -> u16 {
            let at = pos(&stdout, marker);
            stdout[at + marker.len()..]
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let job_port = port_after("JOB_CACHE_LISTENING ");
        let queue_port = port_after("QUEUE_CACHE_LISTENING ");
        assert_ne!(job_port, queue_port, "{stdout}");
        for frame in 1..=2 {
            assert!(
                stdout.contains(&format!(
                    "FRAME {frame} JOB_TEMPLATE_CACHE {job_port} SAYS JOB_CACHE"
                )),
                "{stdout}"
            );
            assert!(
                stdout.contains(&format!(
                    "FRAME {frame} QUEUE_CACHE {queue_port} SAYS QUEUE_CACHE"
                )),
                "{stdout}"
            );
            assert!(
                stdout.contains(&format!("FRAME {frame} PORTS_DIFFER True")),
                "{stdout}"
            );
        }
        // The client Environment resolved the external Cache's port, not
        // the Job Template's.
        assert!(
            pos(&stdout, &format!("{external} is READY"))
                < pos(&stdout, "Entering Environment: CacheClient"),
            "{stdout}"
        );
        // Both stopped, in reverse start order: the Job Template's first.
        assert!(
            pos(&stdout, "Stopping Service: Cache\n")
                < pos(
                    &stdout,
                    &format!("Stopping Service: Cache (from {env_path})")
                ),
            "{stdout}"
        );
        assert!(
            stdout.contains("All actions completed successfully!"),
            "{stdout}"
        );
    }

    /// As above, with the Job Template's same-named inline Service scoped to
    /// Step Work (the only Step that lists it): the Task's
    /// `Service.Cache.*` is the inline `Cache` (names are per document), the attached
    /// Environment's variables the queue's, and the inline `Cache` stops
    /// before Step Done, which is outside its scope.
    #[test]
    fn test_step_scoped_service_named_like_an_external_service() {
        let tdir = templates_dir();
        let env_path = tdir.join("service_same_name_queue_cache.yaml");
        let env_path = env_path.to_str().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_same_name_step_service.yaml",
            &[
                "--environment",
                env_path,
                "-p",
                "QueueCachePayload=FROM_QUEUE",
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let external = format!("Service 'Cache' (from {env_path})");
        assert!(
            stdout.contains(&format!("{external} (scope: every Step) endpoints:")),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'Cache' (scope: Step Work) endpoints:"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'Cache' is READY: step cache on"),
            "{stdout}"
        );
        let port_after = |marker: &str| -> u16 {
            let at = pos(&stdout, marker);
            stdout[at + marker.len()..]
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let step_port = port_after("Service 'Cache' is READY: step cache on ");
        let queue_port = port_after("QUEUE_CACHE_LISTENING ");
        assert_ne!(step_port, queue_port, "{stdout}");
        assert!(
            stdout.contains(&format!("STEP_CACHE {step_port} SAYS STEP_CACHE")),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("QUEUE_CACHE {queue_port} SAYS FROM_QUEUE")),
            "{stdout}"
        );
        assert!(stdout.contains("PORTS_DIFFER True"), "{stdout}");
        // The inline Cache stops with its scope, before Step Done runs and
        // before the every-Step external one.
        assert!(
            pos(&stdout, "Stopping Service: Cache\n") < pos(&stdout, "Running step 'Done'"),
            "{stdout}"
        );
        assert!(stdout.contains("DONE_STEP_RAN"), "{stdout}");
        assert!(
            pos(&stdout, "Stopping Service: Cache\n")
                < pos(
                    &stdout,
                    &format!("Stopping Service: Cache (from {env_path})")
                ),
            "{stdout}"
        );
    }

    /// "Service failure and restart" with `completedTasks: RERUN`: the
    /// running Task is canceled (not a Task failure), `onRun` is relaunched
    /// in the same Service Session, and every completed Task of the Step
    /// runs again in a new Task Session.
    #[test]
    fn test_rerun_relaunch_requeues_completed_tasks() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_relaunch.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("MarkerFile={}", marker.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'Flaky' (scope: Step Work) is UNREADY: onRun exited while the scope \
                 still had work (exit code: 1) (completedTasks: RERUN)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Canceling the running Task of Step 'Work': a Service with completedTasks: RERUN \
                 is UNREADY; the Task returns to the queue"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Relaunching Service 'Flaky' onRun in its Service Session (relaunch 1 of 1)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Returning Step(s) 'Work' to the queue (their completed Tasks run again): \
                 Service(s) with completedTasks: RERUN covering them were relaunched\n"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains("New Task Session for the requeued Tasks"),
            "{stdout}"
        );
        assert!(
            stdout.contains("All actions completed successfully!"),
            "{stdout}"
        );
        // Task 1 completed, Task 2 was canceled, then Tasks 1-3 ran again.
        assert!(stdout.contains("Chunks run: 4"), "{stdout}");
        let lines = read_trace(&trace);
        assert_eq!(
            lines.iter().filter(|l| *l == "service launch").count(),
            2,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|l| *l == "task 1 done").count(),
            2,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|l| *l == "task 2 done").count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|l| *l == "task 3 done").count(),
            1,
            "{lines:?}"
        );
        let crash = lines.iter().position(|l| l == "service crash").unwrap();
        assert!(
            lines[..crash].contains(&"task 2 start".to_string())
                && !lines[..crash].contains(&"task 2 done".to_string()),
            "the crash must land while Task 2 runs: {lines:?}"
        );
    }

    /// `RERUN` on a Service whose scope is every Step (a Job Environment
    /// references it) returns every Step to pending ("Service failure and
    /// restart" step 7): Step A's completed Task runs again. Helper is
    /// scoped to Step B, whose Task was running, so its scope never
    /// completed: its Service Session continues across the RERUN
    /// (constraint 6) and is not started again (constraint 8 applies only
    /// to a Session that ended).
    #[test]
    fn test_rerun_on_every_step_service_returns_every_step_to_pending() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_job_scope.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("MarkerFile={}", marker.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Returning Step(s) 'A', 'B' to the queue (their completed Tasks run again): \
                 Service(s) with completedTasks: RERUN covering them were relaunched\n"
            ),
            "{stdout}"
        );
        assert_eq!(stdout.matches("Running step 'A'").count(), 2, "{stdout}");
        // The CLI's own banner (`\t--------- …`), one per Service Session
        // opened; the Session's tagged `[Service Helper] --------- Starting
        // Service: Helper` line follows each.
        assert_eq!(
            stdout
                .matches("\t--------- Starting Service: Helper")
                .count(),
            1,
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches("\t--------- Starting Service: Shared")
                .count(),
            1,
            "{stdout}"
        );
        // A1 ran, B1 was canceled, then A1, B1, B2 ran.
        assert!(stdout.contains("Chunks run: 4"), "{stdout}");
        let lines = read_trace(&trace);
        // Shared's relaunch runs in the background while the Task Session
        // is torn down, so the two "shared launch" lines are checked by
        // count rather than by position.
        assert_eq!(
            lines.iter().filter(|l| *l == "shared launch").count(),
            2,
            "{lines:?}"
        );
        let without_launches: Vec<&String> =
            lines.iter().filter(|l| *l != "shared launch").collect();
        assert_eq!(
            without_launches,
            vec![
                "task A1 start",
                "task A1 done",
                "helper launch",
                "task B1 start",
                "shared crash",
                "task A1 start",
                "task A1 done",
                "task B1 start",
                "task B1 done",
                "task B2 start",
                "task B2 done",
                "helper exit",
            ]
        );
    }

    /// "Service failure and restart" with `completedTasks: KEEP`: the
    /// running Task continues and completes, completed Tasks stand, the
    /// Service is relaunched before the next Task is gated on it.
    #[test]
    fn test_keep_crash_lets_tasks_continue() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_keep_crash.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("MarkerFile={}", marker.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("(completedTasks: KEEP)")
                && stdout.contains("Relaunching Service 'Flaky' onRun in its Service Session"),
            "{stdout}"
        );
        assert!(!stdout.contains("Canceling the running Task"), "{stdout}");
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
        let lines = read_trace(&trace);
        assert_eq!(
            lines,
            vec![
                "service launch",
                "task 1 start",
                "task 1 done",
                "task 2 start",
                "service crash",
                "service launch",
                "task 2 done",
                "task 3 start",
                "task 3 done",
            ]
        );
    }

    /// A relaunch that begins a new Service Session changes the Service's
    /// endpoints (How Jobs Are Run "Service failure and restart" step 8): a
    /// Service that lists it is stopped and started again in a new Service
    /// Session with the new value (no attempt consumed; its own
    /// `completedTasks: KEEP` keeps its scope's completed Tasks), the Task
    /// Session, which entered an Environment that lists Back, is ended and
    /// the remaining Task runs in a new one that enters it again, and later
    /// Tasks resolve the new port. With `KEEP` on the relaunched Service,
    /// the Task running during the relaunch completes.
    #[test]
    fn test_new_session_restarts_dependents_and_ends_the_task_session() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_dependents.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Relaunching Service 'Back' onRun in its Service Session (relaunch 1 of 2)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Relaunching Service 'Back' in a new Service Session (relaunch 2 of 2): onRun \
                 exited before becoming READY (exit code: 7)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'Front' (scope: Step Work) is stopping: Service 'Back' began a new \
                 Service Session (completedTasks: KEEP; no relaunch attempt consumed)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'Front' (scope: Step Work) is starting again in a new Service Session: \
                 Service 'Back' is READY"
            ),
            "{stdout}"
        );
        // Front's stop is not a relaunch of its own: its first instance's
        // Session ends and a new one begins, within maxRestarts 0.
        assert!(!stdout.contains("Relaunching Service 'Front'"), "{stdout}");
        assert!(!stdout.contains("Returning Step(s)"), "{stdout}");
        assert!(
            stdout.contains(
                "Ending the Task Session: Service 'Back', Service 'Front' began a new Service \
                 Session, and the Session entered Environment 'Client', which lists one of them; \
                 the remaining Tasks run in a new Task Session\n"
            ),
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches("New Task Session for the remaining Tasks: ")
                .count(),
            1,
            "{stdout}"
        );
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");

        let lines = read_trace(&trace);
        let port_of = |prefix: &str| -> String {
            lines
                .iter()
                .find(|l| l.starts_with(prefix))
                .and_then(|l| l.rsplit(' ').next())
                .unwrap_or_else(|| panic!("missing {prefix:?} in {lines:?}"))
                .to_string()
        };
        let old_port = port_of("back launch 1 port ");
        let new_port = port_of("back launch 3 port ");
        assert_ne!(old_port, new_port, "{lines:?}");
        assert_eq!(port_of("back launch 2 port "), old_port, "{lines:?}");
        // Back is Job-wide (the Client Environment lists it) and so is
        // READY before Client is entered; Front is scoped to Step Work (which
        // lists it) and starts when Work is about to run, after the Task
        // Session has entered Client. Front's own Service Session enters
        // Client too, since Client is ALWAYS and does not list Front
        // (Template Schemas §4 item 8), so each new Session of Front enters
        // it once more.
        let expected: Vec<String> = [
            format!("back launch 1 port {old_port}"),
            // Front, scoped to Work, is READY before the Task Session
            // enters Client: its own Session enters Client first.
            format!("env enter backport {old_port}"),
            format!("front launch backport {old_port}"),
            format!("env enter backport {old_port}"),
            format!("task 1 start backport {old_port}"),
            "task 1 done".to_string(),
            format!("task 2 start backport {old_port}"),
            "back crash".to_string(),
            format!("back launch 2 port {old_port}"),
            format!("back launch 3 port {new_port}"),
            "task 2 done".to_string(),
            format!("env enter backport {new_port}"),
            format!("front launch backport {new_port}"),
            format!("env enter backport {new_port}"),
            format!("task 3 start backport {new_port}"),
            "task 3 done".to_string(),
        ]
        .into_iter()
        .collect();
        assert_eq!(lines, expected);
    }

    /// The same template with Front's `completedTasks` omitted: a dependent
    /// that has not said its state survives a new instance is stopped and
    /// started again as a `RERUN` Service, so Work's completed Task returns
    /// to the queue and runs again against the new instances (How Jobs Are
    /// Run "Service failure and restart" step 8).
    #[test]
    fn test_new_session_dependent_without_completed_tasks_reruns_its_scope() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let counter = dir.path().join("counter");
        let original =
            std::fs::read_to_string(templates_dir().join("service_new_session_dependents.yaml"))
                .unwrap();
        // Drop Front's `completedTasks: KEEP` (the one following
        // `maxRestarts: 0`); Back's stays.
        let marker = "      maxRestarts: 0\n";
        let at = original.find(marker).unwrap() + marker.len();
        let keep = "      completedTasks: KEEP\n";
        let keep_at = at + original[at..].find(keep).unwrap();
        let template = format!(
            "{}{}",
            &original[..keep_at],
            &original[keep_at + keep.len()..]
        );
        assert_eq!(
            template.matches("\n      completedTasks: KEEP\n").count(),
            1,
            "{template}"
        );
        let path = dir.path().join("omitted.yaml");
        std::fs::write(&path, template).unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            path.to_str().unwrap(),
            "-p",
            &format!("TraceFile={}", trace.display()),
            "-p",
            &format!("CounterFile={}", counter.display()),
        ]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'Front' (scope: Step Work) is stopping: Service 'Back' began a new \
                 Service Session (completedTasks omitted, read as RERUN; no relaunch attempt \
                 consumed)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Returning Step(s) 'Work' to the queue (their completed Tasks run again): \
                 Service(s) with completedTasks: RERUN covering them were relaunched"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("Relaunching Service 'Front'"), "{stdout}");
        // Task 1 ran twice: once against the old instances, once again after
        // Front's restart; Tasks 2 and 3 once each after it.
        let lines = read_trace(&trace);
        let starts: Vec<&str> = lines
            .iter()
            .filter(|l| l.starts_with("task ") && l.contains(" start "))
            .map(|l| l.split(" start").next().unwrap())
            .collect();
        assert_eq!(
            starts,
            ["task 1", "task 2", "task 1", "task 2", "task 3"],
            "{lines:?}"
        );
    }

    /// "Service failure and restart" step 4 when the scope's last Task is
    /// already running: the Service's restarts run out mid-Task under
    /// `KEEP`, so the Service is FAILED and the running Task in its scope is
    /// canceled and fails, without a retry. A Step that depends on the scope
    /// must not run, and the Job fails.
    #[test]
    fn test_service_failed_during_last_task_fails_the_scope() {
        let (code, stdout, stderr) =
            run_service_template("service_fail_during_last_task.yaml", &[]);
        assert!(!stdout.contains("TASK_A_DONE"), "{stdout}");
        assert!(
            stdout.contains(
                "\tCanceling the running Task of Step 'A': a Service in whose scope it falls is \
                 FAILED; the Task fails and is not retried\n"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains("\tTask canceled; it fails with its Service's scope\n"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "is FAILED: onRun exited") < pos(&stdout, "Canceling the running Task"),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'S' (scope: Step A) is FAILED: onRun exited while the scope still had \
                 work (exit code: 1); 0 of 0 relaunch(es) used (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("STEP_B_MUST_NOT_RUN"), "{stdout}");
        assert!(
            stdout.contains("Service 'S' (scope: Step A) failed: onRun exited"),
            "{stdout}"
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// As above, but the running Task floods its output, which spends the
    /// runner's cooperative budget on every poll. The Service's failure must
    /// still cancel the Task at once, not when the Task's own 40 s timeout
    /// ends it.
    #[test]
    fn test_service_failed_during_a_flooding_task_cancels_it() {
        let start = std::time::Instant::now();
        let (code, stdout, stderr) =
            run_service_template("service_fail_during_flooding_task.yaml", &[]);
        let elapsed = start.elapsed();
        assert!(
            stdout.contains(
                "\tCanceling the running Task of Step 'A': a Service in whose scope it falls is \
                 FAILED; the Task fails and is not retried\n"
            ),
            "{}",
            without_flood(&stdout)
        );
        assert!(
            stdout.contains("\tTask canceled; it fails with its Service's scope\n"),
            "{}",
            without_flood(&stdout)
        );
        // The Service exits about 2 s in; the Task's timeout is 40 s.
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "took {elapsed:?}:\n{}",
            without_flood(&stdout)
        );
        assert_eq!(
            code,
            1,
            "stdout:\n{}\nstderr:\n{stderr}",
            without_flood(&stdout)
        );
    }

    /// `stdout` without the flooding Task's output lines, for a failure
    /// message.
    fn without_flood(stdout: &str) -> String {
        stdout
            .lines()
            .filter(|l| !l.ends_with("yyyyyyyy"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Lifecycle constraint 6 and "Service failure and restart": once S's
    /// scope (Step A) has completed, its end is decided, so neither a
    /// missed heartbeat, nor its onRun's own timeout, nor an `openjd_fail`
    /// line stops it while Client's onExit, which lists S, still runs. The
    /// onExit waits 3 s, then finds S's onRun alive; only then is S stopped.
    fn assert_service_stays_up_for_a_client_on_exit(mode: &str, run_timeout: &str) {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_stays_up_for_client_on_exit.yaml",
            &[
                "-p",
                &format!("Dir={}", dir.path().display()),
                "-p",
                &format!("Mode={mode}"),
                "-p",
                &format!("RunTimeout={run_timeout}"),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_CLIENT_EXIT=yes\n");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        assert!(alive < pos(&stdout, "\tTASK_B_DONE\n"), "{stdout}");
        for verdict in [
            "UNHEALTHY",
            "Canceling Service 'S'",
            "timed out",
            "is FAILED",
        ] {
            assert!(!stdout.contains(verdict), "{verdict}:\n{stdout}");
        }
    }

    #[test]
    fn test_service_stays_up_for_a_client_on_exit_after_its_scope_completes_heartbeat() {
        assert_service_stays_up_for_a_client_on_exit("heartbeat", "600");
    }

    #[test]
    fn test_service_stays_up_for_a_client_on_exit_after_its_scope_completes_timeout() {
        assert_service_stays_up_for_a_client_on_exit("timeout", "3");
    }

    #[test]
    fn test_service_stays_up_for_a_client_on_exit_after_its_scope_completes_fail() {
        assert_service_stays_up_for_a_client_on_exit("fail", "600");
    }

    /// "Service failure and restart": nothing observed after the scope has
    /// completed is a failure of the Service, an exit included. S's onRun
    /// exits with code 1 once Client's onExit has begun, after S's scope
    /// (Step A) has completed; S (`maxRestarts: 0`) is not FAILED and not
    /// relaunched, and the run goes on to B and succeeds.
    #[test]
    fn test_a_service_that_exits_after_its_scope_completes_is_not_failed() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_stays_up_for_client_on_exit.yaml",
            &[
                "-p",
                &format!("Dir={}", dir.path().display()),
                "-p",
                "Mode=exit",
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let gone = pos(&stdout, "\tSERVICE_ALIVE_AT_CLIENT_EXIT=no\n");
        assert!(gone < pos(&stdout, "\tTASK_B_DONE\n"), "{stdout}");
        for verdict in [
            "is FAILED",
            "Relaunching",
            "UNHEALTHY",
            "Canceling Service 'S'",
        ] {
            assert!(!stdout.contains(verdict), "{verdict}:\n{stdout}");
        }
    }

    /// The same for a stop under "Service failure and restart" step 8 that
    /// waits until the Task Session has exited Client, an Environment that
    /// lists Front: Front's end is decided when the stop is deferred, so
    /// its heartbeat check (1 s, threshold 1) does not stop it while
    /// Client's onExit runs, though Front stops its heartbeats once that
    /// onExit begins and the onExit connects to it 2.5 s later.
    #[test]
    fn test_new_session_dependent_stays_up_for_a_client_on_exit_while_its_stop_waits() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_dependent_stays_up_for_client_on_exit.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Ending the Task Session before stopping Service 'Front': the Session entered \
                 Environment 'Client', which lists it, and exits it while it still runs"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("UNHEALTHY"), "{stdout}");
        // Each Client onExit, the one before the deferred stop and the one
        // at the end of the run, reaches the Front instance it entered with,
        // and only then is that instance stopped. (Back's launches race Task
        // 1, so the rest of the trace's order is not fixed.)
        let trace = read_trace(&trace);
        let client_exits: Vec<&str> = trace
            .iter()
            .map(String::as_str)
            .filter(|l| l.starts_with("client exit") || *l == "front exit")
            .collect();
        assert_eq!(
            client_exits,
            [
                "client exit start",
                "client exit reached front True",
                "front exit",
                "client exit start",
                "client exit reached front True",
                "front exit",
            ],
            "{trace:?}\n{stdout}"
        );
    }

    /// A Service whose scope is every Step: its end is decided when the
    /// run's last Task returns, before the last Step's Environments exit, so
    /// its missed heartbeats (1 s, threshold 1) do not stop it while the
    /// onExit of StepClient, a Step Environment of a Step that lists it,
    /// still runs.
    #[test]
    fn test_job_wide_service_stays_up_for_a_step_environment_on_exit() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_for_step_environment_on_exit.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        assert!(!stdout.contains("UNHEALTHY"), "{stdout}");
    }

    /// The same when the scope completes because it failed: Task A fails, so
    /// the run stops and Step B never runs. Every Service's end is decided
    /// before Step A's Environments exit, so S's missed heartbeats do not
    /// stop it while StepClient's onExit runs.
    #[test]
    fn test_job_wide_service_stays_up_for_a_step_environment_on_exit_after_a_task_fails() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_for_step_environment_on_exit_after_a_failure.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(pos(&stdout, "\tTASK_A_FAILS\n") < alive, "{stdout}");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        assert!(!stdout.contains("UNHEALTHY"), "{stdout}");
        assert!(!stdout.contains("TASK_B_MUST_NOT_RUN"), "{stdout}");
    }

    /// The run fails while a Step's Environments exit: FailExit's onExit
    /// fails, so every scope is complete, and every Service's end is decided
    /// at that failure, before StepClient (which lists the job-wide Service
    /// S) exits next. S stops its heartbeats when StepClient's onExit
    /// begins, and is still up 3 s later.
    #[test]
    fn test_job_wide_service_stays_up_when_an_environment_on_exit_fails() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_an_environment_on_exit_fails.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stderr.contains(
                "ERROR: Environment teardown failed: Environment 'FailExit' onExit failed"
            ),
            "{stderr}"
        );
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(pos(&stdout, "\tFAIL_EXIT_ON_EXIT\n") < alive, "{stdout}");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        assert!(!stdout.contains("UNHEALTHY"), "{stdout}");
        assert!(!stdout.contains("TASK_B_MUST_NOT_RUN"), "{stdout}");
    }

    /// The run fails at the gate before Step B: T, scoped to B, exits before
    /// it is READY with no restarts. Every Service's end is decided at that
    /// failure, before JobClient (which lists the job-wide Service S) exits.
    /// S stops its heartbeats when JobClient's onExit begins, and is still
    /// up 3 s later.
    #[test]
    fn test_job_wide_service_stays_up_when_a_service_fails_at_a_gate() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_a_service_fails_at_a_gate.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let failed = pos(&stdout, "\tService 'T' (scope: Step B) is FAILED: ");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_JOB_CLIENT_EXIT=yes\n");
        assert!(failed < alive, "{stdout}");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        assert!(!stdout.contains("UNHEALTHY"), "{stdout}");
        assert!(!stdout.contains("TASK_B_MUST_NOT_RUN"), "{stdout}");
    }

    /// The run fails because a Step Environment cannot be entered:
    /// BadEnter's onEnter fails, so Task A does not run. Every Service's
    /// end is decided at that failure, before StepClient, entered before
    /// BadEnter, exits: S's missed heartbeats do not stop it while
    /// StepClient's onExit runs.
    #[test]
    fn test_job_wide_service_stays_up_when_an_environment_on_enter_fails() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_an_environment_on_enter_fails.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(pos(&stdout, "\tBAD_ENTER_ON_ENTER\n") < alive, "{stdout}");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        for absent in ["UNHEALTHY", "TASK_A_MUST_NOT_RUN", "TASK_B_MUST_NOT_RUN"] {
            assert!(!stdout.contains(absent), "{absent}:\n{stdout}");
        }
    }

    /// The run fails because a Service becomes FAILED during a Task: T, in
    /// Step A's scope with no restarts, exits while Task A runs, and the
    /// Task is canceled. Every Service's end is decided at that failure,
    /// before StepClient, a Step Environment of A, exits: S's missed
    /// heartbeats do not stop it while StepClient's onExit runs.
    #[test]
    fn test_job_wide_service_stays_up_when_a_service_fails_during_a_task() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_a_service_fails_during_a_task.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let canceled = pos(
            &stdout,
            "\tCanceling the running Task of Step 'A': a Service in whose scope it falls is FAILED",
        );
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(canceled < alive, "{stdout}");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        for absent in ["UNHEALTHY", "TASK_A_MUST_NOT_FINISH", "TASK_B_MUST_NOT_RUN"] {
            assert!(!stdout.contains(absent), "{absent}:\n{stdout}");
        }
    }

    /// A Service becomes FAILED during a Step's last Task, outside its scope:
    /// T (Steps A and C, no restarts) exits while B's only Task runs. The
    /// run then fails and runs no further Task, so every scope has completed
    /// when B's Task returns, and every Service's end is decided before B's
    /// Environments exit: S's missed heartbeats do not stop it while
    /// StepClient's onExit runs. The result names T, whose failure failed
    /// the run, not S.
    #[test]
    fn test_job_wide_service_stays_up_when_an_out_of_scope_service_fails_during_the_last_task() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_an_out_of_scope_service_fails_during_the_last_task.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let failed = pos(&stdout, "\tService 'T' (scope: Steps A, C) is FAILED: ");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(failed < pos(&stdout, "\tTASK_B_DONE\n"), "{stdout}");
        assert!(pos(&stdout, "\tTASK_B_DONE\n") < alive, "{stdout}");
        assert!(
            stdout.contains("Failed Service: T (scope: Steps A, C)"),
            "{stdout}"
        );
        for absent in ["UNHEALTHY", "Failed Service: S", "TASK_C_MUST_NOT_RUN"] {
            assert!(!stdout.contains(absent), "{absent}:\n{stdout}");
        }
    }

    /// A Step's Tasks end with an error: `--tasks` names a value outside A's
    /// parameter space, so `execute_step_tasks` fails and the run ends with
    /// that error. Every Service's end is decided before A's Environments
    /// exit: S's missed heartbeats do not stop it while StepClient's onExit
    /// runs.
    #[test]
    fn test_job_wide_service_stays_up_when_the_tasks_end_with_an_error() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_the_tasks_end_with_an_error.yaml",
            &[
                "-p",
                &format!("Dir={}", dir.path().display()),
                "--step",
                "A",
                "--tasks",
                r#"[{"N":"99"}]"#,
            ],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stderr.contains(
                "ERROR: Task parameter set 0: Parameter 'N' value '99' is not in the parameter \
                 space range."
            ),
            "{stderr}"
        );
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        for absent in ["UNHEALTHY", "TASK_A_MUST_NOT_RUN"] {
            assert!(!stdout.contains(absent), "{absent}:\n{stdout}");
        }
    }

    /// The Services stay watched while a Step's Environments exit: T exits
    /// (no restarts) during StepClient's onExit, so the run fails then and
    /// every Service's end is decided while that onExit still runs. S's
    /// missed heartbeats do not stop it, and the Results name T.
    #[test]
    fn test_job_wide_service_stays_up_when_a_service_fails_during_an_environment_exit() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_a_service_fails_during_an_environment_exit.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let failed = pos(&stdout, "\tService 'T' (scope: Steps A, C) is FAILED: ");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(
            pos(&stdout, "--------- Exiting Environment: StepClient\n") < failed,
            "{stdout}"
        );
        assert!(failed < alive, "{stdout}");
        assert!(
            stdout.contains("Failed Service: T (scope: Steps A, C)"),
            "{stdout}"
        );
        for absent in ["UNHEALTHY", "Failed Service: S", "TASK_C_MUST_NOT_RUN"] {
            assert!(!stdout.contains(absent), "{absent}:\n{stdout}");
        }
    }

    /// As above for a relaunch: T's background relaunch reaches FAILED (its
    /// last attempt exits before READY) during StepClient's onExit, the run
    /// fails then, and S stays up; the Results name T.
    #[test]
    fn test_job_wide_service_stays_up_when_a_relaunch_fails_during_an_environment_exit() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_stays_up_when_a_relaunch_fails_during_an_environment_exit.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let failed = pos(&stdout, "\tService 'T' (scope: Steps A, C) is FAILED: ");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(
            pos(&stdout, "--------- Exiting Environment: StepClient\n") < failed,
            "{stdout}"
        );
        assert!(failed < alive, "{stdout}");
        assert!(
            stdout.contains("Failed Service: T (scope: Steps A, C)"),
            "{stdout}"
        );
        for absent in ["UNHEALTHY", "Failed Service: S", "TASK_C_MUST_NOT_RUN"] {
            assert!(!stdout.contains(absent), "{absent}:\n{stdout}");
        }
    }

    /// While a Step's Environments exit, U fails with attempts left and is
    /// left to the next gate, and T then becomes FAILED. The Services stay
    /// watched after U's failure, so T's FAILED fails the run during
    /// StepClient's onExit, S stays up, the Results name T, and U, whose
    /// scope has completed with the run, is not relaunched.
    fn assert_stays_up_after_a_deferred_failure(template: &str, u_exit_in: &str) {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            template,
            &[
                "-p",
                &format!("Dir={}", dir.path().display()),
                "-p",
                &format!("UExitIn={u_exit_in}"),
            ],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let deferred = pos(&stdout, "[Service U] U_EXITS_WITH_ATTEMPTS_LEFT\n");
        let failed = pos(&stdout, "\tService 'T' (scope: Steps A, C) is FAILED: ");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_STEP_CLIENT_EXIT=yes\n");
        assert!(deferred < failed && failed < alive, "{stdout}");
        assert!(
            stdout.contains("Failed Service: T (scope: Steps A, C)"),
            "{stdout}"
        );
        for absent in [
            "UNHEALTHY",
            "Failed Service: S",
            "Relaunching Service 'U'",
            "U_LAUNCH_2",
            "TASK_C_MUST_NOT_RUN",
        ] {
            assert!(!stdout.contains(absent), "{absent}:\n{stdout}");
        }
    }

    #[test]
    fn test_job_wide_service_stays_up_when_a_service_fails_after_a_deferred_failure() {
        assert_stays_up_after_a_deferred_failure(
            "service_job_wide_stays_up_when_a_service_fails_after_a_deferred_failure.yaml",
            "StepClient",
        );
    }

    /// As above, with U's failure during the exit of Inner, an Environment
    /// that exits before StepClient.
    #[test]
    fn test_job_wide_service_stays_up_when_a_service_fails_after_a_deferred_failure_in_an_earlier_exit(
    ) {
        assert_stays_up_after_a_deferred_failure(
            "service_job_wide_stays_up_when_a_service_fails_after_a_deferred_failure.yaml",
            "Inner",
        );
    }

    /// As above, with U a RERUN Service.
    #[test]
    fn test_job_wide_service_stays_up_when_a_service_fails_after_a_deferred_rerun_failure() {
        assert_stays_up_after_a_deferred_failure(
            "service_job_wide_stays_up_when_a_service_fails_after_a_deferred_rerun_failure.yaml",
            "StepClient",
        );
    }

    /// Every Service that becomes FAILED at one gate is named in the
    /// Results, in the text output and in `--output json`.
    #[test]
    fn test_every_service_failed_at_one_gate_is_named_in_the_results() {
        let (code, stdout, stderr) =
            run_service_template("service_two_services_fail_at_one_gate.yaml", &[]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        for name in ["X1", "X2"] {
            assert!(
                stdout.contains(&format!("\nFailed Service: {name} (scope: Step A): ")),
                "{stdout}"
            );
        }
        assert!(!stdout.contains("TASK_A_MUST_NOT_RUN"), "{stdout}");
        let (code, stdout, stderr) = run_service_template(
            "service_two_services_fail_at_one_gate.yaml",
            &["--output", "json"],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let json = &stdout[stdout.rfind("\n{").map_or(0, |i| i + 1)..];
        let value: serde_json::Value = serde_json::from_str(json).expect("JSON result");
        let mut names: Vec<&str> = value["failed_services"]
            .as_array()
            .expect("failed_services")
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["X1", "X2"], "{stdout}");
    }

    /// Lifecycle constraint 3 across a move between Steps: S fails while the
    /// Task Session exits OnReqA, after Step B's gate; a gate runs again
    /// before B's Job Environments are entered, so SClient, which lists S,
    /// is entered only once S has been relaunched and is READY.
    #[test]
    fn test_a_service_failure_during_a_move_between_steps_is_gated() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_failure_during_a_move_between_steps_is_gated.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let relaunched = pos(
            &stdout,
            "\tRelaunching Service 'S' onRun in its Service Session (relaunch 1 of 2)",
        );
        let entered = pos(&stdout, "\tAT_SCLIENT_ENTER launches=2 alive=True\n");
        assert!(
            pos(&stdout, "[Service S] S_EXITS\n") < relaunched,
            "{stdout}"
        );
        assert!(relaunched < entered, "{stdout}");
        assert!(entered < pos(&stdout, "\tTASK_B_DONE\n"), "{stdout}");
    }

    /// A Service's onRun exits once its process exits, though a child it
    /// started still holds its stdout (How Jobs Are Run lifecycle
    /// constraint 10): A's exit is an instance failure, and A is relaunched
    /// while T's Task runs.
    #[test]
    fn test_a_service_leader_exit_is_seen_while_a_descendant_holds_its_output() {
        let dir = TempDir::new().unwrap();
        let start = std::time::Instant::now();
        let (code, stdout, stderr) = run_service_template(
            "service_leader_exit_with_descendant_holding_output.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        let elapsed = start.elapsed();
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let exits = pos(&stdout, "[Service A] A_LEADER_EXITS\n");
        let unready = pos(&stdout, "\tService 'A' (scope: Step T) is UNREADY: ");
        let relaunched = pos(
            &stdout,
            "\tRelaunching Service 'A' onRun in its Service Session",
        );
        let saw = pos(&stdout, "\tT_SAW_RELAUNCH\n");
        assert!(
            exits < unready && unready < relaunched && relaunched < saw,
            "{stdout}"
        );
        assert!(!stdout.contains("T_NO_RELAUNCH"), "{stdout}");
        assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
    }

    /// Invariant W at a gate's Task Session end: X fails while the old Session
    /// exits, and the new Session enters XClient, which lists X, only after a
    /// gate has relaunched X.
    #[test]
    fn test_unwatched_gate_session_end_does_not_reenter_a_dead_service() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_unwatched_gate_session_end_reenters_a_dead_service.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(!stdout.contains("alive=False"), "{stdout}");
        assert!(stdout.contains("\tRelaunching Service 'X'"), "{stdout}");
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Invariant W in `await_busy`: X dies while a gate awaits Coord's
    /// relaunch, and Coord's new Service Session enters XClient only after X
    /// is relaunched.
    #[test]
    fn test_unwatched_gate_await_does_not_enter_a_dead_service() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_unwatched_gate_await_enters_a_dead_service.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(!stdout.contains("alive=False"), "{stdout}");
        assert!(stdout.contains("\tRelaunching Service 'X'"), "{stdout}");
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Invariant W during a Step Environment enter: X dies while SE1's
    /// onEnter runs, and SE2, which lists X through its Step, is entered only
    /// after a gate has relaunched X.
    #[test]
    fn test_a_step_environment_is_not_entered_with_a_dead_service() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_watched_step_environment_enter.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(stdout.contains("AT_SE2_ENTER alive=True"), "{stdout}");
        assert!(stdout.contains("\tRelaunching Service 'X'"), "{stdout}");
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Invariant W: an Environment entered after a gate is checked again
    /// when that gate entered the earlier Environments again in a new Task
    /// Session, during which another Service it lists died.
    #[test]
    fn test_an_environment_after_a_reentering_gate_is_not_entered_with_a_dead_service() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_watched_enter_after_a_gate_that_reenters.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(stdout.contains("AT_YC_ENTER y_alive=True"), "{stdout}");
        assert!(stdout.contains("\tRelaunching Service 'Y'"), "{stdout}");
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Invariant W in a Service Session's own enters: D's Session does not
    /// enter XClient after E1's onEnter has killed X, which XClient lists;
    /// D starts again once X is READY.
    #[test]
    fn test_a_service_session_does_not_enter_an_environment_listing_a_dead_service() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_watched_service_session_enter.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(!stdout.contains("x_alive=False"), "{stdout}");
        assert!(
            stdout.contains("[Service D] AT_XCLIENT_ENTER x_alive=True"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Environment 'XClient' was not entered: Service 'X'"),
            "{stdout}"
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Invariant W: a failure that uses a Service's last attempt during an
    /// Environment enter fails the run before the next Environment is
    /// entered, and the Results name the Service.
    #[test]
    fn test_a_service_failed_during_an_enter_fails_the_run_before_the_next_enter() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_watched_enter_last_attempt.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("\tE1_ENTERED\n"), "{stdout}");
        assert!(!stdout.contains("E2_ENTERED"), "{stdout}");
        assert!(
            stdout.contains("Service 'X' (scope: every Step) is FAILED"),
            "{stdout}"
        );
    }

    /// Invariant W in `await_busy`: X dies while a gate waits for Coord's
    /// relaunch, and is relaunched before that relaunch is READY.
    #[test]
    fn test_a_service_failed_while_a_gate_waits_is_relaunched_at_once() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_watched_await_busy.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let relaunched = pos(
            &stdout,
            "\tRelaunching Service 'X' onRun in its Service Session",
        );
        let coord_ready = pos(&stdout, "[Service Coord] COORD_READY_AGAIN\n");
        assert!(relaunched < coord_ready, "{stdout}");
        assert!(stdout.contains("\tTASK_2_DONE\n"), "{stdout}");
    }

    /// Lifecycle constraint 2 for a Service Session's own Actions: X dies
    /// while D's Session enters E1, and D's onRun is not launched until X is
    /// READY again; D, which has no attempts, starts in a new Session.
    #[test]
    fn test_a_service_s_own_action_does_not_begin_against_a_dead_service() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_watched_service_session_own_action.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(!stdout.contains("x_alive=False"), "{stdout}");
        assert!(
            stdout.contains("[Service D] AT_D_ONRUN x_alive=True"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'D' onRun was not launched: Service 'X', which it depends on"),
            "{stdout}"
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Lifecycle constraint 2's one dependency set: D lists nothing but its
    /// Session enters J, which lists X; X dies during J's onEnter, and D's
    /// onRun is not launched until X is READY again.
    #[test]
    fn test_a_service_s_onrun_waits_for_a_service_its_environment_lists() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_watched_service_session_environment_listed_dependency.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(!stdout.contains("x_alive=False"), "{stdout}");
        assert!(
            stdout.contains("[Service D] AT_D_ONRUN x_alive=True"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'D' onRun was not launched: Service 'X', which it depends on"),
            "{stdout}"
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// A dependent whose start is under way when a gate's wait is
    /// interrupted is stopped as any is: its start is awaited and its Session
    /// ended, so its onExit runs for both of its Sessions and its first
    /// onRun has gone when `openjd run` returns.
    #[test]
    fn test_an_interrupted_wait_ends_a_busy_dependent_s_session() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_interrupted_wait_ends_a_busy_dependent.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        let pid = std::fs::read_to_string(dir.path().join("d_pid_1")).unwrap_or_default();
        let stat = format!("/proc/{}/stat", pid.trim());
        let alive = std::fs::read_to_string(&stat)
            .ok()
            .and_then(|s| {
                s.rsplit(')')
                    .next()
                    .map(|r| !r.trim_start().starts_with('Z'))
            })
            .unwrap_or(false);
        if alive {
            let _ = std::process::Command::new("kill")
                .args(["-9", pid.trim()])
                .status();
        }
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("[Service D] D_LAUNCH_2 "), "{stdout}");
        assert!(
            !alive,
            "D's first onRun ({pid}) outlived the run:\n{stdout}"
        );
        let on_exits = std::fs::read_to_string(dir.path().join("d_onexit")).unwrap_or_default();
        assert_eq!(on_exits, "xx", "{stdout}");
    }

    /// "Service failure and restart" step 8, for a dependent that relaunches
    /// in its own Service Session: X relaunches in a new Service Session (new
    /// port) while a Task runs, then D, which lists X, fails. D's relaunch in
    /// its own Session would hold X's old endpoint, so its `onRun` is not
    /// launched (`action_check` compares the Service Session X is READY in
    /// with the one D's Session was started against), and the gate before
    /// Step B starts D again in a new Service Session with X's new endpoint.
    #[test]
    fn test_a_dependent_relaunch_after_its_dependency_s_new_session_starts_a_new_session() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_dependent_relaunch_after_dependency_new_session.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!stdout.contains("D_CANNOT_REACH_X"), "{stdout}");
        assert!(
            stdout.contains(
                "Service 'D' onRun was not launched: Service 'X', which it depends on, began a \
                 new Service Session, so the endpoint values this Service Session holds are no \
                 longer valid; it starts again in a new Service Session once that Service is \
                 READY"
            ),
            "{stdout}"
        );
        // D's second launch is in a new Service Session, which reaches X.
        let launch_2 = pos(&stdout, "D_LAUNCH_2 ");
        assert!(stdout[launch_2..].contains("D_CONNECTED"), "{stdout}");
        assert!(
            pos(&stdout, "TASK_A_DONE") < launch_2 && launch_2 < pos(&stdout, "TASK_B_DONE"),
            "{stdout}"
        );
    }

    /// Lifecycle constraint 10: once X's `onRun` process has exited, X is not
    /// READY, though its exit is published only when the rest of its output
    /// has been read (here about 3 s, while a descendant writes to it). D's
    /// `onRun`, checked in that window, is not launched against X's exited
    /// first launch: D starts again in a new Service Session once X has
    /// relaunched.
    #[test]
    fn test_a_dependent_action_waits_while_its_dependency_s_exit_drains() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_dependent_action_during_dependency_drain.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(!stdout.contains("x_launches=1 x1_exited=True"), "{stdout}");
        assert!(stdout.contains("AT_D_ONRUN x_launches=2"), "{stdout}");
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Lifecycle constraint 10 at the gate before a Task: X's `onRun` leader
    /// exits during Task 1 while a descendant writes to its output, so its
    /// exit is published about 3 s later. The gate before Task 2 takes X as
    /// not READY from the process's exit, waits for the exit and relaunches
    /// X, so Task 2 runs against X's second launch.
    #[test]
    fn test_a_task_waits_while_its_service_s_exit_drains() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_task_waits_while_its_service_s_exit_drains.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("TASK_2 x_launches=2"), "{stdout}");
    }

    /// Lifecycle constraint 10 before an Environment is entered: X's `onRun`
    /// leader exits while Step A's first Step Environment is entered, and a
    /// descendant writes to its output. The second lists X too, so a gate
    /// runs before it is entered, waits for X's exit and relaunches X, and
    /// the Environment is entered against X's second launch.
    #[test]
    fn test_an_environment_waits_while_its_service_s_exit_drains() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_environment_waits_while_its_service_s_exit_drains.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("ENV_E2_ENTER x_launches=2"), "{stdout}");
    }

    /// A refused relaunch in the same Service Session becomes a new-Session
    /// start (lifecycle constraint 2, "Service failure and restart" step 8):
    /// D's relaunch is refused while X is not READY, D starts again in a new
    /// Service Session using no further attempt (it has one, which its own
    /// exit used), and E, which lists D, is stopped and started again.
    #[test]
    fn test_a_refused_relaunch_starts_a_new_session_and_restarts_dependents() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_refused_relaunch_starts_a_new_session.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let relaunch = pos(
            &stdout,
            "\tRelaunching Service 'D' onRun in its Service Session (relaunch 1 of 1)",
        );
        let refused = pos(
            &stdout,
            "\tService 'D' (scope: Step T): Service 'D' onRun was not launched: Service 'X', \
             which it depends on, is not READY",
        );
        let x_ready = pos(&stdout, "\tService 'X' is READY: up\n0");
        let d_new = pos(&stdout, "[Service D] D_LAUNCH_2 ");
        let e_stops = pos(
            &stdout,
            "\tService 'E' (scope: Step T) is stopping: Service 'D' began a new Service Session",
        );
        let e_starts = pos(
            &stdout,
            "\tService 'E' (scope: Step T) is starting again in a new Service Session",
        );
        let order = [relaunch, refused, d_new, e_stops, e_starts];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(x_ready < d_new, "{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
        assert!(stdout.contains("\tTASK_2_DONE D=2\n"), "{stdout}");
    }

    /// Invariant W: an UNHEALTHY Service, and one that reported openjd_fail,
    /// while an Environment is entered, is relaunched before an Environment
    /// that lists it is entered.
    #[test]
    fn test_an_unhealthy_or_reporting_service_is_relaunched_before_a_listing_enter() {
        for kind in ["unhealthy", "fail"] {
            let dir = TempDir::new().unwrap();
            let (code, stdout, stderr) = run_service_template(
                "service_watched_enter_unhealthy_or_reported.yaml",
                &[
                    "-p",
                    &format!("Dir={}", dir.path().display()),
                    "-p",
                    &format!("Kind={kind}"),
                ],
            );
            assert!(
                stdout.contains("\tAT_XCLIENT_ENTER launches=2\n"),
                "{kind}: {stdout}"
            );
            assert_eq!(code, 0, "{kind}: stdout:\n{stdout}\nstderr:\n{stderr}");
        }
    }

    /// Invariant W during an Environment enter: X dies while E1's onEnter
    /// runs, and XClient is entered only after a gate has relaunched X.
    #[test]
    fn test_unwatched_enter_does_not_enter_a_dead_service() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_unwatched_enter_enters_a_dead_service.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert!(!stdout.contains("alive=False"), "{stdout}");
        assert!(stdout.contains("\tRelaunching Service 'X'"), "{stdout}");
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// A RERUN Service's scope with a Step that runs no Task: C, in R's
    /// scope, runs no Task under `--tasks '[]'`, so it has no Task that
    /// could still run, and R's scope completes when A's Task returns (How
    /// Jobs Are Run lifecycle constraint 6). R is stopped before B runs, so
    /// the exit its first instance would make during B never happens, and
    /// A's completed Task is not returned to the queue.
    #[test]
    fn test_a_step_that_runs_no_task_does_not_keep_a_rerun_scope_open() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_scope_with_a_step_that_runs_no_task.yaml",
            &[
                "-p",
                &format!("Dir={}", dir.path().display()),
                "--step",
                "C",
                "--run-dependencies",
                "--tasks",
                "[]",
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            pos(&stdout, "\tTASK_A_RUN_1\n") < pos(&stdout, "--------- Stopping Service: R\n"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "--------- Stopping Service: R\n") < pos(&stdout, "\tTASK_B_DONE\n"),
            "{stdout}"
        );
        for absent in [
            "Returning Step(s)",
            "TASK_A_RUN_2",
            "R_LAUNCH_1_EXITS_DURING_B",
            "Relaunching Service 'R'",
            "TASK_C_MUST_NOT_RUN",
        ] {
            assert!(!stdout.contains(absent), "{absent}: {stdout}");
        }
        assert!(!stderr.contains("panicked"), "{stderr}");
    }

    /// The end is decided wherever the Service Session is held: here in a
    /// relaunch still under way when S's scope (Step A) completes. Its
    /// openjd_fail line after that does not cancel its onRun while
    /// Client's onExit runs, and the run succeeds.
    #[test]
    fn test_relaunch_cut_short_stays_up_for_a_client_on_exit() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_relaunch_cut_short_stays_up_for_client_on_exit.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let relaunched = pos(
            &stdout,
            "\tRelaunching Service 'S' onRun in its Service Session (relaunch 1 of 1)",
        );
        let alive = pos(&stdout, "\tRELAUNCH_ALIVE_AT_CLIENT_EXIT=yes\n");
        assert!(relaunched < alive, "{stdout}");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{stdout}"
        );
        assert!(!stdout.contains("Canceling Service 'S'"), "{stdout}");
        assert!(stdout.contains("\tTASK_B_DONE\n"), "{stdout}");
    }

    /// "Service failure and restart" step 4 fails only the Tasks in the
    /// scope: a Task of Step Between, outside S's scope, completes though S
    /// becomes FAILED while it runs; Step C, in the scope, does not run.
    #[test]
    fn test_service_failed_during_a_task_outside_its_scope_lets_the_task_finish() {
        let (code, stdout, stderr) =
            run_service_template("service_fail_during_task_outside_scope.yaml", &[]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("STEP_A_DONE"), "{stdout}");
        assert!(stdout.contains("BETWEEN_DONE"), "{stdout}");
        assert!(!stdout.contains("Canceling the running Task"), "{stdout}");
        assert!(!stdout.contains("STEP_C_MUST_NOT_RUN"), "{stdout}");
        assert!(
            pos(&stdout, "Service 'S' (scope: Steps A, C) is FAILED")
                < pos(&stdout, "BETWEEN_DONE"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Failed Service: S (scope: Steps A, C): onRun exited"),
            "{stdout}"
        );
    }

    /// A Job Environment kept across two Steps of a Step-scoped Service's
    /// scope is entered again, in a new Task Session, when the gate before
    /// the second Step relaunches the Service in a new Service Session, so
    /// the second Step sees the new port.
    #[test]
    fn test_kept_job_environment_is_reentered_after_a_new_session_between_steps() {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_kept_job_environment_reentered_after_new_session.yaml",
            &["-p", &format!("Counter={}", counter.display())],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        // The gate before B ends the Task Session, which exits Client, and
        // B runs in a new one, which enters Client again.
        let ending = pos(
            &stdout,
            "\tEnding the Task Session: Service 'Coord' began a new Service Session, and the \
             Session entered Environment 'Client', which lists it; the remaining Tasks run in a \
             new Task Session\n",
        );
        assert!(pos(&stdout, "\tA_CPORT=") < ending, "{stdout}");
        let after = &stdout[ending..];
        let exit = pos(after, "\t--------- Exiting Environment: Client\n");
        let new_session = pos(after, "\tNew Task Session for the remaining Tasks: ");
        let enter = pos(after, "\t--------- Entering Environment: Client\n");
        let step_b = pos(after, "\tRunning step 'B'\n");
        assert!(
            exit < new_session && new_session < enter && enter < step_b,
            "{stdout}"
        );
        let ports: Vec<&str> = stdout
            .lines()
            .filter_map(|l| l.split("endpoints: main -> 127.0.0.1:").nth(1))
            .collect();
        assert_eq!(ports.len(), 2, "{stdout}");
        assert_ne!(ports[0], ports[1], "{stdout}");
        assert!(
            stdout.contains(&format!("A_CPORT={}", ports[0])),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("B_CPORT={}", ports[1])),
            "{stdout}"
        );
    }

    /// When the Task Session entered two Environments that list a Service
    /// with a new Service Session, the log line names both, in the plural:
    /// `Environments 'Client1', 'Client2', which list it`. Both are exited
    /// and entered again in the new Task Session, so B sees the new port
    /// through each.
    #[test]
    fn test_new_session_log_names_every_listing_environment_in_the_plural() {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_two_listing_environments.yaml",
            &["-p", &format!("Counter={}", counter.display())],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let ending = pos(
            &stdout,
            "\tEnding the Task Session: Service 'Coord' began a new Service Session, and the \
             Session entered Environments 'Client1', 'Client2', which list it; the remaining \
             Tasks run in a new Task Session\n",
        );
        assert_eq!(
            stdout.matches("Ending the Task Session").count(),
            1,
            "{stdout}"
        );
        let after = &stdout[ending..];
        let new_session = pos(after, "\tNew Task Session for the remaining Tasks: ");
        for name in ["Client1", "Client2"] {
            let exit = pos(after, &format!("\t--------- Exiting Environment: {name}\n"));
            let enter = pos(
                after,
                &format!("\t--------- Entering Environment: {name}\n"),
            );
            assert!(exit < new_session && new_session < enter, "{stdout}");
        }
        let ports: Vec<&str> = stdout
            .lines()
            .filter_map(|l| l.split("endpoints: main -> 127.0.0.1:").nth(1))
            .collect();
        assert_eq!(ports.len(), 2, "{stdout}");
        assert!(
            stdout.contains(&format!("A_CPORT={0} {0}", ports[0])),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("B_CPORT={0} {0}", ports[1])),
            "{stdout}"
        );
    }

    /// How Jobs Are Run lifecycle constraint 6 for a stop under "Service
    /// failure and restart" step 8: when Back begins a new Service Session,
    /// its dependent Front is stopped and started again, and the Task
    /// Session, which entered Client, an Environment that lists Front, is
    /// ended first, so Client's onExit still reaches Front's running
    /// instance. The remaining Task runs in a new Task Session, which enters
    /// Client again with Front's new endpoint.
    #[test]
    fn test_new_session_ends_a_task_session_holding_a_dependent_before_stopping_it() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_dependent_client_exits_first.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let ending = pos(
            &stdout,
            "Ending the Task Session before stopping Service 'Front': the Session entered \
             Environment 'Client', which lists it, and exits it while it still runs; the remaining \
             Tasks run in a new Task Session\n",
        );
        let stopping = pos(
            &stdout,
            "Service 'Front' (scope: every Step) is stopping: Service 'Back' began a new Service \
             Session",
        );
        assert!(ending < stopping, "{stdout}");
        assert!(!stdout.contains("Ending the Task Session: "), "{stdout}");
        assert_eq!(
            stdout
                .matches("New Task Session for the remaining Tasks: ")
                .count(),
            1,
            "{stdout}"
        );
        assert_eq!(
            read_trace(&trace),
            vec![
                "back launch 1",
                "front launch",
                "client enter",
                "task 1 start",
                "back launch 2",
                "back launch 3",
                "task 1 done",
                "client exit reached front True",
                "front exit",
                "front launch",
                "client enter",
                "task 2 start",
                "task 2 done",
                "client exit reached front True",
                "front exit",
            ]
        );
    }

    /// As `test_new_session_ends_a_task_session_holding_a_dependent_before_stopping_it`,
    /// but Back lists a Service of its own, so the readiness gate, not the
    /// background relaunch, starts Back's new Service Session
    /// (`Outcome::Regate`) and stops Front from within that start: the Task
    /// Session is still ended first.
    #[test]
    fn test_new_session_of_a_regated_service_ends_a_task_session_holding_its_dependent_first() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_dependent_of_regated_service_client_exits_first.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let ending = pos(
            &stdout,
            "Ending the Task Session before stopping Service 'Front'",
        );
        let stopping = pos(
            &stdout,
            "Service 'Front' (scope: every Step) is stopping: Service 'Back' began a new Service \
             Session",
        );
        assert!(ending < stopping, "{stdout}");
        assert!(!stdout.contains("Ending the Task Session: "), "{stdout}");
        let lines = read_trace(&trace);
        let reached = lines
            .iter()
            .position(|l| l == "client exit reached front True")
            .unwrap_or_else(|| panic!("{lines:?}"));
        let front_exit = lines
            .iter()
            .position(|l| l == "front exit")
            .unwrap_or_else(|| panic!("{lines:?}"));
        assert!(reached < front_exit, "{lines:?}");
        assert!(
            !lines.iter().any(|l| l == "client exit reached front False"),
            "{lines:?}"
        );
    }

    /// As `test_new_session_ends_a_task_session_holding_a_dependent_before_stopping_it`,
    /// but Front gives `completedTasks: RERUN`: its stop and restart in the
    /// gate's second pass return its scope's completed Tasks to the queue
    /// (step 8), so Task 1 runs again.
    #[test]
    fn test_deferred_stop_of_a_rerun_dependent_returns_its_completed_tasks() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_rerun_dependent_client_exits_first.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let ending = pos(
            &stdout,
            "Ending the Task Session before stopping Service 'Front'",
        );
        let returning = pos(&stdout, "Returning Step(s) 'Work' to the queue");
        assert!(ending < returning, "{stdout}");
        let lines = read_trace(&trace);
        assert_eq!(
            lines.iter().filter(|l| *l == "task 1 start").count(),
            2,
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l == "client exit reached front False"),
            "{lines:?}"
        );
    }

    /// As `test_new_session_ends_a_task_session_holding_a_dependent_before_stopping_it`,
    /// but Front's onEnter fails when Front is started again: the gate's
    /// second pass, run after the Task Session has exited Client, finds Front
    /// FAILED (maxRestarts 0), and the run fails before Task 2.
    #[test]
    fn test_dependent_restart_failure_after_the_task_session_ended_fails_the_run() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_dependent_restart_fails_after_client_exits.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        assert_ne!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let ending = pos(
            &stdout,
            "Ending the Task Session before stopping Service 'Front'",
        );
        let failed = pos(
            &stdout,
            "Service 'Front' (scope: every Step) is FAILED: failed to start: Service 'Front' \
             onEnter failed: exit code: 4; 0 of 0 relaunch(es) used",
        );
        assert!(ending < failed, "{stdout}");
        let lines = read_trace(&trace);
        let reached = lines
            .iter()
            .position(|l| l == "client exit reached front True")
            .unwrap_or_else(|| panic!("{lines:?}"));
        let front_exit = lines
            .iter()
            .position(|l| l == "front exit")
            .unwrap_or_else(|| panic!("{lines:?}"));
        assert!(reached < front_exit, "{lines:?}");
        assert!(!lines.iter().any(|l| l == "task 2 start"), "{lines:?}");
        assert_eq!(
            lines.iter().filter(|l| *l == "client enter").count(),
            1,
            "{lines:?}"
        );
    }

    /// Lifecycle constraints 2 and 6 together: Back (`RERUN`) fails while
    /// the Task Session is entering Client, which lists Front, and its next
    /// instance begins a new Service Session. The gate ends the Task Session
    /// before it stops Front, and its second pass, given the first pass's
    /// `RERUN` scope, does not start Front again before Step A, which Front
    /// lists and the `RERUN` returns, has completed again: Step W waits for
    /// the requeue.
    #[test]
    fn test_deferred_stop_holds_a_dependent_listing_a_returned_step() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_deferred_stop_holds_dependent_listing_returned_step.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let ending = pos(
            &stdout,
            "Ending the Task Session before stopping Service 'Front'",
        );
        let stopping = pos(
            &stdout,
            "Service 'Front' (scope: Step W) is stopping: Service 'Back' began a new Service Session",
        );
        let waits = pos(
            &stdout,
            "Step 'W' waits for the requeue: Service 'Front' (scope: Step W) is not started again \
             until Step 'A' has completed again",
        );
        assert!(ending < stopping && stopping < waits, "{stdout}");
        assert!(
            !stdout.contains("is starting again in a new Service Session: Service 'Back' is READY"),
            "{stdout}"
        );
        assert_eq!(
            stdout.matches("New Task Session for ").count(),
            1,
            "{stdout}"
        );
        assert_eq!(
            read_trace(&trace),
            vec![
                "back launch 1",
                "task A",
                "front launch",
                "client enter",
                "back launch 2",
                "back launch 3",
                "client exit",
                "front exit",
                "task A",
                "front launch",
                "client enter",
                "task W",
                "client exit",
                "front exit",
            ]
        );
    }

    /// A Service's relaunch count is carried across a stop because its
    /// scope completed: S uses its one relaunch while Step A runs, stops
    /// when A completes, and is started again when a `RERUN` returns A; the
    /// start failure of that restart makes it FAILED instead of relaunching
    /// it.
    #[test]
    fn test_relaunch_count_is_carried_across_a_scope_completion() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_relaunch_count_carried_across_scope_completion.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_ne!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'S' (scope: Step A) is FAILED: failed to start: Service 'S' onEnter \
                 failed: exit code: 4; 1 of 1 relaunch(es) used (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        assert!(
            !stdout.contains("Relaunching Service 'S' in a new Service Session"),
            "{stdout}"
        );
        let lines = read_trace(&trace);
        assert_eq!(
            lines.iter().filter(|l| *l == "task A start").count(),
            1,
            "{lines:?}"
        );
    }

    /// The readiness gate keeps going after a failure during the starts it
    /// makes itself: while Front is being started again because Back began
    /// a new Service Session, Back's new instance exits; the gate relaunches
    /// Back before Task 2, which finds it answering (lifecycle constraint
    /// 3).
    #[test]
    fn test_gate_observes_a_failure_during_its_own_starts() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_gate_observes_failure_during_its_own_starts.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Relaunching Service 'Back' onRun in its Service Session (relaunch 3 of 3)"
            ),
            "{stdout}"
        );
        let lines = read_trace(&trace);
        let exits = lines
            .iter()
            .position(|l| l == "back 3 exits")
            .unwrap_or_else(|| panic!("{lines:?}"));
        let relaunch = lines
            .iter()
            .position(|l| l == "back launch 4")
            .unwrap_or_else(|| panic!("{lines:?}"));
        let task2 = lines
            .iter()
            .position(|l| l == "task 2 start back True")
            .unwrap_or_else(|| panic!("{lines:?}"));
        assert!(exits < relaunch && relaunch < task2, "{lines:?}");
    }

    /// How Jobs Are Run "Service failure and restart" step 8: the stop of a
    /// dependent whose upstream began a new Service Session consumes none of
    /// its relaunches, and gives back none it used: Front used its one
    /// relaunch (maxRestarts 1) when its first instance exited during Task
    /// 1, so the start failure of its forced restart makes it FAILED, and
    /// Task 3 never runs.
    #[test]
    fn test_dependent_restart_start_failure_uses_its_remaining_restarts() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_dependent_restart_start_failure_uses_its_restarts.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_ne!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Relaunching Service 'Front' onRun in its Service Session (relaunch 1 of 1)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'Front' (scope: Step Work) is FAILED: failed to start: Service 'Front' \
                 onEnter failed: exit code: 4; 1 of 1 relaunch(es) used \
                 (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        assert!(
            !stdout.contains("Relaunching Service 'Front' in a new Service Session"),
            "{stdout}"
        );
        let lines = read_trace(&trace);
        assert_eq!(
            lines.last().map(String::as_str),
            Some("front enter 2"),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l == "task 3 start"), "{lines:?}");
    }

    /// How Jobs Are Run "Service failure and restart" step 8: a Step-scoped
    /// Service's new Service Session during a Task ends the Task Session,
    /// which entered Client, an Environment that lists it. Once the Task
    /// completes the Session exits every Environment it entered, in the
    /// reverse of the order it entered them, and the remaining Task runs in
    /// a new Task Session, which enters them again in order and reads the
    /// new port.
    #[test]
    fn test_new_session_ends_the_task_session_and_enters_every_environment_again() {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_ends_task_session.yaml",
            &["-p", &format!("Counter={}", counter.display())],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let ending = pos(
            &stdout,
            "Ending the Task Session: Service 'Coord' began a new Service Session, and the \
             Session entered Environment 'Client', which lists it; the remaining Tasks run in a \
             new Task Session\n",
        );
        assert!(pos(&stdout, "TASK_1 CPORT=") < ending, "{stdout}");
        let after = &stdout[ending..];
        // Every Environment is exited, from the last entered.
        let exits: Vec<usize> = ["SE", "Plain2", "Client", "Plain1", "JW"]
            .iter()
            .map(|name| pos(after, &format!("\t--------- Exiting Environment: {name}\n")))
            .collect();
        assert!(exits.windows(2).all(|w| w[0] < w[1]), "{stdout}");
        let new_session = pos(after, "New Task Session for the remaining Tasks: ");
        assert!(exits[4] < new_session, "{stdout}");
        // Then entered again, in order, in the new Session, before Task 2.
        let enters: Vec<usize> = [
            "JW_ENTER",
            "PLAIN1_ENTER",
            "CLIENT_ENTER",
            "PLAIN2_ENTER",
            "SE_ENTER",
        ]
        .iter()
        .map(|tag| pos(&after[new_session..], &format!("\t{tag}")))
        .collect();
        assert!(enters.windows(2).all(|w| w[0] < w[1]), "{stdout}");
        let task2 = pos(&after[new_session..], "TASK_2 CPORT=");
        assert!(enters[4] < task2, "{stdout}");
        let value = |tag: &str| -> String {
            stdout
                .lines()
                .find(|l| l.contains(tag))
                .unwrap_or_else(|| panic!("no {tag} in\n{stdout}"))
                .split(tag)
                .nth(1)
                .unwrap()
                .to_string()
        };
        let (port1, dir1) = value("TASK_1 CPORT=")
            .split_once(' ')
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .unwrap();
        let (port2, dir2) = value("TASK_2 CPORT=")
            .split_once(' ')
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .unwrap();
        assert_ne!(port1, port2, "{stdout}");
        assert_ne!(dir1, dir2, "{stdout}");
        // The other Step runs in the new Session too.
        assert!(stdout.contains("OTHER_RAN"), "{stdout}");
        assert_eq!(
            stdout.matches("Ending the Task Session").count(),
            1,
            "{stdout}"
        );
    }

    /// With `--preserve`, the Task Session a new Service Session ends keeps
    /// its working directory, and the run's result names it with the
    /// directory of the Task Session that replaces it.
    #[test]
    fn test_new_session_with_preserve_reports_the_ended_task_sessions_directory() {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_ends_task_session.yaml",
            &[
                "-p",
                &format!("Counter={}", counter.display()),
                "--preserve",
            ],
        );
        let preserved_after = |prefix: &str| -> Vec<String> {
            stdout
                .lines()
                .filter_map(|l| l.split(prefix).nth(1))
                .map(|p| p.trim().to_string())
                .collect()
        };
        let preserved = preserved_after("Working directory preserved at: ");
        let task_dir = |tag: &str| -> String {
            stdout
                .lines()
                .find_map(|l| l.split(tag).nth(1))
                .unwrap_or_else(|| panic!("no {tag} in\n{stdout}"))
                .split_once(' ')
                .unwrap()
                .1
                .trim()
                .to_string()
        };
        let (dir1, dir2) = (task_dir("TASK_1 CPORT="), task_dir("TASK_2 CPORT="));
        let ok = code == 0
            && stdout.contains("New Task Session for the remaining Tasks: ")
            && preserved.contains(&dir1)
            && preserved.contains(&dir2)
            && std::path::Path::new(&dir1).is_dir();
        // The Service Sessions' directories are preserved too.
        for p in preserved_after("directory preserved at: ") {
            let _ = std::fs::remove_dir_all(p);
        }
        assert!(ok, "stdout: {stdout}\nstderr: {stderr}");
        assert_ne!(dir1, dir2, "{stdout}");
    }

    /// A run that fails while the ended Task Session exits its
    /// Environments, here at `Plain2`'s `onExit`, stops there: no new Task
    /// Session is created and Task 2 does not run.
    #[test]
    fn test_new_session_stops_when_an_exit_fails_while_ending_the_task_session() {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let original = std::fs::read_to_string(
            templates_dir().join("service_new_session_ends_task_session.yaml"),
        )
        .unwrap();
        let plain2 = "print('PLAIN2_ENTER')\"] } } }";
        assert_eq!(original.matches(plain2).count(), 1, "{original}");
        let template = original.replace(
            plain2,
            "print('PLAIN2_ENTER')\"] }, onExit: { command: python, args: [\"-c\", \
             \"raise SystemExit(3)\"] } } }",
        );
        let path = dir.path().join("failing_exit.yaml");
        std::fs::write(&path, template).unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            path.to_str().unwrap(),
            "-p",
            &format!("Counter={}", counter.display()),
        ]);
        assert_ne!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let ending = pos(
            &stdout,
            "Ending the Task Session: Service 'Coord' began a new Service Session",
        );
        assert!(
            pos(&stdout, "\t--------- Exiting Environment: Plain2\n") > ending,
            "{stdout}"
        );
        assert!(
            stderr.contains("ERROR: Environment teardown failed"),
            "{stderr}"
        );
        assert!(!stdout.contains("New Task Session"), "{stdout}");
        assert!(!stdout.contains("TASK_2"), "{stdout}");
    }

    /// A Service's new Service Session keeps a Task Session that entered no
    /// Environment that lists it: the Step lists the Service, its Tasks read
    /// `Service.*` afresh, and the Job Environment does not list it. Task 2
    /// reads the new port in the same Session.
    #[test]
    fn test_new_session_keeps_a_task_session_without_a_listing_environment() {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_keeps_task_session.yaml",
            &["-p", &format!("Counter={}", counter.display())],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("Relaunching Service 'B' in a new Service Session (relaunch 2 of 2)"),
            "{stdout}"
        );
        assert!(!stdout.contains("Ending the Task Session"), "{stdout}");
        assert!(!stdout.contains("New Task Session"), "{stdout}");
        assert_eq!(stdout.matches("\tJOB_ENV_ENTER").count(), 1, "{stdout}");
        let value = |tag: &str| -> Vec<String> {
            stdout
                .lines()
                .find(|l| l.contains(tag))
                .unwrap_or_else(|| panic!("no {tag} in\n{stdout}"))
                .split(tag)
                .nth(1)
                .unwrap()
                .split(' ')
                .map(str::to_string)
                .collect()
        };
        let (task1, task2) = (value("TASK_1 "), value("TASK_2 "));
        assert_ne!(task1[0], task2[0], "{stdout}");
        assert_eq!(task1[1], task2[1], "{stdout}");
    }

    /// Run a Job Template that requires Service Cache (`externalServices`),
    /// bound to an attached Environment Template's Service whose second
    /// launch exits before READY, so its third runs in a new Service Session
    /// while Step S's first Task runs. The Job Environment JobEnv lists the
    /// requirement when `job_env_deps` gives it a `dependencies` list.
    /// Returns the exit code, stdout, stderr, and the Environment
    /// Template's path, which names the Service in the log.
    fn run_external_new_session(job_env_deps: &str) -> (i32, String, String, String) {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let template = dir.path().join("job.yaml");
        std::fs::write(
            &template,
            format!(
                r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: ExternalNewSession
externalServices:
  - name: Cache
    ports: [{{ name: main }}]
jobEnvironments:
  - name: JobEnv
    {job_env_deps}
    script:
      actions:
        onEnter: {{ command: python, args: ["-c", "print('JOB_ENV_ENTER')"] }}
steps:
  - name: S
    dependencies: [{{ service: Cache }}]
    parameterSpace:
      taskParameterDefinitions: [{{ name: N, type: INT, range: "1-2" }}]
    script:
      actions:
        onRun:
          command: python
          args: ["-c", "import time; time.sleep(1.5 if {{{{ Task.Param.N }}}} == 1 else 0); print('TASK_{{{{ Task.Param.N }}}} ' + str({{{{ Service.Cache.main.port }}}}))"]
"#
            ),
        )
        .unwrap();
        let env = dir.path().join("env.yaml");
        std::fs::write(
            &env,
            format!(
                r#"specificationVersion: environment-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR]
services:
  - name: Cache
    ports: [{{ name: main }}]
    healthCheck: {{ type: STDOUT, readinessTimeoutSeconds: 10 }}
    restartPolicy: {{ maxRestarts: 2, completedTasks: KEEP }}
    script:
      actions:
        onRun:
          command: python
          args: ["-c", "import os, time\nc = r'{}'\nn = int(open(c).read()) + 1 if os.path.exists(c) else 1\nopen(c, 'w').write(str(n))\nif n == 2:\n    raise SystemExit(7)\nprint('openjd_service_ready: up', flush=True)\nif n == 1:\n    time.sleep(0.6); raise SystemExit(1)\nwhile True: time.sleep(0.2)"]
          cancelation: {{ mode: TERMINATE }}
"#,
                counter.display()
            ),
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            template.to_str().unwrap(),
            "--environment",
            env.to_str().unwrap(),
        ]);
        (code, stdout, stderr, env.display().to_string())
    }

    /// How Jobs Are Run "Service failure and restart" step 8, for a Service
    /// a Job Template requires: a Job Environment that lists the
    /// requirement lists the attached Service bound to it, so the Service's
    /// new Service Session ends the Task Session that entered it, and Task 2
    /// runs in a new one.
    #[test]
    fn test_new_session_of_a_required_service_ends_a_session_that_entered_a_listing_environment() {
        let (code, stdout, stderr, env) =
            run_external_new_session("dependencies: [{ service: Cache }]");
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let ending = pos(
            &stdout,
            &format!(
                "\tEnding the Task Session: Service 'Cache' (from {env}) began a new Service \
                 Session, and the Session entered Environment 'JobEnv', which lists it; the \
                 remaining Tasks run in a new Task Session\n"
            ),
        );
        assert!(pos(&stdout, "\tTASK_1 ") < ending, "{stdout}");
        let after = &stdout[ending..];
        let new_session = pos(after, "\tNew Task Session for the remaining Tasks: ");
        assert!(pos(after, "\tJOB_ENV_ENTER") > new_session, "{stdout}");
        assert!(pos(after, "\tTASK_2 ") > new_session, "{stdout}");
        assert_eq!(stdout.matches("\tJOB_ENV_ENTER").count(), 2, "{stdout}");
    }

    /// As above, with a Job Environment that does not list the requirement:
    /// the Task Session is kept, and Task 2 reads the new port itself.
    #[test]
    fn test_new_session_of_a_required_service_keeps_a_session_without_a_listing_environment() {
        let (code, stdout, stderr, _) = run_external_new_session("");
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("in a new Service Session (relaunch 2 of 2)"),
            "{stdout}"
        );
        assert!(!stdout.contains("Ending the Task Session"), "{stdout}");
        assert!(!stdout.contains("New Task Session"), "{stdout}");
        assert_eq!(stdout.matches("\tJOB_ENV_ENTER").count(), 1, "{stdout}");
        let port = |tag: &str| -> String {
            stdout
                .lines()
                .find_map(|l| l.split(tag).nth(1))
                .unwrap_or_else(|| panic!("no {tag} in\n{stdout}"))
                .to_string()
        };
        assert_ne!(port("\tTASK_1 "), port("\tTASK_2 "), "{stdout}");
    }

    /// How Jobs Are Run "Service lifecycle" constraint 6: when a
    /// Step-scoped Service's scope completes, the Task Session exits a Job
    /// Environment that lists it before the Service is stopped.
    #[test]
    fn test_scope_end_exits_a_listing_job_environment_before_stopping_the_service() {
        let (code, stdout, stderr) = run_service_template(
            "service_scope_end_exits_listing_job_environment_first.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            pos(&stdout, "\tCLIENT_EXIT") < pos(&stdout, "--------- Stopping Service: Coord")
                && pos(&stdout, "--------- Stopping Service: Coord") < pos(&stdout, "STEP_B_RAN"),
            "{stdout}"
        );
    }

    /// The same with two listing Job Environments: the Task Session exits
    /// down to the first, so both exit before the Service stops.
    #[test]
    fn test_scope_end_exits_every_listing_job_environment_first() {
        let (code, stdout, stderr) = run_service_template(
            "service_scope_end_exits_both_listing_job_environments.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            pos(&stdout, "\tJ2_EXIT") < pos(&stdout, "\tJ1_EXIT ")
                && pos(&stdout, "\tJ1_EXIT ") < pos(&stdout, "--------- Stopping Service: S")
                && pos(&stdout, "--------- Stopping Service: S") < pos(&stdout, "STEP_B_RAN"),
            "{stdout}"
        );
    }

    /// The same through a bound `externalServices` requirement: the Job
    /// Environment that lists the requirement is exited before the attached
    /// Service bound to it is stopped.
    #[test]
    fn test_scope_end_exits_a_job_environment_listing_a_requirement_first() {
        let provider = templates_dir().join("service_requirement_scope_end_provider.yaml");
        let (code, stdout, stderr) = run_service_template(
            "service_requirement_scope_end_exits_listing_job_environment_first.yaml",
            &["--environment", provider.to_str().unwrap()],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            pos(&stdout, "\tRCLIENT_EXIT ") < pos(&stdout, "--------- Stopping Service: R")
                && pos(&stdout, "--------- Stopping Service: R") < pos(&stdout, "STEP_B_RAN"),
            "{stdout}"
        );
    }

    /// RFC 0009: a Job Environment that lists Service X cannot be entered
    /// until X is READY. With X scoped to the one Step that requests an
    /// `ON_REQUEST` Environment listing it, X is started for that Step
    /// before the Task Session enters the Environment, and the
    /// Environment resolves X's port.
    #[test]
    fn test_step_scoped_service_is_ready_before_a_listing_job_environment_is_entered() {
        let (code, stdout, stderr) = run_service_template(
            "service_step_scoped_listed_by_on_request_environment.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let pos = |s: &str| {
            stdout
                .find(s)
                .unwrap_or_else(|| panic!("{s:?} in {stdout}"))
        };
        assert!(
            pos("STEP_B_RAN") < pos("Service 'Coord' is READY"),
            "{stdout}"
        );
        assert!(
            pos("Service 'Coord' is READY") < pos("--------- Entering Environment: Client"),
            "{stdout}"
        );
        assert!(stdout.contains("\tCPORT="), "{stdout}");
        assert!(!stdout.contains("CPORT=\n"), "{stdout}");
    }

    /// "Service failure and restart" step 4 for a job-wide Service (listed
    /// by a Job Environment) whose restarts run out during the run's last
    /// Task: the Task is canceled, the verdict is collected at `stop_all`,
    /// and the Job must fail.
    #[test]
    fn test_job_wide_service_failed_during_last_task_fails_the_job() {
        let (code, stdout, stderr) =
            run_service_template("service_job_wide_fail_during_last_task.yaml", &[]);
        // The running Task is in the scope, and is canceled (step 4).
        assert!(!stdout.contains("TASK_A_DONE"), "{stdout}");
        assert!(
            stdout.contains("\tCanceling the running Task of Step 'A': a Service in whose scope"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'S' (scope: every Step) is FAILED: onRun exited while the"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'S' (scope: every Step) failed: onRun exited"),
            "{stdout}"
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Constraint 6: a relaunch still in flight when the scope's last Task
    /// completes is cut short, not awaited. The Job succeeds, Step B runs,
    /// and the run does not wait out `readinessTimeoutSeconds` (5 s here).
    #[test]
    fn test_relaunch_in_flight_at_scope_end_is_cut_short() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let start = std::time::Instant::now();
        let (code, stdout, stderr) = run_service_template(
            "service_relaunch_in_flight_at_scope_end.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        let elapsed = start.elapsed();
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout
                .contains("Relaunching Service 'S' onRun in its Service Session (relaunch 1 of 1)"),
            "{stdout}"
        );
        // An exit on its own is logged as `exited`, with its code.
        assert!(
            stdout.contains("Service 'S' onRun (launch 1) exited; exit code: 1"),
            "{stdout}"
        );
        assert!(stdout.contains("TASK_A_DONE"), "{stdout}");
        assert!(stdout.contains("STEP_B_RAN"), "{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "waited out the relaunch: {elapsed:?}\n{stdout}"
        );
    }

    /// "Service failure and restart" step 4 when the Service's `onExit` is
    /// still running as the scope's last Task completes: the FAILED verdict
    /// was decided while the scope had work and stands whatever the
    /// teardown timing. Step B must not run and the Job fails.
    #[test]
    fn test_service_failed_with_slow_on_exit_during_last_task_fails_the_scope() {
        let (code, stdout, stderr) =
            run_service_template("service_fail_slow_on_exit_during_last_task.yaml", &[]);
        assert!(stdout.contains("TASK_A_DONE"), "{stdout}");
        assert!(stdout.contains("SVC_ONEXIT"), "{stdout}");
        assert!(
            stdout.contains("Service 'S' (scope: Step A) is FAILED: onRun exited while the"),
            "{stdout}"
        );
        assert!(!stdout.contains("STEP_B_MUST_NOT_RUN"), "{stdout}");
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Constraint 3 at the gate: an instance failure between Tasks (here,
    /// during a slow Step Environment `onEnter`) is observed by the readiness
    /// gate before the next Task, which then does not run.
    #[test]
    fn test_service_failure_between_tasks_is_caught_by_the_gate() {
        let (code, stdout, stderr) = run_service_template("service_fails_between_tasks.yaml", &[]);
        assert!(stdout.contains("ENV_ENTERED"), "{stdout}");
        assert!(
            stdout.contains("Service 'S' (scope: Step A) is FAILED: onRun exited while the"),
            "{stdout}"
        );
        assert!(!stdout.contains("TASK_A_RAN"), "{stdout}");
        assert!(!stdout.contains("Running Task"), "{stdout}");
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Constraint 4 when the dependent is declared before the Service it
    /// lists: stop order follows the dependency graph, not declaration order.
    #[test]
    fn test_stop_order_follows_dependencies_not_declaration_order() {
        let (code, stdout, stderr) =
            run_service_template("service_stop_order_dependent_declared_first.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            pos(&stdout, "Service 'Back' is READY") < pos(&stdout, "Starting Service: Front"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Stopping Service: Front") < pos(&stdout, "Stopping Service: Back"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "FRONT_ONEXIT") < pos(&stdout, "BACK_ONEXIT"),
            "{stdout}"
        );
    }

    /// A relaunch that became READY during the scope's last Task, with no
    /// gate afterwards to collect it, is stopped at scope end like any READY
    /// instance: one `onExit`, one `stopped` line, and the Job succeeds.
    #[test]
    fn test_relaunch_ready_at_scope_end_is_stopped_once() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_relaunch_ready_at_scope_end.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout
                .contains("Relaunching Service 'S' onRun in its Service Session (relaunch 1 of 1)"),
            "{stdout}"
        );
        assert_eq!(
            stdout.matches("Service 'S' is READY").count(),
            2,
            "{stdout}"
        );
        assert!(stdout.contains("TASK_A_DONE"), "{stdout}");
        assert!(stdout.contains("Stopping Service: S"), "{stdout}");
        assert_eq!(stdout.matches("SVC_ONEXIT").count(), 1, "{stdout}");
        assert!(stdout.contains("Service 'S' stopped"), "{stdout}");
        assert!(
            pos(&stdout, "Service 'S' stopped") < pos(&stdout, "STEP_B_RAN"),
            "{stdout}"
        );
        assert!(!stdout.contains("is FAILED"), "{stdout}");
    }

    /// A relaunch that becomes READY during a Task is watched like any READY
    /// instance: when it exits during the same Task with no attempts left,
    /// the Service is FAILED, Step B does not run, and the Job fails.
    #[test]
    fn test_relaunched_instance_exit_during_task_fails_the_scope() {
        let (code, stdout, stderr) =
            run_service_template("service_relaunch_exits_during_task.yaml", &[]);
        assert_eq!(stdout.matches("SVC_EXITING_5").count(), 2, "{stdout}");
        assert_eq!(
            stdout.matches("Service 'S' is READY").count(),
            2,
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'S' (scope: Step A) is FAILED: onRun exited while the scope still had \
                 work (exit code: 5); 1 of 1 relaunch(es) used (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("STEP_B_RAN"), "{stdout}");
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
    }

    /// Scope completion is signaled when the last Task returns, before the
    /// Step Environments exit: a relaunch that exits during a slow Step
    /// Environment onExit is not a failure. Step B runs and the Job succeeds.
    #[test]
    fn test_relaunch_exit_after_last_task_during_env_exit_is_not_a_failure() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_relaunch_fails_during_env_exit.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("TASK_A_DONE"), "{stdout}");
        assert!(stdout.contains("ENV_EXIT_END"), "{stdout}");
        assert!(stdout.contains("STEP_B_RAN"), "{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
    }

    /// A new-Session relaunch still in its onEnter when the scope completes
    /// is cut short and returns Stopped, not a start failure.
    #[test]
    fn test_relaunch_on_enter_cut_short_at_scope_end_is_not_a_failure() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let start = std::time::Instant::now();
        let (code, stdout, stderr) = run_service_template(
            "service_relaunch_on_enter_cut_short_at_scope_end.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Relaunching Service 'S' in a new Service Session (relaunch 2 of 2)"),
            "{stdout}"
        );
        assert!(stdout.contains("STEP_B_RAN"), "{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "waited out the slow onEnter: {:?}\n{stdout}",
            start.elapsed()
        );
    }

    /// Two Services that do not depend on one another are stopped in reverse
    /// registration order (the `stop_order` tie-break).
    #[test]
    fn test_independent_services_stop_in_reverse_registration_order() {
        let (code, stdout, stderr) =
            run_service_template("service_stop_order_independent_services.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            pos(&stdout, "Stopping Service: Second") < pos(&stdout, "Stopping Service: First"),
            "{stdout}"
        );
    }

    /// `--preserve` keeps every Service Session's working directory, and the
    /// Session is still torn down in full (onExit runs) before the
    /// `preserved at` line.
    #[test]
    fn test_preserve_keeps_the_service_working_directory_after_teardown() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_relaunch_ready_at_scope_end.yaml",
            &["-p", &format!("Marker={}", marker.display()), "--preserve"],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(stdout.matches("SVC_ONEXIT").count(), 1, "{stdout}");
        let line = stdout
            .lines()
            .find(|l| l.contains("Service 'S' stopped; working directory preserved at: "))
            .unwrap_or_else(|| panic!("no preserved-at line:\n{stdout}"));
        let path = line.rsplit("preserved at: ").next().unwrap().trim();
        assert!(
            std::path::Path::new(path).is_dir(),
            "{path} not preserved\n{stdout}"
        );
        assert!(
            pos(&stdout, "SVC_ONEXIT") < pos(&stdout, "preserved at: "),
            "{stdout}"
        );
        let _ = std::fs::remove_dir_all(path);
    }

    /// A new-Session relaunch promoted to READY during a Task, whose
    /// instance fails again (same-Session relaunch) before the next gate:
    /// the dependent is still restarted against the new endpoints.
    #[test]
    fn test_new_session_during_task_restarts_dependent_after_a_further_relaunch() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_during_task_then_same_session_relaunch.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout
                .contains("Relaunching Service 'Back' in a new Service Session (relaunch 2 of 3)"),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Relaunching Service 'Back' onRun in its Service Session (relaunch 3 of 3)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'Front' (scope: Step Work) is stopping: Service 'Back' began a new \
                 Service Session (completedTasks: KEEP; no relaunch attempt consumed)"
            ),
            "{stdout}"
        );
        let trace = std::fs::read_to_string(&trace).unwrap();
        let port_of = |prefix: &str, nth: usize| -> String {
            trace
                .lines()
                .filter(|l| l.starts_with(prefix))
                .nth(nth)
                .unwrap_or_else(|| panic!("no {prefix} #{nth} in\n{trace}"))
                .rsplit(' ')
                .next()
                .unwrap()
                .to_string()
        };
        let new_back_port = port_of("back launch 4", 0);
        assert_ne!(new_back_port, port_of("back launch 1", 0), "{trace}");
        assert_eq!(port_of("front launch", 1), new_back_port, "{trace}");
        assert!(trace.contains("task 2 done"), "{trace}");
    }

    /// How Jobs Are Run "Service failure and restart" step 1: only the
    /// Tasks in the Service's scope are canceled. W (scope A, C; RERUN)
    /// exits while B runs: B's Task completes, then A and C return to the
    /// queue.
    #[test]
    fn test_rerun_does_not_cancel_a_task_of_a_step_outside_the_scope() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_outside_running_step_scope.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!stdout.contains("Canceling the running Task"), "{stdout}");
        assert!(!stdout.contains("Task canceled"), "{stdout}");
        assert!(
            stdout.contains(
                "Returning Step(s) 'A', 'C' to the queue (their completed Tasks run again): \
                 Service(s) with completedTasks: RERUN covering them were relaunched"
            ),
            "{stdout}"
        );
        assert_eq!(stdout.matches("Running step 'B'").count(), 1, "{stdout}");
        assert_eq!(stdout.matches("Running step 'A'").count(), 2, "{stdout}");
        // The requeue follows the running Step's completion, before D (the
        // next Step, outside the scope) runs.
        assert!(
            pos(&stdout, "Returning Step(s) 'A', 'C'") < pos(&stdout, "Running step 'D'"),
            "{stdout}"
        );
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert_eq!(
            trace.lines().collect::<Vec<_>>(),
            ["A ran", "B start", "W died", "B done", "A ran", "D ran", "C ran"],
            "{stdout}"
        );
    }

    /// Two `RERUN` Services failing during one Task are returned together:
    /// the in-Task watcher cancels at the first, the requeue gate observes
    /// the second, and one requeue covers both scopes.
    #[test]
    fn test_two_rerun_services_failing_in_one_task_are_requeued_together() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_two_services_fail_in_one_task.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(stdout.matches("Returning Step(s)").count(), 1, "{stdout}");
        assert!(
            stdout.contains("Returning Step(s) 'A', 'B' to the queue"),
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches("New Task Session for the requeued Tasks")
                .count(),
            1,
            "{stdout}"
        );
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert_eq!(trace.matches("W died").count(), 1, "{trace}");
        assert_eq!(trace.matches("V died").count(), 1, "{trace}");
        assert_eq!(trace.matches("A1 done").count(), 2, "{trace}");
        assert_eq!(trace.matches("B2 done").count(), 1, "{trace}");
        assert_eq!(trace.matches("C1 done").count(), 1, "{trace}");
    }

    /// A `RERUN` relaunch a gate observes between Steps (the Service exited
    /// during A's Step Environment onExit) is held until the running
    /// out-of-scope Step completes, then requeued: A runs again before C.
    #[test]
    fn test_rerun_observed_by_a_gate_between_steps_is_requeued() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_observed_between_steps.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!stdout.contains("Canceling the running Task"), "{stdout}");
        assert!(
            stdout.contains("Returning Step(s) 'A', 'C' to the queue"),
            "{stdout}"
        );
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert_eq!(trace.matches("A ran").count(), 2, "{trace}");
        assert_eq!(trace.matches("B3 done").count(), 1, "{trace}");
        assert!(pos(&trace, "B3 done") < pos(&trace, "C ran"), "{trace}");
        assert!(trace.contains("W launch 2"), "{trace}");
    }

    /// A scope already pending (out-of-scope failure) is merged into the
    /// requeue when a Service in scope then fails during the same Task.
    #[test]
    fn test_pending_rerun_scope_is_merged_into_an_in_scope_cancel() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_outside_scope_then_in_scope_same_task.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            stdout
                .matches("Canceling the running Task of Step 'B'")
                .count(),
            1,
            "{stdout}"
        );
        assert_eq!(stdout.matches("Returning Step(s)").count(), 1, "{stdout}");
        assert!(
            stdout.contains("Returning Step(s) 'A', 'B', 'C' to the queue"),
            "{stdout}"
        );
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert_eq!(trace.matches("A1 done").count(), 2, "{trace}");
        assert_eq!(trace.matches("C1 done").count(), 1, "{trace}");
    }

    /// Job-wide counterpart of the Step-scoped Environment-exit test: the
    /// run's last Task returns while a relaunch is in flight; its exit
    /// during the Job Environment's slow onExit is not a failure.
    #[test]
    fn test_job_wide_relaunch_exit_during_job_env_exit_is_not_a_failure() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_job_wide_relaunch_fails_during_job_env_exit.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("TASK_A_DONE"), "{stdout}");
        assert!(stdout.contains("ENV_EXIT_END"), "{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
        assert_eq!(stdout.matches("Service 'S' stopped").count(), 1, "{stdout}");
    }

    /// A Service with a requested port keeps its number across a new
    /// Service Session (its own earlier allocation is not "another
    /// Service's"); so does a pinned dependent restarted for new upstream
    /// endpoints.
    #[test]
    fn test_pinned_ports_survive_a_new_session_and_a_dependent_restart() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let free_port = || {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };
        let (port_p, port_d) = (free_port(), free_port());
        let (code, stdout, stderr) = run_service_template(
            "service_pinned_ports_new_session.yaml",
            &[
                "-p",
                &format!("Marker={}", marker.display()),
                "-p",
                &format!("PortP={port_p}"),
                "-p",
                &format!("PortD={port_d}"),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Relaunching Service 'P' in a new Service Session (relaunch 2 of 2)"),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'D' (scope: Step S) is starting again in a new Service Session: \
                 Service 'P' is READY"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("already allocated"), "{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
        assert_eq!(
            stdout
                .matches(&format!(
                    "Service 'P' (scope: Step S) endpoints: main -> 127.0.0.1:{port_p}"
                ))
                .count(),
            2,
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches(&format!(
                    "Service 'D' (scope: Step S) endpoints: main -> 127.0.0.1:{port_d}"
                ))
                .count(),
            2,
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("TASK_2_SEES P={port_p} D={port_d}")),
            "{stdout}"
        );
    }

    /// The pinned-port precheck considers only the Services the selection
    /// may start: two Services pinning one port but scoped to different
    /// Steps run under `--step A`, and fail up front without a selection.
    #[test]
    fn test_pinned_port_precheck_covers_only_the_services_the_selection_may_start() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let port_arg = format!("Port={port}");
        let (code, stdout, stderr) = run_service_template(
            "service_same_pinned_port_different_steps.yaml",
            &["-p", &port_arg, "--step", "A"],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains(&format!("STEP_A_RAN {port}")), "{stdout}");
        assert!(!stdout.contains("Starting Service: SB"), "{stdout}");
        let (code, stdout, stderr) = run_service_template(
            "service_same_pinned_port_different_steps.yaml",
            &["-p", &port_arg],
        );
        assert_ne!(code, 0, "stdout:\n{stdout}");
        assert!(
            stderr.contains(&format!(
                "Service 'SB' port 'p' requests TCP port {port}, which is already allocated to \
                 another Service of this run (Service 'SA' port 'p')"
            )),
            "{stderr}"
        );
        assert!(!stdout.contains("Starting Service"), "{stdout}");
    }

    /// The pinned-port precheck leaves out a Service none of whose selected
    /// Steps runs a Task: under `--tasks '[]'` two Services pinning one
    /// port do not fail the run, and with one Task they do.
    #[test]
    fn test_pinned_port_precheck_leaves_out_the_services_of_a_step_that_runs_no_task() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let service = |name: &str| {
            format!(
                "  - name: {name}\n    ports: [{{ name: p, port: {port} }}]\n    \
                 healthCheck: {{ type: STDOUT }}\n    script:\n      actions:\n        \
                 onRun: {{ command: python, args: [\"-c\", \"import time; print('openjd_service_ready: x', flush=True); time.sleep(600)\"], cancelation: {{ mode: TERMINATE }} }}\n"
            )
        };
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("pinned.yaml");
        std::fs::write(
            &template,
            format!(
                "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR]\n\
                 name: J\nservices:\n{}{}steps:\n  - name: S\n    \
                 dependencies: [{{ service: SA }}, {{ service: SB }}]\n    \
                 parameterSpace: {{ taskParameterDefinitions: [{{ name: N, type: INT, range: [1] }}] }}\n    \
                 script: {{ actions: {{ onRun: {{ command: python, args: [\"-c\", \"print('S Ran')\"] }} }} }}\n",
                service("SA"),
                service("SB")
            ),
        )
        .unwrap();
        let path = template.to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&["run", path, "--step", "S", "--tasks", "[]"]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!stdout.contains("Starting Service"), "{stdout}");
        let (code, stdout, stderr) =
            run_cli(&["run", path, "--step", "S", "--tasks", r#"[{"N": 1}]"#]);
        assert_ne!(code, 0, "stdout:\n{stdout}");
        assert!(
            stderr.contains(&format!(
                "Service 'SB' port 'p' requests TCP port {port}, which is already allocated to \
                 another Service of this run (Service 'SA' port 'p')"
            )),
            "{stderr}"
        );
    }

    /// A readiness timeout cancels `onRun`, awaits its exit (`canceled; exit
    /// code: N/A`, before the `is UNREADY` line), and relaunches in the same
    /// Service Session; a second timeout exhausts the attempts.
    #[test]
    fn test_readiness_timeout_relaunches_in_the_same_session_then_fails() {
        let (code, stdout, stderr) =
            run_service_template("service_readiness_timeout_relaunch.yaml", &[]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let canceled = "Service 'T' onRun (launch 1) canceled; exit code: N/A";
        let unready = "Service 'T' (scope: Step S) is UNREADY: did not become READY within \
                       readinessTimeoutSeconds (completedTasks: KEEP)";
        let relaunch = "Relaunching Service 'T' onRun in its Service Session (relaunch 1 of 1): \
                        did not become READY within readinessTimeoutSeconds";
        assert!(pos(&stdout, canceled) < pos(&stdout, unready), "{stdout}");
        assert!(pos(&stdout, unready) < pos(&stdout, relaunch), "{stdout}");
        assert!(
            stdout.contains("Service 'T' onRun (launch 2) canceled; exit code: N/A"),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Service 'T' (scope: Step S) is FAILED: did not become READY within \
                 readinessTimeoutSeconds; 1 of 1 relaunch(es) used (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("new Service Session"), "{stdout}");
        assert!(!stdout.contains("TASK_MUST_NOT_RUN"), "{stdout}");
    }

    /// A Step Environment lists the Services its Step lists (Template
    /// Schemas §9), so a Step-scoped Service's new Service Session ends a
    /// Task Session that entered one, even when no Job Environment lists
    /// the Service: the next Task runs in a new Task Session, which enters
    /// the Job Environment and the Step Environment again, and sees the new
    /// port through the Step Environment.
    #[test]
    fn test_step_scoped_new_session_ends_a_session_that_entered_a_step_environment() {
        let dir = TempDir::new().unwrap();
        let counter = dir.path().join("counter");
        let (code, stdout, stderr) = run_service_template(
            "service_step_env_session_ended_on_new_session.yaml",
            &["-p", &format!("Counter={}", counter.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Relaunching Service 'B' in a new Service Session (relaunch 2 of 2)"),
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches(
                    "Ending the Task Session: Service 'B' began a new Service Session, and the \
                     Session entered Environment 'SE', which lists it; the remaining Tasks run in \
                     a new Task Session\n"
                )
                .count(),
            1,
            "{stdout}"
        );
        // Each Task Session enters the Job Environment and the Step
        // Environment once; the Service Sessions' own entries are tagged.
        assert_eq!(stdout.matches("\tJOB_ENV_ENTER").count(), 2, "{stdout}");
        assert_eq!(stdout.matches("\tSE_ENTER ").count(), 2, "{stdout}");
        let port_of = |line: &str| -> String {
            stdout
                .lines()
                .find(|l| l.contains(line))
                .unwrap_or_else(|| panic!("no {line} in\n{stdout}"))
                .rsplit(' ')
                .next()
                .unwrap()
                .to_string()
        };
        let (old, new) = (port_of("\tTASK_1 "), port_of("\tTASK_2 "));
        assert_ne!(old, new, "{stdout}");
        assert!(stdout.contains(&format!("\tSE_ENTER {new}")), "{stdout}");
        assert!(
            stdout.contains(&format!("\tTASK_2 {new} {new}")),
            "{stdout}"
        );
    }

    /// Template Schemas §4 item 8 and §9 item 4: the Service Session enters
    /// `Conda` with its own value (from its `let`) and the Task Session with
    /// the Step's; `StepsOnly`'s `enableIf`, evaluated with X's value,
    /// excludes X; the `ON_REQUEST` `ServiceOnly` is entered by X, which
    /// requests it, and not by the Step.
    #[test]
    fn test_service_session_enters_environments_with_its_own_values() {
        let (code, stdout, stderr) =
            run_service_template("service_environment_composition.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'X' Session enters Job Environment(s): Conda, ServiceOnly\n"),
            "{stdout}"
        );
        assert!(
            stdout.contains("[Service X] CONDA_ENTER valkey-ServiceEnvironmentComposition"),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "[Service X] SERVICE_SEES valkey-ServiceEnvironmentComposition UNSET set"
            ),
            "{stdout}"
        );
        assert!(stdout.contains("\tCONDA_ENTER python"), "{stdout}");
        assert!(stdout.contains("\tTASK_SEES python set UNSET"), "{stdout}");
        assert_eq!(stdout.matches("CONDA_ENTER").count(), 2, "{stdout}");
    }

    /// An Environment from another document is entered in an attached
    /// Service's Session under that document's profile. An external Service
    /// enters only the Environments of its own document and of Environment
    /// Templates attached before it (Template Schemas §4 item 8), so
    /// the Environment carrying the REDACTED_ENV_VARS directive comes from an
    /// earlier attachment: the directive is honored in the Service's Session,
    /// with no warning, though neither the Service's document nor the Job
    /// Template declares the extension.
    #[test]
    fn test_external_service_session_enters_an_earlier_attachments_environment_under_its_profile() {
        let secrets = templates_dir().join("service_env_profile_per_document_secrets_env.yaml");
        let env = templates_dir().join("service_env_profile_per_document_env.yaml");
        let (code, stdout, stderr) = run_service_template(
            "service_env_profile_per_document.yaml",
            &[
                "--environment",
                secrets.to_str().unwrap(),
                "--environment",
                env.to_str().unwrap(),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(&format!(
                "Service 'R' (from {}) Session enters Job Environment(s): Secrets\n",
                env.display()
            )),
            "{stdout}"
        );
        assert!(stdout.contains("SERVICE_SECRET_SET True"), "{stdout}");
        assert!(stdout.contains("TASK_SECRET_SET True"), "{stdout}");
        assert!(
            !stdout.contains("REDACTED_ENV_VARS extension is not declared"),
            "{stdout}"
        );
        assert!(!stdout.contains("hunter2"), "{stdout}");
    }

    /// A `TCP_CONNECT` check probes every TCP port (named on the launch
    /// line, `on a, b`), skips UDP ones, and reports READY only once all
    /// accept.
    #[test]
    fn test_tcp_connect_probes_every_tcp_port_and_names_them() {
        let (code, stdout, stderr) =
            run_service_template("service_tcp_connect_two_ports.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "health check: TCP_CONNECT on a, b (readinessTimeoutSeconds 30, \
                 readinessIntervalSeconds 1, healthIntervalSeconds 30, failureThreshold 3)"
            ),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "B_LISTENING") < pos(&stdout, "Service 'Two' is READY"),
            "{stdout}"
        );
        assert!(stdout.contains("TASK_RAN"), "{stdout}");
    }

    /// Two Services named alike in two documents pinning one port are two
    /// Services; the precheck names the holder with its document.
    #[test]
    fn test_pinned_port_precheck_names_the_holder_with_its_document() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let env = templates_dir().join("service_same_name_pinned_port_env.yaml");
        let env = env.to_str().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_same_name_pinned_port_job.yaml",
            &["-p", &format!("Port={port}"), "--environment", env],
        );
        assert_ne!(code, 0, "stdout:\n{stdout}");
        assert!(
            stderr.contains(&format!(
                "Service 'Cache' port 'main' requests TCP port {port}, which is already \
                 allocated to another Service of this run (Service 'Cache' (from {env}) port \
                 'main')"
            )),
            "{stderr}"
        );
        assert!(!stdout.contains("Starting Service"), "{stdout}");
    }

    /// A Step-scoped Service's new Session at first start (before any Task)
    /// ends no Task Session: the Job Environment, which cannot list the
    /// Service, is entered once and exited once.
    #[test]
    fn test_first_start_new_session_does_not_reenter_the_job_environments() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_first_start_new_session_no_job_env_reentry.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Relaunching Service 'S' in a new Service Session (relaunch 1 of 1)"),
            "{stdout}"
        );
        assert!(!stdout.contains("Ending the Task Session"), "{stdout}");
        assert!(!stdout.contains("New Task Session"), "{stdout}");
        let trace = std::fs::read_to_string(&trace).unwrap();
        let lines: Vec<&str> = trace.lines().collect();
        assert_eq!(
            lines.iter().filter(|l| **l == "JE enter").count(),
            1,
            "{trace}"
        );
        assert_eq!(
            lines.iter().filter(|l| **l == "JE exit").count(),
            1,
            "{trace}"
        );
        assert!(lines.iter().any(|l| l.starts_with("A ran ")), "{trace}");
    }

    /// A dependent that opens a new Service Session on its own failure
    /// starts only after its upstream is READY (constraint 2) and is seeded
    /// with the upstream's current endpoints — never the stale ones, and
    /// never while the upstream is UNREADY.
    #[test]
    fn test_dependent_new_session_waits_for_upstream_and_sees_new_endpoints() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("t");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_dependent_new_session_waits_for_upstream.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let trace = std::fs::read_to_string(&trace).unwrap();
        let last_port = |prefix: &str| -> String {
            trace
                .lines()
                .rfind(|l| l.starts_with(prefix))
                .unwrap_or_else(|| panic!("no {prefix} in\n{trace}"))
                .rsplit(' ')
                .next()
                .unwrap()
                .to_string()
        };
        // Back's final port and Front's final view of it must agree.
        let back_port = last_port("back launch 3 port ");
        let front_backport = last_port("front launch 3 backport ");
        assert_eq!(
            front_backport, back_port,
            "Front holds a stale Back port\n{trace}"
        );
        // And Back's first and new ports differ (a new Session really happened).
        assert_ne!(back_port, last_port("back launch 1 port "), "{trace}");
        assert!(trace.contains("task 2 done"), "{trace}");
    }

    /// A new Session reached through a re-gate (a Service that lists others)
    /// still propagates to its OWN dependents: in A←B←C, B re-gates on a new
    /// Session and C, which lists B, is restarted and sees B's new port
    /// (constraint 8 through the re-gate).
    #[test]
    fn test_regate_new_session_restarts_the_services_own_dependents() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("t");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_regate_chain_propagates_new_session.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'C' (scope: Step Work) is stopping: Service 'B' began a new Service \
                 Session (completedTasks: KEEP; no relaunch attempt consumed)"
            ),
            "{stdout}"
        );
        let trace = std::fs::read_to_string(&trace).unwrap();
        let b_port = trace
            .lines()
            .filter_map(|l| l.strip_prefix("B launch "))
            .next_back()
            .and_then(|l| l.split_whitespace().nth(2)) // "<n> port <PORT> aport <A>"
            .unwrap()
            .to_string();
        let c_port = trace
            .lines()
            .rfind(|l| l.starts_with("C launch bport "))
            .unwrap()
            .rsplit(' ')
            .next()
            .unwrap();
        assert_eq!(c_port, b_port, "C holds a stale B port\n{trace}");
        assert!(trace.contains("task 2 done"), "{trace}");
    }

    /// After a re-gate (new Session), a later SAME-Session relaunch of the
    /// same Service does not spuriously restart its dependents (constraint 8:
    /// a same-Session relaunch keeps its ports). C is restarted exactly once
    /// — for B's re-gate — and launches twice.
    #[test]
    fn test_same_session_relaunch_after_a_regate_does_not_restart_dependents() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("t");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_regate_then_same_session_relaunch_no_spurious_restart.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            stdout
                .matches("is stopping: Service 'B' began a new Service Session")
                .count(),
            1,
            "{stdout}"
        );
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert_eq!(trace.matches("C launch").count(), 2, "{trace}");
        assert!(trace.contains("task 3 done"), "{trace}");
    }

    /// The template of the `RERUN` tests below, with each `(from, to)`
    /// replacement applied once, run with `Dir` set to a new temporary
    /// directory. Returns the exit code, stdout and stderr.
    fn run_rerun_listed_step(replacements: &[(&str, &str)]) -> (i32, String, String) {
        run_with_dir(
            "service_rerun_restarts_service_listing_returned_step.yaml",
            replacements,
        )
    }

    /// The test template `name`, with each `(from, to)` replacement applied
    /// once, run with `Dir` set to a new temporary directory. Returns the
    /// exit code, stdout and stderr.
    fn run_with_dir(name: &str, replacements: &[(&str, &str)]) -> (i32, String, String) {
        let dir = TempDir::new().unwrap();
        let mut template = std::fs::read_to_string(templates_dir().join(name)).unwrap();
        for (from, to) in replacements {
            assert_eq!(template.matches(from).count(), 1, "{from}\n{template}");
            template = template.replace(from, to);
        }
        let path = dir.path().join("rerun_listed_step.yaml");
        std::fs::write(&path, template).unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        run_cli(&[
            "run",
            path.to_str().unwrap(),
            "-p",
            &format!("Dir={}", work.display()),
        ])
    }

    /// Offsets of every occurrence of `needle` in `haystack`.
    fn all_pos(haystack: &str, needle: &str) -> Vec<usize> {
        haystack.match_indices(needle).map(|(i, _)| i).collect()
    }

    /// The values after `prefix` on each line that has it.
    fn values_after<'a>(haystack: &'a str, prefix: &str) -> Vec<&'a str> {
        haystack
            .lines()
            .filter_map(|l| l.split_once(prefix).map(|(_, v)| v.trim()))
            .collect()
    }

    /// How Jobs Are Run "Service failure and restart" step 7: Service A
    /// (`completedTasks: RERUN`, scope Steps S1, S3) fails while S2 runs, so
    /// S1 and S3 return to the queue. Service B, outside A's scope, lists
    /// the returned S1: it is stopped (its own `RERUN` returns S2 and S4
    /// too), then started again in a new Service Session once S1 has
    /// completed again, and S2 runs again against it. The log line names S2,
    /// which had run, and not S4, which only B's `RERUN` returns and which
    /// had not begun; it names S3, in A's scope, all the same.
    #[test]
    fn test_rerun_stops_and_restarts_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_rerun_listed_step(&[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let s1 = all_pos(&stdout, "\tS1_RAN\n");
        let s2 = all_pos(&stdout, "\tS2_RAN\n");
        assert_eq!((s1.len(), s2.len()), (2, 2), "{stdout}");
        let stopping = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2, S4) is stopping: Step 'S1' it lists was returned to \
             the queue, and it consumed that Step's results (completedTasks: RERUN; no relaunch \
             attempt consumed)\n",
        );
        let stopped = pos(&stdout, "\tService 'B' stopped\n");
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2', 'S3' to the queue (their completed Tasks run \
             again): Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2, S4) is starting again in a new Service Session: \
             Step 'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2\n");
        let order = [
            s2[0], stopping, stopped, returning, s1[1], again, launch2, s2[1],
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(stdout.matches("B_LAUNCH").count(), 2, "{stdout}");
        assert_eq!(stdout.matches("\tS4_RAN\n").count(), 1, "{stdout}");
        // A new Service Session: a new working directory.
        let dirs = values_after(&stdout, "Service 'B' working directory: ");
        assert_eq!(dirs.len(), 2, "{stdout}");
        assert_ne!(dirs[0], dirs[1], "{stdout}");
    }

    /// The same with B `completedTasks: KEEP`: B is stopped and started
    /// again, but its completed Tasks stand, so S2 does not run again and B
    /// starts again when S4, its next Step, is reached, after S1 has
    /// completed again.
    #[test]
    fn test_rerun_restarts_a_keep_service_listing_a_returned_step_keeping_its_tasks() {
        let (code, stdout, stderr) = run_rerun_listed_step(&[(
            "{ maxRestarts: 0, completedTasks: RERUN }",
            "{ maxRestarts: 0, completedTasks: KEEP }",
        )]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let s1 = all_pos(&stdout, "\tS1_RAN\n");
        assert_eq!(s1.len(), 2, "{stdout}");
        assert_eq!(stdout.matches("\tS2_RAN\n").count(), 1, "{stdout}");
        let stopping = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2, S4) is stopping: Step 'S1' it lists was returned to \
             the queue, and it consumed that Step's results (completedTasks: KEEP; no relaunch \
             attempt consumed)\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s3 = pos(&stdout[returning..], "\tRunning step 'S3'\n") + returning;
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2, S4) is starting again in a new Service Session: \
             Step 'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2\n");
        let s4 = pos(&stdout, "\tS4_RAN\n");
        let order = [stopping, returning, s1[1], s3, again, launch2, s4];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
    }

    /// The log line of a second requeue, when A fails again while S1 runs
    /// again: B's `RERUN` returns S2 both times, but no Task of S2 has
    /// started since the first requeue returned it, so only the first line
    /// names it.
    #[test]
    fn test_rerun_line_leaves_out_a_step_returned_before_and_not_begun_since() {
        let (code, stdout, stderr) = run_rerun_listed_step(&[
            (
                "restartPolicy: { maxRestarts: 1, completedTasks: RERUN }",
                "restartPolicy: { maxRestarts: 2, completedTasks: RERUN }",
            ),
            (
                "raise SystemExit(1)\\nwhile True: time.sleep(0.2)",
                "raise SystemExit(1)\\nif n == 2:\\n    end = time.time() + 60\\n    while not \
                 os.path.exists(os.path.join(d, 's1_again')) and time.time() < end: \
                 time.sleep(0.05)\\n    raise SystemExit(1)\\nwhile True: time.sleep(0.2)",
            ),
            (
                "print('S1_RAN')",
                "import os, time\\nd = r'{{ Param.Dir }}'\\nc = os.path.join(d, 's1')\\nn = \
                 int(open(c).read()) + 1 if os.path.exists(c) else 1\\nopen(c, \
                 'w').write(str(n))\\nif n == 2:\\n    open(os.path.join(d, 's1_again'), \
                 'w').close()\\n    time.sleep(60)\\nprint('S1_RAN ' + str(n))",
            ),
        ]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let first = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2', 'S3' to the queue (",
        );
        let second = pos(&stdout, "\tReturning Step(s) 'S1', 'S3' to the queue (");
        let s1 = pos(&stdout, "\tS1_RAN 3\n");
        let s2 = all_pos(&stdout, "\tS2_RAN\n");
        assert_eq!(s2.len(), 2, "{stdout}");
        let order = [s2[0], first, second, s1, s2[1]];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains("\tS1_RAN 2\n"), "{stdout}");
        assert_eq!(stdout.matches("B_LAUNCH").count(), 2, "{stdout}");
    }

    /// How Jobs Are Run "Service failure and restart": once a stop under
    /// step 7 is decided, nothing observed in that Service Session is a
    /// failure. The requeue decides to stop B and C at once, so C's exit
    /// while B is being stopped does not use C's (zero) relaunches: C starts
    /// again once S1 has completed again.
    #[test]
    fn test_rerun_consumer_that_exits_while_another_is_stopped_has_not_failed() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_consumer_exits_while_another_is_stopped.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let s1 = all_pos(&stdout, "\tS1_RAN\n");
        assert_eq!(s1.len(), 2, "{stdout}");
        let b_exited = all_pos(&stdout, "\t[Service B] B_EXITED\n");
        let order = [
            pos(
                &stdout,
                "\tService 'B' (scope: Steps S2, S4) is stopping: Step 'S1' it lists was \
                 returned to the queue, and it consumed that Step's results (completedTasks: \
                 RERUN; no relaunch attempt consumed)\n",
            ),
            pos(&stdout, "\t[Service C] C_DIES\n"),
            b_exited[0],
            pos(
                &stdout,
                "\tService 'C' (scope: Steps S2, S4) is stopping: Step 'S1' it lists was \
                 returned to the queue, and it consumed that Step's results (completedTasks: \
                 KEEP; no relaunch attempt consumed)\n",
            ),
            pos(
                &stdout,
                "\tReturning Step(s) 'S1', 'S2', 'S3' to the queue (",
            ),
            s1[1],
            pos(&stdout, "\t[Service C] C_LAUNCH 2\n"),
            pos(&stdout, "\tS4_RAN\n"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
    }

    /// C's end is decided before B is stopped, so an `openjd_fail` line C
    /// prints meanwhile does not cancel its `onRun`, which runs until C's
    /// own stop.
    #[test]
    fn test_rerun_consumer_keeps_running_while_another_is_stopped() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_consumer_exits_while_another_is_stopped.yaml",
            &[(
                "print('C_DIES', flush=True)\\nraise SystemExit(9)",
                "print('openjd_fail: C gives up', flush=True)\\ntime.sleep(1)\\n\
                 print('C_RUNS_ON', flush=True)\\nwhile True: time.sleep(0.2)",
            )],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let order = [
            pos(&stdout, "\tService 'B' (scope: Steps S2, S4) is stopping: "),
            pos(&stdout, "\t[Service C] C_RUNS_ON\n"),
            pos(&stdout, "\tService 'C' (scope: Steps S2, S4) is stopping: "),
            pos(&stdout, "\t[Service C] C_LAUNCH 2\n"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
    }

    /// As `test_rerun_consumer_that_exits_while_another_is_stopped_has_not_failed`,
    /// under step 8: B and C list A, which begins a new Service Session
    /// because its second launch exits before READY, and one gate stops
    /// both.
    #[test]
    fn test_dependent_that_exits_while_another_is_stopped_has_not_failed() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_consumer_exits_while_another_is_stopped.yaml",
            &[
                (
                    "restartPolicy: { maxRestarts: 1, completedTasks: RERUN }",
                    "restartPolicy: { maxRestarts: 2, completedTasks: KEEP }",
                ),
                (
                    "print('A_LAUNCH ' + str(n), flush=True)\\n",
                    "print('A_LAUNCH ' + str(n), flush=True)\\nif n == 2: raise SystemExit(1)\\n",
                ),
                (
                    "  - name: C\n    dependencies: [{ step: S1 }]",
                    "  - name: C\n    dependencies: [{ service: A }]",
                ),
                (
                    "  - name: B\n    dependencies: [{ step: S1 }]",
                    "  - name: B\n    dependencies: [{ service: A }]",
                ),
                (
                    "restartPolicy: { maxRestarts: 0, completedTasks: RERUN }",
                    "restartPolicy: { maxRestarts: 0, completedTasks: KEEP }",
                ),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let b_exited = all_pos(&stdout, "\t[Service B] B_EXITED\n");
        let order = [
            pos(
                &stdout,
                "\tService 'B' (scope: Steps S2, S4) is stopping: Service 'A' began a new \
                 Service Session (completedTasks: KEEP; no relaunch attempt consumed)\n",
            ),
            pos(&stdout, "\t[Service C] C_DIES\n"),
            b_exited[0],
            pos(
                &stdout,
                "\tService 'C' (scope: Steps S2, S4) is stopping: Service 'A' began a new \
                 Service Session (completedTasks: KEEP; no relaunch attempt consumed)\n",
            ),
            pos(&stdout, "\t[Service C] C_LAUNCH 2\n"),
            pos(&stdout, "\tS4_RAN\n"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains("is FAILED"), "{stdout}");
        assert_eq!(stdout.matches("\tS2_RAN\n").count(), 1, "{stdout}");
    }

    /// The log line when A fails while S2's Step Environment is entered: B's
    /// `RERUN` returns S2, whose first Task then waits at its gate, so no
    /// Task of S2 has started and the line leaves it out.
    #[test]
    fn test_rerun_line_leaves_out_a_step_returned_at_its_first_task_s_gate() {
        let (code, stdout, stderr) = run_rerun_listed_step(&[(
            "  - name: S2\n    dependencies: [{ service: B }]\n",
            "  - name: S2\n    dependencies: [{ service: B }]\n    stepEnvironments:\n      - \
             name: E\n        script: { actions: { onEnter: { command: python, args: [\"-c\", \
             \"import os, time\\nc = os.path.join(r'{{ Param.Dir }}', 's2_started')\\nif not \
             os.path.exists(c):\\n    open(c, 'w').close()\\n    \
             time.sleep(1.5)\\nprint('E_ENTERED')\"] } } }\n",
        )]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let entered = all_pos(&stdout, "\tE_ENTERED\n");
        assert_eq!(entered.len(), 2, "{stdout}");
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s2 = all_pos(&stdout, "\tS2_RAN\n");
        assert_eq!(s2.len(), 1, "{stdout}");
        let order = [entered[0], returning, entered[1], s2[0]];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
    }

    /// As `test_rerun_stops_and_restarts_a_service_listing_a_returned_step`,
    /// with Steps S2 and S4 listing Service C, which lists B: C depends on
    /// B, which is stopped, so C is stopped too, before B (constraint 4),
    /// and both start again once S1 has completed again, B first
    /// (constraint 2).
    #[test]
    fn test_rerun_restarts_the_dependents_of_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_rerun_listed_step(&[
            (
                "steps:\n",
                "  - name: C\n    dependencies: [{ service: B }]\n    ports: [{ name: main }]\n    \
                 healthCheck: { type: STDOUT }\n    restartPolicy: { maxRestarts: 0, \
                 completedTasks: RERUN }\n    script: { actions: { onRun: { command: python, \
                 args: [\"-c\", \"import time\\nprint('C_LAUNCH', flush=True)\\nprint('openjd_service_ready: \
                 up', flush=True)\\nwhile True: time.sleep(0.2)\"], cancelation: { mode: \
                 TERMINATE } } } }\nsteps:\n",
            ),
            (
                "  - name: S2\n    dependencies: [{ service: B }]",
                "  - name: S2\n    dependencies: [{ service: C }]",
            ),
            (
                "  - name: S4\n    dependencies: [{ service: B }]",
                "  - name: S4\n    dependencies: [{ service: C }]",
            ),
        ]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let c_stopping = pos(
            &stdout,
            "\tService 'C' (scope: Steps S2, S4) is stopping: Service 'B' began a new Service \
             Session (completedTasks: RERUN; no relaunch attempt consumed)\n",
        );
        let b_stopping = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2, S4) is stopping: Step 'S1' it lists was returned to \
             the queue, and it consumed that Step's results (completedTasks: RERUN; no relaunch \
             attempt consumed)\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2', 'S3' to the queue (",
        );
        let s1 = all_pos(&stdout, "\tS1_RAN\n");
        assert_eq!(s1.len(), 2, "{stdout}");
        let b_again = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2, S4) is starting again in a new Service Session: \
             Step 'S1' has completed again\n",
        );
        let c_again = pos(
            &stdout,
            "\tService 'C' (scope: Steps S2, S4) is starting again in a new Service Session: \
             Service 'B' is READY\n",
        );
        let s2 = all_pos(&stdout, "\tS2_RAN\n");
        assert_eq!(s2.len(), 2, "{stdout}");
        let order = [
            c_stopping, b_stopping, returning, s1[1], b_again, c_again, s2[1],
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(
            stdout.matches("\t[Service C] C_LAUNCH\n").count(),
            2,
            "{stdout}"
        );
    }

    /// Asserts that `stdout`'s lines from Service B's `onRun`, each
    /// `B_LAUNCH <launch> s1runs=<times Step S1 had run>`, are `expected`.
    fn assert_b_launches(stdout: &str, expected: &[&str]) {
        assert_eq!(
            values_after(stdout, "[Service B] B_LAUNCH "),
            expected,
            "{stdout}"
        );
    }

    /// How Jobs Are Run "Service failure and restart" steps 7 and 8, and
    /// lifecycle constraint 2: Service A (`completedTasks: RERUN`) fails
    /// while S2 runs and its relaunch begins a new Service Session. Service
    /// B lists both A and Step S1, which A's RERUN returns to the queue. B
    /// is stopped because A began a new Service Session, and it is not
    /// started again while S1 is back in the queue: it starts again once S1
    /// has completed again, so each of its two launches follows a run of S1
    /// that no RERUN has returned.
    #[test]
    fn test_rerun_in_a_new_session_does_not_start_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_new_session_restarts_service_listing_returned_step.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let stopping = pos(
            &stdout,
            "\tService 'B' (scope: Step S2) is stopping: Service 'A' began a new Service Session \
             (completedTasks: RERUN; no relaunch attempt consumed)\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Step S2) is starting again in a new Service Session: Step \
             'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let s2 = pos(&stdout, "\tS2_RAN\n");
        let order = [stopping, returning, s1_again, again, launch2, s2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(stdout.matches(" is stopping: ").count(), 1, "{stdout}");
    }

    /// How Jobs Are Run "Service failure and restart" steps 3 and 8, and
    /// lifecycle constraint 2, with the `RERUN` pending: Service A
    /// (`completedTasks: RERUN`) fails during the first Task of Step Sout,
    /// outside its scope, so that Task finishes, and the RERUN does not
    /// return Sout, so the requeue waits for Sout to complete. The gate
    /// before Sout's second Task awaits A's
    /// relaunch, which begins a new Service Session, and stops Service B,
    /// which lists both A and Step S1. S1 is among the Steps the pending
    /// RERUN returns, so B is not started again until S1 has completed
    /// again: each of its two launches follows a run of S1 that no RERUN
    /// has returned.
    #[test]
    fn test_rerun_pending_gate_does_not_start_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_pending_gate_holds_service_listing_returned_step.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let stopping = pos(
            &stdout,
            "\tService 'B' (scope: Steps S1b, S2) is stopping: Service 'A' began a new Service \
             Session (completedTasks: RERUN; no relaunch attempt consumed)\n",
        );
        let sout2 = pos(&stdout, "\tSout_RAN 2\n");
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S1b', 'S2' to the queue (their completed Tasks run \
             again): Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Steps S1b, S2) is starting again in a new Service Session: \
             Step 'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let order = [stopping, sout2, returning, s1_again, again, launch2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(stdout.matches(" is stopping: ").count(), 1, "{stdout}");
        assert_eq!(stdout.matches("\tSout_RAN 1\n").count(), 1, "{stdout}");
        assert_eq!(stdout.matches("\tSout_RAN 2\n").count(), 1, "{stdout}");
    }

    /// The same with Sout depending on Step S1b, so that A's `RERUN` returns
    /// Sout too (How Jobs Are Run "Service failure and restart" step 7):
    /// Sout's running Task finishes and its result returns to pending, and
    /// Sout's second Task, which would only run again, does not start
    /// before the requeue.
    #[test]
    fn test_rerun_starts_no_further_task_of_a_running_step_it_returns() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_pending_gate_holds_service_listing_returned_step.yaml",
            &[(
                "  - name: Sout\n",
                "  - name: Sout\n    dependencies: [{ step: S1b }]\n",
            )],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S1b', 'S2' to the queue (their completed Tasks run \
             again): Service(s) with completedTasks: RERUN covering them were relaunched; \
             dependent Step(s) 'Sout' return to the queue too (their completed Tasks run again: \
             they consumed the returned Steps' results)\n",
        );
        let sout1 = all_pos(&stdout, "\tSout_RAN 1\n");
        let sout2 = all_pos(&stdout, "\tSout_RAN 2\n");
        assert_eq!((sout1.len(), sout2.len()), (2, 1), "{stdout}");
        let order = [sout1[0], returning, sout1[1], sout2[0]];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains("Canceling the running Task"), "{stdout}");
    }

    /// The same when the Step running while the `RERUN` is pending needs
    /// the Service the gate holds: Service P (`RERUN`) and Service R
    /// (`KEEP`) fail during the first Task of Step T, and R's relaunch
    /// begins a new Service Session. Service B (`KEEP`, scope Step T) lists
    /// R and Step S1, which P's pending RERUN returns, so the gate before
    /// T's second Task stops B and does not start it again. No Task of T
    /// can run before B is READY (lifecycle constraint 3), so T waits for
    /// the requeue. No `RERUN` returns T, and B's `KEEP` keeps the Task of T
    /// that completed against its old instance (step 8), so after the
    /// requeue T resumes at its second Task, once S1 has completed again and
    /// B has started again.
    #[test]
    fn test_rerun_pending_gate_holding_a_service_a_running_step_needs_resumes_the_step() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_pending_gate_holds_service_running_step_needs.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let t1 = all_pos(&stdout, "\tT_RAN 1 ");
        let t2 = all_pos(&stdout, "\tT_RAN 2 ");
        assert_eq!((t1.len(), t2.len()), (1, 1), "{stdout}");
        let stopping = pos(
            &stdout,
            "\tService 'B' (scope: Step T) is stopping: Service 'R' began a new Service Session \
             (completedTasks: KEEP; no relaunch attempt consumed)\n",
        );
        let waits = pos(
            &stdout,
            "\tStep 'T' waits for the requeue: Service 'B' (scope: Step T) is not started again \
             until Step 'S1' has completed again\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Step T) is starting again in a new Service Session: Step \
             'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let resumes = pos(
            &stdout,
            "\tStep 'T' resumes at its first Task that has not completed: its 1 completed \
             Task(s) keep their results\n",
        );
        let order = [
            t1[0], stopping, waits, returning, s1_again, again, launch2, resumes, t2[0],
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(
            stdout.matches("\tRunning step 'T'\n").count(),
            2,
            "{stdout}"
        );
        assert_eq!(stdout.matches("\tS3_RAN\n").count(), 1, "{stdout}");
    }

    /// The Service-listing-a-returned-Step template in which the readiness
    /// gate before Step S2b observes Service A's `RERUN` failure itself,
    /// while it waits for Service G (no `RERUN` is pending when it starts),
    /// with each `(from, to)` replacement applied once.
    fn run_gate_observes_rerun(replacements: &[(&str, &str)]) -> (i32, String, String) {
        run_with_dir(
            "service_rerun_gate_observes_rerun_holds_service_listing_returned_step.yaml",
            replacements,
        )
    }

    /// How Jobs Are Run "Service failure and restart" steps 3 and 8, and
    /// lifecycle constraint 2, when the gate that stops a dependent
    /// observes the `RERUN` itself: Service A (`completedTasks: RERUN`)
    /// fails while the gate before S2b waits for Service G, and its
    /// relaunch begins a new Service Session. The gate stops Service B
    /// (`KEEP`), which
    /// lists both A and Step S1 in A's scope, and does not start it again
    /// while S1 is back in the queue: S2b waits for the requeue, and B
    /// starts again once S1 has completed again, so each of its two
    /// launches follows a run of S1 that no RERUN has returned.
    #[test]
    fn test_rerun_observed_by_a_gate_does_not_restart_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_gate_observes_rerun(&[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let stopping = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2a, S2b) is stopping: Service 'A' began a new Service \
             Session (completedTasks: KEEP; no relaunch attempt consumed)\n",
        );
        let waits = pos(
            &stdout,
            "\tStep 'S2b' waits for the requeue: Service 'B' (scope: Steps S2a, S2b) is not \
             started again until Step 'S1' has completed again\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2a', 'S2b' to the queue (their completed Tasks run \
             again): Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2a, S2b) is starting again in a new Service Session: \
             Step 'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let s2a = all_pos(&stdout, "\tS2a_RAN\n");
        assert_eq!(s2a.len(), 2, "{stdout}");
        let s2b = all_pos(&stdout, "\tS2b_RAN ");
        assert_eq!(s2b.len(), 1, "{stdout}");
        let order = [
            s2a[0], stopping, waits, returning, s1_again, again, launch2, s2a[1], s2b[0],
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(stdout.matches(" is stopping: ").count(), 1, "{stdout}");
    }

    /// The same for a Service's first start: with S2a listing Service A
    /// instead of B, B's scope is S2b alone, and B is first activated for
    /// S2b, at the gate that observes A's `RERUN`, where it waits for G,
    /// which it lists too. S1 is among the Steps that
    /// RERUN returns, so the gate does not start B (lifecycle constraint 2):
    /// S2b waits for the requeue, and B's one launch follows the run of S1
    /// that no RERUN has returned.
    #[test]
    fn test_rerun_observed_by_a_gate_does_not_first_start_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_gate_observes_rerun(&[
            (
                "  - name: S2a\n    dependencies: [{ service: B }]",
                "  - name: S2a\n    dependencies: [{ service: A }]",
            ),
            (
                "dependencies: [{ service: A }, { step: S1 }]",
                "dependencies: [{ service: A }, { service: G }, { step: S1 }]",
            ),
        ]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=2"]);
        let waits = pos(
            &stdout,
            "\tStep 'S2b' waits for the requeue: Service 'B' (scope: Step S2b) is not started \
             until Step 'S1' has completed again\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2a', 'S2b' to the queue (their completed Tasks run \
             again): Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let launch = pos(&stdout, "\t[Service B] B_LAUNCH 1 ");
        let s2b = all_pos(&stdout, "\tS2b_RAN ");
        assert_eq!(s2b.len(), 1, "{stdout}");
        let order = [waits, returning, s1_again, launch, s2b[0]];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains(" is stopping: "), "{stdout}");
        assert!(!stdout.contains(" is starting again "), "{stdout}");
    }

    /// Lifecycle constraint 2 for the Task Session's Environments, and
    /// "Service failure and restart" step 8: with a Step Environment of
    /// S2b, which reads Service B's endpoint through its Step's
    /// `dependencies`, the gate before S2b that holds B makes S2b wait for
    /// the requeue before entering any of its Environments, so the Step
    /// Environment is entered once, after B's second launch is READY, and
    /// sees that launch's port.
    #[test]
    fn test_rerun_observed_by_a_gate_enters_no_step_environment_before_its_service_is_ready() {
        let (code, stdout, stderr) = run_gate_observes_rerun(&[(
            "  - name: S2b\n    dependencies: [{ service: B }, { service: G }, { step: S2a }]\n",
            "  - name: S2b\n    dependencies: [{ service: B }, { service: G }, { step: S2a }]\n    \
             stepEnvironments:\n      - name: UsesB\n        script: { actions: { onEnter: { \
             command: python, args: [\"-c\", \"print('UsesB port {{ Service.B.main.port }}')\"] \
             } } }\n",
        )]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let entering = all_pos(&stdout, "\t--------- Entering Environment: UsesB\n");
        assert_eq!(entering.len(), 1, "{stdout}");
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        assert!(launch2 < entering[0], "{stdout}");
        // The Step Environment and the Task see the same Session of B.
        let env_port = values_after(&stdout, "\tUsesB port ");
        let task_port = values_after(&stdout, "\tS2b_RAN B port ");
        assert_eq!(env_port.len(), 1, "{stdout}");
        assert_eq!(env_port, task_port, "{stdout}");
    }

    /// The template in which Service B (`KEEP`), listing Step S1, fails
    /// while the first Task of Step T runs and a `RERUN` of Service A, whose
    /// scope includes S1, is pending, with each `(from, to)` replacement
    /// applied once.
    fn run_relaunch_held(replacements: &[(&str, &str)]) -> (i32, String, String) {
        run_with_dir(
            "service_rerun_relaunch_held_for_returned_step.yaml",
            replacements,
        )
    }

    /// The line logged when B's relaunch waits for S1, with B's scope and
    /// the relaunch its failure uses.
    fn held_relaunch_line(scope: &str, relaunch: &str) -> String {
        format!(
            "\tService 'B' (scope: {scope}) is not relaunched until Step 'S1' has completed \
             again: Step 'S1' it lists is being returned to the queue (relaunch {relaunch} \
             used); it starts again in a new Service Session then\n"
        )
    }

    /// The order every held-relaunch run of the template logs: B's
    /// relaunch is held, T's first Task completes, T waits for the
    /// requeue, S1 runs again, B starts again in a new Service Session, and
    /// T resumes at its second Task.
    fn assert_relaunch_held_then_t_resumes(stdout: &str, relaunch: &str, launch: &str) {
        let held = pos(stdout, &held_relaunch_line("Step T", relaunch));
        let t = all_pos(stdout, "\tT_RAN ");
        let waits = pos(
            stdout,
            "\tStep 'T' waits for the requeue: Service 'B' (scope: Step T) is not started again \
             until Step 'S1' has completed again\n",
        );
        let returning = pos(
            stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(stdout, "\tS1_RAN 2\n");
        let again = pos(
            stdout,
            "\tService 'B' (scope: Step T) is starting again in a new Service Session: Step \
             'S1' has completed again\n",
        );
        let launch = pos(stdout, &format!("\t[Service B] B_LAUNCH {launch} "));
        let resumes = pos(
            stdout,
            "\tStep 'T' resumes at its first Task that has not completed: its 1 completed \
             Task(s) keep their results\n",
        );
        assert!(t.len() >= 2, "{stdout}");
        let order = [
            held, t[0], waits, returning, s1_again, again, launch, resumes, t[1],
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(
            stdout.matches(" is not relaunched until ").count(),
            1,
            "{stdout}"
        );
        assert!(!stdout.contains(" is stopping: "), "{stdout}");
        assert_eq!(
            stdout.matches("\tRunning step 'T'\n").count(),
            2,
            "{stdout}"
        );
        assert_eq!(stdout.matches("\tS3_RAN\n").count(), 1, "{stdout}");
    }

    /// Lifecycle constraint 2 for a Service's own relaunch, and How Jobs Are
    /// Run "Service failure and restart" step 3: Service A
    /// (`completedTasks: RERUN`, scope S1 and S3) fails while the first
    /// Task of Step T runs, so S1 is being returned to the queue. Service B
    /// (`KEEP`, `maxRestarts: 1`, scope T) lists S1 and then fails during
    /// the same Task. Its relaunch would be in its Service Session, but it
    /// is not begun while S1 is being returned: B's failure uses its one
    /// relaunch, its Session ends, T waits for the requeue, and B starts
    /// again in a new Service Session once S1 has completed again. T keeps
    /// its first Task (B's `KEEP`) and resumes at its second, so every Task
    /// of T after the first sees B's launch that followed the second run
    /// of S1.
    #[test]
    fn test_rerun_pending_holds_the_relaunch_of_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_relaunch_held(&[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        assert_eq!(
            values_after(&stdout, "\tT_RAN "),
            [
                "1 N=1 b=1 s1runs=1",
                "2 N=2 b=2 s1runs=2",
                "3 N=3 b=2 s1runs=2"
            ],
            "{stdout}"
        );
        assert_relaunch_held_then_t_resumes(&stdout, "1 of 1", "2");
        assert!(!stdout.contains("Relaunching Service 'B'"), "{stdout}");
    }

    /// The same when B's restart fails before READY: the failure that was
    /// held used relaunch 1 of B's 2, so the launch after the restart that
    /// exits before READY is relaunched, in a new Service Session, as
    /// relaunch 2 of 2, and T's later Tasks see that launch.
    #[test]
    fn test_rerun_held_relaunch_counts_against_the_service_s_restarts() {
        let (code, stdout, stderr) = run_relaunch_held(&[
            (
                "restartPolicy: { maxRestarts: 1, completedTasks: KEEP }",
                "restartPolicy: { maxRestarts: 2, completedTasks: KEEP }",
            ),
            ("SECOND = 'ready'", "SECOND = 'early'"),
        ]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2", "3 s1runs=2"]);
        assert_eq!(
            values_after(&stdout, "\tT_RAN "),
            [
                "1 N=1 b=1 s1runs=1",
                "2 N=2 b=3 s1runs=2",
                "3 N=3 b=3 s1runs=2"
            ],
            "{stdout}"
        );
        assert_relaunch_held_then_t_resumes(&stdout, "1 of 2", "2");
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let relaunch = pos(
            &stdout,
            "\tRelaunching Service 'B' in a new Service Session (relaunch 2 of 2): ",
        );
        let launch3 = pos(&stdout, "\t[Service B] B_LAUNCH 3 ");
        assert!(launch2 < relaunch && relaunch < launch3, "{stdout}");
    }

    /// The same when B's relaunch is already under way when A's `RERUN` is
    /// observed: B fails first and relaunches in its Service Session, A
    /// fails once B's second launch has started, and that launch exits
    /// before READY once A has launched again. Its relaunch, in a new
    /// Service Session, would begin while S1 is being returned, so it is
    /// not begun: it uses relaunch 2 of 2, and B starts again once S1 has
    /// completed again.
    #[test]
    fn test_rerun_pending_holds_a_relaunch_already_under_way() {
        let (code, stdout, stderr) = run_relaunch_held(&[
            (
                "restartPolicy: { maxRestarts: 1, completedTasks: KEEP }",
                "restartPolicy: { maxRestarts: 2, completedTasks: KEEP }",
            ),
            (
                "A_FIRST_EXIT = lambda: os.path.exists(os.path.join(d, 't_started'))",
                "A_FIRST_EXIT = lambda: count('b') >= 2",
            ),
            (
                "FIRST_EXIT = lambda: count('a') >= 2",
                "FIRST_EXIT = lambda: os.path.exists(os.path.join(d, 't_started'))",
            ),
            ("SECOND = 'ready'", "SECOND = 'early_once_a_relaunched'"),
        ]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=1", "3 s1runs=2"]);
        assert_eq!(
            values_after(&stdout, "\tT_RAN "),
            [
                "1 N=1 b=2 s1runs=1",
                "2 N=2 b=3 s1runs=2",
                "3 N=3 b=3 s1runs=2"
            ],
            "{stdout}"
        );
        let first_relaunch = pos(
            &stdout,
            "\tRelaunching Service 'B' onRun in its Service Session (relaunch 1 of 2): ",
        );
        let a_unready = pos(&stdout, "\tService 'A' (scope: Steps S1, S3) is UNREADY: ");
        let held = pos(&stdout, &held_relaunch_line("Step T", "2 of 2"));
        assert!(first_relaunch < a_unready && a_unready < held, "{stdout}");
        assert_relaunch_held_then_t_resumes(&stdout, "2 of 2", "3");
        assert!(
            !stdout.contains("Relaunching Service 'B' in a new Service Session"),
            "{stdout}"
        );
    }

    /// The Service C that `test_rerun_held_relaunch_holds_the_relaunch_of_a_dependent`
    /// adds: `KEEP`, `maxRestarts: 1`, listing Service B. Its first launch
    /// exits once B's Service Session has ended (`<Dir>/b_ended`), its later
    /// ones stay READY, and its `onExit` creates `<Dir>/c_ended`.
    const SERVICE_C_DEPENDING_ON_B: &str = "  - name: C
    dependencies: [{ service: B }]
    ports: [{ name: main }]
    healthCheck: { type: STDOUT }
    restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
    script:
      actions:
        onRun:
          command: python
          args: [\"{{ Service.File.Run }}\"]
          cancelation: { mode: TERMINATE }
        onExit:
          command: python
          args: [\"-c\", \"import os\\nopen(os.path.join(r'{{ Param.Dir }}', 'c_ended'), 'w').close()\"]
      embeddedFiles:
        - name: Run
          type: TEXT
          data: |
            import os, time
            d = r'{{ Param.Dir }}'
            p = os.path.join(d, 'c')
            n = int(open(p).read()) + 1 if os.path.exists(p) else 1
            open(p, 'w').write(str(n))
            print('C_LAUNCH ' + str(n), flush=True)
            open(os.path.join(d, 'c_ready'), 'w').write(str(n))
            print('openjd_service_ready: up', flush=True)
            end = time.time() + 60
            if n == 1:
                while not os.path.exists(os.path.join(d, 'b_ended')) and time.time() < end: time.sleep(0.05)
                raise SystemExit(1)
            while True: time.sleep(0.2)
steps:
";

    /// The same for a Service that depends on B: Service C (`KEEP`) lists
    /// Service B and fails once B's relaunch has been held and B's Service
    /// Session has ended, while the same Task of T runs and before any gate
    /// has collected B's held relaunch. C depends on a held Service, so its
    /// relaunch is held too (lifecycle constraint 2: B is not READY), and C
    /// starts again in a new Service Session after B, once S1 has completed
    /// again.
    #[test]
    fn test_rerun_held_relaunch_holds_the_relaunch_of_a_dependent() {
        let (code, stdout, stderr) = run_relaunch_held(&[
            ("steps:\n", SERVICE_C_DEPENDING_ON_B),
            (
                "dependencies: [{ service: B }]\n    parameterSpace:",
                "dependencies: [{ service: B }, { service: C }]\n    parameterSpace:",
            ),
            (
                "not os.path.exists(os.path.join(d, 'b_ended')) and count('b_ready') < 2",
                "not os.path.exists(os.path.join(d, 'c_ended')) and count('c_ready') < 2",
            ),
        ]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let b_held = pos(&stdout, &held_relaunch_line("Step T", "1 of 1"));
        let c_held = pos(
            &stdout,
            "\tService 'C' (scope: Step T) is not relaunched until Step 'S1' has completed \
             again: Service 'B', which it depends on, is not started until Step 'S1' has \
             completed again (relaunch 1 of 1 used); it starts again in a new Service Session \
             then\n",
        );
        let t1 = pos(&stdout, "\tT_RAN 1 N=1 b=1 s1runs=1\n");
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let b_launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let c_again = pos(
            &stdout,
            "\tService 'C' (scope: Step T) is starting again in a new Service Session: Step \
             'S1' has completed again\n",
        );
        let c_launch2 = pos(&stdout, "\t[Service C] C_LAUNCH 2\n");
        let t2 = pos(&stdout, "\tT_RAN 2 N=2 b=2 s1runs=2\n");
        let order = [
            b_held, c_held, t1, s1_again, b_launch2, c_again, c_launch2, t2,
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(
            stdout.matches("\t[Service C] C_LAUNCH ").count(),
            2,
            "{stdout}"
        );
        assert!(!stdout.contains(" is stopping: "), "{stdout}");
    }

    /// The items of a `CHUNK[INT]` range expression such as `3-13` or `5`.
    fn chunk_items(chunk: &str) -> Vec<i64> {
        chunk
            .split(',')
            .flat_map(|part| match part.split_once('-') {
                Some((a, b)) => (a.parse::<i64>().unwrap()..=b.parse().unwrap()).collect(),
                None => vec![part.parse().unwrap()],
            })
            .collect()
    }

    /// The same for a Step whose Tasks are adaptive chunks
    /// (`targetRuntimeSeconds`): T resumes at the chunk it stopped at, with
    /// the chunking state of its first chunk, so every frame runs exactly
    /// once and only the first chunk ran against B's first launch.
    #[test]
    fn test_rerun_held_relaunch_resumes_an_adaptively_chunked_step() {
        let (code, stdout, stderr) = run_relaunch_held(&[(
            "taskParameterDefinitions: [{ name: N, type: INT, range: \"1-3\" }]",
            "taskParameterDefinitions:\n        - name: N\n          type: CHUNK[INT]\n          \
             range: \"1-30\"\n          chunks: { defaultTaskCount: 2, targetRuntimeSeconds: 1, \
             rangeConstraint: CONTIGUOUS }",
        )]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        assert_relaunch_held_then_t_resumes(&stdout, "1 of 1", "2");
        let runs = values_after(&stdout, "\tT_RAN ");
        assert_eq!(runs[0], "1 N=1-2 b=1 s1runs=1", "{stdout}");
        let mut frames = Vec::new();
        for (k, run) in runs.iter().enumerate() {
            let fields: Vec<&str> = run.split(' ').collect();
            assert_eq!(fields[0], (k + 1).to_string(), "{stdout}");
            if k > 0 {
                assert_eq!(&fields[2..], ["b=2", "s1runs=2"], "{stdout}");
            }
            frames.extend(chunk_items(fields[1].strip_prefix("N=").unwrap()));
        }
        assert_eq!(frames, (1..=30).collect::<Vec<i64>>(), "{stdout}");
    }

    /// The same when the readiness gate of the requeue, not the in-Task
    /// watcher, observes B's failure: B fails while the onExit of T's Step
    /// Environment runs, after T's Task and with A's `RERUN` pending. The
    /// gate does not begin B's relaunch while S1 is being returned, and B
    /// starts again, in a new Service Session, for Step T2 once S1 has
    /// completed again.
    #[test]
    fn test_rerun_requeue_gate_holds_the_relaunch_of_a_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_gate_observes_relaunch_of_service_listing_returned_step.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let t = pos(&stdout, "\tT_RAN\n");
        let held = pos(&stdout, &held_relaunch_line("Steps T, T2", "1 of 1"));
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Steps T, T2) is starting again in a new Service Session: \
             Step 'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let t2 = pos(&stdout, "\tT2_RAN s1runs=2\n");
        let order = [t, held, returning, s1_again, again, launch2, t2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains(" is stopping: "), "{stdout}");
        assert_eq!(stdout.matches("\tT_RAN\n").count(), 1, "{stdout}");
    }

    /// Runs `service_rerun_holds_lister_of_a_returned_lister_s_scope.yaml`
    /// with each replacement applied once.
    fn run_lister_of_returned_lister(replacements: &[(&str, &str)]) -> (i32, String, String) {
        run_with_dir(
            "service_rerun_holds_lister_of_a_returned_lister_s_scope.yaml",
            replacements,
        )
    }

    /// The replacements that make A fail while the readiness gate before T
    /// waits for Service G, which B lists, so that gate observes A's
    /// failure before it starts B, and that leave B and T's first Task
    /// without a failure to wait for.
    const LISTER_OF_RETURNED_LISTER_FIRST_START: [(&str, &str); 5] = [
        (
            "A_FIRST_EXIT = lambda: os.path.exists(os.path.join(d, 't_started'))",
            "A_FIRST_EXIT = lambda: os.path.exists(os.path.join(d, 'go'))",
        ),
        ("B_FAILS = True", "B_FAILS = False"),
        ("T_WAITS = True", "T_WAITS = False"),
        (
            "dependencies: [{ step: S2 }] # what B lists",
            "dependencies: [{ step: S2 }, { service: G }]",
        ),
        (
            "  - name: E\n    dependencies: [{ step: S2 }]\n",
            "  - name: G\n    ports: [{ name: main }]\n    healthCheck: { type: STDOUT }\n    \
             restartPolicy: { maxRestarts: 0, completedTasks: KEEP }\n    script: { actions: { \
             onRun: { command: python, args: [\"-c\", \"import os, time\\nd = r'{{ Param.Dir }}'\\n\
             open(os.path.join(d, 'go'), 'w').close()\\nc = os.path.join(d, 'a')\\nend = \
             time.time() + 60\\nwhile int((open(c).read() if os.path.exists(c) else '') or 0) < 2 \
             and time.time() < end: time.sleep(0.05)\\nprint('openjd_service_ready: up', \
             flush=True)\\nwhile True: time.sleep(0.2)\"], cancelation: { mode: TERMINATE } } } }\n  \
             - name: E\n    dependencies: [{ step: S2 }]\n",
        ),
    ];

    /// The requeue line of every run of
    /// `service_rerun_holds_lister_of_a_returned_lister_s_scope.yaml`: A's
    /// `RERUN` returns S1 and S3, D's returns S2 and E's S2b.
    const LISTER_OF_RETURNED_LISTER_RETURNING: &str = "\tReturning Step(s) 'S1', 'S2', \
        'S2b', 'S3' to the queue (their completed Tasks run again): Service(s) with \
        completedTasks: RERUN covering them were relaunched\n";

    /// Asserts a run of the template in which B's relaunch is held for
    /// `step` (S2, or S2b at the end of the chain): B's Session ends, T's
    /// first Task completes against B's first launch, T waits for the
    /// requeue, the requeue returns S1, S2, S2b and S3, and B starts again
    /// once `step` has run again, so T's later Tasks see results no `RERUN`
    /// returns.
    fn assert_lister_of_returned_lister_relaunch_held(stdout: &str, step: &str) {
        assert_b_launches(
            stdout,
            &[
                "1 s1runs=1 s2runs=1 s2bruns=1",
                "2 s1runs=2 s2runs=2 s2bruns=2",
            ],
        );
        assert_eq!(
            values_after(stdout, "\tT_RAN "),
            [
                "1 N=1 b=1 s1runs=1 s2runs=1 s2bruns=1",
                "2 N=2 b=2 s1runs=2 s2runs=2 s2bruns=2",
                "3 N=3 b=2 s1runs=2 s2runs=2 s2bruns=2"
            ],
            "{stdout}"
        );
        let held = pos(
            stdout,
            &format!(
                "\tService 'B' (scope: Step T) is not relaunched until Step '{step}' has \
                 completed again: Step '{step}' it lists is being returned to the queue \
                 (relaunch 1 of 1 used); it starts again in a new Service Session then\n"
            ),
        );
        let t1 = pos(stdout, "\tT_RAN 1 ");
        let waits = pos(
            stdout,
            &format!(
                "\tStep 'T' waits for the requeue: Service 'B' (scope: Step T) is not started \
                 again until Step '{step}' has completed again\n"
            ),
        );
        let returning = pos(stdout, LISTER_OF_RETURNED_LISTER_RETURNING);
        let step_again = pos(stdout, &format!("\t{step}_RAN 2\n"));
        let again = pos(
            stdout,
            &format!(
                "\tService 'B' (scope: Step T) is starting again in a new Service Session: Step \
                 '{step}' has completed again\n"
            ),
        );
        let launch2 = pos(stdout, "\t[Service B] B_LAUNCH 2 ");
        let order = [held, t1, waits, returning, step_again, again, launch2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains("Relaunching Service 'B'"), "{stdout}");
    }

    /// How Jobs Are Run "Service failure and restart" step 7 and lifecycle
    /// constraint 2, for a Step that a requeue returns only because a
    /// Service lists another returned Step: Service A (`RERUN`, scope S1,
    /// S3) fails while T runs, outside its scope, so its `RERUN` is pending;
    /// Service D (`RERUN`, scope S2) lists S1 and consumed its results, so
    /// the requeue returns S2 too. Service B (`KEEP`, scope T) lists S2 and
    /// fails once A has relaunched: S2 is being returned, so B's relaunch
    /// is not begun, and B starts again once S2 has completed again.
    #[test]
    fn test_rerun_holds_the_relaunch_of_a_service_listing_a_step_a_lister_s_rerun_returns() {
        let (code, stdout, stderr) = run_lister_of_returned_lister(&[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_lister_of_returned_lister_relaunch_held(&stdout, "S2");
    }

    /// The same at the end of a longer chain: B lists S2b, in the scope of
    /// Service E (`RERUN`), which lists S2, which the requeue returns
    /// because D lists S1. S2b is being returned from the moment A's
    /// `RERUN` is observed, so B's relaunch is held for it.
    #[test]
    fn test_rerun_holds_the_relaunch_of_a_service_at_the_end_of_a_chain_of_listers() {
        let (code, stdout, stderr) = run_lister_of_returned_lister(&[(
            "dependencies: [{ step: S2 }] # what B lists",
            "dependencies: [{ step: S2b }] # what B lists",
        )]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_lister_of_returned_lister_relaunch_held(&stdout, "S2b");
    }

    /// The same for a first start: A fails while the readiness gate before
    /// T waits for Service G, which B lists, so that gate observes A's
    /// `RERUN`. B, activated for T, lists S2, which that `RERUN` returns
    /// through D, so B is not started: T waits for the requeue, and B's
    /// only launch follows the second run of S2.
    #[test]
    fn test_rerun_holds_the_first_start_of_a_service_listing_a_step_a_lister_s_rerun_returns() {
        let (code, stdout, stderr) =
            run_lister_of_returned_lister(&LISTER_OF_RETURNED_LISTER_FIRST_START);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=2 s2runs=2 s2bruns=2"]);
        assert_eq!(
            values_after(&stdout, "\tT_RAN "),
            [
                "1 N=1 b=1 s1runs=2 s2runs=2 s2bruns=2",
                "2 N=2 b=1 s1runs=2 s2runs=2 s2bruns=2",
                "3 N=3 b=1 s1runs=2 s2runs=2 s2bruns=2"
            ],
            "{stdout}"
        );
        let waits = pos(
            &stdout,
            "\tStep 'T' waits for the requeue: Service 'B' (scope: Step T) is not started until \
             Step 'S2' has completed again\n",
        );
        let returning = pos(&stdout, LISTER_OF_RETURNED_LISTER_RETURNING);
        let s2_again = pos(&stdout, "\tS2_RAN 2\n");
        let launch = pos(&stdout, "\t[Service B] B_LAUNCH 1 ");
        let order = [waits, returning, s2_again, launch];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
    }

    /// How Jobs Are Run "Service failure and restart" step 7 for a Service
    /// that depends on a consumer with no Service Session at the requeue:
    /// Service A (`RERUN`, scope S1, S3) and Service B (`KEEP`, scope U, T),
    /// which lists S1, both fail while T runs, so B's relaunch is held for
    /// S1 and B has no Session when the requeue comes. Service R (`RERUN`,
    /// scope U) lists B and stopped with its scope: its `completedTasks`
    /// returns U all the same, so U runs again, after B and R have started
    /// again.
    #[test]
    fn test_rerun_returns_the_scope_of_a_held_consumer_s_stopped_dependent() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_returns_scope_of_a_held_consumer_s_dependent.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        assert_eq!(
            values_after(&stdout, "[Service R] R_LAUNCH "),
            ["1 s1runs=1", "2 s1runs=2"],
            "{stdout}"
        );
        let held = pos(&stdout, &held_relaunch_line("Steps T, U", "1 of 1"));
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3', 'U' to the queue (their completed Tasks run \
             again): Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let b_again = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let r_again = pos(&stdout, "\t[Service R] R_LAUNCH 2 ");
        let u_again = pos(&stdout, "\tU_RAN 2\n");
        let t2 = pos(&stdout, "\tT_RAN 2\n");
        let order = [held, returning, s1_again, b_again, r_again, u_again, t2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(stdout.matches("\tT_RAN 1\n").count(), 1, "{stdout}");
    }

    /// One combination of [`rerun_samples`].
    #[derive(Debug, Clone, Copy)]
    struct RerunSample {
        /// The `completedTasks` of B and of R; `None` when omitted.
        b_policy: Option<&'static str>,
        r_policy: Option<&'static str>,
        /// R lists Step U, in B's scope, and has Step V in its own, rather
        /// than listing B and having U in its scope.
        r_lists_step: bool,
        /// B fails while A's `RERUN` is pending, so its relaunch is held.
        b_fails: bool,
        /// A's first relaunch exits before it is READY, so its second begins
        /// a new Service Session.
        a_new_session: bool,
    }

    /// Every combination: 36 in which only A fails, and 12 in which B does
    /// too (a Service with `completedTasks` omitted has no relaunch, so its
    /// failure fails the run).
    fn rerun_samples() -> Vec<RerunSample> {
        let policies = [Some("KEEP"), Some("RERUN"), None];
        let mut out = Vec::new();
        for b_policy in policies {
            for r_policy in policies {
                for r_lists_step in [false, true] {
                    for (b_fails, a_new_session) in [(false, false), (false, true), (true, false)] {
                        if b_fails && b_policy.is_none() {
                            continue;
                        }
                        out.push(RerunSample {
                            b_policy,
                            r_policy,
                            r_lists_step,
                            b_fails,
                            a_new_session,
                        });
                    }
                }
            }
        }
        out
    }

    impl RerunSample {
        fn template(&self) -> String {
            let policy = |p: Option<&str>| match p {
                Some(p) => format!("{{ maxRestarts: 1, completedTasks: {p} }}"),
                None => "{ maxRestarts: 0 }".to_string(),
            };
            let service = |name: &str, lists: &str, policy: &str| {
                format!(
                    "  - name: {name}\n    dependencies: [{{ {lists} }}]\n    ports: [{{ name: \
                     main }}]\n    healthCheck: {{ type: STDOUT }}\n    restartPolicy: {policy}\n"
                )
            };
            let mut replacements = vec![
                (
                    service("B", "step: S1", &policy(Some("KEEP"))),
                    service("B", "step: S1", &policy(self.b_policy)),
                ),
                (
                    service("R", "service: B", &policy(Some("RERUN"))),
                    service(
                        "R",
                        if self.r_lists_step {
                            "step: U"
                        } else {
                            "service: B"
                        },
                        &policy(self.r_policy),
                    ),
                ),
            ];
            if self.r_lists_step {
                replacements.push((
                    "  - name: U\n    dependencies: [{ service: R }]\n".to_string(),
                    "  - name: U\n    dependencies: [{ service: B }]\n".to_string(),
                ));
                replacements.push((
                    "  - name: T\n".to_string(),
                    "  - name: V\n    dependencies: [{ service: R }]\n    script: { actions: { \
                     onRun: { command: python, args: [\"-c\", \"print('V_RAN')\"] } } }\n  - \
                     name: T\n"
                        .to_string(),
                ));
            }
            if !self.b_fails {
                replacements.push(("B_FAILS = True".to_string(), "B_FAILS = False".to_string()));
                // T's first Task waits for A's relaunch instead.
                replacements.push((
                    "while not os.path.exists(os.path.join(d, 'b_ended'))".to_string(),
                    "while open(os.path.join(d, 'a')).read() in ('', '1')".to_string(),
                ));
            }
            if self.a_new_session {
                replacements.push((
                    "  - name: A\n    ports: [{ name: main }]\n    healthCheck: { type: STDOUT \
                     }\n    restartPolicy: { maxRestarts: 1,"
                        .to_string(),
                    "  - name: A\n    ports: [{ name: main }]\n    healthCheck: { type: STDOUT \
                     }\n    restartPolicy: { maxRestarts: 2,"
                        .to_string(),
                ));
                replacements.push((
                    "            print('A_LAUNCH '".to_string(),
                    "            if n == 2:\n                raise SystemExit(1)\n            \
                     print('A_LAUNCH '"
                        .to_string(),
                ));
            }
            let mut template = std::fs::read_to_string(
                templates_dir()
                    .join("service_rerun_returns_scope_of_a_held_consumer_s_dependent.yaml"),
            )
            .unwrap()
            .replace("\r\n", "\n");
            for (from, to) in &replacements {
                assert_eq!(
                    template.matches(from.as_str()).count(),
                    1,
                    "{self:?}: {from}"
                );
                template = template.replace(from.as_str(), to);
            }
            template
        }

        /// The Steps the requeue returns (How Jobs Are Run "Service failure
        /// and restart" step 7), worked out for these graphs by hand. A's
        /// `RERUN` returns S1 and S3. B lists S1, so its own policy decides
        /// its scope: T, with U. R depends on B, or lists U, which B's
        /// policy may return; then its policy decides its own scope.
        fn returned(&self) -> Vec<&'static str> {
            let b_returns = self.b_policy != Some("KEEP");
            let r_returns = self.r_policy != Some("KEEP");
            let mut out = vec!["S1", "S3"];
            if b_returns {
                out.extend(["T", "U"]);
            }
            if self.r_lists_step {
                if b_returns && r_returns {
                    out.push("V");
                }
            } else if r_returns && !b_returns {
                out.push("U");
            }
            out
        }

        fn check(&self, stdout: &str) {
            let context = || format!("{self:?}\n{stdout}");
            let returned = self.returned();
            let line = stdout
                .lines()
                .filter_map(|l| l.split_once("\tReturning Step(s) "))
                .map(|(_, rest)| rest.split_once(" to the queue").unwrap().0)
                .collect::<Vec<_>>();
            let expected: Vec<String> = returned.iter().map(|s| format!("'{s}'")).collect();
            assert_eq!(line, [expected.join(", ")], "{}", context());

            let runs = |step: &str| all_pos(stdout, &format!("\t{step}_RAN")).len();
            let times = |step: &str| 1 + usize::from(returned.contains(&step) && step != "S3");
            assert_eq!(runs("S1"), 2, "{}", context());
            assert_eq!(runs("S3"), 1, "{}", context());
            assert_eq!(runs("U"), times("U"), "{}", context());
            if self.r_lists_step {
                assert_eq!(runs("V"), times("V"), "{}", context());
            }
            // T's running Task finishes, unless B, in whose scope it is,
            // fails under RERUN and cancels it; no further one starts when
            // the requeue returns T.
            let t1 = all_pos(stdout, "\tT_RAN 1\n").len();
            if self.b_fails && returned.contains(&"T") {
                assert!((1..=2).contains(&t1), "{}", context());
            } else {
                assert_eq!(t1, times("T"), "{}", context());
            }
            assert_eq!(all_pos(stdout, "\tT_RAN 2\n").len(), 1, "{}", context());

            // Lifecycle constraint 2: from A's failure on, B is launched only
            // once S1 has run again, and R only once B or U has.
            let b = all_pos(stdout, "\t[Service B] B_LAUNCH ");
            let r = all_pos(stdout, "\t[Service R] R_LAUNCH ");
            let failed = pos(stdout, "\tService 'A' (scope: Steps S1, S3) is UNREADY: ");
            let s1_again = pos(stdout, "\tS1_RAN 2\n");
            // B starts again when a Step of its scope is still to run: T's
            // second Task when B's relaunch is held, or a returned Step.
            let b_again = self.b_fails || ["T", "U"].iter().any(|s| returned.contains(s));
            assert_eq!(b.len(), 1 + usize::from(b_again), "{}", context());
            assert!(b[0] < failed, "{}", context());
            assert!(b.get(1).is_none_or(|b| s1_again < *b), "{}", context());
            let r_again = returned.contains(if self.r_lists_step { &"V" } else { &"U" });
            assert_eq!(r.len(), 1 + usize::from(r_again), "{}", context());
            assert!(r[0] < failed, "{}", context());
            if r_again {
                let after = if self.r_lists_step {
                    pos(stdout, "\tU_RAN 2\n")
                } else {
                    b[1]
                };
                assert!(after < r[1], "{}", context());
            }
        }

        /// Runs the combination in `dir`, killing the `openjd` and every
        /// process it started if it has not ended in 90 s.
        fn run(&self, dir: &Path) {
            let work = dir.join("work");
            std::fs::create_dir_all(&work).unwrap();
            let template = dir.join("template.yaml");
            std::fs::write(&template, self.template()).unwrap();
            // To files, so that a full pipe or an orphan cannot block the
            // wait.
            let (out, err) = (dir.join("stdout"), dir.join("stderr"));
            let mut child = cli_command(&[
                "run",
                template.to_str().unwrap(),
                "-p",
                &format!("Dir={}", work.display()),
            ])
            .stdout(std::fs::File::create(&out).unwrap())
            .stderr(std::fs::File::create(&err).unwrap())
            .spawn()
            .expect("failed to execute openjd");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break Some(status);
                }
                if std::time::Instant::now() >= deadline {
                    kill_tree(&mut child);
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            let read = |p: &Path| String::from_utf8_lossy(&std::fs::read(p).unwrap()).to_string();
            let (stdout, stderr) = (read(&out), read(&err));
            assert!(
                status.is_some_and(|s| s.success()),
                "{self:?} ended with {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            self.check(&stdout.replace("\r\n", "\n"));
        }
    }

    /// `openjd run` agrees with How Jobs Are Run "Service failure and
    /// restart" step 7 over every combination of [`rerun_samples`], at real
    /// timing with real processes: which Steps the requeue returns, how many
    /// times each runs, and that no Service is launched while a Step it lists
    /// is being returned (lifecycle constraint 2). The in-process enumerator
    /// `run::services::rerun_agreement` covers the interleavings; this checks
    /// that the binary behaves as the manager it drives does. 48 runs, 4 at a
    /// time, ordered by the files each process creates.
    #[test]
    fn test_rerun_returns_the_steps_of_step_7_over_a_sample_of_graphs() {
        let samples = rerun_samples();
        assert_eq!(samples.len(), 48);
        let dir = TempDir::new().unwrap();
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(sample) = samples.get(i) else { return };
                    sample.run(&dir.path().join(i.to_string()));
                });
            }
        });
    }

    /// Runs `service_rerun_one_poll_holds_lister_listed_before_rerun_service.yaml`,
    /// with the test hook that sleeps after each failure the
    /// manager handles (`OPENJD_RUN_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS`,
    /// `services::test_delay_after_relaunch_spawn`) set to `delay_ms` when
    /// given, so a background relaunch reaches its check of lifecycle
    /// constraint 2 before the manager handles the next failure of the
    /// same poll.
    fn run_one_poll(delay_ms: Option<u64>) -> (i32, String, String) {
        run_with_relaunch_spawn_delay(
            "service_rerun_one_poll_holds_lister_listed_before_rerun_service.yaml",
            delay_ms,
        )
    }

    /// Runs the template `name` with `-p Dir=<a new directory>`, and with
    /// the test hook `OPENJD_RUN_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS` set to
    /// `delay_ms` when given. The binary run is the `openjd` of the profile
    /// these tests are built in (`CARGO_BIN_EXE_openjd`), and the hook is
    /// read in every profile, so the tests that use it hold in debug and
    /// release builds alike.
    fn run_with_relaunch_spawn_delay(name: &str, delay_ms: Option<u64>) -> (i32, String, String) {
        let dir = TempDir::new().unwrap();
        let path = templates_dir().join(name);
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let dir_param = format!("Dir={}", work.display());
        let mut cmd = cli_command(&["run", path.to_str().unwrap(), "-p", &dir_param]);
        if let Some(ms) = delay_ms {
            cmd.env(
                "OPENJD_RUN_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS",
                ms.to_string(),
            );
        }
        let output = cmd.output().expect("failed to execute openjd");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }

    /// How Jobs Are Run "Service failure and restart" step 1 and lifecycle
    /// constraint 2, for failures one poll observes together: the readiness
    /// gate between T and the requeue handles the instance failures of
    /// Service B (`KEEP`, lists Step S1) and of Service A (`RERUN`, scope
    /// S1, S3), B's first.
    /// A's `RERUN` returns S1, so B's relaunch is not begun, whichever
    /// failure is handled first: the Steps being returned are decided for
    /// every failure of the poll before any relaunch begins. The hook that
    /// sleeps after each failure handled lets B's relaunch run to its check
    /// before A's failure is handled.
    #[test]
    fn test_rerun_observed_in_one_poll_holds_the_relaunch_of_a_lister_handled_first() {
        let (code, stdout, stderr) = run_one_poll(Some(500));
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let t = pos(&stdout, "\tT_RAN\n");
        let held = pos(&stdout, &held_relaunch_line("Steps T, T2", "1 of 1"));
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let t2 = pos(&stdout, "\tT2_RAN s1runs=2\n");
        let order = [t, held, returning, s1_again, launch2, t2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(stdout.matches("\tT2_RAN ").count(), 1, "{stdout}");
        assert!(!stdout.contains("Relaunching Service 'B'"), "{stdout}");
    }

    /// The same for the in-Task watcher: while T's first Task runs, Service
    /// C fails, and once C's relaunch has begun the watcher wakes for the
    /// failure of Service B (`KEEP`, lists Step S1), and the same poll shows
    /// that of Service A (`RERUN`, scope S1, S3). They are handled together,
    /// so A's `RERUN` holds B's relaunch: T waits for the requeue after its
    /// first Task and resumes at its second once S1 has run again and B has
    /// started again. The hook that sleeps after each failure handled gives
    /// B and A time to exit while C's relaunch is handled.
    #[test]
    fn test_rerun_observed_in_one_in_task_poll_holds_the_relaunch_of_a_lister_handled_first() {
        let (code, stdout, stderr) = run_with_relaunch_spawn_delay(
            "service_rerun_in_task_poll_holds_lister_listed_before_rerun_service.yaml",
            Some(1000),
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        assert_eq!(
            values_after(&stdout, "\tT_RAN "),
            ["1 b=1 s1runs=1", "2 b=2 s1runs=2"],
            "{stdout}"
        );
        let c_relaunch = pos(
            &stdout,
            "\tRelaunching Service 'C' onRun in its Service Session (relaunch 1 of 1): ",
        );
        let held = pos(&stdout, &held_relaunch_line("Step T", "1 of 1"));
        let t1 = pos(&stdout, "\tT_RAN 1 ");
        let waits = pos(
            &stdout,
            "\tStep 'T' waits for the requeue: Service 'B' (scope: Step T) is not started again \
             until Step 'S1' has completed again\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let order = [c_relaunch, held, t1, waits, returning, s1_again, launch2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(!stdout.contains("Relaunching Service 'B'"), "{stdout}");
    }

    /// How Jobs Are Run "Service failure and restart" step 7 and lifecycle
    /// constraint 6: R (`RERUN`, scope A and B) fails during B's Task, and
    /// the requeue returns A and B. X (scope A) had been stopped, once the
    /// Task Session had exited A's Step Environment, when its scope
    /// completed; it starts again in a new Service Session (a new port)
    /// when A runs again. Y (scope B) lists A, so it is stopped, but only
    /// once the Task Session has exited B's Step Environment, since its
    /// instance has not failed, and it starts again once A has completed
    /// again. Each client Environment's onExit reaches the launch it
    /// entered with.
    ///
    /// openjd run decides a requeue only at a gate or in the in-Task
    /// watcher, after a scope-completed Service such as X has stopped, so
    /// the case of step 7 in which such a Service's Session has not yet
    /// ended when the Step is returned does not arise here.
    #[test]
    fn test_rerun_restarts_a_scope_completed_service_and_stops_a_lister_after_its_client() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_restarts_scope_completed_and_listing_services.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let events: Vec<&str> = stdout
            .lines()
            .filter_map(|l| l.split_once('\t').map(|(_, rest)| rest))
            .filter(|l| {
                l.contains("_LAUNCH ")
                    || l.contains("_AT_CLIENT_EXIT ")
                    || l.starts_with("Service 'X' stopped")
                    || l.starts_with("Service 'Y' stopped")
                    || l.starts_with("Returning Step(s)")
                    || *l == "A_RAN"
                    || *l == "B_RAN"
            })
            .map(|l| l.split(" port=").next().unwrap())
            .collect();
        assert_eq!(
            events,
            [
                "[Service X] X_LAUNCH 1",
                "A_RAN",
                "X_AT_CLIENT_EXIT launch=1 alive=True",
                "Service 'X' stopped",
                "[Service Y] Y_LAUNCH 1",
                "Y_AT_CLIENT_EXIT launch=1 alive=True",
                "Service 'Y' stopped",
                "Returning Step(s) 'A', 'B' to the queue (their completed Tasks run again): \
                 Service(s) with completedTasks: RERUN covering them were relaunched",
                "[Service X] X_LAUNCH 2",
                "A_RAN",
                "X_AT_CLIENT_EXIT launch=2 alive=True",
                "Service 'X' stopped",
                "[Service Y] Y_LAUNCH 2",
                "B_RAN",
                "Y_AT_CLIENT_EXIT launch=2 alive=True",
                "Service 'Y' stopped",
            ],
            "{stdout}"
        );
        let ports: Vec<&str> = stdout
            .lines()
            .filter(|l| l.contains("[Service X] X_LAUNCH "))
            .filter_map(|l| l.split_once(" port=").map(|(_, p)| p))
            .collect();
        assert_eq!(ports.len(), 2, "{stdout}");
        assert_ne!(ports[0], ports[1], "a new Service Session has a new port");
        assert!(
            stdout.contains(
                "\tService 'Y' (scope: Step B) is starting again in a new Service Session: Step \
                 'A' has completed again\n"
            ),
            "{stdout}"
        );
    }

    /// How Jobs Are Run "Service failure and restart" step 7: Service B
    /// lists Step S1 and had been stopped when its scope (S2) completed.
    /// Service A (`completedTasks: RERUN`) fails while S3 runs, returning S1
    /// and S3 to the queue. B consumed S1's results, so its own `RERUN`
    /// returns S2 too, and B is started again in a new Service Session once
    /// S1 has completed again.
    #[test]
    fn test_rerun_restarts_a_stopped_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_restarts_stopped_service_listing_returned_step.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let stopped = pos(&stdout, "\tService 'B' stopped\n");
        let consumed = pos(
            &stdout,
            "\tService 'B' (scope: Step S2) stopped when its scope completed and starts again in \
             a new Service Session when its scope runs again: Step 'S1' it lists was returned to \
             the queue, and it consumed that Step's results (completedTasks: RERUN; no relaunch \
             attempt consumed)\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Step S2) is starting again in a new Service Session: Step \
             'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let s2 = all_pos(&stdout, "\tS2_RAN\n");
        assert_eq!(s2.len(), 2, "{stdout}");
        let order = [
            stopped, consumed, returning, s1_again, again, launch2, s2[1],
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
    }

    /// The `KEEP` line of a stopped Service that lists a returned Step.
    const STOPPED_KEEP_LINE: &str = "\tService 'B' (scope: Step S2) stopped when its scope \
        completed: Step 'S1' it lists was returned to the queue, and it consumed that Step's \
        results, but completedTasks: KEEP keeps its scope's completed Tasks; it starts again in a \
        new Service Session when a Step of its scope runs again\n";

    /// The same with B `completedTasks: KEEP`: its scope's completed Tasks
    /// stand, so nothing of its scope is returned, and no Step of its scope
    /// runs again, so B is not started again.
    #[test]
    fn test_rerun_keeps_a_stopped_keep_service_listing_a_returned_step_stopped() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_restarts_stopped_service_listing_returned_step.yaml",
            &[(
                "{ maxRestarts: 0, completedTasks: RERUN }",
                "{ maxRestarts: 0, completedTasks: KEEP }",
            )],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1"]);
        let kept = pos(&stdout, STOPPED_KEEP_LINE);
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        assert!(kept < returning && returning < s1_again, "{stdout}");
        assert_eq!(stdout.matches("\tS2_RAN\n").count(), 1, "{stdout}");
        assert!(!stdout.contains("starting again"), "{stdout}");
    }

    /// The same with Step S2, B's scope, also depending on Step S1: the
    /// RERUN returns S2 as a Step that depends on a returned Step (How Jobs
    /// Are Run "Service failure and restart" step 7), so B's scope runs
    /// again, and B, whose `KEEP` returned nothing itself, is started again
    /// in a new Service Session once S1 has completed again.
    #[test]
    fn test_rerun_restarts_a_stopped_keep_service_whose_scope_runs_again() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_restarts_stopped_service_listing_returned_step.yaml",
            &[
                (
                    "{ maxRestarts: 0, completedTasks: RERUN }",
                    "{ maxRestarts: 0, completedTasks: KEEP }",
                ),
                (
                    "  - name: S2\n    dependencies: [{ service: B }]",
                    "  - name: S2\n    dependencies: [{ service: B }, { step: S1 }]",
                ),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1", "2 s1runs=2"]);
        let kept = pos(&stdout, STOPPED_KEEP_LINE);
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched; dependent \
             Step(s) 'S2' return to the queue too (their completed Tasks run again: they \
             consumed the returned Steps' results)\n",
        );
        let s1_again = pos(&stdout, "\tS1_RAN 2\n");
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Step S2) is starting again in a new Service Session: Step \
             'S1' has completed again\n",
        );
        let launch2 = pos(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let s2 = all_pos(&stdout, "\tS2_RAN\n");
        assert_eq!(s2.len(), 2, "{stdout}");
        let order = [kept, returning, s1_again, again, launch2, s2[1]];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
    }

    /// Service A (`RERUN`) fails twice, during two runs of Step S3, and
    /// each RERUN returns Step S1, which the `KEEP` Service B lists. B had
    /// stopped when its scope completed; its `completedTasks` is applied
    /// at the first requeue only: it does not run again, so it consumes no
    /// further results of S1.
    #[test]
    fn test_rerun_twice_applies_a_stopped_keep_service_s_completed_tasks_once() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_twice_stopped_keep_service_listing_returned_step.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_b_launches(&stdout, &["1 s1runs=1"]);
        let returning = all_pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        assert_eq!(returning.len(), 2, "{stdout}");
        let kept = all_pos(&stdout, STOPPED_KEEP_LINE);
        assert_eq!(kept.len(), 1, "{stdout}");
        assert!(kept[0] < returning[0], "{stdout}");
        assert_eq!(stdout.matches("\tS1_RAN ").count(), 3, "{stdout}");
        assert_eq!(stdout.matches("\tS2_RAN\n").count(), 1, "{stdout}");
    }

    /// Service B lists Step S0 and had stopped when its scope (Step S2)
    /// completed. Service A1's RERUN returns S2, so B starts again when S2
    /// next runs (How Jobs Are Run "Service failure and restart" step 7).
    /// While S2 runs, Service A2's RERUN returns S0: B, READY again, is
    /// stopped as a Service with a Session that lists a returned Step, and
    /// started again once S0 has completed again.
    #[test]
    fn test_rerun_stops_a_restarted_service_listing_a_returned_step() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_restarted_stopped_service_listing_returned_step.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            values_after(&stdout, "[Service B] B_LAUNCH "),
            ["1 s0runs=1", "2 s0runs=1", "3 s0runs=2"],
            "{stdout}"
        );
        let first = pos(
            &stdout,
            "\tReturning Step(s) 'S2', 'S3' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let stopping = pos(
            &stdout,
            "\tService 'B' (scope: Step S2) is stopping: Step 'S0' it lists was returned to the \
             queue, and it consumed that Step's results (completedTasks: RERUN; no relaunch \
             attempt consumed)\n",
        );
        let second = pos(
            &stdout,
            "\tReturning Step(s) 'S0', 'S2' to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let again = pos(
            &stdout,
            "\tService 'B' (scope: Step S2) is starting again in a new Service Session: Step \
             'S0' has completed again\n",
        );
        let launch3 = pos(&stdout, "\t[Service B] B_LAUNCH 3 ");
        let order = [first, stopping, second, again, launch3];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert!(
            !stdout.contains("stopped when its scope completed"),
            "{stdout}"
        );
    }

    /// How Jobs Are Run "Service failure and restart" step 7, through a
    /// chain: Service A's RERUN returns S1 and S3; Service B lists S1, so it
    /// is stopped and its own RERUN returns S2 and S4; Service C lists S2,
    /// which only B's RERUN returns, so it is stopped in turn and its RERUN
    /// returns S2c and S5. All six Steps return in one requeue; its log line
    /// leaves out S4 and S5, which had not begun and are not in A's scope.
    #[test]
    fn test_rerun_stops_each_service_in_a_chain_listing_returned_steps() {
        let (code, stdout, stderr) = run_with_dir(
            "service_rerun_chain_of_services_listing_returned_steps.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let b_stopping = pos(
            &stdout,
            "\tService 'B' (scope: Steps S2, S4) is stopping: Step 'S1' it lists was returned to \
             the queue, and it consumed that Step's results (completedTasks: RERUN; no relaunch \
             attempt consumed)\n",
        );
        let c_stopping = pos(
            &stdout,
            "\tService 'C' (scope: Steps S2c, S5) is stopping: Step 'S2' it lists was returned \
             to the queue, and it consumed that Step's results (completedTasks: RERUN; no \
             relaunch attempt consumed)\n",
        );
        let returning = pos(
            &stdout,
            "\tReturning Step(s) 'S1', 'S2', 'S2c', 'S3' to the queue (their completed Tasks \
             run again): Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let c_again = pos(
            &stdout,
            "\tService 'C' (scope: Steps S2c, S5) is starting again in a new Service Session: \
             Step 'S2' has completed again\n",
        );
        let s2 = all_pos(&stdout, "\tS2_RAN\n");
        let s2c = all_pos(&stdout, "\tS2c_RAN\n");
        assert_eq!((s2.len(), s2c.len()), (2, 2), "{stdout}");
        assert!(b_stopping < returning, "{stdout}");
        let order = [c_stopping, returning, s2[1], c_again, s2c[1]];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(
            stdout.matches("\t[Service C] C_LAUNCH\n").count(),
            2,
            "{stdout}"
        );
        assert_eq!(stdout.matches("\tS5_RAN\n").count(), 1, "{stdout}");
    }

    /// The consumed-attempt count carried through a re-gate still fails the
    /// Service at exactly maxRestarts rather than looping forever.
    #[test]
    fn test_regate_still_fails_at_max_restarts() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("t");
        std::fs::write(&trace, "").unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_regate_exhausts_attempts.yaml",
            &["-p", &format!("Trace={}", trace.display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'B' (scope: Step Work) is FAILED: onRun exited before becoming READY \
                 (exit code: 7); 3 of 3 relaunch(es) used (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        // 1 start + 3 relaunches = 4 launches, no more.
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert_eq!(trace.matches("B launch").count(), 4, "{trace}");
        assert!(!stdout.contains("TASK_MUST_NOT_RUN"), "{stdout}");
    }

    /// Template Schemas §9.7: an `openjd_fail` line from `onRun` is an
    /// instance failure in itself. The runtime cancels `onRun` at once (the
    /// process never gets past the line), the `is UNREADY` reason is the
    /// message, and the relaunch stays in the Session (not a suspected port
    /// conflict).
    #[test]
    fn test_on_run_openjd_fail_cancels_the_instance_and_relaunches_in_the_session() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("m");
        let (code, stdout, stderr) = run_service_template(
            "service_on_run_openjd_fail.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let unready = "Service 'S' (scope: Step Work) is UNREADY: onRun reported openjd_fail: \
                       store corrupt (completedTasks: KEEP)";
        let canceled = "Service 'S' onRun (launch 1) canceled; exit code: N/A; store corrupt";
        let relaunch = "Relaunching Service 'S' onRun in its Service Session (relaunch 1 of 1): \
                        onRun reported openjd_fail: store corrupt";
        assert!(pos(&stdout, unready) < pos(&stdout, canceled), "{stdout}");
        assert!(pos(&stdout, canceled) < pos(&stdout, relaunch), "{stdout}");
        assert!(stdout.contains("[Service S] S launch 2"), "{stdout}");
        assert!(!stdout.contains("S1_SURVIVED"), "{stdout}");
        assert!(!stdout.contains("new Service Session"), "{stdout}");
        assert!(
            stdout.contains("TASK_1_DONE") && stdout.contains("TASK_2_DONE"),
            "{stdout}"
        );
    }

    /// `openjd_fail` BEFORE READY is a reported failure too: the reason is
    /// the message and the relaunch stays in the Session (onEnter does not
    /// run again).
    #[test]
    fn test_on_run_openjd_fail_before_ready_relaunches_in_the_session() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("m");
        let (code, stdout, stderr) = run_service_template(
            "service_on_run_openjd_fail_before_ready.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'S' (scope: Step Work) is UNREADY: onRun reported openjd_fail: store \
                 corrupt (completedTasks: KEEP)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Relaunching Service 'S' onRun in its Service Session (relaunch 1 of 1): onRun \
                 reported openjd_fail: store corrupt"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("exited before becoming READY"), "{stdout}");
        assert!(!stdout.contains("new Service Session"), "{stdout}");
        assert_eq!(stdout.matches("S_ONENTER").count(), 1, "{stdout}");
        assert!(!stdout.contains("S1_SURVIVED"), "{stdout}");
        assert!(stdout.contains("TASK_DONE"), "{stdout}");
    }

    /// A redacted value never reaches a Service failure's reason: not the
    /// `is UNREADY` / `is FAILED` lines, not the Results, not `--output json`.
    #[test]
    fn test_openjd_fail_reason_is_redacted_everywhere() {
        let (code, stdout, stderr) = run_service_template(
            "service_on_run_openjd_fail_redacted.yaml",
            &["--output", "json"],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!stdout.contains("hunter2xyz"), "{stdout}");
        assert!(!stderr.contains("hunter2xyz"), "{stderr}");
        assert!(
            stdout.contains("is UNREADY: onRun reported openjd_fail: bad ********"),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "\"reason\": \"onRun reported openjd_fail: bad ********; 0 of 0 relaunch(es)"
            ),
            "{stdout}"
        );
    }

    /// After `openjd_fail` the Service is UNREADY at once, while `onRun` is
    /// still exiting under its NOTIFY_THEN_TERMINATE grace: no further Task
    /// starts against the failed instance (constraint 3), and the restart
    /// decision is taken once the exit lands.
    #[test]
    fn test_openjd_fail_gates_tasks_while_on_run_exits_under_grace() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("m");
        let (code, stdout, stderr) = run_service_template(
            "service_on_run_openjd_fail_ntt_gates_tasks.yaml",
            &["-p", &format!("Marker={}", marker.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let unready = "is UNREADY: onRun reported openjd_fail: store corrupt";
        let relaunch = "Relaunching Service 'S' onRun in its Service Session (relaunch 1 of 1)";
        // UNREADY is logged on the line, before the canceled exit (which
        // waits out the 3 s grace), and the Task that was running completes.
        assert!(
            pos(&stdout, unready) < pos(&stdout, "TASK_1_DONE"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "TASK_1_DONE") < pos(&stdout, relaunch),
            "{stdout}"
        );
        // Tasks 2 and 3 run only against launch 2.
        assert!(
            pos(&stdout, "[Service S] S launch 2") < pos(&stdout, "TASK_2_DONE"),
            "{stdout}"
        );
        assert!(stdout.contains("TASK_3_DONE"), "{stdout}");
        assert_eq!(
            stdout.matches("Service 'S' is READY").count(),
            2,
            "{stdout}"
        );
    }

    /// `maxRestarts` exhausted: every relaunch after an exit-before-READY
    /// begins a new Service Session (new ports, onExit each time), then the
    /// Service is FAILED, the Job fails with a non-zero exit code, no Task
    /// runs, and the result names the Service.
    #[test]
    fn test_max_restarts_exhausted_fails_the_job() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_fail_exhausted.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!stdout.contains("TASK_MUST_NOT_RUN"), "{stdout}");
        assert!(
            stdout.contains(
                "Relaunching Service 'Broken' in a new Service Session (relaunch 2 of 2): onRun \
                 exited before becoming READY (exit code: 3)"
            ),
            "{stdout}"
        );
        let reason = "onRun exited before becoming READY (exit code: 3); 2 of 2 relaunch(es) \
                      used (restartPolicy.maxRestarts)";
        assert!(
            stdout.contains(&format!(
                "Service 'Broken' (scope: Step Never) is FAILED: {reason}"
            )),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "Service 'Broken' (scope: Step Never) failed: {reason}"
            )),
            "{stdout}"
        );
        assert!(!stderr.contains("ERROR: Service 'Broken'"), "{stderr}");
        assert_eq!(
            stdout
                .matches("Service 'Broken' (scope: Step Never) failed:")
                .count(),
            1,
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches("Service 'Broken' (scope: Step Never) is FAILED:")
                .count(),
            1,
            "{stdout}"
        );
        assert!(stdout.contains("Session ended with errors."), "{stdout}");
        assert!(
            stdout.contains(&format!(
                "Failed Service: Broken (scope: Step Never): {reason}"
            )),
            "{stdout}"
        );
        let lines = read_trace(&trace);
        let ports: std::collections::BTreeSet<&str> = lines
            .iter()
            .filter_map(|l| l.strip_prefix("launch port "))
            .collect();
        assert_eq!(ports.len(), 3, "each new Session gets new ports: {lines:?}");
        assert_eq!(
            lines.iter().filter(|l| *l == "exit").count(),
            3,
            "{lines:?}"
        );
    }

    /// The Task Session's cleanup runs before the result is printed: a
    /// failure to delete its working directory is logged before the
    /// `--- Results of local session ---` block and its `Failed Service:`
    /// line, so the result is the last thing the run prints. Step First
    /// leaves a directory it cannot delete (a read-only parent) in the
    /// Session's working directory; Step Second's Service fails its scope.
    #[cfg(unix)]
    #[test]
    fn test_session_cleanup_error_is_printed_before_the_result() {
        let dir = TempDir::new().unwrap();
        let template = dir.path().join("cleanup_then_fail.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: CleanupThenFail
services:
  - name: Broken
    ports: [{name: main}]
    healthCheck: {type: STDOUT, readinessTimeoutSeconds: 30}
    script:
      actions:
        onRun:
          command: python
          args: ["-c", "raise SystemExit(3)"]
steps:
  - name: First
    script:
      actions:
        onRun:
          command: python
          args: ["-c", "import os; d = os.path.join(r'{{ Session.WorkingDirectory }}', 'locked'); os.makedirs(os.path.join(d, 'x')); os.chmod(d, 0o555); print('LOCKED', d)"]
          timeout: 30
  - name: Second
    dependencies: [{service: "Broken"}]
    script:
      actions:
        onRun:
          command: python
          args: ["-c", "print('TASK_MUST_NOT_RUN')"]
          timeout: 30
"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        // Restore the locked directory's permissions and remove what the
        // failed cleanup left, before any assertion can fail.
        let locked = stdout.lines().find_map(|l| {
            l.split_once("LOCKED ")
                .map(|(_, d)| PathBuf::from(d.trim()))
        });
        let session_dir = locked.as_ref().and_then(|d| d.parent().map(PathBuf::from));
        if let (Some(locked), Some(session_dir)) = (&locked, &session_dir) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(session_dir);
        }
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let session_dir = session_dir.expect(&stdout);
        assert!(!stdout.contains("TASK_MUST_NOT_RUN"), "{stdout}");
        let cleanup = pos(
            &stdout,
            &format!(
                "Files within temporary directory {} could not be deleted: ",
                session_dir.display()
            ),
        );
        let results = pos(&stdout, "--- Results of local session ---");
        let failed = pos(
            &stdout,
            "Failed Service: Broken (scope: Step Second): onRun exited before becoming READY \
             (exit code: 3); 0 of 0 relaunch(es) used (restartPolicy.maxRestarts)",
        );
        assert!(
            pos(&stdout, "Local session ended.") < cleanup && cleanup < results && results < failed,
            "the cleanup error must come after the session ends and before the result:\n{stdout}"
        );
    }

    /// Exploratory report stumble S10 (`06b`): a `RERUN` Service whose
    /// relaunch budget is exhausted while a Task runs. The Task is canceled
    /// and returns to the queue, the Service is FAILED, and the Job fails —
    /// without announcing a requeue that never happens or opening a new Task
    /// Session for it.
    #[test]
    fn test_rerun_failed_service_does_not_announce_a_requeue() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_exhausted_mid_task.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Canceling the running Task of Step 'Work': a Service with completedTasks: RERUN \
                 is UNREADY; the Task returns to the queue"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains("Task canceled; it returns to the queue (not a Task failure)"),
            "{stdout}"
        );
        let reason = "onRun exited while the scope still had work (exit code: 1); 0 of 0 \
                      relaunch(es) used (restartPolicy.maxRestarts)";
        assert!(
            stdout.contains(&format!(
                "Service 'Flaky' (scope: Step Work) is FAILED: {reason}"
            )),
            "{stdout}"
        );
        assert!(
            !stdout.contains("Returning Step(s)"),
            "no requeue is announced for a FAILED Service:\n{stdout}"
        );
        assert!(
            !stdout.contains("New Task Session for the requeued Tasks"),
            "{stdout}"
        );
        assert!(!stdout.contains("Relaunching"), "{stdout}");
        assert!(
            stdout.contains(&format!(
                "Failed Service: Flaky (scope: Step Work): {reason}"
            )),
            "{stdout}"
        );
        // Task 1 completed; Task 2 was canceled; Task 3 never ran.
        assert!(stdout.contains("Chunks run: 1"), "{stdout}");
        let lines = read_trace(&trace);
        assert_eq!(
            lines,
            vec![
                "flaky launch",
                "task 1 start",
                "task 1 done",
                "task 2 start",
                "flaky crash"
            ],
            "{lines:?}"
        );
    }

    /// The structured result carries the FAILED Service.
    #[test]
    fn test_failed_service_in_json_result() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, _stderr) = run_service_template(
            "service_fail_exhausted.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "--output",
                "json",
            ],
        );
        assert_eq!(code, 1, "{stdout}");
        let json_start = stdout.find('{').expect("json output");
        let value: serde_json::Value = serde_json::from_str(&stdout[json_start..]).unwrap();
        assert_eq!(value["status"], "error");
        assert_eq!(value["failed_services"][0]["name"], "Broken");
        assert_eq!(value["failed_services"][0]["scope"], "Step Never");
        assert_eq!(
            value["failed_services"][0]["reason"],
            "onRun exited before becoming READY (exit code: 3); 2 of 2 relaunch(es) used \
             (restartPolicy.maxRestarts)"
        );
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .starts_with("Service 'Broken' (scope: Step Never) failed:"),
            "{value}"
        );
    }

    /// How Jobs Are Run lifecycle constraint 2: a Service that lists a Step
    /// that has failed is never started; and constraint 6: a Step that
    /// depends on a failed Step through a Service, or through an
    /// Environment that lists one, never runs. Step A fails; S lists A, B
    /// lists S, C requests Client, which lists S. The run fails at A, and
    /// none of S, B, Client or C ran.
    #[test]
    fn test_a_service_listing_a_failed_step_is_never_started() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_listing_a_failed_step.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let mut ran: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        ran.sort();
        assert_eq!(ran, ["a_ran"], "{stdout}");
        assert!(!stdout.contains("Service 'S' onRun launched"), "{stdout}");
        assert!(!stdout.contains("Running step 'B'"), "{stdout}");
        assert!(!stdout.contains("Running step 'C'"), "{stdout}");
    }

    /// Constraint 9: a Step whose selection schedules no Task does not
    /// start the Services scoped to it. The line names exactly those: not
    /// Elsewhere, which is not started either but is scoped to another Step.
    #[test]
    fn test_step_with_no_tasks_does_not_start_its_service() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_step_no_tasks.yaml",
            &[
                "-p",
                &format!("MarkerFile={}", marker.display()),
                "--step",
                "Work",
                "--tasks",
                "[]",
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let not_starting: Vec<&str> = stdout
            .lines()
            .filter_map(|l| l.split_once("\tNot starting ").map(|(_, rest)| rest))
            .collect();
        assert_eq!(
            not_starting,
            ["Service 'Unused' for Step 'Work': no Task of this Step will run"],
            "{stdout}"
        );
        assert!(!stdout.contains("Starting Service"), "{stdout}");
        assert!(!marker.exists(), "the Service must not have started");
        assert!(stdout.contains("Chunks run: 0"), "{stdout}");
    }

    /// An interruption cancels the running Task and stops every Service:
    /// `onRun` is canceled and `onExit` still runs (constraint 7).
    #[test]
    fn test_interrupt_stops_services() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let template = templates_dir().join("service_interruptible.yaml");
        let mut child = spawn_run_piped(
            &template,
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut collected = String::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    let hit = line.contains("READY_FOR_SIGNAL");
                    collected.push_str(&line);
                    collected.push('\n');
                    if hit {
                        break;
                    }
                }
                Err(_) => {
                    kill_tree(&mut child);
                    panic!("task never signaled readiness. output so far:\n{collected}");
                }
            }
        }
        if !send_interrupt(&child) {
            kill_tree(&mut child);
            #[cfg(windows)]
            {
                eprintln!("SKIPPED: no console available to deliver CTRL_BREAK_EVENT");
                return;
            }
            #[cfg(not(windows))]
            panic!("failed to deliver SIGINT to the CLI process");
        }
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    collected.push_str(&line);
                    collected.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    kill_tree(&mut child);
                    panic!("CLI did not exit within 60s of interruption. output:\n{collected}");
                }
            }
        }
        reader.join().unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1), "{collected}");
        assert!(
            collected.contains("Interruption signal received."),
            "{collected}"
        );
        assert!(collected.contains("Stopping Service: Store"), "{collected}");
        assert!(collected.contains("Service 'Store' stopped"), "{collected}");
        assert!(!collected.contains("EXIT_NORMAL"), "{collected}");
        assert_eq!(read_trace(&trace), vec!["service exit"]);
    }

    /// An interruption during the readiness gate's second pass, which runs
    /// after the Task Session has exited Client for a deferred stop of
    /// Front, ends the run without forming a new Task Session for the
    /// remaining Tasks.
    #[test]
    fn test_interrupt_during_the_gate_s_second_pass_forms_no_new_task_session() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let counter = dir.path().join("counter");
        let template =
            templates_dir().join("service_new_session_dependent_interrupt_during_second_pass.yaml");
        let mut child = spawn_run_piped(
            &template,
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("CounterFile={}", counter.display()),
            ],
        );
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut collected = String::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    let hit = line.contains("READY_FOR_SIGNAL");
                    collected.push_str(&line);
                    collected.push('\n');
                    if hit {
                        break;
                    }
                }
                Err(_) => {
                    kill_tree(&mut child);
                    panic!("Front never signaled readiness. output so far:\n{collected}");
                }
            }
        }
        if !send_interrupt(&child) {
            kill_tree(&mut child);
            #[cfg(windows)]
            {
                eprintln!("SKIPPED: no console available to deliver CTRL_BREAK_EVENT");
                return;
            }
            #[cfg(not(windows))]
            panic!("failed to deliver SIGINT to the CLI process");
        }
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    collected.push_str(&line);
                    collected.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    kill_tree(&mut child);
                    panic!("CLI did not exit within 60s of interruption. output:\n{collected}");
                }
            }
        }
        reader.join().unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1), "{collected}");
        assert!(
            collected.contains("Ending the Task Session before stopping Service 'Front'"),
            "{collected}"
        );
        assert!(
            collected.contains("Interruption signal received."),
            "{collected}"
        );
        assert!(
            !collected.contains("New Task Session for the remaining Tasks"),
            "{collected}"
        );
        assert!(
            !read_trace(&trace).iter().any(|l| l == "task 2 start"),
            "{collected}"
        );
    }

    /// An interruption while a re-gated Service waits for its upstream ends
    /// the run cleanly (a Results summary, exit 1), not with the internal
    /// "cannot order the start of Services" scheduling error.
    #[test]
    fn test_interrupt_while_a_regated_service_waits_ends_cleanly() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("t");
        std::fs::write(&trace, "").unwrap();
        let template = templates_dir().join("service_regate_interrupt_waiting.yaml");
        let mut child = spawn_run_piped(&template, &["-p", &format!("Trace={}", trace.display())]);
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut collected = String::new();
        // Wait until B has re-gated (its new Service Session), so it is idle
        // waiting for A, which is relaunching and never becomes READY. B's
        // relaunch in its Service Session can be refused first, because A
        // has failed by then (lifecycle constraint 2), which re-gates it too.
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    let hit = line.contains("Relaunching Service 'B' in a new Service Session")
                        || line.contains("Service 'B' onRun was not launched: Service 'A'");
                    collected.push_str(&line);
                    collected.push('\n');
                    if hit {
                        break;
                    }
                }
                Err(_) => {
                    kill_tree(&mut child);
                    panic!("B never re-gated. output so far:\n{collected}");
                }
            }
        }
        // Let Task 1 finish so the interrupt lands in the between-Tasks gate
        // where B waits for A — the gate that must terminate on cancel rather
        // than erroring or spinning.
        std::thread::sleep(Duration::from_millis(2500));
        if !send_interrupt(&child) {
            kill_tree(&mut child);
            #[cfg(windows)]
            {
                eprintln!("SKIPPED: no console available to deliver CTRL_BREAK_EVENT");
                return;
            }
            #[cfg(not(windows))]
            panic!("failed to deliver SIGINT to the CLI process");
        }
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    collected.push_str(&line);
                    collected.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    kill_tree(&mut child);
                    panic!("CLI did not exit within 60s of interruption. output:\n{collected}");
                }
            }
        }
        reader.join().unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1), "{collected}");
        assert!(
            collected.contains("Interruption signal received."),
            "{collected}"
        );
        assert!(
            collected.contains("--- Results of local session ---"),
            "{collected}"
        );
        assert!(
            !collected.contains("cannot order the start of Services"),
            "{collected}"
        );
    }

    /// "Service failure and restart" step 8 across an interrupted gate wait:
    /// D's new Service Session, promoted by the in-Task watcher during Task
    /// 1, is still accounted for when the gate's wait for D's later
    /// same-Session relaunch is interrupted by E's failure (`await_busy`
    /// restores `pending_replaced`). So L, which lists D and holds the port
    /// of D's first Session, is stopped and starts again before Task 2, and
    /// its second launch sees D's current port.
    #[test]
    fn test_a_new_session_promoted_during_a_task_survives_an_interrupted_wait() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_new_session_promoted_during_a_task_survives_an_interrupted_wait.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let trace = read_trace(&dir.path().join("trace"));
        let port = |prefix: &str| {
            trace
                .iter()
                .find_map(|l| l.strip_prefix(prefix))
                .unwrap_or_else(|| panic!("no '{prefix}' in {trace:?}\n{stdout}"))
                .to_string()
        };
        let d1 = port("D launch 1 port ");
        let d3 = port("D launch 3 port ");
        assert_ne!(d1, d3, "{trace:?}");
        assert_eq!(port("L launch 1 sees D port "), d1, "{trace:?}");
        let l2 = trace
            .iter()
            .position(|l| l.starts_with("L launch 2 sees D port "))
            .unwrap_or_else(|| panic!("L never started again: {trace:?}\n{stdout}"));
        assert_eq!(port("L launch 2 sees D port "), d3, "{trace:?}");
        let task2 = trace.iter().position(|l| l == "Task 2").unwrap();
        assert!(l2 < task2, "{trace:?}");
        assert!(
            stdout.contains(
                "Service 'L' (scope: Step S) is stopping: Service 'D' began a new Service Session"
            ),
            "{stdout}"
        );
    }

    /// "Service failure and restart" step 8 for a Service that began a new
    /// Service Session itself: L's onRun launched against M's first
    /// Session, then M moved to a new Session (new port) before L was READY,
    /// both settling in one gate pass. L holds M's old port
    /// (`Instance::dependency_sessions`), so the gate stops it and starts it
    /// again, and its third launch sees M's new port.
    #[test]
    fn test_a_replaced_lister_holding_an_old_session_is_stopped() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_replaced_lister_holding_an_old_session_is_stopped.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let trace = read_trace(&dir.path().join("trace"));
        let port = |prefix: &str| {
            trace
                .iter()
                .find_map(|l| l.strip_prefix(prefix))
                .unwrap_or_else(|| panic!("no '{prefix}' in {trace:?}\n{stdout}"))
                .to_string()
        };
        let m1 = port("M launch 1 port ");
        let m3 = port("M launch 3 port ");
        assert_ne!(m1, m3, "{trace:?}");
        assert_eq!(port("L launch 2 sees M port "), m1, "{trace:?}");
        assert_eq!(port("L launch 3 sees M port "), m3, "{trace:?}\n{stdout}");
        assert!(
            stdout.contains(
                "Service 'L' (scope: Step S) is stopping: Service 'M' began a new Service Session"
            ),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "is stopping: Service 'M' began") < pos(&stdout, "TASK_S_RAN"),
            "{stdout}"
        );
    }

    /// Lifecycle constraint 4 on an interruption: when the run is
    /// interrupted while the readiness gate waits for a relaunch of X whose
    /// `onRun` has been launched but is not READY, X's current instance has
    /// not failed, so D, a READY Service that lists X, is stopped first: D's
    /// `onExit` runs before X's. The gate leaves X's Session to `stop_set`,
    /// which stops in `stop_order` (`State::Stopping`).
    #[test]
    fn test_interrupt_during_a_relaunch_stops_a_ready_dependent_first() {
        let dir = TempDir::new().unwrap();
        let template = templates_dir()
            .join("service_interrupt_during_relaunch_stops_ready_dependent_first.yaml");
        let mut child =
            spawn_run_piped(&template, &["-p", &format!("Dir={}", dir.path().display())]);
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut collected = String::new();
        // Wait until X's relaunch has launched onRun again, in the gate
        // before A's Task.
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    let hit = line.contains("X_LAUNCH_2");
                    collected.push_str(&line);
                    collected.push('\n');
                    if hit {
                        break;
                    }
                }
                Err(_) => {
                    kill_tree(&mut child);
                    panic!("X never relaunched. output so far:\n{collected}");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
        if !send_interrupt(&child) {
            kill_tree(&mut child);
            #[cfg(windows)]
            {
                eprintln!("SKIPPED: no console available to deliver CTRL_BREAK_EVENT");
                return;
            }
            #[cfg(not(windows))]
            panic!("failed to deliver SIGINT to the CLI process");
        }
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    collected.push_str(&line);
                    collected.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    kill_tree(&mut child);
                    panic!("CLI did not exit within 60s of interruption. output:\n{collected}");
                }
            }
        }
        reader.join().unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1), "{collected}");
        assert!(
            collected.contains("Interruption signal received."),
            "{collected}"
        );
        assert!(!collected.contains("TASK_A_RAN"), "{collected}");
        assert!(collected.contains("Service 'D' is READY"), "{collected}");
        assert!(
            pos(&collected, "Stopping Service: D") < pos(&collected, "Stopping Service: X"),
            "{collected}"
        );
        let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
        assert_eq!(trace, "D onExit\nX onExit\n", "{collected}");
    }

    /// The RFC's Valkey example adapted: the Service's `onEnter` puts a fake
    /// `valkey-server` on PATH with `openjd_env` (the RFC's `conda create`),
    /// the Service's bare `valkey-server` `onRun` resolves through it, and
    /// the Tasks consume the endpoint without the fake binary on their own
    /// PATH.
    #[test]
    fn test_valkey_example_on_enter_provisions_the_binary() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_valkey_conda.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        // onEnter's PATH export, then the fake binary found through it by
        // onRun.
        assert!(
            stdout.contains("\t[Service Cache] openjd_env: PATH="),
            "{stdout}"
        );
        assert!(
            pos(
                &stdout,
                "\t[Service Cache] --------- Service onEnter: Cache"
            ) < pos(
                &stdout,
                "\t[Service Cache] --------- Service onRun: Cache (launch 1)"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains("FAKE_VALKEY_LISTENING 127.0.0.1 "),
            "{stdout}"
        );
        assert!(stdout.contains("Service 'Cache' is READY"), "{stdout}");
        for frame in 1..=3 {
            assert!(
                stdout.contains(&format!("FRAME {frame} CACHED done")),
                "{stdout}"
            );
        }
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
        let mut lines = read_trace(&trace);
        lines.sort();
        assert_eq!(
            lines,
            vec![
                "frame 1 valkey-server-on-task-path=False",
                "frame 2 valkey-server-on-task-path=False",
                "frame 3 valkey-server-on-task-path=False",
            ]
        );
    }

    /// Template Schemas §9.1 rule 1 / How Jobs Are Run "Service lifecycle"
    /// constraint 6: scope by dependency. Coord is listed by Scatter and
    /// Gather, not by Unrelated: it starts when Scatter is about to run,
    /// one instance persists across both Steps (Gather reads what Scatter's
    /// three Tasks stored), and it is stopped — onExit run, `stopped`
    /// logged — before Unrelated's Task runs, which finds its endpoint
    /// refused.
    #[test]
    fn test_scope_by_dependency_two_of_three_steps() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_scope_two_of_three.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'Coord' (scope: Steps Gather, Scatter) endpoints: main -> "),
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches("\t--------- Starting Service: Coord")
                .count(),
            1,
            "one Service Session across both Steps:\n{stdout}"
        );
        assert!(
            pos(&stdout, "Starting Service: Coord") < pos(&stdout, "Running step 'Scatter'")
                && pos(&stdout, "Service 'Coord' is READY") < pos(&stdout, "SCATTER 1 OK"),
            "{stdout}"
        );
        assert!(stdout.contains("GATHERED part1,part2,part3"), "{stdout}");
        assert!(
            pos(&stdout, "GATHERED") < pos(&stdout, "Stopping Service: Coord")
                && pos(&stdout, "[Service Coord] COORD_EXIT")
                    < pos(&stdout, "Service 'Coord' stopped")
                && pos(&stdout, "Service 'Coord' stopped")
                    < pos(&stdout, "Running step 'Unrelated'"),
            "Coord stops once its scope completes, before Unrelated:\n{stdout}"
        );
        assert!(stdout.contains("UNRELATED_RAN COORD_GONE True"), "{stdout}");
        assert!(stdout.contains("Chunks run: 5"), "{stdout}");
        let lines = read_trace(&trace);
        let lines: Vec<&str> = lines
            .iter()
            .map(String::as_str)
            .filter(|l| !l.starts_with("endpoint "))
            .collect();
        assert_eq!(
            lines,
            vec![
                "coord launch",
                "scatter 1",
                "scatter 2",
                "scatter 3",
                "gather part1,part2,part3",
                "coord exit",
                "unrelated coord_gone=True",
            ]
        );
    }

    /// Template Schemas §9 item 4 / How Jobs Are Run constraint 2: a Service
    /// with `dependencies: [{dependsOn: Prepare}]` starts only after
    /// Prepare's Task completed. Use — listed first, listing only
    /// `service:Indexer` and no Step of its own — runs after Prepare through
    /// the Step edge the Service's dependencies imply.
    #[test]
    fn test_service_dependencies_start_after_the_listed_step() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_dependencies_after_step.yaml",
            &["-p", &format!("TraceFile={}", trace.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("INDEXER_UP_DURING_PREPARE False"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'Indexer' (scope: Step Use) endpoints: main -> "),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Running step 'Prepare'") < pos(&stdout, "INDEXER_UP_DURING_PREPARE")
                && pos(&stdout, "INDEXER_UP_DURING_PREPARE")
                    < pos(&stdout, "Starting Service: Indexer")
                && pos(&stdout, "Running step 'Prepare'") < pos(&stdout, "Running step 'Use'"),
            "the Service starts after its dependency Step's Task completed:\n{stdout}"
        );
        assert!(
            stdout.contains("[Service Indexer] INDEXER_READ prepared-content"),
            "{stdout}"
        );
        assert!(stdout.contains("USE_GOT prepared-content"), "{stdout}");
        assert!(stdout.contains("Chunks run: 2"), "{stdout}");
    }

    /// `--step Use` without `--run-dependencies` skips Prepare, which the
    /// Indexer depends on. The Service is started as if Prepare had
    /// completed, and the log says so before the Service starts.
    #[test]
    fn test_service_step_dependency_outside_the_selection_is_logged() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_dependencies_after_step.yaml",
            &[
                "--step",
                "Use",
                "-p",
                &format!("TraceFile={}", trace.display()),
            ],
        );
        // Without Prepare's file the Indexer's onRun exits before READY.
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let note = "Service 'Indexer' depends on Step(s) 'Prepare', which is not being run \
                    (--step without --run-dependencies); starting it as if it had completed";
        assert!(
            pos(&stdout, note) < pos(&stdout, "Starting Service: Indexer"),
            "{stdout}"
        );
        assert!(!stdout.contains("Running step 'Prepare'"), "{stdout}");
    }

    /// Two Services of the run pin the same TCP port number: the single-host
    /// runner knows both pins before starting anything and fails before
    /// either is launched, with the allocator's message naming the holder.
    #[test]
    fn test_two_services_pinning_one_port_fail_before_any_start() {
        let (code, stdout, stderr) =
            run_service_template("service_same_pinned_port_invalid.yaml", &[]);
        assert_ne!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stderr.contains(
                "Service 'B' port 'p' requests TCP port 47213, which is already allocated to \
                 another Service of this run (Service 'A' port 'p')"
            ),
            "{stderr}"
        );
        assert!(!stdout.contains("Starting Service"), "{stdout}");
        assert!(!stdout.contains("is READY"), "{stdout}");
    }

    /// Template Schemas §1.1 item 9, §1.2.2 item 2, §9.8: `externalServices`
    /// satisfied by an attached Environment Template. `Service.R.main.*`
    /// resolves to the attached Service's endpoint both in the Task's
    /// arguments and in a Job Environment's variable; the attached Service
    /// is logged with its document and has scope every Step.
    #[test]
    fn test_external_services_satisfied_by_environment() {
        let env_path = templates_dir().join("service_required_provider.yaml");
        let env_path = env_path.to_str().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_required_consumer.yaml",
            &["--environment", env_path],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let marker = format!(
            "Service 'R' (from {env_path}) (scope: every Step) endpoints: main -> 127.0.0.1:"
        );
        let at = pos(&stdout, &marker) + marker.len();
        let port: u16 = stdout[at..]
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            stdout.contains(&format!("TASK_DIRECT {port} R_SAYS_HI")),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("TASK_VIA_ENV {port} R_SAYS_HI")),
            "{stdout}"
        );
        assert!(stdout.contains("SAME_ENDPOINT True"), "{stdout}");
        assert!(
            pos(&stdout, &format!("Service 'R' (from {env_path}) is READY"))
                < pos(&stdout, "Entering Environment: RClient"),
            "{stdout}"
        );
        assert!(stdout.contains("Chunks run: 1"), "{stdout}");
    }

    /// An `externalServices` entry that the attachments do not satisfy is
    /// rejected at submission (Template Schemas §1.2.2 item 2): non-zero
    /// exit, no Session started, and the model error at
    /// `JobTemplate -> externalServices[0]` of the Submission, or, with no
    /// Environment Template attached, at the Job Template's own
    /// `externalServices[0]` (Template Schemas §7.4.1).
    fn assert_requirement_rejected(environments: &[&str], message: &str) {
        let mut args = Vec::new();
        let paths: Vec<String> = environments
            .iter()
            .map(|e| templates_dir().join(e).to_str().unwrap().to_string())
            .collect();
        for p in &paths {
            args.push("--environment");
            args.push(p.as_str());
        }
        let (code, stdout, stderr) = run_service_template("service_required_consumer.yaml", &args);
        assert_ne!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!stdout.contains("Session start"), "{stdout}");
        let mut message = message.to_string();
        for (name, p) in environments.iter().zip(&paths) {
            message = message.replace(&format!("<{name}>"), p);
        }
        let at = if environments.is_empty() {
            "JobTemplate\nexternalServices[0]"
        } else {
            "Submission\nJobTemplate -> externalServices[0]"
        };
        assert!(
            stderr.contains(&format!("1 validation error for {at}:\n\t{message}\n")),
            "expected {message:?} in stderr:\n{stderr}"
        );
    }

    /// Without an attachment the CLI adds how to supply one.
    #[test]
    fn test_external_services_unmet_without_attachment() {
        assert_requirement_rejected(
            &[],
            "required Service 'R' is not provided: no Environment Template is attached \
             (Template Schemas §1.2.2 item 2).\nThe Job Template requires the external \
             Service(s) 'R': attach an Environment Template that declares each with \
             --environment.",
        );
    }

    #[test]
    fn test_external_services_unmet_by_attachment_without_the_service() {
        assert_requirement_rejected(
            &["env_plain_expr_greeting.yaml"],
            "required Service 'R' is not provided: none of the attached Environment Templates \
             (<env_plain_expr_greeting.yaml>) defines a Service named 'R' (Template Schemas \
             §1.2.2 item 2).",
        );
    }

    #[test]
    fn test_external_services_ambiguous_two_attachments() {
        assert_requirement_rejected(
            &[
                "service_required_provider.yaml",
                "service_required_provider_missing_port.yaml",
            ],
            "required Service 'R' is ambiguous: 2 attached Environment Templates define a \
             Service with that name (<service_required_provider.yaml>, \
             <service_required_provider_missing_port.yaml>); a requirement must match exactly \
             one (Template Schemas §1.2.2 item 2).",
        );
    }

    #[test]
    fn test_external_services_provider_missing_port() {
        assert_requirement_rejected(
            &["service_required_provider_missing_port.yaml"],
            "required Service 'R' is provided by <service_required_provider_missing_port.yaml>, \
             which is missing port 'main'; its ports: other (Template Schemas §1.2.2 item 2).",
        );
    }

    #[test]
    fn test_external_services_provider_protocol_mismatch() {
        assert_requirement_rejected(
            &["service_required_provider_udp.yaml"],
            "required Service 'R' is provided by <service_required_provider_udp.yaml>, whose \
             port 'main' has protocol UDP but the requirement declares TCP (Template Schemas \
             §1.2.2 item 2).",
        );
    }

    /// Template Schemas §4 item 8: a Service's Sessions
    /// select Environments as a Step's do, with no exception for a
    /// `BY_DEFAULT` (the default) Job Environment that lists the Service.
    /// Without a decline, X's Sessions would enter XClient, which lists X:
    /// the cycle `X -> X`, rejected. With X's disabled `environment:`
    /// dependency, XClient is entered in the Task Session (its variable,
    /// resolved from the Service it lists, reaches the Task) and not in X's
    /// Service Session (X's onRun sees it unset); Plain, which lists no
    /// Service, is entered in both.
    #[test]
    fn test_service_session_declines_a_by_default_environment_that_lists_it() {
        let dir = TempDir::new().unwrap();
        let original = std::fs::read_to_string(
            templates_dir().join("service_env_listing_service_not_entered.yaml"),
        )
        .unwrap();
        let decline = "    dependencies:\n      - environment: XClient\n        enableIf: false\n";
        assert_eq!(original.matches(decline).count(), 1, "{original}");
        let undeclined = dir.path().join("undeclined.yaml");
        std::fs::write(&undeclined, original.replace(decline, "")).unwrap();
        let (code, stdout, stderr) = run_cli(&["run", undeclined.to_str().unwrap()]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stderr.contains(
                "Model validation error: 1 validation error for JobTemplate\nJobTemplate: \
                 dependencies contain a cycle: Service X -> Service X (the Sessions of Service X \
                 enter Job Environment 'XClient', which lists Service 'X', so it would wait for \
                 itself to be READY. There is no exception for an Environment that lists the \
                 Service: keep the Service's Sessions out of it: drop any 'environment:' \
                 dependency of the Service that requests it, and decline a BY_DEFAULT one with a \
                 disabled 'environment:' dependency of the Service, or make it ON_REQUEST and \
                 request it only from the Steps that need it; Template Schemas §3.2 constraint \
                 12).\n"
            ),
            "stderr: {stderr}"
        );

        let (code, stdout, stderr) =
            run_service_template("service_env_listing_service_not_entered.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'X' (scope: every Step) endpoints: main -> "),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'X' Session enters Job Environment(s): Plain\n"),
            "{stdout}"
        );
        assert!(
            stdout.contains("[Service X] --------- Entering Environment: Plain"),
            "{stdout}"
        );
        assert!(
            !stdout.contains("[Service X] --------- Entering Environment: XClient"),
            "{stdout}"
        );
        assert!(
            stdout.contains("[Service X] SERVICE_SEES_X_ENDPOINT UNSET"),
            "{stdout}"
        );
        assert!(
            stdout.contains("[Service X] SERVICE_SEES_PLAIN plain-value"),
            "{stdout}"
        );
        assert!(
            stdout.contains("\t--------- Entering Environment: XClient"),
            "{stdout}"
        );
        assert!(stdout.contains("X_SAYS_HI PLAIN plain-value"), "{stdout}");
    }

    /// Template Schemas §9.1 rule 2 through an entering edge: Front's
    /// Sessions enter the `ON_REQUEST` Job Environment E, which lists Back,
    /// so Back's scope is Front's (Step A) though no Step lists Back or
    /// requests E, and Front's Session sees Back's port through E.
    #[test]
    fn test_service_scope_follows_a_services_entered_environment() {
        let (code, stdout, stderr) =
            run_service_template("service_scope_through_entered_environment.yaml", &[]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'Back' (scope: Step A) endpoints: main -> "),
            "{stdout}"
        );
        assert!(
            stdout.contains("Service 'Front' (scope: Step A) endpoints: main -> "),
            "{stdout}"
        );
        assert!(
            stdout.contains("[Service Front] FRONT_SEES_BACK_PORT True"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Service 'Back' (scope: Step A) endpoints")
                < pos(&stdout, "Service 'Front' (scope: Step A) endpoints"),
            "{stdout}"
        );
        assert!(stdout.contains("STEP_A_RAN"), "{stdout}");
        assert!(stdout.contains("STEP_B_RAN"), "{stdout}");
    }

    /// Template Schemas §4 item 8 / §9.1 rule 3: a Job Environment that lists
    /// a Service it never references — an opaque consumer that reaches the
    /// Service by other means — puts every Step in the Service's scope. No
    /// Step lists or references the Service either, yet it is up Job-wide:
    /// READY before the Environment is entered (its endpoint file exists
    /// when the first Task reads it), still up for a second Step, and
    /// stopped once at the end. The Environment lists Store, so Store
    /// declines it (entering it would be a cycle) and Store's Service
    /// Session does not enter it and never sees its variable.
    #[test]
    fn test_job_environment_dependency_without_reference_keeps_the_service_up_job_wide() {
        let dir = TempDir::new().unwrap();
        let endpoint = dir.path().join("endpoint.txt");
        let (code, stdout, stderr) = run_service_template(
            "service_job_environment_dependency_opaque.yaml",
            &["-p", &format!("EndpointFile={}", endpoint.display())],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'Store' (scope: every Step) endpoints: main -> "),
            "{stdout}"
        );
        // Entered in the Task Session only, after the Service is READY and
        // before the first Task; not in the Service Session, since Store
        // declines Opaque, which lists it.
        assert!(stdout.contains("OPAQUE_ENTER"), "{stdout}");
        assert!(
            stdout.contains("Service 'Store' Session enters no Job Environment\n"),
            "{stdout}"
        );
        assert!(
            stdout.contains("[Service Store] SERVICE_SEES_OPAQUE UNSET"),
            "{stdout}"
        );
        assert!(
            pos(&stdout, "openjd_service_ready: STORE") < pos(&stdout, "OPAQUE_ENTER"),
            "{stdout}"
        );
        // Both Tasks reach the Service through the file, with no Step
        // listing it and the Environment's variable set.
        assert!(stdout.contains("FIRST_GOT STORE OPAQUE yes"), "{stdout}");
        assert!(stdout.contains("SECOND_GOT STORE"), "{stdout}");
        assert!(
            stdout.contains("[Service Store] STORE_EXIT False"),
            "{stdout}"
        );
        assert_eq!(stdout.matches("STORE_EXIT").count(), 1, "{stdout}");
        assert!(
            pos(&stdout, "SECOND_GOT STORE") < pos(&stdout, "[Service Store] STORE_EXIT"),
            "{stdout}"
        );
    }

    /// How Jobs Are Run "Service failure and restart" step 7: Flaky (RERUN)
    /// has scope Steps A, B; C depends on A and is outside the scope; B
    /// depends on C. Flaky exits while B's Task runs: A's and B's completed
    /// Tasks return to the queue, and so do those of C, a dependent of the
    /// returned Step A, so C's Task runs twice.
    #[test]
    fn test_rerun_returns_dependent_step_outside_the_scope_to_the_queue() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_dependent_step.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("MarkerFile={}", marker.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Returning Step(s) 'A', 'B' to the queue (their completed Tasks run again): \
                 Service(s) with completedTasks: RERUN covering them were relaunched; dependent \
                 Step(s) 'C' return to the queue too (their completed Tasks run again: they \
                 consumed the returned Steps' results)\n"
            ),
            "{stdout}"
        );
        assert!(
            stdout.contains(
                "Canceling the running Task of Step 'B': a Service with completedTasks: RERUN \
                 is UNREADY; the Task returns to the queue"
            ),
            "{stdout}"
        );
        for step in ["A", "C", "B"] {
            assert_eq!(
                stdout.matches(&format!("Running step '{step}'")).count(),
                2,
                "{stdout}"
            );
        }
        assert!(stdout.contains("Chunks run: 5"), "{stdout}");
        let lines = read_trace(&trace);
        assert_eq!(
            lines,
            vec![
                "flaky launch",
                "task A start",
                "task A done",
                "task C start",
                "task C done",
                "task B start",
                "flaky crash",
                "flaky launch",
                "task A start",
                "task A done",
                "task C start",
                "task C done",
                "task B start",
                "task B done",
            ]
        );
    }

    /// How Jobs Are Run "Service failure and restart" step 7 / lifecycle
    /// constraint 8: Solo (scope Step A) is stopped once A completes. Flaky
    /// (RERUN, scope Steps A, B) exits while B runs and returns A to
    /// pending, so Solo is started again in a new Service Session — new
    /// port, onExit run again — when A next becomes schedulable.
    #[test]
    fn test_rerun_restarts_a_service_whose_scope_had_completed() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        let marker = dir.path().join("marker");
        let (code, stdout, stderr) = run_service_template(
            "service_rerun_restarts_completed_scope.yaml",
            &[
                "-p",
                &format!("TraceFile={}", trace.display()),
                "-p",
                &format!("MarkerFile={}", marker.display()),
            ],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("Service 'Solo' (scope: Step A) endpoints: main -> "),
            "{stdout}"
        );
        assert_eq!(
            stdout.matches("\t--------- Starting Service: Solo").count(),
            2,
            "{stdout}"
        );
        assert_eq!(
            stdout
                .matches("\t--------- Starting Service: Flaky")
                .count(),
            1,
            "{stdout}"
        );
        assert!(
            pos(&stdout, "Service 'Solo' stopped") < pos(&stdout, "Running step 'B'"),
            "Solo stops once its scope completes:\n{stdout}"
        );
        let rerun = "Returning Step(s) 'A', 'B' to the queue (their completed Tasks run again): \
                     Service(s) with completedTasks: RERUN covering them were relaunched\n";
        let at = pos(&stdout, rerun);
        assert!(
            stdout[at..].contains("\t--------- Starting Service: Solo"),
            "Solo starts again after the RERUN:\n{stdout}"
        );
        assert!(stdout.contains("Chunks run: 3"), "{stdout}");
        let lines = read_trace(&trace);
        let solo_ports: Vec<&str> = lines
            .iter()
            .filter_map(|l| l.strip_prefix("solo launch "))
            .collect();
        assert_eq!(solo_ports.len(), 2, "{lines:?}");
        assert_ne!(
            solo_ports[0], solo_ports[1],
            "a new Service Session gets new ports: {lines:?}"
        );
        let shape: Vec<String> = lines
            .iter()
            .map(|l| {
                if l.starts_with("solo launch ") {
                    "solo launch".to_string()
                } else if l.starts_with("task A ") {
                    "task A".to_string()
                } else {
                    l.clone()
                }
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "solo launch",
                "task A",
                "solo exit",
                "task B start",
                "flaky crash",
                "solo launch",
                "task A",
                "solo exit",
                "task B start",
                "task B done",
            ]
        );
        // Each run of A saw its own Solo Session's port.
        let task_a_ports: Vec<&str> = lines
            .iter()
            .filter_map(|l| l.strip_prefix("task A "))
            .map(|rest| rest.split(' ').next().unwrap())
            .collect();
        assert_eq!(task_a_ports, solo_ports, "{lines:?}");
    }

    /// `check` lists, after the Steps, the Environments an `enableIf` known
    /// to be `false` disables for each Service's Sessions (a Service selects
    /// Environments as a Step does, Template Schemas §4 item 8), in the
    /// Job's Service order: an attached Service with its Environment
    /// Template's path, then the Job Template's own.
    #[test]
    fn check_lists_the_environments_an_enable_if_disables_for_a_service() {
        let dir = TempDir::new().unwrap();
        let job = dir.path().join("job.yaml");
        std::fs::write(
            &job,
            "specificationVersion: jobtemplate-2023-09\n\
             extensions: [SERVICE, ENV_PARAMS, EXPR]\n\
             name: J\n\
             jobEnvironments:\n\
             - {name: Off, enableIf: false, variables: {V: x}}\n\
             services:\n\
             - name: Svc\n  \
               ports: [{name: main}]\n  \
               healthCheck: {type: STDOUT}\n  \
               script: {actions: {onRun: {command: x}}}\n\
             steps:\n\
             - name: S\n  \
               dependencies: [{service: Svc}]\n  \
               script: {actions: {onRun: {command: x}}}\n",
        )
        .unwrap();
        let env = dir.path().join("env.yaml");
        std::fs::write(
            &env,
            "specificationVersion: environment-2023-09\n\
             extensions: [SERVICE, ENV_PARAMS, EXPR]\n\
             environment: {name: Mine, enableIf: false, variables: {V: x}}\n\
             services:\n\
             - name: Ext\n  \
               ports: [{name: main}]\n  \
               healthCheck: {type: STDOUT}\n  \
               script: {actions: {onRun: {command: x}}}\n",
        )
        .unwrap();
        let (job, env) = (job.to_str().unwrap(), env.to_str().unwrap());
        let (code, stdout, stderr) = run_cli(&["check", job, "--environment", env]);
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            stdout,
            format!(
                "Step 'S': enableIf: false disables Environments 'Mine' ({env}), 'Off' \
                 (jobEnvironments) for its Sessions.\n\
                 Service 'Ext' ({env}): enableIf: false disables Environment 'Mine' ({env}) for \
                 its Sessions.\n\
                 Service 'Svc': enableIf: false disables Environments 'Mine' ({env}), 'Off' \
                 (jobEnvironments) for its Sessions.\n\
                 Template at '{job}' passes validation checks.\n"
            )
        );
    }

    /// The lines of `stdout` that end with one of `markers`, by their last
    /// tab-separated field, in order: which Environments were entered and
    /// which Tasks ran.
    fn marker_lines(stdout: &str, markers: &[&str]) -> Vec<String> {
        stdout
            .lines()
            .filter_map(|l| l.rsplit('\t').next())
            .filter(|f| markers.contains(f))
            .map(str::to_string)
            .collect()
    }

    const NO_TASK_MARKERS: &[&str] = &[
        "PLAIN_ENTER",
        "CLIENT_ENTER",
        "AFTER_ENTER",
        "A_STEP_ENV_ENTER",
        "B_STEP_ENV_ENTER",
        "TASK_A",
        "TASK_B",
    ];

    /// Lifecycle constraints 3 and 9: Step A, which requests Client, a Job
    /// Environment that lists S and reads its port, runs no Task, so S is
    /// not started and A enters only Plain, the Environment before Client;
    /// not Client, not After, which follows it, and not A's Step
    /// Environment.
    #[test]
    fn test_a_step_that_runs_no_task_enters_only_the_environments_before_a_listing_one() {
        let (code, stdout, stderr) = run_service_template(
            "service_step_with_no_tasks_enters_no_listing_environment.yaml",
            &["--step", "A", "--tasks", "[]"],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "\tNot starting Service 'S' for Step 'A': no Task of this Step will run\n"
            ),
            "{stdout}"
        );
        assert_eq!(
            marker_lines(&stdout, NO_TASK_MARKERS),
            ["PLAIN_ENTER"],
            "{stdout}"
        );
        assert!(!stdout.contains("Starting Service"), "{stdout}");
    }

    /// The same for Step B, which lists S itself: it enters Plain and
    /// After, which list no Service, but not its Step Environment, which
    /// reads S's port.
    #[test]
    fn test_a_step_that_runs_no_task_and_lists_a_service_enters_no_step_environment() {
        let (code, stdout, stderr) = run_service_template(
            "service_step_with_no_tasks_enters_no_listing_environment.yaml",
            &["--step", "B", "--tasks", "[]"],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            marker_lines(&stdout, NO_TASK_MARKERS),
            ["PLAIN_ENTER", "AFTER_ENTER"],
            "{stdout}"
        );
        assert!(!stdout.contains("Starting Service"), "{stdout}");
    }

    /// The same for a Job Environment that lists an attached Service through
    /// the requirement it was bound to: Before is entered, RClient is not.
    /// With Tasks, both are.
    #[test]
    fn test_a_step_that_runs_no_task_enters_no_environment_listing_a_bound_requirement() {
        let provider = templates_dir().join("service_required_provider.yaml");
        let provider = provider.to_str().unwrap();
        let markers = &["BEFORE_ENTER", "RCLIENT_ENTER", "TASK_USE"];
        let (code, stdout, stderr) = run_service_template(
            "service_required_consumer_with_no_tasks.yaml",
            &["--environment", provider, "--tasks", "[]"],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(marker_lines(&stdout, markers), ["BEFORE_ENTER"], "{stdout}");
        let (code, stdout, stderr) = run_service_template(
            "service_required_consumer_with_no_tasks.yaml",
            &["--environment", provider],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            marker_lines(&stdout, markers),
            ["BEFORE_ENTER", "RCLIENT_ENTER", "TASK_USE", "TASK_USE"],
            "{stdout}"
        );
    }

    /// With Tasks, the same Steps enter every Environment, so the two tests
    /// above pin only what having no Task changes.
    #[test]
    fn test_a_step_that_runs_tasks_enters_its_listing_environments() {
        for (step, expected) in [
            (
                "A",
                &[
                    "PLAIN_ENTER",
                    "CLIENT_ENTER",
                    "AFTER_ENTER",
                    "A_STEP_ENV_ENTER",
                    "TASK_A",
                    "TASK_A",
                ][..],
            ),
            (
                "B",
                &[
                    "PLAIN_ENTER",
                    "AFTER_ENTER",
                    "B_STEP_ENV_ENTER",
                    "TASK_B",
                    "TASK_B",
                ][..],
            ),
        ] {
            let (code, stdout, stderr) = run_service_template(
                "service_step_with_no_tasks_enters_no_listing_environment.yaml",
                &["--step", step],
            );
            assert_eq!(code, 0, "{step}: stdout:\n{stdout}\nstderr:\n{stderr}");
            assert_eq!(
                marker_lines(&stdout, NO_TASK_MARKERS),
                expected,
                "{step}: {stdout}"
            );
        }
    }

    /// Lifecycle constraint 6 with a Step that runs no Task: C, in S's
    /// scope, runs no Task under `--tasks '[]'`, so S's scope completes
    /// when A's Task returns, and none of S's own verdicts stops it while
    /// Client's onExit runs. C does not enter Client again.
    fn assert_service_stays_up_with_a_step_that_runs_no_task(mode: &str, run_timeout: &str) {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_stays_up_for_client_on_exit_with_a_step_that_runs_no_task.yaml",
            &[
                "-p",
                &format!("Dir={}", dir.path().display()),
                "-p",
                &format!("Mode={mode}"),
                "-p",
                &format!("RunTimeout={run_timeout}"),
                "--step",
                "C",
                "--run-dependencies",
                "--tasks",
                "[]",
            ],
        );
        assert_eq!(code, 0, "{mode}: stdout:\n{stdout}\nstderr:\n{stderr}");
        let alive = pos(&stdout, "\tSERVICE_ALIVE_AT_CLIENT_EXIT=yes\n");
        assert!(
            alive < pos(&stdout, "--------- Stopping Service: S\n"),
            "{mode}: {stdout}"
        );
        for verdict in [
            "UNHEALTHY",
            "Canceling Service 'S'",
            "timed out",
            "is FAILED",
        ] {
            assert!(!stdout.contains(verdict), "{mode}: {verdict}:\n{stdout}");
        }
        assert_eq!(
            stdout
                .matches("--------- Entering Environment: Client\n")
                .count(),
            1,
            "{mode}: {stdout}"
        );
        assert!(stdout.contains("\tTASK_B_DONE\n"), "{mode}: {stdout}");
        assert!(!stdout.contains("TASK_C_MUST_NOT_RUN"), "{mode}: {stdout}");
    }

    #[test]
    fn test_service_stays_up_for_a_client_on_exit_with_a_step_that_runs_no_task_heartbeat() {
        assert_service_stays_up_with_a_step_that_runs_no_task("heartbeat", "600");
    }

    #[test]
    fn test_service_stays_up_for_a_client_on_exit_with_a_step_that_runs_no_task_timeout() {
        assert_service_stays_up_with_a_step_that_runs_no_task("timeout", "3");
    }

    #[test]
    fn test_service_stays_up_for_a_client_on_exit_with_a_step_that_runs_no_task_fail() {
        assert_service_stays_up_with_a_step_that_runs_no_task("fail", "600");
    }

    /// A failed Service onExit fails the run: exit code 1, and an `error`
    /// status in the JSON result. It is not a failure of the Service, so
    /// no Service is named as FAILED.
    #[test]
    fn test_a_failed_service_on_exit_fails_the_run() {
        let (code, stdout, stderr) = run_service_template("service_on_exit_fails.yaml", &[]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stdout.contains("\tTASK_A_DONE\n"), "{stdout}");
        assert!(
            stderr.contains(
                "ERROR: Service 'S' teardown reported an error: Service 'S' onExit failed: \
                 exit code: 3\n"
            ),
            "{stderr}"
        );
        assert!(
            stdout.contains("\tSession ended with errors.\n"),
            "{stdout}"
        );
        assert!(
            !stdout.contains("All actions completed successfully"),
            "{stdout}"
        );
        assert!(!stdout.contains("Failed Service"), "{stdout}");

        let (code, stdout, stderr) =
            run_service_template("service_on_exit_fails.yaml", &["--output", "json"]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let start = stdout.find("\n{").map_or(0, |i| i + 1);
        let json: serde_json::Value =
            serde_json::from_str(&stdout[start..]).unwrap_or_else(|e| panic!("{e}: {stdout}"));
        assert_eq!(json["status"], "error", "{json}");
        assert!(json.get("failed_services").is_none(), "{json}");
    }

    /// A failed onExit of a Service Session that ends for a relaunch fails
    /// the run at the gate that awaited the relaunch, so Step A runs no
    /// Task.
    #[test]
    fn test_a_failed_service_on_exit_in_a_relaunch_fails_the_run_at_the_gate() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_on_exit_fails_in_a_relaunch.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains("\tRelaunching Service 'S' in a new Service Session (relaunch 1 of 1)"),
            "{stdout}"
        );
        assert!(
            stderr.contains("ERROR: Service 'S' teardown reported an error: Service 'S' onExit"),
            "{stderr}"
        );
        assert!(!stdout.contains("TASK_A_MUST_NOT_RUN"), "{stdout}");
        assert!(
            stdout.contains("\tSession ended with errors.\n"),
            "{stdout}"
        );
    }

    /// Spawn `openjd run`, interrupt it once after each of `markers` has
    /// appeared in its stdout, in order, and collect its output until it
    /// exits. Returns the exit code, the output and how long the run took
    /// to exit after the last interruption, or `None` where no console
    /// event can be delivered (Windows without a console).
    fn run_interrupting(
        template: &str,
        extra: &[&str],
        markers: &[&str],
    ) -> Option<(Option<i32>, String, Duration)> {
        let mut child = spawn_run_piped(&templates_dir().join(template), extra);
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut collected = String::new();
        for marker in markers {
            loop {
                match rx.recv_timeout(Duration::from_secs(60)) {
                    Ok(line) => {
                        let hit = line.contains(marker);
                        collected.push_str(&line);
                        collected.push('\n');
                        if hit {
                            break;
                        }
                    }
                    Err(_) => {
                        kill_tree(&mut child);
                        panic!("{marker} never appeared. output so far:\n{collected}");
                    }
                }
            }
            if !send_interrupt(&child) {
                kill_tree(&mut child);
                #[cfg(windows)]
                {
                    eprintln!("SKIPPED: no console available to deliver CTRL_BREAK_EVENT");
                    return None;
                }
                #[cfg(not(windows))]
                panic!("failed to deliver SIGINT to the CLI process");
            }
        }
        let interrupted = std::time::Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(line) => {
                    collected.push_str(&line);
                    collected.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    kill_tree(&mut child);
                    panic!("CLI did not exit within 60s of interruption. output:\n{collected}");
                }
            }
        }
        reader.join().unwrap();
        let status = child.wait().unwrap();
        Some((status.code(), collected, interrupted.elapsed()))
    }

    /// A second interruption cancels Service teardown: S's onExit, which
    /// sleeps 30 s, is canceled with its cancelation method, so the run
    /// ends at once and the onExit process is gone.
    #[test]
    fn test_a_second_interruption_cancels_service_teardown() {
        let dir = TempDir::new().unwrap();
        let Some((code, collected, elapsed)) = run_interrupting(
            "service_slow_on_exit.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
            &["READY_FOR_SIGNAL", "S_ON_EXIT_BEGINS"],
        ) else {
            return;
        };
        assert_eq!(code, Some(1), "{collected}");
        assert!(
            elapsed < Duration::from_secs(20),
            "{elapsed:?}: {collected}"
        );
        assert!(
            collected.contains(
                "\tSecond interruption signal received: canceling the Services' teardown\n"
            ),
            "{collected}"
        );
        assert!(!collected.contains("S_ON_EXIT_DONE"), "{collected}");
        assert!(!collected.contains("EXIT_NORMAL"), "{collected}");
        assert!(collected.contains("Service 'S' stopped"), "{collected}");
        #[cfg(unix)]
        {
            let pid = std::fs::read_to_string(dir.path().join("on_exit_pid")).unwrap();
            let alive = Command::new("kill")
                .args(["-0", pid.trim()])
                .status()
                .is_ok_and(|s| s.success());
            assert!(!alive, "the onExit process {pid} is still running");
        }
    }

    /// The timestamps, in seconds, of the `Relaunching Service 'S'` lines.
    fn relaunch_times(stdout: &str) -> Vec<f64> {
        stdout
            .lines()
            .filter(|l| l.contains("\tRelaunching Service 'S'"))
            .map(|l| {
                let stamp = l.split('\t').next().unwrap();
                let mut secs = 0.0;
                for part in stamp.split(':') {
                    secs = secs * 60.0 + part.parse::<f64>().unwrap();
                }
                secs
            })
            .collect()
    }

    /// The relaunch backoff: relaunch 1 follows at once, then the waits are
    /// 250 ms, 500 ms and 1 s, each logged before it.
    #[test]
    fn test_relaunches_back_off() {
        let (code, stdout, stderr) =
            run_service_template("service_relaunch_backoff.yaml", &["-p", "MaxRestarts=4"]);
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        for (n, wait) in [(2, "0.250"), (3, "0.500"), (4, "1.000")] {
            assert!(
                stdout.contains(&format!(
                    "\tWaiting {wait} s before relaunching Service 'S' (relaunch {n} of 4)\n"
                )),
                "{stdout}"
            );
        }
        assert!(
            !stdout.contains("relaunching Service 'S' (relaunch 1 of"),
            "{stdout}"
        );
        let times = relaunch_times(&stdout);
        assert_eq!(times.len(), 4, "{stdout}");
        for (i, least) in [(1, 0.25), (2, 0.5), (3, 1.0)] {
            assert!(
                times[i] - times[i - 1] >= least,
                "relaunch {} came {:.3} s after relaunch {i}:\n{stdout}",
                i + 1,
                times[i] - times[i - 1]
            );
        }
        assert!(
            stdout.contains(
                "Service 'S' (scope: Step A) is FAILED: onRun exited before becoming READY"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("TASK_A_MUST_NOT_RUN"), "{stdout}");
    }

    /// A stop ends the backoff at once: interrupted during the 4 s wait
    /// before relaunch 6, the run exits without waiting for it, and the
    /// relaunch does not begin. With `MaxRestarts=6` a run that misses the
    /// marker ends on its own about 4 s later (S is FAILED), so the test
    /// fails rather than waits.
    #[test]
    fn test_an_interruption_ends_the_relaunch_backoff() {
        let Some((code, collected, elapsed)) = run_interrupting(
            "service_relaunch_backoff.yaml",
            &["-p", "MaxRestarts=6"],
            &["Waiting 4.000 s before relaunching Service 'S' (relaunch 6 of 6)"],
        ) else {
            return;
        };
        assert_eq!(code, Some(1), "{collected}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}: {collected}");
        assert!(!collected.contains("(relaunch 6 of 6):"), "{collected}");
        assert!(!collected.contains("is FAILED"), "{collected}");
        assert!(
            collected.contains("Interruption signal received."),
            "{collected}"
        );
    }

    /// A stop during the backoff leaves the relaunch's attempt used: X is
    /// stopped during the 4 s wait before relaunch 6 of 6, because D, which
    /// it lists, began a new Service Session. X starts again in a new
    /// Service Session, and its first failure there finds every relaunch
    /// used, so X is FAILED after seven launches; a stop that gave the
    /// attempt back would allow an eighth.
    #[test]
    fn test_a_stop_during_the_relaunch_backoff_leaves_the_attempt_used() {
        let dir = TempDir::new().unwrap();
        let (code, stdout, stderr) = run_service_template(
            "service_stop_during_relaunch_backoff_keeps_the_attempt.yaml",
            &["-p", &format!("Dir={}", dir.path().display())],
        );
        assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
        let wait = pos(
            &stdout,
            "Waiting 4.000 s before relaunching Service 'X' (relaunch 6 of 6)",
        );
        let stop = pos(
            &stdout,
            "Service 'X' (scope: Step A) is stopping: Service 'D' began a new Service Session",
        );
        let launch_7 = pos(&stdout, "X_LAUNCH_7");
        assert!(wait < stop && stop < launch_7, "{stdout}");
        // The wait was cut short: relaunch 6 did not begin in the old Session.
        assert!(
            !stdout
                .contains("Relaunching Service 'X' onRun in its Service Session (relaunch 6 of 6)"),
            "{stdout}"
        );
        assert!(
            stdout[launch_7..].contains(
                "Service 'X' (scope: Step A) is FAILED: onRun exited before becoming READY (exit \
                 code: 1); 6 of 6 relaunch(es) used (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        assert!(!stdout.contains("X_LAUNCH_8"), "{stdout}");
        assert!(!stdout.contains("TASK_2_DONE"), "{stdout}");
    }
}

/// A Service's host-scope fields (RFC 0009) are resolved on the service
/// host, in its own path format, so `check` doesn't fold a literal path
/// there, or a path its TEMPLATE-scope `<Service>.let` computes, in POSIX.
mod service_host_scope_literal_paths {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn check_accepts_windows_paths_in_a_service() {
        let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
        write!(
            f,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: J
services:
  - name: Store
    let: ['root = path("C:\\a\\b")']
    ports: [{{name: main}}]
    variables:
      PART: '{{{{ root.parts[2] }}}}'
    script:
      let: ['frame = int(path("C:\\a\\5").name)']
      actions:
        onRun:
          command: serve
          args: ['{{{{ frame }}}}', '{{{{ path("C:\\a\\b").parts[2] }}}}']
steps:
  - name: S
    dependencies: [{{service: Store}}]
    script:
      actions:
        onRun: {{command: echo}}
"#
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["check", f.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("passes validation checks"),
            "stdout: {stdout}"
        );
    }
}

// ============================================================
// Group: the orphan guard of these tests (T6)
// ============================================================

#[cfg(target_os = "linux")]
mod orphan_guard {
    use super::orphans::{kill_marked, marked, spawn_reaper, TOKEN_VAR};
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::time::Duration;

    /// The `OPENJD_CLI_TEST_TOKEN` of process `pid`.
    ///
    /// `spawn` can return before the child has exec'd `openjd`, and a read of
    /// `/proc/<pid>/environ` then can come back without the token (on Linux,
    /// empty). So the read is retried until the token appears, at most
    /// `TRIES` times `PAUSE` apart.
    fn token_of(pid: u32) -> String {
        const TRIES: u32 = 250;
        const PAUSE: Duration = Duration::from_millis(20);
        for _ in 0..TRIES {
            let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
            let token = environ.split(|b| *b == 0).find_map(|e| {
                std::str::from_utf8(e)
                    .ok()?
                    .strip_prefix(&format!("{TOKEN_VAR}="))
                    .map(str::to_string)
            });
            if let Some(token) = token {
                return token;
            }
            std::thread::sleep(PAUSE);
        }
        panic!("openjd carries its token: {TOKEN_VAR} not in /proc/{pid}/environ after {TRIES} reads {PAUSE:?} apart");
    }

    /// `kill_tree` on a run whose Service is READY and whose Task runs ends
    /// the `openjd`, the Service's `onRun` (in a session of its own, so
    /// SIGKILL of `openjd` alone leaves it running) and the Task.
    #[test]
    fn test_kill_tree_ends_the_services_of_a_killed_run() {
        let mut child = spawn_run_piped(&templates_dir().join("service_orphan_guard.yaml"), &[]);
        let token = token_of(child.id());
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut ready = false;
        while let Ok(line) = rx.recv_timeout(Duration::from_secs(60)) {
            if line.contains("READY_FOR_KILL") {
                ready = true;
                break;
            }
        }
        let before = marked(TOKEN_VAR, &token);
        kill_tree(&mut child);
        let after = marked(TOKEN_VAR, &token);
        // Whatever happened, leave nothing behind.
        kill_marked(TOKEN_VAR, &token);
        assert!(ready, "the Task never ran");
        // openjd, the Service's onRun and the Task's onRun at least.
        assert!(before.len() >= 3, "marked before the kill: {before:?}");
        assert!(after.is_empty(), "left running: {after:?} of {before:?}");
    }

    /// The reaper ends every process carrying its prefix once its stdin
    /// closes, which is what happens when this test process exits however
    /// it ends, and it leaves a process carrying another prefix alone.
    #[test]
    fn test_the_reaper_ends_the_marked_processes_when_its_stdin_closes() {
        let prefix = format!("{}-reaper-test", super::orphans::run_token());
        let start = |value: &str| {
            use std::os::unix::process::CommandExt;
            Command::new("sleep")
                .arg("120")
                .env(TOKEN_VAR, value)
                .process_group(0)
                .spawn()
                .unwrap()
        };
        let mut mine = start(&format!("{prefix}.1"));
        let mut other = start(&format!("{prefix}x.1"));
        let mut reaper = spawn_reaper(TOKEN_VAR, &prefix).unwrap();
        // While its stdin is open the reaper waits.
        std::thread::sleep(Duration::from_millis(300));
        let waiting = reaper.try_wait().unwrap().is_none();
        drop(reaper.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut reaped = None;
        while std::time::Instant::now() < deadline {
            if let Some(status) = reaper.try_wait().unwrap() {
                reaped = Some(status);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let mine_ended = mine.try_wait().unwrap();
        let other_running = other.try_wait().unwrap().is_none();
        let _ = mine.kill();
        let _ = mine.wait();
        let _ = other.kill();
        let _ = other.wait();
        let _ = reaper.kill();
        let _ = reaper.wait();
        assert!(waiting, "the reaper did not wait for its stdin to close");
        assert!(reaped.is_some(), "the reaper did not finish");
        assert!(mine_ended.is_some(), "the marked process was left running");
        assert!(
            other_running,
            "the reaper killed a process of another prefix"
        );
    }
}

/// RFC 0014 (`ENV_DAEMON`): `openjd run` runs the daemon of each Environment
/// a Session enters, in Task Sessions and Service Sessions alike, and a daemon
/// that fails with no restarts left fails the run.
mod env_daemon {
    use super::*;

    /// A Job Environment's daemon runs beside the Tasks: launched after its
    /// onEnter, every line of it tagged with its Environment and action.
    #[test]
    fn a_daemon_environment_runs_its_daemon_beside_the_tasks() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("daemon.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
jobEnvironments:
- name: Daemon
  healthCheck: { type: STDOUT }
  script:
    actions:
      onEnter: { command: python, args: ["-c", "print('DaemonEnter Ran')"] }
      onDaemonRun: { command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); print('Daemon Served', flush=True); time.sleep(600)"] }
steps:
- name: S
  script: { actions: { onRun: { command: python, args: ["-c", "print('TaskBody Ran')"] } } }
"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("DaemonEnter Ran")
                && stdout.contains("TaskBody Ran")
                && stdout.contains("[Daemon onDaemonRun] Daemon Served"),
            "{stdout}"
        );
    }

    /// The log names an entry and a Task only once the daemons before them
    /// are READY (Template Schemas §4.6 item 2): the daemon's ready line,
    /// printed 1 s after its launch, comes before the banners of the next
    /// Environment and of the Task, and after the banner of its own
    /// Environment.
    #[test]
    fn the_banners_follow_the_daemon_gate() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("daemon.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
jobEnvironments:
- name: Slow
  healthCheck: { type: STDOUT }
  script:
    actions:
      onEnter: { command: python, args: ["-c", "print('SlowEnter Ran')"] }
      onDaemonRun: { command: python, args: ["-c", "import time; time.sleep(1); print('DAEMON_IS_READY', flush=True); print('openjd_service_ready: up', flush=True); time.sleep(600)"] }
- name: Next
  script:
    actions:
      onEnter: { command: python, args: ["-c", "print('NextEnter Ran')"] }
steps:
- name: S
  script: { actions: { onRun: { command: python, args: ["-c", "print('TaskBody Ran')"] } } }
"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let at = |needle: &str| {
            stdout
                .find(needle)
                .unwrap_or_else(|| panic!("{needle:?} not in {stdout}"))
        };
        let ready = at("DAEMON_IS_READY");
        // A Task with no parameters prints no parameter header.
        assert!(!stdout.contains("Parameter values:"), "{stdout}");
        assert!(at("Entering Environment: Slow") < ready, "{stdout}");
        assert!(ready < at("Entering Environment: Next"), "{stdout}");
        assert!(ready < at("Running Task"), "{stdout}");
    }

    /// An error of the daemon gate's wait is reported as the call's own: a
    /// re-entry (§4.6 item 4) whose onEnter fails names that failure, for a
    /// Task (with no "Running Task" banner) and for the next entry (with no
    /// "Entering Environment" banner for it, and the onEnter's exit code).
    #[test]
    fn a_failed_re_entry_in_the_gate_is_the_calls_error() {
        let env = r#"  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 2 }
  script:
    actions:
      onEnter: { command: python, args: ["-c", "import os, sys\nif os.path.exists('entered'): sys.exit(7)\nopen('entered', 'w').close()"] }
      onDaemonRun: { command: python, args: ["-c", "raise SystemExit(1)"] }
"#;
        for (jobenv, expect, banner) in [
            (
                false,
                "ERROR: Step 'S': Environment 'Cache' onEnter failed: exit code: 7",
                "Running Task",
            ),
            (
                true,
                "ERROR: Environment setup failed: Environment 'Cache' onEnter failed: exit code: 7",
                "Entering Environment: Next",
            ),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let template = dir.path().join("daemon.yaml");
            let text = if jobenv {
                format!("specificationVersion: jobtemplate-2023-09\nextensions: [ENV_DAEMON, EXPR]\nname: J\njobEnvironments:\n- name: Cache\n{env}steps:\n- name: S\n  stepEnvironments:\n  - name: Next\n    script: {{ actions: {{ onEnter: {{ command: python, args: [\"-c\", \"print(1)\"] }} }} }}\n  script: {{ actions: {{ onRun: {{ command: python, args: [\"-c\", \"print('TaskBody Ran')\"] }} }} }}\n")
            } else {
                format!("specificationVersion: jobtemplate-2023-09\nextensions: [ENV_DAEMON, EXPR]\nname: J\nsteps:\n- name: S\n  stepEnvironments:\n  - name: Cache\n{}  script: {{ actions: {{ onRun: {{ command: python, args: [\"-c\", \"print('TaskBody Ran')\"] }} }} }}\n", env.lines().map(|l| format!("  {l}\n")).collect::<String>())
            };
            std::fs::write(&template, text).unwrap();
            let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
            assert_ne!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
            let all = format!("{stdout}{stderr}");
            assert!(all.contains(expect), "{all}");
            assert!(!stdout.contains(banner), "{stdout}");
            assert!(!stdout.contains("TaskBody Ran"), "{stdout}");
            if jobenv {
                // The failed action is the re-entry's onEnter: the entry
                // prints its exit code, as for any failed onEnter.
                assert!(stdout.contains("Process exited with code: 7"), "{all}");
            }
        }
    }

    /// A re-entry (§4.6 item 4) whose onExit fails takes the Environment off
    /// the Session's stack, so the run's teardown does not exit it again:
    /// the onExit failure is reported once, as the error of the gate's wait
    /// (for a Task, and for the next entry), with no teardown error for an
    /// Environment the Session no longer lists, and the run fails.
    #[test]
    fn a_failed_re_entry_on_exit_is_not_exited_again() {
        let env = r#"- name: Flaky
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 2 }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "raise SystemExit(1)"] }
      onExit: { command: python, args: ["-c", "print('FlakyExit Ran'); raise SystemExit(5)"] }
"#;
        let step = r#"  script: { actions: { onRun: { command: python, args: ["-c", "print('TaskBody Ran')"] } } }
"#;
        for (next, expect) in [
            (
                "",
                "ERROR: Step 'S': Environment 'Flaky' onExit failed: exit code: 5",
            ),
            (
                "  stepEnvironments:\n  - name: Next\n    script: { actions: { onEnter: { command: python, args: [\"-c\", \"print('NextEnter Ran')\"] } } }\n",
                "ERROR: Environment setup failed: Environment 'Flaky' onExit failed: exit code: 5",
            ),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let template = dir.path().join("daemon.yaml");
            std::fs::write(
                &template,
                format!(
                    "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_DAEMON, EXPR]\nname: J\njobEnvironments:\n{env}steps:\n- name: S\n{next}{step}"
                ),
            )
            .unwrap();
            let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
            assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
            assert_eq!(stderr.matches(expect).count(), 1, "{stderr}");
            assert!(!stderr.contains("Environment teardown failed"), "{stderr}");
            assert!(!stderr.contains("Unknown environment identifier"), "{stderr}");
            assert_eq!(stdout.matches("FlakyExit Ran").count(), 1, "{stdout}");
            assert!(!stdout.contains("Exiting Environment: Flaky"), "{stdout}");
            assert!(
                !stdout.contains("TaskBody Ran") && !stdout.contains("NextEnter Ran"),
                "{stdout}"
            );
        }
    }

    /// A daemon that fails with no restarts left fails the run: no Task of
    /// its Step runs, and the Environment's onExit and the earlier
    /// Environment's run. A run that selects only an earlier Step does not
    /// enter the daemon's Environment.
    #[test]
    fn a_failed_daemon_fails_the_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("daemon.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
jobEnvironments:
- name: First
  script:
    actions:
      onEnter: { command: python, args: ["-c", "print('FirstEnter Ran')"] }
      onExit: { command: python, args: ["-c", "print('FirstExit Ran')"] }
steps:
- name: S1
  script: { actions: { onRun: { command: python, args: ["-c", "print('S1Task Ran')"] } } }
- name: S2
  stepEnvironments:
  - name: Daemon
    healthCheck: { type: STDOUT }
    script:
      actions:
        onDaemonRun: { command: python, args: ["-c", "raise SystemExit(4)"] }
        onExit: { command: python, args: ["-c", "print('DaemonExit Ran')"] }
  script: { actions: { onRun: { command: python, args: ["-c", "print('S2Task Ran')"] } } }
"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        assert_ne!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let combined = format!("{stdout}\n{stderr}");
        assert!(
            combined.contains(
                "The daemon of Environment 'Daemon' is FAILED: onDaemonRun exited before it was \
                 READY (exit code: 4); 0 of 0 restart(s) used (restartPolicy.maxRestarts)"
            ),
            "{combined}"
        );
        assert!(
            combined.contains("S1Task Ran")
                && combined.contains("DaemonExit Ran")
                && combined.contains("FirstExit Ran")
                && !combined.contains("S2Task Ran"),
            "{combined}"
        );

        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap(), "--step", "S1"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("S1Task Ran") && !stdout.contains("DaemonExit Ran"),
            "{stdout}"
        );
    }

    /// A daemon that fails with no restarts left while a Task runs fails
    /// the run at its exit, though a child that left its process group
    /// still holds its output: the Task is canceled, not left to finish.
    #[test]
    fn a_daemon_that_fails_while_a_child_holds_its_output_fails_the_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("daemon.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
jobEnvironments:
- name: Fragile
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import subprocess,time\nprint('openjd_service_ready: up', flush=True)\nsubprocess.Popen(['sleep', '3'], start_new_session=True)\ntime.sleep(0.2)\nprint('DAEMON_EXITING', flush=True)\nraise SystemExit(3)"] }
steps:
- name: S
  script: { actions: { onRun: { command: python, args: ["-c", "import time; time.sleep(0.8); print('TASK_FINISHED')"] } } }
"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        let combined = format!("{stdout}\n{stderr}");
        assert_ne!(code, 0, "{combined}");
        assert!(
            combined.contains("DAEMON_EXITING")
                && combined.contains("Session ended with errors.")
                && combined.contains(
                    "ERROR: Step 'S': The daemon of Environment 'Fragile' is FAILED: \
                     onDaemonRun exited (exit code: 3); 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                )
                && !combined.contains("TASK_FINISHED"),
            "{combined}"
        );
    }

    /// Template Schemas §4.6 item 4: a daemon with ports whose first
    /// instance exits at once before READY is re-entered, its 30 s `timeout`
    /// still pending: onEnter runs twice. One whose first instance runs past
    /// a 1 s `timeout` before READY is relaunched in place, for the timeout:
    /// onEnter runs once. A timeout that comes due during the read at the
    /// exit, which only gives the reason, is pinned by the daemon owner's
    /// unit tests (`daemon::tests::owner::a_timeout_at_the_exit_applies_by_when_it_came_due`):
    /// a CLI run cannot place a timeout inside that read reliably, since on
    /// POSIX it takes well under a second.
    #[test]
    fn a_daemon_timeout_is_a_relaunch_in_place_and_a_pending_one_leaves_an_exit_alone() {
        for (timeout, first, enters) in
            [("30", "raise SystemExit(3)", 2), ("1", "time.sleep(5)", 1)]
        {
            let dir = tempfile::TempDir::new().unwrap();
            let template = dir.path().join("daemon.yaml");
            std::fs::write(
                &template,
                format!(
                    r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
steps:
- name: S
  stepEnvironments:
  - name: Server
    ports:
    - name: main
    healthCheck: {{ type: STDOUT, readinessTimeoutSeconds: 60 }}
    restartPolicy: {{ maxRestarts: 1 }}
    script:
      actions:
        onEnter: {{ command: python, args: ["-c", "open('enters.txt', 'a').write('x\\n')"] }}
        onDaemonRun:
          command: python
          args: ["-c", "import os,time\nopen('launches.txt', 'a').write('x\\n')\nif len(open('launches.txt').read().split()) == 1:\n    {first}\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)"]
          timeout: {timeout}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('ENTERS', len(open('enters.txt').read().split()), 'LAUNCHES', len(open('launches.txt').read().split()))"] }} }} }}
"#
                ),
            )
            .unwrap();
            let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
            let combined = format!("{stdout}\n{stderr}");
            assert_eq!(code, 0, "{combined}");
            assert!(
                combined.contains(&format!("ENTERS {enters} LAUNCHES 2")),
                "{combined}"
            );
        }
    }

    /// The FAILED daemon is named even when the Task it canceled printed an
    /// `openjd_fail` of its own; and a Task's message that only looks like
    /// a daemon failure, with no daemon, is not reported as one.
    #[test]
    fn the_failed_daemon_is_named_from_the_session_not_the_task() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("daemon.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
jobEnvironments:
- name: Fragile
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import time\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(0.4)\nraise SystemExit(3)"] }
steps:
- name: S
  script: { actions: { onRun: { command: python, args: ["-c", "import time; print('openjd_fail: my own reason', flush=True); time.sleep(2)"] } } }
"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", template.to_str().unwrap()]);
        let combined = format!("{stdout}\n{stderr}");
        assert_ne!(code, 0, "{combined}");
        assert!(
            combined.contains(
                "ERROR: Step 'S': The daemon of Environment 'Fragile' is FAILED: \
                 onDaemonRun exited (exit code: 3); 0 of 0 restart(s) used \
                 (restartPolicy.maxRestarts)"
            ),
            "{combined}"
        );

        let spoof = dir.path().join("spoof.yaml");
        std::fs::write(
            &spoof,
            r#"specificationVersion: jobtemplate-2023-09
name: J
steps:
- name: S
  script: { actions: { onRun: { command: python, args: ["-c", "print(\"openjd_fail: The daemon of Environment 'Ghost' is FAILED: spoofed\"); raise SystemExit(1)"] } } }
"#,
        )
        .unwrap();
        let (code, stdout, stderr) = run_cli(&["run", spoof.to_str().unwrap()]);
        assert_ne!(code, 0);
        assert!(
            !stderr.contains("ERROR: Step 'S': The daemon of Environment"),
            "{stdout}\n{stderr}"
        );
    }

    /// Write `files` (name, content) into a new directory and run `openjd
    /// run` with `args`, where `{dir}` stands for the directory.
    fn run_in_dir(files: &[(&str, &str)], args: &[&str]) -> (i32, String) {
        let dir = tempfile::TempDir::new().unwrap();
        for (name, content) in files {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let d = dir.path().to_str().unwrap().to_string();
        let args: Vec<String> = args.iter().map(|a| a.replace("{dir}", &d)).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, stdout, stderr) = run_cli(&args);
        (code, format!("{stdout}\n{stderr}"))
    }

    /// `--verbose` prints the health probe results of a daemon in a Service
    /// Session, with the Service Session's tag and the daemon's, as it does a
    /// Service's (`is_probe_result` in `main.rs`), and does not print the
    /// daemon runtime's own UNHEALTHY and FAILED records, which the CLI's
    /// failure lines already carry. Without `--verbose` no probe result is
    /// printed. The same holds when a wrapping Environment's hook runs the
    /// daemon, whose records carry the `onWrapDaemonRun` action tag.
    #[test]
    fn verbose_prints_a_service_session_daemons_probe_results_once() {
        const PASS: &str = r#"{ command: python, args: ["-c", "import subprocess,sys; sys.exit(subprocess.call([{{ repr_py(WrappedAction.Command) }}] + {{ repr_py(WrappedAction.Args) }}))"] }"#;
        let wrapper = [
            "onWrapEnvEnter",
            "onWrapEnvExit",
            "onWrapTaskRun",
            "onWrapDaemonRun",
            "onWrapDaemonHealthCheck",
            "onWrapServiceEnter",
            "onWrapServiceExit",
            "onWrapServiceRun",
            "onWrapServiceHealthCheck",
        ]
        .iter()
        .map(|hook| format!("      {hook}: {PASS}\n"))
        .collect::<String>();
        for (wrapped, hook, check) in [
            (false, "onDaemonRun", "onDaemonHealthCheck"),
            (true, "onWrapDaemonRun", "onWrapDaemonHealthCheck"),
        ] {
            let (exts, wrapper_env, wrapper_dep) = if wrapped {
                (
                    ", WRAP_ACTIONS",
                    format!(
                        "- name: Wrapper\n  activation: ON_REQUEST\n  script:\n    actions:\n{wrapper}"
                    ),
                    "{ environment: Wrapper }, ",
                )
            } else {
                ("", String::new(), "")
            };
            let job = format!(
                r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR{exts}]
name: J
jobEnvironments:
{wrapper_env}- name: Helper
  activation: ON_REQUEST
  healthCheck: {{ type: COMMAND, readinessIntervalSeconds: 1, healthIntervalSeconds: 1, failureThreshold: 2 }}
  script:
    actions:
      onDaemonRun: {{ command: python, args: ["-c", "import os,sys,time\nup = os.path.join(sys.argv[1], 'up')\nopen(up, 'w').close()\ntime.sleep(2.5)\nos.remove(up)\ntime.sleep(600)", "{{{{ Session.WorkingDirectory }}}}"] }}
      onDaemonHealthCheck: {{ command: python, args: ["-c", "import os,sys; sys.exit(0 if os.path.exists(os.path.join(sys.argv[1], 'up')) else 1)", "{{{{ Session.WorkingDirectory }}}}"] }}
services:
- name: Store
  dependencies: [{wrapper_dep}{{ environment: Helper }}]
  healthCheck: {{ type: STDOUT }}
  ports: [{{ name: main }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)"], cancelation: {{ mode: TERMINATE }} }} }} }}
steps:
- name: Use
  dependencies: [{{ service: Store }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; time.sleep(30); print('Task Ran')"] }} }} }}
"#
            );
            let (code, out) = run_in_dir(
                &[("job.yaml", &job)],
                &["run", "{dir}/job.yaml", "--verbose"],
            );
            assert_ne!(code, 0, "{out}");
            let tagged = format!("[Service Store] [Helper {hook}] Environment 'Helper' daemon ");
            assert!(
                out.contains(&format!("{tagged}health probe ok"))
                    && out.contains(&format!(
                        "{tagged}health probe failed (1 of 2): {check} exit code: 1"
                    )),
                "{out}"
            );
            // The verdicts are the CLI's own lines, not the runtime's records.
            assert!(
                out.contains(
                    "Service 'Store' (scope: Step Use) is FAILED: the daemon of Environment 'Helper' \
                     is FAILED: it became UNHEALTHY: 2 consecutive health probes failed"
                ),
                "{out}"
            );
            for record in [
                format!("{tagged}is UNHEALTHY"),
                format!("{tagged}is FAILED"),
                "] Canceling the running action".to_string(),
            ] {
                assert!(!out.contains(&record), "{record:?} printed:\n{out}");
            }

            let (code, out) = run_in_dir(&[("job.yaml", &job)], &["run", "{dir}/job.yaml"]);
            assert_ne!(code, 0, "{out}");
            assert!(
                !out.contains("health probe ok") && !out.contains("health probe failed ("),
                "{out}"
            );
        }
    }

    /// A daemon Environment that only a Service's Sessions enter runs in the
    /// Service Session, and the Service's onRun waits for it to be READY
    /// (Template Schemas §4.6 item 11).
    #[test]
    fn a_service_session_runs_the_daemon_of_an_environment_it_enters() {
        let (code, out) = run_in_dir(
            &[(
                "job.yaml",
                r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Daemon
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import os,sys,time; time.sleep(1); open(os.path.join(sys.argv[1], 'daemon-ready'), 'w').close(); print('openjd_service_ready: up', flush=True); time.sleep(600)", "{{ Session.WorkingDirectory }}"] }
services:
- name: Store
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time; print('Store Sees Daemon', os.path.exists(os.path.join(sys.argv[1], 'daemon-ready')), flush=True); print('openjd_service_ready: up', flush=True); time.sleep(600)", "{{ Session.WorkingDirectory }}"] } } }
steps:
- name: Step1
  dependencies: [{ service: Store }, { environment: Daemon, enableIf: false }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('Step1 Ran')"] } } }
"#,
            )],
            &["run", "{dir}/job.yaml"],
        );
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains("Store Sees Daemon True") && out.contains("Step1 Ran"),
            "{out}"
        );
    }

    /// A daemon that becomes FAILED in a Service Session while a Task runs
    /// is an instance failure of the Service (Template Schemas §4.6 item 11):
    /// `onRun` is canceled and the Service is relaunched in a new Service
    /// Session, which the next Task reaches.
    #[test]
    fn a_daemon_failure_in_a_service_session_relaunches_the_service() {
        let (code, out) = run_in_dir(
            &[(
                "job.yaml",
                r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Shared, type: PATH, default: "." }
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  variables: { SHARED_DIR: "{{ Param.Shared }}" }
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'helpers.txt'), 'a').write('x\\n')\nprint('openjd_service_ready: up', flush=True)\nwhile not os.path.exists(os.path.join(d, 'helper-exit')):\n    time.sleep(0.1)\nos.remove(os.path.join(d, 'helper-exit'))\nraise SystemExit(1)"] }
services:
- name: Store
  dependencies: [{ environment: Helper }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nprint('Store Session', len(open(os.path.join(d, 'helpers.txt')).read().split()), flush=True)\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)"], cancelation: { mode: TERMINATE } } } }
steps:
- name: Use
  dependencies: [{ service: Store }]
  parameterSpace:
    taskParameterDefinitions: [{ name: N, type: INT, range: "1-2" }]
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nd = sys.argv[2]\nif sys.argv[1] == '1':\n    open(os.path.join(d, 'helper-exit'), 'w').close()\n    while len(open(os.path.join(d, 'helpers.txt')).read().split()) < 2:\n        time.sleep(0.1)\nprint('Task', sys.argv[1], 'Ran')", "{{ Task.Param.N }}", "{{ Param.Shared }}"] } } }
"#,
            )],
            &["run", "{dir}/job.yaml"],
        );
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(
                "Relaunching Service 'Store' in a new Service Session (relaunch 1 of 1): the \
                 daemon of Environment 'Helper' is FAILED: onDaemonRun exited (exit code: 1)"
            ) && out.contains("Store Session 2")
                && out.contains("Task 2 Ran"),
            "{out}"
        );
    }

    /// A daemon that becomes FAILED after the Service's current instance
    /// failed, while the relaunch in the same Service Session waits for it,
    /// is no further failure of the Service and uses no restart; the
    /// relaunch begins a new Service Session (Template Schemas §4.6 item 11).
    /// With `maxRestarts: 1`, counting it would fail the Service.
    #[test]
    fn a_daemon_failure_after_the_instance_failed_uses_no_restart() {
        let (code, out) = run_in_dir(
            &[(
                "job.yaml",
                r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Shared, type: PATH, default: "." }
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  variables: { SHARED_DIR: "{{ Param.Shared }}" }
  healthCheck: { type: STDOUT, readinessTimeoutSeconds: 2 }
  restartPolicy: { maxRestarts: 1 }
  script:
    actions:
      onEnter: { command: python, args: ["-c", "import os; open(os.path.join(os.environ['SHARED_DIR'], 'sessions.txt'), 'a').write('x\\n')"] }
      onDaemonRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'helpers.txt'), 'a').write('x\\n')\nn = len(open(os.path.join(d, 'helpers.txt')).read().split())\nif n == 2:\n    time.sleep(600)\nprint('openjd_service_ready: up', flush=True)\nif n == 1:\n    while not os.path.exists(os.path.join(d, 'helper-exit')):\n        time.sleep(0.1)\n    open(os.path.join(d, 'helper-gone'), 'w').close()\n    raise SystemExit(1)\ntime.sleep(600)"] }
services:
- name: Store
  dependencies: [{ environment: Helper }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nsession = len(open(os.path.join(d, 'sessions.txt')).read().split())\nprint('Store Session', session, flush=True)\nprint('openjd_service_ready: up', flush=True)\nif session == 1:\n    while not os.path.exists(os.path.join(d, 'store-fail')):\n        time.sleep(0.1)\n    open(os.path.join(d, 'helper-exit'), 'w').close()\n    while not os.path.exists(os.path.join(d, 'helper-gone')):\n        time.sleep(0.1)\n    time.sleep(0.5)\n    raise SystemExit(1)\ntime.sleep(600)"], cancelation: { mode: TERMINATE } } } }
steps:
- name: Use
  dependencies: [{ service: Store }]
  parameterSpace:
    taskParameterDefinitions: [{ name: N, type: INT, range: "1-2" }]
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nd = sys.argv[2]\nif sys.argv[1] == '1':\n    open(os.path.join(d, 'store-fail'), 'w').close()\n    while len(open(os.path.join(d, 'sessions.txt')).read().split()) < 2:\n        time.sleep(0.1)\nprint('Task', sys.argv[1], 'Ran')", "{{ Task.Param.N }}", "{{ Param.Shared }}"] } } }
"#,
            )],
            &["run", "{dir}/job.yaml"],
        );
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains("after the instance had failed; no further failure of the Service")
                && out.contains(
                    "Relaunching Service 'Store' in a new Service Session (1 of 1 relaunch(es) \
                     used): the daemon of Environment 'Helper' is FAILED"
                )
                && out.contains("Store Session 2")
                && out.contains("Task 2 Ran"),
            "{out}"
        );
    }

    /// A daemon failure in a Service Session that the readiness gate finds
    /// between Tasks, while the Session enters a Step Environment, relaunches
    /// the Service in a new Service Session as one found while a Task runs.
    #[test]
    fn a_daemon_failure_the_gate_finds_relaunches_the_service() {
        let (code, out) = run_in_dir(
            &[(
                "job.yaml",
                r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Shared, type: PATH, default: "." }
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  variables: { SHARED_DIR: "{{ Param.Shared }}" }
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'helpers.txt'), 'a').write('x\\n')\nprint('openjd_service_ready: up', flush=True)\nwhile not os.path.exists(os.path.join(d, 'helper-exit')):\n    time.sleep(0.1)\nos.remove(os.path.join(d, 'helper-exit'))\ntime.sleep(1)\nraise SystemExit(1)"] }
services:
- name: Store
  dependencies: [{ environment: Helper }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"], cancelation: { mode: TERMINATE } } } }
steps:
- name: First
  dependencies: [{ service: Store }]
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys; open(os.path.join(sys.argv[1], 'helper-exit'), 'w').close(); print('First Ran')", "{{ Param.Shared }}"] } } }
- name: Second
  dependencies: [{ dependsOn: First }, { service: Store }]
  stepEnvironments:
  - name: Slow
    script: { actions: { onEnter: { command: python, args: ["-c", "import time; time.sleep(3)"] } } }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys; print('Second Sees Helpers', len(open(os.path.join(sys.argv[1], 'helpers.txt')).read().split()))", "{{ Param.Shared }}"] } } }
"#,
            )],
            &["run", "{dir}/job.yaml"],
        );
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(
                "Relaunching Service 'Store' in a new Service Session (relaunch 1 of 1): the \
                 daemon of Environment 'Helper' is FAILED"
            ) && out.contains("Second Sees Helpers 2"),
            "{out}"
        );
    }

    /// The ports each line of `trace` (under `dir`) gives after `prefix`,
    /// in order: one per launch that wrote it.
    fn traced_ports(dir: &std::path::Path, prefix: &str) -> Vec<String> {
        std::fs::read_to_string(dir.join("trace"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix(prefix).map(str::to_string))
            .collect()
    }

    /// How Jobs Are Run "Service failure and restart" step 8 when a daemon
    /// failure moves a Service to a new Service Session: `Store`'s Service
    /// Session enters `Helper`, whose daemon fails during Task 1, so `Store`
    /// is relaunched in a new Service Session with a new port (Template
    /// Schemas §4.6 item 11). `Cache`, a `WITH_CONSUMERS` Service that lists
    /// `Store`, still holds `Store`'s first Session, so it is stopped before
    /// Task 2 and starts again against `Store`'s new port.
    #[test]
    fn a_lister_of_a_service_whose_daemon_failed_is_stopped_and_sees_its_new_session() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("job.yaml"),
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Shared, type: PATH }
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  variables: { SHARED_DIR: "{{ Param.Shared }}" }
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'helpers.txt'), 'a').write('x\\n')\nprint('openjd_service_ready: up', flush=True)\nfor _ in range(1200):\n    if os.path.exists(os.path.join(d, 'helper-exit')):\n        break\n    time.sleep(0.1)\nos.remove(os.path.join(d, 'helper-exit'))\nraise SystemExit(1)"] }
services:
- name: Store
  dependencies: [{ environment: Helper }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'trace'), 'a').write('Store port ' + '{{ Service.Store.main.port }}' + '\\n')\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)"], cancelation: { mode: TERMINATE } } } }
- name: Cache
  placement: WITH_CONSUMERS
  dependencies: [{ service: Store }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nopen(os.path.join(sys.argv[1], 'trace'), 'a').write('Cache sees Store port ' + sys.argv[2] + '\\n')\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)", "{{ Param.Shared }}", "{{ Service.Store.main.port }}"], cancelation: { mode: TERMINATE } } } }
steps:
- name: Use
  dependencies: [{ service: Cache }]
  parameterSpace:
    taskParameterDefinitions: [{ name: N, type: INT, range: "1-2" }]
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nd = sys.argv[2]\nif sys.argv[1] == '1':\n    open(os.path.join(d, 'helper-exit'), 'w').close()\n    for _ in range(1200):\n        if len(open(os.path.join(d, 'helpers.txt')).read().split()) >= 2:\n            break\n        time.sleep(0.1)\nprint('Task', sys.argv[1], 'Ran')", "{{ Task.Param.N }}", "{{ Param.Shared }}"] } } }
"#,
        )
        .unwrap();
        let d = dir.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            &format!("{d}/job.yaml"),
            "-p",
            &format!("Shared={d}"),
        ]);
        let out = format!("{stdout}\n{stderr}");
        assert_eq!(code, 0, "{out}");
        let store = traced_ports(dir.path(), "Store port ");
        let cache = traced_ports(dir.path(), "Cache sees Store port ");
        assert_eq!(store.len(), 2, "{store:?}\n{out}");
        assert_ne!(store[0], store[1], "{out}");
        assert_eq!(cache, store, "{out}");
        let stopping = out
            .find(
                "Service 'Cache' (scope: Step Use) is stopping: Service 'Store' began a new \
                 Service Session",
            )
            .unwrap_or_else(|| panic!("Cache was not stopped:\n{out}"));
        let task2 = out
            .find("Task 2 Ran")
            .unwrap_or_else(|| panic!("no Task 2:\n{out}"));
        assert!(stopping < task2, "{out}");
        assert!(
            out.contains(
                "Relaunching Service 'Store' in a new Service Session (relaunch 1 of 1): the \
                 daemon of Environment 'Helper' is FAILED"
            ),
            "{out}"
        );
    }

    /// Step 8 for the new Service Session a daemon failure begins after the
    /// instance failed, which uses no restart (Template Schemas §4.6 item
    /// 11, `start_or_recover`'s own branch for it): `Store`'s `onRun` exits,
    /// and while its relaunch in the same Session waits for `Helper`'s
    /// daemon, the daemon fails, so the relaunch begins a new Service
    /// Session with a new port. `Front`, which lists `Store` and holds its
    /// first Session, is stopped before Task 2 and starts again against the
    /// new port.
    #[test]
    fn a_lister_is_stopped_when_a_daemon_failure_after_the_instance_failed_begins_a_new_session() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("job.yaml"),
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Shared, type: PATH }
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  variables: { SHARED_DIR: "{{ Param.Shared }}" }
  healthCheck: { type: STDOUT, readinessTimeoutSeconds: 2 }
  restartPolicy: { maxRestarts: 1 }
  script:
    actions:
      onEnter: { command: python, args: ["-c", "import os; open(os.path.join(os.environ['SHARED_DIR'], 'sessions.txt'), 'a').write('x\\n')"] }
      onDaemonRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'helpers.txt'), 'a').write('x\\n')\nn = len(open(os.path.join(d, 'helpers.txt')).read().split())\nif n == 2:\n    time.sleep(600)\nprint('openjd_service_ready: up', flush=True)\nif n == 1:\n    for _ in range(1200):\n        if os.path.exists(os.path.join(d, 'helper-exit')):\n            break\n        time.sleep(0.1)\n    open(os.path.join(d, 'helper-gone'), 'w').close()\n    raise SystemExit(1)\ntime.sleep(600)"] }
services:
- name: Store
  dependencies: [{ environment: Helper }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nsession = len(open(os.path.join(d, 'sessions.txt')).read().split())\nopen(os.path.join(d, 'trace'), 'a').write('Store session ' + str(session) + ' port ' + '{{ Service.Store.main.port }}' + '\\n')\nprint('openjd_service_ready: up', flush=True)\nif session == 1:\n    for _ in range(1200):\n        if os.path.exists(os.path.join(d, 'store-fail')):\n            break\n        time.sleep(0.1)\n    open(os.path.join(d, 'helper-exit'), 'w').close()\n    for _ in range(1200):\n        if os.path.exists(os.path.join(d, 'helper-gone')):\n            break\n        time.sleep(0.1)\n    time.sleep(0.5)\n    raise SystemExit(1)\ntime.sleep(600)"], cancelation: { mode: TERMINATE } } } }
- name: Front
  dependencies: [{ service: Store }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nopen(os.path.join(sys.argv[1], 'trace'), 'a').write('Front sees Store port ' + sys.argv[2] + '\\n')\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)", "{{ Param.Shared }}", "{{ Service.Store.main.port }}"], cancelation: { mode: TERMINATE } } } }
steps:
- name: Use
  dependencies: [{ service: Front }]
  parameterSpace:
    taskParameterDefinitions: [{ name: N, type: INT, range: "1-2" }]
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nd = sys.argv[2]\nif sys.argv[1] == '1':\n    open(os.path.join(d, 'store-fail'), 'w').close()\n    for _ in range(1200):\n        if len(open(os.path.join(d, 'sessions.txt')).read().split()) >= 2:\n            break\n        time.sleep(0.1)\nprint('Task', sys.argv[1], 'Ran')", "{{ Task.Param.N }}", "{{ Param.Shared }}"] } } }
"#,
        )
        .unwrap();
        let d = dir.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            &format!("{d}/job.yaml"),
            "-p",
            &format!("Shared={d}"),
        ]);
        let out = format!("{stdout}\n{stderr}");
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(
                "Relaunching Service 'Store' in a new Service Session (1 of 1 relaunch(es) \
                 used): the daemon of Environment 'Helper' is FAILED"
            ),
            "{out}"
        );
        let store = traced_ports(dir.path(), "Store session ");
        // The relaunch in the first Session never launched `onRun`: its
        // daemon failed first.
        assert_eq!(store.len(), 2, "{store:?}\n{out}");
        let port = |s: &str| s.split(" port ").nth(1).unwrap().to_string();
        assert!(
            store[0].starts_with("1 ") && store[1].starts_with("2 "),
            "{store:?}"
        );
        assert_ne!(port(&store[0]), port(&store[1]), "{store:?}");
        let front = traced_ports(dir.path(), "Front sees Store port ");
        assert_eq!(front, vec![port(&store[0]), port(&store[1])], "{out}");
        let stopping = out
            .find(
                "Service 'Front' (scope: Step Use) is stopping: Service 'Store' began a new \
                 Service Session",
            )
            .unwrap_or_else(|| panic!("Front was not stopped:\n{out}"));
        let task2 = out
            .find("Task 2 Ran")
            .unwrap_or_else(|| panic!("no Task 2:\n{out}"));
        assert!(stopping < task2, "{out}");
    }

    /// The same as
    /// `a_lister_of_a_service_whose_daemon_failed_is_stopped_and_sees_its_new_session`,
    /// but Task 1 runs until `Store` is READY in its new Service Session, so
    /// the in-Task watcher promotes the relaunch, and it reaches the next
    /// gate through `Managed::pending_replaced` rather than through the
    /// relaunch's own outcome there. `Cache` is stopped before Task 2 all
    /// the same.
    #[test]
    fn a_lister_is_stopped_when_a_daemon_relaunch_promoted_during_a_task_began_a_new_session() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("job.yaml"),
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Shared, type: PATH }
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  variables: { SHARED_DIR: "{{ Param.Shared }}" }
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'helpers.txt'), 'a').write('x\\n')\nprint('openjd_service_ready: up', flush=True)\nfor _ in range(1200):\n    if os.path.exists(os.path.join(d, 'helper-exit')):\n        break\n    time.sleep(0.1)\nos.remove(os.path.join(d, 'helper-exit'))\nraise SystemExit(1)"] }
services:
- name: Store
  dependencies: [{ environment: Helper }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'trace'), 'a').write('Store port ' + '{{ Service.Store.main.port }}' + '\\n')\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)"], cancelation: { mode: TERMINATE } } } }
- name: Cache
  placement: WITH_CONSUMERS
  dependencies: [{ service: Store }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { completedTasks: KEEP }
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nopen(os.path.join(sys.argv[1], 'trace'), 'a').write('Cache sees Store port ' + sys.argv[2] + '\\n')\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)", "{{ Param.Shared }}", "{{ Service.Store.main.port }}"], cancelation: { mode: TERMINATE } } } }
steps:
- name: Use
  dependencies: [{ service: Cache }]
  parameterSpace:
    taskParameterDefinitions: [{ name: N, type: INT, range: "1-2" }]
  script: { actions: { onRun: { command: python, args: ["-c", "import os,sys,time\nd = sys.argv[2]\nif sys.argv[1] == '1':\n    open(os.path.join(d, 'helper-exit'), 'w').close()\n    for _ in range(1200):\n        t = os.path.join(d, 'trace')\n        if os.path.exists(t) and sum(l.startswith('Store port ') for l in open(t)) >= 2:\n            break\n        time.sleep(0.1)\n    time.sleep(2)\nprint('Task', sys.argv[1], 'Ran')", "{{ Task.Param.N }}", "{{ Param.Shared }}"] } } }
"#,
        )
        .unwrap();
        let d = dir.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            &format!("{d}/job.yaml"),
            "-p",
            &format!("Shared={d}"),
        ]);
        let out = format!("{stdout}\n{stderr}");
        assert_eq!(code, 0, "{out}");
        let store = traced_ports(dir.path(), "Store port ");
        let cache = traced_ports(dir.path(), "Cache sees Store port ");
        assert_eq!(store.len(), 2, "{store:?}\n{out}");
        assert_ne!(store[0], store[1], "{out}");
        assert_eq!(cache, store, "{out}");
        // Store was READY again before Task 1 ended: the watcher promoted it.
        let ready_again = out
            .match_indices("Service 'Store' is READY")
            .nth(1)
            .map(|(i, _)| i)
            .unwrap_or_else(|| panic!("Store was not READY twice:\n{out}"));
        let task1 = out
            .find("Task 1 Ran")
            .unwrap_or_else(|| panic!("no Task 1:\n{out}"));
        assert!(ready_again < task1, "{out}");
        let stopping = out
            .find(
                "Service 'Cache' (scope: Step Use) is stopping: Service 'Store' began a new \
                 Service Session",
            )
            .unwrap_or_else(|| panic!("Cache was not stopped:\n{out}"));
        let task2 = out
            .find("Task 2 Ran")
            .unwrap_or_else(|| panic!("no Task 2:\n{out}"));
        assert!(task1 < stopping && stopping < task2, "{out}");
    }

    /// A daemon that becomes FAILED in a new Service Session before the
    /// Service's `onRun` has been launched there is a start failure of the
    /// Service, which uses a restart, not the failure after an instance
    /// failure that uses none (Template Schemas §4.6 item 11). `Helper`'s
    /// first daemon is READY when `Store`'s own `onEnter` begins, and exits
    /// while it runs; its relaunch never becomes READY, so the launch of
    /// `onRun`, which waits for it, fails. `Store` relaunches
    /// in a new Service Session with relaunch 1 of 1 used, where the next
    /// daemon becomes READY and the Task runs.
    #[test]
    fn a_daemon_failure_before_the_first_launch_is_a_start_failure() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("job.yaml"),
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Shared, type: PATH }
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  variables: { SHARED_DIR: "{{ Param.Shared }}" }
  healthCheck: { type: STDOUT, readinessTimeoutSeconds: 6 }
  restartPolicy: { maxRestarts: 1 }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import os,time\nd = os.environ['SHARED_DIR']\nopen(os.path.join(d, 'helpers.txt'), 'a').write('x\\n')\nn = len(open(os.path.join(d, 'helpers.txt')).read().split())\nif n == 2:\n    time.sleep(600)\nprint('openjd_service_ready: up', flush=True)\nif n == 1:\n    time.sleep(1)\n    raise SystemExit(1)\ntime.sleep(600)"] }
services:
- name: Store
  dependencies: [{ environment: Helper }]
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  restartPolicy: { maxRestarts: 1, completedTasks: KEEP }
  script: { actions: { onEnter: { command: python, args: ["-c", "import time; time.sleep(3)"] }, onRun: { command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"], cancelation: { mode: TERMINATE } } } }
steps:
- name: Use
  dependencies: [{ service: Store }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('Task Ran')"] } } }
"#,
        )
        .unwrap();
        let d = dir.path().to_str().unwrap();
        let (code, stdout, stderr) = run_cli(&[
            "run",
            &format!("{d}/job.yaml"),
            "-p",
            &format!("Shared={d}"),
        ]);
        let out = format!("{stdout}\n{stderr}");
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(
                "Relaunching Service 'Store' in a new Service Session (relaunch 1 of 1): failed \
                 to start: could not launch onRun:"
            ),
            "{out}"
        );
        assert!(!out.contains("after the instance had failed"), "{out}");
        assert!(out.contains("Task Ran"), "{out}");
    }

    /// The Step Environment 'Next' of the daemon-wait tests below: with it,
    /// the wait is the one before its entry; without it, the one before
    /// Step T's Task.
    const WAIT_NEXT: &str = "  - name: Next\n    script: { actions: { onEnter: { command: python, args: [\"-c\", \"print('NEXT_ENTERED')\"] } } }\n";

    /// `template` for the wait before an entry (`entry`, with 'Next') or
    /// before the Task (without it), and what the run must not print for
    /// the call the wait held back: that call's banner and its output.
    fn daemon_wait_path(template: &str, entry: bool) -> (String, [&'static str; 2]) {
        assert!(template.contains(WAIT_NEXT), "{template}");
        if entry {
            (
                template.to_string(),
                ["Entering Environment: Next", "NEXT_ENTERED"],
            )
        } else {
            (template.replace(WAIT_NEXT, ""), ["Running Task", "T_RAN"])
        }
    }

    /// Invariant W during the daemon wait before an Environment is entered
    /// or a Task runs (Template Schemas §4.6 item 2): Service X, which has
    /// no relaunch and Step T in its scope, exits once the daemon of 'Slow'
    /// has started, so X is FAILED while the entry of 'Next', or Step T's
    /// Task, waits for that daemon, which would be READY only after its
    /// 60 s readiness timeout fails it. The run fails, the FAILED stops the
    /// daemon gate (`DaemonWait::Stopped`), so the wait ends at once, and
    /// neither 'Next' nor the Task begins, as when a Service fails while an
    /// earlier Environment is entered
    /// (`services::test_a_service_failed_during_an_enter_fails_the_run_before_the_next_enter`).
    /// The wait's end is no error of the call: no error line and no exit
    /// code line. Unwatched, 'Next' would be entered after the wait;
    /// watched but not stopped, the run would wait the 60 s and then report
    /// the daemon's readiness timeout as the call's error.
    #[test]
    fn a_service_failed_during_the_daemon_wait_before_an_entry_stops_the_entry() {
        let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Dir, type: STRING }
services:
- name: X
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 0 }
  script:
    actions:
      onRun: { command: python, args: ["-c", "import os,time\nd = r'{{ Param.Dir }}'\nprint('openjd_service_ready: up', flush=True)\nend = time.time() + 60\nwhile not os.path.exists(os.path.join(d, 'slow_started')) and time.time() < end: time.sleep(0.05)\nraise SystemExit(1)"], cancelation: { mode: TERMINATE } }
steps:
- name: T
  dependencies: [{ service: X }]
  stepEnvironments:
  - name: Slow
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: 60 }
    script:
      actions:
        onEnter: { command: python, args: ["-c", "print('SLOW_ENTERED')"] }
        onDaemonRun: { command: python, args: ["-c", "import os,time\nd = r'{{ Param.Dir }}'\nopen(os.path.join(d, 'slow_started'), 'w').close()\ntime.sleep(600)"] }
  - name: Next
    script: { actions: { onEnter: { command: python, args: ["-c", "print('NEXT_ENTERED')"] } } }
  script: { actions: { onRun: { command: python, args: ["-c", "print('T_RAN')"] } } }
"#;
        for entry in [true, false] {
            let (text, held) = daemon_wait_path(template, entry);
            let dir = tempfile::TempDir::new().unwrap();
            std::fs::write(dir.path().join("job.yaml"), text).unwrap();
            let work = dir.path().join("work");
            std::fs::create_dir(&work).unwrap();
            let d = dir.path().to_str().unwrap();
            let started = std::time::Instant::now();
            let (code, stdout, stderr) = run_cli(&[
                "run",
                &format!("{d}/job.yaml"),
                "-p",
                &format!("Dir={}", work.display()),
            ]);
            let elapsed = started.elapsed();
            let out = format!("entry {entry}:\n{stdout}\n{stderr}");
            assert_eq!(code, 1, "{out}");
            assert!(stdout.contains("SLOW_ENTERED"), "{out}");
            assert!(
                stdout.contains("Service 'X' (scope: Step T) is FAILED"),
                "X was not FAILED:\n{out}"
            );
            assert!(stdout.contains("Exiting Environment: Slow"), "{out}");
            assert!(!stderr.contains("ERROR"), "{out}");
            assert!(!out.contains("Process exited with code"), "{out}");
            for text in held {
                assert!(!out.contains(text), "{text}: {out}");
            }
            assert!(!out.contains("T_RAN"), "{out}");
            assert!(stdout.contains("Failed Service: X"), "{out}");
            assert!(
                elapsed < std::time::Duration::from_secs(40),
                "the run waited {elapsed:?} for the daemon after it failed:\n{out}"
            );
        }
    }

    /// A Service FAILED outside Step Between's scope during the daemon wait
    /// before Between's Task, or before the entry of its Step Environment
    /// 'Next', stops that wait, as one in the scope does: the run has failed,
    /// and the Task does not begin (a Task that has begun would finish, as
    /// `test_service_failed_during_a_task_outside_its_scope_lets_the_task_finish`
    /// pins). Service S, scoped to Steps A and C, exits once the daemon of
    /// Between's 'Slow', never READY before its 60 s readiness timeout, has
    /// started. Not stopped, the wait would run the 60 s, and then report the
    /// readiness timeout as the call's error.
    #[test]
    fn a_service_failed_outside_the_steps_scope_stops_the_daemon_wait() {
        let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Dir, type: STRING }
services:
- name: S
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 0 }
  script:
    actions:
      onRun: { command: python, args: ["-c", "import os,time\nd = r'{{ Param.Dir }}'\nprint('openjd_service_ready: up', flush=True)\nend = time.time() + 60\nwhile not os.path.exists(os.path.join(d, 'slow_started')) and time.time() < end: time.sleep(0.05)\nraise SystemExit(1)"], cancelation: { mode: TERMINATE } }
steps:
- name: A
  dependencies: [{ service: S }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('A_RAN')"] } } }
- name: T
  dependencies: [{ step: A }]
  stepEnvironments:
  - name: Slow
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: 60 }
    script:
      actions:
        onDaemonRun: { command: python, args: ["-c", "import os,time\nd = r'{{ Param.Dir }}'\nopen(os.path.join(d, 'slow_started'), 'w').close()\ntime.sleep(600)"] }
  - name: Next
    script: { actions: { onEnter: { command: python, args: ["-c", "print('NEXT_ENTERED')"] } } }
  script: { actions: { onRun: { command: python, args: ["-c", "print('T_RAN')"] } } }
- name: C
  dependencies: [{ step: T }, { service: S }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('C_RAN')"] } } }
"#;
        for entry in [true, false] {
            let (text, held) = daemon_wait_path(template, entry);
            let dir = tempfile::TempDir::new().unwrap();
            std::fs::write(dir.path().join("job.yaml"), text).unwrap();
            let work = dir.path().join("work");
            std::fs::create_dir(&work).unwrap();
            let d = dir.path().to_str().unwrap();
            let started = std::time::Instant::now();
            let (code, stdout, stderr) = run_cli(&[
                "run",
                &format!("{d}/job.yaml"),
                "-p",
                &format!("Dir={}", work.display()),
            ]);
            let elapsed = started.elapsed();
            let out = format!("entry {entry}:\n{stdout}\n{stderr}");
            assert_eq!(code, 1, "{out}");
            assert!(stdout.contains("A_RAN"), "{out}");
            assert!(
                stdout.contains("Service 'S' (scope: Steps A, C) is FAILED"),
                "S was not FAILED:\n{out}"
            );
            assert!(!stderr.contains("ERROR"), "{out}");
            assert!(!out.contains("Canceling the running Task"), "{out}");
            // Step A's Task runs before the wait.
            for text in held {
                let before = usize::from(text == "Running Task");
                assert_eq!(out.matches(text).count(), before, "{text}: {out}");
            }
            assert!(!out.contains("T_RAN") && !out.contains("C_RAN"), "{out}");
            assert!(stdout.contains("Failed Service: S"), "{out}");
            assert!(
                elapsed < std::time::Duration::from_secs(40),
                "the run waited {elapsed:?} for the daemon after it failed:\n{out}"
            );
        }
    }

    /// An interruption while the entry of an Environment, or Step T's Task,
    /// waits for the daemon of one entered before it (Template Schemas §4.6
    /// item 2) cancels the wait (`DaemonWait::Canceled`), and the run stops
    /// there: 'Next' is not entered and the Task does not run, no error is
    /// reported for either, and the run exits 1 after exiting 'Slow'. On the
    /// Task path the canceled wait ends the Task canceled at once, as the
    /// Session's own wait would. The daemon waits half a second before it
    /// prints `SLOW_STARTED`, so the interruption lands during the wait
    /// rather than before it begins.
    #[test]
    fn an_interruption_during_the_daemon_wait_before_an_entry_stops_the_entry() {
        let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
steps:
- name: T
  stepEnvironments:
  - name: Slow
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: 90 }
    script:
      actions:
        onDaemonRun: { command: python, args: ["-c", "import time\ntime.sleep(0.5)\nprint('SLOW_STARTED', flush=True)\ntime.sleep(60)\nprint('openjd_service_ready: up', flush=True)\ntime.sleep(600)"] }
  - name: Next
    script: { actions: { onEnter: { command: python, args: ["-c", "print('NEXT_ENTERED')"] } } }
  script: { actions: { onRun: { command: python, args: ["-c", "print('T_RAN')"] } } }
"#;
        for entry in [true, false] {
            let (text, _) = daemon_wait_path(template, entry);
            let dir = tempfile::TempDir::new().unwrap();
            let template = dir.path().join("job.yaml");
            std::fs::write(&template, text).unwrap();
            let mut child = spawn_run_piped(&template, &[]);
            let stdout = child.stdout.take().expect("stdout is piped");
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            let reader = std::thread::spawn(move || {
                for line in std::io::BufRead::lines(std::io::BufReader::new(stdout)) {
                    let Ok(line) = line else { break };
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            let mut collected = String::new();
            loop {
                match rx.recv_timeout(std::time::Duration::from_secs(60)) {
                    Ok(line) => {
                        let hit = line.contains("SLOW_STARTED");
                        collected.push_str(&line);
                        collected.push('\n');
                        if hit {
                            break;
                        }
                    }
                    Err(_) => {
                        kill_tree(&mut child);
                        panic!("the daemon never started. output so far:\n{collected}");
                    }
                }
            }
            if !send_interrupt(&child) {
                kill_tree(&mut child);
                #[cfg(windows)]
                {
                    eprintln!("SKIPPED: no console available to deliver CTRL_BREAK_EVENT");
                    return;
                }
                #[cfg(not(windows))]
                panic!("failed to deliver SIGINT to the CLI process");
            }
            loop {
                match rx.recv_timeout(std::time::Duration::from_secs(60)) {
                    Ok(line) => {
                        collected.push_str(&line);
                        collected.push('\n');
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        kill_tree(&mut child);
                        panic!("CLI did not exit within 60s of interruption. output:\n{collected}");
                    }
                }
            }
            reader.join().unwrap();
            let mut stderr = String::new();
            if let Some(mut e) = child.stderr.take() {
                use std::io::Read;
                let _ = e.read_to_string(&mut stderr);
            }
            let status = child.wait().unwrap();
            let out = format!("entry {entry}:\n{collected}\n{stderr}");
            assert_eq!(status.code(), Some(1), "{out}");
            assert!(out.contains("Interruption signal received."), "{out}");
            assert!(out.contains("Exiting Environment: Slow"), "{out}");
            assert!(!out.contains("Entering Environment: Next"), "{out}");
            assert!(!stderr.contains("ERROR"), "{out}");
            assert!(!out.contains("NEXT_ENTERED"), "{out}");
            assert!(!out.contains("T_RAN"), "{out}");
        }
    }

    /// A failed run enters no Environment again during the daemon wait
    /// (§4.6 item 4), before an entry or a Task. Service X, with no
    /// relaunch, exits once the daemon of 'Slow' has started, so X is FAILED
    /// during the wait; five seconds after X began to fail, that daemon
    /// exits before it is READY, and 'Slow' declares ports and three
    /// restarts. The wait is stopped at X's FAILED, so 'Slow' is entered
    /// once (its onEnter counts each entry in a file) and exited once, with
    /// no re-entry, no error and no exit code line. Not stopped, the wait
    /// would re-enter 'Slow' for each restart after the run had failed, and
    /// then report the daemon's FAILED as the call's error.
    #[test]
    fn a_failed_run_does_not_enter_an_environment_again_during_the_daemon_wait() {
        let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Dir, type: STRING }
services:
- name: X
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 0 }
  script:
    actions:
      onRun: { command: python, args: ["-c", "import os,time\nd = r'{{ Param.Dir }}'\nprint('openjd_service_ready: up', flush=True)\nend = time.time() + 60\nwhile not os.path.exists(os.path.join(d, 'slow_started')) and time.time() < end: time.sleep(0.05)\nopen(os.path.join(d, 'x_failing'), 'w').close()\nraise SystemExit(1)"], cancelation: { mode: TERMINATE } }
steps:
- name: T
  dependencies: [{ service: X }]
  stepEnvironments:
  - name: Slow
    ports: [{ name: main }]
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: 60 }
    restartPolicy: { maxRestarts: 3 }
    script:
      actions:
        onEnter: { command: python, args: ["-c", "import os\nd = r'{{ Param.Dir }}'\nwith open(os.path.join(d, 'entries'), 'a') as f: f.write('e\\n')"] }
        onDaemonRun: { command: python, args: ["-c", "import os,time\nd = r'{{ Param.Dir }}'\nopen(os.path.join(d, 'slow_started'), 'w').close()\nend = time.time() + 60\nwhile not os.path.exists(os.path.join(d, 'x_failing')) and time.time() < end: time.sleep(0.05)\ntime.sleep(5)\nprint('SLOW_EXITING', flush=True)\nraise SystemExit(1)"] }
  - name: Next
    script: { actions: { onEnter: { command: python, args: ["-c", "print('NEXT_ENTERED')"] } } }
  script: { actions: { onRun: { command: python, args: ["-c", "print('T_RAN')"] } } }
"#;
        for entry in [true, false] {
            let (text, held) = daemon_wait_path(template, entry);
            let dir = tempfile::TempDir::new().unwrap();
            std::fs::write(dir.path().join("job.yaml"), text).unwrap();
            let work = dir.path().join("work");
            std::fs::create_dir(&work).unwrap();
            let d = dir.path().to_str().unwrap();
            let (code, stdout, stderr) = run_cli(&[
                "run",
                &format!("{d}/job.yaml"),
                "-p",
                &format!("Dir={}", work.display()),
            ]);
            let out = format!("entry {entry}:\n{stdout}\n{stderr}");
            assert_eq!(code, 1, "{out}");
            assert!(
                stdout.contains("Service 'X' (scope: Step T) is FAILED"),
                "X was not FAILED:\n{out}"
            );
            let entries = std::fs::read_to_string(work.join("entries")).unwrap_or_default();
            assert_eq!(entries.lines().count(), 1, "entries {entries:?}:\n{out}");
            assert!(!out.contains("again with new port numbers"), "{out}");
            assert_eq!(
                stdout.matches("Exiting Environment: Slow").count(),
                1,
                "{out}"
            );
            assert!(!stderr.contains("ERROR"), "{out}");
            assert!(!out.contains("Process exited with code"), "{out}");
            for text in held {
                assert!(!out.contains(text), "{text}: {out}");
            }
            assert!(!out.contains("T_RAN"), "{out}");
        }
    }

    /// The stop a Service's FAILED sends to the daemon wait, before an entry
    /// or a Task, can come during a re-entry's onExit or onEnter (§4.6 item
    /// 4) rather than in the wait itself. The daemon of 'Slow' (ports, three
    /// restarts) exits before READY in its first instance, so the wait
    /// re-enters 'Slow'; the re-entry's onExit or its onEnter writes the
    /// marker that makes Service X fail, then sleeps 6 s. By mode:
    ///
    /// - "exit": the onExit runs to completion and exits 0, and the
    ///   Environment is not entered again (`DaemonWait::Stopped`): no error
    ///   and no exit code line;
    /// - "exitfail": the onExit runs to completion and then fails on its own
    ///   (exit 5, `ReentryFailed` with `canceled: false`): its failure is the
    ///   call's error, with its exit code, as before the stop existed;
    /// - "enter": the onEnter is canceled (`ReentryFailed` with `canceled:
    ///   true`): no error and no exit code line, and the Results are printed.
    #[test]
    fn a_stop_in_a_re_entry_action_during_the_daemon_wait() {
        let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions:
- { name: Dir, type: STRING }
- { name: Mode, type: STRING }
services:
- name: X
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 0 }
  script:
    actions:
      onRun: { command: python, args: ["{{ Param.Dir }}/x.py", "{{ Param.Dir }}"], cancelation: { mode: TERMINATE } }
steps:
- name: T
  dependencies: [{ service: X }]
  stepEnvironments:
  - name: Slow
    ports: [{ name: main }]
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: 60 }
    restartPolicy: { maxRestarts: 3 }
    script:
      actions:
        onEnter: { command: python, args: ["{{ Param.Dir }}/enter.py", "{{ Param.Dir }}", "{{ Param.Mode }}"] }
        onExit: { command: python, args: ["{{ Param.Dir }}/exit.py", "{{ Param.Dir }}", "{{ Param.Mode }}"] }
        onDaemonRun: { command: python, args: ["{{ Param.Dir }}/daemon.py", "{{ Param.Dir }}"] }
  - name: Next
    script: { actions: { onEnter: { command: python, args: ["-c", "print('NEXT_ENTERED')"] } } }
  script: { actions: { onRun: { command: python, args: ["-c", "print('T_RAN')"] } } }
"#;
        let scripts = [
            (
                "x.py",
                "import os, sys, time\nd = sys.argv[1]\nprint('openjd_service_ready: up', flush=True)\nend = time.time() + 60\nwhile not os.path.exists(os.path.join(d, 'go')) and time.time() < end:\n    time.sleep(0.05)\nraise SystemExit(1)\n",
            ),
            (
                "daemon.py",
                "import os, sys, time\nd = sys.argv[1]\nn = len(open(os.path.join(d, 'entries')).read().splitlines())\nif n == 1:\n    time.sleep(0.5)\n    raise SystemExit(1)\ntime.sleep(600)\n",
            ),
            (
                "enter.py",
                "import os, sys, time\nd, mode = sys.argv[1], sys.argv[2]\nwith open(os.path.join(d, 'entries'), 'a') as f:\n    f.write('e\\n')\nn = len(open(os.path.join(d, 'entries')).read().splitlines())\nif mode == 'enter' and n == 2:\n    open(os.path.join(d, 'go'), 'w').close()\n    time.sleep(6)\n    print('ENTER_SLEEP_DONE', flush=True)\n",
            ),
            (
                "exit.py",
                "import os, sys, time\nd, mode = sys.argv[1], sys.argv[2]\nif mode.startswith('exit') and not os.path.exists(os.path.join(d, 'go')):\n    open(os.path.join(d, 'go'), 'w').close()\n    time.sleep(6)\n    print('EXIT_SLEEP_DONE', flush=True)\n    if mode == 'exitfail':\n        raise SystemExit(5)\n",
            ),
        ];
        for entry in [true, false] {
            for (mode, entries, finished) in [
                ("exit", 1, true),
                ("exitfail", 1, true),
                ("enter", 2, false),
            ] {
                let (text, held) = daemon_wait_path(template, entry);
                let dir = tempfile::TempDir::new().unwrap();
                std::fs::write(dir.path().join("job.yaml"), text).unwrap();
                let work = dir.path().join("work");
                std::fs::create_dir(&work).unwrap();
                for (name, text) in scripts {
                    std::fs::write(work.join(name), text).unwrap();
                }
                let (code, stdout, stderr) = run_cli(&[
                    "run",
                    dir.path().join("job.yaml").to_str().unwrap(),
                    "-p",
                    &format!("Dir={}", work.display()),
                    "-p",
                    &format!("Mode={mode}"),
                ]);
                let out = format!("entry {entry}, {mode}:\n{stdout}\n{stderr}");
                assert_eq!(code, 1, "{out}");
                assert!(
                    stdout.contains("Service 'X' (scope: Step T) is FAILED"),
                    "X was not FAILED:\n{out}"
                );
                let seen = std::fs::read_to_string(work.join("entries")).unwrap_or_default();
                assert_eq!(seen.lines().count(), entries, "entries {seen:?}:\n{out}");
                // The marker is written only by the re-entry's action.
                assert!(work.join("go").exists(), "{out}");
                assert_eq!(out.contains("SLEEP_DONE"), finished, "{out}");
                for text in held {
                    assert!(!out.contains(text), "{text}: {out}");
                }
                assert!(!out.contains("T_RAN"), "{out}");
                if mode == "exitfail" {
                    let expect = if entry {
                        "ERROR: Environment setup failed: Environment 'Slow' onExit failed: exit code: 5"
                    } else {
                        "ERROR: Step 'T': Environment 'Slow' onExit failed: exit code: 5"
                    };
                    assert_eq!(stderr.matches(expect).count(), 1, "{out}");
                    assert_eq!(
                        stdout.contains("Process exited with code: 5"),
                        entry,
                        "{out}"
                    );
                } else {
                    assert!(!stderr.contains("ERROR"), "{out}");
                    assert!(!out.contains("Process exited with code"), "{out}");
                    assert!(stdout.contains("Failed Service: X"), "{out}");
                }
            }
        }
    }

    /// A daemon that becomes FAILED during the wait before an entry or a
    /// Task refuses the call with no action run (§4.6 item 5), so the run
    /// prints no `Process exited with code` line for it: the Session's last
    /// action status is then the onEnter of 'Slow', which succeeded. The
    /// daemon of 'Slow' has no ports, so its exit before READY makes it
    /// FAILED.
    #[test]
    fn a_daemon_failed_in_the_wait_prints_no_earlier_actions_exit_code() {
        let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
steps:
- name: T
  stepEnvironments:
  - name: Slow
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: 60 }
    script:
      actions:
        onEnter: { command: python, args: ["-c", "print('SLOW_ENTERED')"] }
        onDaemonRun: { command: python, args: ["-c", "import time\ntime.sleep(0.5)\nraise SystemExit(3)"] }
  - name: Next
    script: { actions: { onEnter: { command: python, args: ["-c", "print('NEXT_ENTERED')"] } } }
  script: { actions: { onRun: { command: python, args: ["-c", "print('T_RAN')"] } } }
"#;
        for entry in [true, false] {
            let (text, held) = daemon_wait_path(template, entry);
            let dir = tempfile::TempDir::new().unwrap();
            let path = dir.path().join("job.yaml");
            std::fs::write(&path, text).unwrap();
            let (code, stdout, stderr) = run_cli(&["run", path.to_str().unwrap()]);
            let out = format!("entry {entry}:\n{stdout}\n{stderr}");
            assert_eq!(code, 1, "{out}");
            assert!(stdout.contains("SLOW_ENTERED"), "{out}");
            let prefix = if entry {
                "ERROR: Environment setup failed: "
            } else {
                "ERROR: Step 'T': "
            };
            assert!(
                stderr.contains(&format!(
                    "{prefix}The daemon of Environment 'Slow' is FAILED: \
                     onDaemonRun exited before it was READY (exit code: 3)"
                )),
                "{out}"
            );
            assert!(!out.contains("Process exited with code"), "{out}");
            for text in held {
                assert!(!out.contains(text), "{text}: {out}");
            }
            assert!(!out.contains("T_RAN"), "{out}");
        }
    }

    /// A daemon Environment that no Session enters, an `ON_REQUEST` one no
    /// Step requests or an attached one only a Service with no Step in its
    /// scope would enter, does not stop the run.
    #[test]
    fn a_daemon_environment_no_session_enters_does_not_stop_the_run() {
        let (code, out) = run_in_dir(
            &[(
                "job.yaml",
                r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Daemon
  activation: ON_REQUEST
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "print('openjd_service_ready: up')"] }
steps:
- name: Step1
  script: { actions: { onRun: { command: python, args: ["-c", "print('Step1 Ran')"] } } }
"#,
            )],
            &["run", "{dir}/job.yaml"],
        );
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("Step1 Ran"), "{out}");

        let (code, out) = run_in_dir(
            &[
                (
                    "job.yaml",
                    r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_PARAMS, EXPR]
name: J
steps:
- name: Step1
  dependencies: [{ environment: Daemon, enableIf: false }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('Step1 Ran')"] } } }
"#,
                ),
                (
                    "env.yaml",
                    r#"specificationVersion: environment-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
environment:
  name: Daemon
  healthCheck: { type: STDOUT }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "print('openjd_service_ready: up')"] }
services:
- name: Unused
  healthCheck: { type: STDOUT }
  ports: [{ name: main }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('Svc Ran')"] } } }
"#,
                ),
            ],
            &["run", "{dir}/job.yaml", "--environment", "{dir}/env.yaml"],
        );
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains("Step1 Ran") && !out.contains("Svc Ran"),
            "{out}"
        );
    }

    /// `openjd check --environment` checks a wrapper an Environment Template
    /// attaches against the Job Template's daemons.
    #[test]
    fn check_with_an_attached_wrapper_reports_the_daemon_hooks() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("job.yaml"),
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
jobEnvironments:
- name: D
  healthCheck: { type: STDOUT }
  script: { actions: { onDaemonRun: { command: serve } } }
steps:
- name: S
  script: { actions: { onRun: { command: run } } }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("wrap.yaml"),
            r#"specificationVersion: environment-2023-09
extensions: [WRAP_ACTIONS, EXPR]
environment:
  name: Wrapper
  script:
    actions:
      onWrapEnvEnter: { command: w }
      onWrapTaskRun: { command: w }
      onWrapEnvExit: { command: w }
"#,
        )
        .unwrap();
        let job = dir.path().join("job.yaml");
        let wrap = dir.path().join("wrap.yaml");
        let (code, stdout, stderr) = run_cli(&[
            "check",
            "--environment",
            wrap.to_str().unwrap(),
            job.to_str().unwrap(),
        ]);
        assert_ne!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let combined = format!("{stdout}\n{stderr}");
        assert!(
            combined.contains(
                "the Sessions of Step 'S' enter wrapping Environment 'Wrapper', defined by"
            ) && combined.contains(
                "and then the Environment 'D', defined by the Job Template, which defines \
                 onDaemonRun, so the wrapper must define onWrapDaemonRun and \
                 onWrapDaemonHealthCheck; missing: onWrapDaemonRun, onWrapDaemonHealthCheck"
            ),
            "{combined}"
        );
        let (code, _, _) = run_cli(&["check", job.to_str().unwrap()]);
        assert_eq!(code, 0, "the Job Template alone is valid");
    }

    /// Run `openjd run` on `template` in a process group of its own, keeping
    /// only the stdout lines that are not a flood's `yyyyyyyy` lines, and
    /// kill the group if it has not exited within `limit`. Its exit code
    /// (`None` when killed), the kept output and stderr, and how long it ran.
    #[cfg(unix)]
    fn run_flooding(
        template: &std::path::Path,
        limit: std::time::Duration,
    ) -> (Option<i32>, String, String, std::time::Duration) {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let started = std::time::Instant::now();
        let mut command = cli_command(&["run", template.to_str().unwrap()]);
        // The run's token (`orphans`), read before the run starts, so the
        // time limit below can end what the run started after the run is
        // reaped.
        let token = command
            .get_envs()
            .find(|(k, _)| *k == super::orphans::TOKEN_VAR)
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
        #[cfg(not(target_os = "linux"))]
        let _ = &token;
        let mut child = command
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to execute openjd");
        let stdout = child.stdout.take().unwrap();
        let out = std::thread::spawn(move || {
            let mut kept = String::new();
            for line in std::io::BufReader::new(stdout).split(b'\n') {
                let Ok(line) = line else { break };
                if !line.ends_with(b"yyyyyyyy") {
                    kept.push_str(&String::from_utf8_lossy(&line));
                    kept.push('\n');
                }
            }
            kept
        });
        let mut stderr = child.stderr.take().unwrap();
        let err = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
            text
        });
        let code = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.code();
            }
            if started.elapsed() > limit {
                // The group is the one this test created for its own child,
                // killed before the child is reaped, so its id is not yet
                // free for reuse. Then, on Linux, every process the run
                // started carrying its token, such as the daemon and the
                // Task in process groups of their own, as `kill_tree` ends
                // them.
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .status();
                let _ = child.wait();
                #[cfg(target_os = "linux")]
                if let Some(token) = &token {
                    super::orphans::kill_marked(super::orphans::TOKEN_VAR, token);
                }
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let elapsed = started.elapsed();
        (code, out.join().unwrap(), err.join().unwrap(), elapsed)
    }

    /// A Job Environment's daemon that becomes FAILED (no restarts) about 2 s
    /// in, while the Task writes its output without pause: the run fails
    /// within 5 s, not at the Task's 40 s timeout.
    #[cfg(unix)]
    #[test]
    fn a_daemon_failed_while_its_task_floods_fails_the_run_promptly() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("daemon.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, EXPR]
name: J
jobEnvironments:
- name: Fragile
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 0 }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(2); raise SystemExit(1)"] }
steps:
- name: A
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "import sys\nline = 'y' * 8 + '\\n'\nwhile True:\n    sys.stdout.write(line * 1024)"]
        timeout: 40
"#,
        )
        .unwrap();
        let (code, stdout, stderr, elapsed) =
            run_flooding(&template, std::time::Duration::from_secs(20));
        let combined = format!("{stdout}\n{stderr}");
        assert!(
            combined.contains("The daemon of Environment 'Fragile' is FAILED"),
            "{combined}"
        );
        assert_eq!(code, Some(1), "{combined}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "took {elapsed:?}: {combined}"
        );
    }

    /// A daemon in a Service Session that becomes FAILED (no restarts) about
    /// 2 s in, while the Service's onRun writes its output without pause: the
    /// Service fails (Template Schemas §4.6 item 11), its Task is canceled,
    /// and the run fails within 5 s, not when the Task's 30 s sleep ends.
    #[cfg(unix)]
    #[test]
    fn a_daemon_failed_while_its_service_floods_fails_the_service_promptly() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = dir.path().join("daemon.yaml");
        std::fs::write(
            &template,
            r#"specificationVersion: jobtemplate-2023-09
extensions: [ENV_DAEMON, SERVICE, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Helper
  activation: ON_REQUEST
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 0 }
  script:
    actions:
      onDaemonRun: { command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(2); raise SystemExit(1)"] }
services:
- name: S
  dependencies: [{ environment: Helper }]
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 0, completedTasks: KEEP }
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "import sys\nprint('openjd_service_ready: up', flush=True)\nline = 'y' * 8 + '\\n'\nwhile True:\n    sys.stdout.write(line * 1024)"]
steps:
- name: A
  dependencies: [{ service: S }]
  script:
    actions:
      onRun: { command: python, args: ["-c", "import time; time.sleep(30)"] }
"#,
        )
        .unwrap();
        let (code, stdout, stderr, elapsed) =
            run_flooding(&template, std::time::Duration::from_secs(40));
        let combined = format!("{stdout}\n{stderr}");
        assert!(
            combined.contains(
                "is FAILED: the daemon of Environment 'Helper' is FAILED: onDaemonRun exited"
            ),
            "{combined}"
        );
        assert_eq!(code, Some(1), "{combined}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "took {elapsed:?}: {combined}"
        );
    }
}

/// RFC 0014 (`COLOCATED_SERVICE`): `openjd run` runs a Service whose
/// placement is `WITH_CONSUMERS` as the host instance of its one host,
/// through the same `ServiceManager` as an `ANY_HOST` one; its banner names
/// the placement, and a line says that its `connectAddress` is loopback when
/// a wrapping Environment is entered on either side (`specs/cli/run.md`
/// "Services placed with their consumers").
mod colocated_service {
    use super::*;

    /// The suffix of a `WITH_CONSUMERS` Service's `Starting Service:`
    /// banner.
    const WITH_CONSUMERS: &str = " (placement: WITH_CONSUMERS)";

    /// A Service that runs until it is killed, with one allocated port.
    fn service_yaml(name: &str, placement: &str) -> String {
        service_yaml_declining(name, placement, None)
    }

    /// [`service_yaml`], declining the `BY_DEFAULT` Job Environment
    /// `decline` when given.
    fn service_yaml_declining(name: &str, placement: &str, decline: Option<&str>) -> String {
        let deps = decline.map_or_else(String::new, |env| {
            format!("    dependencies: [{{ environment: {env}, enableIf: false }}]\n")
        });
        format!(
            r#"  - name: {name}
    placement: {placement}
{deps}    ports: [{{ name: main }}]
    healthCheck: {{ type: STDOUT }}
    script:
      actions:
        onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); print('{name} Served', flush=True); time.sleep(600)"] }}
"#
        )
    }

    /// A Step that prints `<name> Ran`, listing `services`.
    fn step_yaml(name: &str, services: &[&str], depends_on: Option<&str>) -> String {
        let mut deps: Vec<String> = services
            .iter()
            .map(|s| format!("{{ service: {s} }}"))
            .collect();
        if let Some(d) = depends_on {
            deps.push(format!("{{ dependsOn: {d} }}"));
        }
        let deps = if deps.is_empty() {
            String::new()
        } else {
            format!("    dependencies: [{}]\n", deps.join(", "))
        };
        format!(
            r#"  - name: {name}
{deps}    script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('{name} Ran')"] }} }} }}
"#
        )
    }

    fn write(dir: &tempfile::TempDir, file: &str, body: &str) -> String {
        let path = dir.path().join(file);
        std::fs::write(&path, body).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// Run the Job Template `yaml`, written to a new temporary directory,
    /// with `extra` arguments.
    fn run_job(yaml: &str, extra: &[&str]) -> (i32, String, String) {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(&dir, "job.yaml", yaml);
        let mut args = vec!["run", template.as_str()];
        args.extend_from_slice(extra);
        run_cli(&args)
    }

    /// The byte offset of `needle` in `stdout`, panicking with the output
    /// when it is absent.
    fn offset(stdout: &str, needle: &str) -> usize {
        stdout
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in stdout:\n{stdout}"))
    }

    /// The `Starting Service:` banner line of Service `name`, with
    /// `suffix` after its name, to its end of line.
    fn banner(name: &str, suffix: &str) -> String {
        format!("--------- Starting Service: {name}{suffix}\n")
    }

    /// Python source for `-c`, in a YAML double-quoted string: listen on
    /// `address`:`port` (format strings), print the ready line, and send
    /// `reply` to every connection.
    fn serve(address: &str, port: &str, reply: &str) -> String {
        format!(
            "import socket; s = socket.socket(); s.bind(('{address}', {port})); s.listen(); \
             print('openjd_service_ready: up', flush=True)\\nwhile True:\\n  c, _ = s.accept(); \
             c.sendall(b'{reply}'); c.close()"
        )
    }

    /// Python statements, for `-c` in a YAML double-quoted string, that
    /// connect to `address`:`port` (format strings) and bind what they
    /// read to `var`.
    fn fetch(var: &str, address: &str, port: &str) -> String {
        format!(
            "import socket; {var} = socket.create_connection(('{address}', {port})).recv(100).decode()"
        )
    }

    /// `{{ Service.<name>.main.<field> }}`.
    fn svc(name: &str, field: &str) -> String {
        format!("{{{{ Service.{name}.main.{field} }}}}")
    }

    // ------------------------------------------------------------------
    // Services the run starts, or does not, and how each is named.
    // ------------------------------------------------------------------

    /// A `WITH_CONSUMERS` Service runs for the Step that lists it, after
    /// the Step before it and before the Step's Task, and is stopped after
    /// it; its banner names the placement.
    #[test]
    fn a_with_consumers_service_runs_for_the_step_that_lists_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(
            &dir,
            "job.yaml",
            &format!(
                "specificationVersion: jobtemplate-2023-09\n\
                 extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                 name: J\nservices:\n{}steps:\n{}{}",
                service_yaml("Cache", "WITH_CONSUMERS"),
                step_yaml("First", &[], None),
                step_yaml("Use", &["Cache"], Some("First")),
            ),
        );
        let (code, stdout, stderr) = run_cli(&["run", &template]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let first = offset(&stdout, "First Ran");
        let started = offset(&stdout, &banner("Cache", WITH_CONSUMERS));
        let ready = offset(&stdout, "Service 'Cache' is READY: up");
        let used = offset(&stdout, "\tUse Ran");
        let stopped = offset(&stdout, "--------- Stopping Service: Cache\n");
        assert!(
            first < started && started < ready && ready < used && used < stopped,
            "stdout: {stdout}"
        );
    }

    /// Every Service the run starts runs, a Job-wide one included (a Job
    /// Environment that every Step enters lists it); the banners of the
    /// `WITH_CONSUMERS` ones name their placement, and the `ANY_HOST`
    /// one's names none.
    #[test]
    fn every_with_consumers_service_the_run_starts_names_its_placement() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(
            &dir,
            "job.yaml",
            &format!(
                "specificationVersion: jobtemplate-2023-09\n\
                 extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                 name: J\nservices:\n{}{}{}\
                 jobEnvironments:\n\
                 - name: Client\n  dependencies: [{{ service: Wide }}]\n  \
                 variables: {{ W: \"{{{{ Service.Wide.main.port }}}}\" }}\n\
                 steps:\n{}",
                service_yaml_declining("Wide", "WITH_CONSUMERS", Some("Client")),
                service_yaml_declining("Near", "WITH_CONSUMERS", Some("Client")),
                service_yaml_declining("Far", "ANY_HOST", Some("Client")),
                step_yaml("Use", &["Near", "Far"], None),
            ),
        );
        let (code, stdout, stderr) = run_cli(&["run", &template]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        for line in [
            banner("Wide", WITH_CONSUMERS),
            banner("Near", WITH_CONSUMERS),
            banner("Far", ""),
            "\tUse Ran\n".to_string(),
        ] {
            assert!(stdout.contains(&line), "{line:?} not in stdout: {stdout}");
        }
        // The Job-wide Service is READY before the Job Environment that
        // lists it is entered.
        assert!(
            offset(&stdout, "Service 'Wide' is READY")
                < offset(&stdout, "--------- Entering Environment: Client"),
            "stdout: {stdout}"
        );
    }

    /// A `WITH_CONSUMERS` Service the run would not start is not started:
    /// one outside the `--step` selection, and an attached one whose scope
    /// is empty. An `ANY_HOST` Service still runs.
    #[test]
    fn a_with_consumers_service_the_run_does_not_start_is_not_started() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(
            &dir,
            "job.yaml",
            &format!(
                "specificationVersion: jobtemplate-2023-09\n\
                 extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                 name: J\nservices:\n{}{}steps:\n{}{}",
                service_yaml("Cache", "WITH_CONSUMERS"),
                service_yaml("Shared", "ANY_HOST"),
                step_yaml("First", &["Shared"], None),
                step_yaml("Use", &["Cache"], None),
            ),
        );
        let env = write(
            &dir,
            "env.yaml",
            &format!(
                "specificationVersion: environment-2023-09\n\
                 extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                 services:\n{}",
                service_yaml("Unused", "WITH_CONSUMERS"),
            ),
        );
        let (code, stdout, stderr) =
            run_cli(&["run", &template, "--step", "First", "--environment", &env]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("First Ran") && stdout.contains("Shared Served"),
            "stdout: {stdout}"
        );
        assert!(
            !stdout.contains("Cache Served") && !stdout.contains("Unused Served"),
            "stdout: {stdout}"
        );
    }

    /// A Service whose scope is some Steps starts only when a selected Step
    /// of its scope runs a Task: not for a `--tasks '[]'` selection, which
    /// runs none; with one Task, it starts before the Task.
    #[test]
    fn a_step_scoped_with_consumers_service_starts_only_when_a_task_runs() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(
            &dir,
            "job.yaml",
            &format!(
                "specificationVersion: jobtemplate-2023-09\n\
                 extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                 name: J\nservices:\n{}steps:\n\
                 - name: S\n  dependencies: [{{ service: Svc }}]\n  \
                 parameterSpace: {{ taskParameterDefinitions: [{{ name: N, type: INT, range: [1] }}] }}\n  \
                 script: {{ actions: {{ onRun: {{ command: python, args: [\"-c\", \"print('S Ran')\"] }} }} }}\n",
                service_yaml("Svc", "WITH_CONSUMERS"),
            ),
        );
        let (code, stdout, stderr) = run_cli(&["run", &template, "--step", "S", "--tasks", "[]"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout
                .contains("Not starting Service 'Svc' for Step 'S': no Task of this Step will run")
                && !stdout.contains("Svc Served"),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) =
            run_cli(&["run", &template, "--step", "S", "--tasks", r#"[{"N": 1}]"#]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            offset(&stdout, &banner("Svc", WITH_CONSUMERS))
                < offset(&stdout, "Service 'Svc' is READY")
                && offset(&stdout, "Service 'Svc' is READY") < offset(&stdout, "\tS Ran"),
            "stdout: {stdout}"
        );
    }

    /// A Service whose scope is every Step starts only when a selected Step
    /// runs a Task: not for a `--tasks '[]'` selection; with one Task, it
    /// is READY before the Job Environment that lists it is entered.
    #[test]
    fn a_job_wide_with_consumers_service_starts_only_when_a_task_runs() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(
            &dir,
            "job.yaml",
            &format!(
                "specificationVersion: jobtemplate-2023-09\n\
                 extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                 name: J\nservices:\n{}\
                 jobEnvironments:\n\
                 - name: Client\n  dependencies: [{{ service: Wide }}]\n  \
                 script: {{ actions: {{ onEnter: {{ command: python, args: [\"-c\", \"print()\"] }} }} }}\n\
                 steps:\n\
                 - name: S\n  \
                 parameterSpace: {{ taskParameterDefinitions: [{{ name: N, type: INT, range: [1] }}] }}\n  \
                 script: {{ actions: {{ onRun: {{ command: python, args: [\"-c\", \"print('S Ran')\"] }} }} }}\n",
                service_yaml_declining("Wide", "WITH_CONSUMERS", Some("Client")),
            ),
        );
        let (code, stdout, stderr) = run_cli(&["run", &template, "--step", "S", "--tasks", "[]"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            !stdout.contains("S Ran") && !stdout.contains("Wide Served"),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) =
            run_cli(&["run", &template, "--step", "S", "--tasks", r#"[{"N": 1}]"#]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            offset(&stdout, &banner("Wide", WITH_CONSUMERS))
                < offset(&stdout, "Service 'Wide' is READY")
                && offset(&stdout, "Service 'Wide' is READY")
                    < offset(&stdout, "--------- Entering Environment: Client")
                && offset(&stdout, "--------- Entering Environment: Client")
                    < offset(&stdout, "\tS Ran"),
            "stdout: {stdout}"
        );
    }

    /// Attached `WITH_CONSUMERS` Services run, each named with its document
    /// and its placement: two attached templates, each with six
    /// `WITH_CONSUMERS` Services that its `BY_DEFAULT` Environment lists.
    #[test]
    fn attached_with_consumers_services_run_named_with_their_documents() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(
            &dir,
            "job.yaml",
            "specificationVersion: jobtemplate-2023-09\nname: J\nsteps:\n\
             - name: S\n  script: { actions: { onRun: { command: python, args: [\"-c\", \"print('S Ran')\"] } } }\n",
        );
        let attached = |file: &str, prefix: &str, n: usize| {
            let services: String = (0..n)
                .map(|i| {
                    service_yaml_declining(
                        &format!("{prefix}{i}"),
                        "WITH_CONSUMERS",
                        Some("Client"),
                    )
                })
                .collect();
            let deps: Vec<String> = (0..n)
                .map(|i| format!("{{ service: {prefix}{i} }}"))
                .collect();
            write(
                &dir,
                file,
                &format!(
                    "specificationVersion: environment-2023-09\n\
                     extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                     environment:\n  name: Client\n  activation: BY_DEFAULT\n  \
                     dependencies: [{}]\n  \
                     script: {{ actions: {{ onEnter: {{ command: python, args: [\"-c\", \"print()\"] }} }} }}\n\
                     services:\n{services}",
                    deps.join(", ")
                ),
            )
        };
        let first = attached("a.yaml", "A", 6);
        let second = attached("b.yaml", "B", 6);
        let (code, stdout, stderr) = run_cli(&[
            "run",
            &template,
            "--environment",
            &first,
            "--environment",
            &second,
        ]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        for (prefix, file) in [("A", "a.yaml"), ("B", "b.yaml")] {
            for i in 0..6 {
                let start = format!("--------- Starting Service: {prefix}{i} (from ");
                let line = stdout[offset(&stdout, &start)..].lines().next().unwrap();
                assert!(
                    line.ends_with(&format!("{file}){WITH_CONSUMERS}")),
                    "{line:?}\nstdout: {stdout}"
                );
            }
        }
        assert!(stdout.contains("\tS Ran\n"), "stdout: {stdout}");
    }

    /// An attached `WITH_CONSUMERS` Service runs for the Step that requests
    /// its client Environment, which lists it, and is named with its
    /// document.
    #[test]
    fn an_attached_with_consumers_service_runs_for_the_step_that_requests_its_client() {
        let dir = tempfile::TempDir::new().unwrap();
        let template = write(
            &dir,
            "job.yaml",
            "specificationVersion: jobtemplate-2023-09\n\
             extensions: [ENV_PARAMS, EXPR]\n\
             name: J\n\
             steps:\n\
             - name: Use\n  dependencies: [{ environment: CacheClient }]\n  \
             script: { actions: { onRun: { command: python, args: [\"-c\", \"print('Use Ran')\"] } } }\n",
        );
        let env = write(
            &dir,
            "env.yaml",
            &format!(
                "specificationVersion: environment-2023-09\n\
                 extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]\n\
                 services:\n{}\
                 environment:\n  name: CacheClient\n  activation: ON_REQUEST\n  \
                 dependencies: [{{ service: NodeCache }}]\n  \
                 variables: {{ C: \"{{{{ Service.NodeCache.main.port }}}}\" }}\n",
                service_yaml("NodeCache", "WITH_CONSUMERS"),
            ),
        );
        let (code, stdout, stderr) = run_cli(&["run", &template, "--environment", &env]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let start = "--------- Starting Service: NodeCache (from ";
        let line = stdout[offset(&stdout, start)..].lines().next().unwrap();
        assert!(
            line.ends_with(&format!("env.yaml){WITH_CONSUMERS}")),
            "{line:?}\nstdout: {stdout}"
        );
        assert!(
            offset(&stdout, "env.yaml) is READY") < offset(&stdout, "\tUse Ran"),
            "stdout: {stdout}"
        );
    }

    // ------------------------------------------------------------------
    // What one host can show (plan for form B's runtime, part 3, items 1
    // to 7).
    // ------------------------------------------------------------------

    /// A Job whose Service `Svc`, with `placement`, has the scope Steps A
    /// (two Tasks) and B; Step First runs before them and Step Last after,
    /// neither in the scope.
    fn lifecycle_job(placement: &str) -> String {
        r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
services:
- name: Svc
  placement: @PLACEMENT
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  script:
    actions:
      onRun: { command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }
steps:
- name: First
  script: { actions: { onRun: { command: python, args: ["-c", "print('First Ran')"] } } }
- name: A
  dependencies: [{ service: Svc }, { dependsOn: First }]
  parameterSpace: { taskParameterDefinitions: [{ name: N, type: INT, range: [1, 2] }] }
  script: { actions: { onRun: { command: python, args: ["-c", "print('A Ran {{ Task.Param.N }}')"] } } }
- name: B
  dependencies: [{ service: Svc }, { dependsOn: A }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('B Ran')"] } } }
- name: Last
  dependencies: [{ dependsOn: B }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('Last Ran')"] } } }
"#
        .replace("@PLACEMENT", placement)
    }

    /// Item 1: the host instance starts before the first Task of its scope,
    /// once the Step before the scope has run, and stops after the scope's
    /// last Task, before the Step after the scope.
    #[test]
    fn the_host_instance_starts_before_the_scope_s_first_task_and_stops_after_its_last() {
        let (code, stdout, stderr) = run_job(&lifecycle_job("WITH_CONSUMERS"), &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let order = [
            "\tFirst Ran\n".to_string(),
            banner("Svc", WITH_CONSUMERS),
            "Service 'Svc' is READY: up".to_string(),
            "\tA Ran 1\n".to_string(),
            "\tA Ran 2\n".to_string(),
            "\tB Ran\n".to_string(),
            "--------- Stopping Service: Svc\n".to_string(),
            "\tLast Ran\n".to_string(),
        ];
        let offsets: Vec<usize> = order.iter().map(|n| offset(&stdout, n)).collect();
        assert!(
            offsets.windows(2).all(|w| w[0] < w[1]),
            "{order:?} out of order in stdout:\n{stdout}"
        );
        assert_eq!(
            stdout.matches("--------- Starting Service: Svc").count(),
            1,
            "stdout: {stdout}"
        );
    }

    /// `stdout` with what differs from run to run removed: each line's
    /// timestamp, the port numbers, and the lines that name a working
    /// directory or the run's duration.
    fn normalized_lifecycle(stdout: &str) -> Vec<String> {
        stdout
            .lines()
            .map(|line| line.split_once('\t').map_or(line, |(_, rest)| rest))
            .filter(|line| !line.contains("working directory") && !line.starts_with("Duration:"))
            .map(|line| {
                let mut out = String::new();
                let mut rest = line;
                while let Some(at) = rest.find("127.0.0.1:") {
                    let (head, tail) = rest.split_at(at + "127.0.0.1:".len());
                    out.push_str(head);
                    out.push_str("<port>");
                    rest = tail.trim_start_matches(|c: char| c.is_ascii_digit());
                }
                out.push_str(rest);
                out
            })
            .collect()
    }

    /// One template run under both placements logs the same lifecycle
    /// lines, apart from the `WITH_CONSUMERS` banner's placement: on one
    /// host, a `WITH_CONSUMERS` Service behaves as an `ANY_HOST` one on
    /// loopback. Neither run is wrapped, so neither logs the loopback line.
    #[test]
    fn one_template_logs_the_same_lifecycle_under_both_placements_apart_from_the_banner() {
        let (code, any_host, stderr) = run_job(&lifecycle_job("ANY_HOST"), &[]);
        assert_eq!(code, 0, "stdout: {any_host}\nstderr: {stderr}");
        let (code, with_consumers, stderr) = run_job(&lifecycle_job("WITH_CONSUMERS"), &[]);
        assert_eq!(code, 0, "stdout: {with_consumers}\nstderr: {stderr}");
        assert!(any_host.contains(&banner("Svc", "")), "stdout: {any_host}");
        assert_eq!(
            with_consumers.matches(WITH_CONSUMERS).count(),
            1,
            "stdout: {with_consumers}"
        );
        assert!(
            !with_consumers.contains("its connectAddress is"),
            "stdout: {with_consumers}"
        );
        let with_consumers = with_consumers.replace(WITH_CONSUMERS, "");
        assert_eq!(
            normalized_lifecycle(&any_host),
            normalized_lifecycle(&with_consumers)
        );
    }

    /// Item 2: the host instance's Service Session enters the Environment
    /// it requests with its own values while the Step's Sessions enter the
    /// same Environment with theirs.
    #[test]
    fn its_service_session_enters_its_own_requested_environment_with_its_own_values() {
        let yaml = r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Container
  activation: ON_REQUEST
  envParameterDefinitions: [{ name: Image, type: STRING }]
  script:
    actions:
      onEnter: { command: python, args: ["-c", "print('Entered {{ Env.Param.Image }}')"] }
services:
- name: Detector
  placement: WITH_CONSUMERS
  dependencies: [{ environment: Container, parameters: { Image: "detector:2.1" } }]
  restartPolicy: { maxRestarts: 2, completedTasks: KEEP }
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  script:
    actions:
      onRun: { command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }
steps:
- name: Render
  dependencies: [{ service: Detector }, { environment: Container, parameters: { Image: "render:5" } }]
  script: { actions: { onRun: { command: python, args: ["-c", "print('Render Ran')"] } } }
"#;
        let (code, stdout, stderr) = run_job(yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let service_entered = offset(&stdout, "\t[Service Detector] Entered detector:2.1\n");
        let step_entered = offset(&stdout, "\tEntered render:5\n");
        assert!(
            service_entered < offset(&stdout, "Service 'Detector' is READY")
                && offset(&stdout, "Service 'Detector' is READY") < step_entered
                && step_entered < offset(&stdout, "\tRender Ran\n"),
            "stdout: {stdout}"
        );
        assert!(
            !stdout.contains("[Service Detector] Entered render:5")
                && !stdout.contains("\tEntered detector:2.1"),
            "stdout: {stdout}"
        );
        // Container wraps nothing, so no line says the address is loopback
        // under a wrapper.
        assert!(
            !stdout.contains("its connectAddress is"),
            "stdout: {stdout}"
        );
    }

    /// Item 3 and HJAR item 5: under `RERUN`, a failure of the host
    /// instance returns the completed Tasks of its scope (on one host, all
    /// of them) and the Step that depends on a returned Step, which is not
    /// in the scope. Svc's first launch exits while Step B runs; A and C
    /// have completed, so A, C and B each run twice.
    #[test]
    fn rerun_returns_the_scope_s_completed_tasks_and_a_step_that_depends_on_them() {
        let dir = tempfile::TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let yaml = r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
parameterDefinitions: [{ name: TraceFile, type: STRING }]
services:
- name: Svc
  placement: WITH_CONSUMERS
  ports: [{ name: main }]
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: 1, completedTasks: RERUN }
  script:
    actions:
      onRun:
        command: python
        args: ["{{ Service.File.Serve }}", "{{ Param.TraceFile }}"]
        cancelation: { mode: TERMINATE }
    embeddedFiles:
    - name: Serve
      type: TEXT
      data: |
        import sys, time
        trace = sys.argv[1]
        n = open(trace).read().count("svc launch") + 1
        with open(trace, "a") as f:
            f.write(f"svc launch {n}\n")
        print("openjd_service_ready: up", flush=True)
        while True:
            time.sleep(0.05)
            if n == 1 and "task B start" in open(trace).read():
                time.sleep(0.2)
                sys.exit(1)
steps:
- name: A
  dependencies: [{ service: Svc }]
  script: { actions: { onRun: { command: python, args: ["-c", "open(r'{{ Param.TraceFile }}', 'a').write('task A start\\n')"] } } }
- name: C
  dependencies: [{ dependsOn: A }]
  script: { actions: { onRun: { command: python, args: ["-c", "open(r'{{ Param.TraceFile }}', 'a').write('task C start\\n')"] } } }
- name: B
  dependencies: [{ service: Svc }, { dependsOn: C }]
  script: { actions: { onRun: { command: python, args: ["-c", "import time; t = r'{{ Param.TraceFile }}'; open(t, 'a').write('task B start\\n'); time.sleep(1.0); open(t, 'a').write('task B done\\n')"] } } }
"#;
        let (code, stdout, stderr) =
            run_job(yaml, &["-p", &format!("TraceFile={}", trace.display())]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let lines: Vec<String> = std::fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let count = |s: &str| lines.iter().filter(|l| *l == s).count();
        assert_eq!(
            (
                count("task A start"),
                count("task C start"),
                count("task B start"),
                count("svc launch 1") + count("svc launch 2")
            ),
            (2, 2, 2, 2),
            "{lines:?}\nstdout: {stdout}"
        );
        assert!(stdout.contains(&banner("Svc", WITH_CONSUMERS)), "{stdout}");
    }

    /// Item 4 and HJAR item 3: a Task reaches the host instance's process
    /// at its `connectAddress` and `port`.
    #[test]
    fn a_task_reaches_the_host_instance_at_its_connect_address() {
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
services:
- name: Detector
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{serve}"] }} }} }}
steps:
- name: Render
  dependencies: [{{ service: Detector }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{fetch}; print('Render got ' + r)"] }} }} }}
"#,
            serve = serve(
                &svc("Detector", "bindAddress"),
                &svc("Detector", "port"),
                "detector says hi"
            ),
            fetch = fetch(
                "r",
                &svc("Detector", "connectAddress"),
                &svc("Detector", "port")
            ),
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("\tRender got detector says hi\n"),
            "stdout: {stdout}"
        );
    }

    /// Item 5 and HJAR item 8: a `WITH_CONSUMERS` Service reaches, from its
    /// own Service Session, a `WITH_CONSUMERS` Service and an `ANY_HOST`
    /// one that it lists, at their endpoints.
    #[test]
    fn a_with_consumers_service_reaches_the_services_it_lists() {
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
services:
- name: Store
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{store}"] }} }} }}
- name: Base
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{base}"] }} }} }}
- name: Top
  placement: WITH_CONSUMERS
  dependencies: [{{ service: Base }}, {{ service: Store }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{fetch_base}; {fetch_store}; print('Top got ' + b + ' and ' + s, flush=True); print('openjd_service_ready: up', flush=True); import time; time.sleep(600)"] }} }} }}
steps:
- name: Use
  dependencies: [{{ service: Top }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('Use Ran')"] }} }} }}
"#,
            store = serve(
                &svc("Store", "bindAddress"),
                &svc("Store", "port"),
                "store says hi"
            ),
            base = serve(
                &svc("Base", "bindAddress"),
                &svc("Base", "port"),
                "base says hi"
            ),
            fetch_base = fetch("b", &svc("Base", "connectAddress"), &svc("Base", "port")),
            fetch_store = fetch("s", &svc("Store", "connectAddress"), &svc("Store", "port")),
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("\t[Service Top] Top got base says hi and store says hi\n"),
            "stdout: {stdout}"
        );
        for name in ["Base", "Top"] {
            assert!(
                stdout.contains(&banner(name, WITH_CONSUMERS)),
                "stdout: {stdout}"
            );
        }
        assert!(stdout.contains(&banner("Store", "")), "stdout: {stdout}");
        assert!(stdout.contains("\tUse Ran\n"), "stdout: {stdout}");
    }

    /// Item 6: a Step lists a `WITH_CONSUMERS` and an `ANY_HOST` Service
    /// and enters a Step Environment with a form A daemon; its Task
    /// reaches all three.
    #[test]
    fn a_step_reaches_both_placements_and_a_daemon_of_its_step_environment() {
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_DAEMON, ENV_PARAMS, EXPR]
name: J
services:
- name: Central
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{central}"] }} }} }}
- name: Local
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{local}"] }} }} }}
steps:
- name: Step1
  dependencies: [{{ service: Central }}, {{ service: Local }}]
  stepEnvironments:
  - name: Helper
    ports: [{{ name: main }}]
    variables: {{ HELPER_PORT: "{{{{ Env.Port.main }}}}" }}
    healthCheck: {{ type: TCP_CONNECT }}
    script: {{ actions: {{ onDaemonRun: {{ command: python, args: ["-c", "{helper}"] }} }} }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import os; {fetch_helper}; {fetch_central}; {fetch_local}; print('Step1 got ' + h + ', ' + c + ', ' + l)"] }} }} }}
"#,
            central = serve(
                &svc("Central", "bindAddress"),
                &svc("Central", "port"),
                "central"
            ),
            local = serve(&svc("Local", "bindAddress"), &svc("Local", "port"), "local"),
            helper = serve("127.0.0.1", "{{ Env.Port.main }}", "helper"),
            fetch_helper = fetch("h", "127.0.0.1", "int(os.environ['HELPER_PORT'])"),
            fetch_central = fetch(
                "c",
                &svc("Central", "connectAddress"),
                &svc("Central", "port")
            ),
            fetch_local = fetch("l", &svc("Local", "connectAddress"), &svc("Local", "port")),
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("\tStep1 got helper, central, local\n"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains(&banner("Local", WITH_CONSUMERS))
                && stdout.contains(&banner("Central", "")),
            "stdout: {stdout}"
        );
    }

    /// Item 7 and HJAR item 2: a Job Environment that lists a
    /// `WITH_CONSUMERS` Service is entered only once the Service is READY.
    /// Detector listens only after a second, so a Client entered before
    /// READY could not connect.
    #[test]
    fn a_job_environment_that_lists_it_is_entered_only_once_it_is_ready() {
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Client
  dependencies: [{{ service: Detector }}]
  script: {{ actions: {{ onEnter: {{ command: python, args: ["-c", "{fetch}; print('Client got ' + r)"] }} }} }}
services:
- name: Detector
  placement: WITH_CONSUMERS
  dependencies: [{{ environment: Client, enableIf: false }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; time.sleep(1); {serve}"] }} }} }}
steps:
- name: Step1
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('Step1 Ran')"] }} }} }}
"#,
            serve = serve(
                &svc("Detector", "bindAddress"),
                &svc("Detector", "port"),
                "detector says hi"
            ),
            fetch = fetch(
                "r",
                &svc("Detector", "connectAddress"),
                &svc("Detector", "port")
            ),
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let ready = offset(&stdout, "Service 'Detector' is READY");
        let entering = offset(&stdout, "--------- Entering Environment: Client\n");
        let got = offset(&stdout, "\tClient got detector says hi\n");
        assert!(
            ready < entering && entering < got && got < offset(&stdout, "\tStep1 Ran\n"),
            "stdout: {stdout}"
        );
    }

    /// HJAR item 7 case 3: the host instance's relaunch count is kept for
    /// the life of the Job, across a stop because its scope completed and
    /// a start again when a `RERUN` returns its Step. The `ANY_HOST`
    /// template `service_relaunch_count_carried_across_scope_completion.yaml`,
    /// with both Services placed with their consumers: S uses its one
    /// relaunch while A runs, stops when A completes, and is started again
    /// when R's `RERUN` returns A; that start fails, and S, with no relaunch
    /// left, is FAILED rather than relaunched.
    #[test]
    fn the_relaunch_count_is_carried_across_a_scope_stop_and_a_rerun_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let trace = dir.path().join("trace.txt");
        std::fs::write(&trace, "").unwrap();
        let mut yaml = std::fs::read_to_string(
            templates_dir().join("service_relaunch_count_carried_across_scope_completion.yaml"),
        )
        .unwrap();
        for (from, to) in [
            (
                "extensions: [SERVICE, ENV_PARAMS, EXPR]",
                "extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]",
            ),
            (
                "  - name: S\n    ports:",
                "  - name: S\n    placement: WITH_CONSUMERS\n    ports:",
            ),
            (
                "  - name: R\n    ports:",
                "  - name: R\n    placement: WITH_CONSUMERS\n    ports:",
            ),
        ] {
            assert_eq!(yaml.matches(from).count(), 1, "{from:?}");
            yaml = yaml.replace(from, to);
        }
        let (code, stdout, stderr) =
            run_job(&yaml, &["-p", &format!("TraceFile={}", trace.display())]);
        assert_ne!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stdout.contains(
                "Service 'S' (scope: Step A) is FAILED: failed to start: Service 'S' onEnter \
                 failed: exit code: 4; 1 of 1 relaunch(es) used (restartPolicy.maxRestarts)"
            ),
            "{stdout}"
        );
        assert!(
            !stdout.contains("Relaunching Service 'S' in a new Service Session"),
            "{stdout}"
        );
        assert!(
            stdout.matches(&banner("S", WITH_CONSUMERS)).count() >= 2,
            "{stdout}"
        );
        let lines: Vec<String> = std::fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            lines.iter().filter(|l| *l == "task A start").count(),
            1,
            "{lines:?}"
        );
    }

    // ------------------------------------------------------------------
    // The loopback address under a wrapper (How Jobs Are Run "Services
    // placed with their consumers" item 3).
    // ------------------------------------------------------------------

    /// The loopback line of Service `name` with scope text `scope`, whose
    /// lists of wrapping Environments read `lists`, to its end of line.
    fn loopback_line(name: &str, scope: &str, lists: &str) -> String {
        format!(
            "\tService '{name}' (scope: {scope}): its connectAddress is this host's loopback \
             address, as for an ANY_HOST Service, although a wrapping Environment may be \
             entered: {lists}. A wrapper that runs actions in a network namespace of their own \
             does not reach it.\n"
        )
    }

    /// The `onWrap*` hook `name`, which runs the wrapped action.
    fn forwarding_hook(name: &str) -> String {
        format!(
            "        {name}:\n          command: python\n          args: [\"-c\", \"import subprocess, sys; \
             print('{name} wraps', flush=True); sys.exit(subprocess.run(sys.argv[1:]).returncode)\", \
             \"{{{{WrappedAction.Command}}}}\", \"{{{{WrappedAction.Args}}}}\"]\n"
        )
    }

    /// A consumer's wrapping Step Environment: the Service's
    /// `connectAddress` is still loopback, and one line names the Service
    /// and the wrapping Environment, with the Step that enters it.
    #[test]
    fn a_wrapped_consumer_gets_loopback_and_a_line_naming_the_wrapper() {
        let hooks: String = ["onWrapEnvEnter", "onWrapEnvExit", "onWrapTaskRun"]
            .iter()
            .map(|h| forwarding_hook(h))
            .collect();
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]
name: J
services:
- name: Detector
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{serve}"] }} }} }}
steps:
- name: Render
  dependencies: [{{ service: Detector }}]
  stepEnvironments:
  - name: Sandbox
    script:
      actions:
{hooks}  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{fetch}; print('Render got ' + r + ' at {address}')"] }} }} }}
"#,
            serve = serve(
                &svc("Detector", "bindAddress"),
                &svc("Detector", "port"),
                "detector says hi"
            ),
            fetch = fetch(
                "r",
                &svc("Detector", "connectAddress"),
                &svc("Detector", "port")
            ),
            address = svc("Detector", "connectAddress"),
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let line = &loopback_line(
            "Detector",
            "Step Render",
            "the Sessions of the Steps of its scope enter 'Sandbox' of Step 'Render'",
        );
        assert_eq!(stdout.matches(line.as_str()).count(), 1, "stdout: {stdout}");
        assert!(
            offset(
                &stdout,
                "Service 'Detector' (scope: Step Render) endpoints:"
            ) < offset(&stdout, line),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("onWrapTaskRun wraps")
                && stdout.contains("\tRender got detector says hi at 127.0.0.1\n"),
            "stdout: {stdout}"
        );
    }

    /// A wrapping Job Environment that two Steps of the scope enter is named
    /// once, and a wrapping Step Environment of a Step outside the scope is
    /// not named. The Job Environment is `ON_REQUEST` and the Service does
    /// not request it, so its own Session is not wrapped.
    #[test]
    fn the_line_names_each_consumer_wrapper_once_and_only_those_of_the_scope() {
        let hooks: String = ["onWrapEnvEnter", "onWrapEnvExit", "onWrapTaskRun"]
            .iter()
            .map(|h| forwarding_hook(h))
            .collect();
        let step_hooks = hooks.replace("        ", "          ");
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Shell
  activation: ON_REQUEST
  script:
    actions:
{hooks}services:
- name: Detector
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
steps:
- name: A
  dependencies: [{{ service: Detector }}, {{ environment: Shell }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('A Ran')"] }} }} }}
- name: B
  dependencies: [{{ service: Detector }}, {{ environment: Shell }}, {{ dependsOn: A }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('B Ran')"] }} }} }}
- name: Other
  dependencies: [{{ dependsOn: B }}]
  stepEnvironments:
  - name: Elsewhere
    script:
      actions:
{step_hooks}  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('Other Ran')"] }} }} }}
"#
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let line = &loopback_line(
            "Detector",
            "Steps A, B",
            "the Sessions of the Steps of its scope enter 'Shell'",
        );
        assert_eq!(stdout.matches(line.as_str()).count(), 1, "stdout: {stdout}");
        assert!(
            stdout.contains("\tA Ran\n")
                && stdout.contains("\tB Ran\n")
                && stdout.contains("\tOther Ran\n"),
            "stdout: {stdout}"
        );
    }

    /// All three lists, with an attached wrapper: an attached `ON_REQUEST`
    /// Environment `Box` with every wrap hook is requested by Detector's own
    /// Service Session, by Step Render, and by Up, a `WITH_CONSUMERS`
    /// Service that depends on Detector. Up reaches Detector from inside
    /// `Box`. Detector's line names `Box` with its document on each side,
    /// the dependent's as `of Service 'Up'`.
    #[test]
    fn the_line_names_the_service_s_steps_and_its_dependents_wrappers_with_their_documents() {
        let dir = tempfile::TempDir::new().unwrap();
        let hooks: String = [
            "onWrapEnvEnter",
            "onWrapEnvExit",
            "onWrapTaskRun",
            "onWrapServiceEnter",
            "onWrapServiceRun",
            "onWrapServiceHealthCheck",
            "onWrapServiceExit",
        ]
        .iter()
        .map(|h| forwarding_hook(h).replace("        ", "      "))
        .collect();
        let env = write(
            &dir,
            "box.yaml",
            &format!(
                "specificationVersion: environment-2023-09\n\
                 extensions: [SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]\n\
                 environment:\n  name: Box\n  activation: ON_REQUEST\n  script:\n    actions:\n{}",
                hooks
                    .replace("\n      ", "\n        ")
                    .replacen("      on", "        on", 1)
            ),
        );
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
name: J
services:
- name: Detector
  placement: WITH_CONSUMERS
  dependencies: [{{ environment: Box }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{serve}"] }} }} }}
- name: Up
  placement: WITH_CONSUMERS
  dependencies: [{{ service: Detector }}, {{ environment: Box }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{fetch}; print('Up got ' + r, flush=True); print('openjd_service_ready: up', flush=True); import time; time.sleep(600)"] }} }} }}
steps:
- name: Render
  dependencies: [{{ service: Up }}, {{ environment: Box }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('Render Ran')"] }} }} }}
"#,
            serve = serve(
                &svc("Detector", "bindAddress"),
                &svc("Detector", "port"),
                "detector says hi"
            ),
            fetch = fetch(
                "r",
                &svc("Detector", "connectAddress"),
                &svc("Detector", "port")
            ),
        );
        let template = write(&dir, "job.yaml", &yaml);
        let (code, stdout, stderr) = run_cli(&["run", &template, "--environment", &env]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let boxed = format!("'Box' (from {env})");
        let detector = loopback_line(
            "Detector",
            "Step Render",
            &format!(
                "its Service Session enters {boxed}; the Sessions of the Steps of its scope \
                 enter {boxed}; the Service Sessions of the Services that depend on it enter \
                 {boxed} of Service 'Up'"
            ),
        );
        assert_eq!(
            stdout.matches(detector.as_str()).count(),
            1,
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("\t[Service Up] Up got detector says hi\n")
                && stdout.contains("onWrapServiceRun wraps")
                && stdout.contains("\tRender Ran\n"),
            "stdout: {stdout}"
        );
    }

    /// A dependent counts when it reaches the Service through a Job
    /// Environment it enters, and only a dependent counts: Up lists only
    /// `E`, a Job Environment that lists Detector, and enters the wrapper
    /// `Box`; Other enters `Box` too but does not depend on Detector. Up
    /// reaches Detector from inside `Box`. Detector's line names `Box` of
    /// Service 'Up' and nothing of Other.
    #[test]
    fn the_line_names_a_dependent_through_a_job_environment_and_no_other_service() {
        let hooks: String = [
            "onWrapEnvEnter",
            "onWrapEnvExit",
            "onWrapServiceEnter",
            "onWrapServiceRun",
            "onWrapServiceHealthCheck",
            "onWrapServiceExit",
        ]
        .iter()
        .map(|h| forwarding_hook(h))
        .collect();
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Box
  activation: ON_REQUEST
  script:
    actions:
{hooks}- name: E
  activation: ON_REQUEST
  dependencies: [{{ service: Detector }}]
  variables: {{ DETECTOR: "{address}:{port}" }}
services:
- name: Detector
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "{serve}"] }} }} }}
- name: Up
  placement: WITH_CONSUMERS
  dependencies: [{{ environment: Box }}, {{ environment: E }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import os, socket; h, p = os.environ['DETECTOR'].split(':'); r = socket.create_connection((h, int(p))).recv(100).decode(); print('Up got ' + r, flush=True); print('openjd_service_ready: up', flush=True); import time; time.sleep(600)"] }} }} }}
- name: Other
  placement: WITH_CONSUMERS
  dependencies: [{{ environment: Box }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
steps:
- name: Render
  dependencies: [{{ service: Up }}, {{ service: Other }}, {{ service: Detector }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('Render Ran')"] }} }} }}
"#,
            serve = serve(
                &svc("Detector", "bindAddress"),
                &svc("Detector", "port"),
                "detector says hi"
            ),
            address = svc("Detector", "connectAddress"),
            port = svc("Detector", "port"),
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let detector = loopback_line(
            "Detector",
            "Step Render",
            "the Service Sessions of the Services that depend on it enter 'Box' of Service 'Up'",
        );
        assert_eq!(
            stdout.matches(detector.as_str()).count(),
            1,
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("\t[Service Up] Up got detector says hi\n")
                && stdout.contains("\tRender Ran\n"),
            "stdout: {stdout}"
        );
    }

    /// An attached dependent is named with its document: an attached
    /// template `att.yaml` declares the `WITH_CONSUMERS` Services Detector
    /// and Up, which lists Detector and requests the `ON_REQUEST` wrapper
    /// `Box` of the attached `box.yaml`; a Step requests Up's client
    /// Environment. Detector's line names `'Box' (from box.yaml) of Service
    /// 'Up' (from att.yaml)`.
    #[test]
    fn the_line_names_an_attached_dependent_with_its_document() {
        let dir = tempfile::TempDir::new().unwrap();
        let hooks: String = [
            "onWrapEnvEnter",
            "onWrapEnvExit",
            "onWrapServiceEnter",
            "onWrapServiceRun",
            "onWrapServiceHealthCheck",
            "onWrapServiceExit",
        ]
        .iter()
        .map(|h| forwarding_hook(h).replace("        ", "      "))
        .collect();
        let boxed = write(
            &dir,
            "box.yaml",
            &format!(
                "specificationVersion: environment-2023-09\n\
                 extensions: [SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]\n\
                 environment:\n  name: Box\n  activation: ON_REQUEST\n  script:\n    actions:\n{}",
                hooks
                    .replace("\n      ", "\n        ")
                    .replacen("      on", "        on", 1)
            ),
        );
        let attached = write(
            &dir,
            "att.yaml",
            &format!(
                r#"specificationVersion: environment-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]
services:
- name: Detector
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
- name: Up
  placement: WITH_CONSUMERS
  dependencies: [{{ service: Detector }}, {{ environment: Box, required: false }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('Up sees {address}', flush=True); print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
environment:
  name: UpClient
  activation: ON_REQUEST
  dependencies: [{{ service: Up }}]
  variables: {{ U: "{{{{ Service.Up.main.port }}}}" }}
"#,
                address = svc("Detector", "connectAddress"),
            ),
        );
        let template = write(
            &dir,
            "job.yaml",
            "specificationVersion: jobtemplate-2023-09\n\
             extensions: [ENV_PARAMS, EXPR]\n\
             name: J\n\
             steps:\n\
             - name: Use\n  dependencies: [{ environment: UpClient }]\n  \
             script: { actions: { onRun: { command: python, args: [\"-c\", \"print('Use Ran')\"] } } }\n",
        );
        let (code, stdout, stderr) = run_cli(&[
            "run",
            &template,
            "--environment",
            &boxed,
            "--environment",
            &attached,
        ]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let expected = format!(
            "\tService 'Detector' (from {attached}) (scope: every Step): its connectAddress is \
             this host's loopback address, as for an ANY_HOST Service, although a wrapping \
             Environment may be entered: the Service Sessions of the Services that depend on it \
             enter 'Box' (from {boxed}) of Service 'Up' (from {attached}). A wrapper that runs \
             actions in a network namespace of their own does not reach it.\n"
        );
        assert_eq!(
            stdout.matches(expected.as_str()).count(),
            1,
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains("[Service Up (from ") && stdout.contains("\tUse Ran\n"),
            "stdout: {stdout}"
        );
    }

    /// A dependent counts only when the run may start it: Up depends on
    /// Detector and enters the wrapper `Box`, and only Step B lists Up.
    /// With `--step A`, Up's scope holds no selected Step, and Detector logs
    /// no line; with the whole Job it names `Box` of Service 'Up'.
    #[test]
    fn the_line_counts_only_the_dependents_the_run_may_start() {
        let hooks: String = [
            "onWrapEnvEnter",
            "onWrapEnvExit",
            "onWrapServiceEnter",
            "onWrapServiceRun",
            "onWrapServiceHealthCheck",
            "onWrapServiceExit",
        ]
        .iter()
        .map(|h| forwarding_hook(h))
        .collect();
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Box
  activation: ON_REQUEST
  script:
    actions:
{hooks}services:
- name: Detector
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
- name: Up
  placement: WITH_CONSUMERS
  dependencies: [{{ service: Detector }}, {{ environment: Box }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
steps:
- name: A
  dependencies: [{{ service: Detector }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('A Ran')"] }} }} }}
- name: B
  dependencies: [{{ service: Up }}, {{ dependsOn: A }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('B Ran')"] }} }} }}
"#
        );
        let (code, stdout, stderr) = run_job(&yaml, &["--step", "A"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("\tA Ran\n")
                && !stdout.contains("Service 'Detector' (scope: Steps A, B): its connectAddress"),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let line = loopback_line(
            "Detector",
            "Steps A, B",
            "the Service Sessions of the Services that depend on it enter 'Box' of Service 'Up'",
        );
        assert_eq!(stdout.matches(line.as_str()).count(), 1, "stdout: {stdout}");
    }

    /// The Steps the line counts are those the run selects: with `--step A`,
    /// the wrapping Step Environment of Step B, in the scope but not
    /// selected, is not named, and no line is logged; with the whole Job it
    /// is.
    #[test]
    fn the_line_counts_only_the_steps_the_run_selects() {
        let hooks: String = ["onWrapEnvEnter", "onWrapEnvExit", "onWrapTaskRun"]
            .iter()
            .map(|h| forwarding_hook(h).replace("        ", "          "))
            .collect();
        let yaml = format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]
name: J
services:
- name: Detector
  placement: WITH_CONSUMERS
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
steps:
- name: A
  dependencies: [{{ service: Detector }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('A Ran')"] }} }} }}
- name: B
  dependencies: [{{ service: Detector }}, {{ dependsOn: A }}]
  stepEnvironments:
  - name: Sandbox
    script:
      actions:
{hooks}  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('B Ran')"] }} }} }}
"#
        );
        let (code, stdout, stderr) = run_job(&yaml, &["--step", "A"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("\tA Ran\n") && !stdout.contains("its connectAddress is"),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) = run_job(&yaml, &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let line = loopback_line(
            "Detector",
            "Steps A, B",
            "the Sessions of the Steps of its scope enter 'Sandbox' of Step 'B'",
        );
        assert_eq!(stdout.matches(line.as_str()).count(), 1, "stdout: {stdout}");
    }

    /// A Job Environment with `onWrapService*` hooks that only the
    /// Service's Session enters is named on the Service's side of the line;
    /// the same template with an `ANY_HOST` Service logs no line.
    #[test]
    fn a_wrapped_service_session_is_named_and_an_any_host_service_logs_no_line() {
        let hooks: String = [
            "onWrapEnvEnter",
            "onWrapEnvExit",
            "onWrapServiceEnter",
            "onWrapServiceRun",
            "onWrapServiceHealthCheck",
            "onWrapServiceExit",
        ]
        .iter()
        .map(|h| forwarding_hook(h))
        .collect();
        let template = |placement: &str| {
            format!(
                r#"specificationVersion: jobtemplate-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, WRAP_ACTIONS, ENV_PARAMS, EXPR]
name: J
jobEnvironments:
- name: Box
  activation: ON_REQUEST
  script:
    actions:
{hooks}services:
- name: Detector
  placement: {placement}
  dependencies: [{{ environment: Box }}]
  ports: [{{ name: main }}]
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "import time; print('openjd_service_ready: up', flush=True); time.sleep(600)"] }} }} }}
steps:
- name: Render
  dependencies: [{{ service: Detector }}]
  script: {{ actions: {{ onRun: {{ command: python, args: ["-c", "print('Render Ran')"] }} }} }}
"#
            )
        };
        let (code, stdout, stderr) = run_job(&template("WITH_CONSUMERS"), &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let line = &loopback_line(
            "Detector",
            "Step Render",
            "its Service Session enters 'Box'",
        );
        assert_eq!(stdout.matches(line.as_str()).count(), 1, "stdout: {stdout}");
        assert!(
            stdout.contains("onWrapServiceRun wraps") && stdout.contains("\tRender Ran\n"),
            "stdout: {stdout}"
        );
        let (code, stdout, stderr) = run_job(&template("ANY_HOST"), &[]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            !stdout.contains("its connectAddress is") && stdout.contains(&banner("Detector", "")),
            "stdout: {stdout}"
        );
    }

    // ------------------------------------------------------------------
    // What a `RERUN` returns, with every Service `WITH_CONSUMERS`.
    // ------------------------------------------------------------------

    /// Run the `services` CLI fixture `name` with `replacements` made, as
    /// its `services` tests do, but with `COLOCATED_SERVICE` and every
    /// Service `placement: WITH_CONSUMERS`, passing a new work directory
    /// as `Dir`. A `RERUN`'s plan is built from the same graph whatever the
    /// placement (`ServiceManager::set_rerun_graph`), so these runs are
    /// expected to return what the `ANY_HOST` ones do.
    fn run_fixture_with_consumers(
        name: &str,
        replacements: &[(&str, &str)],
    ) -> (i32, String, String) {
        let mut template = std::fs::read_to_string(templates_dir().join(name)).unwrap();
        for (from, to) in replacements {
            assert_eq!(template.matches(from).count(), 1, "{from}\n{template}");
            template = template.replace(from, to);
        }
        let from = "extensions: [SERVICE,";
        assert_eq!(template.matches(from).count(), 1, "{template}");
        template = template.replace(from, "extensions: [SERVICE, COLOCATED_SERVICE,");
        let (head, rest) = template.split_once("\nservices:\n").unwrap();
        let (services, steps) = rest.split_once("\nsteps:\n").unwrap();
        let mut placed = String::new();
        for line in services.split_inclusive('\n') {
            placed.push_str(line);
            if line.starts_with("  - name: ") {
                placed.push_str("    placement: WITH_CONSUMERS\n");
            }
        }
        let template = format!("{head}\nservices:\n{placed}\nsteps:\n{steps}");
        let dir = tempfile::TempDir::new().unwrap();
        let path = write(&dir, "job.yaml", &template);
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        run_cli(&["run", &path, "-p", &format!("Dir={}", work.display())])
    }

    /// The values after `prefix` on each line of `stdout` that has it.
    fn values_after<'a>(stdout: &'a str, prefix: &str) -> Vec<&'a str> {
        stdout
            .lines()
            .filter_map(|l| l.split_once(prefix).map(|(_, v)| v))
            .collect()
    }

    /// How Jobs Are Run "Service failure and restart" step 7 with every
    /// Service `WITH_CONSUMERS`: Service R (`RERUN`) depends on Service B
    /// (`KEEP`), which lists Step S1, which Service A's `RERUN` returns. B
    /// fails while A's `RERUN` is pending, so its relaunch is held, and R
    /// had stopped when its scope completed. The requeue returns R's scope,
    /// Step U, whatever B's state is, as the `ANY_HOST` run of the fixture
    /// does (`services::test_rerun_returns_the_scope_of_a_held_consumer_s_stopped_dependent`).
    #[test]
    fn a_rerun_returns_the_scope_of_a_held_consumer_s_stopped_dependent() {
        let (code, stdout, stderr) = run_fixture_with_consumers(
            "service_rerun_returns_scope_of_a_held_consumer_s_dependent.yaml",
            &[],
        );
        assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
        for name in ["A", "B", "R"] {
            assert!(stdout.contains(&banner(name, WITH_CONSUMERS)), "{stdout}");
        }
        for service in ["B", "R"] {
            assert_eq!(
                values_after(&stdout, &format!("[Service {service}] {service}_LAUNCH ")),
                ["1 s1runs=1", "2 s1runs=2"],
                "{stdout}"
            );
        }
        let held = offset(
            &stdout,
            "\tService 'B' (scope: Steps T, U) is not relaunched until Step 'S1' has completed \
             again: Step 'S1' it lists is being returned to the queue (relaunch 1 of 1 used); \
             it starts again in a new Service Session then\n",
        );
        let returning = offset(
            &stdout,
            "\tReturning Step(s) 'S1', 'S3', 'U' to the queue (their completed Tasks run \
             again): Service(s) with completedTasks: RERUN covering them were relaunched\n",
        );
        let s1_again = offset(&stdout, "\tS1_RAN 2\n");
        let b_again = offset(&stdout, "\t[Service B] B_LAUNCH 2 ");
        let r_again = offset(&stdout, "\t[Service R] R_LAUNCH 2 ");
        let u_again = offset(&stdout, "\tU_RAN 2\n");
        let t2 = offset(&stdout, "\tT_RAN 2\n");
        let order = [held, returning, s1_again, b_again, r_again, u_again, t2];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{stdout}");
        assert_eq!(stdout.matches("\tT_RAN 1\n").count(), 1, "{stdout}");
    }
}
