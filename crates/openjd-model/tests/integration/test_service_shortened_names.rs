// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! RFC 0009: a `SERVICE` message of template validation or job creation
//! echoes a Service's, a port's or a requirement's name shortened to 64
//! characters and `...`, never whole, and a Step's or an Environment's too
//! (`specs/model/validation.md` "Echoed names"), except in a
//! dependency-cycle message, whose graph labels carry whole names, and in
//! openjd-rs's own messages about a Step. A template being decoded, or one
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
    for first in ['L', 'M', 'N', 'P', 'R', 'S', 'V'] {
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

/// [`job_err`] without [`tokens`].
fn job_err_raw(body: &str) -> String {
    let yaml = format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nname: J\n\
         parameterDefinitions: [{{name: B, type: STRING, default: 'no'}}]\n{body}"
    );
    decode_job_template(yaml_val(&yaml), Some(EXTS), &CallerLimits::default())
        .expect_err("expected a validation error")
        .to_string()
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
         JobTemplate: dependencies contain a cycle: Service <L> -> Service <M> -> Service \
         <L>."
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

/// A cycle's fields are the labels its message shows, with each Service's
/// whole name.
#[test]
fn a_cycle_shows_whole_names_in_its_fields() {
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
        cycle.path.iter().map(|p| tokens(p)).collect::<Vec<_>>(),
        ["Service <M>", "Service <L>", "Service <M>"]
    );
    assert_eq!(
        tokens(&cycle.to_string()),
        "dependencies contain a cycle: Service <M> -> Service <L> -> Service <M>."
    );
}

/// Template validation with `WRAP_ACTIONS` too; the error with [`tokens`].
fn wrap_job_err(body: &str) -> String {
    let yaml = format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS, FEATURE_BUNDLE_1]\nname: J\n{body}"
    );
    tokens(
        &decode_job_template(
            yaml_val(&yaml),
            Some(&[
                "EXPR",
                "ENV_PARAMS",
                "SERVICE",
                "WRAP_ACTIONS",
                "FEATURE_BUNDLE_1",
            ]),
            &CallerLimits::default(),
        )
        .expect_err("expected a validation error")
        .to_string(),
    )
}

