// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The order in which a daemon's exit and another event are taken when the
//! runtime falls behind (RFC 0014, Template Schemas §4.6 items 2 to 6).
//!
//! Every test here goes through the `Session` API only, so it does not
//! depend on how the runtime is built inside. The rule they assert, where
//! the specification's exact order cannot be observed, is that the runtime
//! takes an exit first once it has happened by the time the runtime acts:
//! an exit may be taken as earlier than it was, never as later.
//!
//! 1. **The ordering matrix.** A current-thread runtime is blocked with
//!    `std::thread::sleep` from 0.7 s to 1.4 s after the daemon started,
//!    so that it learns of an event X and of the daemon's exit together.
//!    - For a runtime event X (the readiness deadline, a `COMMAND` probe's
//!      success, the heartbeat deadline, the end of a later Environment's
//!      `onEnter`, which releases its daemon's launch, and the end of a
//!      Task), three cases: `x_first`, X at 1.0 s and the exit at 1.1 s;
//!      `exit_first`, the exit at 0.9 s and X at 1.0 s; `together`, both at
//!      1.0 s. The exit is taken first in each.
//!    - For a line of the daemon's output (a ready line, an `openjd_fail`
//!      line), item 4 decides instead. A line the daemon wrote before it
//!      exited, still waiting when the runtime sees the exit, is its own:
//!      an `openjd_fail` in it is honored, and a ready line counts as its
//!      having been READY for the re-entry test. That is `x_first` (the
//!      line at 1.0 s, the exit at 1.1 s) and `together` (the line, then at
//!      once the exit, at 1.0 s), which assume a runtime that reads the one
//!      waiting line, as item 4 leaves to the runtime. In `exit_first` the
//!      daemon exits at 0.9 s and a child that left its process group
//!      writes the line at 1.6 s, after the runtime has run again: output
//!      read after the exit is not honored. (A child's line written during
//!      the block, after the exit, waits in the pipe exactly as the
//!      daemon's own line would, so no runtime can tell the two apart.)
//!    - For a call (`begin_environment_exit`, `exit_environment`, the
//!      Session-wide cancel, the gate before a Task), the test's own future
//!      makes the call when a timer due at 1.0 s fires, which on the blocked
//!      runtime is at 1.4 s, after the daemon exited at 0.9 s, 1.0 s or
//!      1.1 s, and before the daemon's tasks woken in the same tick run. So
//!      each call comes after an exit the runtime has not yet acted on, and
//!      the exit is taken first. One test runs the three exit times in turn. A
//!      call made before the exit is acted on as it is made, so whether it
//!      comes first does not depend on the runtime falling behind, and it
//!      has no case here.
//!
//!    A `TCP_CONNECT` probe has no row: a probe due during the block
//!    starts to connect only once the runtime runs again, so it cannot
//!    succeed together with the exit
//!    (`test_daemons::a_tcp_probe_due_after_the_exit_is_not_started` covers
//!    a probe due after the exit).
//! 2. **Pairs of the daemon's own events** at one poll: a ready line, or a
//!    probe success, with the readiness deadline (READY wins), a heartbeat
//!    line with the heartbeat deadline (no miss), a ready line or
//!    `openjd_fail` printed at once, a failure with a restart left followed
//!    by an `openjd_fail` the daemon prints when canceled (the failure's
//!    cause is kept), and a cancel while the gate waits to re-enter an
//!    Environment.
//! 3. **A Task that ends after its daemon exited** with no restarts left
//!    fails, though the runtime was blocked across both.
//! 4. **A probe result and a heartbeat deadline** ready at the same poll as
//!    the exit, after a longer block: a probe's success waiting when the
//!    exit, or an `openjd_fail`, is taken still counts for item 4's
//!    re-entry test.
//! 5. **Floods** on both runtimes, beside `test_daemons`'s flood tests.
//!
//! The rule they test is in `specs/sessions/daemons.md` "Exit timing":
//! where the runtime can ask the kernel, an exit is taken first whenever it
//! has happened by the time the runtime acts.
#![cfg(unix)]

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use openjd_model::job::Environment;
use openjd_model::types::JobParameterValues;
use openjd_sessions::action::ActionState;
use openjd_sessions::session::{Session, SessionConfig, SessionState};
use openjd_sessions::{DaemonState, SessionError};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::test_daemons::{
    action, appears, daemon_env, fs, notify_cancel, read, session, step, task, with_actions,
    with_max_restarts, with_ports,
};

// ── Timing ──────────────────────────────────────────────────────────

/// When the runtime is blocked, in seconds after the daemon's start.
const BLOCK_FROM: f64 = 0.7;
const BLOCK_TO: f64 = 1.4;
/// When X comes due.
const X_AT: f64 = 1.0;
/// When a child writes a line after the daemon's exit, once the runtime has
/// run again.
const LATE_LINE_AT: f64 = BLOCK_TO + 0.2;

/// The three cases of the matrix.
#[derive(Clone, Copy, Debug)]
enum Order {
    XFirst,
    ExitFirst,
    Together,
}

impl Order {
    /// When the daemon exits, in seconds after its start.
    fn exit_at(self) -> f64 {
        match self {
            Order::XFirst => 1.1,
            Order::ExitFirst => 0.9,
            Order::Together => X_AT,
        }
    }
}

/// Seconds since the Unix epoch.
fn epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn time_to(t: f64) -> Duration {
    Duration::from_secs_f64((t - epoch()).max(0.0))
}

/// Wait on the runtime until the epoch time `t`.
async fn until(t: f64) {
    tokio::time::sleep(time_to(t)).await;
}

/// Block the thread, and with it a current-thread runtime, until `t`.
fn block_until(t: f64) {
    std::thread::sleep(time_to(t));
}

/// Block the runtime from `from` to `to` from a task of its own, so that a
/// call the test makes before `from` keeps running on the runtime.
fn spawn_block(from: f64, to: f64) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        until(from).await;
        block_until(to);
    })
}

