// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Integration tests for RFC 0014 `COLOCATED_SERVICE` (Template Schemas §9
//! item 11, §9.10): a Service's `placement`.
//!
//! 1. **Decode and gating**: `placement` decodes, case-sensitively, needs
//!    `COLOCATED_SERVICE`, which needs `SERVICE`.
//! 2. **§9.10 constraint 3**: a `WITH_CONSUMERS` Service fixes no port.
//! 3. **§9.10 constraint 1 at template validation**: an `ANY_HOST` Service
//!    that lists a `WITH_CONSUMERS` one, or whose Sessions are known to
//!    enter an Environment that lists one, in a Job Template and an
//!    Environment Template.
//! 4. **§9.10 constraints 1 and 2 at job creation**: an edge known only
//!    then (an `enableIf` on a Job Parameter), across documents (an
//!    attached client Environment, an `externalServices` binding), and
//!    the same through `check_environment_templates`.
//! 5. **§9.10's combined attribute check**: a Step's attribute
//!    requirements and those of each `WITH_CONSUMERS` Service whose scope
//!    includes it, at job creation; `check_environment_templates` leaves
//!    it to job creation.
//! 6. **`job::Service::placement`**: carried, serialized and hashed.
//!
//! Error assertions give the full error path and message, and the number
//! of errors.

use openjd_model::job::ServicePlacement;
use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    check_environment_templates, create_job, decode_environment_template, decode_job_template,
    AttachedEnvironmentTemplate, CallerLimits, JobParameterInputValues, ModelExtension,
    PathParameterOptions,
};

const EXTS: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "SERVICE",
    "COLOCATED_SERVICE",
    "ENV_DAEMON",
    "WRAP_ACTIONS",
];

/// The extensions a template of these tests lists.
const LISTS: &str = "[SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR]";

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn job_result(template: &str) -> Result<JobTemplate, String> {
    decode_job_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .map_err(|e| e.to_string())
}

fn env_result(template: &str) -> Result<EnvironmentTemplate, String> {
    decode_environment_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .map_err(|e| e.to_string())
}

/// `msg` has the header for exactly `expected.len()` errors of `model`
/// and each of `expected`.
fn assert_errors(msg: &str, model: &str, expected: &[&str]) {
    let n = expected.len();
    let header = format!(
        ": {n} validation error{} for {model}\n",
        if n == 1 { "" } else { "s" }
    );
    assert!(msg.contains(&header), "expected {header:?} in:\n{msg}");
    for line in expected {
        assert!(msg.contains(line), "missing {line:?} in:\n{msg}");
    }
}

fn expect_job_errors(template: &str, expected: &[&str]) {
    let msg = job_result(template).expect_err("expected validation errors");
    assert_errors(&msg, "JobTemplate", expected);
}

fn expect_env_errors(template: &str, expected: &[&str]) {
    let msg = env_result(template).expect_err("expected validation errors");
    assert_errors(&msg, "EnvironmentTemplate", expected);
}

fn expect_job_ok(template: &str) -> JobTemplate {
    job_result(template).unwrap_or_else(|e| panic!("expected a valid template:\n{e}"))
}

fn expect_env_ok(template: &str) -> EnvironmentTemplate {
    env_result(template).unwrap_or_else(|e| panic!("expected a valid template:\n{e}"))
}

