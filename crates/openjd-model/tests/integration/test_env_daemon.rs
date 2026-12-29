// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Integration tests for RFC 0014 `ENV_DAEMON` (Template Schemas §4.6):
//! an Environment's daemon.
//!
//! 1. **Schema parse**: `ports`, `healthCheck`, `restartPolicy`, and the
//!    `onDaemonRun`, `onDaemonHealthCheck`, `onWrapDaemonRun` and
//!    `onWrapDaemonHealthCheck` actions decode, and keys the schema does not
//!    have (`port`, `completedTasks`) do not.
//! 2. **Extension gating**: each field without `ENV_DAEMON`, the daemon hooks
//!    without `WRAP_ACTIONS`, and `ENV_DAEMON` without `EXPR`.
//! 3. **§4.6 constraints 2 to 7**: the daemon's fields only with
//!    `onDaemonRun`, the required `healthCheck`, `ports`, the health check
//!    against the ports, `maxRestarts`, the `Env.Port.*` scope, and the
//!    daemon hooks defined together.
//! 4. **§4.6.3 at template validation**: a wrapper that the Sessions of a
//!    Step or Service are known to enter before a daemon's Environment
//!    defines the daemon hooks, and the wrapped daemon has no `TCP_CONNECT`
//!    check.
//! 5. **Job creation**: the daemon's fields reach the job Environment, and a
//!    format string `maxRestarts` or health check number is checked when it
//!    is resolved, and a port name edited after decoding to break the
//!    `<Identifier>` rule is reported at its path.
//! 6. **Hostile inputs and the check's shape**: port names that are not
//!    identifiers, the bounds on health-check port errors, an attached
//!    daemon's numbers, the symbols a daemon's numbers keep, and a Session
//!    with two wrappers.
//!
//! Error assertions give the full error path and message, and the number
//! of errors.

use openjd_expr::path_mapping::PathFormat;
use openjd_model::template::{EnvironmentDaemonPort, ServiceHealthCheck, ServicePortProtocol};
use openjd_model::{
    create_job, decode_environment_template, decode_job_template, preprocess_job_parameters,
    CallerLimits, ModelExtension, PathParameterOptions,
};

const DAEMON_EXTS: &[&str] = &[
    "EXPR",
    "ENV_DAEMON",
    "WRAP_ACTIONS",
    "ENV_PARAMS",
    "SERVICE",
    "FEATURE_BUNDLE_1",
];

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn job_result(template: &str) -> Result<openjd_model::template::JobTemplate, String> {
    decode_job_template(
        yaml_val(template),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .map_err(|e| e.to_string())
}

/// The template's validation errors are exactly `expected`, each
/// `path:\n\tmessage`.
fn expect_job_errors(template: &str, expected: &[&str]) {
    let msg = job_result(template).expect_err("expected validation errors");
    let n = expected.len();
    let header = if n == 1 {
        "1 validation error for JobTemplate".to_string()
    } else {
        format!("{n} validation errors for JobTemplate")
    };
    assert!(msg.contains(&header), "expected {header:?} in:\n{msg}");
    for line in expected {
        assert!(msg.contains(line), "missing {line:?} in:\n{msg}");
    }
}

/// The template fails to decode with `expected` in the message.
fn expect_decode_error(template: &str, expected: &str) {
    let msg = job_result(template).expect_err("expected a decode error");
    assert!(msg.contains(expected), "missing {expected:?} in:\n{msg}");
}

fn expect_job_ok(template: &str) -> openjd_model::template::JobTemplate {
    job_result(template).unwrap_or_else(|e| panic!("expected a valid template:\n{e}"))
}

/// A Job Template that lists `exts` with one Step whose only Step
/// Environment is `env`, indented as a `stepEnvironments` entry's body.
fn step_env_job(exts: &str, env: &str) -> String {
    let env = env
        .lines()
        .map(|l| format!("      {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "specificationVersion: jobtemplate-2023-09
extensions: [{exts}]
name: J
steps:
  - name: S
    stepEnvironments:
    - name: D
{env}
    script:
      actions:
        onRun: {{ command: run }}
"
    )
}

const STDOUT_DAEMON: &str = "healthCheck: { type: STDOUT }
script:
  actions:
    onDaemonRun: { command: serve }";

// ── 1. Schema parse ─────────────────────────────────────────────────

#[test]
fn env_daemon_extension_name_round_trips() {
    assert_eq!(ModelExtension::EnvDaemon.as_str(), "ENV_DAEMON");
    assert_eq!(
        "ENV_DAEMON".parse::<ModelExtension>(),
        Ok(ModelExtension::EnvDaemon)
    );
    assert!(ModelExtension::ALL.contains(&ModelExtension::EnvDaemon));
}

#[test]
fn every_daemon_field_decodes() {
    let jt = expect_job_ok(&step_env_job(
        "EXPR, ENV_DAEMON",
        "ports:
- name: main
- name: stats
  protocol: UDP
healthCheck:
  type: COMMAND
  readinessIntervalSeconds: 2
  readinessTimeoutSeconds: 60
  healthIntervalSeconds: 10
  failureThreshold: 4
restartPolicy: { maxRestarts: 3 }
script:
  actions:
    onDaemonRun: { command: serve, args: ['{{ Env.Port.main }}'] }
    onDaemonHealthCheck: { command: probe, args: ['{{ Env.Port.main }}'] }",
    ));
    let env = &jt.steps[0].step_environments.as_ref().unwrap()[0];
    assert!(env.defines_daemon());
    assert_eq!(
        env.ports.as_deref().unwrap(),
        [
            EnvironmentDaemonPort {
                name: "main".into(),
                protocol: ServicePortProtocol::Tcp
            },
            EnvironmentDaemonPort {
                name: "stats".into(),
                protocol: ServicePortProtocol::Udp
            },
        ]
    );
    assert_eq!(env.daemon_tcp_port_names().collect::<Vec<_>>(), ["main"]);
    let Some(ServiceHealthCheck::Command {
        readiness_interval_seconds: Some(ri),
        failure_threshold: Some(ft),
        ..
    }) = &env.health_check
    else {
        panic!("expected a COMMAND check: {:?}", env.health_check);
    };
    assert_eq!((ri.raw(), ft.raw()), ("2", "4"));
    let max = env.restart_policy.as_ref().unwrap().max_restarts.as_ref();
    assert_eq!(max.map(|m| m.raw()), Some("3"));
    let actions = &env.script.as_ref().unwrap().actions;
    assert!(actions.on_daemon_run.is_some() && actions.on_daemon_health_check.is_some());
}

#[test]
fn a_daemon_port_has_no_number_and_a_restart_policy_no_completed_tasks() {
    expect_decode_error(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            "ports: [{ name: main, port: 8080 }]
healthCheck: { type: TCP_CONNECT }
script: { actions: { onDaemonRun: { command: serve } } }",
        ),
        "steps[0] -> stepEnvironments[0] -> ports[0] -> port: unknown field `port`, expected \
         `name` or `protocol`",
    );
    expect_decode_error(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            &format!("restartPolicy: {{ maxRestarts: 1, completedTasks: KEEP }}\n{STDOUT_DAEMON}"),
        ),
        "steps[0] -> stepEnvironments[0] -> restartPolicy -> completedTasks: unknown field \
         `completedTasks`, expected `maxRestarts`",
    );
}

/// A written `null` is not an absent key: it is a decode error at the key,
/// so it cannot hide a field that validation rejects.
#[test]
fn a_null_daemon_key_is_a_decode_error() {
    expect_decode_error(
        &step_env_job(
            "EXPR",
            "ports: null\nscript: { actions: { onEnter: { command: x } } }",
        ),
        "steps[0] -> stepEnvironments[0] -> ports: invalid type: null",
    );
    expect_decode_error(
        &step_env_job(
            "EXPR",
            "script: { actions: { onEnter: { command: x }, onDaemonRun: null } }",
        ),
        "steps[0] -> stepEnvironments[0] -> script -> actions -> onDaemonRun: invalid type: null",
    );
}

// ── 2. Extension gating ─────────────────────────────────────────────

#[test]
fn env_daemon_requires_expr() {
    expect_job_errors(
        &step_env_job("ENV_DAEMON", STDOUT_DAEMON),
        &[
            "extensions:\n\tENV_DAEMON requires EXPR; both must be listed in the template's \
           `extensions` (Template Schemas §4.6 constraint 1, RFC 0014).",
        ],
    );
}

#[test]
fn each_daemon_field_requires_the_extension() {
    let prefix = "steps[0] -> stepEnvironments[0] -> ";
    expect_job_errors(
        &step_env_job(
            "EXPR, SERVICE, ENV_PARAMS",
            "ports: [{ name: main }]
healthCheck: { type: TCP_CONNECT }
restartPolicy: { maxRestarts: 1 }
script:
  actions:
    onEnter: { command: x }
    onDaemonRun: { command: serve }
    onDaemonHealthCheck: { command: probe }",
        ),
        &[
            &format!("{prefix}ports:\n\tports requires the ENV_DAEMON extension."),
            &format!("{prefix}healthCheck:\n\thealthCheck requires the ENV_DAEMON extension."),
            &format!("{prefix}restartPolicy:\n\trestartPolicy requires the ENV_DAEMON extension."),
            &format!(
                "{prefix}script -> actions -> onDaemonRun:\n\tonDaemonRun requires the \
                 ENV_DAEMON extension."
            ),
            &format!(
                "{prefix}script -> actions -> onDaemonHealthCheck:\n\tonDaemonHealthCheck \
                 requires the ENV_DAEMON extension."
            ),
        ],
    );
}

/// Without `ENV_DAEMON`, `Env.Port.*` of a declared port is still in scope,
/// so the gating error is not followed by an undefined variable.
#[test]
fn gating_error_is_not_followed_by_its_consequences() {
    expect_job_errors(
        &step_env_job(
            "EXPR",
            "ports: [{ name: main }]
script:
  actions:
    onEnter: { command: x, args: ['{{ Env.Port.main }}'] }",
        ),
        &[
            "steps[0] -> stepEnvironments[0] -> ports:\n\tports requires the ENV_DAEMON \
           extension.",
        ],
    );
}

#[test]
fn daemon_hooks_require_both_extensions() {
    let job = |exts: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [{exts}]
name: J
jobEnvironments:
- name: W
  script:
    actions:
      onEnter: {{ command: x }}
      onWrapDaemonRun: {{ command: w }}
      onWrapDaemonHealthCheck: {{ command: w }}
steps:
- name: S
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    let path = "jobEnvironments[0] -> script -> actions -> ";
    expect_job_errors(
        &job("EXPR, WRAP_ACTIONS"),
        &[
            &format!(
                "{path}onWrapDaemonRun:\n\tonWrapDaemonRun requires the ENV_DAEMON extension."
            ),
            &format!(
                "{path}onWrapDaemonHealthCheck:\n\tonWrapDaemonHealthCheck requires the \
                 ENV_DAEMON extension."
            ),
        ],
    );
    expect_job_errors(
        &job("EXPR, ENV_DAEMON"),
        &[
            &format!(
                "{path}onWrapDaemonRun:\n\tonWrapDaemonRun requires the WRAP_ACTIONS extension."
            ),
            &format!(
                "{path}onWrapDaemonHealthCheck:\n\tonWrapDaemonHealthCheck requires the \
                 WRAP_ACTIONS extension."
            ),
        ],
    );
    expect_job_errors(
        &job("EXPR"),
        &[
            &format!(
                "{path}onWrapDaemonRun:\n\tonWrapDaemonRun requires the WRAP_ACTIONS and \
                 ENV_DAEMON extensions."
            ),
            &format!(
                "{path}onWrapDaemonHealthCheck:\n\tonWrapDaemonHealthCheck requires the \
                 WRAP_ACTIONS and ENV_DAEMON extensions."
            ),
        ],
    );
}

#[test]
fn an_environment_template_that_defines_a_daemon_lists_env_daemon() {
    let et = |exts: &str| {
        yaml_val(&format!(
            "specificationVersion: environment-2023-09
extensions: [{exts}]
environment:
  name: Proxy
  healthCheck: {{ type: STDOUT }}
  script:
    actions:
      onDaemonRun: {{ command: proxy }}
"
        ))
    };
    let err = decode_environment_template(et("EXPR"), Some(DAEMON_EXTS), &CallerLimits::default())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("2 validation errors for EnvironmentTemplate"),
        "{err}"
    );
    assert!(
        err.contains(
            "environment -> healthCheck:\n\thealthCheck requires the ENV_DAEMON extension."
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "environment -> script -> actions -> onDaemonRun:\n\tonDaemonRun requires the \
             ENV_DAEMON extension."
        ),
        "{err}"
    );
    decode_environment_template(
        et("EXPR, ENV_DAEMON"),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .expect("valid");
}

// ── 3. §4.6 constraints ─────────────────────────────────────────────

/// An Environment whose only action is `onDaemonRun` meets the rule that a
/// script defines an action.
#[test]
fn on_daemon_run_alone_is_a_valid_script() {
    expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", STDOUT_DAEMON));
}

#[test]
fn daemon_fields_need_on_daemon_run() {
    let prefix = "steps[0] -> stepEnvironments[0] -> ";
    let tail = "is permitted only on an Environment whose script defines onDaemonRun (Template \
                Schemas §4.6 constraint 2).";
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            "ports: [{ name: main }]
healthCheck: { type: COMMAND }
restartPolicy: {}
script:
  actions:
    onEnter: { command: x }
    onDaemonHealthCheck: { command: probe }",
        ),
        &[
            &format!("{prefix}ports:\n\tports {tail}"),
            &format!("{prefix}healthCheck:\n\thealthCheck {tail}"),
            &format!("{prefix}restartPolicy:\n\trestartPolicy {tail}"),
            &format!(
                "{prefix}script -> actions -> onDaemonHealthCheck:\n\tonDaemonHealthCheck {tail}"
            ),
        ],
    );
}

#[test]
fn a_daemon_needs_a_health_check() {
    // Without one, nothing after it is checked: not the `COMMAND` probe rule
    // (constraint 4), nor a literal `maxRestarts` (constraint 5).
    for daemon in [
        "script: { actions: { onDaemonRun: { command: serve } } }",
        "restartPolicy: { maxRestarts: -1 }\n\
         script: { actions: { onDaemonRun: { command: serve }, onDaemonHealthCheck: { command: p } } }",
    ] {
        expect_job_errors(
            &step_env_job("EXPR, ENV_DAEMON", daemon),
            &[
                "steps[0] -> stepEnvironments[0] -> healthCheck:\n\tmust be provided on an \
               Environment whose script defines onDaemonRun; a daemon's health check has no \
               default (Template Schemas §4 item 13, §4.6 constraint 2).",
            ],
        );
    }
}

#[test]
fn ports_are_one_to_ten_distinct_identifiers() {
    let with_ports = |ports: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON",
            &format!("ports: {ports}\n{STDOUT_DAEMON}"),
        )
    };
    let path = "steps[0] -> stepEnvironments[0] -> ports";
    expect_job_errors(
        &with_ports("[]"),
        &[&format!("{path}:\n\tif provided, must not be empty.")],
    );
    let eleven: Vec<String> = (0..11).map(|i| format!("{{ name: p{i} }}")).collect();
    expect_job_errors(
        &with_ports(&format!("[{}]", eleven.join(", "))),
        &[&format!(
            "{path}:\n\tmust not contain more than 10 elements."
        )],
    );
    let ten: Vec<String> = (0..10).map(|i| format!("{{ name: p{i} }}")).collect();
    expect_job_ok(&with_ports(&format!("[{}]", ten.join(", "))));
    expect_job_errors(
        &with_ports("[{ name: main }, { name: main, protocol: UDP }]"),
        &[&format!("{path}[1]:\n\tduplicate port name 'main'.")],
    );
    expect_job_errors(
        &with_ports("[{ name: 1x }]"),
        &[&format!(
            "{path}[0] -> name:\n\t'1x' is not a valid port name: it must match \
             [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1)."
        )],
    );
    expect_decode_error(
        &with_ports("[{ name: main, protocol: tcp }]"),
        "steps[0] -> stepEnvironments[0] -> ports[0] -> protocol: unknown variant `tcp`, \
         expected `TCP` or `UDP`",
    );
}