/// The start time the daemon's first instance wrote to `t0`.
async fn start_time(s: &Session) -> f64 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(t) = read(s, "t0").trim().parse::<f64>() {
            return t;
        }
        assert!(Instant::now() < deadline, "the daemon never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A shell command, for an action, that sleeps until `t0 + offset`, the
/// start the daemon wrote.
fn till(offset: f64) -> String {
    format!(
        "python3 -c 'import time; t = float(open(\"t0\").read()) + {offset}; \
         time.sleep(max(0.0, t - time.time()))'"
    )
}

/// Wait until `id`'s daemon is in a state `done` accepts, for at most 10 s;
/// that state.
async fn settle(
    s: &Session,
    id: &str,
    done: impl Fn(&Option<DaemonState>) -> bool,
) -> Option<DaemonState> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = s.daemon_state(id);
        if done(&state) || Instant::now() >= deadline {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn is_failed(state: &Option<DaemonState>) -> bool {
    matches!(state, Some(DaemonState::Failed { .. }))
}

fn is_ready(state: &Option<DaemonState>) -> bool {
    matches!(state, Some(DaemonState::Ready))
}

/// The reason of a FAILED daemon, after waiting for it to fail.
/// The reason of a FAILED daemon. The state is decided when the runtime
/// sees the exit, and the reason once the lines read with the exit have
/// been taken (specs/sessions/daemons.md "State and reason"), so the reason
/// is read a moment after the state.
async fn failure_reason(s: &Session, id: &str) -> String {
    let _ = settle(s, id, is_failed).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    match s.daemon_state(id) {
        Some(DaemonState::Failed { reason }) => reason,
        other => panic!("the daemon is not FAILED: {other:?}"),
    }
}

/// The reason a Task is refused with once a daemon is FAILED.
async fn refused_reason(s: &mut Session) -> String {
    match s
        .run_task(
            "Task",
            &step("true"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
    {
        Err(SessionError::EnvironmentDaemonFailed { reason, .. }) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn lines(s: &Session, name: &str) -> usize {
    read(s, name).lines().count()
}

/// A daemon script whose first instance writes its start time to `t0` and
/// then runs `first`; a later instance runs `later`.
fn first_then(first: &str, later: &str) -> String {
    format!(
        "echo launch >> launches.txt; if [ -e first ]; then {later}; fi; touch first; \
         date +%s.%N > t0; {first}"
    )
}

/// `env` with an `onEnter` that counts the entries in `enters.txt`.
fn counting_entries(env: Environment) -> Environment {
    with_actions(env, |a| {
        a.on_enter = Some(action("echo enter >> enters.txt"));
    })
}

/// A Session whose Session-wide cancel token is `token`.
fn session_with_token(root: &TempDir, token: CancellationToken) -> Session {
    Session::with_config(SessionConfig {
        limits: Default::default(),
        session_id: "ordering".into(),
        job_parameter_values: JobParameterValues::new(),
        session_root_directory: Some(root.path().to_path_buf()),
        path_mapping_rules: None,
        retain_working_dir: false,
        callback: None,
        // Marks every process the Session starts, for the reaper
        // (`orphans`), as the Service tests' Sessions do.
        os_env_vars: Some(std::collections::HashMap::from([(
            crate::orphans::TOKEN_VAR.to_string(),
            crate::orphans::run_token().to_string(),
        )])),
        user: None,
        profile: None,
        cancel_token: Some(token),
        debug_collect_stdout: true,
        echo_openjd_directives: true,
        log_tag: None,
        sticky_bit_policy: openjd_sessions::StickyBitPolicy::Disabled,
    })
    .unwrap()
}

const READY: &str = "echo 'openjd_service_ready: up'";

/// Generate the three tests of one row of the matrix from `$row`, each
/// with its own attributes.
macro_rules! matrix_row {
    ($row:ident: $(#[$a:meta])* $x_first:ident, $(#[$b:meta])* $exit_first:ident,
     $(#[$c:meta])* $together:ident) => {
        $(#[$a])*
        #[tokio::test]
        async fn $x_first() {
            $row(Order::XFirst).await;
        }
        $(#[$b])*
        #[tokio::test]
        async fn $exit_first() {
            $row(Order::ExitFirst).await;
        }
        $(#[$c])*
        #[tokio::test]
        async fn $together() {
            $row(Order::Together).await;
        }
    };
}

/// Generate one test that runs the call row `$row` for each of the three
/// exit times in turn.
macro_rules! call_row {
    ($row:ident: $(#[$a:meta])* $test:ident) => {
        $(#[$a])*
        #[tokio::test]
        async fn $test() {
            for order in [Order::ExitFirst, Order::Together, Order::XFirst] {
                $row(order).await;
            }
        }
    };
}

// ── 1. The ordering matrix ──────────────────────────────────────────

/// X = the readiness deadline (`readinessTimeoutSeconds: 1`) of a `STDOUT`
/// daemon that is never READY, with no restarts. Exit first: the reason
/// is the exit, not the timeout.
async fn readiness_deadline(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Slow",
        &first_then(&format!("sleep {}; exit 3", order.exit_at()), "sleep 600"),
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    let reason = failure_reason(&s, &id).await;
    assert!(reason.contains("(exit code: 3)"), "{order:?}: {reason}");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

matrix_row!(readiness_deadline:
    readiness_deadline_x_first, readiness_deadline_exit_first, readiness_deadline_together);

/// X = a `COMMAND` probe's success (the first probe, launched with the
/// daemon, takes 1 s), for a daemon with no restarts. Exit first: the
/// daemon was never READY, so it is FAILED for an exit "before it was
/// READY". (Whether the success then counts for item 4's re-entry test is
/// the subject of section 4.) The probe's result comes from the check's
/// own task, which in `exit_first` ends after the daemon's exit and is
/// woken after it, so that case does not put the two events at one poll of
/// the task that decides; it is a control.
async fn command_probe_success(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_actions(
        daemon_env(
            "Cache",
            &first_then(&format!("sleep {}; exit 3", order.exit_at()), "sleep 600"),
            serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
        ),
        |a| a.on_daemon_health_check = Some(action(&format!("sleep {X_AT}"))),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    let reason = failure_reason(&s, &id).await;
    assert!(
        reason.starts_with("onDaemonRun exited before it was READY (exit code: 3)"),
        "{order:?}: {reason}"
    );
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

matrix_row!(command_probe_success:
    command_probe_success_x_first, command_probe_success_exit_first,
    command_probe_success_together);

/// X = the heartbeat deadline of a READY `STDOUT` daemon
/// (`healthIntervalSeconds: 1`, `failureThreshold: 1`), with no restarts.
/// Exit first: the reason is the exit, not a missed heartbeat.
async fn heartbeat_deadline(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Beat",
        &first_then(
            &format!("{READY}; sleep {}; exit 3", order.exit_at()),
            "sleep 600",
        ),
        serde_json::json!({ "type": "STDOUT", "healthIntervalSeconds": 1, "failureThreshold": 1 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    assert!(is_ready(&settle(&s, &id, is_ready).await), "never READY");
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    let reason = failure_reason(&s, &id).await;
    assert!(reason.contains("(exit code: 3)"), "{order:?}: {reason}");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

matrix_row!(heartbeat_deadline:
    heartbeat_deadline_x_first, heartbeat_deadline_exit_first, heartbeat_deadline_together);

/// The first instance of [`ready_line`]'s daemon: the ready line 1.0 s
/// after its start, by the daemon itself before its exit, or 1.6 s after
/// it, by a child that left the process group, once the runtime has run
/// again after the exit.
fn ready_line_daemon(order: Order) -> String {
    let body = match order {
        Order::XFirst => format!("sleep {X_AT}; {READY}; sleep 0.1; exit 3"),
        Order::ExitFirst => format!(
            "setsid sh -c \"sleep {LATE_LINE_AT}; echo 'openjd_service_ready: late'\" & sleep 0.9; exit 3"
        ),
        Order::Together => format!("sleep {X_AT}; {READY}; exit 3"),
    };
    first_then(&body, &format!("{READY}; sleep 600"))
}

/// X = a ready line of a daemon with a port and a restart. Item 4: a
/// ready line the daemon wrote before its exit and still waiting when the
/// runtime sees the exit counts as its having been READY, so it is
/// relaunched in place (one entry); one a child writes after the runtime
/// has seen the exit does not, so it is re-entered (two entries).
async fn ready_line(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        counting_entries(with_ports(
            daemon_env(
                "Cache",
                &ready_line_daemon(order),
                serde_json::json!({ "type": "STDOUT" }),
            ),
            serde_json::json!([{ "name": "main" }]),
        )),
        "1",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    let expected = match order {
        Order::ExitFirst => 2,
        Order::XFirst | Order::Together => 1,
    };
    assert_eq!(lines(&s, "enters.txt"), expected, "{order:?}: entries");
    assert_eq!(lines(&s, "launches.txt"), 2, "{order:?}: launches");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

matrix_row!(ready_line:
    ready_line_x_first,
    ready_line_exit_first,
    ready_line_together);

/// The first instance of [`openjd_fail_line`]'s daemon, as
/// [`ready_line_daemon`] with an `openjd_fail` line.
fn openjd_fail_daemon(order: Order) -> String {
    let body = match order {
        Order::XFirst => format!("sleep {X_AT}; echo 'openjd_fail: broken'; sleep 0.1; exit 3"),
        Order::ExitFirst => {
            format!("setsid sh -c \"sleep {LATE_LINE_AT}; echo 'openjd_fail: late'\" & sleep 0.9; exit 3")
        }
        Order::Together => format!("sleep {X_AT}; echo 'openjd_fail: broken'; exit 3"),
    };
    first_then(&body, "sleep 600")
}

/// X = an `openjd_fail` line of a daemon that is never READY, with no
/// restarts. Item 4: one the daemon wrote before its exit and still
/// waiting when the runtime sees the exit is honored and is the reason;
/// one a child writes after the runtime has seen the exit is not, and the
/// exit is the reason.
async fn openjd_fail_line(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Fragile",
        &openjd_fail_daemon(order),
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    // A Task asked for at once, before the daemon's tasks have run, is
    // refused and makes the Session record the failure with its reason
    // then; the reason is refined later, and a later refusal names it.
    let _ = refused_reason(&mut s).await;
    let reason = failure_reason(&s, &id).await;
    assert_eq!(refused_reason(&mut s).await, reason, "{order:?}");
    match order {
        Order::ExitFirst => assert!(
            reason.contains("(exit code: 3)") && !reason.contains("late"),
            "{order:?}: {reason}"
        ),
        Order::XFirst | Order::Together => assert!(
            reason.contains("reported openjd_fail: broken"),
            "{order:?}: {reason}"
        ),
    }
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

matrix_row!(openjd_fail_line:
    openjd_fail_line_x_first,
    openjd_fail_line_exit_first,
    openjd_fail_line_together);

/// A READY `STDOUT` daemon with no restarts whose first instance exits at
/// `order.exit_at()`.
fn ready_daemon(name: &str, order: Order, max_restarts: &str, later: &str) -> Environment {
    with_max_restarts(
        daemon_env(
            name,
            &first_then(
                &format!("{READY}; sleep {}; exit 3", order.exit_at()),
                later,
            ),
            serde_json::json!({ "type": "STDOUT" }),
        ),
        max_restarts,
    )
}

/// Enter `env` and wait until its daemon is READY; its identifier and the
/// daemon's start time.
async fn enter_ready(s: &mut Session, env: &Environment) -> (String, f64) {
    let id = s
        .enter_environment(env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(s).await;
    assert!(is_ready(&settle(s, &id, is_ready).await), "never READY");
    (id, t0)
}

/// X = `begin_environment_exit`, called when a timer due at 1.0 s fires,
/// so after the exit, for a READY daemon with no restarts. The exit is a
/// failure (item 3), so the daemon is FAILED and the Session has failed.
async fn begin_exit(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let (id, t0) = enter_ready(&mut s, &ready_daemon("Fragile", order, "0", "sleep 600")).await;
    let blocker = spawn_block(t0 + BLOCK_FROM, t0 + BLOCK_TO);
    until(t0 + X_AT).await;
    s.begin_environment_exit(&id).unwrap();
    blocker.await.unwrap();
    let state = settle(&s, &id, is_failed).await;
    assert!(is_failed(&state), "{order:?}: {state:?}");
    assert_eq!(s.state(), SessionState::ReadyEnding, "{order:?}");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

call_row!(begin_exit: a_begin_exit_after_an_unseen_exit_finds_it_failed);

/// X = `exit_environment` (keeping the Session running), called when a
/// timer due at 1.0 s fires, so after the exit, for a READY daemon with no
/// restarts. The exit is a failure, so the Session has failed.
async fn exit_environment(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let (id, t0) = enter_ready(&mut s, &ready_daemon("Fragile", order, "0", "sleep 600")).await;
    let blocker = spawn_block(t0 + BLOCK_FROM, t0 + BLOCK_TO);
    until(t0 + X_AT).await;
    s.exit_environment(&id, None, true, None).await.unwrap();
    blocker.await.unwrap();
    assert_eq!(s.state(), SessionState::ReadyEnding, "{order:?}");
    s.cleanup();
}

call_row!(exit_environment: an_exit_environment_after_an_unseen_exit_finds_it_failed);

/// X = the Session-wide cancel, from the test's own future when a timer
/// due at 1.0 s fires, so after the exit and before the daemon's tasks run
/// again, for a READY daemon with no restarts. The exit is a failure, so
/// the daemon is FAILED. (A cancel from a task spawned for it would run
/// after the daemon's tasks had acted on the exit.)
async fn session_cancel(order: Order) {
    let root = TempDir::new().unwrap();
    let token = CancellationToken::new();
    let mut s = session_with_token(&root, token.clone());
    let (id, t0) = enter_ready(&mut s, &ready_daemon("Fragile", order, "0", "sleep 600")).await;
    let blocker = spawn_block(t0 + BLOCK_FROM, t0 + BLOCK_TO);
    until(t0 + X_AT).await;
    token.cancel();
    blocker.await.unwrap();
    let state = settle(&s, &id, is_failed).await;
    assert!(is_failed(&state), "{order:?}: {state:?}");
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

call_row!(session_cancel:
    a_session_cancel_after_an_unseen_exit_finds_it_failed);

/// The later instance of a daemon with a restart: READY 0.3 s after its
/// launch, which it marks with `second-ready`.
const LATER_READY: &str = "sleep 0.3; touch second-ready; echo 'openjd_service_ready: again'; \
                           sleep 600";

/// X = the gate before a Task, which the test asks for when a timer due at
/// 1.0 s fires, so after the exit, for a READY daemon with a restart. The
/// exit is taken first: the Task waits for the relaunched instance to be
/// READY.
async fn task_gate(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let (id, t0) = enter_ready(&mut s, &ready_daemon("Fragile", order, "1", LATER_READY)).await;
    let blocker = spawn_block(t0 + BLOCK_FROM, t0 + BLOCK_TO);
    until(t0 + X_AT).await;
    let (state, out) = task(&mut s, "test -e second-ready && echo ok || echo early").await;
    blocker.await.unwrap();
    assert_eq!(
        (state, out.as_str()),
        (ActionState::Success, "ok"),
        "{order:?}"
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

call_row!(task_gate:
    a_task_gate_after_an_unseen_exit_waits_for_the_relaunch);

/// X = a later daemon's launch, due when its Environment's `onEnter` ends
/// at 1.0 s, beside an earlier READY daemon with a restart. Exit first:
/// the later daemon is launched only once the earlier one's relaunched
/// instance is READY (item 2). The launch is decided in a task the Session
/// starts once it has taken `onEnter`'s end, after the block, so this
/// fails when the earlier daemon's exit is published later than that.
async fn later_launch_gate(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let (first, t0) = enter_ready(&mut s, &ready_daemon("Early", order, "1", LATER_READY)).await;
    let later = with_actions(
        daemon_env(
            "Late",
            &format!(
                "test -e second-ready && echo ok > late-saw || echo early > late-saw; {READY}; \
                 sleep 600"
            ),
            serde_json::json!({ "type": "STDOUT" }),
        ),
        |a| a.on_enter = Some(action(&till(X_AT))),
    );
    let blocker = spawn_block(t0 + BLOCK_FROM, t0 + BLOCK_TO);
    let second = s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(
        task(&mut s, "cat late-saw").await,
        (ActionState::Success, "ok".into()),
        "{order:?}"
    );
    s.exit_environment(&second, None, false, None)
        .await
        .unwrap();
    s.exit_environment(&first, None, false, None).await.unwrap();
    s.cleanup();
}

matrix_row!(later_launch_gate:
    later_launch_gate_x_first, later_launch_gate_exit_first, later_launch_gate_together);

/// X = the end of a Task that runs across the block, for a READY daemon
/// with no restarts. Exit first: the daemon is FAILED when the Task's end
/// is taken, so the Task fails (item 5).
async fn task_end(order: Order) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let (id, t0) = enter_ready(&mut s, &ready_daemon("Fragile", order, "0", "sleep 600")).await;
    let blocker = spawn_block(t0 + BLOCK_FROM, t0 + BLOCK_TO);
    let r = s
        .run_task(
            "Task",
            &step(&till(X_AT)),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(r.state, ActionState::Failed, "{order:?}: {r:?}");
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

matrix_row!(task_end:
    task_end_x_first,
    task_end_exit_first,
    task_end_together);

// ── 2. Pairs of the daemon's own events ─────────────────────────────

/// A ready line written at 0.9 s and the readiness deadline at 1 s, both
/// waiting when the blocked runtime runs again: READY wins, as the line
/// came first.
#[tokio::test]
async fn a_ready_line_and_the_readiness_deadline_at_one_poll_make_it_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Late",
        &first_then(&format!("sleep 0.9; {READY}; sleep 600"), "sleep 600"),
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    assert_eq!(
        task(&mut s, "echo ran").await,
        (ActionState::Success, "ran".into())
    );
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A `COMMAND` probe that succeeds at 0.9 s and the readiness deadline at
/// 1 s, both waiting when the blocked runtime runs again: READY wins.
#[tokio::test]
async fn a_probe_success_and_the_readiness_deadline_at_one_poll_make_it_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_actions(
        daemon_env(
            "Late",
            &first_then("sleep 600", "sleep 600"),
            serde_json::json!({
                "type": "COMMAND",
                "readinessTimeoutSeconds": 1,
                "readinessIntervalSeconds": 1
            }),
        ),
        // Succeeds about 0.8 s after the launch, inside the block, before the
        // deadline at 1 s.
        |a| a.on_daemon_health_check = Some(action("sleep 0.8")),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    assert_eq!(
        task(&mut s, "echo ran").await,
        (ActionState::Success, "ran".into())
    );
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A heartbeat line written at 0.9 s and the heartbeat deadline at about
/// 1 s (`healthIntervalSeconds: 1`, `failureThreshold: 1`), both waiting
/// when the blocked runtime runs again: no heartbeat is missed.
#[tokio::test]
async fn a_heartbeat_line_and_its_deadline_at_one_poll_miss_nothing() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Beat",
        &first_then(
            &format!("{READY}; sleep 0.9; while :; do {READY}; sleep 0.3; done"),
            "sleep 600",
        ),
        serde_json::json!({ "type": "STDOUT", "healthIntervalSeconds": 1, "failureThreshold": 1 }),
    );
    let (id, t0) = enter_ready(&mut s, &env).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    until(t0 + 2.0).await;
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A daemon that prints its ready line at once, while the runtime is
/// blocked from the launch on, so that the launch and the line are taken
/// together: it is READY.
#[tokio::test]
async fn a_ready_line_at_the_launch_makes_it_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Quick",
        &format!("{READY}; sleep 600"),
        serde_json::json!({ "type": "STDOUT" }),
    );
    let blocker = spawn_block(epoch(), epoch() + 0.5);
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(
        task(&mut s, "echo ran").await,
        (ActionState::Success, "ran".into())
    );
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A daemon that prints `openjd_fail` at once, while the runtime is
/// blocked from the launch on: the line is the reason.
#[tokio::test]
async fn an_openjd_fail_at_the_launch_is_the_reason() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Quick",
        "echo 'openjd_fail: at once'; sleep 600",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let blocker = spawn_block(epoch(), epoch() + 0.5);
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    blocker.await.unwrap();
    let reason = failure_reason(&s, &id).await;
    assert!(
        reason.starts_with("onDaemonRun reported openjd_fail: at once"),
        "{reason}"
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A failure decided while the instance runs (its readiness timeout), with
/// a restart left, after which the canceled daemon prints `openjd_fail`
/// from its TERM trap: the timeout stays the cause, for each instance.
#[tokio::test]
async fn an_openjd_fail_printed_when_canceled_is_not_the_cause() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = with_max_restarts(
        daemon_env(
            "Trapped",
            "echo launch >> launches.txt; \
             trap \"echo trap >> traps.txt; echo 'openjd_fail: trapped'; exit 1\" TERM; \
             while :; do sleep 0.05; done",
            serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
        ),
        "1",
    );
    // TERMINATE, the default, kills at once; the notify signal runs the
    // trap.
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(notify_cancel(5));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    failure_reason(&s, &id).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while lines(&s, "traps.txt") < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(lines(&s, "traps.txt"), 2, "the trap ran for each instance");
    assert_eq!(lines(&s, "launches.txt"), 2);
    assert_eq!(
        s.daemon_state(&id),
        Some(DaemonState::Failed {
            reason: "it was not READY within readinessTimeoutSeconds (1s); 1 of 1 restart(s) \
                     used (restartPolicy.maxRestarts)"
                .into()
        })
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A daemon with a port that exits before it is READY, with a restart,
/// whose health check takes 3 s to end its cancel, so the re-entry waits
/// for it: in a gate's ordinary wait while the daemon reads UNREADY, or in
/// the re-entry itself if the runtime asks for the re-entry first. The
/// Environment's identifier.
async fn reentry_waiting_for_its_check(s: &mut Session) -> String {
    let mut env = with_max_restarts(
        with_ports(
            daemon_env(
                "Probed",
                "if [ -e exited ]; then sleep 600; fi; touch up; \
                 while [ ! -e in-check ]; do sleep 0.02; done; touch exited; exit 1",
                serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
            ),
            serde_json::json!([{ "name": "main" }]),
        ),
        "1",
    );
    let mut check = action(
        "test -e exited && exit 0; trap 'sleep 3; touch check-ended; exit 0' TERM; \
         touch in-check; while true; do sleep 0.05; done",
    );
    check.cancelation = Some(notify_cancel(10));
    let actions = &mut env.script.as_mut().unwrap().actions;
    actions.on_daemon_health_check = Some(check);
    actions.on_enter = Some(action("echo enter >> enters.txt"));
    actions.on_exit = Some(action("echo exit >> exits.txt"));
    s.enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap()
}

/// A cancel through the cancel slot 0.5 s into the 3 s that the gate
/// before a Task waits to re-enter an Environment: the Task does not run,
/// and the Environment is neither exited nor entered again.
#[tokio::test]
async fn a_cancel_while_the_gate_waits_to_re_enter_stops_the_re_entry() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let id = reentry_waiting_for_its_check(&mut s).await;
    assert!(appears(&s, "exited", Duration::from_secs(30)).await);
    let handle = s.cancel_handle();
    let canceler = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        handle.cancel(None, false)
    });
    let r = s
        .run_task(
            "Task",
            &step("echo ran"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert!(canceler.await.unwrap());
    assert_eq!(r.state, ActionState::Canceled, "{r:?}");
    assert!(!r.stdout.contains("ran"));
    assert!(appears(&s, "check-ended", Duration::from_secs(10)).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!((lines(&s, "enters.txt"), lines(&s, "exits.txt")), (1, 0));
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

/// As [`a_cancel_while_the_gate_waits_to_re_enter_stops_the_re_entry`],
/// by the Session-wide cancel.
#[tokio::test]
async fn a_session_cancel_while_the_gate_waits_to_re_enter_stops_the_re_entry() {
    let root = TempDir::new().unwrap();
    let token = CancellationToken::new();
    let mut s = session_with_token(&root, token.clone());
    let id = reentry_waiting_for_its_check(&mut s).await;
    assert!(appears(&s, "exited", Duration::from_secs(30)).await);
    let canceler = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        token.cancel();
    });
    let r = s
        .run_task(
            "Task",
            &step("echo ran"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await;
    canceler.await.unwrap();
    match &r {
        Ok(r) => {
            assert_eq!(r.state, ActionState::Canceled, "{r:?}");
            assert!(!r.stdout.contains("ran"));
        }
        Err(e) => panic!("{e:?}"),
    }
    assert!(appears(&s, "check-ended", Duration::from_secs(10)).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!((lines(&s, "enters.txt"), lines(&s, "exits.txt")), (1, 0));
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

// ── 3. A Task that ends after its daemon exited ─────────────────────

/// A daemon with no restarts exits 0.5 s after its start, and a Task that
/// ends 0.2 s after that exit runs while the runtime is blocked for 1.1 s
/// across both. The daemon is FAILED when the Task's end is
/// taken, so the Task fails (item 5).
#[tokio::test]
async fn a_task_that_ends_after_its_daemon_exited_fails() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Fragile",
        &first_then(&format!("{READY}; sleep 0.5; exit 3"), "sleep 600"),
        serde_json::json!({ "type": "STDOUT" }),
    );
    let (id, t0) = enter_ready(&mut s, &env).await;
    let blocker = spawn_block(t0 + 0.3, t0 + 1.4);
    let r = s
        .run_task(
            "Task",
            &step(&till(0.7)),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(r.state, ActionState::Failed, "{r:?}");
    assert!(is_failed(&s.daemon_state(&id)), "{:?}", s.daemon_state(&id));
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

// ── 4. A probe result and a heartbeat deadline with the exit ────────

/// A `COMMAND` probe's success (a 0.3 s check launched with the
/// daemon) and the daemon's exit (at 0.5 s) are both waiting after a 1.6 s
/// block. The exit is taken first, so the daemon, which has a port and a
/// restart, is not READY; but the probe of it succeeded, which counts for
/// item 4's re-entry test whenever the runtime takes it, so the daemon is
/// relaunched in place (one entry, two launches), not re-entered.
#[tokio::test]
async fn a_probe_success_waiting_at_the_exit_makes_it_a_relaunch() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        counting_entries(with_ports(
            with_actions(
                daemon_env(
                    "Cache",
                    &first_then("sleep 0.5; exit 1", "sleep 600"),
                    serde_json::json!({
                        "type": "COMMAND",
                        "readinessTimeoutSeconds": 30,
                        "readinessIntervalSeconds": 1
                    }),
                ),
                |a| a.on_daemon_health_check = Some(action("sleep 0.3")),
            ),
            serde_json::json!([{ "name": "main" }]),
        )),
        "1",
    );
    s.enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    block_until(t0 + 1.6);
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(lines(&s, "enters.txt"), 1);
    assert_eq!(lines(&s, "launches.txt"), 2);
    let id = s.environments_entered()[0].clone();
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A `COMMAND` probe's success (a 0.3 s check launched with the daemon)
/// and an `openjd_fail` the daemon prints at 0.5 s are both waiting after
/// a 1.6 s block. The line is taken first and that instance is relaunched
/// in place, as after any `openjd_fail`. The probe of it succeeded, so the
/// next instance, which exits at once, before it is READY, is relaunched
/// in place too (item 4), not re-entered: one entry, three launches.
#[tokio::test]
async fn a_probe_success_waiting_at_an_openjd_fail_counts_for_the_next_instance() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let daemon = "n=$(cat n 2>/dev/null || echo 0); n=$((n+1)); echo $n > n; \
                  echo launch >> launches.txt; \
                  case $n in \
                    1) date +%s.%N > t0; sleep 0.5; echo 'openjd_fail: broken'; sleep 600;; \
                    2) exit 1;; \
                    *) sleep 600;; \
                  esac";
    let env = with_max_restarts(
        counting_entries(with_ports(
            with_actions(
                daemon_env(
                    "Cache",
                    daemon,
                    serde_json::json!({
                        "type": "COMMAND",
                        "readinessTimeoutSeconds": 30,
                        "readinessIntervalSeconds": 1
                    }),
                ),
                |a| a.on_daemon_health_check = Some(action("sleep 0.3")),
            ),
            serde_json::json!([{ "name": "main" }]),
        )),
        "2",
    );
    s.enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    block_until(t0 + 1.6);
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(lines(&s, "enters.txt"), 1);
    assert_eq!(lines(&s, "launches.txt"), 3);
    let id = s.environments_entered()[0].clone();
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A READY daemon's heartbeat deadline (1 s, threshold 1) and its exit
/// (0.5 s after its start), both taken after a 1.6 s block that starts
/// once a Task has ended: the exit is the
/// reason, not a missed heartbeat.
#[tokio::test]
async fn a_heartbeat_deadline_ready_with_the_exit_is_not_the_reason() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Beat",
        &format!("{READY}; sleep 0.5; exit 3"),
        serde_json::json!({ "type": "STDOUT", "healthIntervalSeconds": 1, "failureThreshold": 1 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    std::thread::sleep(Duration::from_millis(1600));
    let reason = failure_reason(&s, &id).await;
    assert!(
        reason.starts_with("onDaemonRun exited (exit code: 3)"),
        "{reason}"
    );
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

// ── 5. Floods ───────────────────────────────────────────────────────

/// A daemon whose `STDOUT` check is fed by a flood of ready lines, so that
/// every poll of its driver has a message waiting, with an `onDaemonRun`
/// `timeout` of 2 s and no restarts: the timeout still ends it on time.
async fn a_flood_of_ready_lines_does_not_starve_the_timeout() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Chatty",
        "exec python3 -c \"import sys; w = sys.stdout.buffer.write; \
         [w(b'openjd_service_ready: up\\\\n' * 512) for _ in iter(int, 1)]\"",
        serde_json::json!({ "type": "STDOUT" }),
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .timeout = Some(fs("2"));
    let started = Instant::now();
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let reason = failure_reason(&s, &id).await;
    assert!(
        reason.starts_with("onDaemonRun exceeded its timeout"),
        "{reason}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

#[tokio::test]
async fn a_flood_of_ready_lines_does_not_starve_the_timeout_current_thread() {
    a_flood_of_ready_lines_does_not_starve_the_timeout().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_of_ready_lines_does_not_starve_the_timeout_multi_thread() {
    a_flood_of_ready_lines_does_not_starve_the_timeout().await;
}

// ── 6. The owner and its readers ────────────────────────────────────

/// The processes whose command line holds `marker` (from `/proc`), so a
/// test can find its own daemon's and check that none is left.
fn processes_with(marker: &str) -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in dir.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        if let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) {
            if String::from_utf8_lossy(&cmdline).contains(marker) {
                found.push(pid);
            }
        }
    }
    found
}

/// Whether process `pid` has exited: gone, or a zombie not yet reaped.
#[cfg(target_os = "linux")]
fn has_exited(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The state follows the command's closing parenthesis.
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}

/// A unique marker for this test's processes.
fn marker(name: &str) -> String {
    format!(
        "{name}{}{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    )
}

/// On a multi-thread runtime, a reader that asks for the daemon's state in
/// a loop while it exits never sees READY once the kernel says the
/// process has exited, nor a FAILED for an instance with restarts left
/// (`effective`, `specs/sessions/daemons.md` "Readers"). Linux only: it
/// reads `/proc` to see the exit.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_never_sees_ready_after_the_exit() {
    for round in 0..5 {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let pid_file = root.path().join("daemon.pid");
        // Each instance records its pid, prints its ready line, then exits
        // a little later, through `exec`, so the recorded pid is the
        // daemon's process to the end.
        let env = with_max_restarts(
            daemon_env(
                "Brief",
                &format!(
                    "echo $$ > '{file}.new' && mv '{file}.new' '{file}'; \
                     echo 'openjd_service_ready: up'; exec sh -c 'sleep 0.{}; exit 1'",
                    3 + round % 3,
                    file = pid_file.display()
                ),
                serde_json::json!({ "type": "STDOUT" }),
            ),
            // Restarts to spare, so whichever instance the pid file names,
            // its exit is no FAILED.
            "20",
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(settle(&s, &id, is_ready).await, Some(DaemonState::Ready));
        // A running instance's pid. Each launch rewrites the file, so read
        // it until it names a process that has not exited. Bounded: once
        // the restarts are used, no instance is left to find.
        let ready_at = Instant::now();
        let pid = loop {
            let recorded = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            if let Some(pid) = recorded.filter(|&pid| !has_exited(pid)) {
                break pid;
            }
            assert!(
                ready_at.elapsed() < Duration::from_secs(10),
                "round {round}: no instance of the daemon running within 10 s of READY \
                 (recorded pid {recorded:?}, state {:?})",
                s.daemon_state(&id)
            );
            tokio::task::yield_now().await;
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen_exit = false;
        let mut states = Vec::new();
        while Instant::now() < deadline {
            let exited = has_exited(pid);
            let state = s.daemon_state(&id);
            if seen_exit {
                assert_ne!(
                    state,
                    Some(DaemonState::Ready),
                    "round {round}: after {} reads",
                    states.len()
                );
                states.push(state.clone());
                if states.len() > 200 {
                    break;
                }
            }
            seen_exit |= exited;
        }
        assert!(seen_exit, "round {round}: the daemon did not exit");
        // The instance failed with restarts left: never FAILED.
        let failed = states
            .iter()
            .find(|st| matches!(st, Some(DaemonState::Failed { .. })));
        assert!(failed.is_none(), "round {round}: {failed:?}");
        s.cleanup();
    }
}

/// `cleanup` (`kill_now`) racing the end of the pause before a relaunch,
/// from the test's own task while the owner runs on another worker, leaves
/// no process of the daemon's behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_racing_a_relaunch_leaves_no_process() {
    for round in 0..12u64 {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let mark = marker("rl");
        let env = with_max_restarts(
            daemon_env(
                "Restless",
                &format!("exec sh -c 'sleep 0.1; exit 1; : {mark}'"),
                serde_json::json!({ "type": "STDOUT" }),
            ),
            "50",
        );
        let root_dir = root.path().to_path_buf();
        let entering = s.enter_environment(&env, &env.resolved_symtab, None, None);
        // The Environment is never READY; stop waiting for it after a
        // time that falls in a different place of the relaunch cycle
        // (0.1 s run, 0.25 s pause) each round.
        let wait = Duration::from_millis(400 + round * 37);
        let _ = tokio::time::timeout(wait, entering).await;
        s.cleanup();
        drop(s);
        // Give a process recorded in a killed slot the moment it needs to
        // be killed.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let left = processes_with(&mark);
        assert!(
            left.is_empty(),
            "round {round}: left {left:?} in {}",
            root_dir.display()
        );
    }
}

/// `cleanup` between two invocations of a `COMMAND` health check, and
/// during one, leaves neither the daemon nor a check running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_between_probes_leaves_no_process() {
    for round in 0..8u64 {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let mark = marker("pr");
        let env = with_actions(
            daemon_env(
                "Probed",
                &format!("exec sh -c 'sleep 600; : {mark}'"),
                serde_json::json!({
                    "type": "COMMAND",
                    "readinessTimeoutSeconds": 30,
                    "readinessIntervalSeconds": 1
                }),
            ),
            |a| a.on_daemon_health_check = Some(action(&format!("sleep 0.3; exit 1; : {mark}"))),
        );
        let entering = s.enter_environment(&env, &env.resolved_symtab, None, None);
        let wait = Duration::from_millis(500 + round * 160);
        let _ = tokio::time::timeout(wait, entering).await;
        s.cleanup();
        drop(s);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let left = processes_with(&mark);
        assert!(left.is_empty(), "round {round}: left {left:?}");
    }
}

/// Item 6: a start of the exit asked for before the owner's first launch
/// drops that launch: the daemon never runs.
#[tokio::test]
async fn a_start_of_the_exit_before_the_first_launch_launches_nothing() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Never",
        "echo launch >> launches.txt; echo 'openjd_service_ready: up'; sleep 600",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    // No await between: the owner has not run its launch test yet.
    s.begin_environment_exit(&id).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(lines(&s, "launches.txt"), 0);
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Stopping));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
    // Not even started and canceled at once: the owner logs each launch.
    testing_logger::validate(|logs| {
        assert!(
            !logs
                .iter()
                .any(|l| l.body.contains("Launching onDaemonRun")),
            "a launch was started"
        );
    });
}

/// A READY daemon whose heartbeat stops while it floods other lines
/// becomes UNHEALTHY and, with no restarts, FAILED (§9.4 read for a
/// daemon); and one whose `COMMAND` probe starts failing after READY.
async fn a_daemon_becomes_unhealthy_after_ready() {
    for check in ["heartbeat", "command"] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = match check {
            "heartbeat" => daemon_env(
                "Quiet",
                "echo 'openjd_service_ready: up'; \
                 exec python3 -c \"import sys; w = sys.stdout.buffer.write; \
                 [w(b'openjd_progress: 1\\\\n' * 256) for _ in iter(int, 1)]\"",
                serde_json::json!({
                    "type": "STDOUT",
                    "healthIntervalSeconds": 1,
                    "failureThreshold": 1
                }),
            ),
            _ => with_actions(
                daemon_env(
                    "Sick",
                    "sleep 600",
                    serde_json::json!({
                        "type": "COMMAND",
                        "readinessIntervalSeconds": 1,
                        "healthIntervalSeconds": 1,
                        "failureThreshold": 1
                    }),
                ),
                |a| {
                    a.on_daemon_health_check =
                        Some(action("test -e probed && exit 1; touch probed"))
                },
            ),
        };
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        let reason = failure_reason(&s, &id).await;
        assert!(
            reason.starts_with("it became UNHEALTHY: 1 consecutive health probes failed"),
            "{check}: {reason}"
        );
        let _ = s.exit_environment(&id, None, false, None).await;
        s.cleanup();
    }
}

#[tokio::test]
async fn a_daemon_becomes_unhealthy_after_ready_current_thread() {
    a_daemon_becomes_unhealthy_after_ready().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daemon_becomes_unhealthy_after_ready_multi_thread() {
    a_daemon_becomes_unhealthy_after_ready().await;
}

/// A daemon that exits after writing more lines than the reader takes in
/// one turn (20,000 two-byte lines, which fit a 64 KiB pipe, so the write
/// does not block), as its readiness deadline comes due, both during a
/// block, is failed by its exit, not by the deadline. (The reader takes the
/// lines waiting at the exit in the turn it sees the exit, before the
/// owner takes the deadline, so this does not single out the owner's own
/// kernel check.)
#[tokio::test]
async fn an_exit_behind_a_flood_is_taken_before_the_deadline() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Wordy",
        &first_then(
            "sleep 0.9; python3 -c \"import sys; sys.stdout.write('.\\\\n' * 20000)\"; exit 3",
            "sleep 600",
        ),
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    let reason = failure_reason(&s, &id).await;
    assert!(
        reason.starts_with("onDaemonRun exited before it was READY (exit code: 3)"),
        "{reason}"
    );
    let _ = s.exit_environment(&id, None, false, None).await;
    s.cleanup();
}

/// Item 6: a Session-wide cancel before the owner's first launch drops that
/// launch: the daemon never runs.
#[tokio::test]
async fn a_session_cancel_before_the_first_launch_launches_nothing() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let token = CancellationToken::new();
    let mut s = session_with_token(&root, token.clone());
    let env = daemon_env(
        "Never",
        "echo launch >> launches.txt; echo 'openjd_service_ready: up'; sleep 600",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    // No await between: the owner has not run its launch test yet.
    token.cancel();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(lines(&s, "launches.txt"), 0);
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Stopping));
    s.cleanup();
    testing_logger::validate(|logs| {
        assert!(
            !logs
                .iter()
                .any(|l| l.body.contains("Launching onDaemonRun")),
            "a launch was started"
        );
    });
}

/// Item 5: a FAILED daemon fails the Session for good, even when the
/// `exit_environment` future that stops it is dropped before the daemon's
/// owner ends (here, a daemon that ignores its cancel's notify signal).
#[tokio::test]
async fn a_dropped_exit_keeps_the_sessions_failure() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Stubborn",
        "trap '' TERM; sleep 600",
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(notify_cancel(30));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await;
    assert!(id.is_ok() || matches!(id, Err(SessionError::EnvironmentDaemonFailed { .. })));
    let id = s.environments_entered().last().unwrap().clone();
    assert!(is_failed(&settle(&s, &id, is_failed).await));
    let exit = tokio::time::timeout(
        Duration::from_secs(1),
        s.exit_environment(&id, None, false, None),
    )
    .await;
    assert!(exit.is_err(), "the exit should still be waiting");
    assert_eq!(s.state(), SessionState::ReadyEnding);
    assert!(matches!(
        s.run_task(
            "Task",
            &step("true"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None
        )
        .await,
        Err(SessionError::EnvironmentDaemonFailed { .. })
    ));
    s.cleanup();
}

/// A Task canceled by its daemon's failure that exits 0 in its TERM trap
/// says it was canceled; one that ends `Success` once the daemon is
/// FAILED says only that the daemon is.
#[tokio::test]
async fn an_on_enter_canceled_by_a_failed_daemon_says_so() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let first = s
        .enter_environment(
            &daemon_env(
                "Fragile",
                "echo 'openjd_service_ready: up'; while [ ! -e exit-now ]; do sleep 0.05; done; exit 4",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let mut later = daemon_env("Later", "true", serde_json::json!({ "type": "STDOUT" }));
    later.health_check = None;
    let actions = &mut later.script.as_mut().unwrap().actions;
    actions.on_daemon_run = None;
    let mut enter = action("trap 'exit 0' TERM; touch exit-now; sleep 30 & wait");
    enter.cancelation = Some(notify_cancel(5));
    actions.on_enter = Some(enter);
    match s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
    {
        Err(e @ SessionError::EnvironmentScriptFailed { .. }) => {
            assert!(
                e.to_string()
                    .contains("; canceled: Environment 'Fragile' daemon is FAILED"),
                "{e}"
            )
        }
        other => panic!("got {other:?}"),
    }
    let _ = s.exit_environment(&first, None, false, None).await;
    s.cleanup();
}

/// Item 4, across two instances of one entry: the first instance's ready
/// line, waiting at its exit, means the daemon has been READY since the
/// Session entered the Environment, so the second instance's exit before
/// READY is relaunched in place too, not re-entered.
#[tokio::test]
async fn a_ready_line_read_with_one_exit_counts_for_the_next_instance() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = counting_entries(with_ports(
        with_max_restarts(
            daemon_env(
                "Twice",
                &format!(
                    "n=$(cat launches.txt 2>/dev/null | wc -l); echo launch >> launches.txt; \\
                     if [ \"$n\" -ge 2 ]; then {READY}; sleep 600; fi; \\
                     if [ \"$n\" -eq 1 ]; then exit 4; fi; \\
                     date +%s.%N > t0; sleep {X_AT}; {READY}; sleep 0.1; exit 3"
                ),
                serde_json::json!({ "type": "STDOUT" }),
            ),
            "3",
        ),
        serde_json::json!([{ "name": "main" }]),
    ));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let t0 = start_time(&s).await;
    until(t0 + BLOCK_FROM).await;
    block_until(t0 + BLOCK_TO);
    assert_eq!(settle(&s, &id, is_ready).await, Some(DaemonState::Ready));
    assert_eq!(lines(&s, "launches.txt"), 3);
    assert_eq!(lines(&s, "enters.txt"), 1, "re-entered");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// On a multi-thread runtime the reader runs on another worker than the
/// owner. A daemon that floods messages for 10 s, then prints `openjd_fail`:
/// the owner keeps up (the reader's channel is bounded, so the daemon's
/// pipe holds it back), so the daemon is FAILED within a second of the
/// line, a Task started once the line is written fails or is refused, and
/// the exit is prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_does_not_put_the_owner_behind_the_output() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Chatty",
        "echo 'openjd_service_ready: up'; \
         python3 -c \"import sys, time; w = sys.stdout.buffer.write; end = time.time() + 10\n\
while time.time() < end: w(b'openjd_progress: 1\\n' * 512)\n\
sys.stdout.write('openjd_fail: broken\\n'); sys.stdout.flush(); open('failed_at', 'w').close()\n\
time.sleep(600)\"",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(settle(&s, &id, is_ready).await, Some(DaemonState::Ready));
    assert!(appears(&s, "failed_at", Duration::from_secs(60)).await);
    let line_at = Instant::now();
    // Refused, if the daemon is FAILED by the time it is asked, or failed.
    match s
        .run_task(
            "Task",
            &step("sleep 0.5"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
    {
        Err(SessionError::EnvironmentDaemonFailed { .. }) => {}
        Ok(r) => assert_eq!(
            r.state,
            ActionState::Failed,
            "the Task ran beside a FAILED daemon"
        ),
        Err(e) => panic!("{e}"),
    }
    let _ = settle(&s, &id, is_failed).await;
    assert!(
        line_at.elapsed() < Duration::from_secs(2),
        "FAILED {:?} after the line",
        line_at.elapsed()
    );
    let started = Instant::now();
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    s.cleanup();
}

/// A start of the exit asked for while the owner catches up on the
/// reader's events before a readiness deadline is taken first: the daemon
/// stops, and the deadline is no failure (item 6).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_of_the_exit_during_the_deadline_catch_up_comes_first() {
    for offset_ms in [0u64, 5, 10, 20, 40] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = daemon_env(
            "Busy",
            "exec python3 -c \"import sys; w = sys.stdout.buffer.write\nwhile True: w(b'openjd_progress: 1\\n' * 512)\"",
            serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1000 + offset_ms)).await;
        s.begin_environment_exit(&id).unwrap();
        // What a reader sees at once is what the owner then keeps: taken
        // before the deadline, the daemon reads Stopping and stays so;
        // taken after, it was FAILED first.
        let first = s.daemon_state(&id);
        assert!(
            matches!(
                first,
                Some(DaemonState::Stopping) | Some(DaemonState::Failed { .. })
            ),
            "{offset_ms} ms: {first:?}"
        );
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(s.daemon_state(&id), first, "{offset_ms} ms");
        let _ = s.exit_environment(&id, None, false, None).await;
        s.cleanup();
    }
}

/// Item 4: a ready line that an instance canceled for its readiness
/// timeout prints in its TERM trap counts for the re-entry test whether the
/// runtime reads it while the instance runs or with its exit: the next
/// instance's exit before READY is relaunched in place either way.
#[tokio::test]
async fn a_ready_line_while_canceled_counts_however_late_it_is_read() {
    for blocked in [false, true] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let mut env = counting_entries(with_ports(
            with_max_restarts(
                daemon_env(
                    "Late",
                    "n=$(cat launches.txt 2>/dev/null | wc -l); echo launch >> launches.txt; \
                     if [ \"$n\" -ge 2 ]; then echo 'openjd_service_ready: up'; sleep 600; fi; \
                     if [ \"$n\" -eq 1 ]; then exit 4; fi; \
                     date +%s.%N > t0; \
                     trap 'sleep 0.25; echo openjd_service_ready: late; exit 0' TERM; \
                     while true; do sleep 0.05; done",
                    serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
                ),
                "3",
            ),
            serde_json::json!([{ "name": "main" }]),
        ));
        env.script
            .as_mut()
            .unwrap()
            .actions
            .on_daemon_run
            .as_mut()
            .unwrap()
            .cancelation = Some(notify_cancel(5));
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        if blocked {
            let t0 = start_time(&s).await;
            until(t0 + 1.1).await;
            block_until(t0 + 1.7);
        }
        assert_eq!(
            settle(&s, &id, is_ready).await,
            Some(DaemonState::Ready),
            "blocked {blocked}"
        );
        assert_eq!(lines(&s, "launches.txt"), 3, "blocked {blocked}");
        assert_eq!(lines(&s, "enters.txt"), 1, "blocked {blocked}: re-entered");
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}