/// A Service named `name` with `extra` lines (each indented as a Service
/// field) and one port, whose `onRun` reads its own port.
fn service(name: &str, extra: &str) -> String {
    let extra: String = extra.lines().map(|l| format!("  {l}\n")).collect();
    format!(
        "- name: {name}
{extra}  ports: [{{ name: main }}]
  script:
    actions:
      onRun: {{ command: serve, args: [\"{{{{ Service.{name}.main.port }}}}\"] }}
"
    )
}

/// A Step named `name` with `extra` lines, indented as a Step field.
fn step(name: &str, extra: &str) -> String {
    let extra: String = extra.lines().map(|l| format!("  {l}\n")).collect();
    format!(
        "- name: {name}
{extra}  script: {{ actions: {{ onRun: {{ command: run }} }} }}
"
    )
}

/// A Job Template listing `exts`, with `services`, `steps` and the raw
/// top-level `rest`.
fn job(exts: &str, services: &[String], steps: &[String], rest: &str) -> String {
    let services = if services.is_empty() {
        String::new()
    } else {
        format!("services:\n{}", services.concat())
    };
    format!(
        "specificationVersion: jobtemplate-2023-09
extensions: {exts}
name: J
{rest}{services}steps:
{}",
        steps.concat()
    )
}

/// Create the Job of `jt` with `attached`, each labeled `env<i>.yaml`,
/// and Job Parameter `params`.
fn create(
    jt: &JobTemplate,
    attached: &[EnvironmentTemplate],
    params: &[(&str, &str)],
) -> Result<openjd_model::job::Job, String> {
    let input: JobParameterInputValues = params
        .iter()
        .map(|(k, v)| (k.to_string(), openjd_expr::ExprValue::String(v.to_string())))
        .collect();
    let mut opts = PathParameterOptions::new("/templates", "/work");
    opts.path_format = openjd_expr::path_mapping::PathFormat::Posix;
    let labels: Vec<String> = (0..attached.len())
        .map(|i| format!("env{i}.yaml"))
        .collect();
    let attached: Vec<_> = attached
        .iter()
        .zip(&labels)
        .map(|(t, l)| AttachedEnvironmentTemplate::new(t).with_label(l))
        .collect();
    let values = openjd_model::preprocess_job_parameters(jt, &input, &attached, &opts)
        .unwrap_or_else(|e| panic!("preprocess_job_parameters failed:\n{e}"));
    create_job(jt, &attached, &values, &jt.default_validation_context()).map_err(|e| e.to_string())
}

/// `check_environment_templates` of `jt` with `attached`, labeled as in
/// [`create`].
fn check(jt: &JobTemplate, attached: &[EnvironmentTemplate]) -> Result<(), String> {
    let labels: Vec<String> = (0..attached.len())
        .map(|i| format!("env{i}.yaml"))
        .collect();
    let attached: Vec<_> = attached
        .iter()
        .zip(&labels)
        .map(|(t, l)| AttachedEnvironmentTemplate::new(t).with_label(l))
        .collect();
    check_environment_templates(jt, &attached, &jt.default_validation_context())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

const CONSTRAINT_1: &str = "the host the scheduler chooses for an ANY_HOST Service need run \
                            no instance of a WITH_CONSUMERS Service (Template Schemas §9.10 \
                            constraint 1).";

fn lists_message(from: &str, to: &str) -> String {
    format!(
        "{from}, whose placement is ANY_HOST, lists {to}, whose placement is WITH_CONSUMERS, \
         in its dependencies: {CONSTRAINT_1}"
    )
}

fn enters_message(from: &str, to: &str, env: &str) -> String {
    format!(
        "{from}, whose placement is ANY_HOST, depends on {to}, whose placement is \
         WITH_CONSUMERS, because its Sessions enter {env}, which lists it: {CONSTRAINT_1}"
    )
}

// ── 1. Decode and gating ────────────────────────────────────────────

#[test]
fn colocated_service_extension_name_round_trips() {
    assert_eq!(
        ModelExtension::ColocatedService.as_str(),
        "COLOCATED_SERVICE"
    );
    assert_eq!(
        "COLOCATED_SERVICE".parse::<ModelExtension>(),
        Ok(ModelExtension::ColocatedService)
    );
    assert!(ModelExtension::ALL.contains(&ModelExtension::ColocatedService));
}

#[test]
fn placement_decodes_with_any_host_the_default() {
    let jt = expect_job_ok(&job(
        LISTS,
        &[
            service("A", "placement: ANY_HOST"),
            service("W", "placement: WITH_CONSUMERS"),
            service("D", ""),
        ],
        &[step(
            "S",
            "dependencies: [{ service: A }, { service: W }, { service: D }]",
        )],
        "",
    ));
    let placements: Vec<_> = jt
        .services()
        .iter()
        .map(|s| (s.placement, s.placement()))
        .collect();
    assert_eq!(
        placements,
        [
            (Some(ServicePlacement::AnyHost), ServicePlacement::AnyHost),
            (
                Some(ServicePlacement::WithConsumers),
                ServicePlacement::WithConsumers
            ),
            (None, ServicePlacement::AnyHost),
        ]
    );
    assert_eq!(
        ServicePlacement::WithConsumers.to_string(),
        "WITH_CONSUMERS"
    );
    assert_eq!(ServicePlacement::AnyHost.as_str(), "ANY_HOST");
}

/// The values are case-sensitive, and an unknown one is a decode error
/// naming both values.
#[test]
fn an_unknown_placement_is_a_decode_error() {
    for value in ["with_consumers", "PER_SESSION", "AnyHost"] {
        let msg = job_result(&job(
            LISTS,
            &[service("W", &format!("placement: {value}"))],
            &[step("S", "dependencies: [{ service: W }]")],
            "",
        ))
        .expect_err("expected a decode error");
        assert!(
            msg.contains(&format!(
                "services[0] -> placement: unknown variant `{value}`, expected `ANY_HOST` or \
                 `WITH_CONSUMERS`"
            )),
            "{msg}"
        );
    }
}

/// Without COLOCATED_SERVICE, each written `placement` is the error,
/// whatever its value, in either kind of template.
#[test]
fn placement_requires_the_extension() {
    expect_job_errors(
        &job(
            "[SERVICE, ENV_PARAMS, EXPR]",
            &[
                service("A", "placement: ANY_HOST"),
                service("W", "placement: WITH_CONSUMERS"),
            ],
            &[step("S", "dependencies: [{ service: A }, { service: W }]")],
            "",
        ),
        &[
            "services[0] -> placement:\n\tplacement requires the COLOCATED_SERVICE extension.",
            "services[1] -> placement:\n\tplacement requires the COLOCATED_SERVICE extension.",
        ],
    );
    expect_env_errors(
        &format!(
            "specificationVersion: environment-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR]
services:
{}",
            service("W", "placement: WITH_CONSUMERS")
        ),
        &["services[0] -> placement:\n\tplacement requires the COLOCATED_SERVICE extension."],
    );
}

#[test]
fn colocated_service_requires_service() {
    let message = "extensions:\n\tCOLOCATED_SERVICE requires SERVICE, and so EXPR and ENV_PARAMS; \
                   SERVICE must also be listed in the template's `extensions` (Template Schemas \
                   §1.1 item 3, §9.10, RFC 0014).";
    expect_job_errors(
        &job(
            "[COLOCATED_SERVICE, ENV_PARAMS, EXPR]",
            &[],
            &[step("S", "")],
            "",
        ),
        &[message],
    );
    expect_env_errors(
        "specificationVersion: environment-2023-09
extensions: [COLOCATED_SERVICE, ENV_PARAMS, EXPR]
environment:
  name: E
  script: { actions: { onEnter: { command: e } } }
",
        &[message],
    );
    // SERVICE's own prerequisite is reported first, alone.
    expect_job_errors(
        &job("[SERVICE, COLOCATED_SERVICE]", &[], &[step("S", "")], ""),
        &["extensions:\n\tSERVICE requires EXPR and ENV_PARAMS"],
    );
}

/// Without the extension, a written WITH_CONSUMERS placement is only the
/// gating error: its `port` gets no constraint 3 error.
#[test]
fn without_the_extension_placement_is_the_only_error() {
    expect_job_errors(
        &job(
            "[SERVICE, ENV_PARAMS, EXPR]",
            &["- name: W
  placement: WITH_CONSUMERS
  ports: [{ name: main, port: 8080 }]
  script: { actions: { onRun: { command: serve } } }
"
            .to_string()],
            &[step("S", "dependencies: [{ service: W }]")],
            "",
        ),
        &["services[0] -> placement:\n\tplacement requires the COLOCATED_SERVICE extension."],
    );
}

// ── 2. §9.10 constraint 3 ───────────────────────────────────────────

#[test]
fn a_with_consumers_service_fixes_no_port() {
    let message = "a Service whose placement is WITH_CONSUMERS must not provide a port number, \
                   as a literal or a format string; the scheduler allocates every number of its \
                   host instances (Template Schemas §9.10 constraint 3).";
    let with_ports = |placement: &str| {
        format!(
            "- name: W
  placement: {placement}
  ports:
  - {{ name: a }}
  - {{ name: b, port: 8080 }}
  - {{ name: c, port: \"{{{{ Param.P }}}}\", protocol: UDP }}
  script:
    actions:
      onRun: {{ command: serve, args: [\"{{{{ Service.W.a.port }}}}\"] }}
"
        )
    };
    let rest = "parameterDefinitions: [{ name: P, type: INT, default: 9000 }]\n";
    expect_job_errors(
        &job(
            LISTS,
            &[with_ports("WITH_CONSUMERS")],
            &[step("S", "dependencies: [{ service: W }]")],
            rest,
        ),
        &[
            &format!("services[0] -> ports[1] -> port:\n\t{message}"),
            &format!("services[0] -> ports[2] -> port:\n\t{message}"),
        ],
    );
    expect_job_ok(&job(
        LISTS,
        &[with_ports("ANY_HOST")],
        &[step("S", "dependencies: [{ service: W }]")],
        rest,
    ));
}

/// On an oversized `ports` list, ten constraint 3 errors are reported and
/// the rest counted in one, after the list's own count error.
#[test]
fn constraint_3_errors_are_capped() {
    let ports: String = (0..12)
        .map(|i| format!("  - {{ name: p{i}, port: {} }}\n", 8000 + i))
        .collect();
    let template = job(
        LISTS,
        &[format!(
            "- name: W
  placement: WITH_CONSUMERS
  ports:
{ports}  script: {{ actions: {{ onRun: {{ command: serve }} }} }}
"
        )],
        &[step("S", "dependencies: [{ service: W }]")],
        "",
    );
    let mut expected: Vec<String> =
        vec!["services[0] -> ports:\n\tmust not contain more than 10 elements.".to_string()];
    expected.extend((0..10).map(|i| format!("services[0] -> ports[{i}] -> port:\n\ta Service")));
    expected
        .push("services[0] -> ports:\n\tand 2 more ports that provide a port number.".to_string());
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    expect_job_errors(&template, &expected);
    let msg = job_result(&template).unwrap_err();
    assert!(!msg.contains("ports[10] -> port"), "{msg}");
}

// ── 3. §9.10 constraint 1 at template validation ────────────────────

/// An ANY_HOST Service, by default or written, that lists a
/// WITH_CONSUMERS one is an error at the depending Service; a
/// WITH_CONSUMERS Service may list one of either placement.
#[test]
fn an_any_host_service_does_not_list_a_with_consumers_one() {
    expect_job_errors(
        &job(
            LISTS,
            &[
                service("Local", "placement: WITH_CONSUMERS"),
                service("Central", "dependencies: [{ service: Local }]"),
                service(
                    "Hub",
                    "placement: ANY_HOST\ndependencies: [{ service: Local }, { service: Central }]",
                ),
            ],
            &[step("S", "dependencies: [{ service: Hub }]")],
            "",
        ),
        &[
            &format!(
                "services[1]:\n\t{}",
                lists_message("Service Central", "Service Local")
            ),
            &format!(
                "services[2]:\n\t{}",
                lists_message("Service Hub", "Service Local")
            ),
        ],
    );
    expect_job_ok(&job(
        LISTS,
        &[
            service("Shared", "placement: ANY_HOST"),
            service("Other", "placement: WITH_CONSUMERS"),
            service(
                "Local",
                "placement: WITH_CONSUMERS\ndependencies: [{ service: Shared }, { service: Other }]",
            ),
        ],
        &[step("S", "dependencies: [{ service: Local }]")],
        "",
    ));
}

/// Entering a Job Environment that lists a WITH_CONSUMERS Service is a
/// dependency on it: by BY_DEFAULT activation, and by an `environment:`
/// entry that requests an ON_REQUEST one. A Session that declines it, or
/// whose entering is not known (an `enableIf` on a Job Parameter), is not
/// an error at template validation.
#[test]
fn an_any_host_service_does_not_enter_an_environment_listing_a_with_consumers_one() {
    let rest = "parameterDefinitions: [{ name: Enter, type: BOOL, default: false }]
jobEnvironments:
- name: Client
  dependencies: [{ service: Local }]
  script: { actions: { onEnter: { command: c } } }
- name: Asked
  activation: ON_REQUEST
  dependencies: [{ service: Local }]
  script: { actions: { onEnter: { command: c } } }
";
    let decline = "{ environment: Client, enableIf: false }";
    expect_job_errors(
        &job(
            LISTS,
            &[
                service(
                    "Local",
                    &format!("placement: WITH_CONSUMERS\ndependencies: [{decline}]"),
                ),
                service("ByDefault", ""),
                service(
                    "Requests",
                    &format!("dependencies: [{decline}, {{ environment: Asked }}]"),
                ),
                service("Declines", &format!("dependencies: [{decline}]")),
                service(
                    "Maybe",
                    "dependencies: [{ environment: Client, enableIf: Param.Enter }]",
                ),
            ],
            &[step("S", "dependencies: [{ service: ByDefault }, { service: Requests }, { service: Declines }, { service: Maybe }]")],
            rest,
        ),
        &[
            &format!(
                "services[1]:\n\t{}",
                enters_message(
                    "Service ByDefault",
                    "Service Local",
                    "Job Environment 'Client'"
                )
            ),
            &format!(
                "services[2]:\n\t{}",
                enters_message(
                    "Service Requests",
                    "Service Local",
                    "Job Environment 'Asked'"
                )
            ),
        ],
    );
}

/// In an Environment Template, the rule applies to its Services' own
/// entries and to its `environment` where a Service's Sessions are known
/// to enter it.
#[test]
fn an_environment_templates_any_host_service_does_not_depend_on_its_with_consumers_one() {
    let template = |central_deps: &str| {
        format!(
            "specificationVersion: environment-2023-09
extensions: {LISTS}
environment:
  name: Client
  dependencies: [{{ service: Local }}]
  script: {{ actions: {{ onEnter: {{ command: c }} }} }}
services:
{}{}",
            service(
                "Local",
                "placement: WITH_CONSUMERS\ndependencies: [{ environment: Client, enableIf: false }]"
            ),
            service("Central", central_deps),
        )
    };
    expect_env_errors(
        &template("dependencies: [{ service: Local }, { environment: Client, enableIf: false }]"),
        &[&format!(
            "services[1]:\n\t{}",
            lists_message("Service Central", "Service Local")
        )],
    );
    expect_env_errors(
        &template(""),
        &[&format!(
            "services[1]:\n\t{}",
            enters_message("Service Central", "Service Local", "Environment 'Client'")
        )],
    );
    expect_env_ok(&template(
        "dependencies: [{ environment: Client, enableIf: false }]",
    ));
}

// ── 4. §9.10 constraints 1 and 2 at job creation ────────────────────

/// An edge known only at job creation: an `enableIf` on a Job Parameter
/// decides whether the ANY_HOST Service's Sessions enter the Environment.
#[test]
fn an_edge_decided_at_job_creation_is_checked_then() {
    let jt = expect_job_ok(&job(
        LISTS,
        &[
            service(
                "Local",
                "placement: WITH_CONSUMERS\ndependencies: [{ environment: Client, enableIf: false }]",
            ),
            service(
                "Central",
                "dependencies: [{ environment: Client, enableIf: Param.Enter }]",
            ),
        ],
        &[step("S", "dependencies: [{ service: Central }]")],
        "parameterDefinitions: [{ name: Enter, type: BOOL, default: false }]
jobEnvironments:
- name: Client
  dependencies: [{ service: Local }]
  script: { actions: { onEnter: { command: c } } }
",
    ));
    let msg = create(&jt, &[], &[("Enter", "true")]).expect_err("expected a job creation error");
    assert_errors(
        &msg,
        "JobTemplate",
        &[&format!(
            "services[1]:\n\t{}",
            enters_message(
                "Service Central",
                "Service Local",
                "Job Environment 'Client'"
            )
        )],
    );
    let job = create(&jt, &[], &[("Enter", "false")]).unwrap();
    assert_eq!(
        job.services.as_ref().unwrap()[0].placement,
        ServicePlacement::WithConsumers
    );
    // Nothing is certain before the Job Parameter's value is known.
    check(&jt, &[]).unwrap();
}

/// The attached Environment Template's client Environment lists its
/// WITH_CONSUMERS Service; a Job Template Service that requests it, in a
/// document without COLOCATED_SERVICE, is ANY_HOST and is rejected, both
/// when the Job is created and by `check_environment_templates`.
#[test]
fn an_any_host_service_does_not_enter_an_attached_environment_listing_a_with_consumers_one() {
    let et = expect_env_ok(&format!(
        "specificationVersion: environment-2023-09
extensions: {LISTS}
environment:
  name: CacheClient
  activation: ON_REQUEST
  dependencies: [{{ service: NodeCache }}]
  script: {{ actions: {{ onEnter: {{ command: c }} }} }}
services:
{}",
        service("NodeCache", "placement: WITH_CONSUMERS")
    ));
    let jt = expect_job_ok(&job(
        "[SERVICE, ENV_PARAMS, EXPR]",
        &[service(
            "Central",
            "dependencies: [{ environment: CacheClient, required: false }]",
        )],
        &[step(
            "S",
            "dependencies: [{ service: Central }, { environment: CacheClient, required: false }]",
        )],
        "",
    ));
    let expected = format!(
        "JobTemplate -> services[0]:\n\t{}",
        enters_message(
            "Service Central",
            "Service NodeCache (env0.yaml)",
            "Job Environment 'CacheClient' (env0.yaml)"
        )
    );
    let msg = create(&jt, std::slice::from_ref(&et), &[]).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[&expected]);
    let msg = check(&jt, std::slice::from_ref(&et)).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[&expected]);
}

/// A Job Template Service that lists an `externalServices` requirement
/// bound to an attached WITH_CONSUMERS Service depends on it.
#[test]
fn an_any_host_service_does_not_list_a_required_with_consumers_service() {
    let et = expect_env_ok(&format!(
        "specificationVersion: environment-2023-09
extensions: {LISTS}
services:
{}",
        service("NodeCache", "placement: WITH_CONSUMERS")
    ));
    let jt = expect_job_ok(&job(
        "[SERVICE, ENV_PARAMS, EXPR]",
        &[service("Central", "dependencies: [{ service: NodeCache }]")],
        &[step(
            "S",
            "dependencies: [{ service: Central }, { service: NodeCache }]",
        )],
        "externalServices: [{ name: NodeCache, ports: [{ name: main }] }]\n",
    ));
    let expected = format!(
        "JobTemplate -> services[0]:\n\t{}",
        lists_message("Service Central", "Service NodeCache (env0.yaml)")
    );
    let msg = create(&jt, std::slice::from_ref(&et), &[]).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[&expected]);
    let msg = check(&jt, std::slice::from_ref(&et)).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[&expected]);
}

/// An attached ANY_HOST Service whose scope is empty is never started,
/// and is not checked through the Environments its Sessions would enter
/// (§9.10 constraint 2, §1.2.2): `Idle`, of the second attachment, enters
/// the first attachment's client Environment, which lists its
/// WITH_CONSUMERS Service, and nothing lists `Idle`. Neither job creation
/// nor `check_environment_templates` reports it; once a Step lists `Idle`,
/// both do.
#[test]
fn an_attached_service_with_an_empty_scope_is_not_checked() {
    let first = expect_env_ok(&format!(
        "specificationVersion: environment-2023-09
extensions: {LISTS}
environment:
  name: CacheClient
  activation: ON_REQUEST
  dependencies: [{{ service: NodeCache }}]
  script: {{ actions: {{ onEnter: {{ command: c }} }} }}
services:
{}",
        service("NodeCache", "placement: WITH_CONSUMERS")
    ));
    let second = expect_env_ok(&format!(
        "specificationVersion: environment-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR]
services:
{}",
        service(
            "Idle",
            "dependencies: [{ environment: CacheClient, required: false }]"
        )
    ));
    let attached = [first, second];
    let unused = expect_job_ok(&job("[ENV_PARAMS, EXPR]", &[], &[step("S", "")], ""));
    let created = create(&unused, &attached, &[]).unwrap();
    let services = created.services.unwrap();
    assert_eq!(services[1].name, "Idle");
    assert!(services[1].scope.step_names().is_some_and(|s| s.is_empty()));
    check(&unused, &attached).unwrap();

    let used = expect_job_ok(&job(
        "[SERVICE, ENV_PARAMS, EXPR]",
        &[],
        &[step("S", "dependencies: [{ service: Idle }]")],
        "externalServices: [{ name: Idle, ports: [{ name: main }] }]\n",
    ));
    let expected = format!(
        "env1.yaml -> services[0]:\n\t{}",
        enters_message(
            "Service Idle (env1.yaml)",
            "Service NodeCache (env0.yaml)",
            "Job Environment 'CacheClient' (env0.yaml)"
        )
    );
    let msg = create(&used, &attached, &[]).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[&expected]);
    let msg = check(&used, &attached).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[&expected]);
}

/// An attached WITH_CONSUMERS Service whose scope is empty has no Sessions
/// (§1.2.2): the Environments they would enter are not decided, so its
/// Sessions add no edge and no §4.6.3 wrapped-daemon check. `NodeCache`, of
/// the second attachment, requests that attachment's daemon Environment
/// `Dmn`, which the first attachment's BY_DEFAULT wrapper `W` would wrap
/// without the daemon hooks, and nothing lists `NodeCache`. Neither job
/// creation nor `check_environment_templates` reports anything; once a Step
/// lists `NodeCache`, both report its wrapped daemon. (An unused attached
/// ANY_HOST Service: `an_attached_service_with_an_empty_scope_is_not_checked`.)
#[test]
fn an_unused_attached_with_consumers_service_is_not_checked() {
    let wrapper = expect_env_ok(
        "specificationVersion: environment-2023-09
extensions: [SERVICE, ENV_PARAMS, EXPR, WRAP_ACTIONS]
environment:
  name: W
  script:
    actions:
      onWrapEnvEnter: { command: w }
      onWrapTaskRun: { command: w }
      onWrapEnvExit: { command: w }
      onWrapServiceEnter: { command: w }
      onWrapServiceRun: { command: w }
      onWrapServiceHealthCheck: { command: w }
      onWrapServiceExit: { command: w }
",
    );
    let cache = expect_env_ok(&format!(
        "specificationVersion: environment-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_DAEMON, ENV_PARAMS, EXPR]
environment:
  name: Dmn
  activation: ON_REQUEST
  healthCheck: {{ type: STDOUT }}
  script: {{ actions: {{ onDaemonRun: {{ command: d }} }} }}
services:
{}",
        service(
            "NodeCache",
            "placement: WITH_CONSUMERS\ndependencies: [{ environment: Dmn }]"
        )
    ));
    let attached = [wrapper, cache];
    let unused = expect_job_ok(&job("[ENV_PARAMS, EXPR]", &[], &[step("S", "")], ""));
    let created = create(&unused, &attached, &[]).unwrap();
    let services = created.services.unwrap();
    assert_eq!(services[0].name, "NodeCache");
    assert_eq!(services[0].placement, ServicePlacement::WithConsumers);
    assert!(services[0].scope.step_names().is_some_and(|s| s.is_empty()));
    check(&unused, &attached).unwrap();

    let used = expect_job_ok(&job(
        "[SERVICE, ENV_PARAMS, EXPR]",
        &[],
        &[step("S", "dependencies: [{ service: NodeCache }]")],
        "externalServices: [{ name: NodeCache, ports: [{ name: main }] }]\n",
    ));
    let expected = "env0.yaml -> environment -> script -> actions:\n\tthe Sessions of Service \
                    'NodeCache' (env1.yaml) enter wrapping Environment 'W', defined by env0.yaml, \
                    and then the Environment 'Dmn', defined by env1.yaml, which defines \
                    onDaemonRun, so the wrapper must define onWrapDaemonRun and \
                    onWrapDaemonHealthCheck; missing: onWrapDaemonRun, onWrapDaemonHealthCheck";
    let msg = create(&used, &attached, &[]).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[expected]);
    let msg = check(&used, &attached).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[expected]);
}

// ── 5. §9.10's combined attribute check ─────────────────────────────

const ATTRIBUTES_CITE: &str = "Template Schemas §9.10: the host instances of a WITH_CONSUMERS \
                               Service run on the hosts of the Steps in its scope, so their \
                               attribute requirements are checked together, as §3.3.3 combines \
                               one entity's.";

fn preemptible(values: &str) -> String {
    format!("hostRequirements: {{ attributes: [{{ name: attr.worker.preemptible, anyOf: {values} }}] }}")
}

/// A conflict between a Step's attribute requirements and those of a
/// WITH_CONSUMERS Service it lists rejects the Job, naming both; an
/// ANY_HOST Service's requirements are not combined, nor are amounts,
/// nor a Step outside the scope.
#[test]
fn a_steps_and_its_with_consumers_services_attributes_are_checked_together() {
    let jt = expect_job_ok(&job(
        LISTS,
        &[
            service(
                "Cache",
                &format!(
                    "placement: WITH_CONSUMERS\n{}",
                    "hostRequirements: { attributes: [{ name: attr.worker.preemptible, anyOf: [\"false\"] }], amounts: [{ name: amount.worker.gpu, max: 1 }] }"
                ),
            ),
            service("Far", &preemptible("[\"false\"]")),
        ],
        &[
            step(
                "Use",
                &format!(
                    "dependencies: [{{ service: Cache }}, {{ service: Far }}]\n{}",
                    "hostRequirements: { attributes: [{ name: attr.worker.preemptible, anyOf: [\"true\"] }], amounts: [{ name: amount.worker.gpu, min: 4 }] }"
                ),
            ),
            step("Other", &preemptible("[\"true\"]")),
        ],
        "",
    ));
    let msg = create(&jt, &[], &[]).expect_err("expected a job creation error");
    assert_errors(
        &msg,
        "JobTemplate",
        &[&format!(
            "steps[0]:\n\tStep 'Use': no host can satisfy the combined host requirements for \
             attribute 'attr.worker.preemptible', of which a host has at most one value: the \
             anyOf and allOf values of Step 'Use' and Service 'Cache' have no value in common. \
             {ATTRIBUTES_CITE}"
        )],
    );
    // check_environment_templates leaves the check to job creation.
    check(&jt, &[]).unwrap();
}

/// A Step in the scope through a Job Environment that lists the Service,
/// whose own requirements combine with the Environment's; two
/// WITH_CONSUMERS Services that conflict only with each other; and a
/// multi-valued attribute, which never conflicts.
#[test]
fn the_check_uses_the_combined_requirements_and_the_scope_over_the_job() {
    let jt = expect_job_ok(&job(
        LISTS,
        &[
            service(
                "A",
                &format!(
                    "placement: WITH_CONSUMERS\ndependencies: [{{ environment: Client, enableIf: false }}]\n{}",
                    "hostRequirements: { attributes: [{ name: attr.worker.os.family, anyOf: [linux] }, { name: attr.custom, anyOf: [xx] }] }"
                ),
            ),
            service(
                "B",
                &format!(
                    "placement: WITH_CONSUMERS\ndependencies: [{{ environment: Client, enableIf: false }}]\n{}",
                    "hostRequirements: { attributes: [{ name: attr.worker.os.family, anyOf: [windows] }, { name: attr.custom, anyOf: [yy] }] }"
                ),
            ),
        ],
        &[step("S", "")],
        "jobEnvironments:
- name: Client
  dependencies: [{ service: A }, { service: B }]
  hostRequirements: { attributes: [{ name: attr.worker.os.family, anyOf: [linux, windows] }] }
  script: { actions: { onEnter: { command: c } } }
",
    ));
    let msg = create(&jt, &[], &[]).expect_err("expected a job creation error");
    assert_errors(
        &msg,
        "JobTemplate",
        &[&format!(
            "steps[0]:\n\tStep 'S': no host can satisfy the combined host requirements for \
             attribute 'attr.worker.os.family', of which a host has exactly one value: the anyOf \
             and allOf values of Step 'S', Service 'A', Service 'B' have no value in common. \
             {ATTRIBUTES_CITE}"
        )],
    );
}

/// A WITH_CONSUMERS Service that an attached Environment Template
/// supplies, and whose client Environment a Step requests, conflicts
/// with that Step at job creation; `check_environment_templates` leaves
/// the check to job creation and passes.
#[test]
fn an_attached_with_consumers_services_attributes_are_checked_with_its_steps() {
    let et = expect_env_ok(&format!(
        "specificationVersion: environment-2023-09
extensions: {LISTS}
environment:
  name: CacheClient
  activation: ON_REQUEST
  dependencies: [{{ service: NodeCache }}]
  script: {{ actions: {{ onEnter: {{ command: c }} }} }}
services:
{}",
        service(
            "NodeCache",
            &format!("placement: WITH_CONSUMERS\n{}", preemptible("[\"false\"]"))
        )
    ));
    let jt = expect_job_ok(&job(
        "[ENV_PARAMS, EXPR]",
        &[],
        &[step(
            "Use",
            &format!(
                "dependencies: [{{ environment: CacheClient }}]\n{}",
                preemptible("[\"true\"]")
            ),
        )],
        "",
    ));
    let expected = format!(
        "JobTemplate -> steps[0]:\n\tStep 'Use': no host can satisfy the combined host \
         requirements for attribute 'attr.worker.preemptible', of which a host has at most one \
         value: the anyOf and allOf values of Step 'Use' and Service 'NodeCache' (env0.yaml) \
         have no value in common. {ATTRIBUTES_CITE}"
    );
    let msg = create(&jt, std::slice::from_ref(&et), &[]).expect_err("expected an error");
    assert_errors(&msg, "Submission", &[&expected]);
    check(&jt, std::slice::from_ref(&et)).unwrap();
}

/// A Step is in a Service's scope only by listing it, entering an
/// Environment that lists it, or through other Services (§9.1): not by
/// depending on a Step that lists it, nor through a Service that depends
/// on a Step. Job creation does not combine such a Step with the
/// Service, and `check_environment_templates`, which leaves the
/// attribute check to job creation, passes.
#[test]
fn a_step_is_not_in_the_scope_of_the_services_of_a_step_it_depends_on() {
    let jt = expect_job_ok(&job(
        LISTS,
        &[
            service(
                "Cache",
                &format!("placement: WITH_CONSUMERS\n{}", preemptible("[\"false\"]")),
            ),
            service("Far", "dependencies: [{ dependsOn: Other }]"),
        ],
        &[
            step("Other", "dependencies: [{ service: Cache }]"),
            step(
                "Use",
                &format!(
                    "dependencies: [{{ dependsOn: Other }}, {{ service: Far }}]\n{}",
                    preemptible("[\"true\"]")
                ),
            ),
        ],
        "",
    ));
    let job = create(&jt, &[], &[]).unwrap();
    let cache = &job.services.as_ref().unwrap()[0];
    assert_eq!(
        cache
            .scope
            .step_names()
            .map(|s| s.iter().cloned().collect::<Vec<_>>()),
        Some(vec!["Other".to_string()])
    );
    let et = expect_env_ok(
        "specificationVersion: environment-2023-09
environment:
  name: E
  script: { actions: { onEnter: { command: e } } }
",
    );
    check(&jt, std::slice::from_ref(&et)).unwrap();
}

/// Job creation combines a Step with each WITH_CONSUMERS Service in its
/// scope by each rule of §9.1: a Step that lists the Service (rule 1), one
/// that lists a Service that lists it or enters an Environment that lists
/// it (rule 2), with the intermediate Service first in the Job's order, and
/// one that enters a Job Environment that lists it (rule 3).
/// `check_environment_templates` leaves the check to job creation, and
/// passes each.
#[test]
fn job_creation_checks_the_attributes_of_each_scope_rule() {
    let rest = "jobEnvironments:
- name: Client
  activation: ON_REQUEST
  dependencies: [{ service: W }]
  script: { actions: { onEnter: { command: c } } }
";
    let shapes: [(&str, &[String], String); 4] = [
        ("rule 1", &[], "dependencies: [{ service: W }]".to_string()),
        (
            "rule 2, listing",
            &[service(
                "Mid",
                "placement: WITH_CONSUMERS\ndependencies: [{ service: W }]",
            )],
            "dependencies: [{ service: Mid }]".to_string(),
        ),
        (
            "rule 2, entering",
            &[service(
                "Mid",
                "placement: WITH_CONSUMERS\ndependencies: [{ environment: Client }]",
            )],
            "dependencies: [{ service: Mid }]".to_string(),
        ),
        (
            "rule 3",
            &[],
            "dependencies: [{ environment: Client }]".to_string(),
        ),
    ];
    let et = expect_env_ok(
        "specificationVersion: environment-2023-09
environment:
  name: E
  script: { actions: { onEnter: { command: e } } }
",
    );
    for (rule, before, entry) in shapes {
        let mut services: Vec<String> = before.to_vec();
        services.push(service(
            "W",
            &format!(
                "placement: WITH_CONSUMERS\ndependencies: [{{ environment: Client, enableIf: false }}]\n{}",
                preemptible("[\"false\"]")
            ),
        ));
        let jt = expect_job_ok(&job(
            LISTS,
            &services,
            &[step(
                "S",
                &format!("{entry}\n{}", preemptible("[\"true\"]")),
            )],
            rest,
        ));
        let created = create(&jt, std::slice::from_ref(&et), &[]).expect_err(rule);
        check(&jt, std::slice::from_ref(&et)).unwrap_or_else(|e| panic!("{rule}: {e}"));
        assert!(
            created.contains(
                "Step 'S': no host can satisfy the combined host requirements for attribute \
                 'attr.worker.preemptible'"
            ) && created.contains("Service 'W'"),
            "{rule}: {created}"
        );
    }
}

/// After ten errors for one ANY_HOST Service, its other dependencies on
/// WITH_CONSUMERS Services are counted in one: the Job Template's
/// Service `Central` enters the BY_DEFAULT Environment of two attached
/// templates, each listing its six WITH_CONSUMERS Services.
#[test]
fn constraint_1_errors_are_capped_per_service() {
    // `b` WITH_CONSUMERS Services in the second template: 6 + b in all.
    let attached = |name: &str, n: usize| {
        let services: String = (0..n)
            .map(|i| {
                service(
                    &format!("{name}{i}"),
                    &format!(
                        "placement: WITH_CONSUMERS\ndependencies: [{{ environment: {name}Client, enableIf: false }}]"
                    ),
                )
            })
            .collect();
        let deps: Vec<String> = (0..n)
            .map(|i| format!("{{ service: {name}{i} }}"))
            .collect();
        expect_env_ok(&format!(
            "specificationVersion: environment-2023-09
extensions: {LISTS}
environment:
  name: {name}Client
  activation: BY_DEFAULT
  dependencies: [{}]
  script: {{ actions: {{ onEnter: {{ command: c }} }} }}
services:
{services}",
            deps.join(", ")
        ))
    };
    let jt = expect_job_ok(&job(
        "[SERVICE, ENV_PARAMS, EXPR]",
        &[service("Central", "")],
        &[step("S", "dependencies: [{ service: Central }]")],
        "",
    ));
    // Exactly the cap (10), one past it (11) and two past it (12).
    for (b, count) in [
        (4, None),
        (5, Some("1 more Service whose")),
        (6, Some("2 more Services whose")),
    ] {
        let attached = [attached("A", 6), attached("B", b)];
        let msg = create(&jt, &attached, &[]).expect_err("expected errors");
        let mut expected: Vec<String> =
            (0..6)
                .map(|i| format!("Service A{i} (env0.yaml), whose placement is WITH_CONSUMERS"))
                .chain((0..4).map(|i| {
                    format!("Service B{i} (env1.yaml), whose placement is WITH_CONSUMERS")
                }))
                .collect();
        if let Some(count) = count {
            expected.push(format!(
                "JobTemplate -> services[0]:\n\tService Central, whose placement is ANY_HOST, \
                 depends on {count} placement is WITH_CONSUMERS (Template Schemas §9.10 \
                 constraint 1)."
            ));
        }
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert_errors(&msg, "Submission", &expected);
        assert!(!msg.contains("Service B4 (env1.yaml), whose"), "{msg}");
        assert_eq!(msg.contains(" more Service"), count.is_some(), "{msg}");
        let checked = check(&jt, &attached).expect_err("expected errors");
        assert_eq!(checked, msg);
    }
}

/// A constraint 1 message names each Service, and the Environment an edge
/// enters, as pass 12's SERVICE messages name a Service: a name over 64
/// characters is cut to 64 and `...`, with an attached one's document after
/// it, in the per-dependency message and in the count, at template validation, at job creation and in
/// `check_environment_templates`. The output then stays bounded by the
/// number of dependencies, whatever the names' length. Names of 67 and
/// 100 characters are valid with `FEATURE_BUNDLE_1`.
#[test]
fn constraint_1_messages_shorten_each_service_name() {
    let exts: Vec<&str> = EXTS.iter().copied().chain(["FEATURE_BUNDLE_1"]).collect();
    let decode_job = |t: &str| {
        decode_job_template(yaml_val(t), Some(&exts), &CallerLimits::default())
            .map_err(|e| e.to_string())
    };
    let shown = |c: char| format!("{c}{}...", "x".repeat(63));
    // `B` is 67 characters, so its shortened form has as many bytes as it.
    let (a, b) = (
        format!("A{}", "x".repeat(99)),
        format!("B{}", "x".repeat(66)),
    );
    let lists = "[SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]";

    // Template validation, an edge the Job Template lists.
    let t = job(
        lists,
        &[
            service(&a, &format!("dependencies: [{{ service: {b} }}]")),
            service(&b, "placement: WITH_CONSUMERS"),
        ],
        &[step("S", &format!("dependencies: [{{ service: {a} }}]"))],
        "",
    );
    let msg = decode_job(&t).expect_err("expected a constraint 1 error");
    assert_errors(
        &msg,
        "JobTemplate",
        &[&format!(
            "services[0]:\n\t{}",
            lists_message(
                &format!("Service {}", shown('A')),
                &format!("Service {}", shown('B'))
            )
        )],
    );
    assert!(!msg.contains(&a) && !msg.contains(&b), "{msg}");

    // An Environment's name is shortened as well, since the message is
    // repeated for each dependency that enters it: a Job Environment at
    // template validation and job creation, and an Environment Template's
    // own Environment. `E` is 67 characters, `F` 100.
    let (e, f) = (
        format!("E{}", "x".repeat(66)),
        format!("F{}", "x".repeat(99)),
    );
    let enters_env = |env: &str| {
        job(
            lists,
            &[
                service("A", ""),
                service(
                    "L",
                    &format!(
                        "placement: WITH_CONSUMERS\ndependencies: [{{ environment: {env}, enableIf: false }}]"
                    ),
                ),
            ],
            &[step("S", "dependencies: [{ service: A }]")],
            &format!(
                "jobEnvironments:\n- name: {env}\n  activation: BY_DEFAULT\n  dependencies: [{{ service: L }}]\n  \
                 script: {{ actions: {{ onEnter: {{ command: c }} }} }}\n"
            ),
        )
    };
    let msg = decode_job(&enters_env(&e)).expect_err("expected a constraint 1 error");
    assert_errors(
        &msg,
        "JobTemplate",
        &[&format!(
            "services[0]:\n\t{}",
            enters_message(
                "Service A",
                "Service L",
                &format!("Job Environment '{}'", shown('E'))
            )
        )],
    );
    assert!(!msg.contains(&e), "{msg}");
    let mut jt = decode_job(&enters_env(&f).replace("  placement: WITH_CONSUMERS\n", "")).unwrap();
    jt.services.as_mut().unwrap()[1].placement = Some(ServicePlacement::WithConsumers);
    let msg = create(&jt, &[], &[]).expect_err("expected a constraint 1 error");
    assert!(
        msg.contains(&enters_message(
            "Service A",
            "Service L",
            &format!("Job Environment '{}'", shown('F'))
        )),
        "{msg}"
    );
    assert!(!msg.contains(&f), "{msg}");
    assert_eq!(check(&jt, &[]).expect_err("expected errors"), msg);
    let msg = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09
extensions: {lists}
environment:
  name: {f}
  activation: BY_DEFAULT
  dependencies: [{{ service: W }}]
  script: {{ actions: {{ onEnter: {{ command: c }} }} }}
services:
{}{}",
        service("A", ""),
        service(
            "W",
            &format!("placement: WITH_CONSUMERS\ndependencies: [{{ environment: {f}, enableIf: false }}]")
        )
        )),
        Some(&exts),
        &CallerLimits::default(),
    )
    .map(|_| ())
    .expect_err("expected a constraint 1 error")
    .to_string();
    assert!(
        msg.contains(&enters_message(
            "Service A",
            "Service W",
            &format!("Environment '{}'", shown('F'))
        )),
        "{msg}"
    );
    assert!(!msg.contains(&f), "{msg}");

    // Job creation and the check: an ANY_HOST Service whose Sessions enter
    // two attached Environments that list 6 and 5 WITH_CONSUMERS Services,
    // the first with a long name: ten messages, then the count, each
    // naming the depending Service shortened.
    let jt = decode_job(&job(
        "[SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]",
        &[service(&a, "")],
        &[step("S", &format!("dependencies: [{{ service: {a} }}]"))],
        "",
    ))
    .unwrap();
    let attachment = |env: &str, names: &[String]| {
        let services: String = names
            .iter()
            .map(|n| {
                service(
                    n,
                    &format!(
                        "placement: WITH_CONSUMERS\ndependencies: [{{ environment: {env}, enableIf: false }}]"
                    ),
                )
            })
            .collect();
        let deps: Vec<String> = names
            .iter()
            .map(|n| format!("{{ service: {n} }}"))
            .collect();
        decode_environment_template(
            yaml_val(&format!(
                "specificationVersion: environment-2023-09
extensions: [SERVICE, COLOCATED_SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]
environment:
  name: {env}
  activation: BY_DEFAULT
  dependencies: [{}]
  script: {{ actions: {{ onEnter: {{ command: c }} }} }}
services:
{services}",
                deps.join(", ")
            )),
            Some(&exts),
            &CallerLimits::default(),
        )
        .unwrap()
    };
    let first: Vec<String> = std::iter::once(b.clone())
        .chain((1..6).map(|i| format!("W{i}")))
        .collect();
    let second: Vec<String> = (6..11).map(|i| format!("W{i}")).collect();
    let attached = [attachment("C0", &first), attachment("C1", &second)];
    let msg = create(&jt, &attached, &[]).expect_err("expected constraint 1 errors");
    let from = format!("Service {}", shown('A'));
    let mut expected = vec![enters_message(
        &from,
        &format!("Service {} (env0.yaml)", shown('B')),
        "Job Environment 'C0' (env0.yaml)",
    )];
    expected.extend((1..6).map(|i| {
        enters_message(
            &from,
            &format!("Service W{i} (env0.yaml)"),
            "Job Environment 'C0' (env0.yaml)",
        )
    }));
    expected.extend((6..10).map(|i| {
        enters_message(
            &from,
            &format!("Service W{i} (env1.yaml)"),
            "Job Environment 'C1' (env1.yaml)",
        )
    }));
    expected.push(format!(
        "JobTemplate -> services[0]:\n\t{from}, whose placement is ANY_HOST, depends on 1 more \
         Service whose placement is WITH_CONSUMERS (Template Schemas §9.10 constraint 1)."
    ));
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_errors(&msg, "Submission", &expected);
    assert!(!msg.contains(&a) && !msg.contains(&b), "{msg}");
    assert_eq!(check(&jt, &attached).expect_err("expected errors"), msg);

    // An attached Environment's long name is shortened and keeps its
    // document after it.
    let g = format!("G{}", "x".repeat(99));
    let attached = [attachment(&g, &["W1".to_string()])];
    let msg = create(&jt, &attached, &[]).expect_err("expected a constraint 1 error");
    assert_errors(
        &msg,
        "Submission",
        &[enters_message(
            &from,
            "Service W1 (env0.yaml)",
            &format!("Job Environment '{}' (env0.yaml)", shown('G')),
        )
        .as_str()],
    );
    assert!(!msg.contains(&g), "{msg}");
    assert_eq!(check(&jt, &attached).expect_err("expected errors"), msg);

    // A cycle message keeps the whole Environment name: it is reported
    // once, and names the Environment the cycle goes through.
    let msg = decode_job(&job(
        lists,
        &[service("L", "dependencies: [{ dependsOn: A }]")],
        &[step("A", &format!("dependencies: [{{ environment: {f} }}]"))],
        &format!(
            "jobEnvironments:\n- name: {f}\n  activation: ON_REQUEST\n  dependencies: [{{ service: L }}]\n  \
             script: {{ actions: {{ onEnter: {{ command: c }} }} }}\n"
        ),
    ))
    .expect_err("expected a cycle");
    assert!(
        msg.contains(&format!(
            "the Sessions of Step A enter Job Environment '{f}', which lists"
        )),
        "{msg}"
    );
}