/// The cycle clauses, a reference's every part, and the WRAP_ACTIONS
/// messages that name a Service.
#[test]
fn cycle_reference_and_wrap_messages_shorten_each_name() {
    let (l, m) = (long_name('L'), long_name('M'));
    let (p, v) = (long_name('P'), long_name('V'));
    assert_eq!(
        job_err(&format!(
            "jobEnvironments:\n- name: E\n  dependencies: [{{service: {l}}}]\n  \
             variables: {{V: v}}\nservices:\n{}{}",
            svc(&l, ""),
            step_a(&format!("  dependencies: [{{service: {l}}}]\n"))
        )),
        "Model validation error: 1 validation error for JobTemplate\n\
         JobTemplate: dependencies contain a cycle: Service <L> -> Service <L> (the \
         Sessions of Service <L> enter Job Environment 'E', which lists Service '<L>', so \
         it would wait for itself to be READY. There is no exception for an Environment that \
         lists the Service: keep the Service's Sessions out of it: drop any 'environment:' \
         dependency of the Service that requests it, and decline a BY_DEFAULT one with a \
         disabled 'environment:' dependency of the Service, or make it ON_REQUEST and request it \
         only from the Steps that need it; Template Schemas §3.2 constraint 12)."
    );
    assert_eq!(
        job_err(&format!(
            "jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  \
             dependencies: [{{service: {l}}}]\n  variables: {{V: v}}\nservices:\n{}{}",
            svc(&l, "  dependencies: [{dependsOn: A}]\n"),
            step_a("  dependencies: [{environment: E}]\n")
        )),
        "Model validation error: 1 validation error for JobTemplate\n\
         JobTemplate: dependencies contain a cycle: Step A -> Service <L> -> Step A (the \
         Sessions of Step A enter Job Environment 'E', which lists Service '<L>', so Step A \
         depends on it; Template Schemas §3.2 constraint 12)."
    );
    assert_eq!(
        job_err(&format!(
            "services:\n{}{}- name: B\n  script: {{actions: {{onRun: {{command: \
             \"{{{{ Service.{l}.{p}.{v} }}}}\"}}}}}}\n",
            svc(&l, "").replace("[{name: main}]", &format!("[{{name: {p}}}]")),
            step_a(&format!("  dependencies: [{{service: {l}}}]\n"))
        )),
        // The expression and its caret line are the expression's own text.
        format!(
            "Model validation error: 1 validation error for JobTemplate\n\
             steps[1] -> script -> actions -> onRun -> command:\n\tFailed to parse \
             interpolation expression at [0, 1219]. Step 'B' references \
             Service.<L...>.<P...>.<V...> but does not list service: <L...> in dependencies.\n  \
             Service.<L>.<P>.<V>\n  {}^{}",
            "~".repeat(812),
            "~".repeat(400)
        )
    );
    let wrap = "  script: {actions: {onEnter: {command: c}, onWrapEnvEnter: {command: c}}}\n";
    assert_eq!(
        wrap_job_err(&format!(
            "jobEnvironments:\n- name: W\n{wrap}services:\n{}{}",
            svc(&l, ""),
            step_a(&format!("  dependencies: [{{service: {l}}}]\n"))
        )),
        "Model validation error: 2 validation errors for JobTemplate\n\
         jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Step 'A' enter this \
         wrapping environment, which therefore must define onWrapEnvEnter, onWrapTaskRun, and \
         onWrapEnvExit; missing: onWrapTaskRun, onWrapEnvExit (Template Schemas §4.3 \
         WRAP_ACTIONS constraint 6).\n\
         jobEnvironments[0] -> script -> actions:\n\tthe Sessions of Service '<L...>' enter \
         this wrapping environment, which therefore must define onWrapEnvEnter, onWrapEnvExit, \
         onWrapServiceEnter, onWrapServiceRun, onWrapServiceHealthCheck, and onWrapServiceExit; \
         missing: onWrapEnvExit, onWrapServiceEnter, onWrapServiceRun, \
         onWrapServiceHealthCheck, onWrapServiceExit (Template Schemas §4.3 WRAP_ACTIONS \
         constraint 6)."
    );
    let full = "  script: {actions: {onWrapEnvEnter: {command: c}, onWrapEnvExit: {command: c}, \
                onWrapTaskRun: {command: c}, onWrapServiceRun: {command: c}, \
                onWrapServiceHealthCheck: {command: c}, onWrapServiceEnter: {command: c}, \
                onWrapServiceExit: {command: c}}}\n";
    assert_eq!(
        wrap_job_err(&format!(
            "jobEnvironments:\n- name: W1\n  activation: ON_REQUEST\n{full}- name: W2\n  \
             activation: ON_REQUEST\n{full}services:\n{}{}{}",
            svc(
                &l,
                "  dependencies: [{environment: W1}, {environment: W2}]\n"
            ),
            svc(
                &m,
                "  dependencies: [{environment: W1}, {environment: W2}]\n"
            ),
            step_a(&format!(
                "  dependencies: [{{service: {l}}}, {{service: {m}}}]\n"
            ))
        )),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[0]:\n\tthe Sessions of Services '<L...>' and '<M...>' would enter 2 \
         Environments that define wrap hooks (onWrapEnvEnter, onWrapEnvExit, onWrapService*): \
         'W1', 'W2'. A Session may have at most one Environment defining wrap hooks (RFC 0008)."
    );
}

/// Requirement matching: a provider edited to 60 short port names lists
/// 50 and a count, and one whose repeated port name has protocol TCP first
/// is matched by its first, so only the repeat is reported.
#[test]
fn requirement_matching_lists_and_first_ports() {
    let r = long_name('R');
    let jt = job_ok(&format!(
        "externalServices:\n- name: {r}\n  ports: [{{name: main}}]\n{}",
        step_a(&format!("  dependencies: [{{service: {r}}}]\n"))
    ));
    let mut many = env_with(&svc(&r, ""));
    let port = many.services.as_ref().unwrap()[0].ports[0].clone();
    many.services.as_mut().unwrap()[0].ports = (0..60)
        .map(|i| {
            let mut p = port.clone();
            p.name = format!("p{i}");
            p
        })
        .collect();
    let listed: Vec<String> = (0..50).map(|i| format!("p{i}")).collect();
    assert_eq!(
        creation_tokens(&jt, &[many]),
        format!(
            "Model validation error: 1 validation error for Submission\n\
             JobTemplate -> externalServices[0]:\n\trequired Service '<R...>' is provided by \
             EnvironmentTemplate[0], which is missing port 'main'; its ports: {}, and 10 more \
             (Template Schemas §1.2.2 item 2).",
            listed.join(", ")
        )
    );
    let mut repeated = env_with(&svc(&r, ""));
    let ports = &mut repeated.services.as_mut().unwrap()[0].ports;
    let mut udp = ports[0].clone();
    udp.protocol = openjd_model::template::ServicePortProtocol::Udp;
    ports.push(udp);
    assert_eq!(
        creation_tokens(&jt, &[repeated]),
        "Model validation error: 1 validation error for Submission\n\
         EnvironmentTemplate[0] -> services[0] -> ports[1]:\n\tduplicate port name 'main'."
    );
}

