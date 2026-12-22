// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! End-to-end tests for the RFC 0009 Service Session runtime
//! (`openjd_sessions::ServiceSession`) with real subprocesses.
//!
//! `onRun` output is observed through `ServiceRunExit::stdout`
//! (`debug_collect_stdout`), ordering through trace files that actions
//! append to, and runtime decisions through the session log
//! (`testing_logger`). The `TCP_CONNECT` tests use a tiny `python3` socket
//! listener.

#![cfg(unix)] // sh/bash/python3 availability

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openjd_expr::format_string::FormatString;
use openjd_expr::symbol_table::{SerializedSymbolTable, SymbolTable};
use openjd_expr::ExprValue;
use openjd_model::job::service_symbols::{ServiceEndpoint, ServiceEndpoints};
use openjd_model::job::ServicePortProtocol;
use openjd_model::job::{
    Action, CancelationMode, CompletedTasksPolicy, EmbeddedFile, Environment, EnvironmentActions,
    EnvironmentScript, Service, ServiceActions, ServiceHealthCheck, ServicePort,
    ServiceRestartPolicy, ServiceScript,
};
use openjd_model::types::{FileType, JobParameterType, JobParameterValue};
use openjd_sessions::action::ActionState;
use openjd_sessions::{
    ActionStatus, PathFormat, PathMappingRule, ServiceHealth, ServiceSession, ServiceSessionConfig,
    ServiceSessionState, ServiceUnhealthy, SessionConfig, StickyBitPolicy,
};
use tempfile::TempDir;

use crate::orphans;

// ────────────────────────────────────────────────────────────────────
// Construction helpers
// ────────────────────────────────────────────────────────────────────

fn fs(s: &str) -> FormatString {
    FormatString::new(s).unwrap()
}

fn sh(script: &str) -> Action {
    Action {
        command: fs("sh"),
        args: Some(vec![fs("-c"), fs(script)]),
        timeout: None,
        cancelation: None,
    }
}

/// `sh -c` with NOTIFY_THEN_TERMINATE cancelation (SIGTERM, then SIGKILL
/// after `notify_secs`).
fn sh_ntt(script: &str, notify_secs: u64) -> Action {
    Action {
        cancelation: Some(CancelationMode::NotifyThenTerminate {
            notify_period_in_seconds: Some(fs(&notify_secs.to_string())),
        }),
        ..sh(script)
    }
}

/// A `TCP_CONNECT` check with the spec defaults (readiness interval 1 s,
/// health interval 30 s, threshold 3) and the given ready timeout.
fn tcp_check(ports: &[&str], readiness_timeout_seconds: u64) -> ServiceHealthCheck {
    ServiceHealthCheck::TcpConnect {
        ports: ports.iter().map(|p| p.to_string()).collect(),
        readiness_interval_seconds: 1,
        readiness_timeout_seconds,
        health_interval_seconds: 30,
        failure_threshold: 3,
    }
}

/// A `TCP_CONNECT` check monitored after READY every `health_interval`
/// seconds with the given threshold.
fn tcp_health_check(
    ports: &[&str],
    health_interval_seconds: u64,
    failure_threshold: u64,
) -> ServiceHealthCheck {
    ServiceHealthCheck::TcpConnect {
        ports: ports.iter().map(|p| p.to_string()).collect(),
        readiness_interval_seconds: 1,
        readiness_timeout_seconds: 300,
        health_interval_seconds,
        failure_threshold,
    }
}

/// A `STDOUT` check without a heartbeat.
fn stdout_check(readiness_timeout_seconds: u64) -> ServiceHealthCheck {
    ServiceHealthCheck::Stdout {
        readiness_timeout_seconds,
        health_interval_seconds: None,
        failure_threshold: 3,
    }
}

/// A `STDOUT` check expecting an `openjd_service_ready` heartbeat every
/// `health_interval_seconds` after READY.
fn stdout_heartbeat_check(
    health_interval_seconds: u64,
    failure_threshold: u64,
) -> ServiceHealthCheck {
    ServiceHealthCheck::Stdout {
        readiness_timeout_seconds: 300,
        health_interval_seconds: Some(health_interval_seconds),
        failure_threshold,
    }
}

/// A `COMMAND` check with the given readiness interval and ready timeout
/// and the spec's health defaults (30 s, threshold 3).
fn command_check(
    readiness_interval_seconds: u64,
    readiness_timeout_seconds: u64,
) -> ServiceHealthCheck {
    ServiceHealthCheck::Command {
        readiness_interval_seconds,
        readiness_timeout_seconds,
        health_interval_seconds: 30,
        failure_threshold: 3,
    }
}

/// A `COMMAND` check probing every second before READY and every
/// `health_interval_seconds` after, with the given threshold.
fn command_health_check(
    health_interval_seconds: u64,
    failure_threshold: u64,
) -> ServiceHealthCheck {
    ServiceHealthCheck::Command {
        readiness_interval_seconds: 1,
        readiness_timeout_seconds: 300,
        health_interval_seconds,
        failure_threshold,
    }
}

/// `sh -c` with an explicit `timeout`.
fn sh_timeout(script: &str, timeout_secs: u64) -> Action {
    Action {
        timeout: Some(fs(&timeout_secs.to_string())),
        ..sh(script)
    }
}

struct ServiceBuilder {
    service: Service,
}

impl ServiceBuilder {
    fn new(name: &str, ports: &[&str], on_run: Action) -> Self {
        Self {
            service: Service {
                name: name.into(),
                description: None,
                document: Default::default(),
                placement: Default::default(),
                scope: openjd_model::job::ServiceScope::AllSteps,
                dependencies: None,
                host_requirements: None,
                environment_parameters: None,
                environment_statuses: None,
                discarded_host_requirements: Vec::new(),
                ports: ports
                    .iter()
                    .map(|p| ServicePort {
                        name: p.to_string(),
                        port: None,
                        protocol: ServicePortProtocol::Tcp,
                    })
                    .collect(),
                health_check: tcp_check(ports, 300),
                restart_policy: ServiceRestartPolicy {
                    max_restarts: 0,
                    completed_tasks: Some(CompletedTasksPolicy::Rerun),
                },
                variables: None,
                script: ServiceScript {
                    let_bindings: None,
                    actions: ServiceActions {
                        on_enter: None,
                        on_run,
                        on_health_check: None,
                        on_exit: None,
                    },
                    embedded_files: None,
                },
                resolved_symtab: crate::symbol_tables::empty_symbol_table(),
            },
        }
    }
    fn health(mut self, check: ServiceHealthCheck) -> Self {
        self.service.health_check = check;
        self
    }
    /// Declare the named port `protocol: UDP`.
    fn udp_port(mut self, name: &str) -> Self {
        let port = self
            .service
            .ports
            .iter_mut()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("no port {name}"));
        port.protocol = ServicePortProtocol::Udp;
        self
    }
    fn on_enter(mut self, a: Action) -> Self {
        self.service.script.actions.on_enter = Some(a);
        self
    }
    fn on_exit(mut self, a: Action) -> Self {
        self.service.script.actions.on_exit = Some(a);
        self
    }
    fn on_health_check(mut self, a: Action) -> Self {
        self.service.script.actions.on_health_check = Some(a);
        self
    }
    fn variables(mut self, vars: &[(&str, &str)]) -> Self {
        self.service.variables = Some(
            vars.iter()
                .map(|(k, v)| (k.to_string(), fs(v)))
                .collect::<HashMap<_, _>>(),
        );
        self
    }
    fn lets(mut self, bindings: &[&str]) -> Self {
        self.service.script.let_bindings = Some(bindings.iter().map(|b| b.to_string()).collect());
        self
    }
    fn embedded_file(mut self, name: &str, data: &str, runnable: bool) -> Self {
        let file = EmbeddedFile {
            name: name.into(),
            file_type: FileType::Text,
            filename: None,
            data: Some(fs(data)),
            runnable: Some(runnable),
            end_of_line: None,
        };
        self.service
            .script
            .embedded_files
            .get_or_insert_with(Vec::new)
            .push(file);
        self
    }
    fn resolved_symtab(mut self, st: &SymbolTable) -> Self {
        self.service.resolved_symtab = SerializedSymbolTable::from_symtab(st);
        self
    }
    fn build(self) -> Service {
        self.service
    }
}

fn env(name: &str, on_enter: Option<Action>, on_exit: Option<Action>) -> Environment {
    Environment {
        name: name.into(),
        description: None,
        dependencies: None,
        script: Some(EnvironmentScript {
            let_bindings: None,
            actions: EnvironmentActions {
                on_enter,
                on_wrap_env_enter: None,
                on_wrap_task_run: None,
                on_wrap_env_exit: None,
                on_wrap_service_enter: None,
                on_wrap_service_run: None,
                on_wrap_service_health_check: None,
                on_wrap_service_exit: None,
                on_exit,
                on_daemon_run: None,
                on_daemon_health_check: None,
                on_wrap_daemon_run: None,
                on_wrap_daemon_health_check: None,
            },
            embedded_files: None,
        }),
        variables: None,
        resolved_symtab: crate::symbol_tables::empty_symbol_table(),
        ports: None,
        health_check: None,
        restart_policy: None,
    }
}

fn env_with_vars(name: &str, vars: &[(&str, &str)]) -> Environment {
    let mut e = env(name, None, None);
    e.variables = Some(vars.iter().map(|(k, v)| (k.to_string(), fs(v))).collect());
    e
}

/// Reserve a free loopback port by binding and releasing it.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn endpoints(name: &str, ports: &[(&str, u16)]) -> ServiceEndpoints {
    endpoints_with_protocols(
        name,
        &ports
            .iter()
            .map(|(p, port)| (*p, *port, ServicePortProtocol::Tcp))
            .collect::<Vec<_>>(),
    )
}

fn endpoints_with_protocols(
    name: &str,
    ports: &[(&str, u16, ServicePortProtocol)],
) -> ServiceEndpoints {
    ServiceEndpoints::new(
        name,
        ports
            .iter()
            .map(|(p, port, protocol)| {
                (
                    p.to_string(),
                    ServiceEndpoint {
                        port: *port,
                        protocol: *protocol,
                        bind_address: "127.0.0.1".into(),
                        connect_address: "127.0.0.1".into(),
                    },
                )
            })
            .collect(),
    )
}

fn session_config(root: &TempDir, id: &str) -> SessionConfig {
    SessionConfig {
        limits: Default::default(),
        session_id: id.into(),
        job_parameter_values: Default::default(),
        session_root_directory: Some(root.path().to_path_buf()),
        path_mapping_rules: None,
        retain_working_dir: true,
        callback: None,
        // Marks every process the Session starts, for the reaper.
        os_env_vars: Some(HashMap::from([(
            orphans::TOKEN_VAR.to_string(),
            orphans::run_token().to_string(),
        )])),
        user: None,
        profile: None,
        cancel_token: None,
        debug_collect_stdout: true,
        echo_openjd_directives: true,
        log_tag: None,
        sticky_bit_policy: StickyBitPolicy::Strict,
    }
}

fn service_session(
    root: &TempDir,
    service: Service,
    environments: Vec<Environment>,
    endpoints: ServiceEndpoints,
    in_scope: Vec<ServiceEndpoints>,
) -> ServiceSession {
    ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(root, &format!("svc-test:{}", service.name)),
        service,
        environments,
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints,
        in_scope_endpoints: in_scope,
        decide_end_on: None,
        action_check: None,
    })
    .unwrap()
}

/// A `python3` TCP listener that binds `Service.<svc>.main.bindAddress` /
/// `.port`, prints a line per argument, then serves until killed.
fn python_listener(svc: &str, extra_echo: &str) -> Action {
    let script = r#"
import socket, sys
host, port = sys.argv[1], int(sys.argv[2])
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((host, port))
s.listen(5)
print("listening", host, port, flush=True)
print("extra", sys.argv[3], flush=True)
while True:
    c, _ = s.accept()
    c.close()
"#;
    Action {
        command: fs("python3"),
        args: Some(vec![
            fs("-c"),
            fs(script),
            fs(&format!("{{{{Service.{svc}.main.bindAddress}}}}")),
            fs(&format!("{{{{Service.{svc}.main.port}}}}")),
            fs(extra_echo),
        ]),
        timeout: None,
        cancelation: None,
    }
}

fn read_trace(path: &PathBuf) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn lines(s: &str) -> Vec<&str> {
    s.lines().collect()
}

// ────────────────────────────────────────────────────────────────────
// Readiness
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn tcp_connect_readiness_becomes_ready_then_cancel_and_end() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let port = free_port();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        python_listener("svc", "{{Service.svc.main.connectAddress}}"),
    )
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );

    assert_eq!(ss.state(), ServiceSessionState::Created);
    assert!(ss.health().is_none());
    ss.enter().await.unwrap();
    assert_eq!(ss.state(), ServiceSessionState::Entered);
    ss.launch().await.unwrap();
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert_eq!(ss.launch_count(), 1);

    let ready = ss.wait_ready().await.unwrap();
    assert_eq!(
        ready,
        ServiceHealth::Ready {
            message: None,
            failed_probes: 0
        }
    );
    assert!(ss.health().unwrap().is_ready());
    // READY requires onRun still running.
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert!(ss.run_exit().is_none());

    assert!(ss.cancel_run(None));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Canceled);
    assert!(exit.canceled);
    assert_eq!(ss.state(), ServiceSessionState::Exited);
    assert_eq!(
        lines(&exit.stdout),
        vec![
            format!("listening 127.0.0.1 {port}").as_str(),
            "extra 127.0.0.1"
        ]
    );
    // Canceling again is a no-op once exited.
    assert!(!ss.cancel_run(None));

    let working_dir = ss.session().working_directory().to_path_buf();
    assert!(working_dir.exists());
    ss.end().await.unwrap();
    assert_eq!(ss.state(), ServiceSessionState::Ended);
    // retain_working_dir is set in the test config, so the directory stays.
    assert!(working_dir.exists());

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(&"--------- Starting Service: svc"));
        assert!(bodies.contains(&"--------- Service onRun: svc (launch 1)"));
        assert!(bodies.contains(&"Health check: TCP_CONNECT (readinessTimeoutSeconds 300, readinessIntervalSeconds 1, healthIntervalSeconds 30, failureThreshold 3)"));
        assert!(bodies.contains(&"Service 'svc' is READY"));
        assert!(bodies.contains(&"Canceling Service 'svc' onRun"));
        assert!(
            bodies.contains(
                &"Service 'svc' onRun exited: Canceled (exit code: N/A), canceled by the runtime"
            ),
            "{bodies:?}"
        );
        assert!(bodies.contains(&"--------- Ending Service: svc"));
    });
}

#[tokio::test]
async fn stdout_readiness_carries_message_and_dedups() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: warmed up; echo openjd_service_ready: again; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let ready = ss.start().await.unwrap();
    assert_eq!(
        ready,
        ServiceHealth::Ready {
            message: Some("warmed up".into()),
            failed_probes: 0
        }
    );
    // Give the second line time to arrive: it must not change the message.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        ss.health(),
        Some(ServiceHealth::Ready {
            message: Some("warmed up".into()),
            failed_probes: 0
        })
    );
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Canceled);
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert_eq!(
            bodies
                .iter()
                .filter(|b| **b == "Service 'svc' is READY: warmed up")
                .count(),
            1
        );
        assert!(bodies.contains(&"openjd_service_ready: warmed up"));
        assert!(bodies.contains(&"openjd_service_ready: again"));
    });
}

#[tokio::test]
async fn service_ready_message_ignored_under_tcp_connect_and_readiness_times_out() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let port = free_port();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: nope; sleep 30"),
    )
    .health(tcp_check(&["main"], 2))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );
    let started = std::time::Instant::now();
    let ready = ss.start().await.unwrap();
    assert_eq!(ready, ServiceHealth::TimedOut);
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(started.elapsed() < Duration::from_secs(10));
    // The instance failed but onRun is still running: the caller cancels it.
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert!(ss.run_exit().is_none());
    assert!(ss.cancel_run(Some(Duration::ZERO)));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Canceled);
    assert!(exit.canceled);
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(
            &"Ignoring openjd_service_ready from Service 'svc' onRun: its health check type is TCP_CONNECT"
        ), "{bodies:?}");
        assert!(bodies
            .contains(&"Service 'svc' did not become READY within 2s (TCP_CONNECT health check)"));
    });
}

#[tokio::test]
async fn stdout_readiness_timeout_when_never_emitted() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .health(stdout_check(1))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::TimedOut);
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
}

#[tokio::test]
async fn tcp_connect_probes_only_listed_ports() {
    // Two declared ports, but the readiness check names only `main`; the
    // listener binds `main` only, so READY must still be reached.
    let root = TempDir::new().unwrap();
    let main_port = free_port();
    let other_port = free_port();
    let service = ServiceBuilder::new("svc", &["main", "other"], python_listener("svc", "x"))
        .health(tcp_check(&["main"], 300))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", main_port), ("other", other_port)]),
        vec![],
    );
    assert_eq!(
        ss.start().await.unwrap(),
        ServiceHealth::Ready {
            message: None,
            failed_probes: 0
        }
    );
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
}

// ────────────────────────────────────────────────────────────────────
// Instance exit
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn on_run_exit_before_ready_is_detected() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("echo starting; exit 3"))
        .health(stdout_check(300))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let ready = ss.start().await.unwrap();
    assert_eq!(ready, ServiceHealth::ExitedBeforeReady);
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Failed);
    assert_eq!(exit.exit_code, Some(3));
    assert!(!exit.canceled);
    assert_eq!(exit.fail_message, None);
    assert_eq!(lines(&exit.stdout), vec!["starting"]);
    assert_eq!(ss.state(), ServiceSessionState::Exited);
    assert_eq!(ss.run_exit(), Some(exit));
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(&"Service 'svc' onRun exited before becoming READY"));
        assert!(bodies.contains(&"Service 'svc' onRun exited: Failed (exit code: 3)"));
    });
}

#[tokio::test]
async fn on_run_exit_after_ready_reports_status_and_fail_message() {
    let root = TempDir::new().unwrap();
    // Template Schemas §9.7: the openjd_fail line is itself the
    // instance failure — the runtime cancels onRun (TERMINATE here) before
    // the process gets to its own exit, so the sleep after the line never
    // completes and NEVER_PRINTED does not appear.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(
            "echo openjd_service_ready: up; sleep 1; echo openjd_status: shutting down; \
            echo openjd_fail: disk full; sleep 30; echo NEVER_PRINTED; exit 0",
        ),
    )
    .health(stdout_check(300))
    .build();
    let statuses: Arc<Mutex<Vec<ActionStatus>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = statuses.clone();
    let mut config = session_config(&root, "svc-test:cb");
    config.callback = Some(Box::new(move |_, status| {
        sink.lock().unwrap().push(status.clone());
    }));
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert_eq!(
        ss.start().await.unwrap(),
        ServiceHealth::Ready {
            message: Some("up".into()),
            failed_probes: 0
        }
    );
    // An exit-watch receiver is the asynchronous notification.
    let mut watch = ss.exit_watch().unwrap();
    watch.changed().await.unwrap();
    let from_watch = watch.borrow().clone().unwrap();
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit, from_watch);
    // The runtime canceled onRun on its openjd_fail line: a runtime cancel,
    // not the caller's (`canceled` is false — it IS an instance failure), with
    // the message as the reported failure and the reason.
    assert_eq!(exit.state, ActionState::Canceled);
    assert_eq!(exit.exit_code, None);
    assert!(!exit.canceled);
    assert_eq!(exit.reported_failure.as_deref(), Some("disk full"));
    assert_eq!(exit.fail_message.as_deref(), Some("disk full"));
    assert!(!exit.stdout.contains("NEVER_PRINTED"), "{}", exit.stdout);
    // The health watch published the failure the moment the line was read,
    // so a scheduler sees the instance UNREADY before the exit lands.
    assert_eq!(
        ss.health(),
        Some(ServiceHealth::Failed {
            message: "disk full".into()
        })
    );
    let status = ss.action_status().unwrap();
    assert_eq!(status.state, ActionState::Canceled);
    assert_eq!(status.status_message.as_deref(), Some("shutting down"));
    assert_eq!(status.fail_message.as_deref(), Some("disk full"));
    assert_eq!(status.exit_code, None);
    ss.end().await.unwrap();

    let statuses = statuses.lock().unwrap();
    assert_eq!(statuses.first().unwrap().state, ActionState::Running);
    assert!(statuses
        .iter()
        .any(|s| s.status_message.as_deref() == Some("shutting down")));
    assert_eq!(statuses.last().unwrap().state, ActionState::Canceled);
}

/// `openjd_fail` before READY is a reported failure too: onRun is canceled
/// at once, `wait_ready` reports the exit, and the message is carried. The
/// cancelation uses onRun's own method (NOTIFY_THEN_TERMINATE here: the
/// trap runs).
#[tokio::test]
async fn on_run_openjd_fail_before_ready_cancels_with_its_own_method() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            &format!(
                "trap 'echo got-term >> {t}; exit 7' TERM; echo openjd_fail: no license; \
                 while :; do sleep 0.1; done"
            ),
            10,
        ),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    let health = ss.start().await.unwrap();
    // `wait_ready` returns the published failure (terminal), not
    // ExitedBeforeReady: the Service said so itself.
    assert_eq!(
        health,
        ServiceHealth::Failed {
            message: "no license".into()
        },
        "{health:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.reported_failure.as_deref(), Some("no license"));
    assert!(!exit.canceled);
    assert_eq!(exit.exit_code, Some(7), "the trap ran: {exit:?}");
    assert_eq!(read_trace(&trace), vec!["got-term"]);
    ss.end().await.unwrap();
}

/// The failure is published on the health watch at once — while `onRun`
/// is still exiting under a NOTIFY_THEN_TERMINATE grace — so a scheduler
/// learns the instance is UNREADY without waiting for the exit.
#[tokio::test]
async fn reported_failure_is_published_before_on_run_exits() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            "trap '' TERM; echo openjd_service_ready: up; sleep 0.3; echo openjd_fail: store corrupt; \
             while :; do sleep 0.1; done",
            3,
        ),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let mut health = ss.health_watch().unwrap();
    assert!(health.borrow_and_update().is_ready());
    let started = std::time::Instant::now();
    health.changed().await.unwrap();
    assert_eq!(
        health.borrow().clone(),
        ServiceHealth::Failed {
            message: "store corrupt".into()
        }
    );
    // Well before the 3 s terminate: the exit has not landed yet.
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(ss.run_exit().is_none(), "{:?}", ss.run_exit());
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.reported_failure.as_deref(), Some("store corrupt"));
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    ss.end().await.unwrap();
}

/// A reported failure cancels a `COMMAND` probe invocation in flight with
/// the check's own cancelation method, and no further probe starts. onRun
/// reports the failure only once the probe has started (`check-start` is in
/// the trace), and the test waits for the probe's `check-term`, so neither
/// depends on timing.
#[tokio::test]
async fn reported_failure_cancels_an_in_flight_command_probe() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "i=0; while ! grep -q check-start '{t}' 2>/dev/null && [ $i -lt 2000 ]; do \
             sleep 0.01; i=$((i+1)); done; echo openjd_fail: store corrupt; sleep 30"
        )),
    )
    .health(command_check(1, 300))
    .on_health_check(sh_ntt(
        &format!(
            "echo check-start >> {t}; trap 'echo check-term >> {t}; exit 1' TERM; \
             while :; do sleep 0.1; done"
        ),
        10,
    ))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let health = ss.start().await.unwrap();
    assert_eq!(
        health,
        ServiceHealth::Failed {
            message: "store corrupt".into()
        },
        "{health:?}"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while read_trace(&trace).len() < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(read_trace(&trace), vec!["check-start", "check-term"]);
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["check-start", "check-term"]);
}

/// A reported failure's message is redacted like the echoed line: a value
/// registered with `openjd_redacted_env` does not reach the reason.
#[tokio::test]
async fn reported_failure_message_is_redacted() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        // (The variable itself is set only under REDACTED_ENV_VARS; the
        // value is redacted regardless, which is what this checks.)
        sh("echo openjd_service_ready: up; echo openjd_fail: bad hunter2xyz; sleep 30"),
    )
    .on_enter(sh("echo openjd_redacted_env: SECRET=hunter2xyz"))
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.enter().await.unwrap();
    ss.launch().await.unwrap();
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(
        exit.reported_failure.as_deref(),
        Some("bad ********"),
        "{exit:?}"
    );
    assert_eq!(exit.fail_message.as_deref(), Some("bad ********"));
    assert!(!format!("{exit:?}").contains("hunter2xyz"), "{exit:?}");
    ss.end().await.unwrap();
}

/// An `openjd_redacted_env` from `onRun` is ignored as an env change but
/// its value joins the Session's redaction set, so a later action echoing
/// it is redacted (service-session.md "Messages").
#[tokio::test]
async fn on_run_redacted_env_value_is_redacted_in_on_exit() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; echo openjd_redacted_env: K=topsecret1; sleep 30"),
    )
    .on_exit(sh(
        "echo EXIT sees topsecret1; echo openjd_fail: leaked topsecret1; exit 1",
    ))
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    tokio::time::sleep(Duration::from_millis(300)).await;
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    // onExit fails (exit 1); its reason carries the redacted message.
    let err = ss.end().await.unwrap_err().to_string();
    assert!(err.contains("leaked ********"), "{err}");
    assert!(!err.contains("topsecret1"), "{err}");
}