#[test]
fn a_tcp_connect_check_needs_and_names_only_tcp_ports() {
    let job = |ports: &str, check: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON",
            &format!(
                "{ports}healthCheck: {check}\nscript: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}"
            ),
        )
    };
    let hc = "steps[0] -> stepEnvironments[0] -> healthCheck";
    let no_tcp = format!(
        "{hc}:\n\ta TCP_CONNECT health check has no TCP port to probe: the Environment declares \
         no port with protocol TCP, so a healthCheck of type STDOUT or COMMAND is required \
         (Template Schemas §4 item 13 constraint 1)."
    );
    expect_job_errors(&job("", "{ type: TCP_CONNECT }"), &[&no_tcp]);
    expect_job_errors(
        &job(
            "ports: [{ name: s, protocol: UDP }]\n",
            "{ type: TCP_CONNECT }",
        ),
        &[&no_tcp],
    );
    let two = "ports: [{ name: a }, { name: b }, { name: u, protocol: UDP }]\n";
    expect_job_ok(&job(two, "{ type: TCP_CONNECT, ports: [b] }"));
    expect_job_errors(
        &job(two, "{ type: TCP_CONNECT, ports: [u, x] }"),
        &[
            &format!(
                "{hc} -> ports[0]:\n\tport 'u' has protocol UDP and cannot be probed by a \
                 TCP_CONNECT health check; only TCP ports may be named."
            ),
            &format!(
                "{hc} -> ports[1]:\n\treferences undeclared port 'x'; declared ports: a, b, u."
            ),
        ],
    );
    expect_job_errors(
        &job(two, "{ type: TCP_CONNECT, ports: [] }"),
        &[&format!(
            "{hc} -> ports:\n\tif provided, must not be empty."
        )],
    );
    // §9.4 item 2 constraints 2 and 3, read with the Environment's ports:
    // no port named twice, and at most 10 entries.
    expect_job_errors(
        &job(two, "{ type: TCP_CONNECT, ports: [a, b, a] }"),
        &[&format!("{hc} -> ports[2]:\n\tduplicate port name 'a'.")],
    );
    let ten: String = (0..10).map(|i| format!("{{ name: p{i} }}, ")).collect();
    let ten = format!("ports: [{}]\n", ten.trim_end_matches(", "));
    let names: Vec<String> = (0..10).map(|i| format!("p{i}")).collect();
    expect_job_ok(&job(
        &ten,
        &format!("{{ type: TCP_CONNECT, ports: [{}] }}", names.join(", ")),
    ));
    expect_job_errors(
        &job(
            &ten,
            &format!("{{ type: TCP_CONNECT, ports: [{}, p0] }}", names.join(", ")),
        ),
        &[
            &format!("{hc} -> ports:\n\tmust not contain more than 10 elements."),
            &format!("{hc} -> ports[10]:\n\tduplicate port name 'p0'."),
        ],
    );
}

#[test]
fn health_check_numbers_and_stdout_rules() {
    let job = |check: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON",
            &format!(
                "healthCheck: {check}\nscript: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}"
            ),
        )
    };
    let hc = "steps[0] -> stepEnvironments[0] -> healthCheck";
    expect_job_errors(
        &job("{ type: STDOUT, readinessTimeoutSeconds: 0 }"),
        &[&format!("{hc} -> readinessTimeoutSeconds:\n\tmust be > 0.")],
    );
    expect_job_errors(
        &job("{ type: STDOUT, failureThreshold: 2 }"),
        &[&format!(
            "{hc} -> failureThreshold:\n\ta STDOUT health check gives failureThreshold only \
             together with healthIntervalSeconds; without a heartbeat interval there is no \
             probe for it to count."
        )],
    );
    expect_job_ok(&job(
        "{ type: STDOUT, healthIntervalSeconds: 5, failureThreshold: 2 }",
    ));
    expect_decode_error(
        &job("{ type: STDOUT, readinessIntervalSeconds: 1 }"),
        "unknown field `readinessIntervalSeconds`",
    );
}

#[test]
fn on_daemon_health_check_exactly_with_a_command_check() {
    let actions = "steps[0] -> stepEnvironments[0] -> script -> actions";
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            "healthCheck: { type: COMMAND }\nscript: { actions: { onDaemonRun: { command: s } } }",
        ),
        &[&format!(
            "{actions}:\n\tonDaemonHealthCheck must be defined when healthCheck.type is COMMAND \
             (Template Schemas §4.6 constraint 4)."
        )],
    );
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            "healthCheck: { type: STDOUT }
script:
  actions:
    onDaemonRun: { command: s }
    onDaemonHealthCheck: { command: p }",
        ),
        &[&format!(
            "{actions} -> onDaemonHealthCheck:\n\tonDaemonHealthCheck must not be defined when \
             healthCheck.type is STDOUT (Template Schemas §4.6 constraint 4)."
        )],
    );
}

#[test]
fn max_restarts_is_zero_or_more() {
    let job = |n: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON",
            &format!("restartPolicy: {{ maxRestarts: {n} }}\n{STDOUT_DAEMON}"),
        )
    };
    expect_job_ok(&job("0"));
    expect_job_errors(
        &job("-1"),
        &["steps[0] -> stepEnvironments[0] -> restartPolicy -> maxRestarts:\n\tmust be >= 0."],
    );
}

/// `Env.Port.<name>` is an `int` in the declaring Environment's session
/// scope only (Template Schemas §4 scope item 10).
#[test]
fn env_port_scope() {
    let env = |field: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON, FEATURE_BUNDLE_1",
            &format!(
                "ports: [{{ name: main }}]
variables: {{ PORT: '{{{{ Env.Port.main + 1 }}}}' }}
healthCheck: {{ type: TCP_CONNECT{field} }}
script:
  let: ['url = \"http://127.0.0.1:\" + string(Env.Port.main)']
  actions:
    onEnter: {{ command: x, args: ['{{{{ Env.Port.main }}}}'] }}
    onDaemonRun: {{ command: s, args: ['{{{{ url }}}}'] }}
    onExit: {{ command: x, args: ['{{{{ Env.Port.main }}}}'] }}
  embeddedFiles:
  - {{ name: F, type: TEXT, data: '{{{{ Env.Port.main }}}}' }}"
            ),
        )
    };
    expect_job_ok(&env(""));
    let undefined = |path: &str| {
        format!(
            "steps[0] -> stepEnvironments[0] -> {path}:\n\tFailed to parse interpolation \
             expression at [0, 19]. Undefined variable: 'Env.Port.main'."
        )
    };
    expect_job_errors(
        &env(", readinessTimeoutSeconds: '{{ Env.Port.main }}'"),
        &[&undefined("healthCheck -> readinessTimeoutSeconds")],
    );
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON, FEATURE_BUNDLE_1",
            "ports: [{ name: main }]
restartPolicy: { maxRestarts: '{{ Env.Port.main }}' }
healthCheck: { type: TCP_CONNECT }
script:
  actions:
    onDaemonRun: { command: s, timeout: '{{ Env.Port.main }}' }",
        ),
        &[
            &undefined("restartPolicy -> maxRestarts"),
            &undefined("script -> actions -> onDaemonRun -> timeout"),
        ],
    );
    // Not in a Step's script, nor in another Environment.
    let other = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
jobEnvironments:
- name: D
  ports: [{ name: main }]
  healthCheck: { type: TCP_CONNECT }
  script: { actions: { onDaemonRun: { command: s } } }
- name: E
  variables: { P: '{{ Env.Port.main }}' }
steps:
- name: S
  script: { actions: { onRun: { command: run, args: ['{{ Env.Port.main }}'] } } }
";
    expect_job_errors(
        other,
        &[
            "jobEnvironments[1] -> variables -> P:\n\tFailed to parse interpolation expression \
             at [0, 19]. Undefined variable: 'Env.Port.main'.",
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse \
             interpolation expression at [0, 19]. Undefined variable: 'Env.Port.main'.",
        ],
    );
}

/// The numbers of a Step Environment's daemon may read the Step's `let`
/// bindings and Job Parameters, as its action `timeout`s may.
#[test]
fn daemon_numbers_read_the_step_template_scope() {
    expect_job_ok(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
parameterDefinitions:
- { name: Restarts, type: INT, default: 2 }
steps:
- name: S
  let: ['timeout = 30']
  stepEnvironments:
  - name: D
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: '{{ timeout }}' }
    restartPolicy: { maxRestarts: '{{ Param.Restarts }}' }
    script: { actions: { onDaemonRun: { command: s } } }
  script: { actions: { onRun: { command: run } } }
",
    );
}

#[test]
fn daemon_hooks_are_defined_together() {
    expect_job_errors(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON]
name: J
jobEnvironments:
- name: W
  script:
    actions:
      onWrapEnvEnter: { command: w }
      onWrapTaskRun: { command: w }
      onWrapEnvExit: { command: w }
      onWrapDaemonRun: { command: w }
steps:
- name: S
  script: { actions: { onRun: { command: run } } }
",
        &[
            "jobEnvironments[0] -> script -> actions:\n\tan environment that defines either of \
           onWrapDaemonRun or onWrapDaemonHealthCheck must define both (Template Schemas §4.6 \
           constraint 7).",
        ],
    );
}

/// `WrappedEnv.Name` is in scope in the daemon hooks, and not in a daemon's
/// own `onDaemonRun`.
#[test]
fn wrapped_env_name_scope() {
    expect_job_ok(&wrapper_job(WRAPPER_ALL_HOOKS, "STDOUT", ""));
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            "healthCheck: { type: STDOUT }
script: { actions: { onDaemonRun: { command: s, args: ['{{ WrappedEnv.Name }}'] } } }",
        ),
        &[
            "steps[0] -> stepEnvironments[0] -> script -> actions -> onDaemonRun -> args[0]:\n\t\
           Failed to parse interpolation expression at [0, 21]. Undefined variable: \
           'WrappedEnv.Name'.",
        ],
    );
}

// ── 4. §4.6.3 at template validation ────────────────────────────────

const WRAPPER_TASK_HOOKS: &str = "onWrapEnvEnter: { command: w, args: ['{{ WrappedEnv.Name }}'] }
onWrapTaskRun: { command: w }
onWrapEnvExit: { command: w }";

const WRAPPER_ALL_HOOKS: &str = "onWrapEnvEnter: { command: w, args: ['{{ WrappedEnv.Name }}'] }
onWrapTaskRun: { command: w }
onWrapEnvExit: { command: w }
onWrapDaemonRun: { command: w, args: ['{{ WrappedEnv.Name }}', '{{ WrappedAction.Command }}'] }
onWrapDaemonHealthCheck: { command: w, args: ['{{ WrappedEnv.Name }}'] }";

/// A Job with the wrapping Job Environment `W`, whose actions are `hooks`,
/// and a Step Environment with a daemon whose check is `check_type`,
/// declaring the TCP port `main`. `extra` is added to the Job
/// Environments after `W`.
fn wrapper_job(hooks: &str, check_type: &str, extra: &str) -> String {
    let hooks = hooks
        .lines()
        .map(|l| format!("      {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    let probe = if check_type == "COMMAND" {
        "\n        onDaemonHealthCheck: { command: p }"
    } else {
        ""
    };
    format!(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON]
name: J
jobEnvironments:
- name: W
  script:
    actions:
{hooks}
{extra}
steps:
- name: S
  stepEnvironments:
  - name: D
    ports: [{{ name: main }}]
    healthCheck: {{ type: {check_type} }}
    script:
      actions:
        onDaemonRun: {{ command: s }}{probe}
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
    )
}

#[test]
fn a_wrapper_before_a_daemon_defines_the_daemon_hooks() {
    expect_job_errors(
        &wrapper_job(WRAPPER_TASK_HOOKS, "STDOUT", ""),
        &[
            "jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Step 'S' enter wrapping \
           Environment 'W', defined by the Job Template, and then the Environment 'D' \
           (stepEnvironments of Step 'S'), which defines onDaemonRun, so the wrapper must define \
           onWrapDaemonRun and onWrapDaemonHealthCheck; missing: onWrapDaemonRun, \
           onWrapDaemonHealthCheck (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §4.6.3).",
        ],
    );
    expect_job_ok(&wrapper_job(WRAPPER_ALL_HOOKS, "COMMAND", ""));
}

/// With `ENV_DAEMON`, §4.3 WRAP_ACTIONS constraint 6 replaces the
/// all-or-nothing rule, so a wrapper that Task Sessions enter must define
/// the three Task-Session hooks, whatever it defines.
#[test]
fn every_action_rule_replaces_all_or_nothing() {
    expect_job_errors(
        &wrapper_job(
            "onWrapDaemonRun: { command: w }\nonWrapDaemonHealthCheck: { command: w }",
            "STDOUT",
            "",
        ),
        &[
            "jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Step 'S' enter this \
           wrapping environment, which therefore must define onWrapEnvEnter, onWrapTaskRun, \
           and onWrapEnvExit; missing: onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit (Template \
           Schemas §4.3 WRAP_ACTIONS constraint 6).",
        ],
    );
}

#[test]
fn a_wrapped_daemon_has_no_tcp_connect_check() {
    expect_job_errors(
        &wrapper_job(WRAPPER_ALL_HOOKS, "TCP_CONNECT", ""),
        &[
            "steps[0] -> stepEnvironments[0] -> healthCheck:\n\tthe Sessions of Step 'S' enter \
           the wrapping Environment 'W', defined by the Job Template, before the Environment 'D' \
           (stepEnvironments of Step 'S'), so its daemon is wrapped and may not have a \
           TCP_CONNECT health check, which connects from the Worker Host; use STDOUT or COMMAND, \
           whose probe runs through onWrapDaemonHealthCheck (Template Schemas §4.6.3).",
        ],
    );
}

/// A Service named in a wrapped-daemon message is shown as pass 12's
/// SERVICE messages show it (`shortened_name`): a name over 64 characters is cut to 64 and `...`, at
/// template validation as at job creation (whose label is the Service
/// requester's). A name of 100 characters is a valid identifier with
/// `FEATURE_BUNDLE_1`.
#[test]
fn a_wrapped_daemon_message_shortens_a_long_service_name() {
    let long = format!("S{}", "x".repeat(99));
    let shown = format!("S{}...", "x".repeat(63));
    let job = |daemon_hooks: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]
name: J
jobEnvironments:
- name: W
  script:
    actions:
      onWrapEnvEnter: {{ command: w }}
      onWrapTaskRun: {{ command: w }}
      onWrapEnvExit: {{ command: w }}
      onWrapServiceEnter: {{ command: w }}
      onWrapServiceRun: {{ command: w }}
      onWrapServiceHealthCheck: {{ command: w }}
      onWrapServiceExit: {{ command: w }}{daemon_hooks}
- name: D
  activation: ON_REQUEST
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
services:
- name: {long}
  ports: [{{ name: main }}]
  dependencies: [{{ environment: D }}]
  script: {{ actions: {{ onRun: {{ command: store }} }} }}
steps:
- name: S
  dependencies: [{{ service: {long} }}]
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    let message = format!(
        "jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Service '{shown}' enter \
         wrapping Environment 'W', defined by the Job Template, and then the Environment 'D', \
         defined by the Job Template, which defines onDaemonRun, so the wrapper must define \
         onWrapDaemonRun and onWrapDaemonHealthCheck; missing: onWrapDaemonRun, \
         onWrapDaemonHealthCheck (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §4.6.3)."
    );
    expect_job_errors(&job(""), &[message.as_str()]);

    // The same Job, valid until its wrapper's daemon hooks are removed after
    // decoding: job creation names the Service the same way.
    let mut jt = expect_job_ok(&job(
        "\n      onWrapDaemonRun: { command: w }\n      onWrapDaemonHealthCheck: { command: w }",
    ));
    let actions = &mut jt.job_environments.as_mut().unwrap()[0]
        .script
        .as_mut()
        .unwrap()
        .actions;
    actions.on_wrap_daemon_run = None;
    actions.on_wrap_daemon_health_check = None;
    let err = edited_creation_err(&jt, &[]);
    assert!(
        err.contains(&format!("the Sessions of Service '{shown}' enter wrapping")),
        "{err}"
    );
    assert!(!err.contains(&long), "{err}");
}