/// The X -> X clause of a cycle whose `enableIf` only job creation and the
/// check know, with the Service's name shown as `who`.
fn self_cycle(who: &str) -> String {
    format!(
        "JobTemplate: dependencies contain a cycle: Service {who} -> Service {who} (the \
         Sessions of Service {who} enter Job Environment 'E', which lists Service '{who}', so \
         it would wait for itself to be READY. There is no exception for an Environment that \
         lists the Service: keep the Service's Sessions out of it: drop any 'environment:' \
         dependency of the Service that requests it, and decline a BY_DEFAULT one with a \
         disabled 'environment:' dependency of the Service, or make it ON_REQUEST and request it \
         only from the Steps that need it; Template Schemas §3.2 constraint 12)."
    )
}

/// A cycle found at job creation and by the check (through an `enableIf`
/// that reads `Job.EnvNames`, which template validation does not know), of
/// a Job Template's Service and of an attached one, and an Environment
/// Template's own cycle: each label shows the whole name, and the
/// Environment clause names the Service by its whole name, even one with a
/// space.
#[test]
fn cycle_labels_are_whole_at_every_graph() {
    let (l, r) = (long_name('L'), long_name('R'));
    let entry = "  dependencies: [{environment: E, enableIf: \"len(Job.EnvNames) > 0\"}]\n";
    let jt = job_ok(&format!(
        "jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  \
         dependencies: [{{service: {l}}}]\n  variables: {{V: v}}\nservices:\n{}{}",
        svc(&l, entry),
        step_a(&format!("  dependencies: [{{service: {l}}}]\n"))
    ));
    assert_eq!(
        tokens(&creation_err(&jt, &[])),
        format!(
            "Model validation error: 1 validation error for JobTemplate\n{}",
            self_cycle("<L>")
        )
    );
    let mut spaced = jt;
    let name = format!("a {l}");
    spaced.services.as_mut().unwrap()[0].name = name.clone();
    spaced.steps[0].dependencies.as_mut().unwrap()[0].service = Some(name.clone());
    spaced.job_environments.as_mut().unwrap()[0]
        .dependencies
        .as_mut()
        .unwrap()[0]
        .service = Some(name.clone());
    let shown = short(&name);
    assert_eq!(
        creation_err(&spaced, &[]),
        format!(
            "Model validation error: 2 validation errors for JobTemplate\n\
             services[0] -> name:\n\t'{shown}' is not a valid identifier.\n{}",
            self_cycle(&name)
        )
    );

    let required = job_ok(&format!(
        "externalServices:\n- name: {r}\n  ports: [{{name: main}}]\n{}",
        step_a(&format!("  dependencies: [{{service: {r}}}]\n"))
    ));
    let provider = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\n\
             environment: {{name: E, activation: ON_REQUEST, dependencies: [{{service: {r}}}], \
             variables: {{V: v}}}}\nservices:\n{}",
            svc(&r, entry)
        )),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap();
    let who = "<R> (EnvironmentTemplate[0])";
    assert_eq!(
        tokens(&creation_err(&required, &[provider])),
        format!(
            "Model validation error: 1 validation error for Submission\n\
             EnvironmentTemplate[0] -> services:\n\tdependencies contain a cycle: Service {who} \
             -> Service {who} (the Sessions of Service {who} enter Job Environment 'E' \
             (EnvironmentTemplate[0]), which lists Service '<R>', so it would wait for itself \
             to be READY. There is no exception for an Environment that lists the Service: keep \
             the Service's Sessions out of it: drop any 'environment:' dependency of the Service \
             that requests it, and decline a BY_DEFAULT one with a disabled 'environment:' \
             dependency of the Service, or make it ON_REQUEST and request it only from the Steps \
             that need it; Template Schemas §3.2 constraint 12)."
        )
    );

    let et = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nservices:\n{}{}",
            svc(&l, &format!("  dependencies: [{{service: {r}}}]\n")),
            svc(&r, &format!("  dependencies: [{{service: {l}}}]\n"))
        )),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        tokens(&et),
        "Model validation error: 1 validation error for EnvironmentTemplate\n\
         services:\n\tdependencies contain a cycle: Service <L> -> Service <R> -> Service \
         <L>."
    );
}