/// Only the first `openjd_fail` line acts; later lines (drained after the
/// cancel) only update the status message, and a second cancel is not
/// issued. Probing has stopped: a `openjd_service_ready` line after the
/// failure does not make the instance READY.
#[tokio::test]
async fn on_run_openjd_fail_first_line_wins_and_stops_probing() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_fail: first; echo openjd_fail: second; echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let health = ss.start().await.unwrap();
    assert!(!health.is_ready(), "{health:?}");
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.reported_failure.as_deref(), Some("first"));
    assert!(!exit.canceled);
    ss.end().await.unwrap();
}

/// The caller's own cancel racing a reported failure: the caller cancels
/// with a NOTIFY_THEN_TERMINATE grace period, and onRun prints `openjd_fail`
/// from its TERM trap, inside that window. Both are recorded — the message
/// is carried — but `canceled` is true, so the exit is not an instance
/// failure (as for an UNHEALTHY exit the caller's cancel raced).
#[tokio::test]
async fn caller_cancel_racing_a_reported_failure_is_not_an_instance_failure() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            "trap 'echo openjd_fail: shutting down badly; sleep 0.3; exit 3' TERM; \
             echo openjd_service_ready: up; while :; do sleep 0.1; done",
            10,
        ),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    assert!(ss.cancel_run(None));
    let exit = ss.wait_exit().await.unwrap();
    assert!(exit.canceled, "{exit:?}");
    assert_eq!(exit.exit_code, Some(3), "{exit:?}");
    // The caller's cancel came first: the line is a message in passing, not
    // a reported failure (the health watch is not turned to `Failed`), but
    // the text is still carried as the fail message.
    assert_eq!(exit.reported_failure, None, "{exit:?}");
    assert_eq!(exit.fail_message.as_deref(), Some("shutting down badly"));
    assert!(
        !matches!(ss.health(), Some(ServiceHealth::Failed { .. })),
        "{:?}",
        ss.health()
    );
    ss.end().await.unwrap();
}

/// After `onRun` exits but before the caller settles the state (the exit is
/// published on `exit_watch` while the state is still RUNNING),
/// `cancel_run` reports nothing to cancel and `launch` observes the exit and
/// relaunches — the contract public-api.md states ("relaunch with `launch()`
/// once exited").
#[tokio::test]
async fn launch_after_an_unobserved_exit_relaunches_without_wait_exit() {
    let root = TempDir::new().unwrap();
    // Each instance exits only once the test creates `go`, and removes it,
    // so READY is always observed before the exit (an instance that exits
    // at once can be seen as exited before READY on a loaded host).
    let go = root.path().join("go");
    let script = format!(
        "echo openjd_service_ready: up; while [ ! -e '{go}' ]; do sleep 0.02; done; \
         rm -f '{go}'; exit 3",
        go = go.display()
    );
    let service = ServiceBuilder::new("svc", &["main"], sh(&script))
        .health(stdout_check(300))
        .build();
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:unobserved"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    // Wait for the exit to be published without calling wait_exit/end.
    let mut watch = ss.exit_watch().unwrap();
    std::fs::write(&go, b"").unwrap();
    watch.changed().await.unwrap();
    assert_eq!(ss.state(), ServiceSessionState::Running);
    // Nothing to cancel: the onRun has already exited.
    assert!(!ss.cancel_run(Some(Duration::ZERO)));
    // launch() reclaims the exit and starts a second instance, which itself
    // runs its own onRun (exit 3 again) and whose exit is then observed.
    ss.launch().await.unwrap();
    assert_eq!(ss.launch_count(), 2);
    assert!(ss.wait_ready().await.unwrap().is_ready());
    std::fs::write(&go, b"").unwrap();
    let exit2 = ss.wait_exit().await.unwrap();
    assert_eq!(exit2.exit_code, Some(3));
    assert_eq!(ss.state(), ServiceSessionState::Exited);
    ss.end().await.unwrap();
}

#[tokio::test]
async fn on_run_command_not_found_is_a_failed_exit() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        Action {
            command: fs("/nonexistent/openjd-service-binary"),
            args: None,
            timeout: None,
            cancelation: None,
        },
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::ExitedBeforeReady);
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Failed);
    assert_eq!(exit.exit_code, None);
    assert!(exit
        .fail_message
        .as_deref()
        .unwrap()
        .starts_with("Failed to start subprocess '/nonexistent/openjd-service-binary'"));
    ss.end().await.unwrap();
}

#[tokio::test]
async fn on_run_declared_timeout_is_an_instance_failure() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        Action {
            timeout: Some(fs("1")),
            ..sh("echo openjd_service_ready: up; sleep 30")
        },
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Timeout);
    assert!(!exit.canceled);
    ss.end().await.unwrap();
}

// ────────────────────────────────────────────────────────────────────
// Environment variables
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn on_enter_env_vars_reach_on_run_and_precedence_holds() {
    let root = TempDir::new().unwrap();
    let port = free_port();
    // Environment < Service variables < onEnter: A is set at all three
    // levels, B at the first two, C only by the Environment; D is unset by
    // onEnter; E is redacted by onEnter.
    let environment = env_with_vars(
        "provision",
        &[("A", "env"), ("B", "env"), ("C", "env"), ("D", "env")],
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        // The redacted E must not appear in captured output; prove it reached
        // the process by printing its length instead.
        sh(r#"echo "A=$A B=$B C=$C D=${D:-unset} E_LEN=${#E} PORT=$PORT WD=$OPENJD_SESSION_WORKING_DIR"; echo openjd_service_ready: ok; sleep 30"#),
    )
    .health(stdout_check(300))
    .variables(&[("A", "svc"), ("B", "svc-{{Service.svc.main.port}}"), ("PORT", "{{Service.svc.main.port}}")])
    .on_enter(sh(r#"echo "enter sees A=$A B=$B C=$C PORT=$PORT"; echo openjd_env: A=enter; echo openjd_unset_env: D; echo openjd_redacted_env: E=s3cret"#))
    .build();
    let mut config = session_config(&root, "svc-test:env");
    config.profile = Some(
        openjd_model::ModelProfile::new(openjd_model::SpecificationRevision::V2023_09)
            .with_extensions(
                [openjd_model::ModelExtension::RedactedEnvVars]
                    .into_iter()
                    .collect(),
            ),
    );
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![environment],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", port)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    let wd = ss.session().working_directory().display().to_string();
    assert_eq!(
        lines(&exit.stdout),
        vec![
            format!("A=enter B=svc-{port} C=env D=unset E_LEN=6 PORT={port} WD={wd}").as_str(),
            "openjd_service_ready: ok",
        ]
    );
    ss.end().await.unwrap();
}

/// Without `REDACTED_ENV_VARS` (and in revision 2023-09) an `onEnter`
/// `openjd_redacted_env` does not set the variable for `onRun`; its value
/// is still redacted from the Session's output.
#[tokio::test]
async fn on_enter_redacted_env_is_not_set_without_redacted_env_vars() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(r#"echo "E_LEN=${#E}"; echo openjd_service_ready: ok; sleep 30"#),
    )
    .health(stdout_check(300))
    .on_enter(sh("echo openjd_redacted_env: E=s3cret; echo enter s3cret"))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(
        lines(&exit.stdout),
        vec!["E_LEN=0", "openjd_service_ready: ok"]
    );
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(&"enter ********"), "{bodies:?}");
        assert!(!bodies.iter().any(|b| b.contains("s3cret")), "{bodies:?}");
    });
}

#[tokio::test]
async fn env_messages_from_on_run_and_on_exit_are_ignored() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_env: FROM_RUN=1; echo openjd_unset_env: PATH; echo openjd_service_ready: ok; exit 0"),
    )
    .health(stdout_check(300))
    .on_exit(sh(&format!(
        "echo openjd_env: FROM_EXIT=1; echo \"exit FROM_RUN=${{FROM_RUN:-unset}} PATH_SET=${{PATH:+yes}}\" >> {}",
        trace.display()
    )))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.start().await.unwrap();
    let exit = ss.wait_exit().await.unwrap();
    // Not canceled or failed by the ignored (and would-be malformed) lines.
    assert_eq!(exit.state, ActionState::Success);
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["exit FROM_RUN=unset PATH_SET=yes"]);
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(
            &"Ignoring openjd_env from Service 'svc' onRun: environment variable messages are honored only from onEnter"
        ));
        assert!(bodies.contains(
            &"Ignoring openjd_unset_env from Service 'svc' onRun: environment variable messages are honored only from onEnter"
        ));
        assert!(bodies.contains(
            &"Ignoring openjd_env from Service 'svc' onExit: environment variable messages are honored only from onEnter"
        ));
    });
}

// ────────────────────────────────────────────────────────────────────
// Cancel, onExit, relaunch
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn end_cancels_running_on_run_with_its_method_then_runs_on_exit_and_exits_envs() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let environment = env(
        "outer",
        Some(sh(&format!("echo env-enter >> {t}"))),
        Some(sh(&format!("echo env-exit >> {t}"))),
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            &format!("trap 'echo run-got-term >> {t}; exit 0' TERM; echo openjd_service_ready: ok; while true; do sleep 0.1; done"),
            10,
        ),
    )
    .health(stdout_check(300))
    .on_enter(sh(&format!("echo svc-enter >> {t}")))
    .on_exit(sh(&format!("echo svc-exit >> {t}")))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![environment],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    assert_eq!(ss.state(), ServiceSessionState::Running);
    let started = std::time::Instant::now();
    ss.end().await.unwrap();
    // SIGTERM was honored promptly (well under the 10s grace).
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(ss.state(), ServiceSessionState::Ended);
    let exit = ss.run_exit().unwrap();
    assert_eq!(exit.state, ActionState::Canceled);
    assert!(exit.canceled);
    assert_eq!(
        read_trace(&trace),
        vec![
            "env-enter",
            "svc-enter",
            "run-got-term",
            "svc-exit",
            "env-exit"
        ]
    );
    assert!(ss.session().environments_entered().is_empty());
}

#[tokio::test]
async fn relaunch_within_session_preserves_on_enter_env_and_does_not_rerun_on_enter() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    // onRun announces readiness and then waits for a stop file before exiting
    // with status 1, so that READY is always observed while onRun is still
    // running (How Jobs Are Run "Service lifecycle" constraint 10 would
    // otherwise make a fast exit race the readiness line).
    let stop = root.path().join("stop");
    let stop_s = stop.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo \"run TOKEN=$TOKEN WD=$OPENJD_SESSION_WORKING_DIR\" >> {t}; echo openjd_service_ready: ok; \
             while [ ! -e {stop_s} ]; do sleep 0.05; done; rm -f {stop_s}; exit 1"
        )),
    )
    .health(stdout_check(300))
    .on_enter(sh(&format!("echo svc-enter >> {t}; echo openjd_env: TOKEN=abc123")))
    .on_exit(sh(&format!("echo svc-exit >> {t}")))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let wd = ss.session().working_directory().display().to_string();

    assert!(ss.start().await.unwrap().is_ready());
    std::fs::write(&stop, b"").unwrap();
    let first = ss.wait_exit().await.unwrap();
    assert_eq!(first.exit_code, Some(1));
    assert!(!first.canceled);
    assert_eq!(ss.state(), ServiceSessionState::Exited);

    // Relaunch: same Session, same working directory, onEnter not re-run.
    ss.launch().await.unwrap();
    assert_eq!(ss.launch_count(), 2);
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert_eq!(ss.health(), Some(ServiceHealth::Pending));
    assert!(ss.wait_ready().await.unwrap().is_ready());
    std::fs::write(&stop, b"").unwrap();
    let second = ss.wait_exit().await.unwrap();
    assert_eq!(second.exit_code, Some(1));
    ss.end().await.unwrap();

    assert_eq!(
        read_trace(&trace),
        vec![
            "svc-enter",
            format!("run TOKEN=abc123 WD={wd}").as_str(),
            format!("run TOKEN=abc123 WD={wd}").as_str(),
            "svc-exit",
        ]
    );
}

#[tokio::test]
async fn launch_is_rejected_while_on_run_is_running() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: ok; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    // Constraint 5: at most one running onRun per Session.
    let err = ss.launch().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Service Session must be in ENTERED or EXITED state, current: RUNNING"
    );
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    assert_eq!(
        ss.end().await.unwrap_err().to_string(),
        "Service Session must be in CREATED or ENTERED or RUNNING or EXITED or START_FAILED state, current: ENDED"
    );
}

// ────────────────────────────────────────────────────────────────────
// Start failures and onExit failures
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn on_enter_failure_is_a_start_failure_and_end_still_runs_on_exit() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let environment = env(
        "outer",
        Some(sh(&format!("echo env-enter >> {t}"))),
        Some(sh(&format!("echo env-exit >> {t}"))),
    );
    let service = ServiceBuilder::new("svc", &["main"], sh(&format!("echo run >> {t}; sleep 30")))
        .on_enter(sh(&format!(
            "echo svc-enter >> {t}; echo openjd_fail: no license; exit 2"
        )))
        .on_exit(sh(&format!("echo svc-exit >> {t}")))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![environment],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let err = ss.enter().await.unwrap_err();
    // Template Schemas §9.7: the openjd_fail message accompanies the
    // start failure it explains.
    assert_eq!(
        err.to_string(),
        "Service 'svc' onEnter failed: exit code: 2; openjd_fail: no license"
    );
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    let status = ss.action_status().unwrap();
    assert_eq!(status.state, ActionState::Failed);
    assert_eq!(status.fail_message.as_deref(), Some("no license"));
    assert_eq!(
        ss.launch().await.unwrap_err().to_string(),
        "Service Session must be in ENTERED or EXITED state, current: START_FAILED"
    );
    assert!(ss.wait_ready().await.is_err());
    ss.end().await.unwrap();
    // onExit runs because an action of the Service (onEnter) ran; onRun never did.
    assert_eq!(
        read_trace(&trace),
        vec!["env-enter", "svc-enter", "svc-exit", "env-exit"]
    );
}

/// As for every action in this crate, `openjd_fail` makes the action
/// `Failed` even when it exits 0 (open question Q1 in
/// `specs/service-extension-status.md`); the reason then leads with the
/// cause rather than reading "failed: exit code: 0".
#[tokio::test]
async fn openjd_fail_with_exit_zero_fails_on_enter_and_on_exit_naming_the_message_first() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .on_enter(sh("echo 'openjd_fail: just a note'; exit 0"))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert_eq!(
        ss.enter().await.unwrap_err().to_string(),
        "Service 'svc' onEnter failed: openjd_fail: just a note (exit code: 0)"
    );
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    ss.end().await.unwrap();

    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .on_exit(sh("echo 'openjd_fail: cleanup note'; exit 0"))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.enter().await.unwrap();
    ss.launch().await.unwrap();
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    assert_eq!(
        ss.end().await.unwrap_err().to_string(),
        "Service 'svc' onExit failed: openjd_fail: cleanup note (exit code: 0)"
    );
    assert_eq!(ss.state(), ServiceSessionState::Ended);
}

#[tokio::test]
async fn cancel_handle_cancels_a_running_on_enter() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .on_enter(sh_ntt(
            &format!(
                "trap 'echo enter-got-term >> {t}; exit 0' TERM; while true; do sleep 0.1; done"
            ),
            10,
        ))
        .on_exit(sh(&format!("echo svc-exit >> {t}")))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let handle = ss.cancel_handle();
    let canceler = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        handle.cancel(None, false)
    });
    let err = ss.enter().await.unwrap_err();
    assert_eq!(err.to_string(), "Service 'svc' onEnter failed: canceled");
    assert!(canceler.await.unwrap(), "an action was running to cancel");
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    assert_eq!(ss.action_status().unwrap().state, ActionState::Canceled);
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["enter-got-term", "svc-exit"]);
}

#[tokio::test]
async fn environment_on_enter_failure_is_a_start_failure_without_on_exit() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let good = env(
        "good",
        Some(sh(&format!("echo good-enter >> {t}"))),
        Some(sh(&format!("echo good-exit >> {t}"))),
    );
    let bad = env(
        "bad",
        Some(sh(&format!("echo bad-enter >> {t}; exit 7"))),
        Some(sh(&format!("echo bad-exit >> {t}"))),
    );
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .on_enter(sh(&format!("echo svc-enter >> {t}")))
        .on_exit(sh(&format!("echo svc-exit >> {t}")))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![good, bad],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let err = ss.enter().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Environment 'bad' onEnter failed: exit code: 7"
    );
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    ss.end().await.unwrap();
    // No action of the Service ran, so onExit does not; both Environments
    // are exited (a failed onEnter still counts as entered).
    assert_eq!(
        read_trace(&trace),
        vec!["good-enter", "bad-enter", "bad-exit", "good-exit"]
    );
}

/// `ENV_PARAMS`: an Environment given values keeps the Job Parameters of its
/// own `resolved_symtab` (`Param.*` and `RawParam.*`, with the Session
/// mapping a PATH's `Param.*`) in its onEnter and onExit, beside its own
/// `Env.Param.*`: the values are written onto that symbol table.
#[tokio::test]
async fn environment_values_keep_the_job_parameters_of_the_resolved_symtab() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let line = |tag: &str| {
        sh(&format!(
            "echo '{tag} J={{{{Param.J}}}} RJ={{{{RawParam.J}}}} S={{{{Param.Scene}}}} RS={{{{RawParam.Scene}}}} M={{{{Env.Param.Mode}}}}' >> {t}"
        ))
    };
    let mut uses = env("Uses", Some(line("enter")), Some(line("exit")));
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_check(300))
    .build();
    let mut config = session_config(&root, "svc-test:env-values-no-symtab");
    config.path_mapping_rules = Some(vec![PathMappingRule {
        source_path_format: PathFormat::Posix,
        source_path: "/mnt/artist".into(),
        destination_path: "/mnt/worker".into(),
    }]);
    config.job_parameter_values.insert(
        "Scene".into(),
        JobParameterValue {
            param_type: JobParameterType::Path,
            value: ExprValue::String("/mnt/artist/shot.blend".into()),
        },
    );
    config.job_parameter_values.insert(
        "J".into(),
        JobParameterValue {
            param_type: JobParameterType::String,
            value: ExprValue::String("jv".into()),
        },
    );
    uses.resolved_symtab =
        crate::symbol_tables::job_parameter_symbol_table(&config.job_parameter_values);
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![uses],
        environment_profiles: vec![],
        environment_parameters: vec![Some(openjd_model::job::EnvironmentParameterValues {
            document: openjd_model::job::Document::JobTemplate,
            environment: "Uses".to_string(),
            values: SerializedSymbolTable::from_value(serde_json::json!([
                {"name": "Mode", "type": "string", "value": "m"}
            ])),
        })],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    let expected = "J=jv RJ=jv S=/mnt/worker/shot.blend RS=/mnt/artist/shot.blend M=m";
    assert_eq!(
        read_trace(&trace),
        vec![format!("enter {expected}"), format!("exit {expected}")]
    );
}

/// `ENV_PARAMS`: an Environment's values travel to the Session in the
/// symbol table it is entered with
/// (`EnvironmentParameterValues::environment_symbol_table`). Values that do
/// not read as a symbol table fail the start before that Environment is
/// entered, naming it: it runs no action and is not exited, while the
/// Environment entered before it is.
#[tokio::test]
async fn unreadable_environment_parameter_values_fail_the_start_before_entering() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let good = env(
        "good",
        Some(sh(&format!("echo good-enter >> {t}"))),
        Some(sh(&format!("echo good-exit >> {t}"))),
    );
    let bad = env(
        "Bad",
        Some(sh(&format!("echo bad-enter >> {t}"))),
        Some(sh(&format!("echo bad-exit >> {t}"))),
    );
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .on_enter(sh(&format!("echo svc-enter >> {t}")))
        .build();
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:unreadable-env-values"),
        service,
        environments: vec![good, bad],
        environment_profiles: vec![],
        environment_parameters: vec![
            None,
            Some(openjd_model::job::EnvironmentParameterValues {
                document: openjd_model::job::Document::JobTemplate,
                environment: "Bad".to_string(),
                values: SerializedSymbolTable::from_value(serde_json::json!("not an array")),
            }),
        ],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    let err = ss.enter().await.unwrap_err();
    assert!(
        matches!(&err, openjd_sessions::error::SessionError::InvalidEnvironmentParameters { environment, .. } if environment == "Bad"),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        "Environment 'Bad': invalid Environment parameter values: SerializedSymbolTable: expected JSON array"
    );
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["good-enter", "good-exit"]);
}

#[tokio::test]
async fn on_exit_failure_is_reported_after_full_teardown() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let environment = env("outer", None, Some(sh(&format!("echo env-exit >> {t}"))));
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: ok; exit 0"),
    )
    .health(stdout_check(300))
    .on_exit(sh("echo openjd_fail: cleanup incomplete; exit 5"))
    .build();
    let mut config = session_config(&root, "svc-test:onexit");
    config.retain_working_dir = false;
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![environment],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    ss.start().await.unwrap();
    ss.wait_exit().await.unwrap();
    let wd = ss.session().working_directory().to_path_buf();
    let err = ss.end().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Service 'svc' onExit failed: exit code: 5; openjd_fail: cleanup incomplete"
    );
    assert_eq!(ss.state(), ServiceSessionState::Ended);
    assert_eq!(read_trace(&trace), vec!["env-exit"]);
    assert!(
        !wd.exists(),
        "working directory is deleted even after an onExit failure"
    );
}

// ────────────────────────────────────────────────────────────────────
// Environments
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_given_environment_is_entered_in_order() {
    // The caller selects the Job Environments the Service's Sessions enter
    // (Template Schemas §4 item 8); the Session enters
    // each one it is given, in order.
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let first = env("first", Some(sh(&format!("echo first >> {t}"))), None);
    let second = env("second", Some(sh(&format!("echo second >> {t}"))), None);
    let third = env("third", Some(sh(&format!("echo third >> {t}"))), None);
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: ok; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![first, second, third],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.enter().await.unwrap();
    assert_eq!(ss.session().environments_entered().len(), 3);
    assert_eq!(read_trace(&trace), vec!["first", "second", "third"]);
    ss.end().await.unwrap();
}

// ────────────────────────────────────────────────────────────────────
// Symbol scopes
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn service_symbols_resolve_in_on_run_args() {
    let root = TempDir::new().unwrap();
    let port = free_port();
    let db_port = free_port();
    let mut base = SymbolTable::new();
    base.set("Job.Name", ExprValue::String("render".into()))
        .unwrap();
    base.set("Step.Name", ExprValue::String("comp".into()))
        .unwrap();
    base.set("Param.Foo", ExprValue::String("bar".into()))
        .unwrap();
    base.set("Scale", ExprValue::Int(3)).unwrap(); // a <Service>.let value
    let on_run = Action {
        command: fs("sh"),
        args: Some(vec![
            fs("-c"),
            fs(r#"printf '%s\n' "$@"; echo openjd_service_ready: ok; sleep 30"#),
            fs("argv0"),
            fs("{{Service.svc.main.port}}"),
            fs("{{Service.svc.main.bindAddress}}"),
            fs("{{Service.svc.main.connectAddress}}"),
            fs("{{Service.db.p.port}}"),
            fs("{{Service.db.p.connectAddress}}"),
            fs("{{Session.WorkingDirectory}}"),
            fs("{{Param.Foo}}"),
            fs("{{Job.Name}}/{{Step.Name}}"),
            fs("{{Scaled}}"),
            fs("{{ join_host_port(Service.db.p.connectAddress, Service.db.p.port) }}"),
        ]),
        timeout: None,
        cancelation: None,
    };
    let service = ServiceBuilder::new("svc", &["main"], on_run)
        .health(stdout_check(300))
        .lets(&["Scaled = Scale * Service.svc.main.port"])
        .resolved_symtab(&base)
        .build();
    let db = ServiceEndpoints::new(
        "db",
        vec![(
            "p".to_string(),
            ServiceEndpoint {
                port: db_port,
                protocol: ServicePortProtocol::Tcp,
                bind_address: "0.0.0.0".into(),
                connect_address: "db.internal".into(),
            },
        )],
    );
    let mut config = session_config(&root, "svc-test:symbols");
    config.profile = Some(
        openjd_model::ModelProfile::new(openjd_model::SpecificationRevision::V2023_09)
            .with_extensions(
                [
                    openjd_model::ModelExtension::Expr,
                    openjd_model::ModelExtension::Service,
                ]
                .into_iter()
                .collect(),
            ),
    );
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", port)]),
        in_scope_endpoints: vec![db],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    let wd = ss.session().working_directory().display().to_string();
    assert_eq!(
        lines(&exit.stdout),
        vec![
            port.to_string().as_str(),
            "127.0.0.1",
            "127.0.0.1",
            db_port.to_string().as_str(),
            "db.internal",
            wd.as_str(),
            "bar",
            "render/comp",
            (3 * i64::from(port)).to_string().as_str(),
            format!("db.internal:{db_port}").as_str(),
            "openjd_service_ready: ok",
        ]
    );
    ss.end().await.unwrap();
}

#[tokio::test]
async fn earlier_service_bind_address_is_not_in_scope() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo {{Service.db.p.bindAddress}}; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let db = ServiceEndpoints::new(
        "db",
        vec![(
            "p".to_string(),
            ServiceEndpoint {
                port: 9,
                protocol: ServicePortProtocol::Tcp,
                bind_address: "0.0.0.0".into(),
                connect_address: "db".into(),
            },
        )],
    );
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![db],
    );
    // Resolution fails when the action is launched; that surfaces as a
    // failed onRun exit (an instance failure), not as a launch error.
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::ExitedBeforeReady);
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Failed);
    assert_eq!(exit.exit_code, None);
    let msg = exit.fail_message.unwrap();
    assert!(
        msg.starts_with("Failed to resolve argument:") && msg.contains("Service.db.p.bindAddress"),
        "{msg}"
    );
    ss.end().await.unwrap();
}

