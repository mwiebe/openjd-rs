// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Integration tests for RFC 0009 `SERVICE` extension — schema, extension
//! gating, and structural validation (Template Schemas §1.1 item 8, §1.2
//! item 6, §9–§9.7).
//!
//! These tests cover:
//!
//! 1. **Schema parse**: `services`, `externalServices`, and every `<Service>`
//!    sub-object decode from YAML/JSON, with the numeric `@fmtstring` fields
//!    accepting either an integer or a format string.
//! 2. **Extension gating**: using `services`/`externalServices` without
//!    `SERVICE`, or declaring `SERVICE` without `EXPR`, produces a specific,
//!    path-annotated validation error.
//! 3. **Structural validation** (§9.9 as far as it concerns
//!    Services): list sizes, name uniqueness and collisions, identifier and
//!    `File` rules, port ranges, health-check/restart constraints, and the reuse
//!    of the `<Environment>`-shaped validators for `variables`,
//!    `hostRequirements`, embedded files and `<Action>`.
//! 4. **RFC "Basic Examples"**: the templates from the RFC, copied verbatim
//!    into `tests/fixtures/rfc0009/`. Each Step that uses a Service lists
//!    it as `service: "<Name>"`.
//!
//! A Service in a Job Template with no Step in its scope is rejected as
//! unused (§9.1), so the template builders here give their Step a
//! `service:<Name>` dependency on every Service they declare.
//!
//! The `Service.*` format-string scope rules (§9 scope lists) and job
//! creation of Services are covered in `test_service_scope.rs` and
//! `test_service_job_creation.rs`; Service scope (§9.1), unused Services,
//! dependency cycles, and `dependencies` in `test_service_scope_rules.rs`;
//! `externalServices` in `test_service_requirements.rs`; the `onWrapService*`
//! hooks, §4.3 WRAP_ACTIONS constraint 6, and the Environment Template root
//! changes in `test_service_environments.rs`; and the composition of SERVICE
//! with ENV_PARAMS in `test_service_composition.rs`.
//!
//! Error assertions follow the repo convention of asserting on the full
//! Pydantic-style error path + message.

use openjd_model::template::service_scope::compute_service_scopes;
use openjd_model::template::{
    CompletedTasksPolicy, ServiceActions, ServiceHealthCheck, ServicePortProtocol,
    ServiceRestartPolicy, ServiceScope,
};
use openjd_model::{
    decode_environment_template, decode_job_template, CallerLimits, ModelExtension,
};

/// The extensions the Service examples need. `FEATURE_BUNDLE_1` is included
/// so the identifier limit test can show the FB1-raised limit.
const SERVICE_EXTS: &[&str] = &["EXPR", "ENV_PARAMS", "SERVICE", "FEATURE_BUNDLE_1"];
/// Enables everything except `SERVICE`, to exercise the gating paths.
const NO_SERVICE_EXTS: &[&str] = &["EXPR", "ENV_PARAMS", "FEATURE_BUNDLE_1"];

const RFC_VALKEY: &str = include_str!("../fixtures/rfc0009/valkey-shared-store.job.yaml");
const RFC_COORDINATOR: &str = include_str!("../fixtures/rfc0009/step-coordinator.job.yaml");
const RFC_QUEUE_CACHE_ENV: &str = include_str!("../fixtures/rfc0009/queue-cache.environment.yaml");
const RFC_QUEUE_CACHE_CONSUMER: &str =
    include_str!("../fixtures/rfc0009/queue-cache-consumer.job.yaml");
const RFC_REQUIRED_QUEUE_CACHE: &str =
    include_str!("../fixtures/rfc0009/required-queue-cache.job.yaml");
const RFC_SPATIAL_INDEX: &str = include_str!("../fixtures/rfc0009/spatial-index.job.yaml");
/// Not one of the RFC's examples: the fixture for a UDP port and a Service
/// that lists another Service.
const METRICS_SINK: &str = include_str!("../fixtures/rfc0009/metrics-sink.job.yaml");

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn expect_job_err(template: &str, allowed_exts: &[&str], expected_substrings: &[&str]) {
    let err = decode_job_template(
        yaml_val(template),
        Some(allowed_exts),
        &CallerLimits::default(),
    )
    .expect_err("Expected validation error");
    let msg = err.to_string();
    for line in expected_substrings {
        assert!(
            msg.contains(line),
            "Missing expected substring {line:?} in error output:\n{msg}"
        );
    }
}

fn expect_env_err(template: &str, allowed_exts: &[&str], expected_substrings: &[&str]) {
    let err = decode_environment_template(
        yaml_val(template),
        Some(allowed_exts),
        &CallerLimits::default(),
    )
    .expect_err("Expected validation error");
    let msg = err.to_string();
    for line in expected_substrings {
        assert!(
            msg.contains(line),
            "Missing expected substring {line:?} in error output:\n{msg}"
        );
    }
}

fn expect_job_ok(template: &str, allowed_exts: &[&str]) -> openjd_model::template::JobTemplate {
    decode_job_template(
        yaml_val(template),
        Some(allowed_exts),
        &CallerLimits::default(),
    )
    .expect("expected successful decode")
}

/// The `dependencies` list (indented for a Step) naming every Service
/// declared at the top level of `services` (lines `  - name: X`), so no
/// Service is unused (§9.1). Invalid names are listed too, so the name
/// tests see only the name error.
fn step_dependencies_for(services: &str) -> String {
    let mut names: Vec<&str> = Vec::new();
    for line in services.lines() {
        let Some(rest) = line.strip_prefix("  - name: ") else {
            continue;
        };
        let name = rest.trim().trim_matches('"');
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return String::new();
    }
    let mut out = String::from("    dependencies:\n");
    for name in names {
        out.push_str(&format!("      - service: \"{name}\"\n"));
    }
    out
}

/// A job template whose `services` holds exactly `services` (a YAML list
/// body, indented two spaces) plus one trivial step. The step lists every
/// declared Service in its `dependencies`, so each Service has the step in
/// its scope and is not rejected as unused (§9.1). A handful of INT job
/// parameters are defined so the numeric `@fmtstring` fields can reference
/// them.
fn job_with_services(services: &str) -> String {
    let deps = step_dependencies_for(services);
    format!(
        r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: Test
parameterDefinitions:
  - {{ name: P, type: INT, default: 1 }}
  - {{ name: T, type: INT, default: 1 }}
  - {{ name: I, type: INT, default: 1 }}
  - {{ name: Attempts2, type: INT, default: 1 }}
  - {{ name: MetricsPort, type: INT, default: 9100 }}
  - {{ name: Timeout, type: INT, default: 30 }}
  - {{ name: Attempts, type: INT, default: 2 }}
services:
{services}
steps:
  - name: S
{deps}    script:
      actions:
        onRun:
          command: run
"#
    )
}

/// A job template with one job service `Cache` whose body is `body`
/// (indented four spaces beneath the list item).
fn job_with_service_body(body: &str) -> String {
    job_with_services(&format!("  - name: Cache\n{body}"))
}

const MINIMAL_SERVICE_BODY: &str = r#"    ports:
      - name: main
    script:
      actions:
        onRun:
          command: valkey-server
"#;

// ════════════════════════════════════════════════════════════════════
// Extension name
// ════════════════════════════════════════════════════════════════════

#[test]
fn service_extension_name_round_trips() {
    assert_eq!(ModelExtension::Service.as_str(), "SERVICE");
    assert_eq!(
        "SERVICE".parse::<ModelExtension>().unwrap(),
        ModelExtension::Service
    );
    assert!(ModelExtension::ALL.contains(&ModelExtension::Service));
}

#[test]
fn template_profile_includes_service() {
    let jt = expect_job_ok(&job_with_service_body(MINIMAL_SERVICE_BODY), SERVICE_EXTS);
    assert!(jt.profile().has_extension(ModelExtension::Service));
    assert!(jt.profile().has_extension(ModelExtension::Expr));
}

#[test]
fn service_rejected_when_caller_does_not_support_it() {
    expect_job_err(
        &job_with_service_body(MINIMAL_SERVICE_BODY),
        NO_SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "extensions:\n\tUnsupported extension names: SERVICE",
        ],
    );
}

// ════════════════════════════════════════════════════════════════════
// Happy path — schema parse and defaults
// ════════════════════════════════════════════════════════════════════

#[test]
fn minimal_service_decodes_with_spec_defaults() {
    let jt = expect_job_ok(&job_with_service_body(MINIMAL_SERVICE_BODY), SERVICE_EXTS);
    let services = jt.services.as_ref().expect("services decoded");
    assert_eq!(services.len(), 1);
    let svc = &services[0];
    assert_eq!(svc.name, "Cache");
    assert_eq!(svc.port_names().collect::<Vec<_>>(), vec!["main"]);
    assert!(svc.ports[0].port.is_none());

    // §9 item 7: the health check defaults to TCP_CONNECT on every port.
    assert!(svc.health_check.is_none());
    match svc.health_check() {
        ServiceHealthCheck::TcpConnect {
            ports,
            readiness_interval_seconds,
            readiness_timeout_seconds,
            health_interval_seconds,
            failure_threshold,
        } => {
            assert!(ports.is_none());
            assert!(readiness_interval_seconds.is_none());
            assert!(readiness_timeout_seconds.is_none());
            assert!(health_interval_seconds.is_none());
            assert!(failure_threshold.is_none());
        }
        other => panic!("unexpected default health check: {other:?}"),
    }
    assert_eq!(
        ServiceHealthCheck::DEFAULT_TCP_CONNECT_READINESS_INTERVAL_SECONDS,
        1
    );
    assert_eq!(
        ServiceHealthCheck::DEFAULT_COMMAND_READINESS_INTERVAL_SECONDS,
        5
    );
    assert_eq!(ServiceHealthCheck::DEFAULT_READY_TIMEOUT_SECONDS, 300);
    assert_eq!(ServiceHealthCheck::DEFAULT_HEALTH_INTERVAL_SECONDS, 30);
    assert_eq!(ServiceHealthCheck::DEFAULT_FAILURE_THRESHOLD, 3);

    // §9 item 8: restart policy defaults to { maxRestarts: 0, completedTasks: RERUN }.
    assert!(svc.restart_policy.is_none());
    let policy = svc.restart_policy();
    assert!(policy.max_restarts.is_none());
    assert_eq!(ServiceRestartPolicy::DEFAULT_MAX_RESTARTS, 0);
    // No default: a Service that is never relaunched needs no completedTasks.
    assert_eq!(policy.completed_tasks, None);

    // Template Schemas §5 default-timeout table for <ServiceActions>.
    assert_eq!(ServiceActions::default_timeout_seconds("onEnter"), None);
    assert_eq!(ServiceActions::default_timeout_seconds("onRun"), None);
    assert_eq!(
        ServiceActions::default_timeout_seconds("onHealthCheck"),
        Some(30)
    );
    assert_eq!(ServiceActions::default_timeout_seconds("onExit"), Some(300));

    assert!(svc.dependencies.is_none());
    assert!(jt.external_services.is_none());
}