/// Requirement matching skips a repeated requirement, and a provider's
/// first Service of a name decides; repeats name their own requirement.
#[test]
fn requirement_repeats_and_first_providers() {
    let jt = job_ok(&format!(
        "externalServices:\n- name: R\n  ports: [{{name: main}}]\n- name: Q\n  \
         ports: [{{name: main}}]\n{}",
        step_a("  dependencies: [{service: R}, {service: Q}]\n")
    ));
    let mut repeated = jt.clone();
    let reqs = repeated.external_services.as_mut().unwrap();
    let r = reqs[0].clone();
    reqs.insert(1, r);
    // The repeat at [1] is not matched again (and, since matching fails,
    // not reported either: that failure is reported alone).
    assert_eq!(
        creation_err(&repeated, &[]),
        "Model validation error: 2 validation errors for JobTemplate\n\
         externalServices[0]:\n\trequired Service 'R' is not provided: no Environment Template \
         is attached (Template Schemas §1.2.2 item 2).\n\
         externalServices[2]:\n\trequired Service 'Q' is not provided: no Environment Template \
         is attached (Template Schemas §1.2.2 item 2)."
    );
    let mut four = jt.clone();
    let reqs = four.external_services.as_mut().unwrap();
    let (r, q) = (reqs[0].clone(), reqs[1].clone());
    reqs.extend([r, q]);
    let mut provider = env_with(&format!("{}{}", svc("R", ""), svc("Q", "")));
    assert_eq!(
        creation_err(&four, std::slice::from_ref(&provider)),
        "Model validation error: 2 validation errors for Submission\n\
         JobTemplate -> externalServices[2]:\n\tduplicate service requirement name: 'R'\n\
         JobTemplate -> externalServices[3]:\n\tduplicate service requirement name: 'Q'"
    );
    let services = provider.services.as_mut().unwrap();
    let mut other = services[0].clone();
    other.ports[0].name = "other".to_string();
    services.push(other);
    // The provider's first `R` has `main`; its repeat, without, does not
    // decide the match.
    assert_eq!(
        creation_err(&jt, &[provider]),
        "Model validation error: 1 validation error for Submission\n\
         EnvironmentTemplate[0] -> services[2]:\n\tduplicate service name: 'R'"
    );
}

/// Two Services whose names share their first 64 characters stay apart in
/// a cycle message: graph labels carry whole names.
#[test]
fn names_that_shorten_alike_get_different_labels() {
    let common = "p".repeat(70);
    let (front, back) = (format!("{common}_Front"), format!("{common}_Back"));
    assert_eq!(
        job_err_raw(&format!(
            "services:\n{}{}{}",
            svc(&front, &format!("  dependencies: [{{service: {back}}}]\n")),
            svc(&back, &format!("  dependencies: [{{service: {front}}}]\n")),
            step_a(&format!("  dependencies: [{{service: {front}}}]\n"))
        )),
        format!(
            "Model validation error: 1 validation error for JobTemplate\n\
             JobTemplate: dependencies contain a cycle: Service {front} -> Service {back} -> \
             Service {front}."
        )
    );
}