#[tokio::test]
async fn service_file_resolves_for_embedded_file() {
    let root = TempDir::new().unwrap();
    let port = free_port();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        Action {
            command: fs("{{Service.File.serve}}"),
            args: Some(vec![fs("{{Service.File.config}}")]),
            timeout: None,
            cancelation: None,
        },
    )
    .health(stdout_check(300))
    .embedded_file(
        "serve",
        "#!/bin/sh\necho \"config=$(cat \"$1\")\"\necho openjd_service_ready: ok\nsleep 30\n",
        true,
    )
    .embedded_file("config", "port={{Service.svc.main.port}}", false)
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(
        lines(&exit.stdout),
        vec![
            format!("config=port={port}").as_str(),
            "openjd_service_ready: ok"
        ]
    );
    // Files live in the Session's embedded-files directory.
    let files_dir = ss.session().files_directory();
    assert_eq!(std::fs::read_dir(files_dir).unwrap().count(), 2);
    ss.end().await.unwrap();
}

#[tokio::test]
async fn path_mapping_rules_are_materialized_and_applied() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo {{Session.HasPathMappingRules}}; echo {{Session.PathMappingRulesFile}}; echo {{Param.Scene}}; echo openjd_service_ready: ok; exit 0"),
    )
    .health(stdout_check(300))
    .build();
    let mut config = session_config(&root, "svc-test:pathmap");
    config.path_mapping_rules = Some(vec![PathMappingRule {
        source_path_format: PathFormat::Posix,
        source_path: "/mnt/artist".into(),
        destination_path: "/mnt/worker".into(),
    }]);
    config.job_parameter_values.insert(
        "Scene".into(),
        JobParameterValue {
            param_type: JobParameterType::Path,
            value: ExprValue::String("/mnt/artist/shot.blend".into()),
        },
    );
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    ss.start().await.unwrap();
    let exit = ss.wait_exit().await.unwrap();
    let out = lines(&exit.stdout);
    assert_eq!(out[0], "true");
    let rules_file = PathBuf::from(out[1]);
    assert!(rules_file.starts_with(ss.session().working_directory()));
    let rules: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&rules_file).unwrap()).unwrap();
    assert_eq!(rules["version"], "pathmapping-1.0");
    assert_eq!(rules["path_mapping_rules"][0]["source_path"], "/mnt/artist");
    assert_eq!(
        rules["path_mapping_rules"][0]["destination_path"],
        "/mnt/worker"
    );
    assert_eq!(out[2], "/mnt/worker/shot.blend");
    ss.end().await.unwrap();
}

// ────────────────────────────────────────────────────────────────────
// Construction checks
// ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn with_config_rejects_incomplete_endpoint_assignment() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main", "metrics"], sh("sleep 1")).build();
    let err = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:ports"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .err()
    .unwrap();
    assert_eq!(
        err.to_string(),
        "Service 'svc' port 'metrics' has no endpoint assignment"
    );
}

#[tokio::test]
async fn with_config_rejects_mismatched_service_name_and_command_without_check() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 1")).build();
    let err = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:name"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("other", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .err()
    .unwrap();
    assert_eq!(
        err.to_string(),
        "Service 'svc' was given the endpoint assignment of Service 'other'"
    );

    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 1"))
        .health(command_check(5, 300))
        .build();
    let err = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:command"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .err()
    .unwrap();
    assert_eq!(
        err.to_string(),
        "Service 'svc': health check type is COMMAND but onHealthCheck is not defined"
    );
}

#[tokio::test]
async fn with_config_checks_each_endpoint_protocol_against_the_declared_port() {
    let root = TempDir::new().unwrap();
    // The scheduler allocated `ingest` as TCP, but the port is UDP.
    let service = ServiceBuilder::new("svc", &["ingest", "api"], sh("sleep 1"))
        .udp_port("ingest")
        .health(tcp_check(&["api"], 300))
        .build();
    let err = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:protocol"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("ingest", 5), ("api", 6)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .err()
    .unwrap();
    assert_eq!(
        err.to_string(),
        "Service 'svc' port 'ingest' is declared UDP but its endpoint assignment is TCP"
    );

    // A TCP_CONNECT check that names the UDP port (model validation
    // forbids this; the runtime refuses rather than probing it).
    let service = ServiceBuilder::new("svc", &["ingest", "api"], sh("sleep 1"))
        .udp_port("ingest")
        .health(tcp_check(&["api", "ingest"], 300))
        .build();
    let err = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:probe-udp"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints_with_protocols(
            "svc",
            &[
                ("ingest", 5, ServicePortProtocol::Udp),
                ("api", 6, ServicePortProtocol::Tcp),
            ],
        ),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .err()
    .unwrap();
    assert_eq!(
        err.to_string(),
        "Service 'svc': TCP_CONNECT health check names port 'ingest', whose protocol is UDP; \
         only TCP ports can be probed"
    );

    // Matching protocols construct fine.
    let service = ServiceBuilder::new("svc", &["ingest", "api"], sh("sleep 1"))
        .udp_port("ingest")
        .health(tcp_check(&["api"], 300))
        .build();
    ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:protocol-ok"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints_with_protocols(
            "svc",
            &[
                ("ingest", 5, ServicePortProtocol::Udp),
                ("api", 6, ServicePortProtocol::Tcp),
            ],
        ),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
}

/// A mixed TCP+UDP Service whose `TCP_CONNECT` check (the model's default
/// set: every TCP port) probes the TCP port only: the UDP port is never
/// connected to, and the Service is READY once the TCP listener is up.
#[tokio::test]
async fn tcp_connect_readiness_probes_only_the_listed_tcp_port_of_a_mixed_service() {
    let root = TempDir::new().unwrap();
    let tcp_port = free_port();
    let udp_port = {
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        s.local_addr().unwrap().port()
    };
    // Bind the UDP port and the TCP port; report both.
    let on_run = Action {
        command: fs("python3"),
        args: Some(vec![
            fs("-c"),
            fs(r#"
import socket, sys
u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
u.bind((sys.argv[1], int(sys.argv[2])))
t = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
t.bind((sys.argv[3], int(sys.argv[4])))
t.listen(5)
print("bound", sys.argv[2], sys.argv[4], flush=True)
while True:
    c, _ = t.accept()
    c.close()
"#),
            fs("{{Service.svc.ingest.bindAddress}}"),
            fs("{{Service.svc.ingest.port}}"),
            fs("{{Service.svc.api.bindAddress}}"),
            fs("{{Service.svc.api.port}}"),
        ]),
        timeout: None,
        cancelation: None,
    };
    let service = ServiceBuilder::new("svc", &["ingest", "api"], on_run)
        .udp_port("ingest")
        .health(tcp_check(&["api"], 30))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints_with_protocols(
            "svc",
            &[
                ("ingest", udp_port, ServicePortProtocol::Udp),
                ("api", tcp_port, ServicePortProtocol::Tcp),
            ],
        ),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(
        lines(&exit.stdout),
        vec![format!("bound {udp_port} {tcp_port}")]
    );
    ss.end().await.unwrap();
}

// ────────────────────────────────────────────────────────────────────
// COMMAND probes (onHealthCheck) and their concurrency rules
// ────────────────────────────────────────────────────────────────────

/// A check script that counts its invocations in `counter` and exits 0 on
/// the `ready_on`th. Each invocation prints `attempt N`.
fn counting_check(counter: &str, ready_on: u32) -> String {
    format!(
        "n=$(cat {counter} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {counter}; \
         echo \"attempt $n\"; [ $n -ge {ready_on} ]"
    )
}

fn read_counter(path: &PathBuf) -> u32 {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0)
}

#[tokio::test]
async fn command_readiness_succeeds_on_third_attempt_and_check_stops_after_ready() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("echo service line; sleep 60"))
        .health(command_check(1, 300))
        .on_health_check(sh(&counting_check(&c, 3)))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    let ready = ss.start().await.unwrap();
    assert_eq!(
        ready,
        ServiceHealth::Ready {
            message: None,
            failed_probes: 0
        }
    );
    // Two 1 s intervals separate the three invocations.
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(read_counter(&counter), 3);
    assert_eq!(ss.state(), ServiceSessionState::Running);

    // Rule 4: once READY the action runs every healthIntervalSeconds (30 s
    // here), not every readinessIntervalSeconds.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(read_counter(&counter), 3);

    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Canceled);
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(&"Health check: COMMAND (readinessTimeoutSeconds 300, readinessIntervalSeconds 1, healthIntervalSeconds 30, failureThreshold 3)"));
        // Rule 3: the check's output is tagged, onRun's is not.
        assert!(bodies.contains(&"[onHealthCheck] attempt 1"), "{bodies:?}");
        assert!(bodies.contains(&"[onHealthCheck] attempt 2"));
        assert!(bodies.contains(&"[onHealthCheck] attempt 3"));
        assert!(bodies.contains(&"service line"));
        assert!(!bodies.iter().any(|b| b.contains("] service line")));
        // Process-control lines of the check are tagged too.
        assert!(bodies.contains(&"[onHealthCheck] Service 'svc' health check invocation 1"));
        assert!(bodies.contains(
            &"[onHealthCheck] Health check invocation 1: failed (onHealthCheck exit code: 1)"
        ));
        assert!(
            bodies.contains(&"[onHealthCheck] Health check invocation 3: succeeded (exit code: 0)")
        );
        assert!(bodies.contains(&"Service 'svc' is READY"));
        assert_eq!(
            bodies
                .iter()
                .filter(|b| b.starts_with("[onHealthCheck] Service 'svc' health check invocation"))
                .count(),
            3
        );
    });
}

/// `SessionConfig::log_tag`: every record of the Service Session — the
/// scope Environment's output, `onEnter`'s, `onRun`'s, the check's — is
/// prefixed with the session tag, the concurrent check's lines with its
/// action tag after it, and each section banner becomes one tagged line.
#[tokio::test]
async fn session_log_tag_prefixes_every_record_and_collapses_banners() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("echo service line; sleep 60"))
        .health(command_check(1, 300))
        .on_health_check(sh(&counting_check(&c, 1)))
        .on_enter(sh("echo enter line"))
        .build();
    let environment = env("Scope", Some(sh("echo env line")), None);
    let mut config = session_config(&root, "svc-test:tag");
    config.log_tag = Some("Service svc".into());
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![environment],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert_eq!(
        ss.start().await.unwrap(),
        ServiceHealth::Ready {
            message: None,
            failed_probes: 0
        }
    );
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        for expected in [
            "[Service svc] --------- Starting Service: svc",
            "[Service svc] --------- Entering Environment: Scope",
            "[Service svc] env line",
            "[Service svc] --------- Service onEnter: svc",
            "[Service svc] enter line",
            "[Service svc] --------- Service onRun: svc (launch 1)",
            "[Service svc] service line",
            "[Service svc] [onHealthCheck] attempt 1",
            "[Service svc] [onHealthCheck] Service 'svc' health check invocation 1",
            "[Service svc] --------- Ending Service: svc",
            "[Service svc] --------- Exiting Environment: Scope",
        ] {
            assert!(
                bodies.contains(&expected),
                "missing {expected:?} in {bodies:?}"
            );
        }
        // No four-line banner separators from this Session.
        assert!(
            !bodies.contains(&"=============================================="),
            "{bodies:?}"
        );
        // Every COMMAND_OUTPUT line carries the tag.
        for log in logs {
            if log.body.ends_with(" line") || log.body.ends_with("attempt 1") {
                assert!(log.body.starts_with("[Service svc] "), "{}", log.body);
            }
        }
        // So does every record the Service runtime logs itself (I44): the
        // health-check description, READY, the cancel and the exit.
        for expected in [
            "[Service svc] Service 'svc' is READY",
            "[Service svc] Canceling Service 'svc' onRun",
        ] {
            assert!(
                bodies.contains(&expected),
                "missing {expected:?} in {bodies:?}"
            );
        }
        // Only the underlying Session's initialization records, logged
        // before the Service Session exists, as for a Task Session, are
        // untagged.
        for body in bodies {
            assert!(
                body.starts_with("[Service svc] ")
                    || [
                        "openjd-sessions Library Version: ",
                        "Platform: ",
                        "Architecture: ",
                        "Initializing Open Job Description Session: ",
                        "Session Working Directory: ",
                        "Session's Embedded Files Directory: ",
                    ]
                    .iter()
                    .any(|p| body.starts_with(p)),
                "untagged: {body}"
            );
        }
    });
}

/// I44: with a session tag, the Service runtime's own verdict records are
/// tagged as its actions' are: an ignored message from `onEnter` and from
/// `onRun`, READY, UNHEALTHY (a STDOUT heartbeat missed), the cancel it
/// makes, and `onRun`'s exit.
#[tokio::test]
async fn session_log_tag_prefixes_the_runtimes_verdicts() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo 'openjd_env: A=1'; echo 'openjd_service_ready: up'; sleep 60"),
    )
    .health(stdout_heartbeat_check(1, 1))
    .on_enter(sh("echo 'openjd_service_ready: early'"))
    .build();
    let mut config = session_config(&root, "svc-test:verdict-tag");
    config.log_tag = Some("Service svc".into());
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    let exit = ss.wait_exit().await.unwrap();
    assert!(exit.unhealthy.is_some(), "{exit:?}");
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        for expected in [
            "[Service svc] Ignoring openjd_service_ready from Service 'svc' onEnter",
            "[Service svc] Ignoring openjd_env from Service 'svc' onRun",
            "[Service svc] Service 'svc' is READY",
            "[Service svc] Service 'svc' is UNHEALTHY",
            "[Service svc] Canceling Service 'svc' onRun: the instance is UNHEALTHY",
            "[Service svc] Service 'svc' onRun exited",
        ] {
            assert!(
                bodies.iter().any(|b| b.starts_with(expected)),
                "missing {expected:?} in {bodies:?}"
            );
        }
        for body in bodies {
            if body.contains("Service 'svc'") {
                assert!(body.starts_with("[Service svc] "), "untagged: {body}");
            }
        }
    });
}

/// A Service Session of `service` whose `SessionConfig::log_tag` is
/// `Service svc`, with no Environments.
fn tagged_service_session(root: &TempDir, id: &str, service: Service) -> ServiceSession {
    let mut config = session_config(root, id);
    config.log_tag = Some("Service svc".into());
    ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap()
}

/// I44, the runtime's other records, one Service Session per case: a
/// start failure, a readiness timeout, an exit before READY, an
/// `openjd_fail` cancel, an ignored `openjd_service_ready` under a COMMAND
/// check, ignored environment-variable messages from `onRun` and `onExit`,
/// a COMMAND check's UNHEALTHY verdict and cancel, and actions that cannot
/// be started, the Service's own and an entered Environment's. Each
/// expected record carries the session tag, and so does every record that
/// names the Service.
#[tokio::test]
async fn session_log_tag_prefixes_the_runtimes_other_records() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();

    // Start failure: onEnter fails.
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(stdout_check(300))
        .on_enter(sh("exit 4"))
        .build();
    let mut ss = tagged_service_session(&root, "svc-test:start-failure", service);
    assert!(ss.start().await.is_err());
    ss.end().await.unwrap();

    // Readiness timeout.
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(stdout_check(1))
        .build();
    let mut ss = tagged_service_session(&root, "svc-test:timeout", service);
    assert!(!ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();

    // Exit before READY, with ignored env messages from onRun first.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo 'openjd_unset_env: A'; echo 'openjd_redacted_env: B=x'; exit 3"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = tagged_service_session(&root, "svc-test:exited", service);
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::ExitedBeforeReady);
    let _ = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();

    // openjd_fail after READY.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo 'openjd_service_ready: up'; sleep 0.5; echo 'openjd_fail: boom'; sleep 60"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = tagged_service_session(&root, "svc-test:fail", service);
    assert!(ss.start().await.unwrap().is_ready());
    let _ = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();

    // openjd_service_ready under a COMMAND check is ignored. onRun exits
    // on its own, so its output is read to the end before the exit is
    // decided and the ignored line is logged whenever READY comes.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo 'openjd_service_ready: up'; sleep 1"),
    )
    .health(command_check(1, 300))
    .on_health_check(sh("true"))
    .build();
    let mut ss = tagged_service_session(&root, "svc-test:command", service);
    let _ = ss.start().await.unwrap();
    let _ = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();

    // An action that cannot be started: onEnter's command does not
    // resolve, and onRun's program does not exist.
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(stdout_check(300))
        .on_enter(Action {
            command: fs("{{ Nope.X }}"),
            args: None,
            timeout: None,
            cancelation: None,
        })
        .build();
    let mut ss = tagged_service_session(&root, "svc-test:enter-unresolved", service);
    assert!(ss.start().await.is_err());
    ss.end().await.unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        Action {
            command: fs("/nonexistent_openjd_test_command"),
            args: None,
            timeout: None,
            cancelation: None,
        },
    )
    .health(stdout_check(300))
    .build();
    let mut ss = tagged_service_session(&root, "svc-test:run-missing", service);
    let _ = ss.start().await;
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    // An entered Environment's action that cannot be started.
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(stdout_check(300))
        .build();
    let mut config = session_config(&root, "svc-test:env-missing");
    config.log_tag = Some("Service svc".into());
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![env(
            "E",
            Some(Action {
                command: fs("/nonexistent_openjd_test_command"),
                args: None,
                timeout: None,
                cancelation: None,
            }),
            None,
        )],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.is_err());
    let _ = ss.end().await;
    // An entered Environment's action whose command does not resolve.
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(stdout_check(300))
        .build();
    let mut config = session_config(&root, "svc-test:env-unresolved");
    config.log_tag = Some("Service svc".into());
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![env(
            "E",
            Some(Action {
                command: fs("{{ Nope.X }}"),
                args: None,
                timeout: None,
                cancelation: None,
            }),
            None,
        )],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.is_err());
    let _ = ss.end().await;

    // Environment-variable messages from onExit, and a malformed one from
    // onRun, are ignored.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo 'openjd_unset_env: foo=bar'; echo 'openjd_service_ready: up'; sleep 60"),
    )
    .health(stdout_check(300))
    .on_exit(sh(
        "echo 'openjd_env: A=1'; echo 'openjd_unset_env: A'; \
                 echo 'openjd_redacted_env: B=x'; echo 'openjd_unset_env: foo=bar'",
    ))
    .build();
    let mut ss = tagged_service_session(&root, "svc-test:on-exit", service);
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await.unwrap();
    let _ = ss.end().await;

    // A COMMAND check that fails after READY: UNHEALTHY, and the cancel.
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_health_check(1, 1))
        .on_health_check(sh(&format!(
            "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; [ $n -le 1 ]"
        )))
        .build();
    let mut ss = tagged_service_session(&root, "svc-test:command-unhealthy", service);
    assert!(ss.start().await.unwrap().is_ready());
    let exit = ss.wait_exit().await.unwrap();
    assert!(exit.unhealthy.is_some(), "{exit:?}");
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        for expected in [
            "[Service svc] Ignoring malformed openjd env from Service 'svc' onRun",
            "[Service svc] Ignoring openjd_env from Service 'svc' onExit",
            "[Service svc] Ignoring openjd_unset_env from Service 'svc' onExit",
            "[Service svc] Ignoring openjd_redacted_env from Service 'svc' onExit",
            "[Service svc] Ignoring malformed openjd env from Service 'svc' onExit",
            "[Service svc] Canceling Service 'svc' onRun: the instance is UNHEALTHY",
            "[Service svc] Action failed to run: Failed to start subprocess \
             '/nonexistent_openjd_test_command'",
            "[Service svc] Action failed to run: Failed to resolve command: ",
            "[Service svc] Service 'svc' onEnter failed to run: ",
            "[Service svc] Service 'svc' onRun failed to run: ",
            "[Service svc] Service 'svc' failed to start",
            "[Service svc] Service 'svc' did not become READY within 1s",
            "[Service svc] Ignoring openjd_unset_env from Service 'svc' onRun",
            "[Service svc] Ignoring openjd_redacted_env from Service 'svc' onRun",
            "[Service svc] Service 'svc' onRun exited before becoming READY",
            "[Service svc] Canceling Service 'svc' onRun: it reported openjd_fail: boom",
            "[Service svc] Ignoring openjd_service_ready from Service 'svc' onRun: its health \
             check type is COMMAND",
        ] {
            assert!(
                bodies.iter().any(|b| b.starts_with(expected)),
                "missing {expected:?} in {bodies:?}"
            );
        }
        for body in bodies {
            if body.contains("Service 'svc'") {
                assert!(body.starts_with("[Service svc] "), "untagged: {body}");
            }
        }
    });
}

#[tokio::test]
async fn command_readiness_waits_interval_between_invocations() {
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let times = root.path().join("times.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_check(2, 300))
        .on_health_check(sh(&format!(
            "date +%s%N >> {}; {}",
            times.display(),
            counting_check(&c, 2)
        )))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let stamps: Vec<u128> = read_trace(&times)
        .iter()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(stamps.len(), 2);
    // The second invocation starts intervalSeconds (2 s) after the first ends.
    let gap = Duration::from_nanos((stamps[1] - stamps[0]) as u64);
    assert!(gap >= Duration::from_secs(2), "gap {gap:?}");
    assert!(gap < Duration::from_secs(5), "gap {gap:?}");
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
}

/// The readiness deadline cancels a `COMMAND` invocation in flight, with
/// the check's own cancelation method, and starts no further one
/// ("Health": `TimedOut; stop the check`): the check traps the TERM of its
/// NOTIFY_THEN_TERMINATE cancelation and records it — at the deadline,
/// before the caller cancels `onRun`.
#[tokio::test]
async fn readiness_deadline_cancels_an_in_flight_command_check() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_check(1, 1))
        .on_health_check(sh_ntt(
            &format!(
                "echo check-start >> {t}; trap 'echo check-term >> {t}; exit 1' TERM; \
                 while :; do sleep 0.1; done"
            ),
            10,
        ))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::TimedOut);
    // Give the canceled check a moment to run its trap, then look before
    // onRun is canceled.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before_cancel = read_trace(&trace);
    assert_eq!(
        before_cancel,
        vec!["check-start", "check-term"],
        "{before_cancel:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    // No further invocation started.
    assert_eq!(read_trace(&trace), vec!["check-start", "check-term"]);
}

#[tokio::test]
async fn command_readiness_invocation_timeout_counts_as_not_ready() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    // The first invocation hangs past its 1 s timeout; the second exits 0.
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_check(1, 300))
        .on_health_check(sh_timeout(
            &format!(
                "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; \
                 if [ $n -eq 1 ]; then sleep 30; fi; exit 0"
            ),
            1,
        ))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    assert!(ss.start().await.unwrap().is_ready());
    // 1 s timeout + 1 s interval, well under the 30 s the first check slept.
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(read_counter(&counter), 2);
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(
            bodies.contains(
                &"[onHealthCheck] Health check invocation 1: failed (onHealthCheck exceeded its timeout)"
            ),
            "{bodies:?}"
        );
        assert!(
            bodies.contains(&"[onHealthCheck] Health check invocation 2: succeeded (exit code: 0)")
        );
    });
}

/// Template Schemas §5 and §9.4 `COMMAND`: an invocation's timeout
/// continues to apply during the drain after its process exits. The first
/// invocation exits 0 0.3 s in while three descendants flood its output (the
/// pause lets them fill the pipe, so the drain does not go idle), so the
/// drain is still reading when its 2 s timeout comes due: a failed probe, and
/// the second invocation, which exits 0 with nothing holding its output,
/// makes the Service READY. Were the timeout not applied during the drain,
/// the first invocation's exit 0 would be a successful probe once the drain
/// ended, and the second would never run.
#[tokio::test]
async fn a_command_invocation_whose_drain_runs_past_its_timeout_fails_the_probe() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_check(1, 300))
        .on_health_check(sh_timeout(
            &format!(
                "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; \
                 if [ $n -eq 1 ]; then yes & yes & yes & sleep 0.3; fi; exit 0"
            ),
            2,
        ))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    assert_eq!(read_counter(&counter), 2);
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs
            .iter()
            .map(|l| l.body.as_str())
            .filter(|b| b.contains("Health check invocation"))
            .collect();
        assert!(
            bodies.contains(
                &"[onHealthCheck] Health check invocation 1: failed (onHealthCheck exceeded its timeout)"
            ),
            "{bodies:?}"
        );
        assert!(
            bodies.contains(&"[onHealthCheck] Health check invocation 2: succeeded (exit code: 0)"),
            "{bodies:?}"
        );
    });
}

#[tokio::test]
async fn command_readiness_timeout_is_not_a_service_failure_and_stops_the_check() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_check(1, 2))
        .on_health_check(sh(&counting_check(&c, 1000)))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::TimedOut);
    // onRun is still running: the restart decision is the caller's.
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert!(ss.run_exit().is_none());
    let n = read_counter(&counter);
    assert!((1..=3).contains(&n), "{n}");
    // The check does not run again after the decision.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(read_counter(&counter), n);
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert!(exit.canceled);
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(
            bodies.contains(&"Service 'svc' did not become READY within 2s (COMMAND health check)")
        );
    });
}