/// A wrapper entered before many daemons gets its hooks error for the
/// first ten and one count for the rest, at its `actions`, and every
/// message names it shortened as pass 12's SERVICE messages shorten a
/// Service's, so the output stays bounded however many daemons it wraps
/// and however long its name: at template validation, at job creation and
/// in `check_environment_templates`. A wrapped `TCP_CONNECT` daemon's error
/// names the wrapper shortened too. A name of 100 characters is valid with
/// `FEATURE_BUNDLE_1`.
#[test]
fn a_wrappers_hooks_errors_are_capped_and_name_it_shortened() {
    let long = format!("W{}", "x".repeat(99));
    let shown = format!("W{}...", "x".repeat(63));
    // Each daemon's Environment has a long name too, named shortened.
    let daemon = |i: usize| format!("D{i}{}", "y".repeat(98));
    let daemon_shown = |i: usize| format!("{}...", &daemon(i)[..64]);
    let job = |daemon_hooks: &str, steps: usize| {
        let steps: String = (0..steps)
            .map(|i| {
                let check = if i == 0 { "TCP_CONNECT" } else { "STDOUT" };
                format!(
                    "- name: S{i}
  stepEnvironments:
  - name: {}
    ports: [{{ name: main }}]
    healthCheck: {{ type: {check} }}
    script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
",
                    daemon(i)
                )
            })
            .collect();
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON, FEATURE_BUNDLE_1]
name: J
jobEnvironments:
- name: {long}
  script:
    actions:
      onWrapEnvEnter: {{ command: w }}
      onWrapTaskRun: {{ command: w }}
      onWrapEnvExit: {{ command: w }}{daemon_hooks}
steps:
{steps}"
        )
    };
    let hooks = |i: usize| {
        format!(
            "jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Step 'S{i}' enter wrapping \
             Environment '{shown}', defined by the Job Template, and then the Environment '{}' \
             (stepEnvironments of Step 'S{i}'), which defines onDaemonRun, so the wrapper must \
             define onWrapDaemonRun and onWrapDaemonHealthCheck; missing: onWrapDaemonRun, \
             onWrapDaemonHealthCheck (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §4.6.3).",
            daemon_shown(i)
        )
    };
    let count = |n: usize| {
        format!(
            "jobEnvironments[0] -> script -> actions:\n\tand {n} more Environments that define \
             onDaemonRun and are entered after wrapping Environment '{shown}', defined by the Job \
             Template."
        )
    };
    let tcp = format!(
        "steps[0] -> stepEnvironments[0] -> healthCheck:\n\tthe Sessions of Step 'S0' enter the \
         wrapping Environment '{shown}', defined by the Job Template, before the Environment '{}' \
         (stepEnvironments of Step 'S0'), so its daemon is wrapped and may not have a TCP_CONNECT \
         health check, which connects from the Worker Host; use STDOUT or COMMAND, whose probe \
         runs through onWrapDaemonHealthCheck (Template Schemas §4.6.3).",
        daemon_shown(0)
    );

    // Exactly the cap (10 daemons), then 12.
    for (n, counted) in [(10, None), (12, Some(2))] {
        let mut expected: Vec<String> = (0..10).map(hooks).collect();
        expected.extend(counted.map(count));
        expected.push(tcp.clone());
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        let err = job_result(&job("", n)).expect_err("expected wrapper errors");
        assert!(!err.contains(&long) && !err.contains(&daemon(1)), "{err}");
        for line in &expected {
            assert!(err.contains(line), "missing {line:?} in:\n{err}");
        }
        assert!(
            err.contains(&format!("{} validation errors", expected.len())),
            "{err}"
        );
    }

    // Many daemons: the output does not grow with their number past the
    // cap, beyond the count's digits.
    let size = |n: usize| job_result(&job("", n)).unwrap_err().len();
    assert!(size(200) < size(12) + 10, "{} vs {}", size(200), size(12));

    // Job creation and the check, for the same Job valid until the
    // wrapper's daemon hooks are removed after decoding.
    let mut jt = expect_job_ok(
        &job(
            "\n      onWrapDaemonRun: { command: w }\n      onWrapDaemonHealthCheck: { command: w }",
            12,
        )
        .replace("type: TCP_CONNECT", "type: STDOUT"),
    );
    let actions = &mut jt.job_environments.as_mut().unwrap()[0]
        .script
        .as_mut()
        .unwrap()
        .actions;
    actions.on_wrap_daemon_run = None;
    actions.on_wrap_daemon_health_check = None;
    let err = edited_creation_err(&jt, &[]);
    assert!(!err.contains(&long), "{err}");
    let expected: Vec<String> = (0..10).map(hooks).chain([count(2)]).collect();
    assert_eq!(
        err,
        format!(
            "Model validation error: 11 validation errors for JobTemplate\n{}",
            expected.join("\n")
        )
    );
}

/// The cap on a wrapper's hooks errors is per wrapper: two Step
/// Environment wrappers, each entered before more daemons than the cap,
/// each get ten errors and a count at their own `actions`, at template
/// validation and at job creation.
#[test]
fn each_wrapper_has_its_own_hooks_error_cap() {
    let step = |name: &str, wrapper: &str, daemons: usize| {
        let daemons: String = (0..daemons)
            .map(|i| {
                format!(
                    "  - name: {name}D{i}
    healthCheck: {{ type: STDOUT }}
    script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
"
                )
            })
            .collect();
        format!(
            "- name: {name}
  stepEnvironments:
  - name: {wrapper}
    script:
      actions:
        onWrapEnvEnter: {{ command: w }}
        onWrapTaskRun: {{ command: w }}
        onWrapEnvExit: {{ command: w }}
{daemons}  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    let template = format!(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON]
name: J
steps:
{}{}",
        step("B", "W2", 12),
        step("A", "W1", 13)
    );
    let count = |i: usize, n: usize, w: &str, s: &str| {
        format!(
            "steps[{i}] -> stepEnvironments[0] -> script -> actions:\n\tand {n} more Environments \
             that define onDaemonRun and are entered after wrapping Environment '{w}' \
             (stepEnvironments of Step '{s}')."
        )
    };
    let err = job_result(&template).expect_err("expected wrapper errors");
    assert!(err.contains("22 validation errors"), "{err}");
    assert!(err.contains(&count(0, 2, "W2", "B")), "{err}");
    assert!(err.contains(&count(1, 3, "W1", "A")), "{err}");
    assert_eq!(
        err.matches("steps[1] -> stepEnvironments[0] -> script -> actions:\n\tthe Sessions")
            .count(),
        10,
        "{err}"
    );

    // Job creation, with the same Job valid until both wrappers' daemon
    // hooks are removed after decoding.
    let mut jt = expect_job_ok(&template.replace(
        "        onWrapEnvExit: { command: w }\n",
        "        onWrapEnvExit: { command: w }\n        onWrapDaemonRun: { command: w }\n        \
         onWrapDaemonHealthCheck: { command: w }\n",
    ));
    for step in &mut jt.steps {
        let actions = &mut step.step_environments.as_mut().unwrap()[0]
            .script
            .as_mut()
            .unwrap()
            .actions;
        actions.on_wrap_daemon_run = None;
        actions.on_wrap_daemon_health_check = None;
    }
    let err = edited_creation_err(&jt, &[]);
    assert!(err.contains("22 validation errors"), "{err}");
    assert!(err.contains(&count(0, 2, "W2", "B")), "{err}");
    assert!(err.contains(&count(1, 3, "W1", "A")), "{err}");
}

/// The wrapper's own daemon, and one entered before it, are not wrapped.
#[test]
fn a_daemon_entered_before_the_wrapper_or_the_wrappers_own_is_not_wrapped() {
    expect_job_ok(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON]
name: J
jobEnvironments:
- name: First
  ports: [{ name: main }]
  healthCheck: { type: TCP_CONNECT }
  script: { actions: { onDaemonRun: { command: s } } }
- name: W
  ports: [{ name: own }]
  healthCheck: { type: TCP_CONNECT }
  script:
    actions:
      onDaemonRun: { command: s }
      onWrapEnvEnter: { command: w }
      onWrapTaskRun: { command: w }
      onWrapEnvExit: { command: w }
steps:
- name: S
  script: { actions: { onRun: { command: run } } }
",
    );
}

/// Only Environments the Sessions are known to enter count: a Step that
/// declines the daemon's Environment does not put it after the wrapper,
/// and a Step whose Sessions enter both does, reported once.
#[test]
fn only_known_entrances_count() {
    let job = |entry: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON, ENV_PARAMS]
name: J
jobEnvironments:
- name: W
  script:
    actions:
      onWrapEnvEnter: {{ command: w }}
      onWrapTaskRun: {{ command: w }}
      onWrapEnvExit: {{ command: w }}
- name: D
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
steps:
- name: A
  dependencies: [{{ environment: D, enableIf: {entry} }}]
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
- name: B
  dependencies: [{{ environment: D, enableIf: {entry} }}]
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    expect_job_ok(&job("false"));
    expect_job_errors(
        &job("true"),
        &[
            "jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Step 'A' enter wrapping \
           Environment 'W', defined by the Job Template, and then the Environment 'D', defined \
           by the Job Template, which defines onDaemonRun, so the wrapper must define \
           onWrapDaemonRun and onWrapDaemonHealthCheck; missing: onWrapDaemonRun, \
           onWrapDaemonHealthCheck (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §4.6.3).",
        ],
    );
}

// ── 5. Job creation ─────────────────────────────────────────────────

/// Create the Job of `template` with its parameters' defaults.
fn create(template: &str) -> Result<openjd_model::job::Job, String> {
    let jt = expect_job_ok(template);
    let dir = std::env::temp_dir();
    let dir = dir.to_str().unwrap();
    let processed = preprocess_job_parameters(
        &jt,
        &Default::default(),
        &[],
        &PathParameterOptions {
            job_template_dir: dir,
            current_working_dir: dir,
            allow_template_dir_walk_up: true,
            path_format: PathFormat::host(),
            allow_uri_path_values: true,
        },
    )
    .unwrap();
    create_job(&jt, &[], &processed, &jt.default_validation_context()).map_err(|e| e.to_string())
}

#[test]
fn the_daemon_reaches_the_job_environment() {
    let job = create(&step_env_job(
        "EXPR, ENV_DAEMON",
        "ports: [{ name: main }]
healthCheck: { type: TCP_CONNECT, readinessTimeoutSeconds: 9 }
restartPolicy: { maxRestarts: 2 }
script: { actions: { onDaemonRun: { command: s, args: ['{{ Env.Port.main }}'] } } }",
    ))
    .unwrap();
    let env = &job.steps[0].step_environments.as_ref().unwrap()[0];
    assert_eq!(env.ports.as_ref().unwrap()[0].name, "main");
    assert!(matches!(
        env.health_check,
        Some(ServiceHealthCheck::TcpConnect { .. })
    ));
    let fields: Vec<(&str, &str)> = env
        .daemon_numeric_fields()
        .map(|(n, fs)| (n, fs.raw()))
        .collect();
    assert_eq!(
        fields,
        [("readinessTimeoutSeconds", "9"), ("maxRestarts", "2")]
    );
    let action = env.script.as_ref().unwrap().actions.on_daemon_run.as_ref();
    assert_eq!(action.unwrap().command.raw(), "s");
}

/// A format string `maxRestarts` or health check number is checked when the
/// Job is created, with the submitted values.
#[test]
fn format_string_numbers_are_checked_at_job_creation() {
    let template = |restarts: i64, timeout: i64| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
parameterDefinitions:
- {{ name: Restarts, type: INT, default: {restarts} }}
- {{ name: Timeout, type: INT, default: {timeout} }}
steps:
- name: S
  stepEnvironments:
  - name: D
    healthCheck: {{ type: STDOUT, readinessTimeoutSeconds: '{{{{ Param.Timeout }}}}' }}
    restartPolicy: {{ maxRestarts: '{{{{ Param.Restarts }}}}' }}
    script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    create(&template(1, 5)).unwrap();
    let err = create(&template(-1, 0)).unwrap_err();
    assert!(
        err.contains(
            "steps[0] -> stepEnvironments[0] -> healthCheck -> readinessTimeoutSeconds:\n\tmust \
             be > 0."
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "steps[0] -> stepEnvironments[0] -> restartPolicy -> maxRestarts:\n\tmust be >= 0."
        ),
        "{err}"
    );
}

/// An integer too large or too small for `i64` in a daemon's number is out
/// of the field's range, as for a Service (the same constraints): "must be
/// at most 9223372036854775807." above `i64::MAX`, the range's message
/// below it, at template validation for a literal and at job creation for
/// a resolved format string.
#[test]
fn daemon_numbers_beyond_i64_are_out_of_range() {
    let big = "99999999999999999999";
    let at = "steps[0] -> stepEnvironments[0]";
    let job = |hc: &str, rp: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON",
            &format!(
                "healthCheck: {hc}\nrestartPolicy: {rp}\nscript: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}"
            ),
        )
    };
    expect_job_errors(
        &job(
            &format!("{{ type: STDOUT, readinessTimeoutSeconds: {big} }}"),
            &format!("{{ maxRestarts: '-{big}' }}"),
        ),
        &[
            &format!(
                "{at} -> healthCheck -> readinessTimeoutSeconds:\n\tmust be at most \
                 9223372036854775807."
            ),
            &format!("{at} -> restartPolicy -> maxRestarts:\n\tmust be >= 0."),
        ],
    );
    let template = |value: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
parameterDefinitions:
- {{ name: Text, type: STRING, default: '1' }}
steps:
- name: S
  stepEnvironments:
  - name: D
    healthCheck: {{ type: STDOUT, readinessTimeoutSeconds: '{value}' }}
    restartPolicy: {{ maxRestarts: '{value}' }}
    script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    let err = create(&template(&format!("{{{{ Param.Text }}}}{big}"))).unwrap_err();
    for field in [
        "healthCheck -> readinessTimeoutSeconds",
        "restartPolicy -> maxRestarts",
    ] {
        assert!(
            err.contains(&format!(
                "{at} -> {field}:\n\tmust be at most 9223372036854775807."
            )),
            "{field}: {err}"
        );
    }
    let err = create(&template(&format!("-{{{{ Param.Text }}}}{big}"))).unwrap_err();
    assert!(
        err.contains(&format!(
            "{at} -> healthCheck -> readinessTimeoutSeconds:\n\tmust be > 0."
        )),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "{at} -> restartPolicy -> maxRestarts:\n\tmust be >= 0."
        )),
        "{err}"
    );
}

/// With `ENV_DAEMON`, the error for a script that defines no action names
/// `onDaemonRun` as one that would satisfy it.
#[test]
fn an_empty_script_names_on_daemon_run() {
    expect_job_errors(
        &step_env_job("EXPR, ENV_DAEMON", "script: { actions: {} }"),
        &[
            "steps[0] -> stepEnvironments[0] -> script -> actions:\n\tmust define at least one of \
           onEnter or onExit, or onDaemonRun.",
        ],
    );
}

/// Create the Job of `template` with `attached` Environment Templates,
/// with the parameters' defaults.
fn create_attached(template: &str, attached: &[&str]) -> Result<openjd_model::job::Job, String> {
    let jt = expect_job_ok(template);
    let ets: Vec<_> = attached
        .iter()
        .map(|et| {
            decode_environment_template(yaml_val(et), Some(DAEMON_EXTS), &CallerLimits::default())
                .unwrap()
        })
        .collect();
    let attached: Vec<_> = ets
        .iter()
        .map(openjd_model::AttachedEnvironmentTemplate::new)
        .collect();
    let dir = std::env::temp_dir();
    let dir = dir.to_str().unwrap();
    let processed = preprocess_job_parameters(
        &jt,
        &Default::default(),
        &attached,
        &PathParameterOptions {
            job_template_dir: dir,
            current_working_dir: dir,
            allow_template_dir_walk_up: true,
            path_format: PathFormat::host(),
            allow_uri_path_values: true,
        },
    )
    .unwrap();
    openjd_model::create_job(&jt, &attached, &processed, &jt.default_validation_context())
        .map_err(|e| e.to_string())
}

