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
    let created = created_err(jt, ets);
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets.iter().map(Into::into).collect();
    let checked = check_environment_templates(jt, &attached, &jt.default_validation_context())
        .map(|_| ())
        .expect_err("expected a check error")
        .to_string();
    assert_eq!(checked, created);
    created
}

/// The error of job creation for `jt` with `ets` attached.
fn created_err(jt: &JobTemplate, ets: &[EnvironmentTemplate]) -> String {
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
    create_job(jt, &attached, &values, &jt.default_validation_context())
        .map(|_| ())
        .expect_err("expected a job creation error")
        .to_string()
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

// ── One case per message ─────────────────────────────────────────────

/// `text` with every long name of [`long_name`] written `<X>` when whole
/// and `<X...>` when shortened, `X` its first character, so that an
/// expected message shows which form each echo takes.
fn tokens(text: &str) -> String {
    let mut out = text.to_string();
    for first in ['L', 'M', 'R'] {
        let name = long_name(first);
        out = out
            .replace(&short(&name), &format!("<{first}...>"))
            .replace(&name, &format!("<{first}>"));
    }
    out
}

/// Template validation of the Job Template `body` (after the header, with
/// `FEATURE_BUNDLE_1`), which must fail; its error with [`tokens`].
fn job_err(body: &str) -> String {
    let yaml = format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nname: J\n\
         parameterDefinitions: [{{name: B, type: STRING, default: 'no'}}]\n{body}"
    );
    tokens(
        &decode_job_template(yaml_val(&yaml), Some(EXTS), &CallerLimits::default())
            .expect_err("expected a validation error")
            .to_string(),
    )
}

/// Template validation of `body`, which must pass.
fn job_ok(body: &str) -> JobTemplate {
    let yaml = format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nname: J\n\
         parameterDefinitions: [{{name: B, type: STRING, default: 'no'}}]\n{body}"
    );
    decode_job_template(yaml_val(&yaml), Some(EXTS), &CallerLimits::default()).unwrap()
}

/// A Service `name` with the `extra` lines (each starting `  `).
fn svc(name: &str, extra: &str) -> String {
    format!(
        "- name: {name}\n  ports: [{{name: main}}]\n{extra}  healthCheck: {{type: STDOUT}}\n  \
         script: {{actions: {{onRun: {{command: run}}}}}}\n"
    )
}

/// Step `A` with the `extra` lines.
fn step_a(extra: &str) -> String {
    format!("steps:\n- name: A\n{extra}  script: {{actions: {{onRun: {{command: run}}}}}}\n")
}