#[tokio::test]
async fn on_run_exit_during_check_invocation_cancels_it_with_its_method() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    // The check hangs; its TERM trap records the cancel. onRun exits after
    // 1 s, while the first invocation is in flight.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!("sleep 1; echo run-exit >> {t}; exit 0")),
    )
    .health(command_check(1, 300))
    .on_health_check(sh_ntt(
        &format!("trap 'echo check-term >> {t}; exit 143' TERM; echo check-start >> {t}; while true; do sleep 0.1; done"),
        5,
    ))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::ExitedBeforeReady);
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Success);
    assert!(!exit.canceled);
    // The in-flight check was SIGTERMed (NOTIFY_THEN_TERMINATE), not left
    // to its 30 s default timeout.
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        read_trace(&trace),
        vec!["check-start", "run-exit", "check-term"]
    );
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(
            bodies.contains(
                &"[onHealthCheck] Canceling health check invocation 1: its result will be discarded"
            ),
            "{bodies:?}"
        );
        assert!(bodies.contains(&"Service 'svc' onRun exited before becoming READY"));
        // The discarded invocation reports no probe outcome.
        assert!(!bodies
            .iter()
            .any(|b| b.starts_with("[onHealthCheck] Health check invocation 1:")));
    });
}

#[tokio::test]
async fn messages_on_check_stdout_are_logged_and_ignored() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    // Invocation 1 emits every message kind and exits 1: none is honored,
    // including openjd_service_ready. Invocation 2 emits openjd_fail and
    // exits 0: the exit status wins — READY.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_status: from onRun; sleep 60"),
    )
    .health(command_check(1, 300))
    .on_health_check(sh(&format!(
        "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; \
         if [ $n -eq 1 ]; then \
           echo openjd_service_ready: not really; \
           echo openjd_status: from check; \
           echo openjd_progress: 50; \
           echo openjd_env: FROM_CHECK=1; \
           echo openjd_unset_env: HOME; \
           echo openjd_redacted_env: SECRET=hunter2; \
           echo openjd_fail: not yet; \
           exit 1; \
         fi; \
         echo openjd_fail: ignored on exit 0; exit 0"
    )))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.enter().await.unwrap();
    ss.launch().await.unwrap();
    let ready = ss.wait_ready().await.unwrap();
    assert_eq!(
        ready,
        ServiceHealth::Ready {
            message: None,
            failed_probes: 0
        }
    );
    assert_eq!(read_counter(&counter), 2);
    // The Service's status comes from onRun only.
    let status = ss.action_status().unwrap();
    assert_eq!(status.state, ActionState::Running);
    assert_eq!(status.status_message.as_deref(), Some("from onRun"));
    assert_eq!(status.progress, None);
    assert_eq!(status.fail_message, None);
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.fail_message, None);
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        for what in [
            "openjd_service_ready",
            "openjd_status",
            "openjd_progress",
            "openjd_env",
            "openjd_unset_env",
            "openjd_redacted_env",
            "openjd_fail",
        ] {
            let expected = format!(
                "[onHealthCheck] Ignoring {what} from Service 'svc' onHealthCheck: \
                 messages on the health check's stdout are not honored"
            );
            assert!(
                bodies.contains(&expected.as_str()),
                "missing {expected:?}: {bodies:?}"
            );
        }
        // The redacted value never reaches the log.
        assert!(!bodies.iter().any(|b| b.contains("hunter2")));
        assert!(bodies.contains(&"[onHealthCheck] openjd_redacted_env: SECRET=********"));
    });
}

#[tokio::test]
async fn end_during_check_invocation_cancels_check_before_on_exit() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            &format!("trap 'echo run-term >> {t}; exit 0' TERM; while true; do sleep 0.1; done"),
            5,
        ),
    )
    .health(command_check(1, 300))
    .on_health_check(sh_ntt(
        &format!("trap 'echo check-term >> {t}; exit 143' TERM; echo check-start >> {t}; while true; do sleep 0.1; done"),
        5,
    ))
    .on_exit(sh(&format!("echo svc-exit >> {t}")))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.enter().await.unwrap();
    ss.launch().await.unwrap();
    // Let the first invocation start.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(ss.health(), Some(ServiceHealth::Pending));
    let started = std::time::Instant::now();
    ss.end().await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(ss.state(), ServiceSessionState::Ended);
    let got = read_trace(&trace);
    assert_eq!(got[0], "check-start");
    assert_eq!(got.last().unwrap(), "svc-exit");
    assert!(got.contains(&"run-term".to_string()));
    assert!(got.contains(&"check-term".to_string()));
    assert_eq!(got.len(), 4);
    assert_eq!(ss.health(), Some(ServiceHealth::ExitedBeforeReady));
}

#[tokio::test]
async fn service_file_usable_from_check_and_never_rewritten() {
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        Action {
            command: fs("{{Service.File.serve}}"),
            args: None,
            timeout: None,
            cancelation: None,
        },
    )
    .health(command_check(1, 300))
    .on_health_check(Action {
        command: fs("{{Service.File.probe}}"),
        args: Some(vec![fs("{{Service.File.config}}")]),
        timeout: None,
        cancelation: None,
    })
    .embedded_file("serve", "#!/bin/sh\nsleep 60\n", true)
    .embedded_file(
        "probe",
        &format!(
            "#!/bin/sh\necho \"config=$(cat \\\"$1\\\")\"\n{}\n",
            counting_check(&c, 2)
        ),
        true,
    )
    .embedded_file("config", "port={{Service.svc.main.port}}", false)
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 4242)]),
        vec![],
    );
    ss.enter().await.unwrap();
    // Rule 1: embedded files are written once, at enter(); no later action
    // (check invocations, relaunch) rewrites a file onRun was given.
    let files_dir = ss.session().files_directory().to_path_buf();
    let snapshot = || -> Vec<(PathBuf, std::time::SystemTime, Vec<u8>)> {
        let mut v: Vec<_> = std::fs::read_dir(&files_dir)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                let m = std::fs::metadata(&p).unwrap().modified().unwrap();
                let d = std::fs::read(&p).unwrap();
                (p, m, d)
            })
            .collect();
        v.sort();
        v
    };
    let before = snapshot();
    assert_eq!(before.len(), 3);
    ss.launch().await.unwrap();
    assert!(ss.wait_ready().await.unwrap().is_ready());
    assert_eq!(read_counter(&counter), 2);
    assert_eq!(snapshot(), before);
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    // Relaunch: a fresh readiness check against unchanged files.
    std::fs::remove_file(&counter).unwrap();
    ss.launch().await.unwrap();
    assert!(ss.wait_ready().await.unwrap().is_ready());
    assert_eq!(snapshot(), before);
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
}

// ────────────────────────────────────────────────────────────────────
// Health after READY (phase 2): failureThreshold, blips, UNHEALTHY
// ────────────────────────────────────────────────────────────────────

/// Collect the current health value and every later one a health watch
/// publishes, until it reports `Unhealthy` or the sender is dropped. (A
/// receiver from `health_watch()` has not necessarily observed the current
/// value, so `borrow_and_update` first.)
async fn collect_health(mut rx: tokio::sync::watch::Receiver<ServiceHealth>) -> Vec<ServiceHealth> {
    let mut seen = vec![rx.borrow_and_update().clone()];
    while !matches!(seen.last(), Some(ServiceHealth::Unhealthy(_))) {
        if rx.changed().await.is_err() {
            break;
        }
        seen.push(rx.borrow_and_update().clone());
    }
    seen
}

fn unhealthy(failed_probes: u64, failure_threshold: u64, last_failure: &str) -> ServiceHealth {
    ServiceHealth::Unhealthy(ServiceUnhealthy {
        failed_probes,
        failure_threshold,
        last_failure: last_failure.into(),
    })
}

/// COMMAND, phase 2: the check passes once (READY) then fails every time.
/// With healthIntervalSeconds 1 and failureThreshold 2, the second
/// consecutive failure makes the instance UNHEALTHY, the runtime cancels
/// onRun with its cancelation method (NOTIFY_THEN_TERMINATE here: SIGTERM,
/// which the trap records), and the exit carries the reason.
#[tokio::test]
async fn command_health_failures_reach_threshold_and_cancel_on_run() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            &format!("trap 'echo run-term >> {t}; exit 143' TERM; while true; do sleep 0.1; done"),
            5,
        ),
    )
    .health(command_health_check(1, 2))
    // Invocation 1 exits 0; every later one exits 1.
    .on_health_check(sh(&format!(
        "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; echo \"probe $n\"; [ $n -le 1 ]"
    )))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    assert!(ss.start().await.unwrap().is_ready());
    let health = tokio::spawn(collect_health(ss.health_watch().unwrap()));

    // The onRun exit arrives on its own: the runtime canceled it.
    let exit = ss.wait_exit().await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(exit.state, ActionState::Canceled);
    assert!(!exit.canceled, "UNHEALTHY is an instance failure: {exit:?}");
    assert_eq!(
        exit.unhealthy,
        Some(ServiceUnhealthy {
            failed_probes: 2,
            failure_threshold: 2,
            last_failure: "onHealthCheck exit code: 1".into(),
        })
    );
    // Two 1 s health intervals, plus probe time; well under the 30 s
    // default timeout of a check invocation.
    assert!(elapsed >= Duration::from_secs(2), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    assert_eq!(read_counter(&counter), 3);
    assert_eq!(read_trace(&trace), vec!["run-term"]);
    assert_eq!(ss.state(), ServiceSessionState::Exited);

    // The watch published READY, the first failure, then UNHEALTHY.
    assert_eq!(
        health.await.unwrap(),
        vec![
            ServiceHealth::Ready {
                message: None,
                failed_probes: 0
            },
            ServiceHealth::Ready {
                message: None,
                failed_probes: 1
            },
            unhealthy(2, 2, "onHealthCheck exit code: 1"),
        ]
    );
    assert_eq!(
        ss.health(),
        Some(unhealthy(2, 2, "onHealthCheck exit code: 1"))
    );
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(&"Health check: COMMAND (readinessTimeoutSeconds 300, readinessIntervalSeconds 1, healthIntervalSeconds 1, failureThreshold 2)"));
        assert!(bodies.contains(&"Service 'svc' is READY"));
        assert!(
            bodies.contains(
                &"Service 'svc' health probe failed (1 of 2): onHealthCheck exit code: 1"
            ),
            "{bodies:?}"
        );
        assert!(bodies.contains(
            &"Service 'svc' is UNHEALTHY: 2 consecutive health probes failed (failureThreshold: 2); last probe: onHealthCheck exit code: 1"
        ));
        assert!(bodies.contains(&"Canceling Service 'svc' onRun: the instance is UNHEALTHY"));
        // (The exit code is 143 when the trap ran before the process was
        // reaped, N/A otherwise.)
        assert!(
            bodies
                .iter()
                .any(|b| b.starts_with("Service 'svc' onRun exited: Canceled (")
                    && b.ends_with("), canceled by the runtime: UNHEALTHY")),
            "{bodies:?}"
        );
        // No probe runs after UNHEALTHY.
        assert_eq!(
            bodies
                .iter()
                .filter(|b| b.starts_with("[onHealthCheck] Service 'svc' health check invocation"))
                .count(),
            3
        );
    });
}

/// COMMAND, phase 2: two failures below a threshold of 3, then a success,
/// reset the count ("a single successful probe resets the count"); the
/// instance stays READY and onRun is never canceled by the runtime.
#[tokio::test]
async fn command_health_blips_below_threshold_keep_the_instance_ready() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_health_check(1, 3))
        // Invocation 1 (READY) ok; 2 and 3 fail (the blips); 4+ ok.
        .on_health_check(sh(&format!(
            "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; [ $n -eq 1 ] || [ $n -ge 4 ]"
        )))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let mut health = ss.health_watch().unwrap();
    assert!(health.borrow_and_update().is_ready());
    // Wait for the two blips and the recovery probe (invocation 4).
    let mut seen = Vec::new();
    while read_counter(&counter) < 5 {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            r = health.changed() => {
                r.unwrap();
                seen.push(health.borrow_and_update().clone());
            }
        }
    }
    while health.has_changed().unwrap() {
        seen.push(health.borrow_and_update().clone());
    }
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert!(ss.run_exit().is_none());
    assert_eq!(
        seen,
        vec![
            ServiceHealth::Ready {
                message: None,
                failed_probes: 1
            },
            ServiceHealth::Ready {
                message: None,
                failed_probes: 2
            },
            ServiceHealth::Ready {
                message: None,
                failed_probes: 0
            },
        ]
    );
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert!(exit.canceled);
    assert_eq!(exit.unhealthy, None);
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies
            .contains(&"Service 'svc' health probe failed (1 of 3): onHealthCheck exit code: 1"));
        assert!(bodies
            .contains(&"Service 'svc' health probe failed (2 of 3): onHealthCheck exit code: 1"));
        assert!(bodies.contains(&"Service 'svc' health probe ok; failure count reset from 2"));
        assert!(!bodies.iter().any(|b| b.contains("UNHEALTHY")));
    });
}

/// TCP_CONNECT, phase 2: the listener closes its socket after READY while
/// the process keeps running (a hang). Two refused connections make the
/// instance UNHEALTHY and the runtime cancels onRun.
#[tokio::test]
async fn tcp_connect_port_closed_after_ready_is_unhealthy() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let port = free_port();
    let script = r#"
import socket, sys, time
host, port = sys.argv[1], int(sys.argv[2])
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((host, port))
s.listen(5)
print("listening", flush=True)
# Serve the readiness probe, then hang with the port closed.
c, _ = s.accept()
c.close()
s.close()
print("closed", flush=True)
time.sleep(600)
"#;
    let on_run = Action {
        command: fs("python3"),
        args: Some(vec![
            fs("-c"),
            fs(script),
            fs("{{Service.svc.main.bindAddress}}"),
            fs("{{Service.svc.main.port}}"),
        ]),
        timeout: None,
        cancelation: None,
    };
    let service = ServiceBuilder::new("svc", &["main"], on_run)
        .health(tcp_health_check(&["main"], 1, 2))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let started = std::time::Instant::now();
    let exit = ss.wait_exit().await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(exit.state, ActionState::Canceled);
    assert!(!exit.canceled);
    let u = exit.unhealthy.expect("UNHEALTHY exit");
    assert_eq!((u.failed_probes, u.failure_threshold), (2, 2));
    assert!(
        u.last_failure.starts_with(&format!(
            "TCP connect to port 'main' (127.0.0.1:{port}) failed: "
        )),
        "{}",
        u.last_failure
    );
    assert_eq!(lines(&exit.stdout), vec!["listening", "closed"]);
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.iter().any(|b| b.starts_with(
            "Service 'svc' health probe failed (1 of 2): TCP connect to port 'main'"
        )));
        assert!(bodies.iter().any(|b| b.starts_with(
            "Service 'svc' is UNHEALTHY: 2 consecutive health probes failed (failureThreshold: 2); last probe: TCP connect to port 'main'"
        )));
    });
}

/// STDOUT with healthIntervalSeconds: `openjd_service_ready` is a
/// heartbeat after READY. The service beats every 0.2 s for a while, then
/// stops; with interval 1 and threshold 2, two silent intervals make the
/// instance UNHEALTHY.
#[tokio::test]
async fn stdout_heartbeat_missed_is_unhealthy() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("for i in 1 2 3 4 5 6 7 8; do echo openjd_service_ready: beat $i; sleep 0.2; done; echo silent; sleep 60"),
    )
    .health(stdout_heartbeat_check(1, 2))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    assert_eq!(
        ss.start().await.unwrap(),
        ServiceHealth::Ready {
            message: Some("beat 1".into()),
            failed_probes: 0
        }
    );
    let health = tokio::spawn(collect_health(ss.health_watch().unwrap()));
    let exit = ss.wait_exit().await.unwrap();
    let elapsed = started.elapsed();
    // ~1.4 s to the last heartbeat, then two 1 s intervals.
    assert!(elapsed >= Duration::from_millis(3000), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    assert_eq!(exit.state, ActionState::Canceled);
    assert!(!exit.canceled);
    assert_eq!(
        exit.unhealthy,
        Some(ServiceUnhealthy {
            failed_probes: 2,
            failure_threshold: 2,
            last_failure: "no openjd_service_ready line within 1s".into(),
        })
    );
    assert!(lines(&exit.stdout).contains(&"silent"));
    assert_eq!(
        health.await.unwrap(),
        vec![
            ServiceHealth::Ready {
                message: Some("beat 1".into()),
                failed_probes: 0
            },
            ServiceHealth::Ready {
                message: Some("beat 1".into()),
                failed_probes: 1
            },
            unhealthy(2, 2, "no openjd_service_ready line within 1s"),
        ]
    );
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(&"Health check: STDOUT (readinessTimeoutSeconds 300, healthIntervalSeconds 1, failureThreshold 2)"));
        assert!(bodies.contains(&"Service 'svc' is READY: beat 1"));
        assert!(bodies.contains(
            &"Service 'svc' health probe failed (1 of 2): no openjd_service_ready line within 1s"
        ));
        assert!(bodies.contains(
            &"Service 'svc' is UNHEALTHY: 2 consecutive health probes failed (failureThreshold: 2); last probe: no openjd_service_ready line within 1s"
        ));
    });
}

/// STDOUT with healthIntervalSeconds: a heartbeat that resumes after one
/// missed interval resets the count; the instance stays READY.
#[tokio::test]
async fn stdout_heartbeat_resuming_resets_the_count() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 1.5; while true; do echo openjd_service_ready: beat; sleep 0.2; done"),
    )
    .health(stdout_heartbeat_check(1, 2))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let mut health = ss.health_watch().unwrap();
    assert!(health.borrow_and_update().is_ready());
    // One missed interval…
    health.changed().await.unwrap();
    assert_eq!(
        health.borrow_and_update().clone(),
        ServiceHealth::Ready {
            message: Some("up".into()),
            failed_probes: 1
        }
    );
    // …then the heartbeat resumes and resets the count.
    health.changed().await.unwrap();
    assert_eq!(
        health.borrow_and_update().clone(),
        ServiceHealth::Ready {
            message: Some("up".into()),
            failed_probes: 0
        }
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert!(ss.run_exit().is_none());
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert!(exit.canceled);
    assert_eq!(exit.unhealthy, None);
    ss.end().await.unwrap();
}

/// STDOUT without healthIntervalSeconds: no heartbeat is expected. The
/// service prints the ready line once and is silent; it stays READY for as
/// long as onRun runs, and later lines have no effect.
#[tokio::test]
async fn stdout_without_interval_ignores_silence_after_ready() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: once; sleep 2.5; echo openjd_service_ready: again; sleep 60"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert_eq!(
        ss.start().await.unwrap(),
        ServiceHealth::Ready {
            message: Some("once".into()),
            failed_probes: 0
        }
    );
    let mut health = ss.health_watch().unwrap();
    assert!(health.borrow_and_update().is_ready());
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!health.has_changed().unwrap());
    assert_eq!(ss.state(), ServiceSessionState::Running);
    assert_eq!(
        ss.health(),
        Some(ServiceHealth::Ready {
            message: Some("once".into()),
            failed_probes: 0
        })
    );
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    assert!(exit.canceled);
    assert_eq!(exit.unhealthy, None);
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(
            &"Health check: STDOUT (readinessTimeoutSeconds 300, no heartbeat after READY)"
        ));
        assert!(!bodies.iter().any(|b| b.contains("health probe failed")));
    });
}

/// Constraint 10 after READY: a health-check invocation in flight when
/// onRun exits is canceled with its cancelation method and its result is
/// discarded; the exit is an ordinary instance failure, not UNHEALTHY.
#[tokio::test]
async fn on_run_exit_after_ready_cancels_the_health_probe_in_flight() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let c = counter.display().to_string();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    // onRun exits 3 s in — during the second (health) invocation, which
    // hangs from 1 s after READY.
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!("sleep 3; echo run-exit >> {t}; exit 7")),
    )
    .health(command_health_check(1, 3))
    .on_health_check(sh_ntt(
        &format!(
            "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; \
             [ $n -eq 1 ] && exit 0; \
             trap 'echo check-term >> {t}; exit 143' TERM; echo check-start >> {t}; \
             while true; do sleep 0.1; done"
        ),
        5,
    ))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let started = std::time::Instant::now();
    let exit = ss.wait_exit().await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(exit.state, ActionState::Failed);
    assert_eq!(exit.exit_code, Some(7));
    assert!(!exit.canceled);
    assert_eq!(exit.unhealthy, None);
    assert_eq!(
        read_trace(&trace),
        vec!["check-start", "run-exit", "check-term"]
    );
    // The instance was READY until it exited; no UNHEALTHY verdict.
    assert_eq!(
        ss.health(),
        Some(ServiceHealth::Ready {
            message: None,
            failed_probes: 0
        })
    );
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(
            &"[onHealthCheck] Canceling health check invocation 2: its result will be discarded"
        ));
        assert!(!bodies
            .iter()
            .any(|b| b.starts_with("[onHealthCheck] Health check invocation 2:")));
        assert!(!bodies.iter().any(|b| b.contains("UNHEALTHY")));
    });
}

// ────────────────────────────────────────────────────────────────────
// onWrapService* hooks (WRAP_ACTIONS + SERVICE)
// ────────────────────────────────────────────────────────────────────

/// A wrap hook: a bash wrapper that records `<tag>` and the
/// `WrappedService.*` values to `trace`, then execs the wrapped command with
/// its args.
fn forwarding_hook(tag: &str, trace: &str) -> Action {
    let script = format!(
        "echo \"[{tag}] name={{{{WrappedService.Name}}}} \
         ports={{{{len(WrappedService.Ports)}}}} \
         p0={{{{WrappedService.PortNames[0]}}}}:{{{{WrappedService.Ports[0]}}}}@{{{{WrappedService.BindAddresses[0]}}}}/{{{{lower(WrappedService.Protocols[0])}}}} \
         p1={{{{WrappedService.PortNames[1]}}}}:{{{{WrappedService.Ports[1]}}}}@{{{{WrappedService.BindAddresses[1]}}}}/{{{{lower(WrappedService.Protocols[1])}}}} \
         cmd={{{{WrappedAction.Command}}}} nargs=$#\" >> '{trace}'\n\
         exec {{{{WrappedAction.Command}}}} \"$@\""
    );
    Action {
        command: fs("bash"),
        args: Some(vec![
            fs("-c"),
            fs(&script),
            fs("--"),
            fs("{{WrappedAction.Args}}"),
        ]),
        timeout: None,
        cancelation: None,
    }
}

fn service_wrap_env(name: &str, hooks: [Option<Action>; 4]) -> Environment {
    let [enter, run, check, exit] = hooks;
    Environment {
        name: name.into(),
        description: None,
        dependencies: None,
        script: Some(EnvironmentScript {
            let_bindings: None,
            actions: EnvironmentActions {
                on_enter: Some(sh("true")),
                on_wrap_env_enter: Some(sh("true")),
                on_wrap_task_run: None,
                on_wrap_env_exit: Some(sh("true")),
                on_wrap_service_enter: enter,
                on_wrap_service_run: run,
                on_wrap_service_health_check: check,
                on_wrap_service_exit: exit,
                on_exit: None,
                on_daemon_run: None,
                on_daemon_health_check: None,
                on_wrap_daemon_run: None,
                on_wrap_daemon_health_check: None,
            },
            embedded_files: None,
        }),
        variables: None,
        resolved_symtab: crate::symbol_tables::empty_symbol_table(),
        ports: None,
        health_check: None,
        restart_policy: None,
    }
}

/// I44: with a session tag, the notice that a wrapping Environment's hook
/// runs in place of a Service action carries the tag.
#[tokio::test]
async fn session_log_tag_prefixes_the_wrap_hook_notice() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    // Each hook runs the wrapped action as it is.
    let hook = || Action {
        command: fs("bash"),
        args: Some(vec![
            fs("-c"),
            fs("exec {{WrappedAction.Command}} \"$@\""),
            fs("--"),
            fs("{{WrappedAction.Args}}"),
        ]),
        timeout: None,
        cancelation: None,
    };
    let wrapper = service_wrap_env(
        "Wrapper",
        [Some(hook()), Some(hook()), Some(hook()), Some(hook())],
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_check(300))
    .build();
    let mut config = session_config(&root, "svc-test:wrap-tag");
    config.log_tag = Some("Service svc".into());
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![wrapper],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 4100)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(
            bodies.contains(
                &"[Service svc] Service 'svc' onRun: running onWrapServiceRun of wrapping \
                  Environment 'Wrapper' in its place"
            ),
            "{bodies:?}"
        );
    });
}