/// A wrapper an Environment Template attaches is checked against the
/// daemons of the Job Template when the Job is created, whatever its own
/// document declares (Template Schemas §4.6.3).
#[test]
fn an_attached_wrapper_is_checked_at_job_creation() {
    let wrapper = |exts: &str, daemon_hooks: &str| {
        format!(
            "specificationVersion: environment-2023-09
extensions: [{exts}]
environment:
  name: W
  script:
    actions:
      onWrapEnvEnter: {{ command: w }}
      onWrapTaskRun: {{ command: w }}
      onWrapEnvExit: {{ command: w }}{daemon_hooks}
"
        )
    };
    let job = |check: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON",
            &format!(
                "ports: [{{ name: main }}]
healthCheck: {{ type: {check} }}
script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}"
            ),
        )
    };
    let err = create_attached(&job("STDOUT"), &[&wrapper("EXPR, WRAP_ACTIONS", "")]).unwrap_err();
    assert!(err.contains("1 validation error"), "{err}");
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> script -> actions:\n\tthe Sessions of Step \
             'S' enter wrapping Environment 'W', defined by EnvironmentTemplate[0], and then the \
             Environment 'D' (stepEnvironments of Step 'S'), which defines onDaemonRun, so the \
             wrapper must define onWrapDaemonRun and onWrapDaemonHealthCheck; missing: \
             onWrapDaemonRun, onWrapDaemonHealthCheck (Template Schemas §4.3 WRAP_ACTIONS \
             constraint 6, §4.6.3). Its document does not declare the ENV_DAEMON extension, so it \
             cannot define them: declare ENV_DAEMON and define them, or have the daemon's \
             Environment entered before the wrapper, or, with ENV_PARAMS, let the Steps that \
             enter the wrapper leave the daemon's Environment out."
        ),
        "{err}"
    );
    let full = "
      onWrapDaemonRun: { command: w }
      onWrapDaemonHealthCheck: { command: w }";
    create_attached(
        &job("STDOUT"),
        &[&wrapper("EXPR, WRAP_ACTIONS, ENV_DAEMON", full)],
    )
    .unwrap();
    let err = create_attached(
        &job("TCP_CONNECT"),
        &[&wrapper("EXPR, WRAP_ACTIONS, ENV_DAEMON", full)],
    )
    .unwrap_err();
    assert!(
        err.contains(
            "JobTemplate -> steps[0] -> stepEnvironments[0] -> healthCheck:\n\tthe Sessions of \
             Step 'S' enter the wrapping Environment 'W', defined by EnvironmentTemplate[0], \
             before the Environment 'D' (stepEnvironments of Step 'S'), so its daemon is wrapped \
             and may not have a TCP_CONNECT health check"
        ),
        "{err}"
    );
}

/// What template validation cannot know, because an `enableIf` reads a Job
/// Parameter, is checked when the Job is created with its value.
#[test]
fn an_enable_if_decided_at_job_creation() {
    let template = |enter: bool| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON, ENV_PARAMS]
name: J
parameterDefinitions:
- {{ name: Enter, type: BOOL, default: {enter} }}
jobEnvironments:
- name: W
  script:
    actions:
      onWrapEnvEnter: {{ command: w }}
      onWrapTaskRun: {{ command: w }}
      onWrapEnvExit: {{ command: w }}
- name: D
  enableIf: Param.Enter
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
steps:
- name: S
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    create(&template(false)).unwrap();
    let err = create(&template(true)).unwrap_err();
    assert!(
        err.contains(
            "jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Step 'S' enter wrapping \
             Environment 'W', defined by the Job Template, and then the Environment 'D', defined \
             by the Job Template, which defines onDaemonRun"
        ),
        "{err}"
    );
}

/// Template Schemas §5: `onDaemonHealthCheck` defaults to 30 seconds and
/// `onDaemonRun` has no timeout; each `onWrapDaemon*` hook has the default
/// of the action it wraps.
#[test]
fn daemon_action_default_timeouts() {
    use openjd_model::template::EnvironmentActions;
    for (name, expected) in [
        ("onDaemonRun", None),
        ("onWrapDaemonRun", None),
        ("onDaemonHealthCheck", Some(30)),
        ("onWrapDaemonHealthCheck", Some(30)),
    ] {
        assert_eq!(
            EnvironmentActions::default_timeout_seconds(name),
            expected,
            "{name}"
        );
    }
    assert_eq!(
        EnvironmentActions::ON_DAEMON_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS,
        30
    );
}

/// With `ENV_DAEMON` and without `SERVICE`, §4.3 WRAP_ACTIONS constraint 6
/// replaces the all-or-nothing rule at job creation too: a Step
/// Environment wrapper whose `enableIf` template validation did not know
/// is checked for its Step's Task Sessions when the Job is created.
#[test]
fn every_action_rule_at_job_creation_without_service() {
    let err = create(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON, ENV_PARAMS]
name: J
parameterDefinitions:
- { name: Wrap, type: BOOL, default: true }
steps:
- name: S
  stepEnvironments:
  - name: W
    enableIf: Param.Wrap
    script: { actions: { onWrapEnvEnter: { command: w } } }
  script: { actions: { onRun: { command: run } } }
",
    )
    .unwrap_err();
    assert!(
        err.contains(
            "steps[0] -> stepEnvironments[0] -> script -> actions:\n\tthe Sessions of Step 'S' \
             enter wrapping Environment 'W', defined by the Job Template, which therefore must \
             define onWrapEnvEnter, onWrapTaskRun, and onWrapEnvExit; missing: onWrapTaskRun, \
             onWrapEnvExit"
        ),
        "{err}"
    );
}

/// A wrapping Environment Template that runs a daemon of its own, with a
/// `TCP_CONNECT` check, does not wrap it (§4.3 WRAP_ACTIONS constraint 4).
#[test]
fn an_attached_wrappers_own_daemon_is_not_wrapped() {
    create_attached(
        &step_env_job("EXPR", "variables: { A: b }"),
        &["specificationVersion: environment-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON]
environment:
  name: W
  ports: [{ name: main }]
  healthCheck: { type: TCP_CONNECT }
  script:
    actions:
      onDaemonRun: { command: s }
      onWrapEnvEnter: { command: w }
      onWrapTaskRun: { command: w }
      onWrapEnvExit: { command: w }
"],
    )
    .unwrap();
}

/// The Sessions of a Service enter Environments as a Step's do, so a Service
/// whose Sessions enter an attached wrapper and then a daemon's Environment
/// that its Step declines is named. An attached Service that no Step uses is
/// never started, so it is not named, although it comes first in the Job's
/// order.
#[test]
fn service_sessions_at_job_creation() {
    let job = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON, ENV_PARAMS, SERVICE]
name: J
jobEnvironments:
- name: D
  healthCheck: { type: STDOUT }
  script: { actions: { onDaemonRun: { command: s } } }
services:
- name: Store
  ports: [{ name: main }]
  script: { actions: { onRun: { command: store } } }
steps:
- name: S
  dependencies:
  - service: Store
  - environment: D
    enableIf: false
  script: { actions: { onRun: { command: run } } }
";
    let wrapper = |services: &str| {
        format!(
            "specificationVersion: environment-2023-09
extensions: [EXPR, WRAP_ACTIONS, SERVICE, ENV_PARAMS]
{services}environment:
  name: W
  script:
    actions:
      onWrapEnvEnter: {{ command: w }}
      onWrapTaskRun: {{ command: w }}
      onWrapEnvExit: {{ command: w }}
      onWrapServiceEnter: {{ command: w }}
      onWrapServiceRun: {{ command: w }}
      onWrapServiceHealthCheck: {{ command: w }}
      onWrapServiceExit: {{ command: w }}
"
        )
    };
    let tail = "enter wrapping Environment 'W', defined by EnvironmentTemplate[0], and then the \
                Environment 'D', defined by the Job Template, which defines onDaemonRun, so the \
                wrapper must define onWrapDaemonRun and onWrapDaemonHealthCheck";
    let err = create_attached(job, &[&wrapper("")]).unwrap_err();
    assert!(err.contains("1 validation error"), "{err}");
    assert!(
        err.contains(&format!("the Sessions of Service 'Store' {tail}")),
        "{err}"
    );
    let idle = "services:
- name: Idle
  ports: [{ name: main }]
  script: { actions: { onRun: { command: idle } } }
";
    let err = create_attached(job, &[&wrapper(idle)]).unwrap_err();
    assert!(err.contains("1 validation error"), "{err}");
    assert!(
        err.contains(&format!("the Sessions of Service 'Store' {tail}")),
        "{err}"
    );
    // When only the unused Service's Sessions would enter both, nothing is
    // reported.
    let declined = job.replace(
        "  ports: [{ name: main }]\n  script: { actions: { onRun: { command: store } } }",
        "  ports: [{ name: main }]\n  dependencies: [{ environment: W, enableIf: false }]\n  \
         script: { actions: { onRun: { command: store } } }",
    );
    assert_ne!(declined, job);
    create_attached(&declined, &[&wrapper(idle)]).unwrap();
}

/// A Step stopped by an error of §7.4.1 steps 2 to 4 has no fixed set of
/// Environments, so it is not checked: only its own error is reported.
#[test]
fn a_stopped_step_is_not_checked() {
    let err = create(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, WRAP_ACTIONS, ENV_DAEMON, ENV_PARAMS]
name: J
parameterDefinitions:
- { name: Wrap, type: BOOL, default: true }
steps:
- name: S
  dependencies: [{ environment: Missing }]
  stepEnvironments:
  - name: W
    enableIf: Param.Wrap
    script:
      actions:
        onWrapEnvEnter: { command: w }
        onWrapTaskRun: { command: w }
        onWrapEnvExit: { command: w }
  - name: D
    healthCheck: { type: STDOUT }
    script: { actions: { onDaemonRun: { command: s } } }
  script: { actions: { onRun: { command: run } } }
",
    )
    .unwrap_err();
    assert!(err.contains("1 validation error"), "{err}");
    assert!(err.contains("Missing"), "{err}");
    assert!(!err.contains("onWrapDaemonRun"), "{err}");
}

// ── 6. Hostile inputs, symbols at job creation, and the check's shape ─

/// A port name that is not an identifier is reported, and a dotted one
/// that shares a prefix with another port does not make validation panic
/// on the `Env.Port.*` symbols.
#[test]
fn a_dotted_port_name_is_an_error_not_a_panic() {
    for ports in [
        "[{ name: a }, { name: a.b }]",
        "[{ name: a.b }, { name: a }]",
    ] {
        let msg = job_result(&step_env_job(
            "EXPR, ENV_DAEMON",
            &format!("ports: {ports}\n{STDOUT_DAEMON}"),
        ))
        .unwrap_err();
        assert!(msg.contains("1 validation error"), "{msg}");
        assert!(
            msg.contains("'a.b' is not a valid port name: it must match"),
            "{msg}"
        );
    }
}

/// The errors for the entries of a `TCP_CONNECT` check's `ports` are
/// bounded: at most ten, then one that counts the rest, each echoing a
/// shortened name and the declared ports listed once, capped.
#[test]
fn health_check_port_errors_are_bounded() {
    let long = "p".repeat(1000);
    let declared: Vec<String> = (0..60).map(|i| format!("{{ name: {long}{i} }}")).collect();
    let probed: Vec<String> = (0..500).map(|i| format!("x{i}")).collect();
    let msg = job_result(&step_env_job(
        "EXPR, ENV_DAEMON",
        &format!(
            "ports: [{}]\nhealthCheck: {{ type: TCP_CONNECT, ports: [{}] }}\nscript: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}",
            declared.join(", "),
            probed.join(", ")
        ),
    ))
    .unwrap_err();
    let hc = "steps[0] -> stepEnvironments[0] -> healthCheck -> ports";
    assert!(
        msg.contains(&format!("{hc}[9]:\n\treferences undeclared port 'x9'")),
        "{msg}"
    );
    assert!(!msg.contains(&format!("{hc}[10]:")), "{msg}");
    assert!(
        msg.contains(&format!(
            "{hc}:\n\tand 490 more entries that do not name a declared TCP port."
        )),
        "{msg}"
    );
    // The 60 long names are each reported once as too long, and listed at
    // most once per error, shortened and capped.
    assert!(msg.len() < 200_000, "{} bytes", msg.len());
    // Each shortened name is 67 bytes, so seven fit the 512-byte list.
    let shortened = format!("{}...", &long[..64]);
    assert!(
        msg.contains(&format!(
            "declared ports: {}, and 53 more.",
            [shortened.as_str(); 7].join(", ")
        )),
        "{msg}"
    );
}

/// A daemon that declares no ports is told so when its `TCP_CONNECT` check
/// names one.
#[test]
fn a_named_port_with_no_ports_declared() {
    let msg = job_result(&step_env_job(
        "EXPR, ENV_DAEMON",
        "healthCheck: { type: TCP_CONNECT, ports: [x] }\nscript: { actions: { onDaemonRun: { command: s } } }",
    ))
    .unwrap_err();
    assert!(
        msg.contains(
            "steps[0] -> stepEnvironments[0] -> healthCheck -> ports[0]:\n\treferences undeclared \
             port 'x'; no ports are declared."
        ),
        "{msg}"
    );
}

/// An attached Environment Template that lists ENV_DAEMON and not SERVICE
/// gets its daemon's numbers checked with the Job Parameters at job
/// creation.
#[test]
fn an_attached_daemons_numbers_are_checked_at_job_creation() {
    let err = create_attached(
        &step_env_job("EXPR", "variables: { A: b }"),
        &["specificationVersion: environment-2023-09
extensions: [EXPR, ENV_DAEMON]
parameterDefinitions:
- { name: R, type: INT, default: -3 }
environment:
  name: D
  healthCheck: { type: STDOUT, readinessTimeoutSeconds: '{{ Param.R }}' }
  restartPolicy: { maxRestarts: '{{ Param.R }}' }
  script: { actions: { onDaemonRun: { command: s } } }
"],
    )
    .unwrap_err();
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> healthCheck -> readinessTimeoutSeconds:\n\tmust be > 0."
        ),
        "{err}"
    );
    assert!(
        err.contains("EnvironmentTemplate[0] -> environment -> restartPolicy -> maxRestarts:\n\tmust be >= 0."),
        "{err}"
    );
}

/// A daemon's health check number beyond `i64` is out of range in a Job
/// Environment and in an attached Environment Template's Environment too,
/// as in a Step Environment ([`daemon_numbers_beyond_i64_are_out_of_range`]).
#[test]
fn daemon_numbers_beyond_i64_in_job_and_attached_environments() {
    let big = "99999999999999999999";
    let job_env = format!(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
parameterDefinitions:
- {{ name: Text, type: STRING, default: '1' }}
jobEnvironments:
- name: D
  healthCheck: {{ type: STDOUT, readinessTimeoutSeconds: '{{{{ Param.Text }}}}{big}' }}
  restartPolicy: {{ maxRestarts: '{{{{ Param.Text }}}}{big}' }}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
steps:
- name: S
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
    );
    let err = create(&job_env).unwrap_err();
    for field in [
        "healthCheck -> readinessTimeoutSeconds",
        "restartPolicy -> maxRestarts",
    ] {
        assert!(
            err.contains(&format!(
                "jobEnvironments[0] -> {field}:\n\tmust be at most 9223372036854775807."
            )),
            "{field}: {err}"
        );
    }
    let attached = format!(
        "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_DAEMON]
parameterDefinitions:
- {{ name: Text, type: STRING, default: '1' }}
environment:
  name: D
  healthCheck: {{ type: STDOUT, readinessTimeoutSeconds: '{{{{ Param.Text }}}}{big}' }}
  restartPolicy: {{ maxRestarts: '-{{{{ Param.Text }}}}{big}' }}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
"
    );
    let err =
        create_attached(&step_env_job("EXPR", "variables: { A: b }"), &[&attached]).unwrap_err();
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> healthCheck -> readinessTimeoutSeconds:\n\t\
             must be at most 9223372036854775807."
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> restartPolicy -> maxRestarts:\n\tmust be >= 0."
        ),
        "{err}"
    );
}

