// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Environment daemons in a Session (RFC 0014, `ENV_DAEMON`; Template
//! Schemas §4.6; `specs/sessions/daemons.md`).
//!
//! It also holds the cancel tests of `run_subprocess`'s read loop that
//! the daemon work changed for every action (the drain after a notify
//! cancel, a later shorter cancel, the wait after a cancel).
//!
//! The actions are `sh -c` scripts, so these tests run on POSIX hosts. The
//! `ENV_DAEMON/jobs` conformance fixtures, which use `python`, cover the same
//! behavior on every platform through `openjd run`.
#![cfg(unix)]

use std::collections::HashMap;
use std::time::{Duration, Instant};

use openjd_expr::format_string::FormatString;
use openjd_model::job::{
    Action, Environment, EnvironmentActions, EnvironmentScript, StepActions, StepScript,
};
use openjd_model::types::JobParameterValues;
use openjd_sessions::action::ActionState;
use openjd_sessions::error::SessionError;
use openjd_sessions::session::{Session, SessionConfig, SessionState};
use openjd_sessions::{DaemonState, DaemonWait, HostPorts};
use tempfile::TempDir;

pub(super) fn fs(s: &str) -> FormatString {
    FormatString::new(s).unwrap()
}

pub(super) fn action(script: &str) -> Action {
    Action {
        command: fs("sh"),
        args: Some(vec![fs("-c"), fs(script)]),
        timeout: None,
        cancelation: None,
    }
}

pub(super) fn step(script: &str) -> StepScript {
    StepScript {
        let_bindings: None,
        actions: StepActions {
            on_run: action(script),
        },
        embedded_files: None,
    }
}

pub(super) fn actions() -> EnvironmentActions {
    EnvironmentActions {
        on_enter: None,
        on_wrap_env_enter: None,
        on_wrap_task_run: None,
        on_wrap_env_exit: None,
        on_wrap_service_enter: None,
        on_wrap_service_run: None,
        on_wrap_service_health_check: None,
        on_wrap_service_exit: None,
        on_exit: None,
        on_daemon_run: None,
        on_daemon_health_check: None,
        on_wrap_daemon_run: None,
        on_wrap_daemon_health_check: None,
    }
}

/// An Environment whose daemon runs `daemon`, probed by `health_check` (the
/// `<ServiceHealthCheck>` object as JSON).
pub(super) fn daemon_env(name: &str, daemon: &str, health_check: serde_json::Value) -> Environment {
    Environment {
        name: name.into(),
        description: None,
        dependencies: None,
        script: Some(EnvironmentScript {
            let_bindings: None,
            actions: EnvironmentActions {
                on_daemon_run: Some(action(daemon)),
                ..actions()
            },
            embedded_files: None,
        }),
        variables: None,
        resolved_symtab: crate::symbol_tables::empty_symbol_table(),
        ports: None,
        health_check: Some(serde_json::from_value(health_check).unwrap()),
        restart_policy: None,
    }
}

pub(super) fn with_ports(mut env: Environment, ports: serde_json::Value) -> Environment {
    env.ports = Some(serde_json::from_value(ports).unwrap());
    env
}

fn with_variables(mut env: Environment, vars: &[(&str, &str)]) -> Environment {
    env.variables = Some(
        vars.iter()
            .map(|(k, v)| (k.to_string(), fs(v)))
            .collect::<HashMap<_, _>>(),
    );
    env
}

pub(super) fn with_max_restarts(mut env: Environment, n: &str) -> Environment {
    env.restart_policy =
        Some(serde_json::from_value(serde_json::json!({ "maxRestarts": n })).unwrap());
    env
}

pub(super) fn with_actions(
    mut env: Environment,
    f: impl FnOnce(&mut EnvironmentActions),
) -> Environment {
    f(&mut env.script.as_mut().unwrap().actions);
    env
}

/// With `OPENJD_DAEMON_TEST_JITTER` set, a task that blocks the thread it
/// runs on for a random 0 to 50 ms every 10 ms, so every test of a daemon
/// runs on a runtime that keeps stalling (a stress run of these tests;
/// unset in CI). One per Session; it ends with the test's runtime.
fn start_jitter() {
    if std::env::var_os("OPENJD_DAEMON_TEST_JITTER").is_none() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 | 1)
        .unwrap_or(1);
    handle.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            // xorshift64: a test-only source of pauses.
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            std::thread::sleep(Duration::from_millis(state % 51));
        }
    });
}

/// The configuration of a [`session`], with no log tag.
pub(super) fn session_config(root: &TempDir) -> SessionConfig {
    SessionConfig {
        limits: Default::default(),
        session_id: "daemons".into(),
        job_parameter_values: JobParameterValues::new(),
        session_root_directory: Some(root.path().to_path_buf()),
        path_mapping_rules: None,
        retain_working_dir: false,
        callback: None,
        // Marks every process the Session starts, for the reaper
        // (`orphans`), as the Service tests' Sessions do.
        os_env_vars: Some(HashMap::from([(
            crate::orphans::TOKEN_VAR.to_string(),
            crate::orphans::run_token().to_string(),
        )])),
        user: None,
        profile: None,
        cancel_token: None,
        debug_collect_stdout: true,
        echo_openjd_directives: true,
        log_tag: None,
        sticky_bit_policy: openjd_sessions::StickyBitPolicy::Disabled,
    }
}

pub(super) fn session(root: &TempDir) -> Session {
    start_jitter();
    Session::with_config(session_config(root)).unwrap()
}

/// The Task's stdout, trimmed.
pub(super) async fn task(s: &mut Session, script: &str) -> (ActionState, String) {
    let r = s
        .run_task(
            "Task",
            &step(script),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    (r.state, r.stdout.trim().to_string())
}

pub(super) fn read(s: &Session, name: &str) -> String {
    std::fs::read_to_string(s.working_directory().join(name)).unwrap_or_default()
}

/// `Session::wait_for_daemon_gate`, the wait `openjd run` makes before it
/// logs an entry or a Task (§4.6 item 2): it returns once the daemon is
/// READY, so the next Task does not wait; a cancel of it makes the next Task
/// end `Canceled` without running; and an exit of an Environment after a
/// canceled wait clears it, so a later entry is not canceled.
#[tokio::test]
async fn the_daemon_gate_wait_holds_and_cancels_the_next_call() {
    let gated = || {
        daemon_env(
            "Slow",
            "while [ ! -e go ]; do sleep 0.02; done; echo 'openjd_service_ready: up'; sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        )
    };
    let plain = || Environment {
        script: Some(EnvironmentScript {
            let_bindings: None,
            actions: EnvironmentActions {
                on_enter: Some(action("touch plain-entered")),
                ..actions()
            },
            embedded_files: None,
        }),
        health_check: None,
        ..daemon_env("Plain", "true", serde_json::json!({ "type": "STDOUT" }))
    };

    // READY: the wait returns once the daemon is, and the Task runs.
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let _id = s
        .enter_environment(
            &gated(),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let go = s.working_directory().join("go");
    let started = Instant::now();
    let writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(go, "").unwrap();
    });
    assert!(matches!(
        s.wait_for_daemon_gate().await.unwrap(),
        DaemonWait::Clear
    ));
    writer.await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(
        task(&mut s, "echo ran").await,
        (ActionState::Success, "ran".into())
    );
    s.cleanup();

    // Canceled: the next Task is canceled without running.
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let id = s
        .enter_environment(
            &gated(),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let cancel = s.cancel_handle();
    let canceler = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel(None, false);
    });
    assert!(matches!(
        s.wait_for_daemon_gate().await.unwrap(),
        DaemonWait::Canceled
    ));
    canceler.await.unwrap();
    assert_eq!(task(&mut s, "touch ran").await.0, ActionState::Canceled);
    assert!(!s.working_directory().join("ran").exists());
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();

    // A canceled wait, then an exit: a later entry is not canceled.
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let id = s
        .enter_environment(
            &gated(),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let cancel = s.cancel_handle();
    let canceler = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel(None, false);
    });
    assert!(matches!(
        s.wait_for_daemon_gate().await.unwrap(),
        DaemonWait::Canceled
    ));
    canceler.await.unwrap();
    s.exit_environment(&id, None, true, None).await.unwrap();
    s.enter_environment(
        &plain(),
        &crate::symbol_tables::empty_symbol_table(),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(s.working_directory().join("plain-entered").exists());
    s.cleanup();
}