/// Names that shorten alike get the same labels from job creation and the
/// check even when one of them is left out of the Job: three attached
/// Services share a 70-character prefix, the required one fails its check,
/// and the other two are edited to list each other.
#[test]
fn alike_labels_agree_when_an_attached_service_fails() {
    let common = "r".repeat(70);
    let (a, b, d) = (
        format!("{common}_a"),
        format!("{common}_b"),
        format!("{common}_d"),
    );
    let jt = job_ok(&format!(
        "externalServices:\n- name: {a}\n  ports: [{{name: main}}]\n{}",
        step_a(&format!("  dependencies: [{{service: {a}}}]\n"))
    ));
    let failing = svc(&a, "").replace(
        "{onRun: {command: run}}",
        "{onRun: {command: run, timeout: \"{{ len(Job.EnvNames) - 1 }}\"}}",
    );
    let mut provider = env_with(&format!(
        "{failing}{}{}",
        svc(&b, &format!("  dependencies: [{{service: {d}}}]\n")),
        svc(&d, "")
    ));
    // Edited after decoding: `d` lists `b` too.
    let services = provider.services.as_mut().unwrap();
    let mut dep = services[1].dependencies.as_ref().unwrap()[0].clone();
    dep.service = Some(b.clone());
    services[2].dependencies = Some(vec![dep]);
    // `creation_err` asserts the two functions agree.
    let err = creation_err(&jt, &[provider]);
    assert!(err.contains("dependencies contain a cycle"), "{err}");
}

// ── Step and Environment names ───────────────────────────────────────

/// An Environment Template whose `environment` is `env` (YAML after
/// `environment:`), with `WRAP_ACTIONS`.
fn env_template(env: &str) -> EnvironmentTemplate {
    decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS, FEATURE_BUNDLE_1]\n\
             environment:\n{env}"
        )),
        Some(&[
            "EXPR",
            "ENV_PARAMS",
            "SERVICE",
            "WRAP_ACTIONS",
            "FEATURE_BUNDLE_1",
        ]),
        &CallerLimits::default(),
    )
    .unwrap()
}

/// Template validation: a Step's and an Environment's name in the
/// messages only `SERVICE` has, and in openjd-rs's messages about a
/// Service's entries, are shortened; in openjd-rs's messages about a
/// Step's, and in a cycle, they stay whole.
#[test]
fn template_validation_shortens_step_and_environment_names_for_services() {
    let (l, m, n, s) = (
        long_name('L'),
        long_name('M'),
        long_name('N'),
        long_name('S'),
    );
    assert_eq!(
        job_err(&format!(
            "jobEnvironments:\n- name: {n}\n  dependencies: [{{dependsOn: {s}}}, \
             {{environment: {n}}}, {{service: {l}}}]\n  variables: {{V: v}}\n\
             - name: {m}\n  activation: ON_REQUEST\n  dependencies: [{{service: U}}]\n  \
             variables: {{V: v}}\nservices:\n{}{}steps:\n- name: {s}\n  \
             dependencies: [{{dependsOn: {n}}}, {{dependsOn: {n}}}]\n  \
             script: {{actions: {{onRun: {{command: run}}}}}}\n",
            svc(
                &l,
                &format!(
                    "  dependencies: [{{dependsOn: {n}}}, {{dependsOn: {n}}}, \
                     {{environment: {n}, enableIf: false}}]\n"
                )
            ),
            svc("U", "")
        )),
        "Model validation error: 9 validation errors for JobTemplate\n\
         steps[0] -> dependencies[0]:\n\tdependency '<N>' not found.\n\
         steps[0] -> dependencies[1]:\n\tdependency '<N>' not found.\n\
         steps[0] -> dependencies[1]:\n\tduplicate dependency '<N>'.\n\
         services[0] -> dependencies[0]:\n\tdependency '<N...>' not found.\n\
         services[0] -> dependencies[1]:\n\tdependency '<N...>' not found.\n\
         services[0] -> dependencies[1]:\n\tduplicate dependency '<N...>'.\n\
         services[1]:\n\tService 'U' is unused: no Step is in its scope (Job Environment \
         '<M...>' lists it, but no Step's Sessions enter it).\n\
         jobEnvironments[0] -> dependencies[0]:\n\tdependency 'dependsOn: <S...>' names a \
         Step, but an Environment is entered by Sessions, not scheduled; an Environment may \
         depend only on a Service, as 'service: <name>'.\n\
         jobEnvironments[0] -> dependencies[1]:\n\tdependency 'environment: <N...>' names an \
         Environment; an Environment does not request another Environment (Template Schemas \
         §3.2, the paragraph before constraint 10)."
    );
    assert_eq!(
        job_err(&format!(
            "jobEnvironments:\n- name: {n}\n  envParameterDefinitions: [{{name: P, type: INT}}]\n  \
             variables: {{V: v}}\nservices:\n{}{}",
            svc(
                &l,
                &format!(
                    "  dependencies: [{{environment: {n}}}, {{environment: {n}, required: false}}]\n"
                )
            ),
            step_a(&format!(
                "  dependencies: [{{service: {l}}}, {{environment: {n}}}, {{environment: {n}}}]\n"
            ))
        )),
        "Model validation error: 5 validation errors for JobTemplate\n\
         steps[0] -> dependencies[2] -> environment:\n\tduplicate environment dependency \
         '<N>'.\n\
         services[0] -> dependencies[1] -> environment:\n\tduplicate environment dependency \
         '<N...>'.\n\
         services[0] -> dependencies[1] -> required:\n\tmust not be false: '<N...>' is a \
         jobEnvironments entry, which is always present.\n\
         steps[0]:\n\tStep 'A' does not supply required parameter 'P' of Environment '<N>'. In \
         an 'environment:' dependency, a Step must supply every parameter without a default of \
         each Environment that applies to it (every jobEnvironments entry with activation \
         ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each \
         one with activation ON_REQUEST that the Step requests; Template Schemas §3.2 \
         constraint 7), whatever that Environment's own enableIf is.\n\
         services[0]:\n\tService '<L...>' does not supply required parameter 'P' of \
         Environment '<N...>'. In an 'environment:' dependency, a Service must supply every \
         parameter without a default of each Environment that applies to it (every \
         jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT \
         that the Service does not decline, and each one with activation ON_REQUEST that the \
         Service requests; Template Schemas §3.2 constraint 7, §9 item 4), whatever that \
         Environment's own enableIf is."
    );
}