/// A value in a daemon's `healthCheck` that cannot be decoded is reported
/// at its field, and a pre-revision field name gets its rename hint, as
/// for a Service's: in a Step Environment, a Job Environment, and an
/// Environment Template's `environment`.
#[test]
fn a_daemons_health_check_decode_errors_read_as_a_services() {
    let step = |hc: &str| {
        step_env_job(
            "EXPR, ENV_DAEMON",
            &format!(
                "healthCheck: {hc}\nscript: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}"
            ),
        )
    };
    let job_env = |hc: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
jobEnvironments:
- name: D
  healthCheck: {hc}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
steps:
- name: S
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
        )
    };
    let bad_number = "{ type: STDOUT, readinessTimeoutSeconds: [1, 2] }";
    let bad_port = "{ type: TCP_CONNECT, ports: [main, [x]] }";
    let renamed = "{ type: STDOUT, timeoutSeconds: 5 }";
    let hint = "'timeoutSeconds' is not a property of a health check; the time allowed to become \
                READY is 'readinessTimeoutSeconds'.";
    for (prefix, template) in [
        (
            "steps[0] -> stepEnvironments[0]",
            &step as &dyn Fn(&str) -> String,
        ),
        ("jobEnvironments[0]", &job_env),
    ] {
        let err = job_result(&template(bad_number)).unwrap_err();
        assert!(
            err.contains(&format!(
                "{prefix} -> healthCheck -> readinessTimeoutSeconds: invalid type: sequence, \
                 expected a string or number"
            )),
            "{err}"
        );
        let err = job_result(&template(bad_port)).unwrap_err();
        assert!(
            err.contains(&format!(
                "{prefix} -> healthCheck -> ports[1]: invalid type: sequence, expected a string"
            )),
            "{err}"
        );
        let err = job_result(&template(renamed)).unwrap_err();
        assert!(err.contains(hint), "{err}");
    }
    let et = |hc: &str| {
        yaml_val(&format!(
            "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_DAEMON]
environment:
  name: D
  healthCheck: {hc}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
"
        ))
    };
    let et_err = |hc: &str| {
        decode_environment_template(et(hc), Some(DAEMON_EXTS), &CallerLimits::default())
            .unwrap_err()
            .to_string()
    };
    let err = et_err(bad_number);
    assert!(
        err.contains(
            "environment -> healthCheck -> readinessTimeoutSeconds: invalid type: sequence, \
             expected a string or number"
        ),
        "{err}"
    );
    assert!(et_err(renamed).contains(hint), "{}", et_err(renamed));
}

/// The symbols a daemon's numbers read stay in its Environment's own
/// created table, which a runtime resolves them with, a Step Environment's
/// as a Job Environment's; the Step's table keeps them too.
#[test]
fn daemon_number_symbols_survive_job_creation() {
    let job = create(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
parameterDefinitions:
- { name: T, type: INT, default: 9 }
- { name: R, type: INT, default: 2 }
jobEnvironments:
- name: JD
  healthCheck: { type: STDOUT, readinessTimeoutSeconds: '{{ Param.T }}' }
  script: { actions: { onDaemonRun: { command: s } } }
steps:
- name: S
  stepEnvironments:
  - name: D
    healthCheck: { type: STDOUT, readinessTimeoutSeconds: '{{ Param.T }}' }
    restartPolicy: { maxRestarts: '{{ Param.R }}' }
    script: { actions: { onDaemonRun: { command: s } } }
  script: { actions: { onRun: { command: run } } }
",
    )
    .unwrap();
    let names = |st: &openjd_expr::SerializedSymbolTable| -> Vec<String> {
        let st = st.to_symtab(PathFormat::host()).unwrap();
        ["Param.T", "Param.R"]
            .into_iter()
            .filter(|k| st.contains(k))
            .map(String::from)
            .collect()
    };
    let step = names(&job.steps[0].resolved_symtab);
    assert!(
        step.contains(&"Param.T".to_string()) && step.contains(&"Param.R".to_string()),
        "{step:?}"
    );
    let step_env = &job.steps[0].step_environments.as_ref().unwrap()[0];
    let step_env_names = names(&step_env.resolved_symtab);
    assert!(
        step_env_names.contains(&"Param.T".to_string())
            && step_env_names.contains(&"Param.R".to_string()),
        "{step_env_names:?}"
    );
    let env = &job.job_environments.as_ref().unwrap()[0];
    let env_names = names(&env.resolved_symtab);
    assert!(env_names.contains(&"Param.T".to_string()), "{env_names:?}");
}

/// A Session that enters two wrapping Environments breaks the single-layer
/// rule, which is its error; the daemon check does not add to it.
#[test]
fn two_wrappers_get_only_the_single_layer_error() {
    let msg = job_result(&wrapper_job(
        WRAPPER_TASK_HOOKS,
        "STDOUT",
        "- name: W2
  script:
    actions:
      onWrapEnvEnter: { command: w }
      onWrapTaskRun: { command: w }
      onWrapEnvExit: { command: w }",
    ))
    .unwrap_err();
    assert!(msg.contains("1 validation error"), "{msg}");
    assert!(
        msg.contains("at most one Environment defining wrap hooks"),
        "{msg}"
    );
}

/// The declared ports a health-check error lists are capped at 50 names.
#[test]
fn health_check_error_lists_at_most_fifty_declared_ports() {
    let declared: Vec<String> = (0..60).map(|i| format!("{{ name: p{i} }}")).collect();
    let names: Vec<String> = (0..50).map(|i| format!("p{i}")).collect();
    let env = "steps[0] -> stepEnvironments[0]";
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            &format!(
                "ports: [{}]\nhealthCheck: {{ type: TCP_CONNECT, ports: [x] }}\nscript: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}",
                declared.join(", ")
            ),
        ),
        &[
            &format!("{env} -> ports:\n\tmust not contain more than 10 elements."),
            &format!(
                "{env} -> healthCheck -> ports[0]:\n\treferences undeclared port 'x'; declared \
                 ports: {}, and 10 more.",
                names.join(", ")
            ),
        ],
    );
}

/// A daemon's numbers are in the template scope, which has no PATH
/// `Param.*`, so a reference to one is an undefined variable, here and in
/// an Environment Template; job creation therefore needs no `RawParam.*`
/// fallback for them.
#[test]
fn daemon_numbers_cannot_read_path_parameters() {
    let tail = "Undefined variable: 'Param.Dir'. Did you mean: RawParam.Dir";
    let msg = job_result(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
parameterDefinitions:
- { name: Dir, type: PATH, default: /tmp }
steps:
- name: S
  stepEnvironments:
  - name: D
    healthCheck: { type: STDOUT }
    restartPolicy: { maxRestarts: '{{ len(Param.Dir) }}' }
    script: { actions: { onDaemonRun: { command: s } } }
  script: { actions: { onRun: { command: run } } }
",
    )
    .unwrap_err();
    assert!(msg.contains("1 validation error"), "{msg}");
    assert!(
        msg.contains("steps[0] -> stepEnvironments[0] -> restartPolicy -> maxRestarts:"),
        "{msg}"
    );
    assert!(msg.contains(tail), "{msg}");
    let err = decode_environment_template(
        yaml_val(
            "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_DAEMON]
parameterDefinitions:
- { name: Dir, type: PATH, default: /tmp }
environment:
  name: D
  healthCheck: { type: STDOUT, readinessTimeoutSeconds: '{{ len(Param.Dir) }}' }
  restartPolicy: { maxRestarts: '{{ len(Param.Dir) }}' }
  script: { actions: { onDaemonRun: { command: s } } }
",
        ),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("2 validation errors"), "{err}");
    assert_eq!(err.matches(tail).count(), 2, "{err}");
}

/// `check_environment_templates`, which `openjd check --environment` runs,
/// makes the §4.6.3 check over the combined Job before any Job Parameter
/// value is known, as job creation does.
#[test]
fn check_environment_templates_checks_wrapped_daemons() {
    let jt = expect_job_ok(&step_env_job(
        "EXPR, ENV_DAEMON",
        "healthCheck: { type: STDOUT }\nscript: { actions: { onDaemonRun: { command: s } } }",
    ));
    let et = decode_environment_template(
        yaml_val(
            "specificationVersion: environment-2023-09
extensions: [EXPR, WRAP_ACTIONS]
environment:
  name: W
  script:
    actions:
      onWrapEnvEnter: { command: w }
      onWrapTaskRun: { command: w }
      onWrapEnvExit: { command: w }
",
        ),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap();
    let attached = [openjd_model::AttachedEnvironmentTemplate::new(&et)];
    let err =
        openjd_model::check_environment_templates(&jt, &attached, &jt.default_validation_context())
            .unwrap_err()
            .to_string();
    assert!(err.contains("1 validation error"), "{err}");
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> script -> actions:\n\tthe Sessions of Step \
             'S' enter wrapping Environment 'W', defined by EnvironmentTemplate[0], and then the \
             Environment 'D' (stepEnvironments of Step 'S'), which defines onDaemonRun, so the \
             wrapper must define onWrapDaemonRun and onWrapDaemonHealthCheck; missing: \
             onWrapDaemonRun, onWrapDaemonHealthCheck (Template Schemas §4.3 WRAP_ACTIONS \
             constraint 6, §4.6.3)."
        ),
        "{err}"
    );
}

/// Over ten ports, the elements are not checked one by one, so repeated
/// or bad names add no errors to the one about the count.
#[test]
fn an_oversized_ports_list_gets_one_error() {
    let many: Vec<&str> = vec!["{ name: a }"; 2000];
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            &format!("ports: [{}]\n{STDOUT_DAEMON}", many.join(", ")),
        ),
        &["steps[0] -> stepEnvironments[0] -> ports:\n\tmust not contain more than 10 elements."],
    );
}

/// At exactly ten ports, the elements are still checked one by one.
#[test]
fn ten_ports_are_checked_one_by_one() {
    let mut ports = vec!["{ name: a }", "{ name: a }", "{ name: x.y }"];
    let rest: Vec<String> = (0..7).map(|i| format!("{{ name: p{i} }}")).collect();
    ports.extend(rest.iter().map(String::as_str));
    assert_eq!(ports.len(), 10);
    let path = "steps[0] -> stepEnvironments[0] -> ports";
    expect_job_errors(
        &step_env_job(
            "EXPR, ENV_DAEMON",
            &format!("ports: [{}]\n{STDOUT_DAEMON}", ports.join(", ")),
        ),
        &[
            &format!("{path}[1]:\n\tduplicate port name 'a'."),
            &format!(
                "{path}[2] -> name:\n\t'x.y' is not a valid port name: it must match \
                 [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1)."
            ),
        ],
    );
}

/// A daemon number that reads `Job.EnvNames` (ENV_PARAMS; Template Schemas
/// puts it in scope for `maxRestarts` and the health check's numbers)
/// resolves at job creation in a Job Environment and a Step Environment
/// that read the symbol nowhere else, and the Job Environment keeps the
/// symbol for the worker.
#[test]
fn daemon_numbers_read_job_env_names_at_job_creation() {
    let job = create(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON, ENV_PARAMS]
name: J
jobEnvironments:
- name: JD
  healthCheck: { type: STDOUT, readinessTimeoutSeconds: '{{ len(Job.EnvNames) + 8 }}' }
  restartPolicy: { maxRestarts: '{{ len(Job.EnvNames) }}' }
  script: { actions: { onDaemonRun: { command: s } } }
- name: Other
  variables: { V: x }
steps:
- name: S
  stepEnvironments:
  - name: D
    healthCheck: { type: STDOUT }
    restartPolicy: { maxRestarts: '{{ len(Job.EnvNames) - 1 }}' }
    script: { actions: { onDaemonRun: { command: s } } }
  script: { actions: { onRun: { command: run } } }
",
    )
    .unwrap();
    let env = &job.job_environments.as_ref().unwrap()[0];
    let st = env.resolved_symtab.to_symtab(PathFormat::host()).unwrap();
    assert!(st.contains("Job.EnvNames"), "{st:?}");
    // A value that resolves out of range is still an error.
    let err = create(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON, ENV_PARAMS]
name: J
jobEnvironments:
- name: JD
  healthCheck: { type: STDOUT }
  restartPolicy: { maxRestarts: '{{ len(Job.EnvNames) - 2 }}' }
  script: { actions: { onDaemonRun: { command: s } } }
steps:
- name: S
  script: { actions: { onRun: { command: run } } }
",
    )
    .unwrap_err();
    assert!(
        err.contains("jobEnvironments[0] -> restartPolicy -> maxRestarts:\n\tmust be >= 0."),
        "{err}"
    );
    // The same in an attached Environment Template's Environment.
    let attached = |offset: i64| {
        format!(
            "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_DAEMON, ENV_PARAMS]
environment:
  name: AD
  healthCheck: {{ type: STDOUT }}
  restartPolicy: {{ maxRestarts: '{{{{ len(Job.EnvNames) - {offset} }}}}' }}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
"
        )
    };
    let job_template = step_env_job("EXPR, ENV_PARAMS", "variables: { A: b }");
    create_attached(&job_template, &[&attached(1)]).unwrap();
    let err = create_attached(&job_template, &[&attached(3)]).unwrap_err();
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> restartPolicy -> maxRestarts:\n\tmust be >= 0."
        ),
        "{err}"
    );
}

/// Template Schemas §9.4 item 6 with §9.5.1, through §4.6 item 2: a
/// daemon's `STDOUT` `healthIntervalSeconds` that resolves to `null` is not
/// provided, so a `failureThreshold` beside it that resolves to a number is
/// rejected when the Job is created, with template validation's message for
/// an absent interval, as for a Service. Template validation accepts the
/// template, since it can check only the fields as written. Checked for a
/// Step Environment, a Job Environment and an attached Environment
/// Template's Environment.
#[test]
fn a_daemon_stdout_failure_threshold_is_rejected_when_the_interval_resolves_to_null() {
    const MESSAGE: &str = "a STDOUT health check gives failureThreshold only together with \
                           healthIntervalSeconds; without a heartbeat interval there is no probe \
                           for it to count.";
    let check = |interval: &str, threshold: &str| {
        format!(
            "healthCheck: {{ type: STDOUT, healthIntervalSeconds: '{interval}', \
             failureThreshold: '{threshold}' }}"
        )
    };
    let params = |hb: i64, ft: i64| {
        format!(
            "parameterDefinitions:\n- {{ name: HB, type: INT, default: {hb} }}\n\
             - {{ name: FT, type: INT, default: {ft} }}\n"
        )
    };
    let interval = "{{ Param.HB if Param.HB > 0 else null }}";
    let threshold = "{{ Param.FT if Param.FT > 0 else null }}";
    let step_env = |hb: i64, ft: i64, threshold: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
{}steps:
- name: S
  stepEnvironments:
  - name: D
    {}
    script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
",
            params(hb, ft),
            check(interval, threshold)
        )
    };
    let job_env = |hb: i64, ft: i64| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_DAEMON]
name: J
{}jobEnvironments:
- name: D
  {}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
steps:
- name: S
  script: {{ actions: {{ onRun: {{ command: run }} }} }}