#[test]
fn template_validation_messages_shorten_each_name() {
    let (l, m, r) = (long_name('L'), long_name('M'), long_name('R'));
    // An unknown Service, and a reference to one that is not listed.
    assert_eq!(
        job_err(&format!(
            "services:\n{}{}",
            svc(&l, ""),
            step_a(&format!(
                "  dependencies: [{{service: {m}}}]\n  \
                 let: [\"x = '{{{{ Service.{l}.main.port }}}}'\"]\n"
            ))
        )),
        "Model validation error: 2 validation errors for JobTemplate\n\
         steps[0] -> dependencies[0]:\n\tdependency 'service: <M...>' not found: no Service of \
         that name in services or externalServices.\n\
         services[0]:\n\tService '<L...>' is unused: no Step, Service, or Job Environment lists \
         it."
    );
    // A required Service listed only by an unused Service, a Service also
    // required, and a repeated requirement.
    assert_eq!(
        job_err(&format!(
            "services:\n{}{}externalServices:\n- name: {r}\n  ports: [{{name: main}}]\n\
             - name: {r}\n  ports: [{{name: main}}]\n- name: {m}\n  ports: [{{name: main}}]\n{}",
            svc(&l, &format!("  dependencies: [{{service: {r}}}]\n")),
            svc(&m, ""),
            step_a(&format!("  dependencies: [{{service: {m}}}]\n"))
        )),
        "Model validation error: 5 validation errors for JobTemplate\n\
         services[0]:\n\tService '<L...>' is unused: no Step, Service, or Job Environment lists \
         it.\n\
         externalServices[0]:\n\texternal Service '<R...>' is unused: no Step is in its scope \
         (Service '<L...>' lists it, but no Step is in <L...>'s scope either).\n\
         externalServices[1]:\n\texternal Service '<R...>' is unused: no Step is in its scope \
         (Service '<L...>' lists it, but no Step is in <L...>'s scope either).\n\
         externalServices[1]:\n\tduplicate service requirement name: '<R...>'\n\
         externalServices[2] -> name:\n\t'<M...>' is also declared in services; a Service is \
         either declared or required, not both."
    );
    // A Service listed only by a Job Environment no Step's Sessions enter
    // and by a Service that is unused for that reason.
    assert_eq!(
        job_err(&format!(
            "jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  \
             dependencies: [{{service: {l}}}]\n  variables: {{V: v}}\nservices:\n{}{}{}",
            svc(&l, ""),
            svc(&m, &format!("  dependencies: [{{service: {l}}}]\n")),
            step_a("")
        )),
        "Model validation error: 2 validation errors for JobTemplate\n\
         services[0]:\n\tService '<L...>' is unused: no Step is in its scope (Job Environment \
         'E' lists it, but no Step's Sessions enter it, and no Step is in the scope of Service \
         '<M...>').\n\
         services[1]:\n\tService '<M...>' is unused: no Step, Service, or Job Environment lists \
         it."
    );
    // A cycle between two Services.
    assert_eq!(
        job_err(&format!(
            "services:\n{}{}{}",
            svc(&l, &format!("  dependencies: [{{service: {m}}}]\n")),
            svc(&m, &format!("  dependencies: [{{service: {l}}}]\n")),
            step_a(&format!("  dependencies: [{{service: {l}}}]\n"))
        )),
        "Model validation error: 1 validation error for JobTemplate\n\
         JobTemplate: dependencies contain a cycle: Service <L...> -> Service <M...> -> Service \
         <L...>."
    );
    // A reference to a Service the Step does not list.
    assert_eq!(
        job_err(&format!(
            "services:\n{}steps:\n- name: A\n  dependencies: [{{service: {l}}}]\n  \
             script: {{actions: {{onRun: {{command: run}}}}}}\n\
             - name: B\n  script: {{actions: {{onRun: {{command: \
             \"{{{{ Service.{l}.main.port }}}}\"}}}}}}\n",
            svc(&l, "")
        )),
        // The expression and its caret line are the expression's own text.
        format!(
            "Model validation error: 1 validation error for JobTemplate\n\
             steps[1] -> script -> actions -> onRun -> command:\n\tFailed to parse \
             interpolation expression at [0, 425]. Step 'B' references Service.<L...>.main.port \
             but does not list service: <L...> in dependencies.\n  Service.<L>.main.port\n  \
             {}^~~~",
            "~".repeat(415)
        )
    );
}

/// An Environment Template with the `services` lines `services`.
fn env_with(services: &str) -> EnvironmentTemplate {
    decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nservices:\n{services}"
        )),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap()
}

/// The error of job creation, which `check_environment_templates` must
/// give too, with [`tokens`].
fn creation_tokens(jt: &JobTemplate, ets: &[EnvironmentTemplate]) -> String {
    tokens(&creation_err(jt, ets))
}

#[test]
fn requirement_matching_messages_shorten_each_name() {
    let (l, r) = (long_name('L'), long_name('R'));
    let jt = job_ok(&format!(
        "externalServices:\n- name: {r}\n  ports: [{{name: main, protocol: UDP}}]\n{}",
        step_a(&format!("  dependencies: [{{service: {r}}}]\n"))
    ));
    assert_eq!(
        creation_tokens(&jt, &[]),
        "Model validation error: 1 validation error for JobTemplate\n\
         externalServices[0]:\n\trequired Service '<R...>' is not provided: no Environment \
         Template is attached (Template Schemas §1.2.2 item 2)."
    );
    let provider = env_with(&svc(&r, ""));
    assert_eq!(
        creation_tokens(&jt, &[provider.clone(), provider.clone()]),
        "Model validation error: 1 validation error for Submission\n\
         JobTemplate -> externalServices[0]:\n\trequired Service '<R...>' is ambiguous: 2 \
         attached Environment Templates define a Service with that name (EnvironmentTemplate[0], \
         EnvironmentTemplate[1]); a requirement must match exactly one (Template Schemas §1.2.2 \
         item 2)."
    );
    assert_eq!(
        creation_tokens(&jt, &[provider]),
        "Model validation error: 1 validation error for Submission\n\
         JobTemplate -> externalServices[0]:\n\trequired Service '<R...>' is provided by \
         EnvironmentTemplate[0], whose port 'main' has protocol TCP but the requirement declares \
         UDP (Template Schemas §1.2.2 item 2)."
    );
    // A provider whose ports, long names, are listed capped; and one edited
    // to declare none.
    let ports: Vec<String> = (0..10).map(|i| format!("{{name: {l}{i}}}")).collect();
    let provider =
        env_with(&svc(&r, "").replace("[{name: main}]", &format!("[{}]", ports.join(", "))));
    // Seven shortened names fit the 512 bytes a name list takes.
    assert_eq!(
        creation_tokens(&jt, std::slice::from_ref(&provider)),
        format!(
            "Model validation error: 1 validation error for Submission\n\
             JobTemplate -> externalServices[0]:\n\trequired Service '<R...>' is provided by \
             EnvironmentTemplate[0], which is missing port 'main'; its ports: {}, and 3 more \
             (Template Schemas §1.2.2 item 2).",
            ["<L...>"; 7].join(", ")
        )
    );
    let mut empty = provider;
    empty.services.as_mut().unwrap()[0].ports.clear();
    assert_eq!(
        creation_tokens(&jt, &[empty]),
        "Model validation error: 1 validation error for Submission\n\
         JobTemplate -> externalServices[0]:\n\trequired Service '<R...>' is provided by \
         EnvironmentTemplate[0], which is missing port 'main'; it declares no ports (Template \
         Schemas §1.2.2 item 2)."
    );
}

