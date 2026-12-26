// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! RFC 0009: a `SERVICE` message of template validation or job creation
//! echoes a Service's, a port's or a requirement's name shortened to 64
//! characters and `...`, never whole. A template being decoded, or one
//! edited after it was decoded, may give a name of any length, and with
//! `FEATURE_BUNDLE_1` a valid name may have 512 characters; a message can
//! be repeated once for each entry that reaches the name.

use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    check_environment_templates, create_job, decode_environment_template, decode_job_template,
    preprocess_job_parameters, AttachedEnvironmentTemplate, CallerLimits, JobParameterInputValues,
    PathParameterOptions,
};

const EXTS: &[&str] = &["EXPR", "ENV_PARAMS", "SERVICE", "FEATURE_BUNDLE_1"];

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

/// `name` as the messages echo it: its first 64 characters, then `...`.
fn short(name: &str) -> String {
    format!("{}...", &name[..64])
}

/// A valid name of 401 characters (`FEATURE_BUNDLE_1` allows 512).
fn long_name(first: char) -> String {
    format!("{first}{}", "x".repeat(400))
}

/// The errors of job creation for `jt` with `ets` attached, which
/// `check_environment_templates` must give too.
fn creation_err(jt: &JobTemplate, ets: &[EnvironmentTemplate]) -> String {
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets.iter().map(Into::into).collect();
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let values = preprocess_job_parameters(
        jt,
        &JobParameterInputValues::default(),
        &attached,
        &PathParameterOptions::new(dir, dir),
    )
    .unwrap();
    let created = create_job(jt, &attached, &values, &jt.default_validation_context())
        .map(|_| ())
        .expect_err("expected a job creation error")
        .to_string();
    let checked = check_environment_templates(jt, &attached, &jt.default_validation_context())
        .map(|_| ())
        .expect_err("expected a check error")
        .to_string();
    assert_eq!(checked, created);
    created
}

/// Template validation: a Service and its ports named with 200 characters
/// (too long without `FEATURE_BUNDLE_1`), the port repeated and the
/// Service unused.
#[test]
fn template_validation_shortens_an_invalid_name() {
    let l = "L".repeat(200);
    let err = decode_job_template(
        yaml_val(&format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, ENV_PARAMS, SERVICE]\n\
             name: J\nservices:\n- name: {l}\n  ports: [{{name: {l}}}, {{name: {l}}}]\n  \
             healthCheck: {{type: STDOUT}}\n  script: {{actions: {{onRun: {{command: run}}}}}}\n\
             steps:\n- name: A\n  script: {{actions: {{onRun: {{command: run}}}}}}\n"
        )),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    let s = short(&l);
    assert_eq!(
        err,
        format!(
            "Model validation error: 5 validation errors for JobTemplate\n\
             services[0] -> name:\n\texceeds 64 characters.\n\
             services[0] -> ports[0] -> name:\n\texceeds 64 characters.\n\
             services[0] -> ports[1]:\n\tduplicate port name '{s}'.\n\
             services[0] -> ports[1] -> name:\n\texceeds 64 characters.\n\
             services[0]:\n\tService '{s}' is unused: no Step, Service, or Job Environment \
             lists it."
        )
    );
}

/// The Job Template the other tests start from: an `ON_REQUEST` Job
/// Environment `E` with a parameter `P`, a Service named `l` that
/// requests it, and a requirement named `r`, both listed by Step `A`
/// (twice, when `twice`).
fn job_template(l: &str, r: &str, twice: bool, supplied: &str) -> String {
    let repeat = if twice {
        format!(", {{service: {l}}}")
    } else {
        String::new()
    };
    format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nname: J\n\
         jobEnvironments:\n- name: E\n  envParameterDefinitions: [{{name: P, type: INT}}]\n  \
         activation: ON_REQUEST\n  variables: {{V: v}}\n\
         services:\n- name: {l}\n  ports: [{{name: main}}]\n  \
         dependencies: [{{environment: E, parameters: {{{supplied}}}}}]\n  \
         healthCheck: {{type: STDOUT}}\n  script: {{actions: {{onRun: {{command: run}}}}}}\n\
         externalServices:\n- name: {r}\n  ports: [{{name: main}}]\n\
         steps:\n- name: A\n  dependencies: [{{service: {l}}}{repeat}, {{service: {r}}}]\n  \
         script: {{actions: {{onRun: {{command: run}}}}}}\n"
    )
}