// ── 6. job::Service::placement ──────────────────────────────────────

/// The placement reaches the Job; the default is omitted from JSON and
/// read back when absent, and the placement is part of equality and hash.
#[test]
fn the_placement_reaches_the_job() {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    let jt = expect_job_ok(&job(
        LISTS,
        &[
            service("W", "placement: WITH_CONSUMERS"),
            service("A", "placement: ANY_HOST"),
        ],
        &[step("S", "dependencies: [{ service: W }, { service: A }]")],
        "",
    ));
    let job = create(&jt, &[], &[]).unwrap();
    let services = job.services.as_ref().unwrap();
    assert_eq!(services[0].placement, ServicePlacement::WithConsumers);
    assert_eq!(services[1].placement, ServicePlacement::AnyHost);
    let json = serde_json::to_value(&services[..]).unwrap();
    assert_eq!(json[0]["placement"], "WITH_CONSUMERS");
    assert!(json[1].get("placement").is_none(), "{json}");
    let back: Vec<openjd_model::job::Service> = serde_json::from_value(json).unwrap();
    assert_eq!(back, *services);
    let mut changed = services[0].clone();
    changed.placement = ServicePlacement::AnyHost;
    assert_ne!(changed, services[0]);
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    assert_ne!(hasher.hash_one(&changed), hasher.hash_one(&services[0]));
}