#[test]
fn full_service_decodes_every_field() {
    let jt = expect_job_ok(
        &job_with_services(
            r#"
  - name: Cache
    description: "A Valkey store"
    let:
      - memory_mib = 8192
    hostRequirements:
      attributes:
        - name: attr.worker.preemptible
          anyOf: ["false"]
      amounts:
        - name: amount.worker.memory
          min: 8192
    ports:
      - name: main
        port: 6379
      - name: metrics
        port: "{{ Param.MetricsPort }}"
    healthCheck:
      type: TCP_CONNECT
      ports: [main]
      readinessTimeoutSeconds: 60
      healthIntervalSeconds: 10
      failureThreshold: 2
    restartPolicy:
      maxRestarts: 3
      completedTasks: KEEP
    variables:
      VALKEY_LOG_LEVEL: notice
    script:
      let:
        - data_dir = Session.WorkingDirectory
      actions:
        onEnter:
          command: bash
          args: ["{{ Service.File.Init }}"]
        onRun:
          command: valkey-server
          args: ["--port", "{{ Service.Cache.main.port }}"]
          cancelation:
            mode: NOTIFY_THEN_TERMINATE
            notifyPeriodInSeconds: 30
        onExit:
          command: valkey-cli
          args: ["save"]
          timeout: 120
      embeddedFiles:
        - name: Init
          type: TEXT
          runnable: true
          data: "echo init"
  - name: Coordinator
    ports:
      - name: api
    healthCheck:
      type: COMMAND
      readinessIntervalSeconds: 2
      readinessTimeoutSeconds: "{{ Param.Timeout }}"
    restartPolicy:
      maxRestarts: "{{ Param.Attempts }}"
    script:
      actions:
        onRun:
          command: coordinator
        onHealthCheck:
          command: coordinator
          args: [ping]
  - name: Logger
    ports:
      - name: ingest
    healthCheck:
      type: STDOUT
      readinessTimeoutSeconds: 10
    script:
      actions:
        onRun:
          command: logger
"#,
        ),
        SERVICE_EXTS,
    );
    let services = jt.services.as_ref().unwrap();
    assert_eq!(services.len(), 3);

    let cache = &services[0];
    assert_eq!(cache.description.as_ref().unwrap().0, "A Valkey store");
    assert_eq!(cache.let_bindings.as_ref().unwrap(), &["memory_mib = 8192"]);
    assert!(cache.host_requirements.is_some());
    assert_eq!(cache.ports[0].port.as_ref().unwrap().raw(), "6379");
    assert_eq!(
        cache.ports[1].port.as_ref().unwrap().raw(),
        "{{ Param.MetricsPort }}"
    );
    match cache.health_check.as_ref().unwrap() {
        ServiceHealthCheck::TcpConnect {
            ports,
            readiness_interval_seconds,
            readiness_timeout_seconds,
            health_interval_seconds,
            failure_threshold,
        } => {
            assert_eq!(ports.as_ref().unwrap(), &["main"]);
            assert!(readiness_interval_seconds.is_none());
            assert_eq!(readiness_timeout_seconds.as_ref().unwrap().raw(), "60");
            assert_eq!(health_interval_seconds.as_ref().unwrap().raw(), "10");
            assert_eq!(failure_threshold.as_ref().unwrap().raw(), "2");
        }
        other => panic!("unexpected health check {other:?}"),
    }
    let policy = cache.restart_policy();
    assert_eq!(policy.max_restarts.as_ref().unwrap().raw(), "3");
    assert_eq!(policy.completed_tasks, Some(CompletedTasksPolicy::Keep));
    assert_eq!(
        cache.variables.as_ref().unwrap()["VALKEY_LOG_LEVEL"].raw(),
        "notice"
    );
    assert_eq!(
        cache.script.let_bindings.as_ref().unwrap(),
        &["data_dir = Session.WorkingDirectory"]
    );
    let names: Vec<&str> = cache
        .script
        .actions
        .iter_named()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, vec!["onEnter", "onRun", "onExit"]);
    assert_eq!(
        cache
            .script
            .actions
            .on_exit
            .as_ref()
            .unwrap()
            .timeout
            .as_ref()
            .unwrap()
            .raw(),
        "120"
    );
    assert_eq!(
        cache.script.embedded_files.as_ref().unwrap()[0].name,
        "Init"
    );

    let coordinator = &services[1];
    match coordinator.health_check.as_ref().unwrap() {
        ServiceHealthCheck::Command {
            readiness_interval_seconds,
            readiness_timeout_seconds,
            health_interval_seconds,
            failure_threshold,
        } => {
            assert_eq!(readiness_interval_seconds.as_ref().unwrap().raw(), "2");
            assert_eq!(
                readiness_timeout_seconds.as_ref().unwrap().raw(),
                "{{ Param.Timeout }}"
            );
            assert!(health_interval_seconds.is_none());
            assert!(failure_threshold.is_none());
        }
        other => panic!("unexpected health check {other:?}"),
    }
    assert_eq!(
        coordinator.restart_policy().max_restarts.unwrap().raw(),
        "{{ Param.Attempts }}"
    );
    // A format-string maxRestarts without completedTasks: the requirement
    // is checked when the value is resolved at job creation.
    assert_eq!(coordinator.restart_policy().completed_tasks, None);
    assert!(coordinator.script.actions.on_health_check.is_some());

    let logger = &services[2];
    assert_eq!(logger.health_check().type_name(), "STDOUT");
    assert_eq!(
        logger
            .health_check()
            .readiness_timeout_seconds()
            .unwrap()
            .raw(),
        "10"
    );
}

/// The pre-restructure spellings `jobServices` and `<StepTemplate>.stepServices`
/// are not properties: the RFC has one `services` list whose scope follows
/// the references (§9.1). Both are unknown fields at decode.
#[test]
fn job_services_and_step_services_are_unknown_fields() {
    let err = decode_job_template(
        yaml_val(
            r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: Test
jobServices:
  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
steps:
  - name: S
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("jobServices is not a property");
    // The serde failure is reported at its model path, with a hint for the
    // old key (see `decode_errors`).
    let err = err.to_string();
    assert!(
        err.starts_with(
            "Validation error: 'jobtemplate-2023-09' failed checks: jobServices: unknown field \
             `jobServices`, expected one of "
        ),
        "got: {err}"
    );
    assert!(
        err.ends_with(
            "`steps`. 'jobServices' is not a property; declare Services in 'services' and put \
             each Step in a Service's scope with 'service: <name>' in the Step's \
             dependencies."
        ),
        "got: {err}"
    );
    let err = decode_job_template(
        yaml_val(
            r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: Test
steps:
  - name: S
    stepServices:
      - name: Coordinator
        ports: [{name: api}]
        script: {actions: {onRun: {command: coordinator}}}
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("stepServices is not a property");
    let err = err.to_string();
    assert!(
        err.starts_with(
            "Validation error: 'jobtemplate-2023-09' failed checks: steps[0] -> stepServices: \
             unknown field `stepServices`, expected one of "
        ),
        "got: {err}"
    );
    assert!(
        err.ends_with(
            "`node`. 'stepServices' is not a property; move the Service to the top-level \
             'services' list and add 'service: <name>' to this Step's dependencies."
        ),
        "got: {err}"
    );
}

/// The remaining renamed and removed keys of earlier RFC 0009 drafts, and
/// a Service without `ports`: each serde failure carries its model path
/// and a hint naming the current property.
#[test]
fn renamed_service_keys_get_a_path_and_a_hint() {
    let cases: [(String, &str); 7] = [
        (
            job_with_service_body(
                "    ports: [{name: main}]\n    readinessCheck:\n      type: TCP_CONNECT\n    \
                 script:\n      actions:\n        onRun:\n          command: run\n",
            ),
            "services[0] -> readinessCheck:\n\tunknown field `readinessCheck`, expected one of \
             `name`, `description`, `let`, `dependencies`, `hostRequirements`, `ports`, \
             `healthCheck`, `restartPolicy`, `variables`, `script`, `placement`. 'readinessCheck' \
             is not a property; the health check is 'healthCheck'.",
        ),
        (
            service_with_health("      type: TCP_CONNECT\n      timeoutSeconds: 60\n", ""),
            "services[0] -> healthCheck:\n\tunknown field `timeoutSeconds`, expected one of \
             `ports`, `readinessIntervalSeconds`, `readinessTimeoutSeconds`, \
             `healthIntervalSeconds`, `failureThreshold`. 'timeoutSeconds' is not a property of \
             a health check; the time allowed to become READY is 'readinessTimeoutSeconds'.",
        ),
        (
            service_with_health(
                "      type: TCP_CONNECT\n      readyTimeoutSeconds: 60\n",
                "",
            ),
            "services[0] -> healthCheck:\n\tunknown field `readyTimeoutSeconds`, expected one of \
             `ports`, `readinessIntervalSeconds`, `readinessTimeoutSeconds`, \
             `healthIntervalSeconds`, `failureThreshold`. 'readyTimeoutSeconds' is not a \
             property of a health check; the time allowed to become READY is \
             'readinessTimeoutSeconds'.",
        ),
        (
            service_with_health(
                "      type: COMMAND\n      intervalSeconds: 5\n",
                ON_HEALTH_CHECK,
            ),
            "services[0] -> healthCheck:\n\tunknown field `intervalSeconds`, expected one of \
             `readinessIntervalSeconds`, `readinessTimeoutSeconds`, `healthIntervalSeconds`, \
             `failureThreshold`. 'intervalSeconds' is not a property of a health check; use \
             'readinessIntervalSeconds' for probes before READY and 'healthIntervalSeconds' \
             for probes after.",
        ),
        (
            service_with_health(
                "      type: STDOUT\n      readinessIntervalSeconds: 5\n",
                "",
            ),
            "services[0] -> healthCheck:\n\tunknown field `readinessIntervalSeconds`, expected \
             one of `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`. \
             'readinessIntervalSeconds' does not apply to a STDOUT health check: the ready line \
             arrives when it arrives.",
        ),
        (
            service_with_health(
                "      type: COMMAND\n",
                "        onReadinessCheck:\n          command: probe\n",
            ),
            "services[0] -> script -> actions -> onReadinessCheck:\n\tunknown field \
             `onReadinessCheck`, expected one of `onEnter`, `onRun`, `onHealthCheck`, \
             `onExit`. 'onReadinessCheck' is not a property; the health check action is \
             'onHealthCheck'.",
        ),
        (
            job_with_service_body(
                "    script:\n      actions:\n        onRun:\n          command: run\n",
            ),
            "services[0]:\n\tmissing field `ports`. A Service declares at least one port in \
             'ports'; a port-less background process is not a Service.",
        ),
    ];
    for (template, expected) in cases {
        let err = decode_job_template(
            yaml_val(&template),
            Some(SERVICE_EXTS),
            &CallerLimits::default(),
        )
        .expect_err(expected)
        .to_string();
        // The decode error's shape: the path and message on one line.
        assert_eq!(
            err,
            format!(
                "Validation error: 'jobtemplate-2023-09' failed checks: {}",
                expected.replacen(":\n\t", ": ", 1)
            )
        );
    }
    // The removed `serviceEnvironments` list and the renamed wrap hook.
    let err = decode_job_template(
        yaml_val(
            "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR]\nname: T\n\
             serviceEnvironments: []\nsteps: []\n",
        ),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("serviceEnvironments is not a property")
    .to_string();
    assert!(
        err.ends_with(
            "`steps`. 'serviceEnvironments' is not a property; a Service sets up its own host in \
             'onEnter', or requests a Job Environment with an 'environment:' entry in its \
             dependencies, as a Step does."
        ),
        "{err}"
    );
    let err = decode_job_template(
        yaml_val(
            "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR, WRAP_ACTIONS]\n\
             name: T\njobEnvironments:\n  - name: W\n    script:\n      actions:\n        \
             onWrapServiceReadinessCheck: { command: x }\nsteps: []\n",
        ),
        Some(&["SERVICE", "EXPR", "WRAP_ACTIONS"]),
        &CallerLimits::default(),
    )
    .expect_err("onWrapServiceReadinessCheck was renamed")
    .to_string();
    assert!(
        err.starts_with(
            "Validation error: 'jobtemplate-2023-09' failed checks: jobEnvironments[0] -> \
             script -> actions -> onWrapServiceReadinessCheck: unknown field \
             `onWrapServiceReadinessCheck`, expected one of "
        ),
        "{err}"
    );
    assert!(
        err.ends_with(
            "'onWrapServiceReadinessCheck' is not a property; the hook is \
             'onWrapServiceHealthCheck'."
        ),
        "{err}"
    );
}

/// A serde failure with no hint still carries its model path.
#[test]
fn serde_failures_carry_their_model_path() {
    let err = decode_job_template(
        yaml_val(
            "specificationVersion: jobtemplate-2023-09\nname: T\nsteps:\n  - name: S\n    \
             script:\n      actions:\n        onRun:\n          command: { a: 1 }\n",
        ),
        None,
        &CallerLimits::default(),
    )
    .expect_err("a command is a string")
    .to_string();
    assert_eq!(
        err,
        "Validation error: 'jobtemplate-2023-09' failed checks: steps[0] -> script -> actions -> \
         onRun -> command: invalid type: map, expected a string"
    );
}

#[test]
fn ports_accept_integer_string_and_format_string() {
    let jt = expect_job_ok(
        &job_with_service_body(
            r#"    ports:
      - name: a
        port: 1
      - name: b
        port: "65535"
      - name: c
        port: "{{ Param.P }}"
      - name: d
        port: "{{ 6000 + 379 }}"
    script:
      actions:
        onRun:
          command: valkey-server
"#,
        ),
        SERVICE_EXTS,
    );
    let ports = &jt.services.as_ref().unwrap()[0].ports;
    assert_eq!(ports[0].port.as_ref().unwrap().raw(), "1");
    assert_eq!(ports[1].port.as_ref().unwrap().raw(), "65535");
    assert_eq!(ports[2].port.as_ref().unwrap().raw(), "{{ Param.P }}");
    assert_eq!(ports[3].port.as_ref().unwrap().raw(), "{{ 6000 + 379 }}");
}

// ════════════════════════════════════════════════════════════════════
// Extension gating — fields rejected without SERVICE; EXPR prerequisite
// ════════════════════════════════════════════════════════════════════

#[test]
fn job_services_rejected_without_extension() {
    expect_job_err(
        r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: Test
services:
  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: valkey-server}}}
steps:
  - name: S
    script: {actions: {onRun: {command: run}}}
"#,
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services:\n\tservices requires the SERVICE extension.",
        ],
    );
}

#[test]
fn external_services_rejected_without_extension() {
    expect_job_err(
        r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: Test
externalServices:
  - name: Cache
    ports: [{name: main}]
steps:
  - name: S
    script: {actions: {onRun: {command: run}}}
"#,
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "externalServices:\n\texternalServices requires the SERVICE extension.",
        ],
    );
}

#[test]
fn gating_error_does_not_examine_service_contents() {
    // Without the extension the list is rejected as a whole; an invalid
    // Service inside it is not additionally reported.
    expect_job_err(
        r#"
specificationVersion: "jobtemplate-2023-09"
name: Test
services:
  - name: File
    ports: []
    script: {actions: {onRun: {command: ""}}}
steps:
  - name: S
    script: {actions: {onRun: {command: run}}}
"#,
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services:\n\tservices requires the SERVICE extension.",
        ],
    );
}