/// Job creation: §4.3 WRAP_ACTIONS constraint 6 for an attached wrapper,
/// which only `SERVICE` checks there, shortens the Step's and the
/// Environment's names; `check_environment_templates` agrees.
#[test]
fn job_creation_shortens_step_and_environment_names_for_wrappers() {
    let (n, s) = (long_name('N'), long_name('S'));
    let jt = job_ok(&format!(
        "steps:\n- name: {s}\n  script: {{actions: {{onRun: {{command: run}}}}}}\n"
    ));
    let wrapper = env_template(&format!(
        "  name: {n}\n  script:\n    actions:\n      onWrapEnvEnter: {{command: c}}\n"
    ));
    assert_eq!(
        creation_tokens(&jt, &[wrapper]),
        "Model validation error: 1 validation error for Submission\n\
         EnvironmentTemplate[0] -> environment -> script -> actions:\n\tthe Sessions of Step \
         '<S...>' enter wrapping Environment '<N...>', defined by EnvironmentTemplate[0], which \
         therefore must define onWrapEnvEnter, onWrapTaskRun, and onWrapEnvExit; missing: \
         onWrapTaskRun, onWrapEnvExit (Template Schemas §4.3 WRAP_ACTIONS constraint 6)."
    );
}

/// The errors and warnings of attached Services' Environment entries and
/// combined host requirements name an Environment shortened; for a Step,
/// openjd-rs's own messages name it whole. `check_environment_templates`
/// and job creation agree where the check can know.
#[test]
fn attached_service_and_host_requirement_messages_shorten_environment_names() {
    let n = long_name('N');
    let et = |body: &str| env_template_with(body);
    let requiring = |extra: &str| {
        job_ok(&format!(
            "externalServices:\n- name: C\n  ports: [{{name: main}}]\n{}",
            step_a(&format!("  dependencies: [{{service: C}}{extra}]\n"))
        ))
    };
    let c = |deps: &str| format!("services:\n{}", svc("C", deps));

    // §3.2.1 item 4: the own document's `environment` hides an earlier one.
    let ets = [
        et(&format!(
            "environment: {{name: {n}, variables: {{V: v}}}}\n"
        )),
        et(&format!(
            "{}environment:\n  name: {n}\n  dependencies: [{{service: C}}]\n  \
             variables: {{V: v}}\n",
            c(&format!(
                "  dependencies: [{{environment: {n}, enableIf: false}}]\n"
            ))
        )),
    ];
    let jt = job_ok(&step_a(""));
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets.iter().map(Into::into).collect();
    let warnings = check_environment_templates(&jt, &attached, &jt.default_validation_context())
        .unwrap()
        .iter()
        .map(|w| tokens(&w.message))
        .collect::<Vec<_>>();
    assert_eq!(
        warnings,
        [
            "Environment '<N...>' has the same name as the environment of EnvironmentTemplate[1], \
          so no 'environment:' dependency of a Service of EnvironmentTemplate[1] can reach it \
          (Template Schemas §3.2.1 item 4, §1.2 item 6 constraint 5)."
        ]
    );

    // §3.2.1 item 3: two earlier attachments define it, and the Service
    // cannot supply its parameter; the Step declines both.
    let needs_p = et(&format!(
        "environment: {{name: {n}, envParameterDefinitions: [{{name: P, type: INT}}], \
         variables: {{V: v}}}}\n"
    ));
    let at = |doc: usize| {
        format!(
            "EnvironmentTemplate[{doc}] -> environment -> envParameterDefinitions:\n\
             \tEnvironment '<N...>' is defined by 2 attached Environment Templates \
             (EnvironmentTemplate[0], EnvironmentTemplate[1]), so no enabled 'environment:' \
             dependency of Service 'C' (EnvironmentTemplate[2]) can reach it (Template Schemas \
             §3.2.1 item 3, §1.2 item 6 constraint 5), and it has parameters without a default \
             that the Service cannot supply: P. Its activation is BY_DEFAULT and the Service \
             does not decline it with a disabled entry, so the Service's Sessions enter it, and \
             the submission is rejected (§3.2.1)."
        )
    };
    assert_eq!(
        creation_tokens(
            &requiring(&format!(", {{environment: {n}, enableIf: false}}")),
            &[needs_p.clone(), needs_p, et(&c(""))]
        ),
        format!(
            "Model validation error: 2 validation errors for Submission\n{}\n{}",
            at(0),
            at(1)
        )
    );

    // §3.2.1 item 3 for an enabled entry, and §1.2 item 6 constraint 5 for
    // a required one, whose `enableIf` only job creation knows.
    let on_request = et(&format!(
        "environment: {{name: {n}, activation: ON_REQUEST, variables: {{V: v}}}}\n"
    ));
    assert_eq!(
        creation_tokens(
            &requiring(""),
            &[
                on_request.clone(),
                on_request.clone(),
                et(&c(&format!(
                    "  dependencies: [{{environment: {n}, required: false}}]\n"
                )))
            ]
        ),
        "Model validation error: 1 validation error for Submission\n\
         EnvironmentTemplate[2] -> services[0] -> dependencies[0] -> environment:\n\tnames \
         Environment '<N...>', which 2 attached Environment Templates define \
         (EnvironmentTemplate[0], EnvironmentTemplate[1]); an entry must match exactly one \
         (Template Schemas §3.2.1 item 3)."
    );
    let gated = et(&format!(
        "parameterDefinitions: [{{name: U, type: BOOL, default: true}}]\n{}",
        c(&format!(
            "  dependencies: [{{environment: {n}, enableIf: Param.U}}]\n"
        ))
    ));
    assert_eq!(
        tokens(&created_err(&requiring(""), &[on_request, gated])),
        "Model validation error: 1 validation error for Submission\n\
         EnvironmentTemplate[1] -> services[0] -> dependencies[0]:\n\tmust give 'required: \
         false': dependency 'environment: <N...>' of a Service in an Environment Template does \
         not name this document's environment, so it can name only an Environment of an \
         Environment Template attached before this one, which the Service cannot rely on being \
         attached (Template Schemas §1.2 item 6 constraint 5)."
    );

    // §3.3.3: a Service's and a Job Environment's host requirements; the
    // Step that enters it too has none of its own.
    let conflict = job_ok(&format!(
        "jobEnvironments:\n- name: {n}\n  hostRequirements: {{attributes: [{{name: \
         attr.worker.os.family, anyOf: [linux]}}]}}\n  variables: {{V: v}}\nservices:\n{}{}",
        svc(
            "C",
            "  hostRequirements: {attributes: [{name: attr.worker.os.family, anyOf: [windows]}]}\n"
        ),
        step_a("  dependencies: [{service: C}]\n")
    ));
    assert_eq!(
        creation_tokens(&conflict, &[]),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[0]:\n\tService 'C': no host can satisfy the combined host requirements for \
         attribute 'attr.worker.os.family', of which a host has exactly one value: the anyOf \
         and allOf values of services[0] -> hostRequirements and jobEnvironments[0] -> \
         hostRequirements (Environment '<N...>') have no value in common. Template Schemas \
         §3.3.3."
    );
}