#[tokio::test]
async fn wrap_hooks_replace_the_service_actions_and_forward_messages() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let wrapper = service_wrap_env(
        "Wrapper",
        [
            Some(forwarding_hook("onWrapServiceEnter", &t)),
            Some(forwarding_hook("onWrapServiceRun", &t)),
            Some(forwarding_hook("onWrapServiceHealthCheck", &t)),
            Some(forwarding_hook("onWrapServiceExit", &t)),
        ],
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main", "metrics"],
        sh(&format!(
            "echo from-enter=$FROM_ENTER; echo run >> {t}; \
             echo openjd_service_ready: up on {{{{Service.svc.main.port}}}}; sleep 60"
        )),
    )
    .health(stdout_check(300))
    .on_enter(sh("echo openjd_env: FROM_ENTER=yes"))
    .on_exit(sh(&format!("echo exit >> {t}")))
    // `metrics` is a UDP port: WrappedService.Protocols reports it.
    .udp_port("metrics")
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints_with_protocols(
            "svc",
            &[
                ("main", 4100, ServicePortProtocol::Tcp),
                ("metrics", 4101, ServicePortProtocol::Udp),
            ],
        ),
        vec![],
    );
    let ready = ss.start().await.unwrap();
    // openjd_service_ready is honored through the wrapper's forwarded stdout.
    assert_eq!(
        ready,
        ServiceHealth::Ready {
            message: Some("up on 4100".into()),
            failed_probes: 0
        }
    );
    ss.cancel_run(Some(Duration::ZERO));
    let exit = ss.wait_exit().await.unwrap();
    // openjd_env from the wrapped onEnter reached onRun.
    assert_eq!(lines(&exit.stdout)[0], "from-enter=yes");
    ss.end().await.unwrap();

    let values =
        "name=svc ports=2 p0=main:4100@127.0.0.1/tcp p1=metrics:4101@127.0.0.1/udp cmd=sh nargs=2";
    assert_eq!(
        read_trace(&trace),
        vec![
            format!("[onWrapServiceEnter] {values}"),
            format!("[onWrapServiceRun] {values}"),
            "run".to_string(),
            format!("[onWrapServiceExit] {values}"),
            "exit".to_string(),
        ]
    );
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(
            &"Service 'svc' onEnter: running onWrapServiceEnter of wrapping Environment 'Wrapper' in its place"
        ));
        assert!(bodies.contains(
            &"Service 'svc' onRun: running onWrapServiceRun of wrapping Environment 'Wrapper' in its place"
        ));
        assert!(bodies.contains(
            &"Service 'svc' onExit: running onWrapServiceExit of wrapping Environment 'Wrapper' in its place"
        ));
        // STDOUT readiness: onWrapServiceHealthCheck never runs.
        assert!(!bodies
            .iter()
            .any(|b| b.contains("onWrapServiceHealthCheck")));
        assert!(bodies.contains(&"from-enter=yes"));
    });
}

/// `ENV_PARAMS`: the `onWrapService*` hooks bind the wrapping
/// Environment's own `Env.Param.*` / `Env.RawParam.*`, from the values the
/// Service Session entered it with, as its `onWrapTaskRun` does in a Task
/// Session (a Service follows RFC 0010 as a Step does).
#[tokio::test]
async fn wrap_hooks_see_the_wrapping_environments_own_values() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let hook = |tag: &str| {
        Action {
        command: fs("bash"),
        args: Some(vec![
            fs("-c"),
            fs(&format!(
                "echo \"[{tag}] mode={{{{Env.Param.Mode}}}} raw={{{{Env.RawParam.Mode}}}}\" >> '{t}'\n\
                 exec {{{{WrappedAction.Command}}}} \"$@\""
            )),
            fs("--"),
            fs("{{WrappedAction.Args}}"),
        ]),
        timeout: None,
        cancelation: None,
    }
    };
    let wrapper = service_wrap_env(
        "Wrapper",
        [
            Some(hook("onWrapServiceEnter")),
            Some(hook("onWrapServiceRun")),
            None,
            Some(hook("onWrapServiceExit")),
        ],
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_check(300))
    .on_enter(sh("true"))
    .on_exit(sh("true"))
    .build();
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:wrap-env-params"),
        service,
        environments: vec![wrapper],
        environment_profiles: vec![],
        environment_parameters: vec![Some(openjd_model::job::EnvironmentParameterValues {
            document: openjd_model::job::Document::JobTemplate,
            environment: "Wrapper".to_string(),
            values: SerializedSymbolTable::from_value(serde_json::json!([
                {"name": "Mode", "type": "string", "value": "svc-mode"}
            ])),
        })],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    assert_eq!(
        read_trace(&trace),
        vec![
            "[onWrapServiceEnter] mode=svc-mode raw=svc-mode",
            "[onWrapServiceRun] mode=svc-mode raw=svc-mode",
            "[onWrapServiceExit] mode=svc-mode raw=svc-mode",
        ]
    );
}

/// The `onWrapService*` hooks resolve in the Session's scope
/// (`Session.WorkingDirectory`, the materialized path mapping) and see as
/// `WrappedAction.Environment` the variables the wrapped action runs with:
/// the entered Environments' `variables`, then the Service's, then
/// `onEnter`'s `openjd_env` and `openjd_unset_env` changes.
#[tokio::test]
async fn wrap_hooks_see_the_session_scope_and_the_wrapped_environment() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let hook = Action {
        command: fs("bash"),
        args: Some(vec![
            fs("-c"),
            fs(&format!(
                "echo \"wd={{{{Session.WorkingDirectory}}}} map={{{{Session.HasPathMappingRules}}}} \
                 env={{{{sorted(WrappedAction.Environment).join(' ')}}}}\" >> '{t}'\n\
                 exec {{{{WrappedAction.Command}}}} \"$@\""
            )),
            fs("--"),
            fs("{{WrappedAction.Args}}"),
        ]),
        timeout: None,
        cancelation: None,
    };
    let mut wrapper = service_wrap_env("Wrapper", [None, Some(hook), None, None]);
    wrapper.variables = env_with_vars("unused", &[("W", "wrap"), ("GONE", "wrap")]).variables;
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_check(300))
    .variables(&[("S", "svc"), ("W", "svc")])
    .on_enter(sh("echo openjd_env: E=enter; echo openjd_unset_env: GONE"))
    .build();
    let mut config = session_config(&root, "svc-test:wrap-scope");
    config.path_mapping_rules = Some(vec![PathMappingRule {
        source_path_format: PathFormat::Posix,
        source_path: "/mnt/artist".into(),
        destination_path: "/mnt/worker".into(),
    }]);
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![wrapper],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", 5)]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    let wd = ss.session().working_directory().display().to_string();
    ss.end().await.unwrap();
    assert_eq!(
        read_trace(&trace),
        vec![format!("wd={wd} map=true env=E=enter S=svc W=svc")]
    );
}

#[tokio::test]
async fn wrap_hooks_run_only_for_actions_the_service_defines() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let wrapper = service_wrap_env(
        "Wrapper",
        [
            Some(forwarding_hook("onWrapServiceEnter", &t)),
            Some(forwarding_hook("onWrapServiceRun", &t)),
            Some(forwarding_hook("onWrapServiceHealthCheck", &t)),
            Some(forwarding_hook("onWrapServiceExit", &t)),
        ],
    );
    // No onEnter, no onExit, TCP_CONNECT readiness: only onRun exists to wrap.
    let service = ServiceBuilder::new("svc", &["main", "metrics"], python_listener("svc", "x"))
        .health(tcp_check(&["main"], 300))
        .build();
    let port = free_port();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints("svc", &[("main", port), ("metrics", 7)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.end().await.unwrap();
    assert_eq!(
        read_trace(&trace),
        vec![format!(
            "[onWrapServiceRun] name=svc ports=2 p0=main:{port}@127.0.0.1/tcp p1=metrics:7@127.0.0.1/tcp cmd=python3 nargs=5"
        )]
    );
}

#[tokio::test]
async fn wrapped_health_check_runs_concurrently_with_wrapped_on_run() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let counter = root.path().join("counter.txt");
    let t = trace.display().to_string();
    let c = counter.display().to_string();
    let wrapper = service_wrap_env(
        "Wrapper",
        [
            None,
            Some(forwarding_hook("onWrapServiceRun", &t)),
            Some(forwarding_hook("onWrapServiceHealthCheck", &t)),
            None,
        ],
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main", "metrics"],
        sh(&format!(
            "echo run-start >> {t}; echo service line; while true; do sleep 0.1; done"
        )),
    )
    .health(command_check(1, 300))
    // READY on the 2nd attempt, but only once onRun has started.
    .on_health_check(sh(&format!(
        "grep -q run-start {t} || exit 1; {}",
        counting_check(&c, 2)
    )))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints("svc", &[("main", 4200), ("metrics", 4201)]),
        vec![],
    );
    assert_eq!(
        ss.start().await.unwrap(),
        ServiceHealth::Ready {
            message: None,
            failed_probes: 0
        }
    );
    assert_eq!(ss.state(), ServiceSessionState::Running);
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    let got = read_trace(&trace);
    let hooks: Vec<&String> = got.iter().filter(|l| l.starts_with('[')).collect();
    let values =
        "name=svc ports=2 p0=main:4200@127.0.0.1/tcp p1=metrics:4201@127.0.0.1/tcp cmd=sh nargs=2";
    assert_eq!(hooks[0], &format!("[onWrapServiceRun] {values}"));
    // Every check invocation went through the hook, while onRun ran.
    assert!(hooks.len() >= 3, "{got:?}");
    assert!(hooks[1..]
        .iter()
        .all(|h| **h == format!("[onWrapServiceHealthCheck] {values}")));
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        // The wrapped check's output is attributed to the hook that ran.
        assert!(
            bodies.contains(&"[onWrapServiceHealthCheck] attempt 1"),
            "{bodies:?}"
        );
        assert!(bodies.contains(&"[onWrapServiceHealthCheck] attempt 2"));
        assert!(bodies.contains(&"service line"));
        assert!(bodies.contains(
            &"Service 'svc' onHealthCheck: running onWrapServiceHealthCheck of wrapping Environment 'Wrapper' in its place"
        ));
    });
}

#[tokio::test]
async fn a_wrapper_without_service_hooks_does_not_wrap_the_service_actions() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    // A wrapping Environment with RFC 0008's three hooks and no Service
    // hooks. Job creation rejects a Job whose Service Session enters one
    // (Template Schemas §4.3 WRAP_ACTIONS constraint 6); a Session given
    // one anyway enters it and runs the Service's own actions, defensively,
    // rather than none.
    let mut wrapper = service_wrap_env("TaskWrapper", [None, None, None, None]);
    wrapper.script.as_mut().unwrap().actions.on_wrap_task_run = Some(sh("true"));
    wrapper.script.as_mut().unwrap().actions.on_enter =
        Some(sh(&format!("echo wrapper-enter >> {t}")));
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: ok; sleep 60"),
    )
    .health(stdout_check(300))
    .on_enter(sh(&format!("echo svc-enter >> {t}")))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    assert_eq!(ss.session().environments_entered().len(), 1);
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["wrapper-enter", "svc-enter"]);
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(!bodies.iter().any(|b| b.contains("in its place")));
    });
}

#[tokio::test]
async fn wrapping_scope_environment_wraps_inner_environments_and_the_service_actions() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    // A plain scope Environment, then a wrapping scope Environment with the
    // Service hooks (no onWrapTaskRun, which a Service Session never runs),
    // then an inner scope Environment that the wrapper's
    // onWrapEnvEnter/Exit wrap.
    let scope_env = env(
        "JobEnv",
        Some(sh(&format!("echo job-enter >> {t}"))),
        Some(sh(&format!("echo job-exit >> {t}"))),
    );
    let mut wrapper = service_wrap_env(
        "Container",
        [
            Some(forwarding_hook("onWrapServiceEnter", &t)),
            Some(forwarding_hook("onWrapServiceRun", &t)),
            None,
            Some(forwarding_hook("onWrapServiceExit", &t)),
        ],
    );
    {
        let actions = &mut wrapper.script.as_mut().unwrap().actions;
        actions.on_enter = Some(sh(&format!("echo container-enter >> {t}")));
        actions.on_exit = Some(sh(&format!("echo container-exit >> {t}")));
        actions.on_wrap_env_enter = Some(Action {
            command: fs("sh"),
            args: Some(vec![
                fs("-c"),
                fs(&format!(
                    "echo \"[onWrapEnvEnter] env={{{{WrappedEnv.Name}}}}\" >> {t}; exec \"$@\""
                )),
                fs("argv0"),
                fs("{{WrappedAction.Command}}"),
                fs("{{WrappedAction.Args}}"),
            ]),
            timeout: None,
            cancelation: None,
        });
        actions.on_wrap_env_exit = Some(Action {
            command: fs("sh"),
            args: Some(vec![
                fs("-c"),
                fs(&format!(
                    "echo \"[onWrapEnvExit] env={{{{WrappedEnv.Name}}}}\" >> {t}; exec \"$@\""
                )),
                fs("argv0"),
                fs("{{WrappedAction.Command}}"),
                fs("{{WrappedAction.Args}}"),
            ]),
            timeout: None,
            cancelation: None,
        });
    }
    let inner = env(
        "Inner",
        Some(sh(&format!("echo inner-enter >> {t}"))),
        Some(sh(&format!("echo inner-exit >> {t}"))),
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main", "metrics"],
        sh(&format!(
            "echo run >> {t}; echo openjd_service_ready: up; sleep 60"
        )),
    )
    .health(stdout_check(300))
    .on_enter(sh(&format!("echo svc-enter >> {t}")))
    .on_exit(sh(&format!("echo svc-exit >> {t}")))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![scope_env, wrapper, inner],
        endpoints("svc", &[("main", 4200), ("metrics", 4201)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.end().await.unwrap();

    let values =
        "name=svc ports=2 p0=main:4200@127.0.0.1/tcp p1=metrics:4201@127.0.0.1/tcp cmd=sh nargs=2";
    assert_eq!(
        read_trace(&trace),
        vec![
            "job-enter".to_string(),
            "container-enter".to_string(),
            "[onWrapEnvEnter] env=Inner".to_string(),
            "inner-enter".to_string(),
            format!("[onWrapServiceEnter] {values}"),
            "svc-enter".to_string(),
            format!("[onWrapServiceRun] {values}"),
            "run".to_string(),
            format!("[onWrapServiceExit] {values}"),
            "svc-exit".to_string(),
            "[onWrapEnvExit] env=Inner".to_string(),
            "inner-exit".to_string(),
            "container-exit".to_string(),
            "job-exit".to_string(),
        ]
    );
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(
            &"Service 'svc' onRun: running onWrapServiceRun of wrapping Environment 'Container' in its place"
        ));
    });
}

/// Upstream's brittle-Session rule (spec "Brittle Sessions"): an action that
/// ends other than Success makes a Session ending-only. A Service Session's
/// Environment actions run through the Session, so a failed one does that.
/// The Service's own actions run on the Service Session's runners: a failed
/// `onRun` leaves the Session `Ready`, so the Service can be relaunched
/// within it (How Jobs Are Run "Service failure and restart"), and a failed
/// `onEnter` leaves it `Ready` too, where the Service Session's own
/// `StartFailed` state allows only `end`.
#[tokio::test]
async fn only_a_failed_environment_action_makes_a_service_session_ending_only() {
    use openjd_sessions::session::SessionState;
    let root = TempDir::new().unwrap();
    let stop = root.path().join("stop");
    let stop_s = stop.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_service_ready: ok; while [ ! -e {stop_s} ]; do sleep 0.05; done; \
             rm -f {stop_s}; exit 1"
        )),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    std::fs::write(&stop, b"").unwrap();
    assert_eq!(ss.wait_exit().await.unwrap().exit_code, Some(1));
    assert_eq!(ss.session().state(), SessionState::Ready);
    ss.launch().await.unwrap();
    assert!(ss.wait_ready().await.unwrap().is_ready());
    assert_eq!(ss.session().state(), SessionState::Ready);
    ss.end().await.unwrap();

    let root = TempDir::new().unwrap();
    let bad = env("bad", Some(sh("exit 7")), None);
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30")).build();
    let mut ss = service_session(
        &root,
        service,
        vec![bad],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.enter().await.unwrap_err();
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    assert_eq!(ss.session().state(), SessionState::ReadyEnding);
    ss.end().await.unwrap();

    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .on_enter(sh("exit 3"))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    ss.enter().await.unwrap_err();
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    assert_eq!(ss.session().state(), SessionState::Ready);
    ss.end().await.unwrap();
}

/// A Service whose onRun floods its output and never prints its ready line
/// is still timed out by readinessTimeoutSeconds: the onRun driver's timers
/// are not starved by the run's reads.
#[tokio::test]
async fn a_flooding_on_run_is_still_timed_out() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("exec yes"))
        .health(stdout_check(2))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let started = std::time::Instant::now();
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start()).await;
    let elapsed = started.elapsed();
    // A timed-out instance is the caller's to cancel (as `openjd run`
    // does); without the cancel the flood would run on. Canceled before
    // the asserts, so a failing run leaves no process behind.
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    let health = health
        .expect("the flooding instance was never timed out")
        .unwrap();
    assert_eq!(health, ServiceHealth::TimedOut);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

/// A Service whose onRun floods its output after READY is still monitored:
/// with a STDOUT heartbeat (interval 1 s, threshold 2) and no further
/// `openjd_service_ready` line, the heartbeat timer still fires and the
/// instance becomes UNHEALTHY, so its onRun is canceled.
#[tokio::test]
async fn a_flooding_on_run_after_ready_is_still_health_checked() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; exec yes"),
    )
    .health(stdout_heartbeat_check(1, 2))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let started = std::time::Instant::now();
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    assert!(health.is_ready(), "{health:?}");
    let exit = match tokio::time::timeout(Duration::from_secs(20), ss.wait_exit()).await {
        Ok(exit) => exit.unwrap(),
        Err(_) => {
            // Starved: cancel the flood so the test ends, then fail.
            ss.cancel_run(Some(Duration::ZERO));
            let _ = ss.wait_exit().await;
            ss.end().await.unwrap();
            panic!("the flooding instance was never found UNHEALTHY");
        }
    };
    // Two missed 1 s intervals after READY.
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    assert_eq!(exit.state, ActionState::Canceled);
    assert_eq!(
        exit.unhealthy,
        Some(ServiceUnhealthy {
            failed_probes: 2,
            failure_threshold: 2,
            last_failure: "no openjd_service_ready line within 1s".into(),
        })
    );
    ss.end().await.unwrap();
}

/// An onRun that exits as its ready deadline passes is ExitedBeforeReady,
/// not TimedOut: the onRun driver sees the exit first when both are ready
/// in the same poll, even with 1000 lines of output still unread. The
/// runtime (current-thread) is blocked from just after the launch until
/// both the exit (about 0.3 s) and the deadline (3 s) have passed, so the
/// driver's next poll finds both ready.
#[tokio::test]
async fn an_exit_ready_with_the_ready_deadline_is_exited_before_ready() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; sleep 0.3; seq 1 1000; exit 3",
            marker.display()
        )),
    )
    .health(stdout_check(3))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(4500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(health, ServiceHealth::ExitedBeforeReady);
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.state, ActionState::Failed);
    assert_eq!(exit.exit_code, Some(3));
    ss.end().await.unwrap();
}

/// Likewise after READY: an onRun that exits as its heartbeat deadline
/// passes (STDOUT, interval 3 s, threshold 1) exits as itself, not as an
/// UNHEALTHY instance the runtime canceled, even with 1000 lines of output
/// (about 4 KB, which fits the smallest pipe buffer the host gives) still
/// unread. onRun goes on past its ready line only once `start()` has
/// returned READY and the test has created `go`; the test then blocks the
/// runtime (current-thread) until both the exit (about 0.3 s later) and the
/// deadline (3 s after READY) have passed, so the driver's next poll finds
/// both ready.
#[tokio::test]
async fn an_exit_ready_with_the_heartbeat_deadline_is_not_unhealthy() {
    let root = TempDir::new().unwrap();
    let go = root.path().join("go");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_service_ready: up; i=0; \
             while [ ! -e '{}' ] && [ $i -lt 2000 ]; do sleep 0.01; i=$((i+1)); done; \
             sleep 0.3; seq 1 1000; exit 3",
            go.display()
        )),
    )
    .health(stdout_heartbeat_check(3, 1))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    assert!(health.is_ready(), "{health:?}");
    std::fs::write(&go, "").unwrap();
    std::thread::sleep(Duration::from_millis(4500));
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit())
        .await
        .expect("onRun exited")
        .unwrap();
    assert_eq!(exit.state, ActionState::Failed);
    assert_eq!(exit.exit_code, Some(3));
    assert_eq!(exit.unhealthy, None);
    ss.end().await.unwrap();
}

/// A `sh` onRun that starts a TCP listener on the Service's port in the
/// background, then floods its output with `yes`. The listener serves
/// connections until `close_after` have been accepted (0: forever), then
/// closes its port; it exits by itself after 60 s in any case.
fn flooding_tcp_on_run(close_after: u32) -> Action {
    sh(&format!(
        "python3 -c '\nimport signal, socket, sys\nsignal.alarm(60)\n\
         s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n\
         s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
         s.bind((sys.argv[1], int(sys.argv[2])))\ns.listen(5)\nn = 0\n\
         while {close_after} == 0 or n < {close_after}:\n    c, _ = s.accept()\n    c.close()\n    n += 1\n\
         s.close()\nsignal.pause()\n' \
         '{{{{Service.svc.main.bindAddress}}}}' '{{{{Service.svc.main.port}}}}' \
         >/dev/null 2>&1 & exec yes"
    ))
}

/// A TCP_CONNECT Service whose onRun floods its output still becomes READY:
/// the probes and the timer between them are not starved by the run.
#[tokio::test]
async fn a_flooding_tcp_on_run_still_becomes_ready() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], flooding_tcp_on_run(0))
        .health(tcp_check(&["main"], 8))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start()).await;
    // Canceled before the asserts (the whole process group, the listener
    // with it), so a failing run leaves no process behind.
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    let health = health.expect("start ended").unwrap();
    assert!(health.is_ready(), "{health:?}");
}

/// A TCP_CONNECT Service whose onRun floods its output is still
/// health-checked after READY: its port closes after the first probe, and
/// with interval 1 s and threshold 2 it becomes UNHEALTHY.
#[tokio::test]
async fn a_flooding_tcp_on_run_after_ready_is_still_health_checked() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], flooding_tcp_on_run(1))
        .health(tcp_health_check(&["main"], 1, 2))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start()).await;
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit()).await;
    if exit.is_err() {
        ss.cancel_run(Some(Duration::ZERO));
        let _ = ss.wait_exit().await;
    }
    ss.end().await.unwrap();
    let health = health.expect("start ended").unwrap();
    assert!(health.is_ready(), "{health:?}");
    let exit = exit
        .expect("the flooding instance was never found UNHEALTHY")
        .unwrap();
    assert_eq!(exit.state, ActionState::Canceled);
    assert_eq!(exit.unhealthy.map(|u| u.failed_probes), Some(2));
}

/// The ready-deadline tie with a pipe grown to `/proc/sys/fs/pipe-max-size`
/// (1 MiB by default) holding 192 KiB at the exit, three times a default
/// pipe (3072 lines, 24 budgets): the exit still decides
/// (ExitedBeforeReady). Linux only: `F_SETPIPE_SZ`. The deadline is 3 s and
/// the runtime is blocked 4.5 s from the launch, so a slow Python start-up
/// still launches ahead of it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_exit_with_a_full_large_pipe_at_the_ready_deadline_is_exited_before_ready() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let script = format!(
        "import fcntl, pathlib, sys, time\n\
         try:\n    fcntl.fcntl(1, 1031, 1 << 20)\nexcept OSError:\n    pass\n\
         size = fcntl.fcntl(1, 1032)\n\
         pathlib.Path('{}').touch()\n\
         time.sleep(0.3)\n\
         sys.stdout.buffer.write((b'a' * 63 + b'\\n') * (min(size, 3 << 16) // 64))\n\
         sys.stdout.flush()\n\
         sys.exit(3)\n",
        marker.display()
    );
    let on_run = Action {
        command: fs("python3"),
        args: Some(vec![fs("-c"), fs(&script)]),
        timeout: None,
        cancelation: None,
    };
    let service = ServiceBuilder::new("svc", &["main"], on_run)
        .health(stdout_check(3))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let started = std::time::Instant::now();
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let launched = started.elapsed();
        std::thread::sleep(Duration::from_millis(4500));
        launched
    });
    let health = tokio::time::timeout(Duration::from_secs(30), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    let launched = blocker.await.unwrap();
    // Python's start-up must leave the deadline (3 s) ahead of the marker.
    assert!(launched < Duration::from_millis(2700), "{launched:?}");
    assert_eq!(health, ServiceHealth::ExitedBeforeReady, "{launched:?}");
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.exit_code, Some(3));
    ss.end().await.unwrap();
}

/// The probe-result tie: a TCP_CONNECT probe that succeeds in the same poll
/// as the exit, with 1000 lines unread, does not make the instance READY;
/// it is ExitedBeforeReady. The first probe fails (the listener starts
/// 0.5 s after the launch, without the onRun's output); the runtime is
/// blocked past the second probe's time, released once so that probe's
/// connect starts, then blocked past the exit.
#[tokio::test]
async fn an_exit_ready_with_a_probe_success_is_exited_before_ready() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let listener_pid = root.path().join("listener.pid");
    let listener = "import signal, socket, sys\nsignal.alarm(30)\n\
         s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n\
         s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
         s.bind((sys.argv[1], int(sys.argv[2])))\ns.listen(5)\n\
         while True:\n    c, _ = s.accept()\n    c.close()\n";
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; (sleep 0.5; exec python3 -c '{listener}' \
             '{{{{Service.svc.main.bindAddress}}}}' '{{{{Service.svc.main.port}}}}') \
             >/dev/null 2>&1 </dev/null & echo $! > '{}'; sleep 0.8; seq 1 1000; exit 3",
            marker.display(),
            listener_pid.display()
        )),
    )
    .health(tcp_check(&["main"], 30))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(1100));
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(2500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    let exit = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    // onRun ended by itself, so nothing canceled its process group: stop
    // the background listener it started, by its own pid.
    if let Ok(pid) = std::fs::read_to_string(&listener_pid) {
        let _ = std::process::Command::new("kill").arg(pid.trim()).status();
    }
    assert_eq!(health, ServiceHealth::ExitedBeforeReady);
    assert_eq!(exit.exit_code, Some(3));
}