",
            params(hb, ft),
            check(interval, threshold)
        )
    };
    let attached = |hb: i64, ft: i64| {
        format!(
            "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_DAEMON]
{}environment:
  name: D
  {}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
",
            params(hb, ft),
            check(interval, threshold)
        )
    };
    let step_path = "steps[0] -> stepEnvironments[0] -> healthCheck -> failureThreshold";
    let rejected = |result: Result<openjd_model::job::Job, String>, path: &str| {
        let err = result.expect_err("expected the threshold to be rejected");
        assert!(
            err.contains(&format!("{path}:\n\t{MESSAGE}")),
            "missing the threshold error in:\n{err}"
        );
        assert_eq!(err.matches(MESSAGE).count(), 1, "{err}");
    };

    // A threshold that resolves to a number beside an interval that
    // resolves to `null`.
    rejected(create(&step_env(0, 3, threshold)), step_path);
    rejected(
        create(&job_env(0, 3)),
        "jobEnvironments[0] -> healthCheck -> failureThreshold",
    );
    rejected(
        create_attached(
            &step_env_job("EXPR", "variables: { A: b }"),
            &[&attached(0, 3)],
        ),
        "EnvironmentTemplate[0] -> environment -> healthCheck -> failureThreshold",
    );
    // A literal threshold counts as a number too, and so do one that
    // resolves to a float, which only the integer target coerces, and one
    // that resolves to a string.
    rejected(create(&step_env(0, 0, "3")), step_path);
    rejected(create(&step_env(0, 0, "{{ 3.0 }}")), step_path);
    rejected(create(&step_env(0, 0, "{{ ''3'' }}")), step_path);
    // An interval that resolves to a number keeps the threshold.
    let job = create(&step_env(5, 3, threshold)).unwrap();
    let env = &job.steps[0].step_environments.as_ref().unwrap()[0];
    assert!(env.health_check.is_some());
    create(&job_env(5, 3)).unwrap();
    create_attached(
        &step_env_job("EXPR", "variables: { A: b }"),
        &[&attached(5, 3)],
    )
    .unwrap();
    // A threshold that resolves to `null` is not provided either, so beside
    // a `null` interval nothing is given.
    create(&step_env(0, 0, threshold)).unwrap();
    create(&job_env(0, 0)).unwrap();
    create_attached(
        &step_env_job("EXPR", "variables: { A: b }"),
        &[&attached(0, 0)],
    )
    .unwrap();
    // An interval that fails its own check has its own error, and the
    // threshold adds none.
    let err = create(&step_env(-1, 3, threshold).replace(
        "Param.HB if Param.HB > 0 else null",
        "Param.HB if Param.HB != 0 else null",
    ))
    .unwrap_err();
    assert!(
        err.contains("steps[0] -> stepEnvironments[0] -> healthCheck -> healthIntervalSeconds:\n\tmust be > 0."),
        "{err}"
    );
    assert!(!err.contains(MESSAGE), "{err}");
    // A threshold that fails its own check adds no second error.
    let err = create(&step_env(0, -2, threshold).replace(
        "Param.FT if Param.FT > 0 else null",
        "Param.FT if Param.FT != 0 else null",
    ))
    .unwrap_err();
    assert!(
        err.contains(
            "steps[0] -> stepEnvironments[0] -> healthCheck -> failureThreshold:\n\tmust be > 0."
        ),
        "{err}"
    );
    assert!(!err.contains(MESSAGE), "{err}");
    // An interval that is `null` whatever the parameters passes template
    // validation (which checks only the fields as written) and is
    // rejected when the Job is created.
    let static_null = step_env(0, 3, "3").replace(interval, "{{ null }}");
    expect_job_ok(&static_null);
    rejected(create(&static_null), step_path);
}

/// Template validation of an Environment Template rejects a daemon's
/// `STDOUT` `failureThreshold` given without `healthIntervalSeconds`, as it
/// does in a Job Template ([`health_check_numbers_and_stdout_rules`]).
#[test]
fn an_environment_template_daemon_gives_failure_threshold_only_with_an_interval() {
    let et = |check: &str| {
        yaml_val(&format!(
            "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_DAEMON]
environment:
  name: D
  healthCheck: {check}
  script: {{ actions: {{ onDaemonRun: {{ command: s }} }} }}
"
        ))
    };
    let err = decode_environment_template(
        et("{ type: STDOUT, failureThreshold: 2 }"),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains(
            "environment -> healthCheck -> failureThreshold:\n\ta STDOUT health check gives \
             failureThreshold only together with healthIntervalSeconds; without a heartbeat \
             interval there is no probe for it to count."
        ),
        "{err}"
    );
    decode_environment_template(
        et("{ type: STDOUT, healthIntervalSeconds: 5, failureThreshold: 2 }"),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap();
}

/// The results of job creation and of `check_environment_templates` for
/// `jt` with `ets` attached, which must be the same.
fn edited_creation_result(
    jt: &openjd_model::template::JobTemplate,
    ets: &[openjd_model::template::EnvironmentTemplate],
) -> Result<(), String> {
    let attached: Vec<openjd_model::AttachedEnvironmentTemplate<'_>> =
        ets.iter().map(Into::into).collect();
    let dir = std::env::temp_dir();
    let dir = dir.to_str().unwrap();
    let processed = preprocess_job_parameters(
        jt,
        &Default::default(),
        &attached,
        &PathParameterOptions::new(dir, dir),
    )
    .unwrap();
    let created = create_job(jt, &attached, &processed, &jt.default_validation_context())
        .map(|_| ())
        .map_err(|e| e.to_string());
    let checked =
        openjd_model::check_environment_templates(jt, &attached, &jt.default_validation_context())
            .map(|_| ())
            .map_err(|e| e.to_string());
    assert_eq!(checked, created);
    created
}

/// The error of [`edited_creation_result`], which must fail.
fn edited_creation_err(
    jt: &openjd_model::template::JobTemplate,
    ets: &[openjd_model::template::EnvironmentTemplate],
) -> String {
    edited_creation_result(jt, ets).expect_err("expected a job creation error")
}

/// An Environment Template whose Environment `name` defines a daemon with
/// `ports`, in a document that lists `exts`.
fn daemon_env_template(
    exts: &str,
    name: &str,
    ports: &str,
) -> openjd_model::template::EnvironmentTemplate {
    decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\nextensions: [{exts}]\n\
             environment:\n  name: {name}\n  ports: {ports}\n  healthCheck: {{ type: STDOUT }}\n  \
             script: {{ actions: {{ onDaemonRun: {{ command: serve }} }} }}\n"
        )),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap()
}

/// Job creation checks each document's daemon port names under that
/// document's own identifier length limit (512 with `FEATURE_BUNDLE_1`, 64
/// without), and, as template validation does, reports a `ports` list over
/// its cap of 10 by its count alone.
#[test]
fn job_creation_checks_edited_daemon_port_names_under_each_documents_limits() {
    let long = "a".repeat(100);
    let edit_step_port = |jt: &mut openjd_model::template::JobTemplate, name: &str| {
        jt.steps[0].step_environments.as_mut().unwrap()[0]
            .ports
            .as_mut()
            .unwrap()[0]
            .name = name.to_string();
    };
    let edit_attached_port = |et: &mut openjd_model::template::EnvironmentTemplate| {
        et.environment.as_mut().unwrap().ports.as_mut().unwrap()[0].name = "a".repeat(100);
    };
    let limit_err = |path: &str, max: usize| {
        format!(
            "{path} -> ports[0] -> name:\n\t'{long}' is not a valid port name: it must match \
             [A-Za-z_][A-Za-z0-9_]* and be at most {max} characters (Template Schemas §7.1)."
        )
    };
    let daemon = format!("ports: [{{ name: main }}]\n{STDOUT_DAEMON}");

    // The Job Template allows 512, the attachment 64.
    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON, FEATURE_BUNDLE_1", &daemon));
    edit_step_port(&mut jt, &long);
    let mut et = daemon_env_template("EXPR, ENV_DAEMON", "A", "[{ name: main }]");
    edit_attached_port(&mut et);
    assert_eq!(
        edited_creation_err(&jt, &[et]),
        format!(
            "Model validation error: 1 validation error for Submission\n{}",
            limit_err("EnvironmentTemplate[0] -> environment", 64)
        )
    );

    // The reverse: the Job Template allows 64, the attachment 512.
    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon));
    edit_step_port(&mut jt, &long);
    let mut et = daemon_env_template(
        "EXPR, ENV_DAEMON, FEATURE_BUNDLE_1",
        "A",
        "[{ name: main }]",
    );
    edit_attached_port(&mut et);
    assert_eq!(
        edited_creation_err(&jt, &[et]),
        format!(
            "Model validation error: 1 validation error for Submission\n{}",
            limit_err("JobTemplate -> steps[0] -> stepEnvironments[0]", 64)
        )
    );

    // Eleven ports, each edited to a name that is no identifier: the list
    // gets only the count error, as in pass 13, and no name is checked.
    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon));
    jt.steps[0].step_environments.as_mut().unwrap()[0].ports = Some(
        (0..11)
            .map(|i| {
                let mut port = jt.steps[0].step_environments.as_ref().unwrap()[0]
                    .ports
                    .as_ref()
                    .unwrap()[0]
                    .clone();
                port.name = format!("{i}x");
                port
            })
            .collect(),
    );
    assert_eq!(
        edited_creation_err(&jt, &[]),
        "Model validation error: 1 validation error for JobTemplate\n\
         steps[0] -> stepEnvironments[0] -> ports:\n\tmust not contain more than 10 elements."
    );
    // Ten are each checked.
    jt.steps[0].step_environments.as_mut().unwrap()[0]
        .ports
        .as_mut()
        .unwrap()
        .truncate(10);
    let err = edited_creation_err(&jt, &[]);
    assert!(
        err.starts_with("Model validation error: 10 validation errors for JobTemplate\n"),
        "{err}"
    );
}

/// A daemon port name that breaks the `<Identifier>` rule in a template
/// edited after it was decoded (`main.port` nests under `main`, `1x` is no
/// identifier) is reported by job creation and by
/// `check_environment_templates` at its path, with template validation's
/// message, as a Service's port is: in a `jobEnvironments` entry, a
/// `stepEnvironments` entry and an attached Environment Template.
#[test]
fn job_creation_reports_an_edited_daemon_port_name_at_its_path() {
    let daemon = format!("ports: [{{ name: main }}, {{ name: aux }}]\n{STDOUT_DAEMON}");
    let msg = |path: &str, name: &str| {
        format!(
            "{path} -> ports[1] -> name:\n\t'{name}' is not a valid port name: it must match \
             [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1)."
        )
    };

    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon));
    jt.steps[0].step_environments.as_mut().unwrap()[0]
        .ports
        .as_mut()
        .unwrap()[1]
        .name = "main.port".to_string();
    assert_eq!(
        edited_creation_err(&jt, &[]),
        format!(
            "Model validation error: 1 validation error for JobTemplate\n{}",
            msg("steps[0] -> stepEnvironments[0]", "main.port")
        )
    );

    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon).replacen(
        "steps:\n",
        &format!(
            "jobEnvironments:\n- name: J\n{}\nsteps:\n",
            daemon
                .lines()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        1,
    ));
    jt.job_environments.as_mut().unwrap()[0]
        .ports
        .as_mut()
        .unwrap()[1]
        .name = "1x".to_string();
    let mut et = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_DAEMON]\n\
             environment:\n  name: A\n{}\n",
            daemon
                .lines()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n")
        )),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap();
    et.environment.as_mut().unwrap().ports.as_mut().unwrap()[1].name = "main.port".to_string();
    assert_eq!(
        edited_creation_err(&jt, std::slice::from_ref(&et)),
        format!(
            "Model validation error: 2 validation errors for Submission\n{}\n{}",
            msg("JobTemplate -> jobEnvironments[0]", "1x"),
            msg("EnvironmentTemplate[0] -> environment", "main.port")
        )
    );

    // Each attachment's errors are filed with that attachment's other check
    // failures: here the first attachment's Service name, which is
    // reported before its daemon port, then the second attachment's port.
    let daemon_et = |name: &str, services: &str| {
        let mut et = decode_environment_template(
            yaml_val(&format!(
                "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_DAEMON, ENV_PARAMS, SERVICE]\n\
                 environment:\n  name: {name}\n{}\n{services}",
                daemon
                    .lines()
                    .map(|l| format!("  {l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )),
            Some(DAEMON_EXTS),
            &CallerLimits::default(),
        )
        .unwrap();
        et.environment.as_mut().unwrap().ports.as_mut().unwrap()[1].name = "main.port".to_string();
        et
    };
    let mut first = daemon_et(
        "A",
        "services:\n- {name: S, ports: [{name: p}], script: {actions: {onRun: {command: run}}}}\n",
    );
    first.services.as_mut().unwrap()[0].name = "1x".to_string();
    let second = daemon_et("B", "");
    let jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", STDOUT_DAEMON));
    assert_eq!(
        edited_creation_err(&jt, &[first, second]),
        format!(
            "Model validation error: 3 validation errors for Submission\n\
             EnvironmentTemplate[0] -> services[0] -> name:\n\t'1x' is not a valid identifier.\n{}\n{}",
            msg("EnvironmentTemplate[0] -> environment", "main.port"),
            msg("EnvironmentTemplate[1] -> environment", "main.port")
        )
    );
}

/// A daemon `ports` list edited after decoding to be empty, or to repeat a
/// name, breaks §4.6 constraint 3, and job creation and
/// `check_environment_templates` reject it with template validation's
/// messages, at the list or at the later entry: in a `stepEnvironments`
/// entry, a `jobEnvironments` entry and an attached Environment Template.
/// A repeated name that is also no identifier gets both errors, in pass
/// 13's order.
#[test]
fn job_creation_rejects_an_edited_empty_or_repeating_daemon_ports_list() {
    let daemon = format!("ports: [{{ name: main }}, {{ name: aux }}]\n{STDOUT_DAEMON}");
    let indented = || {
        daemon
            .lines()
            .map(|l| format!("  {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let step_ports = |jt: &mut openjd_model::template::JobTemplate| {
        jt.steps[0].step_environments.as_mut().unwrap()[0]
            .ports
            .as_mut()
            .unwrap()
            .clone()
    };
    let set_step_ports =
        |jt: &mut openjd_model::template::JobTemplate,
         ports: Vec<openjd_model::template::EnvironmentDaemonPort>| {
            jt.steps[0].step_environments.as_mut().unwrap()[0].ports = Some(ports);
        };

    // Empty, in a Step Environment.
    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon));
    set_step_ports(&mut jt, Vec::new());
    assert_eq!(
        edited_creation_err(&jt, &[]),
        "Model validation error: 1 validation error for JobTemplate\n\
         steps[0] -> stepEnvironments[0] -> ports:\n\tif provided, must not be empty."
    );

    // A repeated name, then one that is also no identifier.
    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon));
    let mut ports = step_ports(&mut jt);
    ports[1].name = "main".to_string();
    ports.push(ports[0].clone());
    ports.push(ports[0].clone());
    ports[2].name = "1x".to_string();
    ports[3].name = "1x".to_string();
    set_step_ports(&mut jt, ports);
    assert_eq!(
        edited_creation_err(&jt, &[]),
        "Model validation error: 4 validation errors for JobTemplate\n\
         steps[0] -> stepEnvironments[0] -> ports[1]:\n\tduplicate port name 'main'.\n\
         steps[0] -> stepEnvironments[0] -> ports[2] -> name:\n\t'1x' is not a valid port name: \
         it must match [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1).\n\
         steps[0] -> stepEnvironments[0] -> ports[3]:\n\tduplicate port name '1x'.\n\
         steps[0] -> stepEnvironments[0] -> ports[3] -> name:\n\t'1x' is not a valid port name: \
         it must match [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1)."
    );

    // An empty list in a Job Environment and a repeated name in an attached
    // Environment Template.
    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon).replacen(
        "steps:\n",
        &format!("jobEnvironments:\n- name: J\n{}\nsteps:\n", indented()),
        1,
    ));
    jt.job_environments.as_mut().unwrap()[0].ports = Some(Vec::new());
    let mut et = daemon_env_template("EXPR, ENV_DAEMON", "A", "[{ name: main }, { name: aux }]");
    et.environment.as_mut().unwrap().ports.as_mut().unwrap()[1].name = "main".to_string();
    assert_eq!(
        edited_creation_err(&jt, &[et]),
        "Model validation error: 2 validation errors for Submission\n\
         JobTemplate -> jobEnvironments[0] -> ports:\n\tif provided, must not be empty.\n\
         EnvironmentTemplate[0] -> environment -> ports[1]:\n\tduplicate port name 'main'."
    );
}