/// §4.6 items 1 and 2: the daemon launches after onEnter, and the Task runs
/// only once a STDOUT probe has made it READY, so it sees what the daemon
/// wrote before printing its ready line.
#[tokio::test]
async fn the_task_waits_for_a_stdout_daemon_to_be_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_actions(
        daemon_env(
            "Warm",
            "sleep 1; echo warm > warm.txt; echo 'openjd_service_ready: up'; sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        |a| a.on_enter = Some(action("echo entered > entered.txt")),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Unready));
    assert_eq!(
        task(&mut s, "cat warm.txt entered.txt").await,
        (ActionState::Success, "warm\nentered".into())
    );
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert_eq!(s.daemon_state(&id), None);
    s.cleanup();
}

/// §4.6 item 1 and §4.6.1: the port's number is allocated on 127.0.0.1
/// before the variables resolve, the number is `Env.Port.main` there and in
/// the daemon's args, and a TCP_CONNECT probe of it makes the daemon READY.
/// The number stays recorded in the host's record until the exit.
#[tokio::test]
async fn ports_are_allocated_before_the_variables_and_probed_on_loopback() {
    let root = TempDir::new().unwrap();
    let host = HostPorts::new();
    let mut s = session(&root).with_host_ports(host.clone());
    let env = with_variables(
        with_ports(
            daemon_env(
                "Model",
                "exec python3 -c 'import socket,sys; s=socket.socket(); s.bind((\"127.0.0.1\", int(sys.argv[1]))); s.listen(4)\nwhile True: s.accept()[0].close()' {{ Env.Port.main }}",
                serde_json::json!({ "type": "TCP_CONNECT", "readinessIntervalSeconds": 1 }),
            ),
            serde_json::json!([{ "name": "main" }]),
        ),
        &[("MODEL_PORT", "{{ Env.Port.main }}")],
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let (state, port) = task(&mut s, "echo $MODEL_PORT").await;
    assert_eq!(state, ActionState::Success);
    let port: u16 = port.parse().unwrap();
    assert!(host.contains(openjd_model::job::ServicePortProtocol::Tcp, port));
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert!(!host.contains(openjd_model::job::ServicePortProtocol::Tcp, port));
    s.cleanup();
}

/// §4.6 items 3 and 4: a daemon that exits while a Task runs is
/// relaunched in place, without onEnter, and the Task carries on.
#[tokio::test]
async fn a_daemon_that_exits_is_relaunched_in_place() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        with_actions(
            daemon_env(
                "Cache",
                "echo x >> instances.txt; echo 'openjd_service_ready: up'; \
                 while [ ! -e exit-now ]; do sleep 0.1; done; rm exit-now; exit 1",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            |a| a.on_enter = Some(action("echo x >> enters.txt")),
        ),
        "1",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let (state, out) = task(
        &mut s,
        "touch exit-now; while [ $(wc -l < instances.txt) -lt 2 ]; do sleep 0.1; done; echo done",
    )
    .await;
    assert_eq!((state, out.as_str()), (ActionState::Success, "done"));
    // The next Task waits for the relaunched instance to be READY.
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    assert_eq!(read(&s, "enters.txt").lines().count(), 1);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 5: with no restarts left the daemon is FAILED: the running
/// Task is canceled and fails, the Session is ending-only for good, a call
/// that would start something is refused with the daemon's failure, and the
/// Environment's onExit still runs.
#[tokio::test]
async fn a_failed_daemon_cancels_the_task_and_fails_the_session() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_actions(
        daemon_env(
            "Fragile",
            "echo 'openjd_service_ready: up'; while [ ! -e exit-now ]; do sleep 0.1; done; exit 3",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        |a| a.on_exit = Some(action("echo exited > exited.txt")),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let started = Instant::now();
    let r = s
        .run_task(
            "Task",
            &step("touch exit-now; sleep 60; echo finished"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.state, ActionState::Failed);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert!(!r.stdout.contains("finished"));
    let expected = "onDaemonRun exited (exit code: 3); 0 of 0 restart(s) used \
                    (restartPolicy.maxRestarts)";
    assert_eq!(
        s.action_status().unwrap().fail_message.as_deref(),
        Some(format!("Environment 'Fragile' daemon is FAILED: {expected}").as_str())
    );
    assert_eq!(
        s.daemon_state(&id),
        Some(DaemonState::Failed {
            reason: expected.into()
        })
    );
    assert_eq!(s.state(), SessionState::ReadyEnding);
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
        Err(e @ SessionError::EnvironmentDaemonFailed { .. }) => assert_eq!(
            e.to_string(),
            format!("The daemon of Environment 'Fragile' is FAILED: {expected}")
        ),
        other => panic!("expected EnvironmentDaemonFailed, got {other:?}"),
    }
    assert!(matches!(
        s.clear_ending_only(),
        Err(SessionError::EnvironmentDaemonFailed { .. })
    ));
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert_eq!(read(&s, "exited.txt").trim(), "exited");
    // Still failed once the daemon's Environment is exited.
    assert_eq!(s.state(), SessionState::ReadyEnding);
    s.cleanup();
}

/// §4.6 item 2: the next Environment is entered only once the daemon is
/// READY, and a readiness timeout with no restarts left fails the entry.
#[tokio::test]
async fn a_readiness_timeout_fails_the_next_entry() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Never",
        "sleep 600",
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let later = with_actions(
        daemon_env(
            "Later",
            "sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        |a| a.on_daemon_run = None,
    );
    let later = Environment {
        health_check: None,
        ..later
    };
    match s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
    {
        Err(SessionError::EnvironmentDaemonFailed {
            environment,
            reason,
        }) => assert_eq!(
            (environment.as_str(), reason.as_str()),
            (
                "Never",
                "it was not READY within readinessTimeoutSeconds (1s); 0 of 0 restart(s) used \
                 (restartPolicy.maxRestarts)"
            )
        ),
        other => panic!("expected EnvironmentDaemonFailed, got {other:?}"),
    }
    assert_eq!(s.environments_entered().len(), 1);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 4: a daemon that exits before it was READY, in an Environment
/// that declares ports, is re-entered under the same identifier: onExit and
/// onEnter run again, with a new allocation of the port, and the re-entry
/// uses one restart.
#[tokio::test]
async fn a_daemon_that_exits_before_ready_is_re_entered() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env(
                    "Cache",
                    "if [ ! -e first ]; then touch first; exit 1; fi; echo 'openjd_service_ready: up'; sleep 600",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            |a| {
                a.on_enter = Some(action("echo enter {{ Env.Port.main }} >> record.txt"));
                a.on_exit = Some(action("echo exit {{ Env.Port.main }} >> record.txt"));
            },
        ),
        "1",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(s.environments_entered(), std::slice::from_ref(&id));
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    let record = read(&s, "record.txt");
    let lines: Vec<&str> = record.lines().collect();
    assert_eq!(lines.len(), 3, "{record}");
    assert!(lines[0].starts_with("enter "), "{record}");
    // The re-entry's onExit has the first number; its onEnter a new
    // allocation.
    assert_eq!(lines[1], lines[0].replace("enter", "exit"), "{record}");
    assert!(lines[2].starts_with("enter "), "{record}");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// ENV_PARAMS: a daemon's Environment reads its own `Env.Param.*` /
/// `Env.RawParam.*`, from the values in the symbol table it is entered with,
/// in onEnter, in a variable beside `Env.Port.*`, in onDaemonRun and in
/// onDaemonHealthCheck. A re-entry (§4.6 item 4) binds the same values, and
/// the rest of that symbol table, again.
#[tokio::test]
async fn a_daemon_environment_reads_its_parameter_values_on_entry_and_re_entry() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        with_variables(
            with_actions(
                with_ports(
                    daemon_env(
                        "Cache",
                        // The first instance exits before its check can pass,
                        // so the Environment is entered again.
                        "echo \"run {{ Env.Param.Mode }} {{ Env.RawParam.Mode }} $CACHE_ADDR {{ Job.Name }}\" >> record.txt; \
                         if [ ! -e first ]; then touch first; exit 1; fi; sleep 600",
                        serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
                    ),
                    serde_json::json!([{ "name": "main" }]),
                ),
                |a| {
                    a.on_enter = Some(action(
                        "echo enter {{ Env.Param.Mode }} {{ Job.Name }} >> record.txt",
                    ));
                    a.on_daemon_health_check = Some(action(
                        "echo check {{ Env.Param.Mode }} >> checks.txt; \
                         test \"$(grep -c '^run' record.txt)\" -ge 2",
                    ));
                },
            ),
            &[("CACHE_ADDR", "{{ Env.Param.Mode }}:{{ Env.Port.main }}")],
        ),
        "1",
    );
    let base = openjd_expr::SerializedSymbolTable::from_value(serde_json::json!([
        {"name": "Job.Name", "type": "string", "value": "J"}
    ]));
    let values = openjd_model::job::EnvironmentParameterValues {
        document: openjd_model::job::Document::JobTemplate,
        environment: "Cache".to_string(),
        values: openjd_expr::SerializedSymbolTable::from_value(serde_json::json!([
            {"name": "Mode", "type": "string", "value": "fast"}
        ])),
    };
    let symtab = values.environment_symbol_table(&base).unwrap();
    let id = s
        .enter_environment(&env, &symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    let record = read(&s, "record.txt");
    let lines: Vec<&str> = record.lines().collect();
    assert_eq!(lines.len(), 4, "{record}");
    for entry in [0, 2] {
        assert_eq!(lines[entry], "enter fast J", "{record}");
        let run = lines[entry + 1];
        assert!(run.starts_with("run fast fast fast:"), "{record}");
        assert!(run.ends_with(" J"), "{record}");
    }
    assert!(read(&s, "checks.txt").lines().all(|l| l == "check fast"));
    assert!(!read(&s, "checks.txt").is_empty());
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 2 and 9: a second daemon launches only once the first is
/// READY, and the exits stop them in reverse order.
#[tokio::test]
async fn two_daemons_start_in_order_and_stop_in_reverse() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let first = daemon_env(
        "First",
        "sleep 1; echo first-ready >> order.txt; echo 'openjd_service_ready: up'; sleep 600",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let second = daemon_env(
        "Second",
        "echo second-launched >> order.txt; echo 'openjd_service_ready: up'; sleep 600",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let a = s
        .enter_environment(&first, &first.resolved_symtab, None, None)
        .await
        .unwrap();
    let b = s
        .enter_environment(&second, &second.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(
        task(&mut s, "cat order.txt").await.1,
        "first-ready\nsecond-launched"
    );
    s.begin_environment_exit(&a).unwrap();
    // The exit has begun for both: neither is supervised, and READY ones
    // run on until their Environment is exited.
    assert_eq!(s.daemon_state(&a), Some(DaemonState::Stopping));
    assert_eq!(s.daemon_state(&b), Some(DaemonState::Stopping));
    assert!(matches!(
        s.exit_environment(&a, None, false, None).await,
        Err(SessionError::LifoViolation { .. })
    ));
    s.exit_environment(&b, None, false, None).await.unwrap();
    assert_eq!(s.daemon_state(&b), None);
    s.exit_environment(&a, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 6: once the exit has begun, a daemon that is not READY is
/// canceled at once, and the exit does not wait for its readiness timeout.
#[tokio::test]
async fn the_exit_does_not_wait_for_a_daemon_that_is_not_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Slow",
        "sleep 600",
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 300 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let started = Instant::now();
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    s.cleanup();
}

/// A cancel through the Session's cancel handle ends a Task's wait for a
/// daemon, before the Task's action begins.
#[tokio::test]
async fn a_cancel_ends_the_wait_for_a_daemon() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Slow",
        "sleep 600",
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 300 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let handle = s.cancel_handle();
    let canceler = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        handle.cancel(None, true)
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
    assert_eq!(r.state, ActionState::Failed);
    assert!(!r.stdout.contains("ran"));
    assert_eq!(s.state(), SessionState::ReadyEnding);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 8: a daemon canceled with NOTIFY_THEN_TERMINATE is told only by
/// the signal; no cancel_info.json is written.
#[tokio::test]
async fn a_notify_cancel_of_a_daemon_writes_no_cancel_info() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Notified",
        "trap 'test -e cancel_info.json && echo yes > seen.txt || echo no > seen.txt; exit 0' TERM; \
         echo 'openjd_service_ready: up'; while true; do sleep 0.1; done",
        serde_json::json!({ "type": "STDOUT" }),
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(
        serde_json::from_value(serde_json::json!({
            "mode": "NOTIFY_THEN_TERMINATE",
            "notifyPeriodInSeconds": 10
        }))
        .unwrap(),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert_eq!(read(&s, "seen.txt").trim(), "no");
    s.cleanup();
}

/// §4.6 item 10: the daemon of an Environment entered after a wrapping
/// Environment runs as its onWrapDaemonRun, which sees `WrappedEnv.Name`
/// and the wrapped command.
#[tokio::test]
async fn a_wrapper_runs_the_daemon_as_its_hook() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let wrapper = Environment {
        name: "Wrapper".into(),
        description: None,
        dependencies: None,
        script: Some(EnvironmentScript {
            let_bindings: None,
            actions: EnvironmentActions {
                on_wrap_task_run: Some(action(
                    "{{ WrappedAction.Command }} {{ repr_sh(WrappedAction.Args) }}",
                )),
                on_wrap_daemon_run: Some(action(
                    "echo '{{ WrappedEnv.Name }} {{ WrappedAction.Command }}' > wrapped.txt; \
                     echo 'openjd_service_ready: wrapped'; sleep 600",
                )),
                on_wrap_daemon_health_check: Some(action("true")),
                ..actions()
            },
            embedded_files: None,
        }),
        variables: None,
        resolved_symtab: crate::symbol_tables::empty_symbol_table(),
        ports: None,
        health_check: None,
        restart_policy: None,
    };
    let w = s
        .enter_environment(&wrapper, &wrapper.resolved_symtab, None, None)
        .await
        .unwrap();
    let inner = daemon_env(
        "Inner",
        "echo unwrapped > unwrapped.txt; sleep 600",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let i = s
        .enter_environment(&inner, &inner.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(read(&s, "wrapped.txt").trim(), "Inner sh");
    assert_eq!(read(&s, "unwrapped.txt"), "");
    s.exit_environment(&i, None, false, None).await.unwrap();
    s.exit_environment(&w, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6.2 and §4.6 item 2: the daemon's numbers are format strings resolved
/// when the Session enters the Environment; one that resolves out of range
/// fails the entry, and no daemon is supervised.
#[tokio::test]
async fn a_negative_max_restarts_fails_the_entry() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        daemon_env(
            "Cache",
            "sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "{{ -1 }}",
    );
    match s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
    {
        Err(SessionError::FormatString { context, reason }) => assert_eq!(
            (context.as_str(), reason.as_str()),
            (
                "Environment 'Cache' maxRestarts",
                "Environment 'Cache' maxRestarts must be an integer from 0 to 9223372036854775807, \
                 got '-1'"
            )
        ),
        other => panic!("expected a FormatString error, got {other:?}"),
    }
    assert_eq!(s.state(), SessionState::ReadyEnding);
    let id = s.environments_entered()[0].clone();
    assert_eq!(s.daemon_state(&id), None);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 4: a daemon that has been READY since the entry is relaunched
/// in place when a later instance exits before it is READY: only a daemon
/// that has never been READY since the entry is re-entered.
#[tokio::test]
async fn a_daemon_once_ready_is_relaunched_not_re_entered() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env(
                    "Cache",
                    "echo x >> instances.txt; n=$(wc -l < instances.txt); \
                     if [ $n -eq 2 ]; then exit 1; fi; \
                     echo 'openjd_service_ready: up'; \
                     if [ $n -eq 1 ]; then while [ ! -e exit-now ]; do sleep 0.1; done; exit 1; fi; \
                     sleep 600",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            |a| a.on_enter = Some(action("echo x >> enters.txt")),
        ),
        "2",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(
        task(
            &mut s,
            "touch exit-now; while [ $(wc -l < instances.txt) -lt 3 ]; do sleep 0.1; done"
        )
        .await
        .0,
        ActionState::Success
    );
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(read(&s, "enters.txt").lines().count(), 1, "re-entered");
    assert_eq!(read(&s, "instances.txt").lines().count(), 3);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 2: a later daemon that fails while an earlier one is not
/// READY is relaunched only once the earlier one is READY again.
#[tokio::test]
async fn a_later_relaunch_waits_for_the_earlier_daemon() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let earlier = with_max_restarts(
        daemon_env(
            "Earlier",
            "echo x >> earlier.txt; n=$(wc -l < earlier.txt); \
             if [ $n -eq 1 ]; then echo 'openjd_service_ready: up'; \
               while [ ! -e earlier-exit ]; do sleep 0.1; done; exit 1; fi; \
             sleep 2; touch earlier-ready; echo 'openjd_service_ready: up'; sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    let later = with_max_restarts(
        daemon_env(
            "Later",
            "echo x >> later.txt; n=$(wc -l < later.txt); echo 'openjd_service_ready: up'; \
             if [ $n -eq 1 ]; then while [ $(wc -l < earlier.txt) -lt 2 ]; do sleep 0.1; done; exit 1; fi; \
             test -e earlier-ready && echo yes > later-second.txt || echo no > later-second.txt; \
             sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    let a = s
        .enter_environment(&earlier, &earlier.resolved_symtab, None, None)
        .await
        .unwrap();
    let b = s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
        .unwrap();
    let (state, out) = task(
        &mut s,
        "touch earlier-exit; while [ ! -e later-second.txt ]; do sleep 0.1; done; cat later-second.txt",
    )
    .await;
    assert_eq!((state, out.as_str()), (ActionState::Success, "yes"));
    s.exit_environment(&b, None, false, None).await.unwrap();
    s.exit_environment(&a, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 6: exiting only an Environment entered after the daemon's,
/// with `keep_session_running`, leaves the daemon supervised.
#[tokio::test]
async fn exiting_a_later_environment_keeps_the_daemon_supervised() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let d = s
        .enter_environment(
            &daemon_env(
                "Cache",
                "echo 'openjd_service_ready: up'; sleep 600",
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
    later.script.as_mut().unwrap().actions.on_daemon_run = None;
    later.script.as_mut().unwrap().actions.on_enter = Some(action("true"));
    let l = s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
        .unwrap();
    s.exit_environment(&l, None, true, None).await.unwrap();
    assert_eq!(s.daemon_state(&d), Some(DaemonState::Ready));
    s.exit_environment(&d, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 5 and 6: a FAILED daemon stays FAILED, and the Session
/// failed, once its Environment's exit has begun.
#[tokio::test]
async fn a_failed_daemon_stays_failed_after_the_exit_begins() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let id = s
        .enter_environment(
            &daemon_env("Fragile", "exit 5", serde_json::json!({ "type": "STDOUT" })),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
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
    s.begin_environment_exit(&id).unwrap();
    assert!(matches!(
        s.daemon_state(&id),
        Some(DaemonState::Failed { .. })
    ));
    assert_eq!(s.state(), SessionState::ReadyEnding);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 7: `openjd_progress` and `openjd_status` from onDaemonRun are
/// logged and ignored.
#[tokio::test]
async fn a_daemons_progress_and_status_are_ignored() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let id = s
        .enter_environment(
            &daemon_env(
                "Chatty",
                "echo 'openjd_progress: 50'; echo 'openjd_status: warming'; \
                 sleep 0.2; echo 'openjd_service_ready: up'; sleep 600",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        for what in ["openjd_progress", "openjd_status"] {
            let line = format!(
                "[Chatty onDaemonRun] Ignoring {what} from Environment 'Chatty' daemon onDaemonRun: \
                 it reports no progress or status"
            );
            assert!(bodies.contains(&line.as_str()), "{line} not in {bodies:#?}");
        }
    });
}

/// §4.6 constraint 3, checked when the Session enters an Environment that
/// did not come from job creation: more than 10 ports, or a name declared
/// twice, fails the entry before any number is allocated.
#[tokio::test]
async fn too_many_or_duplicate_ports_fail_the_entry() {
    for (ports, expected) in [
        (
            serde_json::Value::Array(
                (0..11)
                    .map(|i| serde_json::json!({ "name": format!("p{i}") }))
                    .collect(),
            ),
            "Environment 'Cache' declares 11 daemon ports; at most 10 are allowed",
        ),
        (
            serde_json::json!([{ "name": "main" }, { "name": "main", "protocol": "UDP" }]),
            "Environment 'Cache': port 'main' is declared more than once",
        ),
        (
            // An unchecked name is shown cut to 64 characters.
            serde_json::json!([{ "name": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" }, { "name": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" }]),
            "Environment 'Cache': port 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx...' is declared more than once",
        ),
    ] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = with_ports(
            daemon_env(
                "Cache",
                "sleep 600",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            ports,
        );
        match s.enter_environment(&env, &env.resolved_symtab, None, None).await {
            Err(SessionError::Runtime(message)) => assert_eq!(message, expected),
            other => panic!("expected a Runtime error, got {other:?}"),
        }
        let id = s.environments_entered()[0].clone();
        assert_eq!(s.daemon_state(&id), None);
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}

/// Whether the process runs: it exists and is not a zombie (one killed
/// while no runtime polls its waiter stays unreaped).
fn pid_alive(pid: &str) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => false,
    }
}

/// A Session cleaned up and dropped without exiting a daemon's Environment,
/// with its runtime dropped right after, leaves no daemon process running:
/// cleanup kills the daemon's process tree itself, without the runtime.
#[test]
fn cleanup_without_exit_kills_the_daemon_without_the_runtime() {
    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let pid_file = outside.path().join("pid");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Held",
        &format!(
            "trap '' TERM; echo $$ > {}; echo 'openjd_service_ready: up'; while true; do sleep 0.1; done",
            pid_file.display()
        ),
        serde_json::json!({ "type": "STDOUT" }),
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(
        serde_json::from_value(serde_json::json!({
            "mode": "NOTIFY_THEN_TERMINATE",
            "notifyPeriodInSeconds": 30
        }))
        .unwrap(),
    );
    rt.block_on(async {
        s.enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    });
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    assert!(pid_alive(&pid));
    // The runtime is idle here: nothing but cleanup itself can stop it.
    s.cleanup();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!pid_alive(&pid), "daemon {pid} outlived cleanup");
    drop(s);
    drop(rt);
}

/// §4.6 item 7: a value a running daemon asks to redact with
/// `openjd_redacted_env` is redacted from the next Task's output.
#[tokio::test]
async fn a_running_daemons_redacted_value_is_redacted_from_later_tasks() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let redacting = openjd_model::ModelProfile::new(openjd_model::SpecificationRevision::V2023_09)
        .with_extensions(
            [openjd_model::ModelExtension::RedactedEnvVars]
                .into_iter()
                .collect(),
        );
    // The Session's profile lacks the extension; the Environment's own has
    // it, and decides (§4.6 item 7, as for onEnter).
    let mut s = session(&root);
    let id = s
        .enter_environment_with_profile(
            &daemon_env(
                "Secret",
                "echo 'openjd_redacted_env: TOKEN=hunter2xyz'; echo 'openjd_service_ready: up'; sleep 600",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
            Some(&redacting),
        )
        .await
        .unwrap();
    let (state, out) = task(&mut s, "echo leaked=hunter2xyz").await;
    assert_eq!(
        (state, out.as_str()),
        (ActionState::Success, "leaked=********")
    );
    s.exit_environment(&id.0, None, false, None).await.unwrap();
    s.cleanup();
    // The Environment's profile declares the extension: no warning that it
    // does not.
    testing_logger::validate(|logs| {
        assert!(!logs.iter().any(|l| l
            .body
            .contains("REDACTED_ENV_VARS extension is not declared")));
    });
}

/// Refusals of an Environment that did not come from job creation, each a
/// failed entry with no daemon supervised.
#[tokio::test]
async fn malformed_daemon_environments_fail_the_entry() {
    let tcp = serde_json::json!({ "type": "TCP_CONNECT" });
    let cases: Vec<(Environment, &str)> =
        vec![
        (
            with_ports(daemon_env("Cache", "sleep 600", tcp.clone()), serde_json::json!([])),
            "Environment 'Cache' declares an empty list of daemon ports; give at least one, or \
             leave ports out",
        ),
        (
            with_ports(
                daemon_env("Cache", "sleep 600", tcp.clone()),
                serde_json::json!([{ "name": "u", "protocol": "UDP" }]),
            ),
            "Environment 'Cache': the TCP_CONNECT healthCheck has no TCP port to probe",
        ),
        (
            daemon_env("Cache", "sleep 600", tcp.clone()),
            "Environment 'Cache': the TCP_CONNECT healthCheck has no TCP port to probe",
        ),
        (
            with_ports(
                daemon_env(
                    "Cache",
                    "sleep 600",
                    serde_json::json!({ "type": "TCP_CONNECT", "ports": ["u"] }),
                ),
                serde_json::json!([{ "name": "u", "protocol": "UDP" }]),
            ),
            "Environment 'Cache': the TCP_CONNECT healthCheck names port 'u', which is not a \
             TCP port of its ports",
        ),
        (
            with_ports(
                daemon_env("Cache", "sleep 600", serde_json::json!({ "type": "STDOUT" })),
                serde_json::json!([{ "name": "a.b" }]),
            ),
            "Environment 'Cache': port name 'a.b' is not an identifier",
        ),
        (
            daemon_env("Cache", "sleep 600", serde_json::json!({ "type": "COMMAND" })),
            "Environment 'Cache' has a COMMAND healthCheck but defines no onDaemonHealthCheck",
        ),
        // §4.6 constraint 4: 1 to 10 port names in the check, none twice.
        (
            with_ports(
                daemon_env(
                    "Cache",
                    "sleep 600",
                    serde_json::json!({ "type": "TCP_CONNECT", "ports": [] }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            "Environment 'Cache': the TCP_CONNECT healthCheck gives 0 ports; give 1 to 10, or \
             leave ports out",
        ),
        (
            with_ports(
                daemon_env(
                    "Cache",
                    "sleep 600",
                    serde_json::json!({ "type": "TCP_CONNECT", "ports": vec!["main"; 11] }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            "Environment 'Cache': the TCP_CONNECT healthCheck gives 11 ports; give 1 to 10, or \
             leave ports out",
        ),
        (
            with_ports(
                daemon_env(
                    "Cache",
                    "sleep 600",
                    serde_json::json!({ "type": "TCP_CONNECT", "ports": ["main", "aux", "main"] }),
                ),
                serde_json::json!([{ "name": "main" }, { "name": "aux" }]),
            ),
            "Environment 'Cache': the TCP_CONNECT healthCheck gives port 'main' more than once",
        ),
    ];
    for (env, expected) in cases {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        match s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
        {
            Err(SessionError::Runtime(message)) => assert_eq!(message, expected),
            other => panic!("expected {expected:?}, got {other:?}"),
        }
        let id = s.environments_entered()[0].clone();
        assert_eq!(s.daemon_state(&id), None);
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}

/// §4.6.3: a daemon entered after a wrapping Environment that lacks the
/// daemon hooks fails the entry rather than running unwrapped.
#[tokio::test]
async fn a_wrapper_without_daemon_hooks_fails_the_entry() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut wrapper = daemon_env("Wrapper", "true", serde_json::json!({ "type": "STDOUT" }));
    wrapper.health_check = None;
    wrapper.script.as_mut().unwrap().actions.on_daemon_run = None;
    wrapper.script.as_mut().unwrap().actions.on_wrap_task_run = Some(action("true"));
    let w = s
        .enter_environment(&wrapper, &wrapper.resolved_symtab, None, None)
        .await
        .unwrap();
    let inner = daemon_env(
        "Inner",
        "sleep 600",
        serde_json::json!({ "type": "STDOUT" }),
    );
    match s
        .enter_environment(&inner, &inner.resolved_symtab, None, None)
        .await
    {
        Err(SessionError::Runtime(message)) => assert_eq!(
            message,
            "Environment 'Inner' runs a daemon after the wrapping Environment 'Wrapper', which \
             does not define onWrapDaemonRun and onWrapDaemonHealthCheck (Template Schemas \
             §4.6.3)"
        ),
        other => panic!("got {other:?}"),
    }
    let i = s.environments_entered()[1].clone();
    s.exit_environment(&i, None, false, None).await.unwrap();
    s.exit_environment(&w, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 constraint 3: exactly 10 ports are accepted.
#[tokio::test]
async fn ten_ports_are_allocated() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let ports = serde_json::Value::Array(
        (0..10)
            .map(|i| serde_json::json!({ "name": format!("p{i}") }))
            .collect(),
    );
    let env = with_ports(
        daemon_env(
            "Cache",
            "echo 'openjd_service_ready: up'; sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        ports,
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    s.exit_environment(&id, None, true, None).await.unwrap();
    // A TCP_CONNECT check may name all 10 (§4.6 constraint 4): the entry
    // resolves and the daemon is supervised.
    let names: Vec<String> = (0..10).map(|i| format!("p{i}")).collect();
    let probed = with_ports(
        daemon_env(
            "Probed",
            "sleep 600",
            serde_json::json!({ "type": "TCP_CONNECT", "ports": names }),
        ),
        env.ports
            .as_ref()
            .map(|p| serde_json::to_value(p).unwrap())
            .unwrap(),
    );
    let id = s
        .enter_environment(&probed, &probed.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Unready));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 4 and 5: re-entries use the restarts of the entry. A daemon
/// with ports that always exits before READY, with maxRestarts 1, is entered
/// twice and then FAILED.
#[tokio::test]
async fn re_entries_count_against_max_restarts() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env("Cache", "exit 1", serde_json::json!({ "type": "STDOUT" })),
                serde_json::json!([{ "name": "main" }]),
            ),
            |a| a.on_enter = Some(action("echo x >> enters.txt")),
        ),
        "1",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        s.run_task(
            "Task",
            &step("true"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        ),
    )
    .await
    .expect("the re-entries end");
    match r {
        Err(SessionError::EnvironmentDaemonFailed { reason, .. }) => assert_eq!(
            reason,
            "onDaemonRun exited before it was READY (exit code: 1); 1 of 1 restart(s) used \
             (restartPolicy.maxRestarts)"
        ),
        other => panic!("got {other:?}"),
    }
    assert_eq!(read(&s, "enters.txt").lines().count(), 2);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 2 and 3: once a READY daemon reports `openjd_fail`, no Task
/// starts until the relaunched instance is READY, even while the failed
/// instance takes its notify period to exit.
#[tokio::test]
async fn the_gate_closes_when_a_ready_daemon_fails() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = with_max_restarts(
        daemon_env(
            "Cache",
            "trap '' TERM; echo x >> instances.txt; n=$(wc -l < instances.txt); \
             if [ $n -ge 2 ]; then touch second; fi; echo 'openjd_service_ready: up'; \
             if [ $n -eq 1 ]; then while [ ! -e go ]; do sleep 0.1; done; echo 'openjd_fail: broken'; fi; \
             while true; do sleep 0.1; done",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(
        serde_json::from_value(serde_json::json!({
            "mode": "NOTIFY_THEN_TERMINATE",
            "notifyPeriodInSeconds": 3
        }))
        .unwrap(),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(
        task(&mut s, "touch go; sleep 1").await.0,
        ActionState::Success
    );
    let (state, out) = task(&mut s, "test -e second && echo second || echo first").await;
    assert_eq!((state, out.as_str()), (ActionState::Success, "second"));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        let bodies: Vec<_> = logs.iter().map(|l| l.body.as_str()).collect();
        for expected in [
            "[Cache onDaemonRun] Launching onDaemonRun (launch 1).",
            "[Cache onDaemonRun] Launching onDaemonRun (launch 2).",
            "Waiting for Environment 'Cache' daemon to be READY",
            "[Cache onDaemonRun] Relaunching Environment 'Cache' daemon in place (restart 1 \
             of 1): onDaemonRun reported openjd_fail: broken",
        ] {
            assert!(
                bodies.iter().any(|b| b.contains(expected)),
                "no {expected:?}"
            );
        }
    });
}

/// §4.6 item 6: once the exit begins the daemon is no longer probed.
#[tokio::test]
async fn probing_stops_when_the_exit_begins() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Probed",
        "touch up; sleep 600",
        serde_json::json!({
            "type": "COMMAND",
            "readinessIntervalSeconds": 1,
            "healthIntervalSeconds": 1
        }),
    );
    env.script.as_mut().unwrap().actions.on_daemon_health_check =
        Some(action("echo x >> probes.txt; test -e up"));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "sleep 1.5").await.0, ActionState::Success);
    s.begin_environment_exit(&id).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = read(&s, "probes.txt").lines().count();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(read(&s, "probes.txt").lines().count(), before);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 5 and 6: an exit with `keep_session_running` false begins
/// the exit of every daemon, so an earlier daemon that exits during a
/// later Environment's onExit is no failure.
#[tokio::test]
async fn an_ending_exit_ends_the_supervision_of_every_daemon() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let d = s
        .enter_environment(
            &daemon_env(
                "Cache",
                "echo 'openjd_service_ready: up'; while [ ! -e exit-now ]; do sleep 0.1; done; exit 2",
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
    later.script.as_mut().unwrap().actions.on_daemon_run = None;
    later.script.as_mut().unwrap().actions.on_exit = Some(action("touch exit-now; sleep 1"));
    let l = s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
        .unwrap();
    s.exit_environment(&l, None, false, None).await.unwrap();
    assert_eq!(s.daemon_state(&d), Some(DaemonState::Stopping));
    s.exit_environment(&d, None, false, None).await.unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        assert!(
            !logs.iter().any(|l| l.body.contains("is FAILED")),
            "a daemon was FAILED"
        );
    });
}

/// §4.6 item 8: a health-check invocation canceled with
/// NOTIFY_THEN_TERMINATE sees no cancel_info.json either.
#[tokio::test]
async fn a_notify_cancel_of_a_health_check_writes_no_cancel_info() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Probed",
        "touch up; sleep 600",
        serde_json::json!({
            "type": "COMMAND",
            "readinessIntervalSeconds": 1,
            "healthIntervalSeconds": 1
        }),
    );
    let mut check = action(
        // Fails until the daemon is up; the first invocation after that
        // succeeds (READY), and the next one waits to be canceled.
        "test -e up || exit 1; if [ -e checking ]; then trap 'test -e cancel_info.json && echo yes > seen.txt || echo no > seen.txt; exit 0' TERM; touch in-check; while true; do sleep 0.1; done; fi; touch checking",
    );
    check.cancelation = Some(
        serde_json::from_value(serde_json::json!({
            "mode": "NOTIFY_THEN_TERMINATE",
            "notifyPeriodInSeconds": 10
        }))
        .unwrap(),
    );
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(check);
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(
        task(&mut s, "while [ ! -e in-check ]; do sleep 0.1; done")
            .await
            .0,
        ActionState::Success
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert_eq!(read(&s, "seen.txt").trim(), "no");
    s.cleanup();
}

/// §4.6 item 5: an onEnter canceled by an earlier daemon that became
/// FAILED fails with a reason that names the daemon.
#[tokio::test]
async fn an_on_enter_canceled_by_a_failed_daemon_names_it() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let d = s
        .enter_environment(
            &daemon_env(
                "Fragile",
                "echo 'openjd_service_ready: up'; while [ ! -e exit-now ]; do sleep 0.1; done; exit 4",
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
    later.script.as_mut().unwrap().actions.on_daemon_run = None;
    later.script.as_mut().unwrap().actions.on_enter = Some(action("touch exit-now; sleep 30"));
    match s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
    {
        Err(e @ SessionError::EnvironmentScriptFailed { .. }) => assert!(
            e.to_string().ends_with(
                "; canceled: Environment 'Fragile' daemon is FAILED: onDaemonRun exited (exit \
                 code: 4); 0 of 0 restart(s) used (restartPolicy.maxRestarts)"
            ),
            "{e}"
        ),
        other => panic!("got {other:?}"),
    }
    let l = s.environments_entered()[1].clone();
    s.exit_environment(&l, None, false, None).await.unwrap();
    s.exit_environment(&d, None, false, None).await.unwrap();
    s.cleanup();
}

/// The NOTIFY_THEN_TERMINATE cancelation the daemon tests use to make a
/// process outlive a polite cancel.
pub(super) fn notify_cancel(seconds: u64) -> openjd_model::job::CancelationMode {
    serde_json::from_value(serde_json::json!({
        "mode": "NOTIFY_THEN_TERMINATE",
        "notifyPeriodInSeconds": seconds
    }))
    .unwrap()
}

fn redacting() -> openjd_model::ModelProfile {
    openjd_model::ModelProfile::new(openjd_model::SpecificationRevision::V2023_09).with_extensions(
        [openjd_model::ModelExtension::RedactedEnvVars]
            .into_iter()
            .collect(),
    )
}

/// §4.6 item 7: a value the daemon asks to redact while a Task runs is
/// redacted from that Task's later output, and from a later Environment's
/// onExit, which no wait for daemons precedes.
#[tokio::test]
async fn a_value_redacted_while_a_task_runs_is_redacted_from_it_and_from_on_exit() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let d = s
        .enter_environment_with_profile(
            &daemon_env(
                "Secret",
                "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.05; done; \
                 echo 'openjd_redacted_env: TOKEN=hunter2xyz'; sleep 0.5; touch emitted; \
                 while [ ! -e go2 ]; do sleep 0.05; done; \
                 echo 'openjd_redacted_env: OTHER=swordfish42'; sleep 0.5; touch emitted2; sleep 600",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
            Some(&redacting()),
        )
        .await
        .unwrap();
    let (state, out) = task(
        &mut s,
        "echo before=hunter2xyz; touch go; while [ ! -e emitted ]; do sleep 0.05; done; \
         echo after=hunter2xyz",
    )
    .await;
    assert_eq!(state, ActionState::Success);
    assert_eq!(out, "before=hunter2xyz\nafter=********");
    // Session::redact knows the value at once too.
    assert_eq!(s.redact("token hunter2xyz"), "token ********");
    let mut later = daemon_env("Later", "true", serde_json::json!({ "type": "STDOUT" }));
    later.health_check = None;
    later.script.as_mut().unwrap().actions.on_daemon_run = None;
    later.script.as_mut().unwrap().actions.on_exit = Some(action(
        "touch go2; while [ ! -e emitted2 ]; do sleep 0.05; done; echo exit-leak=swordfish42",
    ));
    let l = s
        .enter_environment(&later, &later.resolved_symtab, None, None)
        .await
        .unwrap();
    let out = s.exit_environment(&l, None, true, None).await.unwrap();
    assert_eq!(out.trim(), "exit-leak=********");
    s.exit_environment(&d.0, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 7: a value `onDaemonHealthCheck` asks to redact is redacted
/// from later Tasks too.
#[tokio::test]
async fn a_health_checks_redacted_value_is_redacted_from_later_tasks() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Probed",
        "touch up; sleep 600",
        serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
    );
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(action(
        "echo 'openjd_redacted_env: TOKEN=hcsecret77'; test -e up",
    ));
    let id = s
        .enter_environment_with_profile(&env, &env.resolved_symtab, None, None, Some(&redacting()))
        .await
        .unwrap();
    let (state, out) = task(&mut s, "echo leaked=hcsecret77").await;
    assert_eq!(
        (state, out.as_str()),
        (ActionState::Success, "leaked=********")
    );
    s.exit_environment(&id.0, None, false, None).await.unwrap();
    s.cleanup();
}

/// A Session cleaned up with a health check's invocation running kills that
/// invocation too, without the runtime.
#[test]
fn cleanup_kills_a_running_health_check() {
    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let pid_file = outside.path().join("check-pid");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Probed",
        "touch up; sleep 600",
        serde_json::json!({
            "type": "COMMAND",
            "readinessIntervalSeconds": 1,
            "healthIntervalSeconds": 1
        }),
    );
    let mut check = action(&format!(
        "if [ -e hang ]; then trap '' TERM; echo $$ > {}; while true; do sleep 0.1; done; fi; test -e up",
        pid_file.display()
    ));
    check.cancelation = Some(notify_cancel(30));
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(check);
    rt.block_on(async {
        s.enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        let wait = format!(
            "touch hang; while [ ! -s {} ]; do sleep 0.05; done",
            pid_file.display()
        );
        assert_eq!(task(&mut s, &wait).await.0, ActionState::Success);
    });
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    assert!(pid_alive(&pid));
    s.cleanup();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!pid_alive(&pid), "health check {pid} outlived cleanup");
    drop(s);
    drop(rt);
}

/// A Session dropped without cleanup kills its daemon and releases the
/// daemon's numbers in a shared HostPorts.
#[test]
fn dropping_a_session_kills_the_daemon_and_releases_its_ports() {
    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let pid_file = outside.path().join("pid");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let host = HostPorts::new();
    let mut s = session(&root).with_host_ports(host.clone());
    let mut env = with_variables(
        with_ports(
            daemon_env(
                "Held",
                &format!(
                    "trap '' TERM; echo $$ > {}; echo 'openjd_service_ready: up'; while true; do sleep 0.1; done",
                    pid_file.display()
                ),
                serde_json::json!({ "type": "STDOUT" }),
            ),
            serde_json::json!([{ "name": "main" }]),
        ),
        &[("HELD_PORT", "{{ Env.Port.main }}")],
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(notify_cancel(30));
    let port: u16 = rt.block_on(async {
        s.enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        let (state, port) = task(&mut s, "echo $HELD_PORT").await;
        assert_eq!(state, ActionState::Success);
        port.parse().unwrap()
    });
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    assert!(host.contains(openjd_model::job::ServicePortProtocol::Tcp, port));
    drop(s);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!pid_alive(&pid), "daemon {pid} outlived the Session");
    assert!(!host.contains(openjd_model::job::ServicePortProtocol::Tcp, port));
    drop(rt);
}

/// §4.6 item 4: the runtime pauses before each relaunch in place, so a
/// daemon that exits at once is not relaunched in a tight loop.
#[tokio::test]
async fn relaunches_in_place_are_paced() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        daemon_env(
            "Flapping",
            "echo x >> launches.txt; exit 1",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "3",
    );
    let started = std::time::Instant::now();
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = s
        .run_task(
            "Task",
            &step("true"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await;
    assert!(
        matches!(r, Err(SessionError::EnvironmentDaemonFailed { .. })),
        "{r:?}"
    );
    assert_eq!(read(&s, "launches.txt").lines().count(), 4);
    // Three pauses of 250 ms: at least 750 ms, and not much more.
    assert!(
        started.elapsed() >= Duration::from_millis(750)
            && started.elapsed() < Duration::from_secs(5),
        "3 relaunches took {:?}",
        started.elapsed()
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A daemon that redirects its output and goes on running stays READY: the
/// end of its output is not its exit.
#[tokio::test]
async fn a_daemon_that_redirects_its_output_keeps_running() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = with_max_restarts(
        daemon_env(
            "Quiet",
            "echo started; exec > daemon.log 2>&1; touch up; sleep 600",
            serde_json::json!({
                "type": "COMMAND",
                "readinessIntervalSeconds": 1,
                "healthIntervalSeconds": 1
            }),
        ),
        "0",
    );
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(action("test -e up"));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "sleep 7").await.0, ActionState::Success);
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    let exit = tokio::time::timeout(
        Duration::from_secs(30),
        s.exit_environment(&id, None, false, None),
    )
    .await
    .expect("the exit cancels the quiet daemon");
    exit.unwrap();
    s.cleanup();
}

/// A daemon that exits leaving a child in the background does not leave
/// the child running: the rest of its process group is killed when it
/// exits, whether its output is still open or was redirected.
#[tokio::test]
async fn a_daemons_background_child_does_not_outlive_it() {
    for (daemon, restarts) in [
        ("sleep 1000 >/dev/null 2>&1 & echo $! >> children; exit 1", "0"),
        (
            "echo 'openjd_service_ready: up'; exec >/dev/null 2>&1; sleep 1000 & echo $! >> children; \
             sleep 1; exit 1",
            "1",
        ),
    ] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = with_max_restarts(
            daemon_env("Fork", daemon, serde_json::json!({ "type": "STDOUT" })),
            restarts,
        );
        let id = s.enter_environment(&env, &env.resolved_symtab, None, None).await.unwrap();
        let _ = tokio::time::timeout(
            Duration::from_secs(60),
            s.run_task("Task", &step("sleep 5"), None, &crate::symbol_tables::empty_symbol_table(), None),
        )
        .await
        .expect("the Task ends");
        let children = read(&s, "children");
        assert!(!children.trim().is_empty(), "{daemon}");
        s.exit_environment(&id, None, false, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let alive: Vec<_> = children.lines().filter(|p| pid_alive(p)).collect();
        assert!(alive.is_empty(), "{daemon}: children {alive:?} outlived it");
        s.cleanup();
    }
}

/// §4.6 items 2 and 3: a daemon that exits while a child it started holds
/// its output open has exited, a failure; the ready line the child prints
/// afterwards does not make it READY.
#[tokio::test]
async fn a_daemon_exits_even_while_a_child_holds_its_output() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Leaky",
        "(sleep 1; echo 'openjd_service_ready: late'; sleep 30) & exit 0",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        s.run_task(
            "Task",
            &step("true"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        ),
    )
    .await
    .expect("the Task ends");
    match r {
        Err(SessionError::EnvironmentDaemonFailed { reason, .. }) => assert_eq!(
            reason,
            "onDaemonRun exited before it was READY (exit code: 0); 0 of 0 restart(s) used \
             (restartPolicy.maxRestarts)"
        ),
        other => panic!("got {other:?}"),
    }
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// Template Schemas §5.3.2: NOTIFY_THEN_TERMINATE gives the process its
/// whole notify period, longer than the output's drain time and the exit
/// grace together, for a daemon with its output open or redirected and
/// for a Task.
#[tokio::test]
async fn a_notify_period_longer_than_the_drain_is_honored() {
    // The handler outlasts 6 s: the drain after the cancel and the 5 s exit
    // grace together.
    let handler = "trap 'sleep 6.5; touch finished; exit 0' TERM";
    for daemon in [
        format!("{handler}; echo 'openjd_service_ready: up'; while :; do sleep 0.1; done"),
        format!(
            "{handler}; echo 'openjd_service_ready: up'; exec >/dev/null 2>&1; while :; do sleep 0.1; done"
        ),
    ] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let mut env = daemon_env("Slow", &daemon, serde_json::json!({ "type": "STDOUT" }));
        env.script.as_mut().unwrap().actions.on_daemon_run.as_mut().unwrap().cancelation =
            Some(notify_cancel(15));
        let id = s.enter_environment(&env, &env.resolved_symtab, None, None).await.unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        s.exit_environment(&id, None, false, None).await.unwrap();
        assert!(
            s.working_directory().join("finished").exists(),
            "{daemon}: killed inside its notify period"
        );
        s.cleanup();
    }

    // A Task, with its output open, or closed by its handler.
    for task_script in [
        format!("{handler}; touch started; while :; do sleep 0.1; done"),
        "trap 'exec >/dev/null 2>&1; sleep 6.5; touch finished; exit 0' TERM; touch started; \
         while :; do sleep 0.1; done"
            .to_string(),
    ] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let mut script = step(&task_script);
        script.actions.on_run.cancelation = Some(notify_cancel(15));
        let cancel = s.cancel_handle();
        let dir = s.working_directory().to_path_buf();
        let canceler = tokio::spawn(async move {
            while !dir.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            cancel.cancel(None, false);
        });
        let r = s
            .run_task(
                "Task",
                &script,
                None,
                &crate::symbol_tables::empty_symbol_table(),
                None,
            )
            .await
            .unwrap();
        canceler.await.unwrap();
        assert_eq!(r.state, ActionState::Canceled);
        assert!(
            s.working_directory().join("finished").exists(),
            "{task_script}: killed inside its notify period"
        );
        s.cleanup();
    }
}

/// §4.6 item 7: a value a Task asks to redact is redacted from the output
/// of a daemon that is already running.
#[tokio::test]
async fn a_tasks_redacted_value_is_redacted_from_a_running_daemon() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root).with_profile(redacting());
    let id = s
        .enter_environment(
            &daemon_env(
                "Echo",
                "echo 'openjd_service_ready: up'; while :; do cat leak 2>/dev/null && touch echoed; sleep 0.1; done",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let (state, _) = task(
        &mut s,
        "echo 'openjd_redacted_env: TOK=s3cr3tqq'; echo s3cr3tqq > leak; rm -f echoed; \
         while [ ! -e echoed ]; do sleep 0.05; done; rm -f echoed; \
         while [ ! -e echoed ]; do sleep 0.05; done",
    )
    .await;
    assert_eq!(state, ActionState::Success);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        let leaked: Vec<_> = logs
            .iter()
            .filter(|l| l.body.contains("s3cr3tqq"))
            .collect();
        assert!(
            leaked.is_empty(),
            "{:?}",
            leaked.iter().map(|l| &l.body).collect::<Vec<_>>()
        );
        assert!(logs.iter().any(|l| l.body == "[Echo onDaemonRun] ********"));
    });
}

/// §4.6 item 7, with the Session's one redaction set: a multi-line value a
/// Task registers is redacted from a running daemon's output in every form
/// the Task's filter holds it (the first and last parts as substrings, the
/// inner line as a whole line), with and without `REDACTED_ENV_VARS`. The
/// daemon prints the parts from a file the Task writes with `rev`, so no
/// command line carries them.
#[tokio::test]
async fn every_form_of_a_tasks_multi_line_value_is_redacted_from_a_running_daemon() {
    testing_logger::setup();
    for profile in [Some(redacting()), None] {
        let root = TempDir::new().unwrap();
        let mut s = match &profile {
            Some(p) => session(&root).with_profile(p.clone()),
            None => session(&root),
        };
        let id = s
            .enter_environment(
                &daemon_env(
                    "Echo",
                    "echo 'openjd_service_ready: up'; \
                     while :; do cat leak 2>/dev/null && touch echoed; sleep 0.1; done",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
            .unwrap();
        let (state, _) = task(
            &mut s,
            "printf '%s\\n' 'openjd_redacted_env: \"M=firstQQ7\\nmiddleQQ8\\nlastQQ9\"'; \
             { echo 8QQelddim; echo 'z 9QQtsal y 7QQtsrif x'; } | rev > leak; rm -f echoed; \
             while [ ! -e echoed ]; do sleep 0.05; done; rm -f echoed; \
             while [ ! -e echoed ]; do sleep 0.05; done",
        )
        .await;
        assert_eq!(state, ActionState::Success, "{profile:?}");
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        let leaked: Vec<&&str> = bodies
            .iter()
            .filter(|b| {
                ["firstQQ7", "middleQQ8", "lastQQ9"]
                    .iter()
                    .any(|v| b.contains(v))
            })
            .collect();
        assert!(leaked.is_empty(), "{leaked:?}");
        // Both Sessions' daemons printed both lines at least once.
        assert!(
            bodies
                .iter()
                .filter(|b| **b == "[Echo onDaemonRun] ********")
                .count()
                >= 2,
            "{bodies:?}"
        );
        assert!(
            bodies
                .iter()
                .filter(|b| **b == "[Echo onDaemonRun] x ******** y ******** z")
                .count()
                >= 2,
            "{bodies:?}"
        );
    });
}

/// §4.6 item 7: a multi-line value an Environment's `onEnter` registered
/// before the Session started its first daemon, and so before it shared a
/// redaction set, is redacted from the daemon's output, and a later Task's,
/// in every form: the set starts with the Session's values in every form a
/// filter holds them. The daemon and the Task print the parts from a file
/// built with `rev`, so no command line carries them.
#[tokio::test]
async fn a_multi_line_value_registered_before_the_first_daemon_is_redacted_in_every_form() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root).with_profile(redacting());
    let mut pre = daemon_env("Pre", "true", serde_json::json!({ "type": "STDOUT" }));
    pre.health_check = None;
    pre.script.as_mut().unwrap().actions.on_daemon_run = None;
    pre.script.as_mut().unwrap().actions.on_enter = Some(action(
        "printf '%s\\n' 'openjd_redacted_env: \"M=firstQS7\\nmiddleQS8\\nlastQS9\"'; \
         { echo 8SQelddim; echo 'z 9SQtsal y 7SQtsrif x'; } | rev > leak",
    ));
    let first = s
        .enter_environment(&pre, &pre.resolved_symtab, None, None)
        .await
        .unwrap();
    let echo = s
        .enter_environment(
            &daemon_env(
                "Echo",
                "echo 'openjd_service_ready: up'; \
                 while :; do cat leak && touch echoed; sleep 0.1; done",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let (state, _) = task(
        &mut s,
        "cat leak; rm -f echoed; while [ ! -e echoed ]; do sleep 0.05; done",
    )
    .await;
    assert_eq!(state, ActionState::Success);
    s.exit_environment(&echo, None, false, None).await.unwrap();
    s.exit_environment(&first, None, false, None).await.unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        let leaked: Vec<&&str> = bodies
            .iter()
            .filter(|b| {
                ["firstQS7", "middleQS8", "lastQS9"]
                    .iter()
                    .any(|v| b.contains(v))
            })
            .collect();
        assert!(leaked.is_empty(), "{leaked:?}");
        assert!(
            bodies.contains(&"[Echo onDaemonRun] x ******** y ******** z"),
            "{bodies:?}"
        );
        assert!(
            bodies.contains(&"[Echo onDaemonRun] ********"),
            "{bodies:?}"
        );
    });
}

/// A health check invocation that redirects its output and takes longer
/// than the 5 s grace still decides the check: it is not killed when its
/// output ends.
#[tokio::test]
async fn a_health_check_that_redirects_its_output_is_waited_for() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Probed",
        "sleep 600",
        serde_json::json!({
            "type": "COMMAND",
            "readinessIntervalSeconds": 1,
            "readinessTimeoutSeconds": 30
        }),
    );
    env.script.as_mut().unwrap().actions.on_daemon_health_check =
        Some(action("exec >/dev/null 2>&1; sleep 6; touch checked"));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let (state, out) = task(&mut s, "test -e checked && echo checked").await;
    assert_eq!((state, out.as_str()), (ActionState::Success, "checked"));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 2: a ready line read after onDaemonRun has exited, from a
/// child that left its process group, does not make the daemon READY, and
/// the output is drained for only a short time after the exit.
#[tokio::test]
async fn a_ready_line_after_the_exit_is_not_honored() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Leaky",
        "setsid sh -c 'sleep 0.8; echo \"openjd_service_ready: late\"; sleep 15' & sleep 0.5; exit 0",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let started = Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        s.run_task(
            "Task",
            &step("echo ran"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        ),
    )
    .await
    .expect("the Task ends");
    match r {
        Err(SessionError::EnvironmentDaemonFailed { reason, .. }) => assert_eq!(
            reason,
            "onDaemonRun exited before it was READY (exit code: 0); 0 of 0 restart(s) used \
             (restartPolicy.maxRestarts)"
        ),
        other => panic!("got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "the drain after the exit took {:?}",
        started.elapsed()
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// Run `script` as a Task with NOTIFY_THEN_TERMINATE(`notify`), cancel it
/// once it has touched `started` with each of `limits` in turn, 1 s apart,
/// and return its state and how long it took after the last cancel.
async fn cancel_task_with(
    script: &str,
    notify: u64,
    limits: Vec<Option<Duration>>,
) -> (ActionState, Duration) {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut task = step(script);
    task.actions.on_run.cancelation = Some(notify_cancel(notify));
    let cancel = s.cancel_handle();
    let dir = s.working_directory().to_path_buf();
    let canceler = tokio::spawn(async move {
        while !dir.join("started").exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut last = Instant::now();
        for (i, limit) in limits.into_iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            last = Instant::now();
            cancel.cancel(limit, false);
        }
        last
    });
    let r = s
        .run_task(
            "Task",
            &task,
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    let ended = Instant::now();
    let last = canceler.await.unwrap();
    s.cleanup();
    (r.state, ended - last)
}

/// A canceled Task that exits at once ends at once, even while a
/// descendant that left its process group holds its output.
#[tokio::test]
async fn a_canceled_task_that_exits_ends_while_a_descendant_holds_its_output() {
    let (state, took) = cancel_task_with(
        "setsid sh -c 'sleep 15' & trap 'exit 0' TERM; touch started; while :; do sleep 0.1; done",
        20,
        vec![None],
    )
    .await;
    assert_eq!(state, ActionState::Canceled);
    assert!(took < Duration::from_secs(5), "took {took:?}");
}

/// A cancel's time limit bounds the notify period, whether it comes with
/// the first cancel or with a later, urgent one.
#[tokio::test]
async fn a_cancels_time_limit_bounds_the_notify_period() {
    let ignores_term = "trap '' TERM; touch started; while :; do sleep 0.1; done";
    // The bound for each: an urgent cancel kills at once; a 1 s limit
    // kills after 1 s, and the drain then ends at once.
    for (limits, bound) in [
        (vec![Some(Duration::from_secs(1))], Duration::from_secs(4)),
        (vec![None, Some(Duration::ZERO)], Duration::from_millis(900)),
        (
            vec![None, Some(Duration::from_secs(1))],
            Duration::from_secs(4),
        ),
        // A later, longer limit does not extend an earlier, shorter one:
        // the kill comes 3 s after the first cancel, 2 s after the last.
        (
            vec![Some(Duration::from_secs(3)), Some(Duration::from_secs(20))],
            Duration::from_secs(5),
        ),
    ] {
        let (state, took) = cancel_task_with(ignores_term, 30, limits.clone()).await;
        assert_eq!(state, ActionState::Canceled, "{limits:?}");
        assert!(took < bound, "{limits:?}: took {took:?}");
    }
}

/// §4.6 items 2 and 7: an `openjd_redacted_env` read after a daemon's exit,
/// from a child that left its group, is not honored as a message of the
/// daemon's, but its value is still redacted, from later Tasks and by
/// `Session::redact`.
#[tokio::test]
async fn a_redacted_value_read_after_the_exit_is_still_redacted() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        daemon_env(
            "Late",
            "if [ -e relaunched ]; then echo 'openjd_service_ready: again'; sleep 600; fi; \
             touch relaunched; echo 'openjd_service_ready: up'; \
             while [ ! -e go ]; do sleep 0.05; done; \
             setsid sh -c 'sleep 0.3; echo \"openjd_redacted_env: TOKEN=late4321zz\"; touch emitted; sleep 5' & \
             sleep 0.2; exit 0",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    let id = s
        .enter_environment_with_profile(&env, &env.resolved_symtab, None, None, Some(&redacting()))
        .await
        .unwrap();
    let (state, out) = task(
        &mut s,
        "touch go; while [ ! -e emitted ]; do sleep 0.05; done; sleep 0.5; echo after=late4321zz",
    )
    .await;
    assert_eq!(
        (state, out.as_str()),
        (ActionState::Success, "after=********")
    );
    assert_eq!(s.redact("x late4321zz"), "x ********");
    s.exit_environment(&id.0, None, false, None).await.unwrap();
    s.cleanup();
}

/// Wait until `name` exists in the Session's working directory, for at
/// most `within`; whether it does.
pub(super) async fn appears(s: &Session, name: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if s.working_directory().join(name).exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    s.working_directory().join(name).exists()
}

/// §4.6 item 2: a COMMAND probe that succeeds after onDaemonRun has exited
/// does not make the daemon READY, though a child that left the process
/// group still holds the daemon's output (a drain task reads it for a
/// while after the exit).
#[tokio::test]
async fn a_probe_after_the_exit_does_not_make_the_daemon_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Leaky",
        "setsid sh -c 'sleep 0.5; touch marker; sleep 3' & sleep 0.3; exit 1",
        serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
    );
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(action("test -f marker"));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        s.run_task(
            "Task",
            &step("echo ran"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        ),
    )
    .await
    .expect("the Task ends");
    match r {
        Err(SessionError::EnvironmentDaemonFailed { reason, .. }) => assert_eq!(
            reason,
            "onDaemonRun exited before it was READY (exit code: 1); 0 of 0 restart(s) used \
             (restartPolicy.maxRestarts)"
        ),
        other => panic!("got {other:?}"),
    }
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 2 and 4: once a READY daemon has exited, the next Task waits
/// for the relaunched instance to be READY, both when the exit closes the
/// output and when a child that left the process group holds it open.
#[tokio::test]
async fn the_gate_holds_from_the_moment_a_ready_daemon_exits() {
    for child in ["", "setsid sleep 3 & "] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = with_max_restarts(
            daemon_env(
                "Cache",
                &format!(
                    "echo x >> instances.txt; n=$(wc -l < instances.txt); \
                     if [ $n -eq 1 ]; then echo 'openjd_service_ready: up'; {child}\
                     while [ ! -e go ]; do sleep 0.02; done; touch exited; exit 1; fi; \
                     sleep 2; touch ready2; echo 'openjd_service_ready: again'; sleep 600"
                ),
                serde_json::json!({ "type": "STDOUT" }),
            ),
            "1",
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(
            task(
                &mut s,
                "touch go; while [ ! -e exited ]; do sleep 0.02; done; sleep 0.1"
            )
            .await
            .0,
            ActionState::Success
        );
        let (state, out) = task(&mut s, "test -e ready2 && echo yes || echo no").await;
        assert_eq!(
            (state, out.as_str()),
            (ActionState::Success, "yes"),
            "child: {child:?}"
        );
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}

/// §4.6 item 4: a daemon with ports whose probe would succeed only after
/// it has exited was never READY, so its Environment is re-entered rather
/// than the daemon relaunched in place.
#[tokio::test]
async fn a_daemon_ready_only_after_its_exit_is_re_entered() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env(
                    "Cache",
                    "echo x >> instances.txt; n=$(wc -l < instances.txt); \
                     if [ $n -eq 1 ]; then setsid sh -c 'sleep 0.5; touch marker; sleep 3' & \
                     sleep 0.3; exit 1; fi; sleep 600",
                    serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            |a| a.on_enter = Some(action("echo enter >> enters.txt")),
        ),
        "1",
    );
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(action("test -f marker"));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(read(&s, "enters.txt").lines().count(), 2, "one re-entry");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 8 and §9.7.1 rule 5: an onDaemonHealthCheck invocation in
/// flight when onDaemonRun exits is canceled at the exit, though a child
/// that left the process group still holds the daemon's output.
#[tokio::test]
async fn a_health_check_in_flight_is_canceled_at_the_exit() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Probed",
        "setsid sleep 3 & while [ ! -e go ]; do sleep 0.02; done; touch exited; exit 1",
        serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
    );
    let mut check = action(
        "trap 'touch check-canceled; exit 0' TERM; touch in-check; while true; do sleep 0.02; done",
    );
    check.cancelation = Some(notify_cancel(5));
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(check);
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert!(appears(&s, "in-check", Duration::from_secs(30)).await);
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    assert!(appears(&s, "exited", Duration::from_secs(30)).await);
    assert!(
        appears(&s, "check-canceled", Duration::from_millis(600)).await,
        "the check was not canceled within 600 ms of the exit"
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A cancel through the cancel handle while `exit_environment` stops a
/// daemon reaches the daemon: an urgent cancel kills it at once, and a
/// cancel with a time limit ends its notify period at that limit, as for
/// any action.
#[tokio::test]
async fn a_cancel_during_the_exit_reaches_the_daemon() {
    // (the cancels' limits, 1 s apart; the least and most time from the
    // last cancel to the end of the exit)
    for (limits, least, most) in [
        (
            vec![Duration::ZERO],
            Duration::ZERO,
            Duration::from_millis(900),
        ),
        (
            vec![Duration::from_secs(2)],
            Duration::from_millis(1800),
            Duration::from_millis(2900),
        ),
        // A later urgent cancel still applies.
        (
            vec![Duration::from_secs(20), Duration::ZERO],
            Duration::ZERO,
            Duration::from_millis(900),
        ),
        // A later, longer limit does not extend the first: the kill comes
        // 2 s after the first cancel, 1 s after the last.
        (
            vec![Duration::from_secs(2), Duration::from_secs(20)],
            Duration::from_millis(800),
            Duration::from_millis(1900),
        ),
    ] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let mut env = daemon_env(
            "Stubborn",
            "trap '' TERM; echo 'openjd_service_ready: up'; while true; do sleep 0.05; done",
            serde_json::json!({ "type": "STDOUT" }),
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
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        let cancel = s.cancel_handle();
        let sent = limits.clone();
        let canceler = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mut delivered = true;
            let mut last = Instant::now();
            for (i, limit) in sent.into_iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                last = Instant::now();
                delivered &= cancel.cancel(Some(limit), false);
            }
            (delivered, last)
        });
        s.exit_environment(&id, None, false, None).await.unwrap();
        let ended = Instant::now();
        let (delivered, at) = canceler.await.unwrap();
        assert!(delivered, "{limits:?}: a cancel found nothing to cancel");
        let took = ended.saturating_duration_since(at);
        assert!(
            took >= least && took < most,
            "{limits:?}: the exit took {took:?} after the last cancel"
        );
        s.cleanup();
    }
}

/// The daemon's numbers have the ranges job creation gives them, through
/// both arms of their resolution: a whole-field expression, and a format
/// string of several parts, which is parsed as a number. Below 1 (0 for
/// maxRestarts) or above i64::MAX fails the entry; i64::MAX itself does not.
#[tokio::test]
async fn daemon_numbers_out_of_range_fail_the_entry() {
    let stdout = serde_json::json!({ "type": "STDOUT" });
    let cases: Vec<(Environment, Option<(&str, &str)>)> = vec![
        (
            daemon_env(
                "Cache",
                "sleep 600",
                serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": "0{{ '' }}" }),
            ),
            Some((
                "Environment 'Cache' readinessTimeoutSeconds",
                "Environment 'Cache' readinessTimeoutSeconds must be an integer from 1 to \
                 9223372036854775807, got '0'",
            )),
        ),
        (
            daemon_env(
                "Cache",
                "sleep 600",
                serde_json::json!({
                    "type": "STDOUT",
                    "readinessTimeoutSeconds": "9223372036854775808{{ '' }}"
                }),
            ),
            Some((
                "Environment 'Cache' readinessTimeoutSeconds",
                "Environment 'Cache' readinessTimeoutSeconds must be an integer from 1 to \
                 9223372036854775807, got '9223372036854775808'",
            )),
        ),
        (
            with_max_restarts(
                daemon_env("Cache", "sleep 600", stdout.clone()),
                "9223372036854775808{{ '' }}",
            ),
            Some((
                "Environment 'Cache' maxRestarts",
                "Environment 'Cache' maxRestarts must be an integer from 0 to \
                 9223372036854775807, got '9223372036854775808'",
            )),
        ),
        (
            with_max_restarts(
                daemon_env("Cache", "sleep 600", stdout.clone()),
                "9223372036854775807{{ '' }}",
            ),
            None,
        ),
    ];
    for (env, expected) in cases {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let r = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await;
        match (r, expected) {
            (Err(SessionError::FormatString { context, reason }), Some((c, m))) => {
                assert_eq!((context.as_str(), reason.as_str()), (c, m))
            }
            (Ok(_), None) => {}
            (other, expected) => panic!("expected {expected:?}, got {other:?}"),
        }
        let id = s.environments_entered()[0].clone();
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}

/// §4.6 item 6, `begin_environment_exit`: a daemon that is not READY is
/// canceled at once, and a READY one runs on until its Environment is
/// exited.
#[tokio::test]
async fn the_exit_begins_by_canceling_only_an_unready_daemon() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let ready = s
        .enter_environment(
            &daemon_env(
                "Ready",
                "echo $$ > ready.pid; echo 'openjd_service_ready: up'; sleep 600",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let unready = s
        .enter_environment(
            &daemon_env(
                "Unready",
                "echo $$ > unready.pid; sleep 600",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(appears(&s, "unready.pid", Duration::from_secs(30)).await);
    s.begin_environment_exit(&ready).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !pid_alive(read(&s, "unready.pid").trim()),
        "the unready daemon still runs"
    );
    assert!(
        pid_alive(read(&s, "ready.pid").trim()),
        "the READY daemon was canceled"
    );
    assert_eq!(s.daemon_state(&ready), Some(DaemonState::Stopping));
    s.exit_environment(&unready, None, true, None)
        .await
        .unwrap();
    s.exit_environment(&ready, None, false, None).await.unwrap();
    assert!(!pid_alive(read(&s, "ready.pid").trim()));
    s.cleanup();
}

/// A dropped `exit_environment` future, while it waits for a daemon that
/// ignores its notify signal, still ends the daemon: the handle it took
/// from the Session kills the process tree when it is dropped.
#[tokio::test]
async fn a_dropped_exit_still_ends_the_daemon() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Stubborn",
        "trap '' TERM; echo $$ > daemon.pid; echo 'openjd_service_ready: up'; \
         while true; do sleep 0.05; done",
        serde_json::json!({ "type": "STDOUT" }),
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(notify_cancel(60));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    let pid = read(&s, "daemon.pid").trim().to_string();
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            s.exit_environment(&id, None, false, None)
        )
        .await
        .is_err(),
        "the exit did not wait for the daemon"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !pid_alive(&pid),
        "the daemon outlived a dropped exit_environment future"
    );
    // The dropped wait left nothing registered for a later cancel.
    assert!(
        !s.cancel_handle().cancel(None, false),
        "a stale cancel was delivered"
    );
    s.cleanup();
}

/// A daemon whose relaunch waits for an earlier daemon (§4.6 item 2) is
/// not launched once that daemon is FAILED: the Session has failed, and the
/// later daemon reads STOPPING, though no exit has begun.
#[tokio::test]
async fn a_failed_earlier_daemon_drops_a_later_relaunch() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let first = s
        .enter_environment(
            &with_max_restarts(
                daemon_env(
                    "First",
                    "echo x >> first.txt; n=$(wc -l < first.txt); \
                     if [ $n -eq 1 ]; then echo 'openjd_service_ready: up'; \
                     while [ ! -e go ]; do sleep 0.02; done; exit 1; fi; sleep 0.5; exit 1",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                "1",
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let second = s
        .enter_environment(
            &with_max_restarts(
                daemon_env(
                    "Second",
                    "echo x >> second.txt; n=$(wc -l < second.txt); \
                     if [ $n -eq 1 ]; then echo 'openjd_service_ready: up'; \
                     while [ ! -e go ]; do sleep 0.02; done; exit 1; fi; \
                     echo 'openjd_service_ready: again'; sleep 600",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                "1",
            ),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    let r = s
        .run_task(
            "Task",
            &step("touch go; sleep 5"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.state, ActionState::Failed);
    assert!(matches!(
        s.daemon_state(&first),
        Some(DaemonState::Failed { .. })
    ));
    assert_eq!(s.daemon_state(&second), Some(DaemonState::Stopping));
    assert_eq!(
        read(&s, "second.txt").lines().count(),
        1,
        "the relaunch ran"
    );
    s.exit_environment(&second, None, false, None)
        .await
        .unwrap();
    s.exit_environment(&first, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 2 and 3: a daemon that exits before its readinessTimeoutSeconds
/// has exited before it was READY, even when the timeout passes while a
/// child that left the process group still holds its output: the timeout
/// decides nothing after the exit.
#[tokio::test]
async fn a_readiness_timeout_after_the_exit_is_not_the_failure() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Leaky",
        "setsid sleep 3 & sleep 0.3; exit 0",
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        s.run_task(
            "Task",
            &step("true"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        ),
    )
    .await
    .expect("the Task ends");
    match r {
        Err(SessionError::EnvironmentDaemonFailed { reason, .. }) => assert_eq!(
            reason,
            "onDaemonRun exited before it was READY (exit code: 0); 0 of 0 restart(s) used \
             (restartPolicy.maxRestarts)"
        ),
        other => panic!("got {other:?}"),
    }
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 4, TCP_CONNECT: a probe due after onDaemonRun has exited is
/// not started, so a listener that a child left behind on the port does not
/// make the exited daemon READY, and its Environment is re-entered.
#[tokio::test]
async fn a_tcp_probe_due_after_the_exit_is_not_started() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let listen = "import socket,sys,time; s=socket.socket(); \
                  s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); \
                  s.bind(('127.0.0.1', int(sys.argv[1]))); s.listen(); time.sleep(int(sys.argv[2]))";
    let env = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env(
                    "Cache",
                    &format!(
                        "echo x >> instances.txt; n=$(wc -l < instances.txt); \
                         if [ $n -eq 1 ]; then setsid python3 -c \"{listen}\" {{{{ Env.Port.main }}}} 3 & \
                         sleep 0.3; exit 1; fi; \
                         exec python3 -c \"{listen}\" {{{{ Env.Port.main }}}} 600"
                    ),
                    serde_json::json!({ "type": "TCP_CONNECT", "readinessIntervalSeconds": 1 }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            |a| a.on_enter = Some(action("echo enter >> enters.txt")),
        ),
        "1",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(read(&s, "enters.txt").lines().count(), 2, "one re-entry");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A listener for the daemon's port that a `TCP_CONNECT` probe can connect
/// to only after more than 1 s. Run by the Environment's onEnter, in a group
/// of its own, as `python3 <script> <port> <mode> <delay> [<gap>]`.
///
/// 1. It binds the port with an accept queue of one, writes its pid to
///    `listener.pid` beside the script, and writes `listening`.
/// 2. In mode `health` it accepts one connection, the probe that makes the
///    daemon READY, then closes the port, so that the next probe is refused,
///    and binds it again `gap` seconds later.
/// 3. It fills the queue with connections of its own until one hangs (Linux
///    drops its SYN), closes that one, and writes `filled`. If none hangs it
///    exits 1 without writing `filled`.
/// 4. In mode `ready` it waits for the daemon to write `launched`.
/// 5. It frees the queue `delay` seconds later: a probe's pending connection
///    completes on its next SYN retransmit after the free (Linux retransmits
///    a SYN after 1 s, then at gaps of 1 or 2 s for the first few). It writes
///    to `late.txt` how many connections beyond its own it accepted after
///    the free, and exits 40 s after it.
#[cfg(target_os = "linux")]
const SLOW_LISTENER: &str = r#"import os, socket, sys, time
port, mode, delay = int(sys.argv[1]), sys.argv[2], float(sys.argv[3])
def listen():
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(0)
    return s
s = listen()
open(os.path.join(os.path.dirname(sys.argv[0]), "listener.pid"), "w").write(str(os.getpid()))
open("listening", "w").close()
if mode == "health":
    s.accept()[0].close()
    s.close()
    time.sleep(float(sys.argv[4]))
    s = listen()
held, hung = [], False
for _ in range(8):
    c = socket.socket()
    c.settimeout(0.3)
    try:
        c.connect(("127.0.0.1", port))
    except OSError:
        c.close()
        hung = True
        break
    held.append(c)
if not hung:
    sys.exit(1)
open("filled", "w").close()
if mode == "ready":
    for _ in range(200):
        if os.path.exists("launched"):
            break
        time.sleep(0.05)
time.sleep(delay)
s.settimeout(0.2)
late, end = 0, time.time() + 40
while time.time() < end:
    try:
        s.accept()[0].close()
    except socket.timeout:
        continue
    late += 1
    open("late.txt", "w").write(str(late - len(held)))
"#;

/// A daemon (`sleep 600`, which first writes `launched`) whose port is
/// held by [`SLOW_LISTENER`], started by onEnter with `args`, which returns
/// once the listener has written `wait_for`.
#[cfg(target_os = "linux")]
fn slow_listener_env(
    script: &std::path::Path,
    args: &str,
    wait_for: &str,
    health_check: serde_json::Value,
) -> Environment {
    with_actions(
        with_ports(
            daemon_env("Slow", "touch launched; exec sleep 600", health_check),
            serde_json::json!([{ "name": "main" }]),
        ),
        |a| {
            a.on_enter = Some(action(&format!(
                "setsid python3 '{}' {{{{ Env.Port.main }}}} {args} >/dev/null 2>&1 < /dev/null & \
                 for _ in $(seq 100); do [ -e {wait_for} ] && exit 0; sleep 0.1; done; exit 1",
                script.display()
            )))
        },
    )
}

/// Kills a [`SLOW_LISTENER`] by the pid it wrote to the given file, when
/// dropped, so that a failed test does not leave it running.
#[cfg(target_os = "linux")]
struct SlowListener(std::path::PathBuf);

#[cfg(target_os = "linux")]
impl Drop for SlowListener {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(&self.0)
            .unwrap_or_default()
            .trim()
            .parse::<i32>()
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

/// How many probe connections the [`SLOW_LISTENER`] accepted after it freed
/// its queue, once it had filled it.
#[cfg(target_os = "linux")]
fn late_probes(s: &Session) -> i64 {
    assert!(
        s.working_directory().join("filled").exists(),
        "the listener did not fill its queue"
    );
    read(s, "late.txt").trim().parse().unwrap_or(0)
}

/// Template Schemas §9.4 item 1, a daemon's `TCP_CONNECT` probe before READY
/// is bounded by its own `readinessIntervalSeconds` (6 s), as a Service's is,
/// not by 1 s per connection nor by `healthIntervalSeconds` (2 s). The
/// listener's queue is full before the daemon launches, so the first probe,
/// which runs at launch, hangs until the listener frees the queue 2.5 s
/// after the daemon has started: 0.5 s after a 2 s bound would have ended
/// the probe, and before the SYN retransmit at about 3 s (at 2 and 3 s on
/// a kernel with linear SYN timeouts, at 3 s on one without), on which the
/// connection completes. A later start only moves the free later after the
/// probe began. With `readinessTimeoutSeconds` 5, a probe abandoned after 1
/// or 2 s would be followed by the next only at 7 or 8 s, after the
/// deadline, so the daemon would be FAILED.
///
/// This is end-to-end evidence, and its power depends on timing; the unit
/// test `daemon::tests::owner::each_probe_start_gets_the_phase_from_the_owner_s_state`
/// pins the phase without sockets. Measured on a Linux host with linear SYN
/// timeouts: the probe connects about 3.1 s after the launch, 1.9 s before
/// the deadline, and a 2 s bound is caught unless the runtime stalls for
/// more than about 1 s just before it ends (0.5 s between that bound and
/// the free, plus the retransmit after it).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_daemon_tcp_probe_before_ready_is_bounded_by_its_readiness_interval() {
    let root = TempDir::new().unwrap();
    let scripts = TempDir::new().unwrap();
    let script = scripts.path().join("listener.py");
    std::fs::write(&script, SLOW_LISTENER).unwrap();
    let mut s = session(&root);
    let _listener = SlowListener(scripts.path().join("listener.pid"));
    // The daemon launches once the queue is full.
    let env = slow_listener_env(
        &script,
        "ready 2.5",
        "filled",
        serde_json::json!({
            "type": "TCP_CONNECT",
            "readinessIntervalSeconds": 6,
            "readinessTimeoutSeconds": 5,
            "healthIntervalSeconds": 2
        }),
    );
    let started = Instant::now();
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let (state, _) = task(&mut s, "true").await;
    let elapsed = started.elapsed();
    assert_eq!(state, ActionState::Success);
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    assert!(late_probes(&s) >= 1, "no probe connected after the free");
    assert!(elapsed > Duration::from_secs(2), "{elapsed:?}");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// Template Schemas §9.4 item 1, a daemon's `TCP_CONNECT` probe after READY
/// is bounded by its own `healthIntervalSeconds` (6 s), including a probe
/// that follows a failed one below `failureThreshold` (2). The first probe
/// makes the daemon READY. The listener then closes the port, so the health
/// probe at about 6 s is refused (1 of 2); it binds the port again and fills
/// its queue at about 9.3 s, and frees it at about 13.8 s, so the health probe
/// that starts at about 12 s connects on a SYN retransmit after the free, by
/// about 15 s, within its 6 s bound. A probe abandoned after
/// 1 s, the readiness interval, would be the second failure, and the daemon
/// would be FAILED at about 13 s, canceling the Task that spans it.
///
/// This is end-to-end evidence, and its power depends on timing; the unit
/// test `daemon::tests::owner::each_probe_start_gets_the_phase_from_the_owner_s_state`
/// pins the phase without sockets. Measured on a Linux host with linear SYN
/// timeouts: the free came at about 13.9 s and the probe connected at about
/// 14.1 s, 3.9 s before its bound ends; a 1 s bound is caught unless the
/// owner falls about 1.7 s behind the listener.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_daemon_tcp_health_probe_is_bounded_by_its_health_interval() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let scripts = TempDir::new().unwrap();
    let script = scripts.path().join("listener.py");
    std::fs::write(&script, SLOW_LISTENER).unwrap();
    let mut s = session(&root);
    let _listener = SlowListener(scripts.path().join("listener.pid"));
    let env = slow_listener_env(
        &script,
        "health 4.5 9",
        "listening",
        serde_json::json!({
            "type": "TCP_CONNECT",
            "readinessIntervalSeconds": 1,
            "readinessTimeoutSeconds": 10,
            "healthIntervalSeconds": 6,
            "failureThreshold": 2
        }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let (state, _) = task(&mut s, "sleep 17").await;
    assert_eq!(state, ActionState::Success);
    assert_eq!(s.daemon_state(&id), Some(DaemonState::Ready));
    assert!(
        late_probes(&s) >= 1,
        "no health probe connected after the free"
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        let refused: Vec<&str> = logs
            .iter()
            .map(|l| l.body.as_str())
            .filter(|b| b.contains("health probe failed (1 of 2): TCP connect to port 'main'"))
            .collect();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].contains("failed: "), "{refused:?}");
    });
}

/// §4.6 item 6: once `exit_environment` begins to stop a READY daemon,
/// its health check is not run again while the daemon takes its notify
/// period to exit.
#[tokio::test]
async fn no_health_check_runs_while_the_exit_stops_the_daemon() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Probed",
        "trap 'sleep 3; exit 0' TERM; touch up; while true; do sleep 0.05; done",
        serde_json::json!({
            "type": "COMMAND",
            "readinessIntervalSeconds": 1,
            "healthIntervalSeconds": 1
        }),
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .cancelation = Some(notify_cancel(10));
    env.script.as_mut().unwrap().actions.on_daemon_health_check =
        Some(action("echo x >> checks.txt; test -e up"));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "sleep 2.5").await.0, ActionState::Success);
    let before = read(&s, "checks.txt").lines().count();
    assert!(before >= 2, "{before} checks before the exit");
    let started = Instant::now();
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(2500),
        "the daemon's notify period"
    );
    let after = read(&s, "checks.txt").lines().count();
    assert!(
        after <= before + 1,
        "{} checks ran during the stop",
        after - before
    );
    s.cleanup();
}

/// §4.6 items 3 and 5: a daemon with no restarts left is FAILED at its exit,
/// though a child that left the process group still holds its output: the
/// running Task, which would end before the output's drain, is canceled
/// then, not left to finish.
#[tokio::test]
async fn a_daemon_is_failed_at_its_exit_while_a_child_holds_its_output() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Fragile",
        "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         setsid sleep 3 & sleep 0.1; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = s
        .run_task(
            "Task",
            &step("touch go; sleep 0.6; echo done"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.state, ActionState::Failed, "{r:?}");
    assert!(!r.stdout.contains("done"), "{r:?}");
    assert_eq!(
        s.daemon_state(&id),
        Some(DaemonState::Failed {
            reason: "onDaemonRun exited (exit code: 1); 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                .into()
        })
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 3 and 6: a daemon that exits before the Session begins to
/// exit its Environment has failed, even when the exit begins while a child
/// that left the process group still holds the daemon's output.
#[tokio::test]
async fn an_exit_that_begins_during_the_drain_keeps_the_failure() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Fragile",
        "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         setsid sleep 3 & sleep 0.1; touch exited; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    assert!(appears(&s, "exited", Duration::from_secs(30)).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.begin_environment_exit(&id).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        matches!(s.daemon_state(&id), Some(DaemonState::Failed { .. })),
        "{:?}",
        s.daemon_state(&id)
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// The reason is the same when the failure is decided at the exit: an
/// `openjd_fail` line printed just before the exit, with a child holding
/// the output, is the reason.
#[tokio::test]
async fn an_openjd_fail_just_before_the_exit_is_the_reason() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Fragile",
        "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         setsid sleep 3 & echo 'openjd_fail: broken'; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = s
        .run_task(
            "Task",
            &step("touch go; sleep 0.6"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.state, ActionState::Failed);
    assert_eq!(
        s.daemon_state(&id),
        Some(DaemonState::Failed {
            reason: "onDaemonRun reported openjd_fail: broken; 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                .into()
        })
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// The reason decided at the exit names the action's own timeout when that
/// is what ended the daemon, with a child holding its output as before.
#[tokio::test]
async fn a_daemon_ended_by_its_timeout_fails_with_that_reason() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Slow",
        "echo 'openjd_service_ready: up'; setsid sleep 3 & while true; do sleep 0.05; done",
        serde_json::json!({ "type": "STDOUT" }),
    );
    env.script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_run
        .as_mut()
        .unwrap()
        .timeout = Some(fs("1"));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = s
        .run_task(
            "Task",
            &step("sleep 1.6"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.state, ActionState::Failed);
    assert_eq!(
        s.daemon_state(&id),
        Some(DaemonState::Failed {
            reason: "onDaemonRun exceeded its timeout; 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                .into()
        })
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 6: exiting the Environment of a daemon that has already
/// exited, while a child that left the process group holds its output,
/// does not wait the daemon's notify period: there is nothing left to
/// cancel. With and without a restart left.
#[tokio::test]
async fn exiting_after_the_daemon_exited_does_not_wait_its_notify_period() {
    for max_restarts in ["0", "1"] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let mut env = with_max_restarts(
            daemon_env(
                "Fragile",
                "if [ -e exited ]; then sleep 600; fi; echo 'openjd_service_ready: up'; \
                 while [ ! -e go ]; do sleep 0.02; done; \
                 setsid sleep 5 & sleep 0.1; touch exited; exit 1",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            max_restarts,
        );
        env.script
            .as_mut()
            .unwrap()
            .actions
            .on_daemon_run
            .as_mut()
            .unwrap()
            .cancelation = Some(notify_cancel(20));
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        std::fs::write(s.working_directory().join("go"), "").unwrap();
        assert!(appears(&s, "exited", Duration::from_secs(30)).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        s.exit_environment(&id, None, false, None).await.unwrap();
        // Not the notify period, nor the old output's drain (1 s), which a
        // relaunch would wait for.
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "maxRestarts {max_restarts}: the exit took {:?}",
            started.elapsed()
        );
        s.cleanup();
    }
}

/// §4.6 items 3 and 7: an `openjd_fail` line the daemon wrote just before
/// it exited is honored, though the line and the exit are both waiting
/// when the Session next looks at the daemon.
#[tokio::test]
async fn an_openjd_fail_ready_with_the_exit_is_the_reason() {
    for child in ["", "setsid sleep 3 & "] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = daemon_env(
            "Fragile",
            &format!(
                "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
                 {child}echo 'openjd_fail: broken'; exit 1"
            ),
            serde_json::json!({ "type": "STDOUT" }),
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        std::fs::write(s.working_directory().join("go"), "").unwrap();
        // Block this (current-thread) runtime, so that the line and the
        // exit are both ready when the daemon's tasks next run.
        std::thread::sleep(Duration::from_millis(500));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            s.daemon_state(&id),
            Some(DaemonState::Failed {
                reason: "onDaemonRun reported openjd_fail: broken; 0 of 0 restart(s) used \
                         (restartPolicy.maxRestarts)"
                    .into()
            }),
            "child: {child:?}"
        );
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}

/// §4.6 item 4 case 2: a line of the daemon's own output ends at its
/// newline, so an `openjd_fail` the daemon writes without one just before
/// it exits is not honored: the failure is the plain exit. It holds when
/// the end of the output is read before the exit is seen (the runtime
/// runs on), when both are waiting together (the runtime blocked), and
/// when a child that left the group holds the output, so the part goes to
/// the drain.
#[tokio::test]
async fn an_openjd_fail_without_a_newline_before_the_exit_is_not_honored() {
    for (child, block) in [("", false), ("", true), ("setsid sleep 3 & ", true)] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = daemon_env(
            "Fragile",
            &format!(
                "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
                 {child}printf 'openjd_fail: broken'; exit 1"
            ),
            serde_json::json!({ "type": "STDOUT" }),
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        std::fs::write(s.working_directory().join("go"), "").unwrap();
        if block {
            std::thread::sleep(Duration::from_millis(500));
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            s.daemon_state(&id),
            Some(DaemonState::Failed {
                reason: "onDaemonRun exited (exit code: 1); 0 of 0 restart(s) used \
                         (restartPolicy.maxRestarts)"
                    .into()
            }),
            "child: {child:?}, block: {block}"
        );
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}

/// §4.6 item 6: a daemon that exits after the Session has begun to exit
/// its Environment has not failed, also while a child that left the
/// process group holds its output.
#[tokio::test]
async fn an_exit_after_the_exit_began_is_no_failure() {
    for child in ["", "setsid sleep 3 & "] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = daemon_env(
            "Fragile",
            &format!(
                "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
                 {child}sleep 0.1; touch exited; exit 1"
            ),
            serde_json::json!({ "type": "STDOUT" }),
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        s.begin_environment_exit(&id).unwrap();
        std::fs::write(s.working_directory().join("go"), "").unwrap();
        assert!(appears(&s, "exited", Duration::from_secs(30)).await);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            s.daemon_state(&id),
            Some(DaemonState::Stopping),
            "child: {child:?}"
        );
        s.exit_environment(&id, None, true, None).await.unwrap();
        assert_eq!(s.state(), SessionState::Ready, "child: {child:?}");
        s.cleanup();
    }
}

/// A relaunch waits for the old instance's remaining output to be drained
/// (about a second), so the instances' lines do not interleave, and the
/// drain is bounded, so a child that holds the output for long delays the
/// relaunch by that second only.
#[tokio::test]
async fn a_relaunch_follows_the_bounded_drain_of_the_old_output() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        daemon_env(
            "Cache",
            "echo x >> instances.txt; n=$(wc -l < instances.txt); \
             if [ $n -eq 1 ]; then echo 'openjd_service_ready: up'; \
             while [ ! -e go ]; do sleep 0.02; done; \
             setsid sleep 20 & sleep 0.05; date +%s.%N > exited; exit 1; fi; \
             date +%s.%N > launched; echo 'openjd_service_ready: again'; sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    assert!(appears(&s, "exited", Duration::from_secs(30)).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        task(&mut s, "test -e launched").await.0,
        ActionState::Success
    );
    let time = |name: &str| read(&s, name).trim().parse::<f64>().unwrap();
    let after = time("launched") - time("exited");
    // The drain (1 s) and the relaunch pause (250 ms), not 20 s.
    assert!(
        (0.9..5.0).contains(&after),
        "the relaunch came {after} s after the exit"
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A child that floods the output when the daemon exits does not hold back
/// what follows the exit: only a bounded amount of the waiting output is
/// read as from before the exit, and the daemon is FAILED at once.
#[tokio::test]
async fn a_flood_at_the_exit_does_not_hold_it_back() {
    a_flood_at_the_exit_does_not_hold_it_back_on_this_runtime().await;
}

/// As [`a_flood_at_the_exit_does_not_hold_it_back`], on a multi-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_at_the_exit_does_not_hold_it_back_multi_thread() {
    a_flood_at_the_exit_does_not_hold_it_back_on_this_runtime().await;
}

async fn a_flood_at_the_exit_does_not_hold_it_back_on_this_runtime() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Flood",
        "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         setsid sh -c 'echo $$ > flood.pid; exec yes' & sleep 0.2; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        s.run_task(
            "Task",
            &step("touch go; sleep 30"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        ),
    )
    .await;
    let pid = read(&s, "flood.pid").trim().to_string();
    if !pid.is_empty() {
        // The child that this test's daemon started, if it still runs
        // (it usually ends on a broken pipe once the drain stops reading).
        let _ = std::process::Command::new("kill")
            .arg(&pid)
            .stderr(std::process::Stdio::null())
            .status();
    }
    let r = r.expect("the Task ended").unwrap();
    assert_eq!(r.state, ActionState::Failed);
    assert!(matches!(
        s.daemon_state(&id),
        Some(DaemonState::Failed { .. })
    ));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// The reason is the first `openjd_fail`: a second one the daemon prints
/// while it shuts down after the cancel the first caused, and which is
/// waiting when the exit is seen, does not replace it.
#[tokio::test]
async fn a_second_openjd_fail_while_shutting_down_is_not_the_reason() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = daemon_env(
        "Fragile",
        "trap 'touch trapped; sleep 0.3; echo \"openjd_fail: second\"; exit 1' TERM; \
         echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         echo 'openjd_fail: first'; while :; do sleep 0.05; done",
        serde_json::json!({ "type": "STDOUT" }),
    );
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
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    assert!(appears(&s, "trapped", Duration::from_secs(30)).await);
    // Block this (current-thread) runtime, so that the second line and the
    // exit are both waiting when the daemon's tasks next run.
    std::thread::sleep(Duration::from_millis(800));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        s.daemon_state(&id),
        Some(DaemonState::Failed {
            reason: "onDaemonRun reported openjd_fail: first; 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                .into()
        })
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 7: a line a child prints after the daemon has exited, which
/// the drain task logs, is redacted of every value redacted so far, an
/// earlier Environment's included, and is tagged with the daemon's action.
/// (The daemon builds the value, so its command line does not hold it.)
#[tokio::test]
async fn a_line_drained_after_the_exit_is_redacted_and_tagged() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut secret = daemon_env("Secret", "true", serde_json::json!({ "type": "STDOUT" }));
    secret.health_check = None;
    secret.script.as_mut().unwrap().actions.on_daemon_run = None;
    secret.script.as_mut().unwrap().actions.on_enter =
        Some(action("echo 'openjd_redacted_env: S=sekrit99'"));
    let first = s
        .enter_environment_with_profile(
            &secret,
            &secret.resolved_symtab,
            None,
            None,
            Some(&redacting()),
        )
        .await
        .unwrap();
    let leaky = with_max_restarts(
        daemon_env(
            "Leaky",
            "if [ -e emitted ]; then echo 'openjd_service_ready: again'; sleep 600; fi; \
             echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
             setsid sh -c 'sleep 0.3; echo LEAKCHECK=sekrit$((90+9)); touch emitted; sleep 2' & \
             sleep 0.05; exit 1",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    let second = s
        .enter_environment(&leaky, &leaky.resolved_symtab, None, None)
        .await
        .unwrap();
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    assert!(appears(&s, "emitted", Duration::from_secs(30)).await);
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    s.exit_environment(&second, None, false, None)
        .await
        .unwrap();
    s.exit_environment(&first.0, None, false, None)
        .await
        .unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        let leaked: Vec<_> = logs
            .iter()
            .filter(|l| l.body.contains("sekrit99"))
            .map(|l| &l.body)
            .collect();
        assert!(leaked.is_empty(), "{leaked:?}");
        assert!(
            logs.iter()
                .any(|l| l.body == "[Leaky onDaemonRun] LEAKCHECK=********"),
            "no tagged, redacted line"
        );
    });
}

/// A COMMAND health check in flight when the daemon exits that takes its
/// notify period to stop does not keep the exited daemon READY.
fn slow_to_cancel_check_env(max_restarts: &str) -> Environment {
    let mut env = with_max_restarts(
        daemon_env(
            "Probed",
            "if [ -e exited ]; then touch up2; echo 'openjd_service_ready: again'; sleep 600; fi; \
             touch up; while [ ! -e in-check ]; do sleep 0.02; done; touch exited; exit 1",
            serde_json::json!({
                "type": "COMMAND",
                "readinessIntervalSeconds": 1,
                "healthIntervalSeconds": 1
            }),
        ),
        max_restarts,
    );
    let mut check = action(
        "test -e up || exit 1; test -e exited && exit 0; if [ -e checking ]; then \
         trap 'sleep 3; touch check-ended; exit 0' TERM; touch in-check; \
         while true; do sleep 0.05; done; fi; touch checking",
    );
    check.cancelation = Some(notify_cancel(10));
    env.script.as_mut().unwrap().actions.on_daemon_health_check = Some(check);
    env
}

/// With no restarts left the running Task is canceled at the exit, not
/// left to run while the check stops; and the Environment's onExit still
/// follows the check's end (item 6).
#[tokio::test]
async fn a_slow_check_does_not_keep_an_exited_daemon_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let mut env = slow_to_cancel_check_env("0");
    env.script.as_mut().unwrap().actions.on_exit = Some(action(
        "test -e check-ended && echo after > onexit.txt || echo before > onexit.txt",
    ));
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let started = Instant::now();
    let r = s
        .run_task(
            "Task",
            &step("while [ ! -e exited ]; do sleep 0.02; done; sleep 2; echo finished"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.state, ActionState::Failed, "{r:?}");
    assert!(!r.stdout.contains("finished"), "{r:?}");
    assert!(matches!(
        s.daemon_state(&id),
        Some(DaemonState::Failed { .. })
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    s.exit_environment(&id, None, false, None).await.unwrap();
    assert_eq!(read(&s, "onexit.txt").trim(), "after");
    s.cleanup();
}

/// With a restart left, no Task starts after the exit until the relaunch is
/// READY, and the relaunch follows the old check's end.
#[tokio::test]
async fn a_slow_check_does_not_let_a_task_start_after_the_exit() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let id = s
        .enter_environment(
            &slow_to_cancel_check_env("1"),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        task(
            &mut s,
            "while [ ! -e exited ]; do sleep 0.02; done; sleep 0.3"
        )
        .await
        .0,
        ActionState::Success
    );
    let (state, out) = task(
        &mut s,
        "test -e up2 && test -e check-ended && echo relaunched || echo early",
    )
    .await;
    assert_eq!((state, out.as_str()), (ActionState::Success, "relaunched"));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// The work at a daemon's exit is bounded by lines as well as bytes, and
/// the drain after it yields to the runtime: with a child flooding the
/// output (`yes`) when the daemon exits, the running Task is still
/// canceled promptly after the exit (no restarts left), on a current-thread
/// and on a multi-thread runtime.
#[tokio::test]
async fn a_flood_at_the_exit_does_not_delay_the_failure() {
    flood_at_the_exit_fails_the_task_promptly().await;
}

/// As `a_flood_at_the_exit_does_not_delay_the_failure`, on a multi-thread
/// runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_at_the_exit_does_not_delay_the_failure_multi_thread() {
    flood_at_the_exit_fails_the_task_promptly().await;
}

async fn flood_at_the_exit_fails_the_task_promptly() {
    // A logger, so each line costs what it does in a real run.
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Flood",
        "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         setsid sh -c 'echo $$ > flood.pid; exec yes' & sleep 0.3; \
         date +%s.%N > exited; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = s
        .run_task(
            "Task",
            &step("touch go; while [ ! -e exited ]; do sleep 0.01; done; sleep 30"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    let ended = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let pid = read(&s, "flood.pid").trim().to_string();
    if !pid.is_empty() {
        // The child this test's daemon started, if it still runs.
        let _ = std::process::Command::new("kill")
            .arg(&pid)
            .stderr(std::process::Stdio::null())
            .status();
    }
    assert_eq!(r.state, ActionState::Failed);
    let exited: f64 = read(&s, "exited").trim().parse().unwrap();
    assert!(
        // What the pipe held at the exit (32,768 lines of `yes` in a
        // 64 KB pipe) is read as before the exit first; under a flood the
        // rest is left to the drain, so the Task is canceled within a
        // bounded time whatever the flood's rate (1 MB of short lines took
        // seconds when only bytes were bounded).
        ended - exited < 2.0,
        "the Task was canceled {} s after the daemon's exit",
        ended - exited
    );
    assert!(matches!(
        s.daemon_state(&id),
        Some(DaemonState::Failed { .. })
    ));
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A daemon that floods its output while a Task runs does not hold up the
/// rest of the Session on a current-thread runtime: the Task's own timeout
/// still ends it on time.
#[tokio::test]
async fn a_flooding_daemon_does_not_starve_the_task() {
    a_flooding_daemon_does_not_starve_the_task_on_this_runtime().await;
}

/// As [`a_flooding_daemon_does_not_starve_the_task`], on a multi-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flooding_daemon_does_not_starve_the_task_multi_thread() {
    a_flooding_daemon_does_not_starve_the_task_on_this_runtime().await;
}

async fn a_flooding_daemon_does_not_starve_the_task_on_this_runtime() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Chatty",
        "echo 'openjd_service_ready: up'; exec yes",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let mut task = step("sleep 30");
    // (The ready line and the flood may arrive together; the daemon is
    // still found READY: see a_daemon_that_floods_once_ready_becomes_ready.)
    task.actions.on_run.timeout = Some(fs("1"));
    let started = Instant::now();
    let r = s
        .run_task(
            "Task",
            &task,
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    let took = started.elapsed();
    assert_eq!(r.state, ActionState::Timeout);
    assert!(took < Duration::from_millis(2500), "the Task took {took:?}");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A Task that floods its output does not hold up the Session's daemon on
/// a current-thread runtime: the daemon's health check still runs, so a
/// daemon that fails during the Task is noticed and the Task canceled.
#[tokio::test]
async fn a_flooding_task_does_not_starve_the_daemon() {
    a_flooding_task_does_not_starve_the_daemon_on_this_runtime().await;
}

/// As [`a_flooding_task_does_not_starve_the_daemon`], on a multi-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flooding_task_does_not_starve_the_daemon_multi_thread() {
    a_flooding_task_does_not_starve_the_daemon_on_this_runtime().await;
}

async fn a_flooding_task_does_not_starve_the_daemon_on_this_runtime() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Cache",
        "echo 'openjd_service_ready: up'; sleep 1; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let started = Instant::now();
    let r = s
        .run_task(
            "Task",
            &step("exec yes"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.state, ActionState::Failed);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the Task was canceled after {:?}",
        started.elapsed()
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A partial last line that a child still holds when the daemon exits is
/// logged when the drain ends, not dropped.
#[tokio::test]
async fn a_partial_last_line_after_the_exit_is_logged() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Partial",
        "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         setsid sh -c 'sleep 0.2; printf partial-$((40+2)); touch emitted; sleep 3' & \
         sleep 0.05; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(
        task(&mut s, "touch go; sleep 0.6").await.0,
        ActionState::Failed
    );
    assert!(appears(&s, "emitted", Duration::from_secs(30)).await);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
    testing_logger::validate(|logs| {
        assert!(
            logs.iter()
                .any(|l| l.body == "[Partial onDaemonRun] partial-42"),
            "the partial line was not logged"
        );
    });
}

/// A daemon whose output floods from the moment it is READY still becomes
/// READY: the supervisor's health watch is not starved by the run's reads.
#[tokio::test]
async fn a_daemon_that_floods_once_ready_becomes_ready() {
    a_daemon_that_floods_once_ready_becomes_ready_on_this_runtime().await;
}

/// As [`a_daemon_that_floods_once_ready_becomes_ready`], on a multi-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daemon_that_floods_once_ready_becomes_ready_multi_thread() {
    a_daemon_that_floods_once_ready_becomes_ready_on_this_runtime().await;
}

async fn a_daemon_that_floods_once_ready_becomes_ready_on_this_runtime() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Chatty",
        "python3 -c \"import sys; w=sys.stdout.buffer.write; \
         w(b'openjd_service_ready: up\\n' + b'y\\n' * 30000); sys.stdout.flush(); \
         [w(b'y\\n' * 4096) for _ in iter(int, 1)]\"",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let r = tokio::time::timeout(Duration::from_secs(20), task(&mut s, "echo ran")).await;
    assert_eq!(
        r.expect("the Task ran"),
        (ActionState::Success, "ran".to_string())
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// A daemon whose output floods and which never becomes READY is still
/// timed out by readinessTimeoutSeconds.
#[tokio::test]
async fn a_flooding_daemon_that_is_never_ready_times_out() {
    a_flooding_daemon_that_is_never_ready_times_out_on_this_runtime().await;
}

/// As [`a_flooding_daemon_that_is_never_ready_times_out`], on a multi-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flooding_daemon_that_is_never_ready_times_out_multi_thread() {
    a_flooding_daemon_that_is_never_ready_times_out_on_this_runtime().await;
}

async fn a_flooding_daemon_that_is_never_ready_times_out_on_this_runtime() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Chatty",
        "exec yes",
        serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 2 }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    let started = Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        s.run_task(
            "Task",
            &step("true"),
            None,
            &crate::symbol_tables::empty_symbol_table(),
            None,
        ),
    )
    .await
    .expect("the wait ended");
    match r {
        Err(SessionError::EnvironmentDaemonFailed { reason, .. }) => assert_eq!(
            reason,
            "it was not READY within readinessTimeoutSeconds (2s); 0 of 0 restart(s) used \
             (restartPolicy.maxRestarts)"
        ),
        other => panic!("got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 3 and 7: the reason is an `openjd_fail` the daemon wrote just
/// before it exited, after many other lines, though all of them and the
/// exit are waiting together and a child holds the output: everything
/// written before the exit was seen counts as before it.
#[tokio::test]
async fn an_openjd_fail_after_many_lines_is_the_reason() {
    for lines in [10, 40, 200, 3000, 5000] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = daemon_env(
            "Fragile",
            &format!(
                "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
                 setsid sleep 3 & i=0; while [ $i -lt {lines} ]; do echo line $i; i=$((i+1)); done; \
                 echo 'openjd_fail: broken'; exit 1"
            ),
            serde_json::json!({ "type": "STDOUT" }),
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        std::fs::write(s.working_directory().join("go"), "").unwrap();
        // Block this (current-thread) runtime, so the lines and the exit
        // are all waiting when the daemon's tasks next run.
        std::thread::sleep(Duration::from_millis(800));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            s.daemon_state(&id),
            Some(DaemonState::Failed {
                reason: "onDaemonRun reported openjd_fail: broken; 0 of 0 restart(s) used \
                         (restartPolicy.maxRestarts)"
                    .into()
            }),
            "{lines} lines"
        );
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();
    }
}

/// The daemon `Fragile`: once `go` exists it writes `python` (a Python
/// expression for the bytes) to its stdout in one `os.write`, after
/// `setup` (Python statements, such as one that sets the pipe's size), and
/// exits 1, with a `setsid` child holding the output open. It touches
/// `written` just before it exits, only when the write succeeded, so a
/// failed setup or write fails the test's wait rather than passing it.
#[cfg(target_os = "linux")]
fn exit_after_one_write(setup: &str, python: &str) -> openjd_model::job::Environment {
    daemon_env(
        "Fragile",
        &format!(
            "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
             setsid sleep 3 & python3 -c \"import os, fcntl; {setup}; os.write(1, {python})\" && \
             touch written; exit 1"
        ),
        serde_json::json!({ "type": "STDOUT" }),
    )
}

/// The reason the daemon `Fragile` of [`exit_after_one_write`] failed for,
/// with the runtime blocked across its write and its exit.
#[cfg(target_os = "linux")]
async fn reason_after_one_write(setup: &str, python: &str) -> Option<DaemonState> {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let id = s
        .enter_environment(
            &exit_after_one_write(setup, python),
            &crate::symbol_tables::empty_symbol_table(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    // Block this (current-thread) runtime until the daemon has written
    // everything and is exiting, so that the exit and all its output wait
    // together, and the reader may already hold part of the output.
    let written = s.working_directory().join("written");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !written.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(written.exists(), "the daemon wrote its output");
    std::thread::sleep(Duration::from_millis(300));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let state = s.daemon_state(&id);
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
    state
}

/// §4.6 item 4 case 2: the runtime reads at least the first 65,536 bytes
/// waiting at the exit. An `openjd_fail` that ends 65,520 bytes into the
/// output, after 32,750 two-byte lines or 65,500 empty ones, is the reason:
/// the count of the bytes waiting includes those the reader already holds,
/// and an empty line is a line.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_openjd_fail_within_the_minimum_read_at_the_exit_is_the_reason() {
    for lines in ["b'x\\n' * 32750", "b'\\n' * 65500"] {
        assert_eq!(
            reason_after_one_write("pass", &format!("{lines} + b'openjd_fail: broken\\n'")).await,
            Some(DaemonState::Failed {
                reason: "onDaemonRun reported openjd_fail: broken; 0 of 0 restart(s) used \
                         (restartPolicy.maxRestarts)"
                    .into()
            }),
            "{lines}"
        );
    }
}

/// The prototype reads at most the reader's held bytes plus 65,536 lines at
/// the exit (case 2's minimum, which that many lines of one byte or more
/// cover): with the pipe
/// raised to 1 MiB, an `openjd_fail` after 200,000 empty lines is not read
/// as the instance's own output, so the exit is the reason.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_exit_read_stops_at_its_line_cap() {
    assert_eq!(
        reason_after_one_write(
            "fcntl.fcntl(1, 1031, 1 << 20)",
            "b'\\n' * 200000 + b'openjd_fail: beyond\\n'"
        )
        .await,
        Some(DaemonState::Failed {
            reason: "onDaemonRun exited (exit code: 1); 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                .into()
        })
    );
}

/// An `openjd_fail` after 20,000 two-byte lines, all written before the
/// exit (within a default 64 KB pipe), is the reason.
#[tokio::test]
async fn an_openjd_fail_after_a_pipe_of_short_lines_is_the_reason() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Fragile",
        "echo 'openjd_service_ready: up'; while [ ! -e go ]; do sleep 0.02; done; \
         setsid sleep 3 & python3 -c \"import os; os.write(1, b'x\\n' * 20000 + \
         b'openjd_fail: broken\\n')\"; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    std::thread::sleep(Duration::from_millis(800));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        s.daemon_state(&id),
        Some(DaemonState::Failed {
            reason: "onDaemonRun reported openjd_fail: broken; 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                .into()
        })
    );
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 item 7: an `openjd_redacted_env` line that is only partly written
/// when the daemon's exit is seen, and completed by a child that holds the
/// output, is redacted whole: no part of the value leaks.
#[tokio::test]
async fn a_redacted_line_split_at_the_exit_is_redacted_whole() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        daemon_env(
            "Leaky",
            "if [ -e relaunched ]; then echo 'openjd_service_ready: again'; sleep 600; fi; \
             touch relaunched; echo 'openjd_service_ready: up'; \
             while [ ! -e go ]; do sleep 0.02; done; \
             setsid sh -c 'sleep 1.2; printf \"cretXYZ\\n\"; touch emitted; sleep 3' & \
             printf 'openjd_redacted_env: K=topse'; exit 1",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    let id = s
        .enter_environment_with_profile(&env, &env.resolved_symtab, None, None, Some(&redacting()))
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    std::fs::write(s.working_directory().join("go"), "").unwrap();
    // The partial line and the exit wait together for this runtime.
    std::thread::sleep(Duration::from_millis(800));
    assert!(appears(&s, "emitted", Duration::from_secs(30)).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (state, out) = task(&mut s, "echo TASK topse$((0))cretXYZ | sed 's/0//'").await;
    assert_eq!(
        (state, out.as_str()),
        (ActionState::Success, "TASK ********")
    );
    assert_eq!(s.redact("value topsecretXYZ"), "value ********");
    s.exit_environment(&id.0, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 3 and 4: a daemon that exits at the moment its readiness
/// deadline is due, both ready at one poll, exited before it was READY: with
/// ports and a restart left its Environment is re-entered, not relaunched in
/// place for a timeout. Its exit is asked of the kernel, not of the order.
#[tokio::test]
async fn an_exit_and_a_deadline_at_one_poll_is_an_exit_before_ready() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env(
                    "Cache",
                    "if [ -e first ]; then echo 'openjd_service_ready: up'; sleep 600; fi; \
                     touch first; sleep 0.5; exit 1",
                    serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 1 }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            |a| a.on_enter = Some(action("echo enter >> enters.txt")),
        ),
        "1",
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    // Let the daemon launch, then block this (current-thread) runtime past
    // both its exit and its deadline.
    assert!(appears(&s, "first", Duration::from_secs(30)).await);
    std::thread::sleep(Duration::from_millis(1600));
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(read(&s, "enters.txt").lines().count(), 2, "one re-entry");
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// §4.6 items 3 and 6: a daemon that exited before its Environment's exit
/// began has failed, though the Session saw both only when its runtime got
/// to them (blocked here past the exit).
#[tokio::test]
async fn an_exit_seen_late_but_before_the_exit_began_is_a_failure() {
    for begin_first in [false, true] {
        let root = TempDir::new().unwrap();
        let mut s = session(&root);
        let env = daemon_env(
            "Fragile",
            "echo 'openjd_service_ready: up'; sleep 0.5; exit 3",
            serde_json::json!({ "type": "STDOUT" }),
        );
        let id = s
            .enter_environment(&env, &env.resolved_symtab, None, None)
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        std::thread::sleep(Duration::from_millis(1100));
        if begin_first {
            s.begin_environment_exit(&id).unwrap();
            // Let the supervisor see the start of the exit before the stop.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        s.exit_environment(&id, None, true, None).await.unwrap();
        // Ending-only although the exit kept the Session running: a daemon
        // failed.
        assert_eq!(
            s.state(),
            SessionState::ReadyEnding,
            "begin first: {begin_first}"
        );
        s.cleanup();
    }
}

/// A [`session`] whose `SessionConfig::log_tag` is `tag`, as `openjd run`
/// gives a Service Session.
fn tagged_session(root: &TempDir, tag: &str) -> Session {
    start_jitter();
    Session::with_config(SessionConfig {
        session_id: "daemons-tagged".into(),
        log_tag: Some(tag.into()),
        ..session_config(root)
    })
    .unwrap()
}

/// In a Session with a log tag, as a Service Session of `openjd run` is, the daemon runtime's own
/// records carry the Session's tag, as the Service runtime's do: the ports, an ignored message, a
/// launch that could not be made, an exit before READY and the re-entry it starts, a relaunch's
/// wait for an earlier daemon, the gate's wait
/// and its cancel, the FAILED verdict and the cancel it makes. The owner's records also carry the
/// daemon's action tag; the Session's carry only the Session's. Every record that names a daemon or
/// a daemon's Environment carries the tag, except the Session's records about itself, such as
/// the cleanup warning (specs/sessions/logging.md). In a Session with no tag, as a Task Session is, the same
/// records carry only the daemon's action tag, or none.
#[tokio::test]
async fn a_tagged_sessions_daemon_records_carry_its_tag() {
    testing_logger::setup();
    const TAG: &str = "[Service svc] ";
    // An exit before READY with a restart left re-enters the Environment
    // (§4.6 item 4), and the Task's gate waits for the second instance.
    let reenter = || {
        with_max_restarts(
            with_ports(
                daemon_env(
                    "Cache",
                    "if [ ! -e once ]; then touch once; exit 1; fi; sleep 0.5; \
                     echo 'openjd_service_ready: up'; sleep 600",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            "1",
        )
    };
    // An ignored message, READY, then an exit with no restarts left while
    // a Task runs.
    let fails = || {
        daemon_env(
            "Flaky",
            "echo 'openjd_env: A=1'; echo 'openjd_service_ready: up'; \
             while [ ! -e go ]; do sleep 0.05; done; exit 3",
            serde_json::json!({ "type": "STDOUT" }),
        )
    };
    // onDaemonRun cannot be started: its timeout does not resolve.
    let unstartable = || {
        let mut env = daemon_env("Broken", "true", serde_json::json!({ "type": "STDOUT" }));
        env.script
            .as_mut()
            .unwrap()
            .actions
            .on_daemon_run
            .as_mut()
            .unwrap()
            .timeout = Some(fs("not-a-number"));
        env
    };
    // Two READY daemons that fail once `go` exists: the earlier relaunches
    // in place and takes 3 s to be READY again, and the later's relaunch,
    // 0.3 s after its exit, waits for it (§4.6 item 2).
    let earlier = || {
        with_max_restarts(
            daemon_env(
                "Slow",
                "echo x >> slow.txt; if [ $(wc -l < slow.txt) -ge 2 ]; then sleep 3; \
                 echo 'openjd_service_ready: up'; sleep 600; fi; echo 'openjd_service_ready: up'; \
                 while [ ! -e go ]; do sleep 0.02; done; echo 'openjd_fail: broken'; sleep 600",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            "1",
        )
    };
    let later = || {
        with_max_restarts(
            daemon_env(
                "Later",
                "echo x >> later.txt; echo 'openjd_service_ready: up'; \
                 if [ $(wc -l < later.txt) -ge 2 ]; then sleep 600; fi; \
                 while [ ! -e go ]; do sleep 0.02; done; sleep 0.3; exit 1",
                serde_json::json!({ "type": "STDOUT" }),
            ),
            "1",
        )
    };
    // Never READY, so the gate's wait is canceled.
    let never = || {
        daemon_env(
            "Never",
            "sleep 600",
            serde_json::json!({ "type": "STDOUT" }),
        )
    };

    for tag in [Some("Service svc"), None] {
        let new_session = |root: &TempDir| match tag {
            Some(t) => tagged_session(root, t),
            None => session(root),
        };
        let root = TempDir::new().unwrap();
        let mut s = new_session(&root);
        let id = s
            .enter_environment(
                &reenter(),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
        s.exit_environment(&id, None, false, None).await.unwrap();
        s.cleanup();

        let root = TempDir::new().unwrap();
        let mut s = new_session(&root);
        let id = s
            .enter_environment(
                &fails(),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
            .unwrap();
        let (state, _) = task(&mut s, "touch go; sleep 30").await;
        assert_ne!(state, ActionState::Success);
        let _ = s.exit_environment(&id, None, false, None).await;
        s.cleanup();

        let root = TempDir::new().unwrap();
        let mut s = new_session(&root);
        if let Ok(id) = s
            .enter_environment(
                &unstartable(),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
        {
            let _ = s
                .run_task(
                    "Task",
                    &step("true"),
                    None,
                    &crate::symbol_tables::empty_symbol_table(),
                    None,
                )
                .await;
            let _ = s.exit_environment(&id, None, false, None).await;
        }
        s.cleanup();

        let root = TempDir::new().unwrap();
        let mut s = new_session(&root);
        let a = s
            .enter_environment(
                &earlier(),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
            .unwrap();
        let b = s
            .enter_environment(
                &later(),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
            .unwrap();
        let _ = s
            .run_task(
                "Task",
                &step("touch go; sleep 5"),
                None,
                &crate::symbol_tables::empty_symbol_table(),
                None,
            )
            .await;
        let _ = s.exit_environment(&b, None, false, None).await;
        let _ = s.exit_environment(&a, None, false, None).await;
        s.cleanup();

        let root = TempDir::new().unwrap();
        let mut s = new_session(&root);
        let id = s
            .enter_environment(
                &never(),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
            .unwrap();
        let cancel = s.cancel_handle();
        let canceler = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel(None, false);
        });
        s.wait_for_daemon_gate().await.unwrap();
        canceler.await.unwrap();
        s.exit_environment(&id, None, true, None).await.unwrap();
        s.cleanup();
    }

    testing_logger::validate(|logs| {
        let tagged: Vec<&str> = logs
            .iter()
            .filter(|l| l.body.starts_with(TAG))
            .map(|l| l.body.as_str())
            .collect();
        for expected in [
            "[Service svc] Environment 'Cache' daemon ports: main = 127.0.0.1:",
            "[Service svc] [Cache onDaemonRun] Environment 'Cache' daemon exited before it was \
             READY (",
            "[Service svc] Entering Environment 'Cache' again with new port numbers (restart 1)",
            "[Service svc] Waiting for Environment 'Cache' daemon to be READY",
            "[Service svc] [Flaky onDaemonRun] Ignoring openjd_env from Environment 'Flaky' \
             daemon onDaemonRun",
            "[Service svc] [Flaky onDaemonRun] Environment 'Flaky' daemon is FAILED: ",
            "[Service svc] [Flaky onDaemonRun] Canceling the running action: Environment 'Flaky' \
             daemon is FAILED",
            "[Service svc] [Broken onDaemonRun] Environment 'Broken' daemon onDaemonRun could not \
             be started: ",
            "[Service svc] Canceled while waiting for a daemon to be READY",
            "[Service svc] [Later onDaemonRun] Environment 'Later' daemon waits for the daemon of \
             an earlier Environment to be READY",
        ] {
            assert!(
                tagged.iter().any(|b| b.starts_with(expected)),
                "missing {expected:?} in {tagged:#?}"
            );
        }
        // The tagged Sessions run first: up to the first record of the
        // untagged ones, every record that names a daemon or one of the
        // daemons' Environments carries the tag, except the Session's
        // records about itself, which are untagged in every Session
        // (specs/sessions/logging.md).
        let split = logs
            .iter()
            .position(|l| l.body == "Initializing Open Job Description Session: daemons")
            .expect("the untagged Sessions' records");
        for body in logs[..split].iter().map(|l| l.body.as_str()) {
            let names_a_daemon = ["daemon", "Cache", "Flaky", "Broken", "Never"]
                .iter()
                .any(|n| body.contains(n));
            let about_itself = [
                "Initializing Open Job Description Session: ",
                "Session Working Directory: ",
                "Session's Embedded Files Directory: ",
                "Deleting working directory: ",
            ]
            .iter()
            .any(|p| body.starts_with(p));
            assert!(
                !names_a_daemon || about_itself || body.starts_with(TAG),
                "untagged: {body}"
            );
        }
        // The same records of the untagged Sessions carry no session tag.
        for expected in [
            "Environment 'Cache' daemon ports: main = 127.0.0.1:",
            "[Cache onDaemonRun] Environment 'Cache' daemon exited before it was READY (",
            "Entering Environment 'Cache' again with new port numbers (restart 1)",
            "Waiting for Environment 'Cache' daemon to be READY",
            "[Flaky onDaemonRun] Environment 'Flaky' daemon is FAILED: ",
            "Canceled while waiting for a daemon to be READY",
            "[Later onDaemonRun] Environment 'Later' daemon waits for the daemon of an earlier \
             Environment to be READY",
        ] {
            assert!(
                logs[split..].iter().any(|l| l.body.starts_with(expected)),
                "missing untagged {expected:?}"
            );
        }
    });
}

/// The daemon tests' Sessions mark what they start for the reaper
/// (`orphans`): a daemon's `onDaemonRun`, in a process group of its own,
/// carries this test process's token, so a test killed at a timeout leaves
/// no daemon running.
#[tokio::test]
async fn a_daemon_carries_the_orphan_token() {
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let env = daemon_env(
        "Marked",
        &format!(
            "printenv {} > token.txt; echo 'openjd_service_ready: up'; sleep 600",
            crate::orphans::TOKEN_VAR
        ),
        serde_json::json!({ "type": "STDOUT" }),
    );
    let id = s
        .enter_environment(&env, &env.resolved_symtab, None, None)
        .await
        .unwrap();
    assert_eq!(task(&mut s, "true").await.0, ActionState::Success);
    assert_eq!(read(&s, "token.txt").trim(), crate::orphans::run_token());
    s.exit_environment(&id, None, false, None).await.unwrap();
    s.cleanup();
}

/// `SessionCancelHandle::stop_daemon_gate`, which `openjd run` calls when a
/// Service becomes FAILED during the daemon wait or a Task, and the
/// `DaemonWait` each stopped wait returns (specs/sessions/daemons.md, "The
/// stop"). The daemon of 'Slow' (ports, three restarts) exits before READY
/// once `die` exists, writing `dying` just before, so the wait re-enters
/// 'Slow' (§4.6 item 4) unless the stop comes first.
///
/// - The stop comes while the wait is not polled, after the daemon has
///   exited, so the daemon change and the stop are both ready at its next
///   poll (a plain cancel was then lost in about a third of runs, since the
///   wait's unbiased `select!` took the change and the next pass made a new
///   token). Run 20 times: every run ends `Stopped`, and 'Slow' is neither
///   exited nor entered again. The stop is kept: a second wait ends
///   `Stopped`, and so does one after 'Slow' is exited, with no daemon left
///   and the canceled-wait flag cleared; the next Task ends canceled.
/// - The stop comes during the re-entry's onExit: the onExit runs to
///   completion and 'Slow' is not entered again (`Stopped`); an onExit that
///   then fails on its own is `ReentryFailed` with `canceled: false`.
/// - The stop, a plain cancel, or a cancel of the Session-wide token (an
///   interruption in `openjd run`) comes during the re-entry's onEnter: it
///   is canceled, `ReentryFailed` with `canceled: true`.
/// - A wait that nothing else would end: the stop cancels it, `Stopped`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_of_the_daemon_gate_is_kept_and_lets_an_on_exit_finish() {
    let env = || {
        with_max_restarts(
            with_actions(
                with_ports(
                    daemon_env(
                        "Slow",
                        "while [ ! -e die ]; do sleep 0.02; done; touch dying; exit 1",
                        serde_json::json!({ "type": "STDOUT" }),
                    ),
                    serde_json::json!([{ "name": "main" }]),
                ),
                |a| {
                    a.on_enter = Some(action(
                        "echo e >> entries; if [ -e enter_mode ] && [ \"$(wc -l < entries)\" -ge 2 ]; then touch entering; sleep 5; touch entered_again; fi",
                    ));
                    a.on_exit = Some(action(
                        "echo x >> exits; if [ -e exit_mode ]; then touch exiting; sleep 1; touch exited; exit \"$(cat exit_mode)\"; fi",
                    ));
                },
            ),
            "3",
        )
    };
    let wait_for = |path: std::path::PathBuf| async move {
        let end = Instant::now() + Duration::from_secs(30);
        while !path.exists() && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(path.exists(), "{} never appeared", path.display());
    };
    let lines = |dir: &std::path::Path, name: &str| {
        std::fs::read_to_string(dir.join(name))
            .unwrap_or_default()
            .lines()
            .count()
    };

    // How the stop (or, for "enter-cancel", a plain cancel, and for
    // "enter-token", the Session-wide token) reaches the wait: "race",
    // "exit 0", "exit 5", "enter-stop", "enter-cancel" or "enter-token".
    let cases = std::iter::repeat_n("race", 20).chain([
        "exit 0",
        "exit 5",
        "enter-stop",
        "enter-cancel",
        "enter-token",
    ]);
    for case in cases {
        let root = TempDir::new().unwrap();
        // "enter-token": the Session-wide cancel token, as `openjd run`'s
        // interruption cancels it.
        let session_token = tokio_util::sync::CancellationToken::new();
        start_jitter();
        let mut s = Session::with_config(SessionConfig {
            cancel_token: Some(session_token.clone()),
            ..session_config(&root)
        })
        .unwrap();
        let id = s
            .enter_environment(
                &env(),
                &crate::symbol_tables::empty_symbol_table(),
                None,
                None,
            )
            .await
            .unwrap();
        let dir = s.working_directory().to_path_buf();
        match case {
            "exit 0" => std::fs::write(dir.join("exit_mode"), "0").unwrap(),
            "exit 5" => std::fs::write(dir.join("exit_mode"), "5").unwrap(),
            "enter-stop" | "enter-cancel" | "enter-token" => {
                std::fs::write(dir.join("enter_mode"), "").unwrap()
            }
            _ => {}
        }
        let handle = s.cancel_handle();
        let outcome = {
            let mut wait = Box::pin(s.wait_for_daemon_gate());
            assert!(
                tokio::time::timeout(Duration::from_millis(200), &mut wait)
                    .await
                    .is_err(),
                "{case}: the wait did not hold"
            );
            std::fs::write(dir.join("die"), "").unwrap();
            match case {
                "race" => {
                    // Not polling the wait: the daemon exits, and its owner
                    // publishes the change, before the stop.
                    wait_for(dir.join("dying")).await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                "exit 0" | "exit 5" => tokio::select! {
                    r = &mut wait => panic!("{case}: the wait ended before the onExit: {r:?}"),
                    () = wait_for(dir.join("exiting")) => {}
                },
                _ => tokio::select! {
                    r = &mut wait => panic!("{case}: the wait ended before the onEnter: {r:?}"),
                    () = wait_for(dir.join("entering")) => {}
                },
            }
            if case == "enter-cancel" {
                assert!(handle.cancel(None, false), "{case}: nothing to cancel");
            } else if case == "enter-token" {
                session_token.cancel();
            } else {
                handle.stop_daemon_gate();
            }
            tokio::time::timeout(Duration::from_secs(30), &mut wait)
                .await
                .expect("the stopped wait did not end")
        };
        match case {
            "race" => {
                assert!(
                    matches!(outcome, Ok(DaemonWait::Stopped)),
                    "{case}: {outcome:?}"
                );
                assert!(dir.join("dying").exists());
                assert_eq!(lines(&dir, "entries"), 1, "{case}");
                assert_eq!(lines(&dir, "exits"), 0, "{case}");
                // The stop is kept, past the canceled-wait flag's clearing.
                assert!(matches!(
                    s.wait_for_daemon_gate().await,
                    Ok(DaemonWait::Stopped)
                ));
                s.exit_environment(&id, None, true, None).await.unwrap();
                assert!(matches!(
                    s.wait_for_daemon_gate().await,
                    Ok(DaemonWait::Stopped)
                ));
                assert_eq!(task(&mut s, "touch ran").await.0, ActionState::Canceled);
                assert!(!dir.join("ran").exists());
            }
            "exit 0" => {
                assert!(
                    matches!(outcome, Ok(DaemonWait::Stopped)),
                    "{case}: {outcome:?}"
                );
                assert!(dir.join("exited").exists(), "{case}");
                assert_eq!(lines(&dir, "entries"), 1, "{case}");
                assert_eq!(lines(&dir, "exits"), 1, "{case}");
            }
            "exit 5" => {
                match &outcome {
                    Ok(DaemonWait::ReentryFailed {
                        error: SessionError::EnvironmentScriptFailed { action, reason, .. },
                        canceled: false,
                    }) => {
                        assert_eq!(action, "onExit", "{outcome:?}");
                        assert!(reason.contains('5'), "{outcome:?}");
                    }
                    other => panic!("{case}: {other:?}"),
                }
                assert!(dir.join("exited").exists(), "{case}");
                assert_eq!(s.action_status().unwrap().exit_code, Some(5));
                assert_eq!(lines(&dir, "entries"), 1, "{case}");
            }
            _ => {
                match &outcome {
                    Ok(DaemonWait::ReentryFailed {
                        error: SessionError::EnvironmentScriptFailed { action, .. },
                        canceled: true,
                    }) => assert_eq!(action, "onEnter", "{outcome:?}"),
                    other => panic!("{case}: {other:?}"),
                }
                assert!(!dir.join("entered_again").exists(), "{case}");
                assert_eq!(lines(&dir, "entries"), 2, "{case}");
                assert_eq!(s.action_status().unwrap().state, ActionState::Canceled);
            }
        }
        s.cleanup();
    }

    // A daemon that is never READY and never exits: only the stop's cancel
    // of the gate's wait ends it, well before the readiness timeout.
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    s.enter_environment(
        &daemon_env(
            "Hold",
            "sleep 600",
            serde_json::json!({ "type": "STDOUT", "readinessTimeoutSeconds": 120 }),
        ),
        &crate::symbol_tables::empty_symbol_table(),
        None,
        None,
    )
    .await
    .unwrap();
    let stop = s.cancel_handle();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.stop_daemon_gate()
    });
    let result = tokio::time::timeout(Duration::from_secs(20), s.wait_for_daemon_gate())
        .await
        .expect("the stop did not end the wait");
    assert!(matches!(result, Ok(DaemonWait::Stopped)), "{result:?}");
    assert!(stopper.await.unwrap(), "the stop canceled nothing");
    s.cleanup();
}

/// A re-entry (§4.6 item 4) whose `onEnter` is refused before it begins is
/// the wait's own error, not a `DaemonWait::ReentryFailed`: the Session's
/// last action status is then the re-entry's `onExit`, which succeeded, so
/// a caller reporting a `ReentryFailed` with its action's exit code would
/// print that one. The daemon of 'A' (no ports, no restart) is READY; the
/// daemon of 'B' (ports, two restarts) exits before READY, so the wait
/// re-enters 'B', and B's `onExit` makes A's daemon exit, so A is FAILED
/// when B would be entered again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_re_entry_refused_before_its_on_enter_is_the_waits_error() {
    let a = daemon_env(
        "A",
        "echo 'openjd_service_ready: up'; while [ ! -e a_die ]; do sleep 0.02; done; exit 1",
        serde_json::json!({ "type": "STDOUT" }),
    );
    let b = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env(
                    "B",
                    "while [ ! -e b_die ]; do sleep 0.02; done; exit 1",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            |x| {
                x.on_enter = Some(action("echo e >> entries"));
                x.on_exit = Some(action("touch a_die; sleep 1; echo x >> exits"));
            },
        ),
        "2",
    );
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let table = crate::symbol_tables::empty_symbol_table();
    s.enter_environment(&a, &table, None, None).await.unwrap();
    s.enter_environment(&b, &table, None, None).await.unwrap();
    let dir = s.working_directory().to_path_buf();
    std::fs::write(dir.join("b_die"), "").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(30), s.wait_for_daemon_gate())
        .await
        .expect("the wait did not end");
    match &outcome {
        Err(SessionError::EnvironmentDaemonFailed { environment, .. }) => {
            assert_eq!(environment, "A", "{outcome:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(read(&s, "exits").lines().count(), 1);
    assert_eq!(read(&s, "entries").lines().count(), 1);
    assert_eq!(s.action_status().unwrap().exit_code, Some(0));
    s.cleanup();
}

/// A stop that comes while a re-entry's `onEnter` waits for an earlier
/// daemon (§4.6 items 2 and 4) ends that wait, and the re-entry is a
/// `DaemonWait::ReentryFailed` with `canceled: true`: the `onEnter` did not
/// fail on its own. The daemon of 'A' (no ports, one restart) is READY
/// until B's `onExit` makes it exit; its relaunch is never READY. The
/// daemon of 'B' (ports, two restarts) exits before READY, so the wait
/// re-enters 'B', whose entry then waits for A, and the stop comes there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_while_a_re_entry_waits_for_an_earlier_daemon_cancels_the_re_entry() {
    let a = with_max_restarts(
        daemon_env(
            "A",
            "if [ -e a_second ]; then sleep 600; fi; touch a_second; echo 'openjd_service_ready: up'; while [ ! -e a_die ]; do sleep 0.02; done; exit 1",
            serde_json::json!({ "type": "STDOUT" }),
        ),
        "1",
    );
    let b = with_max_restarts(
        with_actions(
            with_ports(
                daemon_env(
                    "B",
                    "while [ ! -e b_die ]; do sleep 0.02; done; exit 1",
                    serde_json::json!({ "type": "STDOUT" }),
                ),
                serde_json::json!([{ "name": "main" }]),
            ),
            |x| {
                x.on_enter = Some(action("echo e >> entries"));
                x.on_exit = Some(action("touch a_die; sleep 1; echo x >> exits"));
            },
        ),
        "2",
    );
    let root = TempDir::new().unwrap();
    let mut s = session(&root);
    let table = crate::symbol_tables::empty_symbol_table();
    s.enter_environment(&a, &table, None, None).await.unwrap();
    s.enter_environment(&b, &table, None, None).await.unwrap();
    let dir = s.working_directory().to_path_buf();
    std::fs::write(dir.join("b_die"), "").unwrap();
    let stop = s.cancel_handle();
    let exits = dir.join("exits");
    let stopper = tokio::spawn(async move {
        let end = Instant::now() + Duration::from_secs(30);
        while !exits.exists() && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The onExit has ended: the entry waits for A's relaunch now.
        tokio::time::sleep(Duration::from_millis(700)).await;
        stop.stop_daemon_gate()
    });
    let outcome = tokio::time::timeout(Duration::from_secs(30), s.wait_for_daemon_gate())
        .await
        .expect("the wait did not end");
    assert!(stopper.await.unwrap(), "the stop canceled nothing");
    assert!(
        matches!(
            outcome,
            Ok(DaemonWait::ReentryFailed {
                error: SessionError::Runtime(_),
                canceled: true
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(read(&s, "exits").lines().count(), 1);
    assert_eq!(read(&s, "entries").lines().count(), 1);
    assert!(dir.join("a_second").exists());
    s.cleanup();
}