/// An `openjd_fail` line read once onRun's process has exited makes the
/// exit a reported failure, as a line drained after any exit does: the
/// ready-deadline tie (as in
/// `an_exit_ready_with_the_ready_deadline_is_exited_before_ready`) with the
/// line ahead of the 1000 unread lines, so it is read during the drain,
/// while the deadline is held for the exit.
#[tokio::test]
async fn a_fail_line_read_during_the_drain_is_a_reported_failure() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; sleep 0.3; echo openjd_fail: boom; seq 1 1000; exit 3",
            marker.display()
        )),
    )
    .health(stdout_check(3))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(4500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(
        health,
        ServiceHealth::Failed {
            message: "boom".into()
        }
    );
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.exit_code, Some(3));
    ss.end().await.unwrap();
}

/// Of the `openjd_fail` lines read during the drain, the first decides and
/// the last sets the fail message, as for lines read while onRun runs: the
/// ready-deadline tie with two lines ahead of the 1000 unread lines.
#[tokio::test]
async fn fail_lines_during_the_drain_keep_the_first_verdict_and_the_last_message() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; sleep 0.3; echo openjd_fail: one; echo openjd_fail: two; \
             seq 1 1000; exit 3",
            marker.display()
        )),
    )
    .health(stdout_check(3))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(4500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(
        health,
        ServiceHealth::Failed {
            message: "one".into()
        }
    );
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.fail_message.as_deref(), Some("two"));
    ss.end().await.unwrap();
}

/// `openjd_fail` lines read during the drain and those still queued at the
/// exit are applied in the order read: the first decides and the last sets
/// the message. The ready-deadline tie with `openjd_fail: one` and `two`
/// ahead of 1000 unread lines and `three` after them.
#[tokio::test]
async fn fail_lines_across_the_drain_keep_the_first_verdict_and_the_last_message() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; sleep 0.3; echo openjd_fail: one; echo openjd_fail: two; \
             seq 1 1000; echo openjd_fail: three; exit 3",
            marker.display()
        )),
    )
    .health(stdout_check(3))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(4500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    let exit = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    assert_eq!(
        (health, exit.fail_message.as_deref()),
        (
            ServiceHealth::Failed {
                message: "one".into()
            },
            Some("three")
        )
    );
}

/// `onRun` and `onHealthCheck` run at the same time and share one redaction
/// set (How Jobs Are Run "Stdout/Stderr Messages": a registered value is
/// redacted "in any future lines"). `onRun` registers `runsecret123` and
/// the first check invocation registers `checksecret456`; later invocations
/// print both, and so does `onRun` once the second invocation has run.
/// Neither value reaches the log.
#[tokio::test]
async fn a_value_one_concurrent_action_registers_is_redacted_from_the_other() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let marker = root.path().join("registered");
    let counter = root.path().join("counter.txt");
    let (m, c) = (marker.display(), counter.display());
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_redacted_env: X=runsecret123; touch '{m}'; \
             while [ \"$(cat '{c}' 2>/dev/null || echo 0)\" -lt 2 ]; do sleep 0.05; done; \
             sleep 0.3; echo \"run sees checksecret456\"; sleep 60"
        )),
    )
    .health(command_health_check(1, 3))
    .on_health_check(sh(&format!(
        "n=$(cat '{c}' 2>/dev/null || echo 0); n=$((n+1)); \
         if [ $n -eq 1 ]; then \
           while [ ! -f '{m}' ]; do sleep 0.05; done; sleep 0.3; \
           echo openjd_redacted_env: Y=checksecret456; \
         else \
           echo \"check sees runsecret123\"; echo \"again checksecret456\"; \
         fi; echo $n > '{c}'"
    )))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    tokio::time::timeout(Duration::from_secs(20), async {
        while read_counter(&counter) < 3 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("three check invocations ran");
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(
            bodies.contains(&"[onHealthCheck] check sees ********"),
            "{bodies:?}"
        );
        assert!(
            bodies.contains(&"[onHealthCheck] again ********"),
            "{bodies:?}"
        );
        assert!(bodies.contains(&"run sees ********"), "{bodies:?}");
        assert!(
            !bodies
                .iter()
                .any(|b| b.contains("runsecret123") || b.contains("checksecret456")),
            "{bodies:?}"
        );
    });
}

// ────────────────────────────────────────────────────────────────────
// Invariant D: lines the run has read are applied before a timer decides
// ────────────────────────────────────────────────────────────────────

/// A STDOUT ready line printed 0.3 s after launch, but read only in the
/// same poll as the 3 s ready deadline (the runtime is blocked from just
/// after the launch until past the deadline), makes the instance READY: it
/// came before the deadline.
#[tokio::test]
async fn a_ready_line_read_with_the_ready_deadline_makes_it_ready() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; sleep 0.3; echo openjd_service_ready: up; sleep 60",
            marker.display()
        )),
    )
    .health(stdout_check(3))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(4500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    ss.end().await.unwrap();
    assert_eq!(
        health,
        ServiceHealth::Ready {
            message: Some("up".into()),
            failed_probes: 0
        }
    );
}

/// Likewise an `openjd_fail` line read in the same poll as the ready
/// deadline: the instance reported a failure before the deadline, so it is
/// Failed with that message, not TimedOut.
#[tokio::test]
async fn a_fail_line_read_with_the_ready_deadline_is_a_reported_failure() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; sleep 0.3; echo openjd_fail: broke; sleep 60",
            marker.display()
        )),
    )
    .health(stdout_check(3))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(4500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit())
        .await
        .expect("onRun exited")
        .unwrap();
    ss.end().await.unwrap();
    assert_eq!(
        (health, exit.reported_failure.as_deref()),
        (
            ServiceHealth::Failed {
                message: "broke".into()
            },
            Some("broke")
        )
    );
}

/// After READY (STDOUT, heartbeat every 3 s, threshold 1), a heartbeat line
/// printed 0.8 s after READY but read only in the same poll as the
/// heartbeat deadline (the runtime is blocked from 0.5 s to 5 s) is a
/// successful probe: the instance stays READY.
#[tokio::test]
async fn a_heartbeat_read_with_the_heartbeat_deadline_is_a_successful_probe() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("ready");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_service_ready: up; sleep 0.5; touch '{}'; sleep 0.3; \
             echo openjd_service_ready: beat; sleep 60",
            marker.display()
        )),
    )
    .health(stdout_heartbeat_check(3, 1))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    assert!(health.is_ready(), "{health:?}");
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(4500));
    });
    blocker.await.unwrap();
    // Let the driver run the poll that finds the line and the deadline.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let health = ss.health();
    ss.end().await.unwrap();
    assert_eq!(
        health,
        Some(ServiceHealth::Ready {
            message: Some("up".into()),
            failed_probes: 0
        })
    );
}

// ────────────────────────────────────────────────────────────────────
// Invariant E: once the end is decided, nothing later decides the instance
// ────────────────────────────────────────────────────────────────────

/// A STDOUT heartbeat check (1 s, threshold 1) whose onRun goes quiet after
/// READY: once the end is decided, no missed heartbeat makes it UNHEALTHY
/// and onRun is not canceled; it runs until the caller ends it.
#[tokio::test]
async fn no_heartbeat_verdict_applies_after_the_end_is_decided() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_heartbeat_check(1, 1))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    assert!(!ss.end_is_decided());
    ss.decide_end();
    assert!(ss.end_is_decided());
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (health, exited) = (ss.health(), ss.run_exit());
    ss.end().await.unwrap();
    assert!(
        matches!(health, Some(ServiceHealth::Ready { .. })),
        "{health:?}"
    );
    assert_eq!(exited, None);
    let exit = ss.run_exit().expect("ended");
    assert_eq!((exit.canceled, exit.unhealthy), (true, None));
}

/// A COMMAND check (every 1 s after READY, threshold 1) whose second
/// invocation takes 1.5 s, then records that it ran to its end and fails:
/// the end is decided while it is in flight, so it is canceled (it never
/// reaches its end) and its result discarded, no invocation starts after
/// it, and the instance stays READY.
#[tokio::test]
async fn the_health_check_stops_when_the_end_is_decided() {
    let root = TempDir::new().unwrap();
    let counter = root.path().join("counter.txt");
    let ended = root.path().join("ended");
    let (c, e) = (counter.display(), ended.display());
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_health_check(1, 1))
        .on_health_check(sh(&format!(
            "n=$(cat '{c}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{c}'; \
             [ $n -eq 1 ] && exit 0; sleep 1.5; touch '{e}'; exit 1"
        )))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    tokio::time::timeout(Duration::from_secs(20), async {
        while read_counter(&counter) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second invocation started");
    ss.decide_end();
    tokio::time::sleep(Duration::from_millis(3000)).await;
    let (health, exited, invocations) = (ss.health(), ss.run_exit(), read_counter(&counter));
    let invocation_ran_to_its_end = ended.exists();
    ss.end().await.unwrap();
    assert!(
        matches!(health, Some(ServiceHealth::Ready { .. })),
        "{health:?}"
    );
    assert_eq!(
        (exited, invocations, invocation_ran_to_its_end),
        (None, 2, false)
    );
}

/// `ServiceSessionConfig::decide_end_on`: canceling the caller's token
/// decides the end, as `decide_end` does (a missed heartbeat no longer makes
/// the instance UNHEALTHY); `decide_end` on another Session leaves the
/// caller's token alone.
#[tokio::test]
async fn canceling_the_decide_end_on_token_decides_the_end() {
    let root = TempDir::new().unwrap();
    let token = tokio_util::sync::CancellationToken::new();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_heartbeat_check(1, 1))
    .build();
    let mut config = ServiceSessionConfig {
        session: session_config(&root, "svc-test:decide-on"),
        service: service.clone(),
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", free_port())]),
        in_scope_endpoints: vec![],
        decide_end_on: Some(token.clone()),
        action_check: None,
    };
    let mut ss = ServiceSession::with_config(config).unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    assert!(!ss.end_is_decided());
    token.cancel();
    assert!(ss.end_is_decided());
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let health = ss.health();
    ss.end().await.unwrap();
    assert!(
        matches!(health, Some(ServiceHealth::Ready { .. })),
        "{health:?}"
    );

    let other_root = TempDir::new().unwrap();
    let other_token = tokio_util::sync::CancellationToken::new();
    config = ServiceSessionConfig {
        session: session_config(&other_root, "svc-test:decide-on-2"),
        service,
        environments: vec![],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", free_port())]),
        in_scope_endpoints: vec![],
        decide_end_on: Some(other_token.clone()),
        action_check: None,
    };
    let other = ServiceSession::with_config(config).unwrap();
    other.decide_end();
    assert!(other.end_is_decided() && !other_token.is_cancelled());
    let mut other = other;
    other.end().await.unwrap();
}

/// Before READY: once the end is decided, the 1 s ready deadline does not
/// time the instance out, and a ready line printed after it does not make
/// it READY.
#[tokio::test]
async fn the_ready_deadline_does_not_apply_after_the_end_is_decided() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("sleep 1.5; echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_check(1))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    ss.enter().await.unwrap();
    ss.launch().await.unwrap();
    ss.decide_end();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (health, exited) = (ss.health(), ss.run_exit());
    ss.end().await.unwrap();
    assert_eq!((health, exited), (Some(ServiceHealth::Pending), None));
}

/// onRun's own `timeout` (2 s) does not fire once the end is decided: the
/// process runs until the caller ends the Session.
#[tokio::test]
async fn the_on_run_timeout_does_not_fire_after_the_end_is_decided() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_timeout("echo openjd_service_ready: up; sleep 60", 2),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.decide_end();
    tokio::time::sleep(Duration::from_millis(3000)).await;
    let exited = ss.run_exit();
    ss.end().await.unwrap();
    assert_eq!(exited, None);
    let exit = ss.run_exit().expect("ended");
    assert_eq!((exit.state, exit.canceled), (ActionState::Canceled, true));
}

/// An `openjd_fail` line printed after the end is decided only sets the
/// fail message: the instance is not Failed and onRun is not canceled.
#[tokio::test]
async fn a_fail_line_after_the_end_is_decided_is_a_message_only() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("decided");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_service_ready: up; while [ ! -f '{}' ]; do sleep 0.05; done; \
             echo openjd_fail: late; sleep 60",
            marker.display()
        )),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.decide_end();
    std::fs::write(&marker, "").unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let (health, exited) = (ss.health(), ss.run_exit());
    ss.end().await.unwrap();
    assert!(
        matches!(health, Some(ServiceHealth::Ready { .. })),
        "{health:?}"
    );
    assert_eq!(exited, None);
    let exit = ss.run_exit().expect("ended");
    assert_eq!(
        (exit.reported_failure, exit.fail_message.as_deref()),
        (None, Some("late"))
    );
}

/// `end()` decides the end before it cancels onRun: an onRun that stops its
/// heartbeats (1 s, threshold 1) on SIGTERM and exits 2.5 s later is not
/// made UNHEALTHY during its cancelation.
#[tokio::test]
async fn end_stops_the_health_check_before_canceling_on_run() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            "trap 'stop=1' TERM; echo openjd_service_ready: up; \
             while [ -z \"$stop\" ]; do echo openjd_service_ready: beat; sleep 0.3; done; \
             sleep 2.5; exit 0",
            10,
        ),
    )
    .health(stdout_heartbeat_check(1, 1))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        matches!(ss.health(), Some(ServiceHealth::Ready { .. })),
        "{:?}",
        ss.health()
    );
    tokio::time::timeout(Duration::from_secs(20), ss.end())
        .await
        .expect("ended")
        .unwrap();
    let exit = ss.run_exit().expect("ended");
    assert_eq!((exit.canceled, exit.unhealthy), (true, None));
    assert!(
        matches!(ss.health(), Some(ServiceHealth::Ready { .. })),
        "{:?}",
        ss.health()
    );
}

/// The end decision cannot be undone: `launch()` after it is refused, and
/// the state is unchanged.
#[tokio::test]
async fn launch_after_the_end_is_decided_is_refused() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(stdout_check(300))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    ss.enter().await.unwrap();
    ss.decide_end();
    let err = ss.launch().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "Service 'svc': the end of its Service Session has been decided; onRun is not launched \
         again"
    );
    assert_eq!(
        (ss.state(), ss.launch_count()),
        (ServiceSessionState::Entered, 0)
    );
    ss.end().await.unwrap();
}

/// Every action of a Service Session shares one redaction set, so a
/// multi-line value `onRun` registers is redacted, in every form its filter
/// holds it (the first and last parts as substrings, the inner line as a
/// whole line), from the actions that run after `onRun` has exited: the
/// Service's `onExit` and an entered Environment's `onExit`. Those actions
/// build the strings with `rev`, so their command lines carry no secret
/// (the log's `Running command` line is not redacted with the Session's
/// values).
#[tokio::test]
async fn a_multi_line_value_on_run_registers_is_redacted_from_later_actions() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(
            "printf '%s\\n' 'openjd_redacted_env: \"M=firstAAA\\nmiddleBBB\\nlastCCC\"'; \
            echo openjd_service_ready: up; sleep 60",
        ),
    )
    .health(stdout_check(300))
    .on_exit(sh(
        "echo BBBelddim | rev; echo 'z CCCtsal y AAAtsrif x' | rev",
    ))
    .build();
    let environment = env(
        "provision",
        None,
        Some(sh(
            "echo BBBelddim | rev; echo 'CCCtsal AAAtsrif vne' | rev",
        )),
    );
    let mut ss = service_session(
        &root,
        service,
        vec![environment],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        assert!(bodies.contains(&"x ******** y ******** z"), "{bodies:?}");
        assert!(bodies.contains(&"env ******** ********"), "{bodies:?}");
        assert_eq!(bodies.iter().filter(|b| **b == "********").count(), 2);
        let clear: Vec<&&str> = bodies
            .iter()
            .filter(|b| {
                ["firstAAA", "middleBBB", "lastCCC"]
                    .iter()
                    .any(|v| b.contains(v))
            })
            .collect();
        assert!(clear.is_empty(), "{clear:?}");
    });
}

/// After the end is decided, an `openjd_fail` line drained after onRun's
/// own exit only sets the fail message: the exit is not a reported failure.
#[tokio::test]
async fn a_fail_line_drained_at_the_exit_after_the_end_is_decided_is_a_message_only() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("decided");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_service_ready: up; while [ ! -f '{}' ]; do sleep 0.05; done; \
             echo openjd_fail: late; exit 3",
            marker.display()
        )),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.decide_end();
    std::fs::write(&marker, "").unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit())
        .await
        .expect("onRun exited")
        .unwrap();
    ss.end().await.unwrap();
    assert_eq!(
        (
            exit.exit_code,
            exit.reported_failure,
            exit.fail_message.as_deref()
        ),
        (Some(3), None, Some("late"))
    );
}

/// The entered Environments' actions share the Service Session's redaction
/// set too: a multi-line value an Environment's `onEnter` registers is
/// redacted, in every form, from `onRun` and the Service's `onExit` (which
/// build the strings with `rev`, so their command lines carry no secret).
#[tokio::test]
async fn a_multi_line_value_an_environment_registers_is_redacted_from_the_service_actions() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let print_parts = "echo BBBvne | rev; echo 'z CCCvne y AAAvne x' | rev";
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "{print_parts}; echo openjd_service_ready: up; sleep 60"
        )),
    )
    .health(stdout_check(300))
    .on_exit(sh(print_parts))
    .build();
    let environment = env(
        "provision",
        Some(sh(
            "printf '%s\\n' 'openjd_redacted_env: \"E=envAAA\\nenvBBB\\nenvCCC\"'",
        )),
        None,
    );
    let mut ss = service_session(
        &root,
        service,
        vec![environment],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.end().await.unwrap();

    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        // onRun and onExit each print both lines.
        assert_eq!(
            bodies
                .iter()
                .filter(|b| **b == "x ******** y ******** z")
                .count(),
            2,
            "{bodies:?}"
        );
        assert_eq!(bodies.iter().filter(|b| **b == "********").count(), 2);
        let clear: Vec<&&str> = bodies
            .iter()
            .filter(|b| ["envAAA", "envBBB", "envCCC"].iter().any(|v| b.contains(v)))
            .collect();
        assert!(clear.is_empty(), "{clear:?}");
    });
}

// ────────────────────────────────────────────────────────────────────
// onRun exits when its process exits (How Jobs Are Run lifecycle
// constraint 10): the post-exit drain and the verdicts due during it
// ────────────────────────────────────────────────────────────────────

/// Whether process `pid` is gone or a zombie.
fn process_gone(pid: &str) -> bool {
    let stat = format!("/proc/{}/stat", pid.trim());
    match std::fs::read_to_string(stat) {
        Ok(s) => {
            s.rsplit(')')
                .next()
                .and_then(|r| r.split_whitespace().next())
                == Some("Z")
        }
        Err(_) => true,
    }
}

/// Wait up to `limit` for `path` to exist.
async fn wait_for_file(path: &std::path::Path, limit: Duration) -> bool {
    let end = std::time::Instant::now() + limit;
    while std::time::Instant::now() < end {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    path.exists()
}

/// `run_process_exit_watch` is `true` from `onRun`'s process's exit, before
/// the exit is published: the leader exits while a descendant floods its
/// output for about 2 s, so the drain is still reading when the watch is
/// `true` and `exit_watch` still carries nothing. Both stay set afterwards,
/// and a relaunch installs a fresh watch that is `false`.
#[tokio::test]
async fn the_process_exit_is_known_before_the_drain_ends() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; if [ -e relaunched ]; then sleep 30; fi; touch relaunched; \
            (i=0; while [ $i -lt 200 ]; do echo flood $i; i=$((i+1)); sleep 0.01; done) & sleep 0.3; exit 4"),
    )
    .health(stdout_check(30))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    assert!(health.is_ready(), "{health:?}");
    let mut exited = ss.run_process_exit_watch().expect("launched");
    let exit_rx = ss.exit_watch().expect("launched");
    tokio::time::timeout(Duration::from_secs(20), exited.wait_for(|e| *e))
        .await
        .expect("the process exit was seen")
        .unwrap();
    assert!(
        exit_rx.borrow().is_none(),
        "the exit was published before the drain ended"
    );
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit())
        .await
        .expect("the exit was published")
        .unwrap();
    assert_eq!(exit.exit_code, Some(4));
    assert!(*ss.run_process_exit_watch().unwrap().borrow());
    ss.launch().await.unwrap();
    assert!(!*ss.run_process_exit_watch().unwrap().borrow());
    ss.end().await.unwrap();
}

/// A READY instance whose leader exits while a descendant it started holds
/// its output open, idle, for 30 s: the exit is published within about a
/// second (the drain ends once the output has been idle for 50 ms), with the
/// leader's exit code, and the descendant, still in onRun's process group,
/// is terminated once the drain ends, because the leader exited on its own.
#[tokio::test]
async fn a_leader_exit_ends_on_run_while_a_descendant_holds_its_output() {
    let root = TempDir::new().unwrap();
    let pid_file = root.path().join("descendant.pid");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_service_ready: up; sleep 30 & echo $! > '{}'; sleep 0.5; exit 4",
            pid_file.display()
        )),
    )
    .health(stdout_check(30))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    let started = std::time::Instant::now();
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit()).await;
    let elapsed = started.elapsed();
    let descendant = std::fs::read_to_string(&pid_file).unwrap_or_default();
    // The kill is sent before the exit is published; give the kernel a
    // moment to deliver it.
    let mut gone = process_gone(&descendant);
    for _ in 0..100 {
        if gone {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        gone = process_gone(&descendant);
    }
    if !gone {
        let _ = std::process::Command::new("kill")
            .arg(descendant.trim())
            .status();
    }
    ss.end().await.unwrap();
    assert!(health.is_ready(), "{health:?}");
    let exit = exit.expect("the exit was published").unwrap();
    assert_eq!(exit.exit_code, Some(4));
    assert!(!exit.canceled, "{exit:?}");
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    assert!(gone, "the descendant {descendant} still runs");
}

/// A ready deadline and a ready line that both come due during the post-exit
/// drain do not decide: the leader exits at once while a descendant floods
/// the output, prints `openjd_service_ready` 1 s in and floods on. The 2 s
/// ready deadline comes due during the drain and is held for the exit, and
/// the ready line, read once the leader has exited, does not make the
/// instance READY. The drain ends at its 5 s bound: ExitedBeforeReady, not
/// READY or TimedOut.
#[tokio::test]
async fn a_ready_line_and_the_deadline_during_the_drain_are_decided_by_the_exit() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("( timeout 1 yes; echo openjd_service_ready: late; exec yes ) & exit 0"),
    )
    .health(stdout_check(2))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let started = std::time::Instant::now();
    let health = tokio::time::timeout(Duration::from_secs(30), ss.start()).await;
    let elapsed = started.elapsed();
    let exit = ss.wait_exit().await;
    ss.end().await.unwrap();
    let health = health.expect("start ended").unwrap();
    assert_eq!(health, ServiceHealth::ExitedBeforeReady);
    assert!(!exit.unwrap().canceled);
    // The 5 s drain bound, with room for a loaded host.
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
}

/// A probe success that comes due during the post-exit drain does not make
/// the instance READY: the leader exits at once while a descendant floods
/// the output (started before the leader exits, so the drain runs to its 5 s
/// bound), and the first `onHealthCheck` invocation succeeds about 1 s in.
/// The exit decides: ExitedBeforeReady.
#[tokio::test]
async fn a_probe_success_during_the_drain_is_decided_by_the_exit() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let counter = root.path().join("invocations.txt");
    let c = counter.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("yes & sleep 0.3; exit 0"))
        .health(command_check(1, 30))
        .on_health_check(sh(&format!("sleep 1; echo x >> {c}; exit 0")))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(30), ss.start()).await;
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    let health = health.expect("start ended").unwrap();
    assert_eq!(health, ServiceHealth::ExitedBeforeReady);
    let invocations = std::fs::read_to_string(&counter).unwrap_or_default();
    assert!(!invocations.is_empty(), "the success never came due");
    testing_logger::validate(|logs| {
        assert!(
            logs.iter().any(|l| {
                l.body
                == "Service 'svc' onRun has exited; its exit decides once its remaining output is \
                    read"
            }),
            "the probe result was not held for the exit"
        );
    });
}

/// An `openjd_fail` line read during the post-exit drain gives the exit's
/// reason and cancels nothing: the leader exits at once while a descendant
/// floods the output and reports a failure 1 s in. The health reads Failed
/// with that message, and the exit was not canceled.
#[tokio::test]
async fn a_fail_line_during_the_drain_gives_the_exit_its_reason() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("( timeout 1 yes; echo openjd_fail: late; exec yes ) & exit 0"),
    )
    .health(stdout_check(30))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(30), ss.start()).await;
    let exit = ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    let health = health.expect("start ended").unwrap();
    assert_eq!(
        health,
        ServiceHealth::Failed {
            message: "late".into()
        }
    );
    assert!(!exit.canceled, "{exit:?}");
    // Not canceled: the line only gave the reason of the leader's exit.
    assert_eq!(exit.state, ActionState::Failed, "{exit:?}");
    assert_eq!(exit.fail_message.as_deref(), Some("late"));
}