/// The daemon `ports` lists of one document share one cap at job creation,
/// as a list's Service ports do (Q14): the findings of the first ten
/// entries or lists with one are reported, in written order across the
/// `jobEnvironments` and every Step's `stepEnvironments`, and the rest are
/// counted in one error at the Job Template. A list's own error (empty, or
/// over 10) counts as one, as does each port with errors, however many it
/// has. An attachment's cap is its own.
#[test]
fn job_creation_caps_the_edited_daemon_port_findings_of_each_document() {
    let daemon = format!("ports: [{{ name: main }}]\n{STDOUT_DAEMON}");
    let base = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", &daemon));
    let env = base.steps[0].step_environments.as_ref().unwrap()[0].clone();
    let port = env.ports.as_ref().unwrap()[0].clone();
    let named = |names: &[&str]| -> Vec<openjd_model::template::EnvironmentDaemonPort> {
        names
            .iter()
            .map(|n| {
                let mut p = port.clone();
                p.name = (*n).to_string();
                p
            })
            .collect()
    };
    let with_ports = |name: &str, ports: Vec<openjd_model::template::EnvironmentDaemonPort>| {
        let mut e = env.clone();
        e.name = name.to_string();
        e.ports = Some(ports);
        e
    };
    let bad = |i: usize| format!("{i}x");
    let bad_msg = |path: &str, i: usize| {
        format!(
            "{path} -> name:\n\t'{i}x' is not a valid port name: it must match \
             [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1)."
        )
    };

    // A Job Environment with an empty list (1), a Step Environment of Step
    // 0 with a name that is no identifier and the same name again (2 entries,
    // 3 errors) and 6 more such names (6), then Step 1's with 11 ports (1,
    // the 10th finding),
    // then Step 2's with 3 bad names and an empty list in a fourth Step
    // (counted: 4).
    let mut jt = base.clone();
    jt.job_environments = Some(vec![with_ports("J", Vec::new())]);
    let mut first: Vec<String> = vec!["0x".to_string(), "0x".to_string()];
    first.extend((1..=6).map(bad));
    let first: Vec<&str> = first.iter().map(String::as_str).collect();
    jt.steps[0].step_environments = Some(vec![with_ports("D0", named(&first))]);
    let mut steps = vec![jt.steps[0].clone(); 4];
    for (i, step) in steps.iter_mut().enumerate() {
        step.name = format!("S{i}");
    }
    steps[1].step_environments = Some(vec![with_ports("D1", named(&["a"; 11]))]);
    steps[2].step_environments = Some(vec![with_ports("D2", named(&["9x", "9x", "1y"]))]);
    steps[3].step_environments = Some(vec![with_ports("D3", Vec::new())]);
    jt.steps = steps;
    let step0 = "steps[0] -> stepEnvironments[0] -> ports";
    let mut expected = vec![
        "jobEnvironments[0] -> ports:\n\tif provided, must not be empty.".to_string(),
        bad_msg(&format!("{step0}[0]"), 0),
        format!("{step0}[1]:\n\tduplicate port name '0x'."),
        bad_msg(&format!("{step0}[1]"), 0),
    ];
    expected.extend((1..=6).map(|i| bad_msg(&format!("{step0}[{}]", i + 1), i)));
    expected.push(
        "steps[1] -> stepEnvironments[0] -> ports:\n\tmust not contain more than 10 elements."
            .to_string(),
    );
    expected.push("JobTemplate: and 4 more invalid daemon ports or port lists.".to_string());
    let err = edited_creation_err(&jt, &[]);
    assert_eq!(
        err,
        format!(
            "Model validation error: {} validation errors for JobTemplate\n{}",
            expected.len(),
            expected.join("\n")
        )
    );

    // Many Steps, each with an empty list: the errors stay at eleven.
    let mut jt = base.clone();
    let mut step = jt.steps[0].clone();
    step.step_environments = Some(vec![with_ports("D", Vec::new())]);
    jt.steps = (0..5000)
        .map(|i| {
            let mut s = step.clone();
            s.name = format!("S{i}");
            s
        })
        .collect();
    let err = edited_creation_err(&jt, &[]);
    assert!(
        err.starts_with("Model validation error: 11 validation errors for JobTemplate\n"),
        "{}",
        &err[..err.len().min(2000)]
    );
    assert!(
        err.ends_with("\nJobTemplate: and 4990 more invalid daemon ports or port lists."),
        "{}",
        &err[err.len().saturating_sub(2000)..]
    );

    // An attachment's findings are not counted in the Job Template's cap,
    // and each document's count is filed with that document's errors.
    let mut jt = base.clone();
    jt.steps = (0..11)
        .map(|i| {
            let mut s = step.clone();
            s.name = format!("S{i}");
            s
        })
        .collect();
    let mut et = daemon_env_template("EXPR, ENV_DAEMON", "A", "[{ name: main }]");
    et.environment.as_mut().unwrap().ports = Some(Vec::new());
    let err = edited_creation_err(&jt, &[et]);
    assert!(
        err.starts_with("Model validation error: 12 validation errors for Submission\n"),
        "{err}"
    );
    assert!(
        err.ends_with(
            "JobTemplate -> steps[9] -> stepEnvironments[0] -> ports:\n\tif provided, must not be \
             empty.\nJobTemplate:\n\tand 1 more invalid daemon ports or port lists.\n\
             EnvironmentTemplate[0] -> environment -> ports:\n\tif provided, must not be empty."
        ),
        "{err}"
    );
}

/// A daemon's `TCP_CONNECT` health check edited after decoding to break §4
/// item 13 constraint 1 or §9.4 item 2 (§4.6 constraint 4) is rejected by
/// job creation and `check_environment_templates` with template
/// validation's messages: a `ports` list that is empty, repeats a name, or
/// names a port the Environment does not declare or that is not TCP, and a
/// check with no TCP port to probe. Each daemon's errors are one finding,
/// and the daemons of one document share one cap (Q14); an attachment's
/// cap is its own.
#[test]
fn job_creation_rejects_an_edited_daemon_health_check_port_list() {
    let daemon = "ports: [{ name: main }, { name: stats, protocol: UDP }]
healthCheck: { type: TCP_CONNECT, ports: [main] }
script:
  actions:
    onDaemonRun: { command: serve }";
    let base = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", daemon));
    let env = base.steps[0].step_environments.as_ref().unwrap()[0].clone();
    let probing = |names: &[&str]| {
        let mut e = env.clone();
        if let Some(ServiceHealthCheck::TcpConnect { ports, .. }) = e.health_check.as_mut() {
            *ports = Some(names.iter().map(|n| (*n).to_string()).collect());
        }
        e
    };
    let hc = "steps[0] -> stepEnvironments[0] -> healthCheck";

    // An empty list.
    let mut jt = base.clone();
    jt.steps[0].step_environments = Some(vec![probing(&[])]);
    assert_eq!(
        edited_creation_err(&jt, &[]),
        format!(
            "Model validation error: 1 validation error for JobTemplate\n\
             {hc} -> ports:\n\tif provided, must not be empty."
        )
    );

    // A repeated name, a UDP port and an undeclared one, in pass 13's order
    // and with its messages.
    let mut jt = base.clone();
    jt.steps[0].step_environments = Some(vec![probing(&["main", "main", "stats", "nope"])]);
    let pass13 = job_result(&step_env_job(
        "EXPR, ENV_DAEMON",
        &daemon.replace("ports: [main]", "ports: [main, main, stats, nope]"),
    ))
    .expect_err("template validation rejects the same list");
    let created = edited_creation_err(&jt, &[]);
    assert!(
        created.starts_with("Model validation error: 3 validation errors for JobTemplate\n"),
        "{created}"
    );
    for line in [
        format!("{hc} -> ports[1]:\n\tduplicate port name 'main'."),
        format!("{hc} -> ports[2]:"),
        format!("{hc} -> ports[3]:"),
    ] {
        assert!(created.contains(&line), "{line}\n{created}");
    }
    let body = |e: &str| e.split_once('\n').map(|(_, b)| b.to_string()).unwrap();
    assert_eq!(body(&created), body(&pass13), "{pass13}");

    // A repeated daemon port and a bad health-check list on one daemon: the
    // `ports` errors come first, as in pass 13.
    let mut jt = base.clone();
    let mut e = probing(&["main", "nope"]);
    e.ports.as_mut().unwrap()[1].name = "main".to_string();
    jt.steps[0].step_environments = Some(vec![e]);
    let pass13 = job_result(&step_env_job(
        "EXPR, ENV_DAEMON",
        &daemon
            .replace("name: stats", "name: main")
            .replace("ports: [main]", "ports: [main, nope]"),
    ))
    .expect_err("template validation rejects the same Environment");
    let created = edited_creation_err(&jt, &[]);
    assert!(
        created.starts_with("Model validation error: 2 validation errors for JobTemplate\n"),
        "{created}"
    );
    assert_eq!(body(&created), body(&pass13), "{pass13}");

    // `ports` removed beside a probe list: the no-TCP-port error, then the
    // list's, in pass 13's order.
    let mut jt = base.clone();
    let mut e = probing(&["x"]);
    e.ports = None;
    jt.steps[0].step_environments = Some(vec![e]);
    let pass13 = job_result(&step_env_job(
        "EXPR, ENV_DAEMON",
        &daemon
            .replace(
                "ports: [{ name: main }, { name: stats, protocol: UDP }]\n",
                "",
            )
            .replace("ports: [main]", "ports: [x]"),
    ))
    .expect_err("template validation rejects the same Environment");
    let created = edited_creation_err(&jt, &[]);
    assert!(
        created.starts_with("Model validation error: 2 validation errors for JobTemplate\n"),
        "{created}"
    );
    assert_eq!(body(&created), body(&pass13), "{pass13}");

    // No TCP port to probe: the only TCP port made UDP.
    let mut jt = base.clone();
    let mut e = env.clone();
    if let Some(ServiceHealthCheck::TcpConnect { ports, .. }) = e.health_check.as_mut() {
        *ports = None;
    }
    e.ports.as_mut().unwrap()[0].protocol = ServicePortProtocol::Udp;
    jt.steps[0].step_environments = Some(vec![e]);
    assert_eq!(
        edited_creation_err(&jt, &[]),
        format!(
            "Model validation error: 1 validation error for JobTemplate\n\
             {hc}:\n\ta TCP_CONNECT health check has no TCP port to probe: the Environment \
             declares no port with protocol TCP, so a healthCheck of type STDOUT or COMMAND is \
             required (Template Schemas §4 item 13 constraint 1)."
        )
    );

    // An Environment edited to define no daemon is not rechecked, whatever
    // its health check: pass 13 reports its fields as constraint 2 errors
    // instead, and job creation does not recheck that rule.
    let mut jt = base.clone();
    let mut e = env.clone();
    e.script.as_mut().unwrap().actions.on_daemon_run = None;
    e.script.as_mut().unwrap().actions.on_enter = Some(
        base.steps[0]
            .script
            .as_ref()
            .unwrap()
            .actions
            .on_run
            .clone(),
    );
    e.ports.as_mut().unwrap()[0].protocol = ServicePortProtocol::Udp;
    jt.steps[0].step_environments = Some(vec![e]);
    assert_eq!(edited_creation_result(&jt, &[]), Ok(()));

    // Twelve Steps, each with an empty list: ten reported, two counted at
    // the Job Template; an attachment's own finding follows it.
    let mut jt = base.clone();
    let mut step = jt.steps[0].clone();
    step.step_environments = Some(vec![probing(&[])]);
    jt.steps = (0..12)
        .map(|i| {
            let mut s = step.clone();
            s.name = format!("S{i}");
            s
        })
        .collect();
    let mut et = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_DAEMON]\n\
             environment:\n  name: A\n{}\n",
            daemon
                .lines()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n")
        )),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap();
    if let Some(ServiceHealthCheck::TcpConnect { ports, .. }) =
        et.environment.as_mut().unwrap().health_check.as_mut()
    {
        *ports = Some(Vec::new());
    }
    let err = edited_creation_err(&jt, &[et]);
    assert!(
        err.starts_with("Model validation error: 12 validation errors for Submission\n"),
        "{err}"
    );
    assert!(
        err.ends_with(
            "JobTemplate -> steps[9] -> stepEnvironments[0] -> healthCheck -> ports:\n\tif \
             provided, must not be empty.\nJobTemplate:\n\tand 2 more daemons with invalid \
             health checks.\nEnvironmentTemplate[0] -> environment -> healthCheck -> \
             ports:\n\tif provided, must not be empty."
        ),
        "{err}"
    );

    // Eleven Steps whose daemon has an empty `ports` list and an empty
    // probe list: each cap counts one, the `ports` count first.
    let mut e = probing(&[]);
    e.ports = Some(Vec::new());
    step.step_environments = Some(vec![e]);
    let mut jt = base.clone();
    jt.steps = (0..11)
        .map(|i| {
            let mut s = step.clone();
            s.name = format!("S{i}");
            s
        })
        .collect();
    let err = edited_creation_err(&jt, &[]);
    assert!(
        err.ends_with(
            "JobTemplate: and 1 more invalid daemon ports or port lists.\nJobTemplate: and 1 \
             more daemons with invalid health checks."
        ),
        "{}",
        &err[err.len().saturating_sub(2000)..]
    );
}

/// The resolved-value rule a daemon shares with a Service
/// (`check_resolved_stdout_failure_threshold`) is about a `STDOUT` health
/// check only: a `COMMAND` or `TCP_CONNECT` health check whose
/// `healthIntervalSeconds` resolves to `null` beside a `failureThreshold` is
/// accepted by job creation and by `check_environment_templates`, for a
/// Service and for a daemon alike.
#[test]
fn the_resolved_failure_threshold_rule_is_for_a_stdout_health_check_only() {
    let interval = "\"{{ null if len(Job.EnvNames) > 0 else 5 }}\"";
    for (hc_type, svc_probe, daemon_probe) in [
        (
            "COMMAND",
            ", onHealthCheck: {command: probe}",
            ", onDaemonHealthCheck: {command: probe}",
        ),
        ("TCP_CONNECT", "", ""),
    ] {
        let hc =
            format!("{{type: {hc_type}, healthIntervalSeconds: {interval}, failureThreshold: 3}}");
        let service = expect_job_ok(&format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, SERVICE]
name: J
jobEnvironments:
- {{name: E, variables: {{K: v}}}}
services:
- name: S
  ports: [{{name: main}}]
  healthCheck: {hc}
  script: {{actions: {{onRun: {{command: run}}{svc_probe}}}}}
steps:
- name: A
  dependencies: [{{service: S}}]
  script: {{actions: {{onRun: {{command: run}}}}}}
"
        ));
        assert_eq!(edited_creation_result(&service, &[]), Ok(()), "{hc_type}");
        let daemon = expect_job_ok(&format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, ENV_DAEMON]
name: J
jobEnvironments:
- name: D
  ports: [{{name: main}}]
  healthCheck: {hc}
  script: {{actions: {{onDaemonRun: {{command: d}}{daemon_probe}}}}}
steps:
- name: A
  script: {{actions: {{onRun: {{command: run}}}}}}
"
        ));
        assert_eq!(edited_creation_result(&daemon, &[]), Ok(()), "{hc_type}");
    }
}

/// A repeated daemon port name is echoed shortened to 64 characters, as a
/// Service's `ports` messages echo it, so a long name repeated in many
/// ports cannot make the message grow with the name (Q14): by template
/// validation, and by job creation's recheck of an edited template.
#[test]
fn a_repeated_daemon_port_name_is_echoed_shortened() {
    let long = "a".repeat(100);
    let shortened = format!("{}...", "a".repeat(64));
    let daemon = format!("ports: [{{ name: {long} }}, {{ name: {long} }}]\n{STDOUT_DAEMON}");
    expect_job_errors(
        &step_env_job("EXPR, ENV_DAEMON, FEATURE_BUNDLE_1", &daemon),
        &[&format!(
            "steps[0] -> stepEnvironments[0] -> ports[1]:\n\tduplicate port name '{shortened}'."
        )],
    );
    let daemon = format!("ports: [{{ name: main }}, {{ name: aux }}]\n{STDOUT_DAEMON}");
    let mut jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON, FEATURE_BUNDLE_1", &daemon));
    for port in jt.steps[0].step_environments.as_mut().unwrap()[0]
        .ports
        .as_mut()
        .unwrap()
    {
        port.name = long.clone();
    }
    assert_eq!(
        edited_creation_err(&jt, &[]),
        format!(
            "Model validation error: 1 validation error for JobTemplate\n\
             steps[0] -> stepEnvironments[0] -> ports[1]:\n\tduplicate port name '{shortened}'."
        )
    );
}

// ── Job creation's recheck of an edited daemon's health check ───────