/// Without `SERVICE`, the `services` list, the Job Environment's
/// `dependencies` and the Step's `service` key are the findings, each
/// gated; the `Service.Cache.*` references follow from the missing
/// extension and are left unreported. The gating errors come first, ahead
/// of every other pass's.
#[test]
fn gating_error_suppresses_the_errors_that_follow_from_it() {
    const TEMPLATE: &str = r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: Test
jobEnvironments:
  - name: Client
    dependencies: [{ service: "Cache" }]
    variables: { ADDR: "{{ Service.Cache.main.connectAddress }}" }
services:
  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: valkey-server}}}
steps:
  - name: S
    dependencies: [{ service: "Cache" }]
    script:
      actions:
        onRun:
          command: run
          args: ["{{ Service.Cache.main.port }}", "{{ Param.Missing }}"]
"#;
    let err = decode_job_template(
        yaml_val(TEMPLATE),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("Expected validation error")
    .to_string();
    assert!(
        err.starts_with(
            "Model validation error: 4 validation errors for JobTemplate\n\
             services:\n\tservices requires the SERVICE extension.\n\
             jobEnvironments[0] -> dependencies:\n\tdependencies requires the SERVICE extension.\n\
             steps[0] -> dependencies[0] -> service:\n\tservice requires the SERVICE extension.\n"
        ),
        "{err}"
    );
    // An unrelated undefined variable is still reported.
    assert!(
        err.contains("steps[0] -> script -> actions -> onRun -> args[1]:\n\tFailed to parse interpolation expression at [0, 19]. Undefined variable: 'Param.Missing'."),
        "{err}"
    );
    assert!(!err.contains("not found"), "{err}");
    assert!(!err.contains("Service.Cache"), "{err}");
}

/// Without `SERVICE`, a `services` list under two wrapping Job Environments
/// gets the gating error and the Steps' single-layer error, but no
/// single-layer error at `services[0]`: that would follow from the gated
/// field. With `ENV_PARAMS` too the result is the same.
#[test]
fn gating_error_suppresses_the_service_single_layer_error() {
    const TEMPLATE: &str = r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [EXTS]
name: Test
jobEnvironments:
  - name: W1
    script:
      actions:
        onWrapEnvEnter: {command: x}
        onWrapTaskRun: {command: x}
        onWrapEnvExit: {command: x}
  - name: W2
    script:
      actions:
        onWrapEnvEnter: {command: x}
        onWrapTaskRun: {command: x}
        onWrapEnvExit: {command: x}
services:
  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: valkey-server}}}
steps:
  - name: S
    script: {actions: {onRun: {command: run}}}
"#;
    for exts in ["EXPR, WRAP_ACTIONS", "EXPR, WRAP_ACTIONS, ENV_PARAMS"] {
        let err = decode_job_template(
            yaml_val(&TEMPLATE.replace("EXTS", exts)),
            Some(&["EXPR", "ENV_PARAMS", "SERVICE", "WRAP_ACTIONS"]),
            &CallerLimits::default(),
        )
        .expect_err("Expected validation error")
        .to_string();
        assert_eq!(
            err,
            "Model validation error: 2 validation errors for JobTemplate\n\
             services:\n\tservices requires the SERVICE extension.\n\
             steps[0]:\n\tits Sessions would enter 2 Environments that define wrap hooks \
             (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W1', 'W2'. A Session may have at \
             most one Environment defining wrap hooks (RFC 0008).",
            "{exts}"
        );
    }
}

/// Without `SERVICE` and without a `services` list, the `service` key is
/// gated and `Service.X.*` is an ordinary unknown variable, since nothing
/// else explains it.
#[test]
fn without_a_services_list_the_key_is_gated_and_references_are_ordinary_errors() {
    expect_job_err(
        r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [EXPR]
name: Test
steps:
  - name: S
    dependencies: [{ service: "Cache" }]
    script:
      actions:
        onRun:
          command: run
          args: ["{{ Service.Cache.main.port }}"]
"#,
        SERVICE_EXTS,
        &[
            "2 validation errors for JobTemplate\n",
            "steps[0] -> dependencies[0] -> service:\n\tservice requires the SERVICE extension.",
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse interpolation expression at [0, 29]. Undefined variable: 'Service.Cache.main.port'.",
        ],
    );
}

/// The same for an Environment Template: the gated fields first, the
/// references to the listed Service dropped, anything else kept.
#[test]
fn gating_error_suppresses_the_errors_that_follow_from_it_in_an_environment_template() {
    let err = decode_environment_template(
        yaml_val(
            r#"
specificationVersion: "environment-2023-09"
extensions: [EXPR]
services:
  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: valkey-server}}}
environment:
  name: Client
  dependencies: [{ service: "Cache" }]
  variables:
    ADDR: "{{ Service.Cache.main.connectAddress }}"
    OTHER: "{{ Service.Other.main.port }}"
"#,
        ),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("Expected validation error")
    .to_string();
    assert_eq!(
        err,
        "Model validation error: 3 validation errors for EnvironmentTemplate\n\
         services:\n\tservices requires the SERVICE extension.\n\
         environment -> dependencies:\n\tdependencies requires the SERVICE extension.\n\
         environment -> variables -> OTHER:\n\tFailed to parse interpolation expression at [0, 29]. \
         Undefined variable: 'Service.Other.main.port'.\n  Service.Other.main.port\n  \
         ~~~~~~~~~~~~~~~~~~~^~~~"
    );
}

/// Without `SERVICE`, an Environment Template's `services` is rejected as a
/// whole, and `ENV_PARAMS` does not check its `environment:` entries: the
/// entry's undeclared key `Q` is not reported.
#[test]
fn gating_error_skips_the_env_params_checks_of_an_environment_templates_services() {
    let err = decode_environment_template(
        yaml_val(
            r#"
specificationVersion: "environment-2023-09"
extensions: [ENV_PARAMS, EXPR]
environment:
  name: Own
  variables: {V: v}
services:
  - name: Cache
    dependencies: [{environment: Own, parameters: {Q: x}}]
    ports: [{name: main}]
    script: {actions: {onRun: {command: valkey-server}}}
"#,
        ),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("Expected validation error")
    .to_string();
    assert_eq!(
        err,
        "Model validation error: 1 validation error for EnvironmentTemplate\n\
         services:\n\tservices requires the SERVICE extension."
    );
}

#[test]
fn service_requires_expr_in_job_template() {
    expect_job_err(
        r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE]
name: Test
services:
  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: valkey-server}}}
steps:
  - name: S
    dependencies: [{service: "Cache"}]
    script: {actions: {onRun: {command: run}}}
"#,
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "extensions:\n\tSERVICE requires EXPR and ENV_PARAMS; EXPR and ENV_PARAMS must also be listed in the template's `extensions` (RFC 0009).",
        ],
    );
}

#[test]
fn service_requires_expr_even_without_services() {
    // The prerequisite is on the declaration, not on use.
    expect_job_err(
        r#"
specificationVersion: "jobtemplate-2023-09"
extensions: [SERVICE]
name: Test
steps:
  - name: S
    script: {actions: {onRun: {command: run}}}
"#,
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "extensions:\n\tSERVICE requires EXPR and ENV_PARAMS; EXPR and ENV_PARAMS must also be listed in the template's `extensions` (RFC 0009).",
        ],
    );
}

#[test]
fn service_requires_expr_in_environment_template() {
    expect_env_err(
        r#"
specificationVersion: "environment-2023-09"
extensions: [SERVICE]
environment:
  name: E
  variables:
    X: "1"
"#,
        SERVICE_EXTS,
        &[
            "1 validation error for EnvironmentTemplate\n",
            "extensions:\n\tSERVICE requires EXPR and ENV_PARAMS; EXPR and ENV_PARAMS must also be listed in the template's `extensions` (RFC 0009).",
        ],
    );
}

/// Template Schemas §9: `SERVICE` requires `ENV_PARAMS` as it
/// requires `EXPR`, in a Job Template and an Environment Template, whether
/// or not the document uses either; only the missing one is named.
#[test]
fn service_requires_env_params() {
    let job = |exts: &str| {
        format!(
            "specificationVersion: \"jobtemplate-2023-09\"\nextensions: [{exts}]\nname: Test\n\
             services:\n  - name: Cache\n    ports: [{{name: main}}]\n    \
             script: {{actions: {{onRun: {{command: valkey-server}}}}}}\nsteps:\n  - name: S\n    \
             dependencies: [{{service: \"Cache\"}}]\n    script: {{actions: {{onRun: {{command: run}}}}}}\n"
        )
    };
    let err = decode_job_template(
        yaml_val(&job("SERVICE, EXPR")),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        err,
        "Model validation error: 1 validation error for JobTemplate\nextensions:\n\tSERVICE \
         requires EXPR and ENV_PARAMS; ENV_PARAMS must also be listed in the template's \
         `extensions` (RFC 0009)."
    );
    expect_job_ok(&job("SERVICE, ENV_PARAMS, EXPR"), SERVICE_EXTS);
    let err = decode_environment_template(
        yaml_val(
            "specificationVersion: \"environment-2023-09\"\nextensions: [SERVICE, EXPR]\n\
             environment:\n  name: E\n  variables:\n    X: \"1\"\n",
        ),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        err,
        "Model validation error: 1 validation error for EnvironmentTemplate\nextensions:\n\t\
         SERVICE requires EXPR and ENV_PARAMS; ENV_PARAMS must also be listed in the template's \
         `extensions` (RFC 0009)."
    );
}

/// A Service's own `hostRequirements` follow a Step's (Template Schemas §9
/// item 5) and, like a Step's, are resolved for every Job, so with
/// `ENV_PARAMS` an `anyOf` that is always a list of lists is rejected at
/// template validation with job creation's coercion message, in a Job
/// Template and in an Environment Template alike.
#[test]
fn a_services_list_of_lists_host_requirement_is_rejected_as_a_steps() {
    const HR: &str = "hostRequirements: {attributes: [{name: attr.a, anyOf: \"{{ [Param.L] }}\"}]}";
    const PARAM: &str =
        "parameterDefinitions:\n  - {name: L, type: 'LIST[STRING]', default: [a]}\n";
    const SCRIPT: &str = "script: {actions: {onRun: {command: run}}}";
    let step_err = decode_job_template(
        yaml_val(&format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, \
             EXPR]\nname: T\n{PARAM}steps:\n  - name: S\n    {HR}\n    {SCRIPT}\n"
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        step_err.contains("Cannot coerce list[list[string]]"),
        "{step_err}"
    );
    let job_err = decode_job_template(
        yaml_val(&format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, \
             EXPR]\nname: T\n{PARAM}services:\n  - name: Cache\n    ports: [{{name: main}}]\n    {HR}\n    \
             {SCRIPT}\nsteps:\n  - name: S\n    dependencies: [{{service: Cache}}]\n    \
             {SCRIPT}\n"
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(job_err, step_err.replace("steps[0]", "services[0]"));
    let env_err = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\nextensions: [SERVICE, ENV_PARAMS, \
             EXPR]\n{PARAM}services:\n  - name: Cache\n    ports: [{{name: main}}]\n    {HR}\n    {SCRIPT}\n"
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        env_err,
        step_err
            .replace("for JobTemplate", "for EnvironmentTemplate")
            .replace("steps[0]", "services[0]")
    );
}

/// A `<StepDependency>` key present with `null` is a decode error at the
/// key, `service` as every other key but `enableIf`, so a `null` cannot
/// hide the entry's form.
#[test]
fn a_null_service_dependency_is_a_decode_error() {
    let err = decode_job_template(
        yaml_val(
            "specificationVersion: \"jobtemplate-2023-09\"\nextensions: [SERVICE, ENV_PARAMS, \
             EXPR]\nname: Test\nsteps:\n  - name: S\n    dependencies: [{service: null}]\n    \
             script: {actions: {onRun: {command: run}}}\n",
        ),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        err,
        "Validation error: 'jobtemplate-2023-09' failed checks: steps[0] -> dependencies[0] -> \
         service: invalid type: null, expected a string"
    );
}

// ════════════════════════════════════════════════════════════════════
// List constraints — §1.1 item 8 constraints 1–3
// ════════════════════════════════════════════════════════════════════

fn n_services(n: usize, prefix: &str) -> String {
    (0..n)
        .map(|i| {
            format!(
                "  - name: {prefix}{i}\n    ports: [{{name: main}}]\n    script: {{actions: {{onRun: {{command: run}}}}}}\n"
            )
        })
        .collect()
}

#[test]
fn job_services_must_not_be_empty() {
    expect_job_err(
        &job_with_services("  []"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services:\n\tmust not be empty.",
        ],
    );
}

#[test]
fn job_services_at_most_ten() {
    expect_job_ok(&job_with_services(&n_services(10, "S")), SERVICE_EXTS);
    expect_job_err(
        &job_with_services(&n_services(11, "S")),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services:\n\tmust not contain more than 10 elements.",
        ],
    );
}

#[test]
fn duplicate_job_service_names() {
    expect_job_err(
        &job_with_services(
            r#"  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
  - name: Cache
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[1]:\n\tduplicate service name: 'Cache'",
        ],
    );
}

// ════════════════════════════════════════════════════════════════════
// <ServiceName> — §9.2
// ════════════════════════════════════════════════════════════════════