/// The single-layer rule for Services names each wrapping Environment
/// shortened, and groups Services by the Environments themselves: two
/// whose Environments differ only past the shown part of a name get an
/// error each.
#[test]
fn service_wrap_layers_shorten_names_and_keep_alike_environments_apart() {
    let n = long_name('N');
    let common = "W".repeat(300);
    let (wa, wb) = (format!("{common}A"), format!("{common}B"));
    let full = "  script: {actions: {onWrapEnvEnter: {command: c}, onWrapEnvExit: {command: c}, \
                onWrapTaskRun: {command: c}, onWrapServiceRun: {command: c}, \
                onWrapServiceHealthCheck: {command: c}, onWrapServiceEnter: {command: c}, \
                onWrapServiceExit: {command: c}}}\n";
    let err = wrap_job_err(&format!(
        "jobEnvironments:\n- name: {n}\n  activation: ON_REQUEST\n{full}- name: {wa}\n  \
         activation: ON_REQUEST\n{full}- name: {wb}\n  activation: ON_REQUEST\n{full}\
         services:\n{}{}{}",
        svc(
            "SX",
            &format!("  dependencies: [{{environment: {n}}}, {{environment: {wa}}}]\n")
        ),
        svc(
            "SZ",
            &format!("  dependencies: [{{environment: {n}}}, {{environment: {wb}}}]\n")
        ),
        step_a("  dependencies: [{service: SX}, {service: SZ}]\n")
    ));
    let w = format!("{}...", &common[..64]);
    let at = |k: usize| {
        format!(
            "services[{k}]:\n\tits Sessions would enter 2 Environments that define wrap hooks \
             (onWrapEnvEnter, onWrapEnvExit, onWrapService*): '<N...>', '{w}'. A Session may \
             have at most one Environment defining wrap hooks (RFC 0008)."
        )
    };
    assert_eq!(
        err,
        format!(
            "Model validation error: 2 validation errors for JobTemplate\n{}\n{}",
            at(0),
            at(1)
        )
    );
    // The same at job creation, where only it knows the entries' `enableIf`.
    let gated = |env: &str| format!("{{environment: {env}, enableIf: \"Param.B == 'no'\"}}");
    let yaml = format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS, FEATURE_BUNDLE_1]\nname: J\n\
         parameterDefinitions: [{{name: B, type: STRING, default: 'no'}}]\n\
         jobEnvironments:\n- name: {n}\n  activation: ON_REQUEST\n{full}- name: {wa}\n  \
         activation: ON_REQUEST\n{full}- name: {wb}\n  activation: ON_REQUEST\n{full}\
         services:\n{}{}{}",
        svc(
            "SX",
            &format!("  dependencies: [{}, {}]\n", gated(&n), gated(&wa))
        ),
        svc(
            "SZ",
            &format!("  dependencies: [{}, {}]\n", gated(&n), gated(&wb))
        ),
        step_a("  dependencies: [{service: SX}, {service: SZ}]\n")
    );
    let jt = decode_job_template(
        yaml_val(&yaml),
        Some(&[
            "EXPR",
            "ENV_PARAMS",
            "SERVICE",
            "WRAP_ACTIONS",
            "FEATURE_BUNDLE_1",
        ]),
        &CallerLimits::default(),
    )
    .unwrap();
    assert_eq!(
        tokens(&created_err(&jt, &[])),
        format!(
            "Model validation error: 2 validation errors for JobTemplate\n{}\n{}",
            at(0),
            at(1)
        )
    );
}

/// An Environment Template, `body` after its header, with `SERVICE` and
/// `FEATURE_BUNDLE_1`.
fn env_template_with(body: &str) -> EnvironmentTemplate {
    decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\n{body}"
        )),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .unwrap()
}