/// When the scheduler cancels onRun, its descendants get the cancelation
/// method's grace, not an immediate kill once the leader exits (How Jobs Are
/// Run lifecycle constraint 10: canceling reaches a descendant only as the
/// cancelation method in use says). NOTIFY_THEN_TERMINATE with 3 s: the
/// SIGTERM ends the leader at once; a descendant that holds the output
/// traps it, takes 1 s to shut down, and writes a marker, which it could
/// not do had it been killed when the leader exited.
#[tokio::test]
async fn a_canceled_on_run_s_descendant_gets_the_cancelation_grace() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("graceful");
    let started = root.path().join("trapping");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            &format!(
                "( trap 'sleep 1; echo done > \"{m}\"; exit 0' TERM; touch '{s}'; \
                 while :; do sleep 0.1; done ) & echo openjd_service_ready: up; \
                 while :; do sleep 0.1; done",
                m = marker.display(),
                s = started.display()
            ),
            3,
        ),
    )
    .health(stdout_check(30))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    assert!(wait_for_file(&started, Duration::from_secs(5)).await);
    assert!(ss.cancel_run(None));
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit()).await;
    let graceful = wait_for_file(&marker, Duration::from_secs(4)).await;
    ss.end().await.unwrap();
    assert!(health.is_ready(), "{health:?}");
    assert!(exit.expect("the exit was published").unwrap().canceled);
    assert!(
        graceful,
        "the descendant was killed before its grace ran out"
    );
}

/// A `COMMAND` probe's result is its invocation's process exit (Template
/// Schemas §9.4): an `onHealthCheck` that succeeds while a descendant holds
/// its output open for 30 s makes the instance READY within a few seconds,
/// not once the descendant has closed the output.
#[tokio::test]
async fn a_health_check_invocation_ends_when_its_process_exits() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_check(1, 20))
        .on_health_check(sh("sleep 30 & exit 0"))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    let health = tokio::time::timeout(Duration::from_secs(40), ss.start()).await;
    let elapsed = started.elapsed();
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    let health = health.expect("start ended").unwrap();
    assert!(health.is_ready(), "{health:?}");
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}

/// The end decided during the post-exit drain (invariant E): a verdict
/// held for the exit is never applied, and lines read then are messages
/// only. The leader exits at once while a descendant floods the output;
/// the end is decided 1 s in, and the exit, at the drain's bound, is
/// ExitedBeforeReady with no reported failure.
#[tokio::test]
async fn the_end_decided_during_the_drain_leaves_the_instance_to_its_exit() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("( timeout 2 yes; echo openjd_service_ready: late; echo openjd_fail: late; exec yes ) & exit 0"),
    )
    .health(stdout_check(1))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    ss.enter().await.unwrap();
    ss.launch().await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    ss.decide_end();
    let exit = tokio::time::timeout(Duration::from_secs(30), ss.wait_exit())
        .await
        .expect("onRun exited")
        .unwrap();
    let health = ss.health();
    ss.end().await.unwrap();
    assert_eq!(
        (health, exit.reported_failure),
        (Some(ServiceHealth::ExitedBeforeReady), None)
    );
}

// ────────────────────────────────────────────────────────────────────
// ServiceSessionConfig::action_check: asked before each Action begins
// ────────────────────────────────────────────────────────────────────

/// A Service Session that appends a line to `trace` from each of E1's and
/// E2's onEnter, the Service's onEnter and its onRun, with `check` as its
/// `action_check`.
fn traced_service_session(
    root: &TempDir,
    trace: &std::path::Path,
    check: openjd_sessions::ActionCheck,
) -> ServiceSession {
    let t = trace.display().to_string();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo run >> {t}; echo openjd_service_ready: up; sleep 30"
        )),
    )
    .health(stdout_check(30))
    .on_enter(sh(&format!("echo svc-enter >> {t}")))
    .build();
    let mut config = ServiceSessionConfig {
        session: session_config(root, "svc-test:svc"),
        service,
        environments: vec![
            env("E1", Some(sh(&format!("echo e1 >> {t}"))), None),
            env("E2", Some(sh(&format!("echo e2 >> {t}"))), None),
        ],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", free_port())]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    };
    config.action_check = Some(check);
    ServiceSession::with_config(config).unwrap()
}

/// Every Action the check is asked about, in order, and each refusal stops
/// that Action before it begins: refusing E2 leaves E1 entered and E2,
/// onEnter and onRun not begun; refusing onEnter leaves both Environments
/// entered and onEnter not begun; refusing onRun leaves the Session entered
/// and `launch` failing with onRun not begun. Each error names the Action
/// and the reason.
#[tokio::test]
async fn action_check_is_asked_before_each_action_and_a_refusal_stops_it() {
    use openjd_sessions::ServiceAction;
    for (refuse, expected_trace, expected_error) in [
        (
            ServiceAction::Environment(1),
            vec!["e1"],
            "Environment 'E2' was not entered: no",
        ),
        (
            ServiceAction::OnEnter,
            vec!["e1", "e2"],
            "Service 'svc' onEnter was not begun: no",
        ),
        (
            ServiceAction::OnRun,
            vec!["e1", "e2", "svc-enter"],
            "Service 'svc' onRun was not launched: no",
        ),
    ] {
        let root = TempDir::new().unwrap();
        let trace = root.path().join("trace.txt");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let check: openjd_sessions::ActionCheck = {
            let asked = Arc::clone(&asked);
            Arc::new(move |a| {
                asked.lock().unwrap().push(a);
                if a == refuse {
                    Err("no".into())
                } else {
                    Ok(())
                }
            })
        };
        let mut ss = traced_service_session(&root, &trace, check);
        let result = match ss.enter().await {
            Err(e) => Err(e),
            Ok(()) => ss.launch().await,
        };
        if ss.state() == ServiceSessionState::Running {
            ss.cancel_run(Some(Duration::ZERO));
            let _ = ss.wait_exit().await;
        }
        ss.end().await.unwrap();
        let err = result
            .expect_err("the refused Action failed the call")
            .to_string();
        assert!(err.contains(expected_error), "{refuse:?}: {err}");
        assert_eq!(read_trace(&trace), expected_trace, "{refuse:?}");
        let mut all = vec![
            ServiceAction::Environment(0),
            ServiceAction::Environment(1),
            ServiceAction::OnEnter,
            ServiceAction::OnRun,
        ];
        all.truncate(all.iter().position(|a| *a == refuse).unwrap() + 1);
        assert_eq!(*asked.lock().unwrap(), all, "{refuse:?}");
    }
}

// ────────────────────────────────────────────────────────────────────
// Action timeouts, wrap hook failures, health-check ordering and the
// once-only instance failure (RFC 0009 rules each test names)
// ────────────────────────────────────────────────────────────────────

/// Template Schemas §9.7 item 1: a timeout of `onEnter` is a start failure,
/// as a non-zero exit is. The Service Session is `StartFailed`, and `end()`
/// still runs `onExit`.
#[tokio::test]
async fn an_on_enter_timeout_is_a_start_failure() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 30"))
        .on_enter(sh_timeout(&format!("sleep 5; echo enter-done >> '{t}'"), 1))
        .on_exit(sh(&format!("echo exit >> '{t}'")))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    let started = std::time::Instant::now();
    let err = ss.enter().await.expect_err("onEnter timed out").to_string();
    let elapsed = started.elapsed();
    assert_eq!(err, "Service 'svc' onEnter failed: timed out");
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["exit"]);
}

/// Whether process `pid` is gone or a zombie: from `/proc` on Linux, from
/// `ps` elsewhere (it prints nothing for a process that is gone, and a
/// state starting with `Z` for a zombie).
fn process_ended(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state == "Z"),
            Err(_) => true,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        match std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        {
            Ok(out) => {
                let state = String::from_utf8_lossy(&out.stdout);
                let state = state.trim();
                state.is_empty() || state.starts_with('Z')
            }
            Err(_) => false,
        }
    }
}

/// The process id `path` holds once the action that writes it has started.
fn written_pid(path: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Checks that the action whose process is `pid`, started just now with a
/// timeout of `timeout`, is killed when that timeout passes: the paused
/// clock jumps to 2 s before it, the clock resumes, the process is still
/// running 0.2 s later, and has ended 4 s after the jump. A paused clock
/// moves to the next timer whenever the runtime waits, so the clock runs in
/// real time from the jump on, and the kill is seen in real time.
async fn assert_killed_when_its_timeout_passes(pid: u32, timeout: Duration) {
    tokio::time::pause();
    tokio::time::advance(timeout - Duration::from_secs(2)).await;
    tokio::time::resume();
    let resumed = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !process_ended(pid),
        "killed before {:?}",
        timeout - Duration::from_millis(1800)
    );
    while !process_ended(pid) && resumed.elapsed() < Duration::from_secs(4) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        process_ended(pid),
        "not killed by {:?}",
        timeout + Duration::from_secs(2)
    );
}

/// Template Schemas §9.7 NOTE: an `onExit` without a `timeout` is canceled
/// after 300 seconds (`SERVICE_EXIT_DEFAULT_TIMEOUT`). Once `onExit` has
/// started (it writes its process id), the clock jumps to 2 s before its
/// timeout and the kill is seen in real time
/// (`assert_killed_when_its_timeout_passes`).
#[tokio::test]
async fn an_on_exit_without_a_timeout_is_canceled_after_300_seconds() {
    let root = TempDir::new().unwrap();
    let pid_file = root.path().join("exit.pid");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 60"),
    )
    .health(stdout_check(300))
    .on_exit(sh(&format!(
        "echo $$ > '{}'; exec sleep 20",
        pid_file.display()
    )))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    // end() runs in its own task, so it runs while this task steps the
    // clock; the runtime is never idle, so the clock moves only by the steps.
    let end = tokio::spawn(async move { ss.end().await });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let pid = loop {
        if let Some(pid) = written_pid(&pid_file) {
            break pid;
        }
        assert!(std::time::Instant::now() < deadline, "onExit did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_killed_when_its_timeout_passes(pid, Duration::from_secs(300)).await;
    let err = end
        .await
        .unwrap()
        .expect_err("onExit timed out")
        .to_string();
    assert_eq!(err, "Service 'svc' onExit failed: timed out");
}

/// Template Schemas §9.4 item 1, `COMMAND`: an `onHealthCheck` without a
/// `timeout` is canceled after 30 seconds
/// (`SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT`), and the invocation is one
/// failed probe. The first invocation succeeds (READY); the next, a second
/// later, writes its process id and hangs. The clock then jumps to 2 s
/// before its timeout and the kill is seen in real time
/// (`assert_killed_when_its_timeout_passes`); with threshold 1 the instance
/// is UNHEALTHY.
#[tokio::test]
async fn an_on_health_check_without_a_timeout_is_canceled_after_30_seconds() {
    let root = TempDir::new().unwrap();
    let pid_file = root.path().join("check.pid");
    let p = pid_file.display().to_string();
    let marker = root.path().join("probed");
    let m = marker.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_health_check(1, 1))
        .on_health_check(sh(&format!(
            "if [ -e '{m}' ]; then echo $$ > '{p}'; exec sleep 20; fi; touch '{m}'"
        )))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let pid = loop {
        if let Some(pid) = written_pid(&pid_file) {
            break pid;
        }
        assert!(std::time::Instant::now() < deadline, "no second invocation");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_killed_when_its_timeout_passes(pid, Duration::from_secs(30)).await;
    let mut health = ss.health_watch().unwrap();
    let unhealthy = tokio::time::timeout(
        Duration::from_secs(20),
        health.wait_for(|h| matches!(h, ServiceHealth::Unhealthy(_))),
    )
    .await
    .map(|h| h.unwrap().clone());
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    assert_eq!(
        unhealthy.ok(),
        Some(ServiceHealth::Unhealthy(ServiceUnhealthy {
            failed_probes: 1,
            failure_threshold: 1,
            last_failure: "onHealthCheck exceeded its timeout".into(),
        }))
    );
}

/// Template Schemas §4.3 WRAP_ACTIONS constraint 6: a failed
/// `onWrapService*` hook has the effect the wrapped action's failure would
/// have. Each case wraps one action with a hook that exits 1 and does not
/// run it.
#[tokio::test]
async fn a_failed_wrap_service_hook_fails_as_the_action_it_replaces() {
    let failing = |trace: &str, tag: &str| sh(&format!("echo {tag} >> '{trace}'; exit 1"));

    // onWrapServiceEnter: a start failure.
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let wrapper = service_wrap_env(
        "Wrapper",
        [Some(failing(&t, "hook-enter")), None, None, None],
    );
    let service = ServiceBuilder::new("svc", &["main", "metrics"], sh("sleep 30"))
        .on_enter(sh(&format!("echo svc-enter >> '{t}'")))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints("svc", &[("main", 5), ("metrics", 6)]),
        vec![],
    );
    let err = ss.enter().await.expect_err("start failure").to_string();
    assert_eq!(err, "Service 'svc' onEnter failed: exit code: 1");
    assert_eq!(ss.state(), ServiceSessionState::StartFailed);
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["hook-enter"]);

    // onWrapServiceRun: onRun exited before READY.
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let wrapper = service_wrap_env("Wrapper", [None, Some(failing(&t, "hook-run")), None, None]);
    let service = ServiceBuilder::new(
        "svc",
        &["main", "metrics"],
        sh(&format!(
            "echo svc-run >> '{t}'; echo openjd_service_ready: up; sleep 30"
        )),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints("svc", &[("main", 5), ("metrics", 6)]),
        vec![],
    );
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::ExitedBeforeReady);
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.exit_code, Some(1), "{exit:?}");
    ss.end().await.unwrap();
    assert_eq!(read_trace(&trace), vec!["hook-run"]);

    // onWrapServiceHealthCheck: each invocation is a failed probe, so the
    // instance never becomes READY and the readiness timeout passes.
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let wrapper = service_wrap_env(
        "Wrapper",
        [None, None, Some(failing(&t, "hook-check")), None],
    );
    let service = ServiceBuilder::new("svc", &["main", "metrics"], sh("sleep 30"))
        .health(command_check(1, 3))
        .on_health_check(sh(&format!("echo svc-check >> '{t}'")))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints("svc", &[("main", 5), ("metrics", 6)]),
        vec![],
    );
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::TimedOut);
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    let probes = read_trace(&trace);
    assert!(!probes.is_empty(), "no probe ran");
    assert!(probes.iter().all(|l| l == "hook-check"), "{probes:?}");

    // onWrapServiceExit: an onExit failure.
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let wrapper = service_wrap_env(
        "Wrapper",
        [None, None, None, Some(failing(&t, "hook-exit"))],
    );
    let service = ServiceBuilder::new(
        "svc",
        &["main", "metrics"],
        sh("echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .on_exit(sh(&format!("echo svc-exit >> '{t}'")))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![wrapper],
        endpoints("svc", &[("main", 5), ("metrics", 6)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    let err = ss.end().await.expect_err("onExit failure").to_string();
    assert_eq!(err, "Service 'svc' onExit failed: exit code: 1");
    assert_eq!(read_trace(&trace), vec!["hook-exit"]);
}

/// Template Schemas §9.7.1 rule 4: invocations of `onHealthCheck` never
/// overlap one another and never run while `onEnter` or `onExit` runs.
/// Each action writes a begin and an end line; an invocation (1 s, longer
/// than the 1 s readiness interval would allow if intervals were measured
/// from its start) fails three times, then succeeds, and is probed every
/// second after READY. `end()` begins while an invocation is in flight and
/// cancels it; the invocation ends 0.5 s after the notice. The trace is the
/// actions in turn, each begin followed by its own end.
#[tokio::test]
async fn health_check_invocations_never_overlap_each_other_or_on_enter_or_on_exit() {
    let root = TempDir::new().unwrap();
    let trace = root.path().join("trace.txt");
    let t = trace.display().to_string();
    let count = root.path().join("count");
    let c = count.display().to_string();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(command_health_check(1, 100))
        .on_enter(sh(&format!(
            "echo enter-begin >> '{t}'; sleep 1; echo enter-end >> '{t}'"
        )))
        .on_health_check(sh_ntt(
            &format!(
                "trap 'sleep 0.5; echo check-end >> \"{t}\"; exit 1' TERM; \
                 echo check-begin >> '{t}'; \
                 n=$(cat '{c}' 2>/dev/null || echo 0); echo $((n + 1)) > '{c}'; \
                 sleep 1 & wait; trap '' TERM; echo check-end >> '{t}'; [ \"$n\" -ge 3 ]"
            ),
            5,
        ))
        .on_exit(sh(&format!(
            "echo exit-begin >> '{t}'; sleep 1; echo exit-end >> '{t}'"
        )))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    // A few probes after READY, the last one in flight when end() begins.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let lines = read_trace(&trace);
        let begun = lines.iter().filter(|l| *l == "check-begin").count();
        if (begun >= 7 && lines.last().map(String::as_str) == Some("check-begin"))
            || std::time::Instant::now() > deadline
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ss.end().await.unwrap();
    let trace = read_trace(&trace);
    assert!(
        trace.iter().filter(|l| *l == "check-begin").count() >= 7,
        "{trace:?}"
    );
    // The actions in turn: onEnter, then the invocations, then onExit.
    assert_eq!(trace[..2], ["enter-begin", "enter-end"], "{trace:?}");
    assert_eq!(
        trace[trace.len() - 2..],
        ["exit-begin", "exit-end"],
        "{trace:?}"
    );
    for pair in trace[2..trace.len() - 2].chunks(2) {
        assert_eq!(pair, ["check-begin", "check-end"], "{trace:?}");
    }
}

/// How Jobs Are Run "Service failure and restart": an instance fails at
/// most once. Once a missed heartbeat has made it UNHEALTHY and onRun is
/// canceled, the `openjd_fail` line its notice handler prints is a message
/// only: the exit carries the UNHEALTHY verdict and no reported failure,
/// and the health stays UNHEALTHY.
#[tokio::test]
async fn an_unhealthy_instance_fails_once_and_a_later_fail_line_is_a_message() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh_ntt(
            "trap 'echo openjd_fail: late; exit 3' TERM; \
             echo openjd_service_ready: up; while :; do sleep 0.1; done",
            10,
        ),
    )
    .health(stdout_heartbeat_check(1, 1))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit())
        .await
        .expect("onRun exited")
        .unwrap();
    let health = ss.health();
    ss.end().await.unwrap();
    assert!(exit.unhealthy.is_some(), "{exit:?}");
    assert_eq!(exit.exit_code, Some(3), "{exit:?}");
    assert_eq!(exit.reported_failure, None, "{exit:?}");
    assert_eq!(exit.fail_message.as_deref(), Some("late"));
    assert!(
        matches!(health, Some(ServiceHealth::Unhealthy(_))),
        "{health:?}"
    );
}

/// Lifecycle constraint 10's drain (invariant H): once onRun's process has
/// exited, a ready line read with the rest of its output does not make the
/// instance READY. The runtime (current-thread) is blocked from just after
/// the launch until onRun has printed its ready line and exited, so the
/// driver finds both waiting; the exit decides first and the line is read
/// in the drain, so the instance exited before READY.
#[tokio::test]
async fn a_ready_line_read_in_the_drain_after_the_exit_does_not_make_ready() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("launched");
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "touch '{}'; sleep 0.3; echo openjd_service_ready: up; exit 3",
            marker.display()
        )),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let blocker = tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::thread::sleep(Duration::from_millis(2000));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    blocker.await.unwrap();
    assert_eq!(health, ServiceHealth::ExitedBeforeReady);
    let exit = ss.wait_exit().await.unwrap();
    assert_eq!(exit.exit_code, Some(3));
    ss.end().await.unwrap();
}

/// Template Schemas §9.4 item 1, `TCP_CONNECT`: a probe whose connections
/// have not all succeeded within `readinessIntervalSeconds` of its start
/// (before READY) is abandoned and fails, and the next starts an interval
/// after it ends. The probed port's listener has a full backlog and never
/// accepts, so each connection hangs. With interval 4 s and ready timeout
/// 14 s the probes run over 0–4 s and 8–12 s: two fail before the timeout.
/// A bound of 1 s per connection would give three (ending at 1, 6 and 11 s).
/// Each count is 2 s from its edge, so load does not move it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tcp_probe_is_abandoned_after_the_phases_interval() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    let listener = socket.listen(0).unwrap();
    // Fill the backlog: connect until a connection no longer completes.
    let mut held = Vec::new();
    for _ in 0..8 {
        match tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        {
            Ok(Ok(stream)) => held.push(stream),
            _ => break,
        }
    }
    assert!(held.len() < 8, "the backlog did not fill");
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(ServiceHealthCheck::TcpConnect {
            ports: vec!["main".into()],
            readiness_interval_seconds: 4,
            readiness_timeout_seconds: 14,
            health_interval_seconds: 30,
            failure_threshold: 3,
        })
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::TimedOut);
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    drop((listener, held));
    testing_logger::validate(|logs| {
        let failed = logs
            .iter()
            .filter(|l| l.body.starts_with("Service 'svc' is not yet READY: "))
            .count();
        assert_eq!(
            failed,
            2,
            "{:?}",
            logs.iter().map(|l| &l.body).collect::<Vec<_>>()
        );
    });
}

/// A listening port whose accept queue is full, so that a further
/// connection to it hangs (Linux drops its SYN), with the connections that
/// fill it.
#[cfg(target_os = "linux")]
async fn full_backlog_listener() -> (tokio::net::TcpListener, u16, Vec<tokio::net::TcpStream>) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    let listener = socket.listen(0).unwrap();
    let mut held = Vec::new();
    for _ in 0..8 {
        match tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        {
            Ok(Ok(stream)) => held.push(stream),
            _ => break,
        }
    }
    assert!(held.len() < 8, "the backlog did not fill");
    (listener, port, held)
}

/// Template Schemas §9.4 item 1, `TCP_CONNECT` with several ports: the
/// phase's interval bounds the probe as a whole, whatever the number of
/// ports. Six probed ports hang; with interval 4 s and ready timeout 14 s
/// the probes run over 0–4 s and 8–12 s, so two fail before the timeout,
/// each naming the first port. A bound of 1 s per connection would end the
/// probes at 1, 6 and 11 s, so three would fail. Each count is 2 s from its
/// edge, so load does not move it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tcp_probe_of_several_hanging_ports_is_abandoned_after_the_phases_interval() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
    let mut listeners = Vec::new();
    for _ in NAMES {
        listeners.push(full_backlog_listener().await);
    }
    let ports: Vec<(&str, u16)> = NAMES
        .iter()
        .copied()
        .zip(listeners.iter().map(|l| l.1))
        .collect();
    let service = ServiceBuilder::new("svc", &NAMES, sh("sleep 60"))
        .health(ServiceHealthCheck::TcpConnect {
            ports: NAMES.iter().map(|n| n.to_string()).collect(),
            readiness_interval_seconds: 4,
            readiness_timeout_seconds: 14,
            health_interval_seconds: 30,
            failure_threshold: 3,
        })
        .build();
    let mut ss = service_session(&root, service, vec![], endpoints("svc", &ports), vec![]);
    assert_eq!(ss.start().await.unwrap(), ServiceHealth::TimedOut);
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    let a_port = ports[0].1;
    drop(listeners);
    testing_logger::validate(|logs| {
        let expected = format!(
            "Service 'svc' is not yet READY: TCP connect to port 'a' (127.0.0.1:{a_port}) did not succeed within 4s"
        );
        let failed: Vec<&str> = logs
            .iter()
            .map(|l| l.body.as_str())
            .filter(|b| b.starts_with("Service 'svc' is not yet READY: "))
            .collect();
        assert_eq!(failed, vec![expected.as_str(); 2]);
    });
}

/// Template Schemas §9.4 item 1, `TCP_CONNECT` after READY: a health probe
/// is bounded by `healthIntervalSeconds`, not by the readiness interval. The
/// listener never accepts and its accept queue holds the first probe's
/// connection, so the first probe passes and every later one hangs. With
/// `healthIntervalSeconds` 2 and `failureThreshold` 2 the health probes run
/// over 2–4 s and 6–8 s, each failing as abandoned after 2 s.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tcp_health_probe_is_abandoned_after_the_health_interval() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    let listener = socket.listen(0).unwrap();
    // Make sure the accept queue is full. The first probe's connection,
    // which the listener never accepts, may fill it already.
    let mut held = Vec::new();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(ServiceHealthCheck::TcpConnect {
            ports: vec!["main".into()],
            readiness_interval_seconds: 1,
            readiness_timeout_seconds: 10,
            health_interval_seconds: 2,
            failure_threshold: 2,
        })
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    for _ in 0..8 {
        match tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        {
            Ok(Ok(stream)) => held.push(stream),
            _ => break,
        }
    }
    assert!(held.len() < 8, "the backlog did not fill");
    let started = std::time::Instant::now();
    let exit = tokio::time::timeout(Duration::from_secs(30), ss.wait_exit())
        .await
        .expect("UNHEALTHY within 30 s")
        .unwrap();
    let elapsed = started.elapsed();
    let detail = format!("TCP connect to port 'main' (127.0.0.1:{port}) did not succeed within 2s");
    assert_eq!(
        exit.unhealthy,
        Some(ServiceUnhealthy {
            failed_probes: 2,
            failure_threshold: 2,
            last_failure: detail.clone(),
        })
    );
    // From here: the rest of the 2 s pause after READY, then two probes of
    // 2 s with a 2 s pause between them, less the up to 300 ms the filling
    // took.
    assert!(elapsed >= Duration::from_millis(5000), "{elapsed:?}");
    ss.end().await.unwrap();
    drop((listener, held));
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        let first = format!("Service 'svc' health probe failed (1 of 2): {detail}");
        assert!(bodies.contains(&first.as_str()), "{bodies:?}");
    });
}