/// Template validation: a valid 401-character Service name in a repeated
/// dependency and in the ENV_PARAMS messages of the Service's entry.
#[test]
fn template_validation_shortens_a_long_valid_name() {
    let (l, r) = (long_name('L'), long_name('R'));
    let err = decode_job_template(
        yaml_val(&job_template(&l, &r, true, "Nope: 1")),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    let s = short(&l);
    assert_eq!(
        err,
        format!(
            "Model validation error: 3 validation errors for JobTemplate\n\
             steps[0] -> dependencies[1]:\n\tduplicate dependency 'service: {s}'.\n\
             services[0] -> dependencies[0] -> parameters -> Nope:\n\tService '{s}' supplies \
             parameter 'Nope' to Environment 'E', which declares no such parameter. Declared: \
             P.\n\
             services[0]:\n\tService '{s}' does not supply required parameter 'P' of \
             Environment 'E'. In an 'environment:' dependency, a Service must supply every \
             parameter without a default of each Environment that applies to it (every \
             jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT \
             that the Service does not decline, and each one with activation ON_REQUEST that \
             the Service requests; Template Schemas §3.2 constraint 7, §9 item 4), whatever \
             that Environment's own enableIf is."
        )
    );
}

/// An Environment Template providing a Service named `r` with a port
/// `port`.
fn provider(r: &str, port: &str) -> EnvironmentTemplate {
    decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nservices:\n- name: {r}\n  \
             ports: [{{name: {port}}}]\n  healthCheck: {{type: STDOUT}}\n  \
             script: {{actions: {{onRun: {{command: run}}}}}}\n"
        )),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap()
}

/// Job creation: a requirement whose provider lacks its port, and, in a
/// template edited after decoding, a repeated Service, an undeclared
/// parameter and an invalid name, each with a long name.
#[test]
fn job_creation_shortens_long_names() {
    let (l, r) = (long_name('L'), long_name('R'));
    let decoded = decode_job_template(
        yaml_val(&job_template(&l, &r, false, "P: 1")),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap();
    let (sl, sr) = (short(&l), short(&r));
    assert_eq!(
        creation_err(&decoded, &[provider(&r, "aux")]),
        format!(
            "Model validation error: 1 validation error for Submission\n\
             JobTemplate -> externalServices[0]:\n\trequired Service '{sr}' is provided by \
             EnvironmentTemplate[0], which is missing port 'main'; its ports: aux (Template \
             Schemas §1.2.2 item 2)."
        )
    );

    let mut jt = decoded.clone();
    let services = jt.services.as_mut().unwrap();
    let repeat = services[0].clone();
    services.push(repeat);
    let entry = &mut services[0].dependencies.as_mut().unwrap()[0];
    let params = &mut entry.parameters.as_mut().unwrap().0;
    let value = params["P"].clone();
    params.insert("Nope".to_string(), value);
    assert_eq!(
        creation_err(&jt, &[provider(&r, "main")]),
        format!(
            "Model validation error: 2 validation errors for Submission\n\
             JobTemplate -> services[1]:\n\tduplicate service name: '{sl}'\n\
             JobTemplate -> services[0] -> dependencies[0] -> parameters -> Nope:\n\tService \
             '{sl}' supplies parameter 'Nope' to Environment 'E', which declares no such \
             parameter. Declared: P."
        )
    );

    let mut jt = decoded;
    let bad = format!("1{}", "y".repeat(1000));
    jt.services.as_mut().unwrap()[0].ports[0].name = bad.clone();
    assert_eq!(
        creation_err(&jt, &[provider(&r, "main")]),
        format!(
            "Model validation error: 2 validation errors for Submission\n\
             JobTemplate -> services[0] -> ports[0] -> name:\n\t'{}' is not a valid \
             identifier.\n\
             JobTemplate -> services[0] -> ports[0] -> name:\n\texceeds 512 characters.",
            short(&bad)
        )
    );
}