#[test]
fn service_name_must_be_identifier() {
    expect_job_err(
        &job_with_services(
            r#"  - name: "my-cache"
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> name:\n\t'my-cache' is not a valid identifier.",
        ],
    );
    expect_job_err(
        &job_with_services(
            r#"  - name: "1cache"
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &["services[0] -> name:\n\t'1cache' is not a valid identifier."],
    );
    expect_job_err(
        &job_with_services(
            r#"  - name: ""
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &["services[0] -> name:\n\t'' is not a valid identifier."],
    );
}

#[test]
fn service_name_must_not_be_file() {
    expect_job_err(
        &job_with_services(
            r#"  - name: File
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> name:\n\tmust not be 'File'; it is reserved for Service.File.* references.",
        ],
    );
}

#[test]
fn service_name_length_follows_identifier_limit() {
    let long = "S".repeat(65);
    let template = job_with_services(&format!(
        "  - name: {long}\n    ports: [{{name: main}}]\n    script: {{actions: {{onRun: {{command: run}}}}}}\n"
    ))
    .replace("extensions: [SERVICE, ENV_PARAMS, EXPR]", "extensions: [SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]");
    // 65 characters is fine with FEATURE_BUNDLE_1 (limit 512)…
    expect_job_ok(&template, SERVICE_EXTS);
    // …and over the 64-character base limit without it.
    expect_job_err(
        &template.replace(
            "extensions: [SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]",
            "extensions: [SERVICE, ENV_PARAMS, EXPR]",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> name:\n\texceeds 64 characters.",
        ],
    );
}

// ════════════════════════════════════════════════════════════════════
// <ServicePort> — §9 item 6, §9.3
// ════════════════════════════════════════════════════════════════════

fn service_with_ports(ports: &str) -> String {
    job_with_service_body(&format!(
        "    ports:\n{ports}    script:\n      actions:\n        onRun:\n          command: run\n"
    ))
}

#[test]
fn ports_must_not_be_empty() {
    expect_job_err(
        &job_with_service_body("    ports: []\n    script: {actions: {onRun: {command: run}}}\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports:\n\tmust not be empty.",
        ],
    );
    // A reference into an empty list says so, rather than listing nothing
    // after "declared ports:".
    expect_job_err(
        &job_with_service_body(
            "    ports: []\n    script: {actions: {onRun: {command: run, args: [\"{{ Service.Cache.main.port }}\"]}}}\n",
        ),
        SERVICE_EXTS,
        &[
            "2 validation errors for JobTemplate\n",
            "Service 'Cache' has no port 'main'; it declares no ports.",
            "services[0] -> ports:\n\tmust not be empty.",
        ],
    );
}

#[test]
fn ports_required() {
    let err = decode_job_template(
        yaml_val(&job_with_service_body(
            "    script: {actions: {onRun: {command: run}}}\n",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("ports is required");
    let msg = err.to_string();
    assert!(msg.contains("missing field `ports`"), "got: {msg}");
}

#[test]
fn ports_at_most_ten() {
    let ten: String = (0..10).map(|i| format!("      - name: p{i}\n")).collect();
    expect_job_ok(&service_with_ports(&ten), SERVICE_EXTS);
    let eleven: String = (0..11).map(|i| format!("      - name: p{i}\n")).collect();
    expect_job_err(
        &service_with_ports(&eleven),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports:\n\tmust not contain more than 10 elements.",
        ],
    );
}

#[test]
fn duplicate_port_names() {
    expect_job_err(
        &service_with_ports("      - name: main\n      - name: main\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports[1]:\n\tduplicate port name 'main'.",
        ],
    );
}

#[test]
fn port_name_must_be_identifier_and_not_file() {
    expect_job_err(
        &service_with_ports("      - name: \"main port\"\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports[0] -> name:\n\t'main port' is not a valid identifier.",
        ],
    );
    expect_job_err(
        &service_with_ports("      - name: File\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports[0] -> name:\n\tmust not be 'File'; it is reserved for Service.File.* references.",
        ],
    );
}

#[test]
fn port_number_range() {
    expect_job_err(
        &service_with_ports("      - name: main\n        port: 0\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports[0] -> port:\n\tmust be between 1 and 65535.",
        ],
    );
    expect_job_err(
        &service_with_ports("      - name: main\n        port: 65536\n"),
        SERVICE_EXTS,
        &["services[0] -> ports[0] -> port:\n\tmust be between 1 and 65535."],
    );
    expect_job_err(
        &service_with_ports("      - name: main\n        port: -1\n"),
        SERVICE_EXTS,
        &["services[0] -> ports[0] -> port:\n\tmust be between 1 and 65535."],
    );
    expect_job_err(
        &service_with_ports("      - name: main\n        port: \"http\"\n"),
        SERVICE_EXTS,
        &["services[0] -> ports[0] -> port:\n\tmust be an integer."],
    );
    expect_job_err(
        &service_with_ports("      - name: main\n        port: 80.5\n"),
        SERVICE_EXTS,
        &["services[0] -> ports[0] -> port:\n\tmust be an integer."],
    );
}

// ════════════════════════════════════════════════════════════════════
// <ServiceHealthCheck> — §9.4, §9.7 item 3
// ════════════════════════════════════════════════════════════════════

/// A service with ports `main` and `metrics`, the given `healthCheck`
/// body (indented six spaces), and the given extra actions (indented eight
/// spaces) beside `onRun`.
fn service_with_health(health: &str, extra_actions: &str) -> String {
    job_with_service_body(&format!(
        r#"    ports:
      - name: main
      - name: metrics
    healthCheck:
{health}    script:
      actions:
        onRun:
          command: run
{extra_actions}"#
    ))
}

const ON_HEALTH_CHECK: &str = "        onHealthCheck:\n          command: probe\n";

#[test]
fn tcp_connect_ports_must_be_declared() {
    expect_job_err(
        &service_with_health("      type: TCP_CONNECT\n      ports: [main, admin]\n", ""),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> healthCheck -> ports[1]:\n\treferences undeclared port 'admin'; declared ports: main, metrics.",
        ],
    );
}

/// The error text of decoding `template` as a Job Template.
fn job_err_text(template: &str) -> String {
    decode_job_template(
        yaml_val(template),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("Expected validation error")
    .to_string()
}

/// `n` port entries `      - name: <prefix><i>` (or the same name `n`
/// times when `same` is set).
fn port_entries(n: usize, prefix: &str, same: bool) -> String {
    (0..n)
        .map(|i| {
            if same {
                format!("      - name: {prefix}\n")
            } else {
                format!("      - name: {prefix}{i}\n")
            }
        })
        .collect()
}

/// §9.4 item 2 (R19): a `TCP_CONNECT` check's `ports` has at most 10
/// entries, as a Service's own `ports` does.
#[test]
fn tcp_connect_ports_at_most_ten() {
    let ports = port_entries(10, "p", false);
    let ten: Vec<String> = (0..10).map(|i| format!("p{i}")).collect();
    expect_job_ok(
        &service_with_ports_and_health(
            &ports,
            &format!(
                "      type: TCP_CONNECT\n      ports: [{}]\n",
                ten.join(", ")
            ),
        ),
        SERVICE_EXTS,
    );
    let eleven = format!("{}, p0", ten.join(", "));
    // The eleventh entry repeats p0, so it is also a repeated name.
    assert_eq!(
        job_err_text(&service_with_ports_and_health(
            &ports,
            &format!("      type: TCP_CONNECT\n      ports: [{eleven}]\n"),
        )),
        "Model validation error: 2 validation errors for JobTemplate\nservices[0] -> healthCheck \
         -> ports:\n\tmust not contain more than 10 elements.\nservices[0] -> healthCheck -> \
         ports[10]:\n\tduplicate port name 'p0'."
    );
}

/// §9.4 item 2 (R19): a `TCP_CONNECT` check names no port twice. The
/// repeated entry is reported once, as a repeat, not again as undeclared.
#[test]
fn tcp_connect_ports_no_repeated_name() {
    assert_eq!(
        job_err_text(&service_with_health(
            "      type: TCP_CONNECT\n      ports: [main, metrics, main, nope, nope]\n",
            "",
        )),
        "Model validation error: 3 validation errors for JobTemplate\nservices[0] -> healthCheck \
         -> ports[2]:\n\tduplicate port name 'main'.\nservices[0] -> healthCheck -> ports[3]:\n\t\
         references undeclared port 'nope'; declared ports: main, metrics.\nservices[0] -> \
         healthCheck -> ports[4]:\n\tduplicate port name 'nope'."
    );
}

/// A `TCP_CONNECT` check's `ports` errors are bounded whatever the list's
/// size: ten of a kind, then one that counts the rest; the declared ports
/// listed once, capped at 50 names; and each name echoed shortened to 64
/// characters.
#[test]
fn tcp_connect_port_errors_are_bounded() {
    // 25 entries, none declared: 10 errors, then a count of 15. The list
    // is also too long.
    let probed: Vec<String> = (0..25).map(|i| format!("q{i}")).collect();
    let text = job_err_text(&service_with_health(
        &format!(
            "      type: TCP_CONNECT\n      ports: [{}]\n",
            probed.join(", ")
        ),
        "",
    ));
    let mut expected = String::from(
        "Model validation error: 12 validation errors for JobTemplate\nservices[0] -> \
         healthCheck -> ports:\n\tmust not contain more than 10 elements.",
    );
    for i in 0..10 {
        expected.push_str(&format!(
            "\nservices[0] -> healthCheck -> ports[{i}]:\n\treferences undeclared port 'q{i}'; \
             declared ports: main, metrics."
        ));
    }
    expected.push_str(
        "\nservices[0] -> healthCheck -> ports:\n\tand 15 more entries that do not name a \
         declared TCP port.",
    );
    assert_eq!(text, expected);

    // A UDP port named counts in the same cap as an undeclared one; the
    // repeats have their own.
    let ports = "      - name: u\n        protocol: UDP\n      - name: t\n";
    let names: Vec<&str> = std::iter::repeat_n("u", 1)
        .chain((0..12).map(|_| "x"))
        .collect();
    let text = job_err_text(&service_with_ports_and_health(
        ports,
        &format!(
            "      type: TCP_CONNECT\n      ports: [{}]\n",
            names.join(", ")
        ),
    ));
    assert!(
        text.starts_with(
            "Model validation error: 14 validation errors for JobTemplate\nservices[0] -> \
             healthCheck -> ports:\n\tmust not contain more than 10 elements.\nservices[0] -> \
             healthCheck -> ports[0]:\n\tport 'u' has protocol UDP and cannot be probed by a \
             TCP_CONNECT health check; only TCP ports may be named.\nservices[0] -> healthCheck \
             -> ports[1]:\n\treferences undeclared port 'x'; declared ports: u, t.\n"
        ),
        "{text}"
    );
    assert!(
        text.ends_with(
            "services[0] -> healthCheck -> ports[11]:\n\tduplicate port name 'x'.\nservices[0] \
             -> healthCheck -> ports:\n\tand 1 more duplicate port names."
        ),
        "{text}"
    );

    // 60 declared ports (too many of their own) are listed as 50 names and
    // a count; a long name is shortened.
    let long = "n".repeat(100);
    let text = job_err_text(&service_with_ports_and_health(
        &port_entries(60, "p", false),
        &format!("      type: TCP_CONNECT\n      ports: [{long}]\n"),
    ));
    let listed: Vec<String> = (0..50).map(|i| format!("p{i}")).collect();
    assert_eq!(
        text,
        format!(
            "Model validation error: 2 validation errors for JobTemplate\nservices[0] -> \
             ports:\n\tmust not contain more than 10 elements.\nservices[0] -> healthCheck -> \
             ports[0]:\n\treferences undeclared port '{}...'; declared ports: {}, and 10 more.",
            "n".repeat(64),
            listed.join(", ")
        )
    );

    // With no ports declared the message says so.
    assert_eq!(
        job_err_text(&job_with_service_body(
            "    ports: []\n    healthCheck: {type: TCP_CONNECT, ports: [main]}\n    script: \
             {actions: {onRun: {command: run}}}\n"
        )),
        "Model validation error: 2 validation errors for JobTemplate\nservices[0] -> ports:\n\t\
         must not be empty.\nservices[0] -> healthCheck -> ports[0]:\n\treferences undeclared \
         port 'main'; no ports are declared."
    );
}

/// A Service's `ports` reports at most ten repeated names and ten reused
/// literal numbers, then counts the rest; a repeated name is shortened.
#[test]
fn service_port_duplicates_are_bounded() {
    let text = job_err_text(&service_with_ports(&port_entries(26, "main", true)));
    let mut expected = String::from(
        "Model validation error: 12 validation errors for JobTemplate\nservices[0] -> \
         ports:\n\tmust not contain more than 10 elements.",
    );
    for i in 1..=10 {
        expected.push_str(&format!(
            "\nservices[0] -> ports[{i}]:\n\tduplicate port name 'main'."
        ));
    }
    expected.push_str("\nservices[0] -> ports:\n\tand 15 more duplicate port names.");
    assert_eq!(text, expected);

    let numbered: String = (0..26)
        .map(|i| format!("      - name: p{i}\n        port: 80\n"))
        .collect();
    let text = job_err_text(&service_with_ports(&numbered));
    let mut expected = String::from(
        "Model validation error: 12 validation errors for JobTemplate\nservices[0] -> \
         ports:\n\tmust not contain more than 10 elements.",
    );
    for i in 1..=10 {
        expected.push_str(&format!(
            "\nservices[0] -> ports[{i}] -> port:\n\tTCP port 80 is also used by port 'p0'; two \
             ports with the same protocol must not have the same port number."
        ));
    }
    expected.push_str("\nservices[0] -> ports:\n\tand 15 more ports that reuse a port number.");
    assert_eq!(text, expected);

    // The same number in the other protocol's space is not a reuse.
    expect_job_ok(
        &service_with_ports(
            "      - name: a\n        port: 80\n      - name: b\n        port: 80\n        \
             protocol: UDP\n",
        ),
        SERVICE_EXTS,
    );
}

/// An integer too large or too small for `i64` in a Service's numeric field
/// is out of the field's range, not "not an integer": the range's message,
/// or "must be at most 9223372036854775807." where the range has no
/// smaller maximum. The spec sets no maximum there; it is this
/// implementation's limit.
#[test]
fn integers_too_large_for_i64_are_out_of_range() {
    let big = "99999999999999999999";
    for (body, expected) in [
        (
            format!("    ports:\n      - name: main\n        port: \"{big}\"\n"),
            "services[0] -> ports[0] -> port:\n\tmust be between 1 and 65535.".to_string(),
        ),
        (
            format!("    ports:\n      - name: main\n        port: \"-{big}\"\n"),
            "services[0] -> ports[0] -> port:\n\tmust be between 1 and 65535.".to_string(),
        ),
        (
            format!(
                "    ports:\n      - name: main\n    healthCheck:\n      type: TCP_CONNECT\n      \
                 readinessTimeoutSeconds: {big}\n"
            ),
            "services[0] -> healthCheck -> readinessTimeoutSeconds:\n\tmust be at most \
             9223372036854775807."
                .to_string(),
        ),
        (
            format!(
                "    ports:\n      - name: main\n    healthCheck:\n      type: TCP_CONNECT\n      \
                 failureThreshold: \"-{big}\"\n"
            ),
            "services[0] -> healthCheck -> failureThreshold:\n\tmust be > 0.".to_string(),
        ),
        (
            format!(
                "    ports:\n      - name: main\n    restartPolicy:\n      maxRestarts: \
                 \"{big}\"\n      completedTasks: KEEP\n"
            ),
            "services[0] -> restartPolicy -> maxRestarts:\n\tmust be at most \
             9223372036854775807."
                .to_string(),
        ),
        (
            format!(
                "    ports:\n      - name: main\n    restartPolicy:\n      maxRestarts: \
                 \"-{big}\"\n"
            ),
            "services[0] -> restartPolicy -> maxRestarts:\n\tmust be >= 0.".to_string(),
        ),
        // A value known here from a format string reads the same way.
        (
            format!(
                "    ports:\n      - name: main\n    healthCheck:\n      type: TCP_CONNECT\n      \
                 healthIntervalSeconds: \"1{{{{ 2 }}}}{big}\"\n"
            ),
            "services[0] -> healthCheck -> healthIntervalSeconds:\n\tmust be at most \
             9223372036854775807."
                .to_string(),
        ),
        (
            format!("    ports:\n      - name: main\n        port: \"1{{{{ 2 }}}}{big}\"\n"),
            "services[0] -> ports[0] -> port:\n\tmust be between 1 and 65535.".to_string(),
        ),
        (
            format!(
                "    ports:\n      - name: main\n    restartPolicy:\n      maxRestarts: \
                 \"-1{{{{ 2 }}}}{big}\"\n"
            ),
            "services[0] -> restartPolicy -> maxRestarts:\n\tmust be >= 0.".to_string(),
        ),
    ] {
        let template = job_with_service_body(&format!(
            "{body}    script:\n      actions:\n        onRun:\n          command: run\n"
        ));
        assert_eq!(
            job_err_text(&template),
            format!("Model validation error: 1 validation error for JobTemplate\n{expected}"),
            "{body}"
        );
    }
}

/// A health-check number whose value cannot be read is reported at its
/// field, as every other field's value is.
#[test]
fn health_check_number_decode_error_is_at_its_field() {
    assert_eq!(
        job_err_text(&service_with_health(
            "      type: TCP_CONNECT\n      readinessTimeoutSeconds: [1, 2]\n",
            "",
        )),
        "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> healthCheck -> \
         readinessTimeoutSeconds: invalid type: sequence, expected a string or number"
    );
    assert_eq!(
        job_err_text(&service_with_health(
            "      type: STDOUT\n      failureThreshold: {a: 1}\n",
            "",
        )),
        "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> healthCheck -> \
         failureThreshold: invalid type: map, expected a string or number"
    );
    assert_eq!(
        job_err_text(&service_with_health(
            "      type: TCP_CONNECT\n      ports: main\n",
            "",
        )),
        "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> healthCheck -> \
         ports: invalid type: string \"main\", expected a sequence"
    );
    // `ports` that is not a list, whatever kind of value it is.
    for (value, got) in [
        ("{a: 1}", "map"),
        ("-5", "integer `-5`"),
        ("5", "integer `5`"),
        ("true", "boolean `true`"),
        ("2.5", "floating point `2.5`"),
    ] {
        assert_eq!(
            job_err_text(&service_with_health(
                &format!("      type: TCP_CONNECT\n      ports: {value}\n"),
                "",
            )),
            format!(
                "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> \
                 healthCheck -> ports: invalid type: {got}, expected a sequence"
            ),
            "{value}"
        );
    }
    // An entry of `ports` is located at its index.
    assert_eq!(
        job_err_text(&service_with_health(
            "      type: TCP_CONNECT\n      ports: [main, 7, [x]]\n",
            "",
        )),
        "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> healthCheck -> \
         ports[1]: invalid type: integer `7`, expected a string"
    );
    assert_eq!(
        job_err_text(&service_with_health(
            "      type: TCP_CONNECT\n      ports: [main, [x]]\n",
            "",
        )),
        "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> healthCheck -> \
         ports[1]: invalid type: sequence, expected a string"
    );
}

/// A boolean in a health-check number is kept as its text, which is not an
/// integer, as for any other numeric field.
#[test]
fn health_check_booleans_are_not_integers() {
    for value in [serde_json::json!(true), serde_json::json!(false)] {
        let mut t = yaml_val(&job_with_service_body(MINIMAL_SERVICE_BODY));
        t["services"][0]["healthCheck"] =
            serde_json::json!({"type": "TCP_CONNECT", "failureThreshold": value});
        assert_eq!(
            decode_job_template(t, Some(SERVICE_EXTS), &CallerLimits::default())
                .expect_err("Expected validation error")
                .to_string(),
            "Model validation error: 1 validation error for JobTemplate\nservices[0] -> \
             healthCheck -> failureThreshold:\n\tmust be an integer."
        );
    }
}

/// A deeply nested value in a health-check field is read without
/// recursion that grows with its depth, and reported as any list or
/// mapping is.
#[test]
fn deeply_nested_health_check_values_are_reported_at_their_field() {
    let nested = |depth: usize, leaf: serde_json::Value| {
        (0..depth).fold(leaf, |v, _| serde_json::Value::Array(vec![v]))
    };
    let template = |health: serde_json::Value| {
        let mut t = yaml_val(&job_with_service_body(MINIMAL_SERVICE_BODY));
        t["services"][0]["healthCheck"] = health;
        t
    };
    let err = |t: serde_json::Value| {
        decode_job_template(t, Some(SERVICE_EXTS), &CallerLimits::default())
            .expect_err("Expected a decode error")
            .to_string()
    };
    let prefix =
        "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> healthCheck";
    assert_eq!(
        err(template(serde_json::json!({
            "type": "TCP_CONNECT",
            "failureThreshold": nested(1000, serde_json::json!(1))
        }))),
        format!(
            "{prefix} -> failureThreshold: invalid type: sequence, expected a string or number"
        )
    );
    assert_eq!(
        err(template(serde_json::json!({
            "type": "TCP_CONNECT",
            "ports": ["main", nested(1000, serde_json::json!("x"))]
        }))),
        format!("{prefix} -> ports[1]: invalid type: sequence, expected a string")
    );
    let mut map = serde_json::json!(1);
    for _ in 0..1000 {
        map = serde_json::json!({ "a": map });
    }
    assert_eq!(
        err(template(serde_json::json!({
            "type": "STDOUT",
            "healthIntervalSeconds": map
        }))),
        format!(
            "{prefix} -> healthIntervalSeconds: invalid type: map, expected a string or number"
        )
    );
}

/// The decode errors of a health check come in a fixed order whatever the
/// order of its keys: an unknown `type` (at `healthCheck -> type`), a
/// missing `type`, a field the `type` does not have (with its hint), and
/// only then a field's value that is not valid (at the field).
#[test]
fn health_check_decode_errors_come_type_first_then_fields_then_values() {
    let prefix =
        "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> healthCheck";
    for (health, expected) in [
        (
            "      type: HTTP\n      readinessTimeoutSeconds: [1]\n",
            " -> type: unknown variant `HTTP`, expected one of `TCP_CONNECT`, `COMMAND`, `STDOUT`",
        ),
        (
            "      readinessTimeoutSeconds: [1]\n",
            ": missing field `type`",
        ),
        (
            "      type: STDOUT\n      readinessIntervalSeconds: [1]\n",
            ": unknown field `readinessIntervalSeconds`, expected one of \
             `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`. \
             'readinessIntervalSeconds' does not apply to a STDOUT health check: the ready line \
             arrives when it arrives.",
        ),
        (
            "      type: COMMAND\n      ports: 5\n",
            ": unknown field `ports`, expected one of `readinessIntervalSeconds`, \
             `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`",
        ),
        (
            "      type: COMMAND\n      failureThreshold: [1]\n      zzz: 1\n",
            ": unknown field `zzz`, expected one of `readinessIntervalSeconds`, \
             `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`",
        ),
        // Keys come sorted: `aaa` is the first field the type does not
        // have.
        (
            "      type: COMMAND\n      zzz: 1\n      aaa: 2\n",
            ": unknown field `aaa`, expected one of `readinessIntervalSeconds`, \
             `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`",
        ),
        // The first value that is not valid, in key order.
        (
            "      type: TCP_CONNECT\n      readinessTimeoutSeconds: [1]\n      failureThreshold: \
             \"{{\"\n",
            " -> failureThreshold: Failed to parse",
        ),
    ] {
        let text = job_err_text(&service_with_health(
            health,
            ON_HEALTH_CHECK_IF_COMMAND(health),
        ));
        assert!(
            text.starts_with(&format!("{prefix}{expected}")),
            "{health}\n{text}"
        );
    }
}

/// `onHealthCheck` for a COMMAND check, so only the health check's own
/// error is reported.
#[allow(non_snake_case)]
fn ON_HEALTH_CHECK_IF_COMMAND(health: &str) -> &'static str {
    if health.contains("COMMAND") {
        ON_HEALTH_CHECK
    } else {
        ""
    }
}

/// Every name a `ports` message echoes is shortened to 64 characters: a
/// repeated name of a Service's, a requirement's and a check's `ports`, the
/// earlier port of a reused number, and a UDP port a check names.
#[test]
fn every_echoed_port_name_is_shortened() {
    let long = "n".repeat(100);
    let short = format!("{}...", "n".repeat(64));
    let exts = &["EXPR", "ENV_PARAMS", "SERVICE", "FEATURE_BUNDLE_1"];
    let err = |template: &str| {
        decode_job_template(yaml_val(template), Some(exts), &CallerLimits::default())
            .expect_err("Expected validation error")
            .to_string()
    };
    let fb1 = |t: String| {
        t.replace(
            "[SERVICE, ENV_PARAMS, EXPR]",
            "[SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]",
        )
    };
    assert_eq!(
        err(&fb1(service_with_ports(&format!(
            "      - name: {long}\n      - name: {long}\n"
        )))),
        format!(
            "Model validation error: 1 validation error for JobTemplate\nservices[0] -> \
             ports[1]:\n\tduplicate port name '{short}'."
        )
    );
    assert_eq!(
        err(&fb1(service_with_ports(&format!(
            "      - name: {long}\n        port: 80\n      - name: b\n        port: 80\n"
        )))),
        format!(
            "Model validation error: 1 validation error for JobTemplate\nservices[0] -> ports[1] \
             -> port:\n\tTCP port 80 is also used by port '{short}'; two ports with the same \
             protocol must not have the same port number."
        )
    );
    assert_eq!(
        err(&fb1(service_with_ports_and_health(
            &format!("      - name: {long}\n      - name: t\n"),
            &format!("      type: TCP_CONNECT\n      ports: [{long}, {long}]\n"),
        ))),
        format!(
            "Model validation error: 1 validation error for JobTemplate\nservices[0] -> \
             healthCheck -> ports[1]:\n\tduplicate port name '{short}'."
        )
    );
    assert_eq!(
        err(&fb1(service_with_ports_and_health(
            &format!("      - name: {long}\n        protocol: UDP\n      - name: t\n"),
            &format!("      type: TCP_CONNECT\n      ports: [{long}]\n"),
        ))),
        format!(
            "Model validation error: 1 validation error for JobTemplate\nservices[0] -> \
             healthCheck -> ports[0]:\n\tport '{short}' has protocol UDP and cannot be probed by \
             a TCP_CONNECT health check; only TCP ports may be named."
        )
    );
}

/// When two declared ports share a name, a check that names it reads the
/// first one's protocol (the repeated name is an error of its own).
#[test]
fn the_first_declared_port_of_a_name_decides_its_protocol() {
    assert_eq!(
        job_err_text(&service_with_ports_and_health(
            "      - name: a\n        protocol: UDP\n      - name: a\n      - name: t\n",
            "      type: TCP_CONNECT\n      ports: [a]\n",
        )),
        "Model validation error: 2 validation errors for JobTemplate\nservices[0] -> ports[1]:\n\t\
         duplicate port name 'a'.\nservices[0] -> healthCheck -> ports[0]:\n\tport 'a' has \
         protocol UDP and cannot be probed by a TCP_CONNECT health check; only TCP ports may be \
         named."
    );
}

#[test]
fn tcp_connect_ports_if_provided_not_empty() {
    expect_job_err(
        &service_with_health("      type: TCP_CONNECT\n      ports: []\n", ""),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> healthCheck -> ports:\n\tif provided, must not be empty.",
        ],
    );
}

#[test]
fn tcp_connect_declared_ports_accepted() {
    expect_job_ok(
        &service_with_health(
            "      type: TCP_CONNECT\n      ports: [metrics, main]\n      readinessTimeoutSeconds: 1\n",
            "",
        ),
        SERVICE_EXTS,
    );
}

/// §9.4 items 3–6: every numeric field of every form is a `<posinteger>`.
/// `readinessIntervalSeconds` is not a field of the `STDOUT` form (tested
/// separately); `failureThreshold` on `STDOUT` needs `healthIntervalSeconds`
/// beside it to reach the range check.
#[test]
fn health_numeric_fields_must_be_positive() {
    let cases: &[(&str, &str, &str, &str)] = &[
        ("TCP_CONNECT", "", "readinessIntervalSeconds", ""),
        ("TCP_CONNECT", "", "readinessTimeoutSeconds", ""),
        ("TCP_CONNECT", "", "healthIntervalSeconds", ""),
        ("TCP_CONNECT", "", "failureThreshold", ""),
        ("COMMAND", ON_HEALTH_CHECK, "readinessIntervalSeconds", ""),
        ("COMMAND", ON_HEALTH_CHECK, "readinessTimeoutSeconds", ""),
        ("COMMAND", ON_HEALTH_CHECK, "healthIntervalSeconds", ""),
        ("COMMAND", ON_HEALTH_CHECK, "failureThreshold", ""),
        ("STDOUT", "", "readinessTimeoutSeconds", ""),
        ("STDOUT", "", "healthIntervalSeconds", ""),
        (
            "STDOUT",
            "",
            "failureThreshold",
            "      healthIntervalSeconds: 5\n",
        ),
    ];
    for (ty, extra, field, companion) in cases {
        for bad in ["0", "-5"] {
            expect_job_err(
                &service_with_health(
                    &format!("      type: {ty}\n{companion}      {field}: {bad}\n"),
                    extra,
                ),
                SERVICE_EXTS,
                &[
                    "1 validation error for JobTemplate\n",
                    &format!("services[0] -> healthCheck -> {field}:\n\tmust be > 0."),
                ],
            );
        }
        expect_job_err(
            &service_with_health(
                &format!("      type: {ty}\n{companion}      {field}: \"soon\"\n"),
                extra,
            ),
            SERVICE_EXTS,
            &[&format!(
                "services[0] -> healthCheck -> {field}:\n\tmust be an integer."
            )],
        );
        // A format string is resolved at job creation, not checked here.
        expect_job_ok(
            &service_with_health(
                &format!("      type: {ty}\n{companion}      {field}: \"{{{{ Param.T }}}}\"\n"),
                extra,
            ),
            SERVICE_EXTS,
        );
        // A positive literal is accepted.
        expect_job_ok(
            &service_with_health(
                &format!("      type: {ty}\n{companion}      {field}: 7\n"),
                extra,
            ),
            SERVICE_EXTS,
        );
    }
}

/// §9.4 item 6: on a STDOUT check `failureThreshold` is
/// permitted only together with `healthIntervalSeconds`.
#[test]
fn stdout_failure_threshold_requires_health_interval() {
    expect_job_err(
        &service_with_health("      type: STDOUT\n      failureThreshold: 2\n", ""),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> healthCheck -> failureThreshold:\n\ta STDOUT health check gives \
             failureThreshold only together with healthIntervalSeconds; without a heartbeat \
             interval there is no probe for it to count.",
        ],
    );
    // A format string counts as given.
    expect_job_err(
        &service_with_health(
            "      type: STDOUT\n      failureThreshold: \"{{ Param.N }}\"\n",
            "",
        ),
        SERVICE_EXTS,
        &["services[0] -> healthCheck -> failureThreshold:\n\ta STDOUT health check gives"],
    );
    expect_job_ok(
        &service_with_health(
            "      type: STDOUT\n      healthIntervalSeconds: 15\n      failureThreshold: 2\n",
            "",
        ),
        SERVICE_EXTS,
    );
    expect_job_ok(
        &service_with_health("      type: STDOUT\n      healthIntervalSeconds: 15\n", ""),
        SERVICE_EXTS,
    );
}

/// §9.4 item 3: `readinessIntervalSeconds` does not apply to a STDOUT
/// check; it is not a property of that form and is rejected as unknown.
#[test]
fn stdout_readiness_interval_rejected() {
    let err = decode_job_template(
        yaml_val(&service_with_health(
            "      type: STDOUT\n      readinessIntervalSeconds: 1\n",
            "",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("readinessIntervalSeconds is not a STDOUT field");
    assert!(
        err.to_string()
            .contains("unknown field `readinessIntervalSeconds`"),
        "got: {err}"
    );
    // It is accepted on both other forms (§9.4 item 3: default 1 for
    // TCP_CONNECT, 5 for COMMAND).
    expect_job_ok(
        &service_with_health(
            "      type: TCP_CONNECT\n      readinessIntervalSeconds: 5\n",
            "",
        ),
        SERVICE_EXTS,
    );
    expect_job_ok(
        &service_with_health(
            "      type: COMMAND\n      readinessIntervalSeconds: 5\n",
            ON_HEALTH_CHECK,
        ),
        SERVICE_EXTS,
    );
}

#[test]
fn command_requires_on_health_check() {
    expect_job_err(
        &service_with_health("      type: COMMAND\n", ""),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> script -> actions:\n\tonHealthCheck must be defined when healthCheck.type is COMMAND.",
        ],
    );
}

#[test]
fn on_health_check_forbidden_unless_command() {
    // Explicit TCP_CONNECT.
    expect_job_err(
        &service_with_health("      type: TCP_CONNECT\n", ON_HEALTH_CHECK),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> script -> actions -> onHealthCheck:\n\tonHealthCheck must not be defined when healthCheck.type is TCP_CONNECT.",
        ],
    );
    // STDOUT.
    expect_job_err(
        &service_with_health("      type: STDOUT\n", ON_HEALTH_CHECK),
        SERVICE_EXTS,
        &["services[0] -> script -> actions -> onHealthCheck:\n\tonHealthCheck must not be defined when healthCheck.type is STDOUT."],
    );
    // The default (no healthCheck) is TCP_CONNECT.
    expect_job_err(
        &job_with_service_body(&format!(
            "    ports: [{{name: main}}]\n    script:\n      actions:\n        onRun:\n          command: run\n{ON_HEALTH_CHECK}"
        )),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> script -> actions -> onHealthCheck:\n\tonHealthCheck must not be defined when healthCheck.type is TCP_CONNECT.",
        ],
    );
}

#[test]
fn health_check_unknown_type_rejected() {
    let err = decode_job_template(
        yaml_val(&service_with_health("      type: HTTP\n", "")),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("unknown health check type");
    let msg = err.to_string();
    assert!(
        msg.contains("unknown variant `HTTP`, expected one of `TCP_CONNECT`, `COMMAND`, `STDOUT`"),
        "got: {msg}"
    );
}

#[test]
fn health_check_rejects_fields_of_other_types() {
    let err = decode_job_template(
        yaml_val(&service_with_health(
            "      type: STDOUT\n      ports: [main]\n",
            "",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("ports is TCP_CONNECT-only");
    assert!(
        err.to_string().contains("unknown field `ports`"),
        "got: {err}"
    );
    let err = decode_job_template(
        yaml_val(&service_with_health(
            "      type: COMMAND\n      ports: [main]\n",
            ON_HEALTH_CHECK,
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("ports is TCP_CONNECT-only");
    assert!(
        err.to_string().contains("unknown field `ports`"),
        "got: {err}"
    );
}

/// The pre-RFC-revision spellings — `readinessCheck` on `<Service>`,
/// `onReadinessCheck` on `<ServiceActions>`, and `timeoutSeconds` /
/// `intervalSeconds` on the check — are unknown properties and are
/// rejected, like the conformance fixtures
/// `9.3--health-old-readiness-check-key` and
/// `9.3--health-old-timeout-seconds-key` require.
#[test]
fn old_readiness_spellings_rejected_as_unknown() {
    let cases = [
        (
            job_with_service_body(
                "    ports: [{name: main}]\n    readinessCheck:\n      type: TCP_CONNECT\n    \
                 script:\n      actions:\n        onRun:\n          command: run\n",
            ),
            "unknown field `readinessCheck`",
        ),
        (
            service_with_health("      type: TCP_CONNECT\n      timeoutSeconds: 60\n", ""),
            "unknown field `timeoutSeconds`",
        ),
        (
            service_with_health(
                "      type: COMMAND\n      intervalSeconds: 5\n",
                ON_HEALTH_CHECK,
            ),
            "unknown field `intervalSeconds`",
        ),
        (
            service_with_health(
                "      type: COMMAND\n",
                "        onReadinessCheck:\n          command: probe\n",
            ),
            "unknown field `onReadinessCheck`",
        ),
    ];
    for (template, expected) in cases {
        let err = decode_job_template(
            yaml_val(&template),
            Some(SERVICE_EXTS),
            &CallerLimits::default(),
        )
        .expect_err(expected);
        assert!(err.to_string().contains(expected), "got: {err}");
    }
}

// ════════════════════════════════════════════════════════════════════
// <ServicePort>.protocol — §9.3 item 3, §9 items 6.4 and 7
// ════════════════════════════════════════════════════════════════════

/// A service with the given `ports` list body (indented six spaces) and
/// optional `healthCheck` body (indented six spaces; empty = omitted).
fn service_with_ports_and_health(ports: &str, health: &str) -> String {
    let health = if health.is_empty() {
        String::new()
    } else {
        format!("    healthCheck:\n{health}")
    };
    job_with_service_body(&format!(
        "    ports:\n{ports}{health}    script:\n      actions:\n        onRun:\n          command: run\n"
    ))
}

#[test]
fn port_protocol_defaults_to_tcp_and_accepts_both_literals() {
    let jt = expect_job_ok(
        &service_with_ports_and_health(
            "      - name: ingest\n        protocol: UDP\n      - name: api\n      - name: admin\n        protocol: TCP\n",
            "",
        ),
        SERVICE_EXTS,
    );
    let svc = &jt.services.as_ref().unwrap()[0];
    let protocols: Vec<ServicePortProtocol> = svc.ports.iter().map(|p| p.protocol).collect();
    assert_eq!(
        protocols,
        vec![
            ServicePortProtocol::Udp,
            ServicePortProtocol::Tcp,
            ServicePortProtocol::Tcp
        ]
    );
    assert_eq!(
        svc.tcp_port_names().collect::<Vec<_>>(),
        vec!["api", "admin"]
    );
}

#[test]
fn port_protocol_is_a_case_sensitive_enum_not_a_format_string() {
    for bad in ["udp", "SCTP", "{{ Param.P }}"] {
        let err = decode_job_template(
            yaml_val(&service_with_ports_and_health(
                &format!("      - name: main\n        protocol: \"{bad}\"\n"),
                "",
            )),
            Some(SERVICE_EXTS),
            &CallerLimits::default(),
        )
        .expect_err("invalid protocol");
        assert!(
            err.to_string()
                .contains(&format!("unknown variant `{bad}`")),
            "got: {err}"
        );
    }
}

#[test]
fn tcp_connect_may_not_name_a_udp_port() {
    expect_job_err(
        &service_with_ports_and_health(
            "      - name: ingest\n        protocol: UDP\n      - name: api\n",
            "      type: TCP_CONNECT\n      ports: [api, ingest]\n",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> healthCheck -> ports[1]:\n\tport 'ingest' has protocol UDP and cannot be probed by a TCP_CONNECT health check; only TCP ports may be named.",
        ],
    );
    // Naming the TCP port alone is fine.
    expect_job_ok(
        &service_with_ports_and_health(
            "      - name: ingest\n        protocol: UDP\n      - name: api\n",
            "      type: TCP_CONNECT\n      ports: [api]\n",
        ),
        SERVICE_EXTS,
    );
}

#[test]
fn all_udp_service_requires_stdout_or_command_health_check() {
    // Omitted: the default TCP_CONNECT has nothing to probe.
    expect_job_err(
        &service_with_ports_and_health("      - name: ingest\n        protocol: UDP\n", ""),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> healthCheck:\n\tthe default TCP_CONNECT health check has no TCP port to probe: none of the Service's ports has protocol TCP, so a healthCheck of type STDOUT or COMMAND is required.",
        ],
    );
    // Explicit TCP_CONNECT without `ports`: its default list is empty.
    expect_job_err(
        &service_with_ports_and_health(
            "      - name: ingest\n        protocol: UDP\n      - name: discovery\n        protocol: UDP\n",
            "      type: TCP_CONNECT\n      readinessTimeoutSeconds: 30\n",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> healthCheck:\n\ta TCP_CONNECT health check has no TCP port to probe: none of the Service's ports has protocol TCP, so a healthCheck of type STDOUT or COMMAND is required.",
        ],
    );
    // STDOUT and COMMAND are accepted.
    expect_job_ok(
        &service_with_ports_and_health(
            "      - name: ingest\n        protocol: UDP\n",
            "      type: STDOUT\n      readinessTimeoutSeconds: 60\n",
        ),
        SERVICE_EXTS,
    );
    expect_job_ok(
        &job_with_service_body(
            "    ports:\n      - name: ingest\n        protocol: UDP\n    healthCheck:\n      type: COMMAND\n    script:\n      actions:\n        onRun:\n          command: run\n        onHealthCheck:\n          command: probe\n",
        ),
        SERVICE_EXTS,
    );
    // A mixed Service may omit the check: the default probes the TCP port.
    expect_job_ok(
        &service_with_ports_and_health(
            "      - name: ingest\n        protocol: UDP\n      - name: api\n",
            "",
        ),
        SERVICE_EXTS,
    );
}

#[test]
fn same_port_number_twice_in_one_protocol_is_rejected() {
    // TCP given and defaulted.
    expect_job_err(
        &service_with_ports_and_health(
            "      - name: main\n        port: 6379\n      - name: admin\n        port: 6379\n        protocol: TCP\n",
            "",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports[1] -> port:\n\tTCP port 6379 is also used by port 'main'; two ports with the same protocol must not have the same port number.",
        ],
    );
    // UDP twice.
    expect_job_err(
        &service_with_ports_and_health(
            "      - name: ingest\n        port: 8125\n        protocol: UDP\n      - name: trace\n        port: 8125\n        protocol: UDP\n",
            "      type: STDOUT\n",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> ports[1] -> port:\n\tUDP port 8125 is also used by port 'ingest'; two ports with the same protocol must not have the same port number.",
        ],
    );
}

#[test]
fn same_port_number_across_protocols_is_allowed() {
    let jt = expect_job_ok(
        &service_with_ports_and_health(
            "      - name: tcp\n        port: 5353\n      - name: udp\n        port: 5353\n        protocol: UDP\n",
            "",
        ),
        SERVICE_EXTS,
    );
    let svc = &jt.services.as_ref().unwrap()[0];
    assert_eq!(svc.ports[0].port.as_ref().unwrap().raw(), "5353");
    assert_eq!(svc.ports[1].port.as_ref().unwrap().raw(), "5353");
}

#[test]
fn duplicate_port_number_check_defers_format_strings_to_job_creation() {
    // A format-string number is not compared at template validation.
    expect_job_ok(
        &service_with_ports_and_health(
            "      - name: main\n        port: 6379\n      - name: admin\n        port: \"{{ Param.P }}\"\n",
            "",
        ),
        SERVICE_EXTS,
    );
}

// ════════════════════════════════════════════════════════════════════
// <ServiceRestartPolicy> — §9.5
// ════════════════════════════════════════════════════════════════════

fn service_with_restart_policy(policy: &str) -> String {
    job_with_service_body(&format!(
        "    ports: [{{name: main}}]\n    restartPolicy:\n{policy}    script: {{actions: {{onRun: {{command: run}}}}}}\n"
    ))
}

#[test]
fn max_restarts_must_be_non_negative() {
    expect_job_err(
        &service_with_restart_policy("      maxRestarts: -1\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> restartPolicy -> maxRestarts:\n\tmust be >= 0.",
        ],
    );
    expect_job_err(
        &service_with_restart_policy("      maxRestarts: many\n"),
        SERVICE_EXTS,
        &["services[0] -> restartPolicy -> maxRestarts:\n\tmust be an integer."],
    );
    expect_job_ok(
        &service_with_restart_policy("      maxRestarts: 0\n"),
        SERVICE_EXTS,
    );
    expect_job_ok(
        &service_with_restart_policy("      maxRestarts: \"{{ Param.Attempts2 }}\"\n"),
        SERVICE_EXTS,
    );
}

#[test]
fn completed_tasks_must_be_keep_or_rerun() {
    let err = decode_job_template(
        yaml_val(&service_with_restart_policy(
            "      completedTasks: RETRY\n",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("invalid completedTasks");
    assert!(
        err.to_string()
            .contains("unknown variant `RETRY`, expected `KEEP` or `RERUN`"),
        "got: {err}"
    );
    let jt = expect_job_ok(
        &service_with_restart_policy("      completedTasks: KEEP\n"),
        SERVICE_EXTS,
    );
    assert_eq!(
        jt.services.as_ref().unwrap()[0]
            .restart_policy()
            .completed_tasks,
        Some(CompletedTasksPolicy::Keep)
    );
    let jt = expect_job_ok(&service_with_restart_policy("      {}\n"), SERVICE_EXTS);
    assert_eq!(
        jt.services.as_ref().unwrap()[0]
            .restart_policy()
            .completed_tasks,
        None
    );
}

/// §9.5 item 2: a literal `maxRestarts` greater than 0
/// without `completedTasks` is rejected at template validation, on the
/// `restartPolicy`; 0 (explicit or the default) needs none, and a format
/// string is checked when it is resolved at job creation.
#[test]
fn completed_tasks_is_required_when_max_restarts_is_positive() {
    expect_job_err(
        &service_with_restart_policy("      maxRestarts: 2\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> restartPolicy:\n\tcompletedTasks must be provided when maxRestarts is \
             greater than 0 (maxRestarts is 2): a template that allows relaunch must say what a \
             relaunch means for completed Tasks, KEEP or RERUN (Template Schemas §9.5 item 2).",
        ],
    );
    // The boundary: 1 is "greater than 0".
    expect_job_err(
        &service_with_restart_policy("      maxRestarts: 1\n"),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> restartPolicy:\n\tcompletedTasks must be provided when maxRestarts is \
             greater than 0 (maxRestarts is 1):",
        ],
    );
    expect_job_ok(
        &service_with_restart_policy("      maxRestarts: 2\n      completedTasks: RERUN\n"),
        SERVICE_EXTS,
    );
    expect_job_ok(
        &service_with_restart_policy("      maxRestarts: 0\n"),
        SERVICE_EXTS,
    );
    // Deferred to job creation for a format string.
    expect_job_ok(
        &service_with_restart_policy("      maxRestarts: \"{{ Param.Attempts2 }}\"\n"),
        SERVICE_EXTS,
    );
}

// ════════════════════════════════════════════════════════════════════
// Reused validators — variables, hostRequirements, actions, embedded files
// ════════════════════════════════════════════════════════════════════

#[test]
fn service_variables_follow_environment_variable_rules() {
    expect_job_err(
        &job_with_service_body(
            "    ports: [{name: main}]\n    variables: {}\n    script: {actions: {onRun: {command: run}}}\n",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> variables:\n\tif provided, must not be empty.",
        ],
    );
    expect_job_err(
        &job_with_service_body(
            "    ports: [{name: main}]\n    variables:\n      1X: a\n    script: {actions: {onRun: {command: run}}}\n",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> variables -> 1X:\n\tvariable name '1X' cannot start with a digit.",
        ],
    );
    expect_job_err(
        &job_with_service_body(
            "    ports: [{name: main}]\n    variables:\n      X: \"a\\u0000b\"\n    script: {actions: {onRun: {command: run}}}\n",
        ),
        SERVICE_EXTS,
        &[
            "services[0] -> variables -> X:\n\tvalue contains a NUL byte, which cannot be represented in a process environment.",
        ],
    );
}

#[test]
fn service_host_requirements_follow_step_rules() {
    // SERVICE requires ENV_PARAMS, where an empty object means no
    // requirements (Template Schemas §3.3), for a Service as for a Step.
    expect_job_ok(
        &job_with_service_body(
            "    ports: [{name: main}]\n    hostRequirements: {}\n    script: {actions: {onRun: {command: run}}}\n",
        ),
        SERVICE_EXTS,
    );
    // A string that is not exactly one expression is rejected in place of
    // an `anyOf` list, as for a Step.
    expect_job_err(
        &job_with_service_body(
            "    ports: [{name: main}]\n    hostRequirements: {attributes: [{name: attr.worker.os.family, anyOf: \"x{{ 'linux' }}\"}]}\n    script: {actions: {onRun: {command: run}}}\n",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> hostRequirements -> attributes[0] -> anyOf:\n\tmust be a list of values, \
             or a string that is exactly one {{ }} expression with no other text.",
        ],
    );
    expect_job_err(
        &job_with_service_body(
            r#"    ports: [{name: main}]
    hostRequirements:
      amounts:
        - name: amount.worker.memory
          min: -1
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> hostRequirements -> amounts[0] -> min:\n\tmust be non-negative.",
        ],
    );
}

#[test]
fn attr_worker_preemptible_is_a_standard_attribute() {
    // RFC 0009 adds `attr.worker.preemptible` (values "true"/"false") to
    // the standard attribute table. It is not gated by SERVICE.
    expect_job_ok(
        r#"
specificationVersion: "jobtemplate-2023-09"
name: Test
steps:
  - name: S
    hostRequirements:
      attributes:
        - name: attr.worker.preemptible
          anyOf: ["false"]
    script: {actions: {onRun: {command: run}}}
"#,
        NO_SERVICE_EXTS,
    );
    expect_job_err(
        r#"
specificationVersion: "jobtemplate-2023-09"
name: Test
steps:
  - name: S
    hostRequirements:
      attributes:
        - name: attr.worker.preemptible
          anyOf: ["maybe"]
    script: {actions: {onRun: {command: run}}}
"#,
        NO_SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "steps[0] -> hostRequirements -> attributes[0] -> anyOf:\n\tvalue 'maybe' is not valid for attr.worker.preemptible.",
        ],
    );
    expect_job_err(
        &job_with_service_body(
            r#"    ports: [{name: main}]
    hostRequirements:
      attributes:
        - name: attr.worker.preemptible
          anyOf: ["no"]
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> hostRequirements -> attributes[0] -> anyOf:\n\tvalue 'no' is not valid for attr.worker.preemptible.",
        ],
    );
}

#[test]
fn service_actions_follow_action_rules() {
    expect_job_err(
        &job_with_service_body(
            "    ports: [{name: main}]\n    script: {actions: {onRun: {command: \"\"}}}\n",
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> script -> actions -> onRun -> command:\n\tmust not be empty.",
        ],
    );
    expect_job_err(
        &job_with_service_body(
            r#"    ports: [{name: main}]
    script:
      actions:
        onEnter:
          command: init
          args: []
        onRun:
          command: run
        onExit:
          command: cleanup
          timeout: 0
"#,
        ),
        SERVICE_EXTS,
        &[
            "2 validation errors for JobTemplate\n",
            "services[0] -> script -> actions -> onEnter -> args:\n\tif provided, must not be empty.",
            "services[0] -> script -> actions -> onExit:\n\ttimeout must be > 0.",
        ],
    );
}

#[test]
fn service_on_run_required() {
    let err = decode_job_template(
        yaml_val(&job_with_service_body(
            "    ports: [{name: main}]\n    script: {actions: {onEnter: {command: init}}}\n",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("onRun is required");
    assert!(
        err.to_string().contains("missing field `onRun`"),
        "got: {err}"
    );
}

#[test]
fn service_rejects_unknown_fields() {
    let err = decode_job_template(
        yaml_val(&job_with_service_body(
            "    ports: [{name: main}]\n    replicas: 2\n    script: {actions: {onRun: {command: run}}}\n",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("unknown field");
    assert!(
        err.to_string().contains("unknown field `replicas`"),
        "got: {err}"
    );
    let err = decode_job_template(
        yaml_val(&job_with_service_body(
            "    ports: [{name: main, transport: UDP}]\n    script: {actions: {onRun: {command: run}}}\n",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("unknown port field");
    assert!(
        err.to_string().contains("unknown field `transport`"),
        "got: {err}"
    );
    let err = decode_job_template(
        yaml_val(&job_with_service_body(
            "    ports: [{name: main}]\n    script: {actions: {onRun: {command: run}, onWrapTaskRun: {command: w}}}\n",
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("unknown action");
    assert!(
        err.to_string().contains("unknown field `onWrapTaskRun`"),
        "got: {err}"
    );
}

/// `serviceEnvironments` is not a `<Service>` property: the RFC rejected a
/// Service-scoped Environment list (Rejected Ideas, "`serviceEnvironments`,
/// a Service-scoped Environment list") in favor of provisioning in
/// `onEnter`. It is an unknown field like any other, in a Job Template and
/// in an Environment Template's `services`.
#[test]
fn service_environments_is_not_a_property() {
    const SERVICE_ENVIRONMENTS: &str = r#"    serviceEnvironments:
      - name: Provision
        script:
          actions:
            onEnter: { command: init }
    ports: [{name: main}]
    script: {actions: {onRun: {command: run}}}
"#;
    let err = decode_job_template(
        yaml_val(&job_with_service_body(SERVICE_ENVIRONMENTS)),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("serviceEnvironments is not a property");
    assert!(
        err.to_string()
            .contains("unknown field `serviceEnvironments`"),
        "got: {err}"
    );

    let err = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR]\nservices:\n  - name: Cache\n{SERVICE_ENVIRONMENTS}"
        )),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect_err("serviceEnvironments is not a property");
    assert!(
        err.to_string()
            .contains("unknown field `serviceEnvironments`"),
        "got: {err}"
    );
}

#[test]
fn service_embedded_files_follow_embedded_file_rules() {
    expect_job_err(
        &job_with_service_body(
            r#"    ports: [{name: main}]
    script:
      actions:
        onRun:
          command: run
      embeddedFiles: []
"#,
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> script -> embeddedFiles:\n\tmust not be empty.",
        ],
    );
    expect_job_err(
        &job_with_service_body(
            r#"    ports: [{name: main}]
    script:
      actions:
        onRun:
          command: run
      embeddedFiles:
        - name: Run
          type: TEXT
          data: "a"
        - name: Run
          type: TEXT
"#,
        ),
        SERVICE_EXTS,
        &[
            "2 validation errors for JobTemplate\n",
            "services[0] -> script -> embeddedFiles[1]:\n\tduplicate embedded file name 'Run'.",
            "services[0] -> script -> embeddedFiles[1]:\n\tembedded file 'Run' is missing 'data' field.",
        ],
    );
    expect_job_err(
        &job_with_service_body(
            r#"    ports: [{name: main}]
    script:
      actions:
        onRun:
          command: run
      embeddedFiles:
        - name: Run
          type: TEXT
          filename: "../escape"
          data: "a"
"#,
        ),
        SERVICE_EXTS,
        &[
            "1 validation error for JobTemplate\n",
            "services[0] -> script -> embeddedFiles[0] -> filename:\n\tmust not contain path separators.",
        ],
    );
}

#[test]
fn errors_accumulate_across_services() {
    expect_job_err(
        &job_with_services(
            r#"  - name: A
    ports: [{name: main}, {name: main}]
    script: {actions: {onRun: {command: run}}}
  - name: B
    ports: [{name: main}]
    healthCheck:
      type: TCP_CONNECT
      ports: [nope]
    script: {actions: {onRun: {command: run}}}
"#,
        ),
        SERVICE_EXTS,
        &[
            "2 validation errors for JobTemplate\n",
            "services[0] -> ports[1]:\n\tduplicate port name 'main'.",
            "services[1] -> healthCheck -> ports[0]:\n\treferences undeclared port 'nope'; declared ports: main.",
        ],
    );
}

// ════════════════════════════════════════════════════════════════════
// RFC 0009 "Basic Examples" — verbatim fixtures in tests/fixtures/rfc0009/
// ════════════════════════════════════════════════════════════════════

/// A fixture decodes as a job template, as written in the RFC.
fn expect_fixture_job_ok(fixture: &str) -> openjd_model::template::JobTemplate {
    expect_job_ok(fixture, SERVICE_EXTS)
}

/// The Step lists `service:Cache` and its embedded file references
/// `Service.Cache.main.connectAddress` and `.port`; the Service's own
/// `onRun` references its `bindAddress`: every `Service.*` reference in the
/// RFC example resolves.
#[test]
fn rfc_example_valkey_shared_store_verbatim() {
    let jt = expect_fixture_job_ok(RFC_VALKEY);
    assert_eq!(jt.services.as_ref().unwrap()[0].name, "Cache");
}

/// `RenderTiles`'s `onRun` args use
/// `join_host_port(Service.Coordinator.api.connectAddress, ...)`, and the
/// Service's `onRun` uses its own `bindAddress`. Only `RenderTiles` lists
/// `service:Coordinator` in its `dependencies`, so the Service's scope is
/// that one Step (§9.1).
#[test]
fn rfc_example_step_coordinator_verbatim() {
    let jt = expect_fixture_job_ok(RFC_COORDINATOR);
    assert_eq!(jt.services.as_ref().unwrap()[0].name, "Coordinator");
    let scopes = compute_service_scopes(&jt).unwrap();
    assert_eq!(
        scopes.get("Coordinator").unwrap().scope,
        ServiceScope::steps(["RenderTiles"])
    );
}

/// `externalServices` declares `Cache` with port `main`; the Step lists
/// `service:Cache` and uses `Service.Cache.main.connectAddress` and `.port`
/// (§1.1, §9.9).
#[test]
fn rfc_example_required_queue_cache_verbatim() {
    let jt = expect_fixture_job_ok(RFC_REQUIRED_QUEUE_CACHE);
    assert!(jt.services.is_none());
    let reqs = jt.external_services();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].name, "Cache");
    assert_eq!(reqs[0].port_names().collect::<Vec<_>>(), vec!["main"]);
    assert_eq!(reqs[0].ports[0].protocol, ServicePortProtocol::Tcp);
}

/// `SpatialIndex` lists `dependsOn: BuildIndex`; `RunQueries` lists
/// `service: SpatialIndex` and not `BuildIndex`, so the Service's scope is
/// `RunQueries` alone and `BuildIndex` is in no Service's scope (§9.1). The
/// STDOUT health check gives only `readinessTimeoutSeconds`.
#[test]
fn rfc_example_spatial_index_verbatim() {
    let jt = expect_fixture_job_ok(RFC_SPATIAL_INDEX);
    let services = jt.services.as_ref().unwrap();
    assert_eq!(services.len(), 1);
    let svc = &services[0];
    assert_eq!(svc.name, "SpatialIndex");
    assert_eq!(svc.port_names().collect::<Vec<_>>(), vec!["api"]);
    assert_eq!(svc.health_check().type_name(), "STDOUT");
    assert_eq!(
        svc.health_check()
            .readiness_timeout_seconds()
            .unwrap()
            .raw(),
        "3600"
    );
    assert_eq!(
        svc.restart_policy().completed_tasks,
        Some(CompletedTasksPolicy::Keep)
    );
    let deps: Vec<_> = svc
        .dependencies
        .iter()
        .flatten()
        .map(|d| (d.step(), d.service()))
        .collect();
    assert_eq!(deps, vec![(Some("BuildIndex"), None)]);
    let scopes = compute_service_scopes(&jt).unwrap();
    assert_eq!(
        scopes.get("SpatialIndex").unwrap().scope,
        ServiceScope::steps(["RunQueries"])
    );
}

/// A UDP `ingest` port and a TCP `api` port, fronted by a `Proxy` Service
/// that lists `service:Metrics`. `RenderFrames` lists `service:Metrics`;
/// `Report` lists `service:Proxy`, so by the transitive rule (§9.1) it is in
/// the sink's scope too: the sink's scope is both Steps, the proxy's is
/// `Report` alone.
#[test]
fn metrics_sink_udp_and_transitive_scope() {
    let jt = expect_fixture_job_ok(METRICS_SINK);
    let services = jt.services.as_ref().unwrap();
    let svc = &services[0];
    assert_eq!(svc.name, "Metrics");
    assert_eq!(svc.ports[0].protocol, ServicePortProtocol::Udp);
    assert_eq!(svc.ports[1].protocol, ServicePortProtocol::Tcp);
    assert_eq!(services[1].name, "Proxy");
    let scopes = compute_service_scopes(&jt).unwrap();
    let metrics = scopes.get("Metrics").unwrap();
    assert_eq!(
        metrics.scope,
        ServiceScope::steps(["RenderFrames", "Report"])
    );
    assert_eq!(metrics.dependent_services, vec!["Proxy".to_string()]);
    let proxy = scopes.get("Proxy").unwrap();
    assert_eq!(proxy.scope, ServiceScope::steps(["Report"]));
    assert!(proxy.depends_on_services.contains("Metrics"));
}

/// The Environment Template's `environment`, which lists the Service,
/// references
/// the document's own Service in its `variables`, and the Service's `onRun`
/// references its `bindAddress` (§1.2.2).
#[test]
fn rfc_example_queue_cache_environment_verbatim() {
    let et = decode_environment_template(
        yaml_val(RFC_QUEUE_CACHE_ENV),
        Some(SERVICE_EXTS),
        &CallerLimits::default(),
    )
    .expect("expected successful decode");
    assert_eq!(et.services()[0].name, "Cache");
    let env = et.environment.as_ref().unwrap();
    assert_eq!(env.name, "CacheClient");
    // The Environment lists the Service it references (§4 item 8).
    assert_eq!(env.listed_services().collect::<Vec<_>>(), vec!["Cache"]);
}

#[test]
fn rfc_example_queue_cache_consumer_verbatim() {
    // The consumer job template does not use SERVICE at all and decodes
    // as-is, with or without the extension available.
    let jt = expect_fixture_job_ok(RFC_QUEUE_CACHE_CONSUMER);
    assert!(jt.services.is_none());
    assert!(!jt.profile().has_extension(ModelExtension::Service));
    expect_job_ok(RFC_QUEUE_CACHE_CONSUMER, NO_SERVICE_EXTS);
}

/// The RFC job examples with the Step scripts' `Service.*` references
/// replaced by literals: the Service declarations validate on their own,
/// independent of the scope rules.
#[test]
fn rfc_example_valkey_shared_store_services_validate() {
    let template = RFC_VALKEY
        .replace("'{{ Service.Cache.main.connectAddress }}'", "localhost")
        .replace(
            "--valkey-port {{ Service.Cache.main.port }}",
            "--valkey-port 6379",
        );
    // The Service's own onRun args keep their Service.* references; only
    // the Step script's were replaced.
    assert!(template.contains("{{ Service.Cache.main.bindAddress }}"));
    let jt = expect_fixture_job_ok(&template);
    let cache = &jt.services.as_ref().unwrap()[0];
    assert_eq!(cache.name, "Cache");
    assert_eq!(cache.port_names().collect::<Vec<_>>(), vec!["main"]);
    assert_eq!(cache.health_check().type_name(), "TCP_CONNECT");
    assert_eq!(
        cache
            .health_check()
            .readiness_timeout_seconds()
            .unwrap()
            .raw(),
        "60"
    );
    let policy = cache.restart_policy();
    assert_eq!(policy.max_restarts.as_ref().unwrap().raw(), "3");
    assert_eq!(policy.completed_tasks, Some(CompletedTasksPolicy::Keep));
    assert_eq!(
        cache.script.actions.on_run.args.as_ref().unwrap()[1].raw(),
        "{{ Service.Cache.main.port }}"
    );
}

#[test]
fn rfc_example_step_coordinator_services_validate() {
    let template = RFC_COORDINATOR.replace(
        "\"http://{{ join_host_port(Service.Coordinator.api.connectAddress, Service.Coordinator.api.port) }}\"",
        "\"http://localhost:8080\"",
    );
    let jt = expect_fixture_job_ok(&template);
    let coordinator = &jt.services.as_ref().unwrap()[0];
    assert_eq!(coordinator.name, "Coordinator");
    assert_eq!(
        coordinator.port_names().collect::<Vec<_>>(),
        vec!["api", "metrics"]
    );
    assert_eq!(coordinator.health_check().type_name(), "COMMAND");
    assert_eq!(
        coordinator
            .health_check()
            .readiness_timeout_seconds()
            .unwrap()
            .raw(),
        "120"
    );
    let policy = coordinator.restart_policy();
    assert_eq!(policy.max_restarts.as_ref().unwrap().raw(), "1");
    assert_eq!(policy.completed_tasks, Some(CompletedTasksPolicy::Rerun));
    let names: Vec<&str> = coordinator
        .script
        .actions
        .iter_named()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, vec!["onEnter", "onRun", "onHealthCheck", "onExit"]);
}

/// Template Schemas §9.5: `maxAttempts`, the field's name in
/// earlier drafts, was renamed `maxRestarts` and is an unknown property.
#[test]
fn max_attempts_is_an_unknown_property() {
    expect_job_err(
        &service_with_restart_policy("      maxAttempts: 1\n      completedTasks: KEEP\n"),
        SERVICE_EXTS,
        &[
            "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> restartPolicy \
           -> maxAttempts: unknown field `maxAttempts`, expected `maxRestarts` or \
           `completedTasks`",
        ],
    );
}

/// A Service's `description` is a `<Description>` (§7.2), checked as it is
/// decoded with the messages a Step's gets, in a Job Template and in an
/// Environment Template.
#[test]
fn service_description_is_checked_at_decode_as_a_step_description_is() {
    let service = |description: &str| {
        format!(
            "  - name: Cache\n    description: \"{description}\"\n    ports: [{{name: main}}]\n    \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let too_long = "d".repeat(2049);
    for (description, message) in [
        ("", "Description should have at least 1 character"),
        (too_long.as_str(), "Description exceeds 2048 characters"),
        ("a\\u0007b", "Description contains control characters"),
    ] {
        let job = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR]\n\
             name: T\nservices:\n{}steps:\n  - name: S\n    \
             script: {{actions: {{onRun: {{command: x}}}}}}\n",
            service(description)
        );
        let err = decode_job_template(yaml_val(&job), Some(SERVICE_EXTS), &CallerLimits::default())
            .expect_err("a bad description is refused")
            .to_string();
        assert_eq!(
            err,
            format!(
                "Validation error: 'jobtemplate-2023-09' failed checks: services[0] -> \
                 description: Validation error: {message}"
            )
        );
        let env = format!(
            "specificationVersion: environment-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR]\n\
             services:\n{}",
            service(description)
        );
        let err = decode_environment_template(
            yaml_val(&env),
            Some(SERVICE_EXTS),
            &CallerLimits::default(),
        )
        .expect_err("a bad description is refused")
        .to_string();
        assert_eq!(
            err,
            format!(
                "Validation error: 'environment-2023-09' failed checks: services[0] -> \
                 description: Validation error: {message}"
            )
        );
    }
}