/// Invariant H with a `TCP_CONNECT` probe in flight: the probe is bounded by
/// its phase's interval (30 s here), and the exit does not wait for it. onRun
/// exits after 0.5 s while the probe's connection hangs, and the exit decides
/// within the drain's bound.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tcp_probe_in_flight_at_the_exit_does_not_delay_it() {
    let root = TempDir::new().unwrap();
    let (listener, port, held) = full_backlog_listener().await;
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 0.5; exit 3"))
        .health(ServiceHealthCheck::TcpConnect {
            ports: vec!["main".into()],
            readiness_interval_seconds: 30,
            readiness_timeout_seconds: 60,
            health_interval_seconds: 30,
            failure_threshold: 3,
        })
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );
    let started = std::time::Instant::now();
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    assert_eq!(health, ServiceHealth::ExitedBeforeReady);
    let exit = tokio::time::timeout(Duration::from_secs(20), ss.wait_exit())
        .await
        .expect("the exit was published")
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(exit.exit_code, Some(3));
    assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
    ss.end().await.unwrap();
    drop((listener, held));
}

/// Template Schemas §9.4 item 4: `readinessTimeoutSeconds` runs while a
/// probe is in progress. A `TCP_CONNECT` probe bounded by a 30 s interval
/// hangs, and the 2 s ready timeout passes during it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_ready_deadline_passes_while_a_tcp_probe_is_in_flight() {
    let root = TempDir::new().unwrap();
    let (listener, port, held) = full_backlog_listener().await;
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 60"))
        .health(ServiceHealthCheck::TcpConnect {
            ports: vec!["main".into()],
            readiness_interval_seconds: 30,
            readiness_timeout_seconds: 2,
            health_interval_seconds: 30,
            failure_threshold: 3,
        })
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", port)]),
        vec![],
    );
    let started = std::time::Instant::now();
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(health, ServiceHealth::TimedOut);
    assert!(elapsed >= Duration::from_secs(2), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
    drop((listener, held));
}

/// A Service Session follows its inner Session's `retain_working_dir` rule
/// on every end: with it set, `end()` and a drop without `end()` both keep
/// the working directory, the embedded files directory and the files in
/// them; without it, both remove the working directory.
#[tokio::test]
async fn retain_working_dir_holds_on_every_end() {
    for retain in [true, false] {
        for call_end in [true, false] {
            let case = format!("retain={retain} end={call_end}");
            let root = TempDir::new().unwrap();
            let service = ServiceBuilder::new("svc", &["main"], sh("exit 0"))
                .health(stdout_check(300))
                .build();
            let mut session = session_config(&root, "svc-test:retain");
            session.retain_working_dir = retain;
            let mut ss = ServiceSession::with_config(ServiceSessionConfig {
                session,
                service,
                environments: vec![],
                environment_profiles: vec![],
                environment_parameters: vec![],
                endpoints: endpoints("svc", &[("main", 5)]),
                in_scope_endpoints: vec![],
                decide_end_on: None,
                action_check: None,
            })
            .unwrap();
            let working_dir = ss.session().working_directory().to_path_buf();
            let files_dir = ss.session().files_directory().to_path_buf();
            std::fs::write(working_dir.join("marker.txt"), "w").unwrap();
            std::fs::write(files_dir.join("embedded.txt"), "f").unwrap();
            if call_end {
                ss.end().await.unwrap();
                assert_eq!(ss.state(), ServiceSessionState::Ended, "{case}");
            }
            drop(ss);

            if retain {
                assert_eq!(
                    std::fs::read_to_string(working_dir.join("marker.txt")).ok(),
                    Some("w".to_string()),
                    "{case}: working directory or its file removed"
                );
                assert_eq!(
                    std::fs::read_to_string(files_dir.join("embedded.txt")).ok(),
                    Some("f".to_string()),
                    "{case}: embedded files directory or its file removed"
                );
            } else {
                assert!(!working_dir.exists(), "{case}: working directory kept");
            }
        }
    }
}

/// An Environment whose daemon (RFC 0014) runs `daemon` with a `STDOUT`
/// health check and no restarts.
fn daemon_env(name: &str, daemon: &str) -> Environment {
    let mut e = env(name, None, None);
    e.script.as_mut().unwrap().actions.on_daemon_run = Some(sh(daemon));
    e.health_check = Some(serde_json::from_value(serde_json::json!({ "type": "STDOUT" })).unwrap());
    e
}

/// ENV_PARAMS with RFC 0014: an Environment a Service Session enters with
/// its `environment_parameters` reads its own `Env.Param.*` /
/// `Env.RawParam.*` in onEnter, in a variable beside `Env.Port.*`, in its
/// onDaemonRun and in its onDaemonHealthCheck, as in a Task Session.
#[tokio::test]
async fn a_daemon_environment_of_a_service_session_reads_its_parameter_values() {
    let root = TempDir::new().unwrap();
    let mut helper = daemon_env(
        "Helper",
        "echo \"run {{Env.Param.Mode}} {{Env.RawParam.Mode}} $HELPER_ADDR\" >> record.txt; sleep 600",
    );
    helper.script.as_mut().unwrap().actions.on_enter =
        Some(sh("echo enter {{Env.Param.Mode}} >> record.txt"));
    helper
        .script
        .as_mut()
        .unwrap()
        .actions
        .on_daemon_health_check = Some(sh(
        "echo check {{Env.Param.Mode}} >> record.txt; grep -q '^run' record.txt",
    ));
    helper.health_check = Some(
        serde_json::from_value(
            serde_json::json!({ "type": "COMMAND", "readinessIntervalSeconds": 1 }),
        )
        .unwrap(),
    );
    helper.ports = Some(serde_json::from_value(serde_json::json!([{ "name": "main" }])).unwrap());
    helper.variables = env_with_vars(
        "unused",
        &[("HELPER_ADDR", "{{Env.Param.Mode}}:{{Env.Port.main}}")],
    )
    .variables;
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:daemon-env-params"),
        service,
        environments: vec![helper],
        environment_profiles: vec![],
        environment_parameters: vec![Some(openjd_model::job::EnvironmentParameterValues {
            document: openjd_model::job::Document::JobTemplate,
            environment: "Helper".to_string(),
            values: SerializedSymbolTable::from_value(serde_json::json!([
                {"name": "Mode", "type": "string", "value": "svc-mode"}
            ])),
        })],
        endpoints: endpoints("svc", &[("main", free_port())]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    let wd = ss.session().working_directory().to_path_buf();
    let record = std::fs::read_to_string(wd.join("record.txt")).unwrap();
    let lines: Vec<&str> = record.lines().collect();
    assert_eq!(lines.first(), Some(&"enter svc-mode"), "{record}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("run svc-mode svc-mode svc-mode:")),
        "{record}"
    );
    assert!(lines.contains(&"check svc-mode"), "{record}");
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
}

/// RFC 0014 (§4.6 items 2 and 11) with invariant W: the `action_check` for
/// an Environment is asked just before its entry begins, after the daemon of
/// an Environment entered before it is READY, as for onEnter and onRun, so a
/// Service that fails during that wait is still refused.
#[tokio::test]
async fn action_check_for_an_environment_follows_the_daemon_wait() {
    use openjd_sessions::ServiceAction;
    let root = TempDir::new().unwrap();
    let marker = root.path().join("daemon-ready");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let check: openjd_sessions::ActionCheck = {
        let seen = Arc::clone(&seen);
        let marker = marker.clone();
        Arc::new(move |a| {
            seen.lock().unwrap().push((a, marker.exists()));
            Ok(())
        })
    };
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:check-after-daemon"),
        service,
        environments: vec![
            daemon_env(
                "Helper",
                &format!(
                    "sleep 1; touch '{}'; echo 'openjd_service_ready: helping'; sleep 600",
                    marker.display()
                ),
            ),
            env("After", None, None),
        ],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", free_port())]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: Some(check),
    })
    .unwrap();
    assert!(ss.start().await.unwrap().is_ready());
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            (ServiceAction::Environment(0), false),
            (ServiceAction::Environment(1), true),
            (ServiceAction::OnRun, true),
        ]
    );
}

/// RFC 0014 (Template Schemas §4.6 item 11): the Service's onEnter waits for
/// the daemon of an Environment the Service Session entered to be READY.
#[tokio::test]
async fn service_on_enter_waits_for_a_daemon() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .on_enter(sh(
        "test -e daemon-ready && echo seen > enter-saw-daemon.txt",
    ))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![daemon_env(
            "Helper",
            "sleep 1; touch daemon-ready; echo 'openjd_service_ready: helping'; sleep 600",
        )],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let wd = ss.session().working_directory().to_path_buf();
    assert_eq!(
        std::fs::read_to_string(wd.join("enter-saw-daemon.txt"))
            .unwrap()
            .trim(),
        "seen"
    );
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
}

/// As [`a_failed_daemon_after_launch_fails_the_service_instance`], with a
/// session tag: the daemon's FAILED verdict and the runtime's cancel of
/// `onRun` it makes carry the tag (specs/sessions/logging.md).
#[tokio::test]
async fn a_failed_daemons_cancel_of_on_run_is_logged_with_the_sessions_tag() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; touch run-started; sleep 600"),
    )
    .health(stdout_check(300))
    .build();
    let mut config = session_config(&root, "svc-test:daemon-tag");
    config.log_tag = Some("Service svc".into());
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: config,
        service,
        environments: vec![daemon_env(
            "Helper",
            "echo 'openjd_service_ready: helping'; while [ ! -e run-started ]; do sleep 0.1; done; \
             exit 2",
        )],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", free_port())]),
        in_scope_endpoints: vec![],
        decide_end_on: None,
        action_check: None,
    })
    .unwrap();
    let _ = ss.start().await.unwrap();
    let exit = ss.wait_exit().await.unwrap();
    assert!(!exit.canceled, "{exit:?}");
    ss.end().await.unwrap();
    testing_logger::validate(|logs| {
        let bodies: Vec<&str> = logs.iter().map(|l| l.body.as_str()).collect();
        for expected in [
            "[Service svc] [Helper onDaemonRun] Environment 'Helper' daemon is FAILED: ",
            "[Service svc] Canceling Service 'svc' onRun: the daemon of Environment 'Helper' is \
             FAILED",
        ] {
            assert!(
                bodies.iter().any(|b| b.starts_with(expected)),
                "missing {expected:?} in {bodies:#?}"
            );
        }
    });
}

/// RFC 0014 (§4.6 item 11): a daemon that becomes FAILED after onRun was
/// launched is an instance failure: the health watch reads `DaemonFailed`,
/// the runtime cancels onRun, and the exit is not a caller's cancel.
#[tokio::test]
async fn a_failed_daemon_after_launch_fails_the_service_instance() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; touch run-started; sleep 600"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![daemon_env(
            "Helper",
            "echo 'openjd_service_ready: helping'; while [ ! -e run-started ]; do sleep 0.1; done; exit 2",
        )],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let ready = ss.start().await.unwrap();
    assert!(ready.is_ready() || matches!(ready, ServiceHealth::DaemonFailed { .. }));
    let exit = ss.wait_exit().await.unwrap();
    assert!(!exit.canceled, "{exit:?}");
    assert_eq!(
        ss.health(),
        Some(ServiceHealth::DaemonFailed {
            environment: "Helper".into(),
            reason: "onDaemonRun exited (exit code: 2); 0 of 0 restart(s) used \
                     (restartPolicy.maxRestarts)"
                .into()
        })
    );
    // The relaunch in this Service Session is refused: the daemon is FAILED.
    match ss.launch().await {
        Err(openjd_sessions::SessionError::EnvironmentDaemonFailed { environment, .. }) => {
            assert_eq!(environment, "Helper")
        }
        other => panic!("expected EnvironmentDaemonFailed, got {other:?}"),
    }
    ss.end().await.unwrap();
}

/// RFC 0014 (§4.6 items 6 and 11): ending the Service Session begins the
/// exit of its daemons before the Service's actions are canceled, so a daemon
/// that exits during the end is no failure.
#[tokio::test]
async fn a_daemon_that_exits_while_the_service_session_ends_is_no_failure() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 600"),
    )
    .health(stdout_check(300))
    .on_exit(sh("touch exit-now; sleep 1"))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![daemon_env(
            "Helper",
            "echo 'openjd_service_ready: helping'; while [ ! -e exit-now ]; do sleep 0.1; done; exit 2",
        )],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    ss.end().await.unwrap();
    assert_eq!(ss.state(), ServiceSessionState::Ended);
    testing_logger::validate(|logs| {
        assert!(
            !logs.iter().any(|l| l.body.contains("is FAILED")),
            "the daemon was FAILED"
        );
    });
}

/// RFC 0014 (§4.6 item 11): a daemon that becomes FAILED while the
/// Service's onEnter runs cancels it, a start failure that names the daemon.
#[tokio::test]
async fn a_daemon_failure_during_service_on_enter_names_the_daemon() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .on_enter(sh("touch exit-now; sleep 30"))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![daemon_env(
            "Helper",
            "echo 'openjd_service_ready: helping'; while [ ! -e exit-now ]; do sleep 0.1; done; exit 3",
        )],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    match ss.enter().await {
        Err(openjd_sessions::SessionError::ServiceScriptFailed { reason, .. }) => assert_eq!(
            reason,
            "canceled; the daemon of Environment 'Helper' is FAILED: onDaemonRun exited (exit \
             code: 3); 0 of 0 restart(s) used (restartPolicy.maxRestarts)"
        ),
        other => panic!("got {other:?}"),
    }
    ss.end().await.unwrap();
}

/// RFC 0014 (Template Schemas §4.6 items 5 and 11): a Service's onEnter
/// whose end is taken once a daemon of its Session is FAILED fails, though
/// it ended before the daemon's owner could cancel it. The daemon (no
/// restarts) exits at 0.9 s, the onEnter ends at 1.0 s, and the
/// current-thread runtime is blocked from 0.7 s to 1.4 s, so the Service
/// Session takes the onEnter's end before the owner has run.
#[tokio::test]
async fn a_service_on_enter_that_ends_after_its_daemon_exited_fails() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .on_enter(sh(
        "t0=$(cat t0); python3 -c \"import time; time.sleep(max(0, $t0 + 1.0 - time.time()))\"",
    ))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![daemon_env(
            "Helper",
            "python3 -c \"import time; print(repr(time.time()))\" > t0; \
             echo 'openjd_service_ready: helping'; t0=$(cat t0); \
             python3 -c \"import time; time.sleep(max(0, $t0 + 0.9 - time.time()))\"; exit 3",
        )],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    let wd = ss.session().working_directory().to_path_buf();
    let blocker = tokio::spawn(async move {
        let t0 = loop {
            if let Ok(t) = std::fs::read_to_string(wd.join("t0")) {
                if let Ok(t) = t.trim().parse::<f64>() {
                    break t;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs_f64()
        };
        tokio::time::sleep(Duration::from_secs_f64((t0 + 0.7 - now()).max(0.0))).await;
        std::thread::sleep(Duration::from_secs_f64((t0 + 1.4 - now()).max(0.0)));
    });
    let entered = ss.enter().await;
    blocker.await.unwrap();
    match entered {
        Err(openjd_sessions::SessionError::ServiceScriptFailed { reason, .. }) => assert!(
            reason.contains("the daemon of Environment 'Helper' is FAILED"),
            "{reason}"
        ),
        other => panic!("got {other:?}"),
    }
    ss.end().await.unwrap();
}

/// A `ServiceSession` dropped without `end()` leaves a running `onRun`
/// running (its driver is aborted, its process is not killed), as before
/// the daemon runtime shared the process id slot's guard.
#[tokio::test]
async fn a_dropped_service_session_leaves_on_run_running() {
    let root = TempDir::new().unwrap();
    let marker = format!("svcdrop{}", std::process::id());
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh(&format!(
            "echo openjd_service_ready: up; exec sh -c 'sleep 30; : {marker}'"
        )),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let running = || {
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
            .filter(|c| String::from_utf8_lossy(c).contains(&marker))
            .count()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while running() == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(running(), 1);
    drop(ss);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let left = running();
    // Clean up the process group this test left running: the onRun's
    // leader (the marked process) and its `sleep`, by the leader's pid.
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        if let (Ok(pid), Ok(c)) = (
            e.file_name().to_string_lossy().parse::<i32>(),
            std::fs::read(e.path().join("cmdline")),
        ) {
            if String::from_utf8_lossy(&c).contains(&marker) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(-pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }
    assert_eq!(left, 1, "onRun was killed by the drop");
}

/// RFC 0009: a Service's onRun reports progress and status, which a
/// daemon's does not (RFC 0014, Template Schemas §4.6 item 7).
#[tokio::test]
async fn on_run_progress_and_status_reach_the_action_status() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_progress: 40; echo openjd_status: warming; echo openjd_service_ready: up; sleep 30"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", 5)]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let status = ss.action_status().unwrap();
    assert_eq!(
        (status.progress, status.status_message.as_deref()),
        (Some(40.0), Some("warming"))
    );
    ss.cancel_run(Some(Duration::ZERO));
    ss.wait_exit().await.unwrap();
    ss.end().await.unwrap();
}

/// A Service's onRun that exits at the moment its readiness deadline is
/// due, both ready at one poll, exited before it was READY: the onRun is
/// polled before the deadline, as it always was.
#[tokio::test]
async fn an_exit_and_a_deadline_at_one_poll_is_an_exit_before_ready() {
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 0.5; exit 1"))
        .health(stdout_check(1))
        .build();
    let mut ss = service_session(
        &root,
        service,
        vec![],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    // Block this (current-thread) runtime from just after the launch past
    // both the exit and the deadline, so they are ready together.
    let blocker = tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::thread::sleep(Duration::from_millis(1500));
    });
    let health = tokio::time::timeout(Duration::from_secs(20), ss.start())
        .await
        .expect("start ended")
        .unwrap();
    let _ = blocker.await;
    assert_eq!(health, ServiceHealth::ExitedBeforeReady);
    ss.cancel_run(Some(Duration::ZERO));
    let _ = ss.wait_exit().await;
    ss.end().await.unwrap();
}

/// RFC 0014 (§4.6 items 6 and 11): deciding the end of a Service Session
/// begins the exit of its daemons, before `end()` runs. A READY daemon that
/// exits after `decide_end` is no failure, of the daemon or of the Service:
/// nothing logs it FAILED, the Service stays READY and `onRun` runs on.
/// The same holds when the caller's `decide_end_on` token decides it.
#[tokio::test]
async fn deciding_the_end_begins_the_exit_of_the_daemons() {
    testing_logger::setup();
    for by_token in [false, true] {
        let root = TempDir::new().unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let service = ServiceBuilder::new(
            "svc",
            &["main"],
            sh("echo openjd_service_ready: up; sleep 600"),
        )
        .health(stdout_check(300))
        .build();
        let mut ss = ServiceSession::with_config(ServiceSessionConfig {
            session: session_config(&root, "svc-test:decide-daemons"),
            service,
            environments: vec![daemon_env(
                "Helper",
                "echo 'openjd_service_ready: helping'; while [ ! -e exit-now ]; do sleep 0.05; done; \
                 exit 2",
            )],
            environment_profiles: vec![],
            environment_parameters: vec![],
            endpoints: endpoints("svc", &[("main", free_port())]),
            in_scope_endpoints: vec![],
            decide_end_on: Some(token.clone()),
            action_check: None,
        })
        .unwrap();
        assert!(ss.start().await.unwrap().is_ready());
        if by_token {
            token.cancel();
        } else {
            ss.decide_end();
        }
        let wd = ss.session().working_directory().to_path_buf();
        std::fs::write(wd.join("exit-now"), "").unwrap();
        // The daemon's exit is taken within 0.1 s; give it time.
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let (health, exited) = (ss.health(), ss.run_exit());
        ss.end().await.unwrap();
        assert!(
            matches!(health, Some(ServiceHealth::Ready { .. })),
            "{by_token}: {health:?}"
        );
        assert_eq!(exited, None, "{by_token}");
    }
    testing_logger::validate(|logs| {
        let failed: Vec<&str> = logs
            .iter()
            .map(|l| l.body.as_str())
            .filter(|b| b.contains("is FAILED"))
            .collect();
        assert!(failed.is_empty(), "{failed:?}");
    });
}

/// RFC 0014: a `launch()` that waits for the Session's daemons to be READY
/// when the end is decided returns the refusal at once. The daemon is READY
/// when the Service Session is entered, then fails and is relaunched in
/// place (one restart) as an instance that never becomes READY within its
/// 120 s readiness timeout, so `launch()` waits for it; the caller's
/// `decide_end_on` token is canceled 0.3 s into the wait.
#[tokio::test]
async fn a_launch_waiting_for_a_daemon_is_refused_when_the_end_is_decided() {
    let root = TempDir::new().unwrap();
    let token = tokio_util::sync::CancellationToken::new();
    let service = ServiceBuilder::new("svc", &["main"], sh("sleep 600"))
        .health(stdout_check(300))
        .build();
    let mut helper = daemon_env(
        "Helper",
        "if [ -e first-ran ]; then sleep 600; fi; touch first-ran; \
         echo 'openjd_service_ready: helping'; while [ ! -e fail-now ]; do sleep 0.05; done; exit 2",
    );
    helper.restart_policy =
        Some(serde_json::from_value(serde_json::json!({ "maxRestarts": "1" })).unwrap());
    helper.health_check = Some(
        serde_json::from_value(serde_json::json!({
            "type": "STDOUT",
            "readinessTimeoutSeconds": 120
        }))
        .unwrap(),
    );
    let mut ss = ServiceSession::with_config(ServiceSessionConfig {
        session: session_config(&root, "svc-test:launch-waits"),
        service,
        environments: vec![helper],
        environment_profiles: vec![],
        environment_parameters: vec![],
        endpoints: endpoints("svc", &[("main", free_port())]),
        in_scope_endpoints: vec![],
        decide_end_on: Some(token.clone()),
        action_check: None,
    })
    .unwrap();
    ss.enter().await.unwrap();
    let wd = ss.session().working_directory().to_path_buf();
    std::fs::write(wd.join("fail-now"), "").unwrap();
    // Let the daemon's owner take the exit and relaunch it.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let canceler = {
        let token = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            token.cancel();
        })
    };
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(20), ss.launch())
        .await
        .expect("launch returned");
    let waited = started.elapsed();
    canceler.await.unwrap();
    let err = r.unwrap_err();
    ss.end().await.unwrap();
    assert_eq!(
        err.to_string(),
        "Service 'svc': the end of its Service Session has been decided; onRun is not launched \
         again"
    );
    assert!(waited >= Duration::from_millis(250), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    assert_eq!(ss.launch_count(), 0);
}

/// RFC 0014 (§4.6 item 11) and invariant E: a daemon whose owner publishes
/// FAILED after the end of the Service Session is decided, because it took
/// the daemon's exit (which came first) only then, is no instance failure of
/// the Service. The daemon exits while this current-thread runtime is
/// blocked; the end is decided from the test's own future straight after,
/// before the daemon's owner runs, so its kernel check takes the exit first
/// and the Session's failure watch fires after the decision. The Service
/// stays READY and `onRun` is not canceled by the runtime.
#[tokio::test]
async fn a_daemon_failure_published_after_the_end_is_decided_is_no_service_failure() {
    testing_logger::setup();
    let root = TempDir::new().unwrap();
    let service = ServiceBuilder::new(
        "svc",
        &["main"],
        sh("echo openjd_service_ready: up; sleep 600"),
    )
    .health(stdout_check(300))
    .build();
    let mut ss = service_session(
        &root,
        service,
        vec![daemon_env(
            "Helper",
            "echo 'openjd_service_ready: helping'; while [ ! -e exit-now ]; do sleep 0.05; done; \
             exit 2",
        )],
        endpoints("svc", &[("main", free_port())]),
        vec![],
    );
    assert!(ss.start().await.unwrap().is_ready());
    let wd = ss.session().working_directory().to_path_buf();
    std::fs::write(wd.join("exit-now"), "").unwrap();
    // Block the runtime past the daemon's exit, then decide the end before
    // any task of the runtime runs again.
    std::thread::sleep(Duration::from_millis(800));
    ss.decide_end();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let (health, exited) = (ss.health(), ss.run_exit());
    ss.end().await.unwrap();
    assert!(
        matches!(health, Some(ServiceHealth::Ready { .. })),
        "{health:?}"
    );
    assert_eq!(exited, None);
    // The premise: the daemon's exit came before the decision, so its owner
    // took it as a failure (published after the decision). Without it the
    // daemon would only be Stopping and the test would check nothing.
    testing_logger::validate(|logs| {
        assert!(
            logs.iter().any(|l| l
                .body
                .starts_with("[Helper onDaemonRun] Environment 'Helper' daemon is FAILED")),
            "the daemon's exit was not taken before the decision"
        );
    });
}