#[test]
fn job_creation_labels_shorten_each_name() {
    let (l, r) = (long_name('L'), long_name('R'));
    // A Job Template Service's `hostRequirements` that fails to resolve,
    // and an attached one's.
    let hr = "  hostRequirements: {attributes: [{name: attr.custom, anyOf: \"{{ \
              [Job.Name][:len(Job.EnvNames) - 1] }}\"}]}\n";
    let jt = job_ok(&format!(
        "jobEnvironments:\n- name: E\n  variables: {{V: v}}\nservices:\n{}externalServices:\n\
         - name: {r}\n  ports: [{{name: main}}]\n{}",
        svc(&l, hr),
        step_a(&format!(
            "  dependencies: [{{service: {l}}}, {{service: {r}}}]\n"
        ))
    ));
    let message = |who: &str, path: &str| {
        format!(
            "Validation error: {path}services[0] -> hostRequirements -> attributes[0] -> anyOf: \
             attribute 'attr.custom' of Service '{who}' has no anyOf values after resolution. An \
             empty list is not allowed (Template Schemas §3.3.2); an expression that resolves to \
             null omits the field instead"
        )
    };
    assert_eq!(
        tokens(&created_err(&jt, &[env_with(&svc(&r, ""))])),
        message("<L...>", "")
    );
    let mut jt = jt;
    jt.services.as_mut().unwrap()[0].host_requirements = None;
    assert_eq!(
        tokens(&created_err(&jt, &[env_with(&svc(&r, hr))])),
        message("<R...>", "EnvironmentTemplate[0] -> ")
    );
    // A Service whose only listing Environment no Step's Sessions enter
    // once every `enableIf` is decided.
    let jt = job_ok(&format!(
        "jobEnvironments:\n- name: E\n  variables: {{V: v}}\n\
         - name: F\n  activation: ON_REQUEST\n  dependencies: [{{service: {r}}}]\n  \
         variables: {{V: v}}\nservices:\n{}{}{}",
        svc(&l, ""),
        svc(&r, ""),
        step_a(&format!(
            "  dependencies: [{{service: {l}}}, {{environment: F, enableIf: \"Param.B == \
             'yes'\"}}]\n"
        ))
    ));
    assert_eq!(
        tokens(&created_err(&jt, &[])),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[1]:\n\tService '<R...>' is unused: no Step is in its scope once every enableIf \
         and exclusiveGroup is decided (Template Schemas §9.1 rule 4)."
    );
}

/// A cycle's fields keep whole names, which a caller can look Services up
/// by; only its message shortens them.
#[test]
fn a_cycle_keeps_whole_names_in_its_fields() {
    let (l, m) = (long_name('L'), long_name('M'));
    let mut jt = job_ok(&format!(
        "services:\n{}{}{}",
        svc(&l, ""),
        svc(&m, &format!("  dependencies: [{{service: {l}}}]\n")),
        step_a(&format!("  dependencies: [{{service: {m}}}]\n"))
    ));
    // Edited after decoding: `L` lists `M` too.
    let mut dep = jt.services.as_ref().unwrap()[1]
        .dependencies
        .as_ref()
        .unwrap()[0]
        .clone();
    dep.service = Some(m.clone());
    jt.services.as_mut().unwrap()[0].dependencies = Some(vec![dep]);
    let cycle = openjd_model::template::compute_service_scopes(&jt).unwrap_err();
    assert_eq!(
        cycle.path,
        [
            format!("Service {m}"),
            format!("Service {l}"),
            format!("Service {m}")
        ]
    );
    assert_eq!(
        tokens(&cycle.to_string()),
        "dependencies contain a cycle: Service <M...> -> Service <L...> -> Service <M...>."
    );
}