/// The daemon body `daemon`, as a `stepEnvironments` entry of a Job
/// Template and as an Environment Template's `environment`, both decoded,
/// so a test can edit either.
fn decoded_daemon_documents(
    daemon: &str,
) -> (
    openjd_model::template::JobTemplate,
    openjd_model::template::EnvironmentTemplate,
) {
    let jt = expect_job_ok(&step_env_job("EXPR, ENV_DAEMON", daemon));
    let body = daemon
        .lines()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    let et = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_DAEMON]\n\
             environment:\n  name: A\n{body}\n"
        )),
        Some(DAEMON_EXTS),
        &CallerLimits::default(),
    )
    .unwrap();
    (jt, et)
}

/// What job creation and `check_environment_templates` (which
/// [`edited_creation_result`] requires to agree) give for the daemon
/// `daemon` edited by `edit`: once in the Job Template's
/// `stepEnvironments`, once in an attached Environment Template. Each is
/// `Ok(())` or the whole error text.
fn edited_daemon_results(
    daemon: &str,
    edit: impl Fn(&mut openjd_model::template::Environment),
) -> [Result<(), String>; 2] {
    let (jt, et) = decoded_daemon_documents(daemon);
    let mut in_step = jt.clone();
    edit(&mut in_step.steps[0].step_environments.as_mut().unwrap()[0]);
    let mut attached = et.clone();
    edit(attached.environment.as_mut().unwrap());
    [
        edited_creation_result(&in_step, &[]),
        edited_creation_result(&jt, &[attached]),
    ]
}

/// The errors [`edited_daemon_results`] must give when the edit breaks one
/// rule, reported as `message` at `field` (a path under the Environment,
/// such as `healthCheck`, or empty for the Environment itself), with pass
/// 13's message.
fn one_edited_daemon_error(field: &str, message: &str) -> [Result<(), String>; 2] {
    let at = |env: &str| {
        if field.is_empty() {
            env.to_string()
        } else {
            format!("{env} -> {field}")
        }
    };
    [
        Err(format!(
            "Model validation error: 1 validation error for JobTemplate\n{}:\n\t{message}",
            at("steps[0] -> stepEnvironments[0]")
        )),
        Err(format!(
            "Model validation error: 1 validation error for Submission\n{}:\n\t{message}",
            at("EnvironmentTemplate[0] -> environment")
        )),
    ]
}

const COMMAND_DAEMON: &str = "healthCheck: { type: COMMAND }
script:
  actions:
    onDaemonRun: { command: serve }
    onDaemonHealthCheck: { command: probe }";

const NO_HEALTH_CHECK_MESSAGE: &str = "must be provided on an Environment whose script defines \
     onDaemonRun; a daemon's health check has no default (Template Schemas §4 item 13, §4.6 \
     constraint 2).";

/// Template Schemas §4.6 constraint 2: a daemon edited to have no
/// `healthCheck` is rejected by job creation and by
/// `check_environment_templates`, with pass 13's message, in a Job
/// Template and in an Environment Template. As in pass 13, nothing else of
/// the health check is checked then: a `COMMAND` daemon's
/// `onDaemonHealthCheck` left behind is not reported as well.
#[test]
fn job_creation_rejects_an_edited_daemon_with_no_health_check() {
    for daemon in [STDOUT_DAEMON, COMMAND_DAEMON] {
        assert_eq!(
            edited_daemon_results(daemon, |env| env.health_check = None),
            one_edited_daemon_error("healthCheck", NO_HEALTH_CHECK_MESSAGE),
            "{daemon}"
        );
    }
    // An Environment edited to define no daemon is not rechecked, with no
    // health check, or with a COMMAND check and no onDaemonHealthCheck.
    assert_eq!(
        edited_daemon_results(STDOUT_DAEMON, |env| {
            env.health_check = None;
            let actions = &mut env.script.as_mut().unwrap().actions;
            actions.on_enter = actions.on_daemon_run.take();
        }),
        [Ok(()), Ok(())]
    );
    assert_eq!(
        edited_daemon_results(COMMAND_DAEMON, |env| {
            let actions = &mut env.script.as_mut().unwrap().actions;
            actions.on_enter = actions.on_daemon_run.take();
            actions.on_daemon_health_check = None;
        }),
        [Ok(()), Ok(())]
    );
}

/// Template Schemas §4.6 constraint 4: a daemon edited to have a `COMMAND`
/// health check and no `onDaemonHealthCheck`, or an `onDaemonHealthCheck`
/// beside a check of another type, is rejected by job creation and by
/// `check_environment_templates`, with pass 13's messages.
#[test]
fn job_creation_rejects_an_edited_daemon_probe_that_does_not_match_its_check() {
    assert_eq!(
        edited_daemon_results(COMMAND_DAEMON, |env| {
            env.script.as_mut().unwrap().actions.on_daemon_health_check = None;
        }),
        one_edited_daemon_error(
            "script -> actions",
            "onDaemonHealthCheck must be defined when healthCheck.type is COMMAND (Template \
             Schemas §4.6 constraint 4)."
        )
    );
    assert_eq!(
        edited_daemon_results(STDOUT_DAEMON, |env| {
            let actions = &mut env.script.as_mut().unwrap().actions;
            actions.on_daemon_health_check = actions.on_daemon_run.clone();
        }),
        one_edited_daemon_error(
            "script -> actions -> onDaemonHealthCheck",
            "onDaemonHealthCheck must not be defined when healthCheck.type is STDOUT (Template \
             Schemas §4.6 constraint 4)."
        )
    );
}

/// The four numbers of a decoded `COMMAND` health check, each `5`.
const COMMAND_NUMBERS_DAEMON: &str = "healthCheck:
  type: COMMAND
  readinessIntervalSeconds: 5
  readinessTimeoutSeconds: 5
  healthIntervalSeconds: 5
  failureThreshold: 5
script:
  actions:
    onDaemonRun: { command: serve }
    onDaemonHealthCheck: { command: probe }";

/// Set the numeric field `field` of `env`'s health check to `text`.
fn set_health_number(env: &mut openjd_model::template::Environment, field: &str, text: &str) {
    let value = Some(openjd_model::FormatString::new(text).unwrap());
    let Some(ServiceHealthCheck::Command {
        readiness_interval_seconds,
        readiness_timeout_seconds,
        health_interval_seconds,
        failure_threshold,
    }) = env.health_check.as_mut()
    else {
        panic!("a COMMAND health check");
    };
    match field {
        "readinessIntervalSeconds" => *readiness_interval_seconds = value,
        "readinessTimeoutSeconds" => *readiness_timeout_seconds = value,
        "healthIntervalSeconds" => *health_interval_seconds = value,
        _ => *failure_threshold = value,
    }
}

/// Template Schemas §4.6 constraint 4 with §9.4 items 3 to 6: a daemon's
/// health-check number edited to a literal that is not a `<posinteger>`
/// is rejected by job creation and by `check_environment_templates`, with
/// pass 13's messages, each field on its own; one that reads an
/// expression is the resolved-value check's, which reports it once.
#[test]
fn job_creation_rejects_an_edited_daemon_health_check_number() {
    for field in [
        "readinessIntervalSeconds",
        "readinessTimeoutSeconds",
        "healthIntervalSeconds",
        "failureThreshold",
    ] {
        for (text, message) in [
            ("0", "must be > 0."),
            ("-3", "must be > 0."),
            ("x", "must be an integer."),
            (
                "99999999999999999999",
                "must be at most 9223372036854775807.",
            ),
        ] {
            assert_eq!(
                edited_daemon_results(COMMAND_NUMBERS_DAEMON, |env| {
                    set_health_number(env, field, text)
                }),
                one_edited_daemon_error(&format!("healthCheck -> {field}"), message),
                "{field}: {text}"
            );
        }
    }
    assert_eq!(
        edited_daemon_results(COMMAND_NUMBERS_DAEMON, |env| {
            set_health_number(env, "failureThreshold", "{{ 0 }}")
        }),
        one_edited_daemon_error("healthCheck -> failureThreshold", "must be > 0.")
    );
}

/// Template Schemas §9.4 item 6, which §4.6 constraint 4 applies to a
/// daemon: a `STDOUT` check edited to drop `healthIntervalSeconds` beside a
/// literal `failureThreshold` is rejected by job creation and by
/// `check_environment_templates`, with pass 13's message; dropping both is
/// accepted.
#[test]
fn job_creation_rejects_an_edited_stdout_threshold_without_an_interval() {
    let daemon = "healthCheck: { type: STDOUT, healthIntervalSeconds: 5, failureThreshold: 2 }
script:
  actions:
    onDaemonRun: { command: serve }";
    let drop_interval = |also_threshold: bool| {
        move |env: &mut openjd_model::template::Environment| {
            let Some(ServiceHealthCheck::Stdout {
                health_interval_seconds,
                failure_threshold,
                ..
            }) = env.health_check.as_mut()
            else {
                panic!("a STDOUT health check");
            };
            *health_interval_seconds = None;
            if also_threshold {
                *failure_threshold = None;
            }
        }
    };
    assert_eq!(
        edited_daemon_results(daemon, drop_interval(false)),
        one_edited_daemon_error(
            "healthCheck -> failureThreshold",
            "a STDOUT health check gives failureThreshold only together with \
             healthIntervalSeconds; without a heartbeat interval there is no probe for it to \
             count."
        )
    );
    assert_eq!(
        edited_daemon_results(daemon, drop_interval(true)),
        [Ok(()), Ok(())]
    );
}

/// The edited health-check findings of one document share a cap of ten
/// daemons per kind, the health check's own rules and the
/// `onDaemonHealthCheck` rule each, counted after the `ports` and
/// health-check port counts at the Job Template; an attachment's cap is its
/// own (Q14).
#[test]
fn job_creation_caps_the_edited_daemon_health_check_findings_of_each_document() {
    let (base, et) = decoded_daemon_documents(COMMAND_DAEMON);
    let steps = |n: usize, edit: &dyn Fn(&mut openjd_model::template::Environment)| {
        let mut jt = base.clone();
        let mut step = jt.steps[0].clone();
        edit(&mut step.step_environments.as_mut().unwrap()[0]);
        jt.steps = (0..n)
            .map(|i| {
                let mut s = step.clone();
                s.name = format!("S{i}");
                s
            })
            .collect();
        jt
    };
    // Twelve daemons with no health check: ten reported, two counted; the
    // attachment's own finding follows.
    let mut attached = et.clone();
    attached.environment.as_mut().unwrap().health_check = None;
    let err = edited_creation_err(&steps(12, &|env| env.health_check = None), &[attached]);
    assert!(
        err.starts_with("Model validation error: 12 validation errors for Submission\n"),
        "{err}"
    );
    assert!(
        err.ends_with(&format!(
            "JobTemplate -> steps[9] -> stepEnvironments[0] -> healthCheck:\n\t\
             {NO_HEALTH_CHECK_MESSAGE}\nJobTemplate:\n\tand 2 more daemons with invalid health \
             checks.\nEnvironmentTemplate[0] -> environment -> healthCheck:\n\t\
             {NO_HEALTH_CHECK_MESSAGE}"
        )),
        "{err}"
    );
    // Ten reported, none counted.
    let err = edited_creation_err(&steps(10, &|env| env.health_check = None), &[]);
    assert!(
        err.starts_with("Model validation error: 10 validation errors for JobTemplate\n"),
        "{err}"
    );
    assert!(!err.contains("more daemons"), "{err}");
    // Eleven daemons, each with an empty `ports` list, a literal 0 and no
    // `onDaemonHealthCheck`: each cap counts one, in that order.
    let jt = steps(11, &|env| {
        env.ports = Some(Vec::new());
        if let Some(ServiceHealthCheck::Command {
            failure_threshold, ..
        }) = env.health_check.as_mut()
        {
            *failure_threshold = Some(openjd_model::FormatString::new("0").unwrap());
        }
        env.script.as_mut().unwrap().actions.on_daemon_health_check = None;
    });
    let err = edited_creation_err(&jt, &[]);
    assert!(
        err.starts_with("Model validation error: 33 validation errors for JobTemplate\n"),
        "{}",
        &err[..err.len().min(300)]
    );
    assert!(
        err.ends_with(
            "JobTemplate: and 1 more invalid daemon ports or port lists.\nJobTemplate: and 1 \
             more daemons with invalid health checks.\nJobTemplate: and 1 more daemons whose \
             onDaemonHealthCheck does not match their health check."
        ),
        "{}",
        &err[err.len().saturating_sub(2000)..]
    );
}

/// The order of one daemon's health-check findings at job creation is
/// pass 13's (`daemon_health_check_errors`): a `TCP_CONNECT` check with no
/// TCP port, then its numbers, then its own `ports`.
#[test]
fn an_edited_daemons_health_check_findings_keep_pass_13s_order() {
    let daemon = "ports: [{ name: main }]
healthCheck: { type: TCP_CONNECT, healthIntervalSeconds: 5, ports: [main] }
script:
  actions:
    onDaemonRun: { command: serve }";
    let pass13 = job_result(&step_env_job(
        "EXPR, ENV_DAEMON",
        &daemon
            .replace("{ name: main }", "{ name: main, protocol: UDP }")
            .replace(
                "healthIntervalSeconds: 5, ports: [main]",
                "healthIntervalSeconds: 0, ports: []",
            ),
    ))
    .expect_err("template validation rejects the same daemon");
    let hc = "steps[0] -> stepEnvironments[0] -> healthCheck";
    let expected = format!(
        "Model validation error: 3 validation errors for JobTemplate\n{hc}:\n\ta TCP_CONNECT \
         health check has no TCP port to probe: the Environment declares no port with protocol \
         TCP, so a healthCheck of type STDOUT or COMMAND is required (Template Schemas §4 item \
         13 constraint 1).\n{hc} -> healthIntervalSeconds:\n\tmust be > 0.\n{hc} -> ports:\n\t\
         if provided, must not be empty."
    );
    let body = |e: &str| e.split_once('\n').map(|(_, b)| b.to_string()).unwrap();
    assert_eq!(body(&pass13), body(&expected), "{pass13}");
    let [in_step, _] = edited_daemon_results(daemon, |env| {
        env.ports.as_mut().unwrap()[0].protocol = ServicePortProtocol::Udp;
        let Some(ServiceHealthCheck::TcpConnect {
            ports,
            health_interval_seconds,
            ..
        }) = env.health_check.as_mut()
        else {
            panic!("a TCP_CONNECT health check");
        };
        *ports = Some(Vec::new());
        *health_interval_seconds = Some(openjd_model::FormatString::new("0").unwrap());
    });
    assert_eq!(in_step, Err(expected));

    // The health check's findings, then the onDaemonHealthCheck rule's,
    // after the daemon's `ports`, as pass 13 reports them.
    let daemon = COMMAND_NUMBERS_DAEMON.replacen(
        "healthCheck:",
        "ports: [{ name: a }, { name: b }]\nhealthCheck:",
        1,
    );
    let pass13 = job_result(&step_env_job(
        "EXPR, ENV_DAEMON",
        &daemon
            .replace("{ name: b }", "{ name: a }")
            .replace("failureThreshold: 5", "failureThreshold: 0")
            .replace("\n    onDaemonHealthCheck: { command: probe }", ""),
    ))
    .expect_err("template validation rejects the same daemon");
    let expected = format!(
        "Model validation error: 3 validation errors for JobTemplate\n\
         steps[0] -> stepEnvironments[0] -> ports[1]:\n\tduplicate port name 'a'.\n\
         {hc} -> failureThreshold:\n\tmust be > 0.\n\
         steps[0] -> stepEnvironments[0] -> script -> actions:\n\tonDaemonHealthCheck must be \
         defined when healthCheck.type is COMMAND (Template Schemas §4.6 constraint 4)."
    );
    assert_eq!(body(&pass13), body(&expected), "{pass13}");
    let [in_step, _] = edited_daemon_results(&daemon, |env| {
        env.ports.as_mut().unwrap()[1].name = "a".to_string();
        set_health_number(env, "failureThreshold", "0");
        env.script.as_mut().unwrap().actions.on_daemon_health_check = None;
    });
    assert_eq!(in_step, Err(expected));
}
