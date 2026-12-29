// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! RFC 0009: names that template validation rejects never make it panic.
//!
//! Format string validation (pass 8) runs after a name error is reported,
//! so it seeds `Service.<name>.<port>.*`, `Service.File.*` and
//! `WrappedService.*` from names that may fail the `<Identifier>` rule, be
//! the reserved `File`, or nest under each other (`p` and `p.port`, `X` and
//! `X.p`), and from `let` names that collide with a scope root. Each is
//! reported as the name error it is, as for `Task.File.*`, `Env.File.*` and
//! `WrappedEnv.*`; a key that conflicts is dropped.
//!
//! Job creation and `check_environment_templates` take a template that may
//! have been edited after it was decoded. They report a name of a Service,
//! a port or a requirement that breaks the rule as template validation
//! does, at its path, and seed the same way, so no conflicting key fails
//! them without a path.

use std::panic::{catch_unwind, AssertUnwindSafe};

use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    check_environment_templates, create_job, decode_environment_template, decode_job_template,
    preprocess_job_parameters, AttachedEnvironmentTemplate, CallerLimits, JobParameterInputValues,
    PathParameterOptions,
};

const EXTS: &[&str] = &["EXPR", "ENV_PARAMS", "SERVICE", "WRAP_ACTIONS"];

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

/// Template validation of `yaml`, which must fail; its error text.
fn job_err(yaml: &str) -> String {
    decode_job_template(yaml_val(yaml), Some(EXTS), &CallerLimits::default())
        .expect_err("expected a validation error")
        .to_string()
}

/// [`job_err`] for an Environment Template.
fn env_err(yaml: &str) -> String {
    decode_environment_template(yaml_val(yaml), Some(EXTS), &CallerLimits::default())
        .expect_err("expected a validation error")
        .to_string()
}

const JT: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS]
name: J
";
const ET: &str = "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS]
";

/// A Service `name` with ports `ports`, listing `deps`.
fn service(name: &str, ports: &[&str], deps: &[&str]) -> String {
    let ports: Vec<String> = ports.iter().map(|p| format!("{{name: '{p}'}}")).collect();
    let deps = if deps.is_empty() {
        String::new()
    } else {
        let d: Vec<String> = deps.iter().map(|d| format!("{{service: '{d}'}}")).collect();
        format!("  dependencies: [{}]\n", d.join(", "))
    };
    format!(
        "- name: '{name}'\n  ports: [{}]\n{deps}  healthCheck: {{type: STDOUT}}\n  \
         script: {{actions: {{onRun: {{command: run}}}}}}\n",
        ports.join(", ")
    )
}

/// A Step that lists `deps`.
fn step(deps: &[&str]) -> String {
    let d: Vec<String> = deps.iter().map(|d| format!("{{service: '{d}'}}")).collect();
    format!(
        "steps:\n- name: A\n  dependencies: [{}]\n  script: {{actions: {{onRun: {{command: run}}}}}}\n",
        d.join(", ")
    )
}

/// A `let` named `WrappedService` in an Environment with an
/// `onWrapService*` hook is its name error; the hook's `WrappedService.*`
/// scope replaces the binding.
#[test]
fn a_let_named_wrapped_service_is_a_name_error() {
    let name_error = "let[0]:\n\tname 'WrappedService' must start with lowercase letter or \
                      underscore.";
    let env = "  name: W\n  script:\n    let: ['WrappedService = 1']\n    actions:\n      \
               onWrapServiceHealthCheck: {command: '{{WrappedService.Name}}'}\n";
    let err = job_err(&format!(
        "{JT}jobEnvironments:\n-{}services:\n{}{}",
        &env[1..],
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    assert!(
        err.contains(&format!("jobEnvironments[0] -> script -> {name_error}")),
        "{err}"
    );
    let err = env_err(&format!("{ET}environment:\n{env}"));
    assert!(
        err.contains(&format!("environment -> script -> {name_error}")),
        "{err}"
    );
}

/// Ports `p` and `p.port` of one Service: `Service.S.p.port` and
/// `Service.S.p.port.port` nest, and only the name error is reported.
#[test]
fn ports_that_nest_are_a_name_error() {
    let svc = service("S", &["p", "p.port"], &[]);
    let error = "services[0] -> ports[1] -> name:\n\t'p.port' is not a valid identifier.";
    assert_eq!(
        job_err(&format!("{JT}services:\n{svc}{}", step(&["S"]))),
        format!("Model validation error: 1 validation error for JobTemplate\n{error}")
    );
    assert_eq!(
        env_err(&format!("{ET}services:\n{svc}")),
        format!("Model validation error: 1 validation error for EnvironmentTemplate\n{error}")
    );
}

/// Services `X` and `X.p`, both listed by one entity: `Service.X.p.*` and
/// `Service.X.p.port.*` nest. A Step lists them in a Job Template, and a
/// Service in an Environment Template, which has no Steps.
#[test]
fn services_that_nest_are_a_name_error() {
    let error = "services[1] -> name:\n\t'X.p' is not a valid identifier.";
    let err = job_err(&format!(
        "{JT}services:\n{}{}{}",
        service("X", &["p"], &[]),
        service("X.p", &["port"], &[]),
        step(&["X", "X.p"])
    ));
    assert_eq!(
        err,
        format!("Model validation error: 1 validation error for JobTemplate\n{error}")
    );
    // The declaring Service `X` lists `X.p`, so its own and `X.p`'s nest.
    let err = env_err(&format!(
        "{ET}services:\n{}{}",
        service("X", &["p"], &["X.p"]),
        service("X.p", &["port"], &[])
    ));
    assert_eq!(
        err,
        format!("Model validation error: 1 validation error for EnvironmentTemplate\n{error}")
    );
}

/// An `externalServices` entry `X.p` beside a Service `X`, both listed by a
/// Step and by a Service. Only a Job Template has `externalServices`; the
/// Environment Template case of a declared name nesting under another is
/// [`services_that_nest_are_a_name_error`].
#[test]
fn a_requirement_that_nests_under_a_service_is_a_name_error() {
    let error = "externalServices[0] -> name:\n\t'X.p' is not a valid identifier.";
    for lister in ["step", "service"] {
        let (services, steps) = if lister == "step" {
            (service("X", &["p"], &[]), step(&["X", "X.p"]))
        } else {
            (
                format!(
                    "{}{}",
                    service("X", &["p"], &[]),
                    service("Y", &["q"], &["X", "X.p"])
                ),
                step(&["X", "Y"]),
            )
        };
        let err = job_err(&format!(
            "{JT}externalServices:\n- name: X.p\n  ports: [{{name: port}}]\nservices:\n{services}{steps}"
        ));
        assert_eq!(
            err,
            format!("Model validation error: 1 validation error for JobTemplate\n{error}"),
            "{lister}"
        );
    }
}

/// A Service named `File` whose own embedded file is named like its port:
/// it is the declaring Service, so its `Service.File.main.*` would nest
/// under `Service.File.main`, the file.
#[test]
fn a_declaring_service_named_file_is_a_name_error() {
    let svc =
        "- name: File\n  ports: [{name: main}]\n  healthCheck: {type: STDOUT}\n  script:\n    \
               embeddedFiles: [{name: main, type: TEXT, data: a}]\n    \
               actions: {onRun: {command: run}}\n";
    let error = "services[0] -> name:\n\tmust not be 'File'; it is reserved for Service.File.* \
                 references.";
    assert_eq!(
        job_err(&format!("{JT}services:\n{svc}{}", step(&["File"]))),
        format!("Model validation error: 1 validation error for JobTemplate\n{error}")
    );
    assert_eq!(
        env_err(&format!("{ET}services:\n{svc}")),
        format!("Model validation error: 1 validation error for EnvironmentTemplate\n{error}")
    );
}

/// The names that pass are seeded first, whatever the written order, so a
/// reference to the passing name resolves and only the name error is
/// reported: Services `X.p` then `X`, and ports `p.port` then `p`.
#[test]
fn passing_names_win_whatever_the_order() {
    let reference = |svc: &str| {
        format!(
            "steps:\n- name: A\n  dependencies: [{{service: '{svc}'}}]\n  script: {{actions: \
             {{onRun: {{command: '{{{{Service.{svc}.p.port + 1}}}}'}}}}}}\n"
        )
    };
    let services = format!(
        "{}{}",
        service("X.p", &["port"], &[]),
        service("X", &["p"], &[])
    );
    let steps = reference("X").replace(
        "dependencies: [{service: 'X'}]",
        "dependencies: [{service: 'X.p'}, {service: 'X'}]",
    );
    assert_eq!(
        job_err(&format!("{JT}services:\n{services}{steps}")),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[0] -> name:\n\t'X.p' is not a valid identifier."
    );
    assert_eq!(
        job_err(&format!(
            "{JT}services:\n{}{}",
            service("S", &["p.port", "p"], &[]),
            reference("S")
        )),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[0] -> ports[0] -> name:\n\t'p.port' is not a valid identifier."
    );
}

/// A lone Service named `File` that nothing else nests with is seeded like
/// any other bad name, so a reference to its endpoint draws no error beside
/// its name error.
#[test]
fn a_lone_service_named_file_is_only_its_name_error() {
    let steps = "steps:\n- name: A\n  dependencies: [{service: File}]\n  script: {actions: \
                 {onRun: {command: '{{Service.File.p.port + 1}}'}}}\n";
    assert_eq!(
        job_err(&format!(
            "{JT}services:\n{}{steps}",
            service("File", &["p"], &[])
        )),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[0] -> name:\n\tmust not be 'File'; it is reserved for Service.File.* \
         references."
    );
}

/// Fuzz-style: every combination of a few nesting and reserved name shapes
/// for two Services, their ports, an `externalServices` entry, an embedded
/// file and a `let`, listed by each other and by a Step, in a Job Template
/// and an Environment Template. Validation may accept or reject each, but
/// never panics. Bounded: 6 names in each of 4 slots and 3 in the fifth,
/// 3,888 templates of each kind, decoded in order.
#[test]
fn nested_name_shapes_never_panic_validation() {
    // Chosen so keys nest: Service `a` with port `a` sets `Service.a.a.port`,
    // under which Service `a.a`'s port `port` and port `a.port` both fall.
    const NAMES: [&str; 6] = ["a", "a.a", "a.port", "port", "File", "WrappedService"];
    // The embedded file's and the `let`'s name.
    const OTHER: [&str; 3] = ["a", "File", "WrappedService"];
    let mut panics = Vec::new();
    let mut decoded = 0;
    for (i, s1) in NAMES.iter().enumerate() {
        for s2 in NAMES {
            for port in NAMES {
                for req in NAMES {
                    for other in OTHER {
                        // `other` is the embedded file's name and the `let`'s.
                        let svc = |name: &str, ports: &[&str], deps: &[&str]| {
                            service(name, ports, deps).replace(
                                "  script: {actions: {onRun: {command: run}}}\n",
                                &format!(
                                    "  let: ['{other} = 1']\n  script:\n    embeddedFiles: \
                                     [{{name: '{other}', type: TEXT, data: x}}]\n    actions: \
                                     {{onRun: {{command: run}}}}\n"
                                ),
                            )
                        };
                        let services = format!(
                            "{}{}",
                            svc(s1, &["a", port], &[s2, req]),
                            svc(s2, &["a", port], &[s1])
                        );
                        let wrap_env = format!(
                            "- name: W\n  dependencies: [{{service: '{s1}'}}]\n  script:\n    \
                             let: ['{other} = 1']\n    actions:\n      onWrapServiceRun: \
                             {{command: '{{{{WrappedService.Name}}}}'}}\n"
                        );
                        let job = format!(
                            "{JT}externalServices:\n- name: '{req}'\n  ports: [{{name: '{port}'}}]\n\
                             jobEnvironments:\n{wrap_env}services:\n{services}{}",
                            step(&[s1, s2, req])
                        );
                        let env = format!(
                            "{ET}environment:\n{}services:\n{services}",
                            wrap_env.replacen("- name: W", "  name: W", 1)
                        );
                        for (kind, text) in [("job", &job), ("env", &env)] {
                            let value: serde_json::Value = match serde_saphyr::from_str(text) {
                                Ok(v) => v,
                                Err(e) => panic!("{kind}: {e}\n{text}"),
                            };
                            decoded += 1;
                            let r = catch_unwind(AssertUnwindSafe(|| {
                                if kind == "job" {
                                    let _ = decode_job_template(
                                        value,
                                        Some(EXTS),
                                        &CallerLimits::default(),
                                    );
                                } else {
                                    let _ = decode_environment_template(
                                        value,
                                        Some(EXTS),
                                        &CallerLimits::default(),
                                    );
                                }
                            }));
                            if r.is_err() && panics.len() < 5 {
                                panics.push(format!("{kind} #{i}: {text}"));
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(
        decoded,
        2 * NAMES.len().pow(4) * OTHER.len(),
        "every template is decoded"
    );
    assert!(
        panics.is_empty(),
        "validation panicked:\n{}",
        panics.join("\n---\n")
    );
}

/// Template validation's SERVICE scope builders seed `Service.*` with the
/// form that cannot fail (`seed_unresolved_service_symbols`), as job
/// creation does, and `WrappedService.*` into a fresh table only. A strict
/// call into a seeded table in the pass-8 scopes would bring the panic back.
#[test]
fn pass_8_scopes_use_only_the_seeding_that_cannot_fail() {
    let scope = include_str!("../../src/template/validate_v2023_09/format_strings/scope.rs");
    let strict = "add_unresolved_wrapped_service_symbols(symtab";
    assert!(!scope.contains(strict), "scope.rs calls {strict}");
}

// ── Job creation of a template edited after decoding ───────────────────

/// Decode `yaml`, which must pass.
fn job(yaml: &str) -> JobTemplate {
    decode_job_template(yaml_val(yaml), Some(EXTS), &CallerLimits::default()).unwrap()
}

/// [`job`] for an Environment Template.
fn env(yaml: &str) -> EnvironmentTemplate {
    decode_environment_template(yaml_val(yaml), Some(EXTS), &CallerLimits::default()).unwrap()
}

/// The results of job creation and of `check_environment_templates` for
/// `jt` with `ets` attached.
fn creation_results(
    jt: &JobTemplate,
    ets: &[EnvironmentTemplate],
) -> (Result<(), String>, Result<(), String>) {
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
        .map_err(|e| e.to_string());
    let checked = check_environment_templates(jt, &attached, &jt.default_validation_context())
        .map(|_| ())
        .map_err(|e| e.to_string());
    (created, checked)
}

/// The error of job creation for `jt` with `ets` attached, which
/// `check_environment_templates` must give too.
fn creation_err(jt: &JobTemplate, ets: &[EnvironmentTemplate]) -> String {
    let (created, checked) = creation_results(jt, ets);
    let created = created.expect_err("expected a job creation error");
    assert_eq!(checked.expect_err("expected a check error"), created);
    created
}

/// A port of a Job Template Service renamed `p.port` beside `p`: its
/// `Service.S.p.port.port` nests under `Service.S.p.port`. Job creation
/// reports the name as template validation does, at the port's name, in
/// the Service's own scope and in the Step's that lists it.
#[test]
fn job_creation_reports_a_nesting_port_name_at_its_path() {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p", "q"], &[]),
        step(&["S"])
    ));
    jt.services.as_mut().unwrap()[0].ports[1].name = "p.port".to_string();
    assert_eq!(
        creation_err(&jt, &[]),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[0] -> ports[1] -> name:\n\t'p.port' is not a valid identifier."
    );
}

/// A Job Template Service renamed `File` beside its own embedded file
/// `main` and port `main`: `Service.File.main.port` nests under the file's
/// `Service.File.main`. Reported as the reserved name it is.
#[test]
fn job_creation_reports_a_service_named_file_at_its_path() {
    let svc = service("S", &["main"], &[]).replace(
        "script: {actions: {onRun: {command: run}}}",
        "script: {actions: {onRun: {command: run}}, embeddedFiles: [{name: main, type: TEXT, data: x}]}",
    );
    let mut jt = job(&format!("{JT}services:\n{svc}{}", step(&["S"])));
    jt.services.as_mut().unwrap()[0].name = "File".to_string();
    jt.steps[0].dependencies.as_mut().unwrap()[0].service = Some("File".to_string());
    assert_eq!(
        creation_err(&jt, &[]),
        "Model validation error: 1 validation error for JobTemplate\n\
         services[0] -> name:\n\tmust not be 'File'; it is reserved for Service.File.* references."
    );
}

/// An attached Service's port renamed `p.port` beside `p`, and the Job
/// Template's requirement of it and its provider given a port `main.port`
/// beside `main`: each is reported at its own document's path.
#[test]
fn job_creation_reports_attached_and_required_port_names_at_their_paths() {
    let mut jt = job(&format!(
        "{JT}externalServices:\n- name: R\n  ports: [{{name: main}}, {{name: aux}}]\n{}",
        step(&["R"])
    ));
    jt.external_services.as_mut().unwrap()[0].ports[1].name = "main.port".to_string();
    let mut provider = env(&format!(
        "{ET}services:\n{}{}",
        service("R", &["main", "aux"], &[]),
        service("S", &["p", "q"], &[])
    ));
    let services = provider.services.as_mut().unwrap();
    services[0].ports[1].name = "main.port".to_string();
    services[1].ports[1].name = "p.port".to_string();
    assert_eq!(
        creation_err(&jt, &[provider]),
        "Model validation error: 3 validation errors for Submission\n\
         JobTemplate -> externalServices[0] -> ports[1] -> name:\n\t'main.port' is not a valid identifier.\n\
         EnvironmentTemplate[0] -> services[0] -> ports[1] -> name:\n\t'main.port' is not a valid identifier.\n\
         EnvironmentTemplate[0] -> services[1] -> ports[1] -> name:\n\t'p.port' is not a valid identifier."
    );
}

/// A requirement and its provider renamed `R.x`: the requirement's name is
/// reported at its path, and the provider's at its own.
#[test]
fn job_creation_reports_a_requirement_name_at_its_path() {
    let mut jt = job(&format!(
        "{JT}externalServices:\n- name: R\n  ports: [{{name: main}}]\n{}",
        step(&["R"])
    ));
    jt.external_services.as_mut().unwrap()[0].name = "R.x".to_string();
    jt.steps[0].dependencies.as_mut().unwrap()[0].service = Some("R.x".to_string());
    let mut provider = env(&format!("{ET}services:\n{}", service("R", &["main"], &[])));
    provider.services.as_mut().unwrap()[0].name = "R.x".to_string();
    assert_eq!(
        creation_err(&jt, &[provider]),
        "Model validation error: 2 validation errors for Submission\n\
         JobTemplate -> externalServices[0] -> name:\n\t'R.x' is not a valid identifier.\n\
         EnvironmentTemplate[0] -> services[0] -> name:\n\t'R.x' is not a valid identifier."
    );
}

/// Each document's names are checked under its own limits: an attachment
/// that lists `FEATURE_BUNDLE_1` may give a port a 100-character name,
/// beyond the 64 of a Job Template without it, and the submission, which
/// no one edited, is accepted by both functions.
#[test]
fn an_attachments_names_are_checked_under_its_own_limits() {
    const WITH_FB1: &[&str] = &[
        "EXPR",
        "ENV_PARAMS",
        "SERVICE",
        "WRAP_ACTIONS",
        "FEATURE_BUNDLE_1",
    ];
    let jt = job(&format!(
        "{JT}steps:\n- name: A\n  script: {{actions: {{onRun: {{command: run}}}}}}\n"
    ));
    let long = "p".repeat(100);
    let et = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nservices:\n{}",
            service("S", &[&long], &[])
        )),
        Some(WITH_FB1),
        &CallerLimits::default(),
    )
    .unwrap();
    assert_eq!(creation_results(&jt, &[et]), (Ok(()), Ok(())));
}

/// A name error is filed with its attachment's other check failures, so it
/// comes after an earlier attachment's: attachment 0's failing `timeout`,
/// then attachment 1's Service renamed `p.q`, from both functions.
#[test]
fn an_attachments_name_error_is_filed_under_its_own_position() {
    const WITH_FB1: &[&str] = &[
        "EXPR",
        "ENV_PARAMS",
        "SERVICE",
        "WRAP_ACTIONS",
        "FEATURE_BUNDLE_1",
    ];
    let jt = job(&format!(
        "{JT}steps:\n- name: A\n  script: {{actions: {{onRun: {{command: run}}}}}}\n"
    ));
    let first = decode_environment_template(
        yaml_val(&format!(
            "specificationVersion: environment-2023-09\n\
             extensions: [EXPR, ENV_PARAMS, SERVICE, FEATURE_BUNDLE_1]\nservices:\n{}",
            service("Idle", &["main"], &[]).replace(
                "{onRun: {command: run}}",
                "{onRun: {command: run, timeout: \"{{ len(Job.EnvNames) - 2 }}\"}}"
            )
        )),
        Some(WITH_FB1),
        &CallerLimits::default(),
    )
    .unwrap();
    let mut second = env(&format!(
        "{ET}services:\n{}",
        service("Other", &["main"], &[])
    ));
    second.services.as_mut().unwrap()[0].name = "p.q".to_string();
    assert_eq!(
        creation_err(&jt, &[first, second]),
        "Model validation error: 2 validation errors for Submission\n\
         EnvironmentTemplate[0] -> services[0] -> script -> actions -> onRun -> timeout:\n\t\
         timeout must be > 0.\n\
         EnvironmentTemplate[1] -> services[0] -> name:\n\t'p.q' is not a valid identifier."
    );
}

/// A template edited after decoding has no cap on its lists, so job
/// creation and `check_environment_templates` bound their errors of
/// invalid names per list: the first ten entries with one are reported,
/// and the rest counted at the list, the ports of all of a list's entries
/// together. Here a Service with 20,000 ports named `1p<j>`, 1,000 Services
/// with one such port each, and 15 requirements and their providers named
/// `R.<i>`.
#[test]
fn invalid_names_in_a_long_list_are_reported_ten_then_counted() {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    let template_port = jt.services.as_ref().unwrap()[0].ports[0].clone();
    jt.services.as_mut().unwrap()[0].ports = (0..20_000)
        .map(|j| {
            let mut p = template_port.clone();
            p.name = format!("1p{j}");
            p
        })
        .collect();
    let created = creation_err(&jt, &[]);
    let mut expected = String::from(
        "Model validation error: 12 validation errors for JobTemplate\n\
         services[0] -> ports:\n\tmust not contain more than 10 elements.\n",
    );
    for j in 0..10 {
        expected.push_str(&format!(
            "services[0] -> ports[{j}] -> name:\n\t'1p{j}' is not a valid identifier.\n"
        ));
    }
    expected.push_str("services:\n\tand 19990 more invalid port names.");
    assert_eq!(created, expected);

    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    let template_service = jt.services.as_ref().unwrap()[0].clone();
    jt.services = Some(
        (0..1_000)
            .map(|k| {
                let mut s = template_service.clone();
                s.name = format!("S{k}");
                s.ports[0].name = format!("1p{k}");
                s
            })
            .collect(),
    );
    // Step A lists every one, so none is unused.
    let dep = jt.steps[0].dependencies.as_ref().unwrap()[0].clone();
    jt.steps[0].dependencies = Some(
        (0..1_000)
            .map(|k| {
                let mut d = dep.clone();
                d.service = Some(format!("S{k}"));
                d
            })
            .collect(),
    );
    let created = creation_err(&jt, &[]);
    let mut expected =
        String::from("Model validation error: 11 validation errors for JobTemplate\n");
    for k in 0..10 {
        expected.push_str(&format!(
            "services[{k}] -> ports[0] -> name:\n\t'1p{k}' is not a valid identifier.\n"
        ));
    }
    expected.push_str("services:\n\tand 990 more invalid port names.");
    assert_eq!(created, expected);

    // Decoding caps `externalServices` at 10, so the lists are grown
    // after it.
    let mut jt = job(&format!(
        "{JT}externalServices:\n- name: R\n  ports: [{{name: main}}]\n{}",
        step(&["R"])
    ));
    let mut provider = env(&format!("{ET}services:\n{}", service("R", &["main"], &[])));
    let req = jt.external_services.as_ref().unwrap()[0].clone();
    let dep = jt.steps[0].dependencies.as_ref().unwrap()[0].clone();
    let svc = provider.services.as_ref().unwrap()[0].clone();
    let renamed = |i: usize| format!("R.{i}");
    jt.external_services = Some(
        (0..15)
            .map(|i| {
                let mut r = req.clone();
                r.name = renamed(i);
                r
            })
            .collect(),
    );
    jt.steps[0].dependencies = Some(
        (0..15)
            .map(|i| {
                let mut d = dep.clone();
                d.service = Some(renamed(i));
                d
            })
            .collect(),
    );
    provider.services = Some(
        (0..15)
            .map(|i| {
                let mut s = svc.clone();
                s.name = renamed(i);
                s
            })
            .collect(),
    );
    let created = creation_err(&jt, &[provider]);
    let mut expected =
        String::from("Model validation error: 22 validation errors for Submission\n");
    for i in 0..10 {
        expected.push_str(&format!(
            "JobTemplate -> externalServices[{i}] -> name:\n\t'R.{i}' is not a valid identifier.\n"
        ));
    }
    expected
        .push_str("JobTemplate -> externalServices:\n\tand 5 more invalid requirement names.\n");
    for i in 0..10 {
        expected.push_str(&format!(
            "EnvironmentTemplate[0] -> services[{i}] -> name:\n\t'R.{i}' is not a valid identifier.\n"
        ));
    }
    expected.push_str("EnvironmentTemplate[0] -> services:\n\tand 5 more invalid Service names.");
    assert_eq!(created, expected);
}

/// A `ports` list edited to one template validation rejects (Template
/// Schemas §9 item 6, §9.8): a Job Template Service's emptied, a
/// requirement's given its first port twice, and an attached Service's
/// second port renamed like its first. Each is reported at its path with
/// template validation's message, from both functions.
#[test]
fn job_creation_reports_an_empty_or_repeating_ports_list_at_its_path() {
    let mut jt = job(&format!(
        "{JT}services:\n{}externalServices:\n- name: R\n  ports: [{{name: main}}]\n\
         steps:\n- name: A\n  dependencies: [{{service: S}}, {{service: R}}]\n  \
         script: {{actions: {{onRun: {{command: run}}}}}}\n",
        service("S", &["p"], &[])
    ));
    jt.services.as_mut().unwrap()[0].ports.clear();
    let req = &mut jt.external_services.as_mut().unwrap()[0];
    let first = req.ports[0].clone();
    req.ports.push(first);
    let mut provider = env(&format!(
        "{ET}services:\n{}",
        service("R", &["main", "aux"], &[])
    ));
    provider.services.as_mut().unwrap()[0].ports[1].name = "main".to_string();
    assert_eq!(
        creation_err(&jt, &[provider]),
        "Model validation error: 3 validation errors for Submission\n\
         JobTemplate -> services[0] -> ports:\n\tmust not be empty.\n\
         JobTemplate -> externalServices[0] -> ports[1]:\n\tduplicate port name 'main'.\n\
         EnvironmentTemplate[0] -> services[0] -> ports[1]:\n\tduplicate port name 'main'."
    );
}

/// The errors of edited `ports` lists are bounded per list of Services or
/// requirements, as their invalid names are: a Service with 20,000 ports
/// named `p`, then 1,000 Services with no ports, each give ten errors and
/// a count. The repeated name is shortened to 64 characters, as template
/// validation shortens it.
#[test]
fn edited_ports_lists_are_reported_ten_then_counted() {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    let long = "p".repeat(100);
    let ports = &mut jt.services.as_mut().unwrap()[0].ports;
    ports[0].name = long.clone();
    let port = ports[0].clone();
    *ports = vec![port; 20_000];
    let mut expected = String::from(
        "Model validation error: 23 validation errors for JobTemplate\n\
         services[0] -> ports:\n\tmust not contain more than 10 elements.\n\
         services[0] -> ports[0] -> name:\n\texceeds 64 characters.\n",
    );
    let shortened = format!("{}...", "p".repeat(64));
    // The first ten ports with a name error are 0 to 9, and the first ten
    // repeats are 1 to 10.
    for j in 1..=10 {
        expected.push_str(&format!(
            "services[0] -> ports[{j}]:\n\tduplicate port name '{shortened}'.\n"
        ));
        if j < 10 {
            expected.push_str(&format!(
                "services[0] -> ports[{j}] -> name:\n\texceeds 64 characters.\n"
            ));
        }
    }
    expected.push_str(
        "services:\n\tand 19990 more invalid port names.\n\
         services:\n\tand 19989 more duplicate port names.",
    );
    assert_eq!(creation_err(&jt, &[]), expected);

    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    let template_service = jt.services.as_ref().unwrap()[0].clone();
    jt.services = Some(
        (0..1_000)
            .map(|k| {
                let mut s = template_service.clone();
                s.name = format!("S{k}");
                s.ports.clear();
                s
            })
            .collect(),
    );
    let dep = jt.steps[0].dependencies.as_ref().unwrap()[0].clone();
    jt.steps[0].dependencies = Some(
        (0..1_000)
            .map(|k| {
                let mut d = dep.clone();
                d.service = Some(format!("S{k}"));
                d
            })
            .collect(),
    );
    let mut expected =
        String::from("Model validation error: 11 validation errors for JobTemplate\n");
    for k in 0..10 {
        expected.push_str(&format!("services[{k}] -> ports:\n\tmust not be empty.\n"));
    }
    expected.push_str("services:\n\tand 990 more empty ports lists.");
    assert_eq!(creation_err(&jt, &[]), expected);

    // The same 1,000 Services, each with eleven ports (§9 item 6) and an
    // `onHealthCheck` beside its STDOUT health check (§9.7 item 3).
    let port = template_service.ports[0].clone();
    for s in jt.services.as_mut().unwrap().iter_mut() {
        s.ports = (0..11)
            .map(|j| {
                let mut p = port.clone();
                p.name = format!("p{j}");
                p
            })
            .collect();
        s.script.actions.on_health_check = Some(s.script.actions.on_run.clone());
    }
    let mut expected =
        String::from("Model validation error: 22 validation errors for JobTemplate\n");
    for k in 0..10 {
        expected.push_str(&format!(
            "services[{k}] -> ports:\n\tmust not contain more than 10 elements.\n\
             services[{k}] -> script -> actions -> onHealthCheck:\n\tonHealthCheck must not \
             be defined when healthCheck.type is STDOUT.\n"
        ));
    }
    expected.push_str(
        "services:\n\tand 990 more ports lists that are too long.\n\
         services:\n\tand 990 more Services whose onHealthCheck does not match their health \
         check.",
    );
    assert_eq!(creation_err(&jt, &[]), expected);
}

/// A `services` list edited to repeat a name (Template Schemas §1.1 item 8
/// constraint 3, §1.2 item 6 constraint 3) is bounded per list as the
/// name errors are: 20,000 Services named `S` in the Job Template, and 15
/// in an attachment, give ten repeats each and a count, from both
/// functions.
#[test]
fn repeated_service_names_in_a_long_list_are_reported_ten_then_counted() {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    let svc = jt.services.as_ref().unwrap()[0].clone();
    jt.services = Some(vec![svc.clone(); 20_000]);
    let mut provider = env(&format!("{ET}services:\n{}", service("T", &["p"], &[])));
    let other = provider.services.as_ref().unwrap()[0].clone();
    provider.services = Some(vec![other; 15]);
    let mut expected =
        String::from("Model validation error: 22 validation errors for Submission\n");
    for k in 1..=10 {
        expected.push_str(&format!(
            "JobTemplate -> services[{k}]:\n\tduplicate service name: 'S'\n"
        ));
    }
    expected.push_str("JobTemplate -> services:\n\tand 19989 more duplicate Service names.\n");
    for k in 1..=10 {
        expected.push_str(&format!(
            "EnvironmentTemplate[0] -> services[{k}]:\n\tduplicate service name: 'T'\n"
        ));
    }
    expected.push_str("EnvironmentTemplate[0] -> services:\n\tand 4 more duplicate Service names.");
    assert_eq!(creation_err(&jt, &[provider]), expected);
}

/// A requirement edited to list 20,000 ports its provider does not
/// declare: the matching errors are bounded per requirement, ten and then
/// a count, from both functions.
#[test]
fn unmatched_requirement_ports_are_reported_ten_then_counted() {
    let mut jt = job(&format!(
        "{JT}externalServices:\n- name: R\n  ports: [{{name: main}}]\n{}",
        step(&["R"])
    ));
    let req = &mut jt.external_services.as_mut().unwrap()[0];
    let port = req.ports[0].clone();
    req.ports = (0..20_000)
        .map(|i| {
            let mut p = port.clone();
            p.name = format!("p{i}");
            p
        })
        .collect();
    let provider = env(&format!("{ET}services:\n{}", service("R", &["main"], &[])));
    let mut expected =
        String::from("Model validation error: 11 validation errors for Submission\n");
    for i in 0..10 {
        expected.push_str(&format!(
            "JobTemplate -> externalServices[0]:\n\trequired Service 'R' is provided by \
             EnvironmentTemplate[0], which is missing port 'p{i}'; its ports: main (Template \
             Schemas §1.2.2 item 2).\n"
        ));
    }
    expected.push_str(
        "JobTemplate -> externalServices[0]:\n\tand 19990 more ports the provider does not match.",
    );
    assert_eq!(creation_err(&jt, &[provider]), expected);
}

/// A health check edited to one template validation rejects (Template
/// Schemas §9 item 7, §9.4 item 2): a `TCP_CONNECT` check's `ports` naming
/// a port twice, a UDP port and an undeclared one, and a Service whose only
/// port is changed to UDP under the default check. Each is reported at its
/// path with template validation's message, from both functions.
#[test]
fn job_creation_reports_an_edited_health_check_port_at_its_path() {
    let probed = service("S", &["main", "u"], &[]).replace(
        "healthCheck: {type: STDOUT}",
        "healthCheck: {type: TCP_CONNECT, ports: [main]}",
    );
    let plain = service("T", &["main"], &[]).replace("  healthCheck: {type: STDOUT}\n", "");
    let mut jt = job(&format!(
        "{JT}services:\n{probed}{plain}steps:\n- name: A\n  dependencies: [{{service: S}}, \
         {{service: T}}]\n  script: {{actions: {{onRun: {{command: run}}}}}}\n"
    ));
    let services = jt.services.as_mut().unwrap();
    services[0].ports[1].protocol = openjd_model::template::ServicePortProtocol::Udp;
    if let Some(openjd_model::template::ServiceHealthCheck::TcpConnect {
        ports: Some(ports), ..
    }) = &mut services[0].health_check
    {
        *ports = ["main", "main", "u", "nope"].map(String::from).to_vec();
    } else {
        panic!("expected a TCP_CONNECT check");
    }
    services[1].ports[0].protocol = openjd_model::template::ServicePortProtocol::Udp;
    assert_eq!(
        creation_err(&jt, &[]),
        "Model validation error: 4 validation errors for JobTemplate\n\
         services[0] -> healthCheck -> ports[1]:\n\tduplicate port name 'main'.\n\
         services[0] -> healthCheck -> ports[2]:\n\tport 'u' has protocol UDP and cannot be \
         probed by a TCP_CONNECT health check; only TCP ports may be named.\n\
         services[0] -> healthCheck -> ports[3]:\n\treferences undeclared port 'nope'; declared \
         ports: main, u.\n\
         services[1] -> healthCheck:\n\tthe default TCP_CONNECT health check has no TCP port to \
         probe: none of the Service's ports has protocol TCP, so a healthCheck of type STDOUT or \
         COMMAND is required."
    );
}

/// The Services with an edited health check's port in error are bounded
/// per list: 20 Services whose `TCP_CONNECT` check probes an empty list
/// give ten errors and a count.
#[test]
fn edited_health_check_ports_are_reported_ten_then_counted() {
    let probed = service("S", &["main"], &[]).replace(
        "healthCheck: {type: STDOUT}",
        "healthCheck: {type: TCP_CONNECT, ports: [main]}",
    );
    let mut jt = job(&format!("{JT}services:\n{probed}{}", step(&["S"])));
    let mut template_service = jt.services.as_ref().unwrap()[0].clone();
    if let Some(openjd_model::template::ServiceHealthCheck::TcpConnect {
        ports: Some(ports), ..
    }) = &mut template_service.health_check
    {
        ports.clear();
    }
    jt.services = Some(
        (0..20)
            .map(|k| {
                let mut s = template_service.clone();
                s.name = format!("S{k}");
                s
            })
            .collect(),
    );
    let dep = jt.steps[0].dependencies.as_ref().unwrap()[0].clone();
    jt.steps[0].dependencies = Some(
        (0..20)
            .map(|k| {
                let mut d = dep.clone();
                d.service = Some(format!("S{k}"));
                d
            })
            .collect(),
    );
    let mut expected =
        String::from("Model validation error: 11 validation errors for JobTemplate\n");
    for k in 0..10 {
        expected.push_str(&format!(
            "services[{k}] -> healthCheck -> ports:\n\tif provided, must not be empty.\n"
        ));
    }
    expected.push_str("services:\n\tand 10 more Services with invalid health check ports.");
    assert_eq!(creation_err(&jt, &[]), expected);
}

/// The Services of an edited template that no entry lists are reported
/// unused by both functions (§9.1 rule 4): ten at their Services, then a
/// count at the list (Q14).
#[test]
fn unused_services_in_a_long_edited_list_are_bounded() {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    let template_service = jt.services.as_ref().unwrap()[0].clone();
    jt.services = Some(
        (0..1_000)
            .map(|k| {
                let mut s = template_service.clone();
                if k > 0 {
                    s.name = format!("S{k}");
                }
                s
            })
            .collect(),
    );
    let mut expected =
        String::from("Model validation error: 11 validation errors for JobTemplate\n");
    for k in 1..=10 {
        expected.push_str(&format!(
            "services[{k}]:\n\tService 'S{k}' is unused: no Step is in its scope once every \
             enableIf and exclusiveGroup is decided (Template Schemas §9.1 rule 4).\n"
        ));
    }
    expected.push_str("services:\n\tand 989 more unused Services.");
    assert_eq!(creation_err(&jt, &[]), expected);
}

/// An `externalServices` list edited to repeat a name (Template Schemas
/// §1.1 item 9) is reported as template validation reports it, ten and
/// then a count, from both functions; the repeats are not matched again.
#[test]
fn repeated_requirement_names_are_reported_ten_then_counted() {
    let mut jt = job(&format!(
        "{JT}externalServices:\n- name: R\n  ports: [{{name: main}}]\n{}",
        step(&["R"])
    ));
    let req = jt.external_services.as_ref().unwrap()[0].clone();
    jt.external_services = Some(vec![req; 15]);
    let provider = env(&format!("{ET}services:\n{}", service("R", &["main"], &[])));
    let mut expected =
        String::from("Model validation error: 11 validation errors for Submission\n");
    for i in 1..=10 {
        expected.push_str(&format!(
            "JobTemplate -> externalServices[{i}]:\n\tduplicate service requirement name: 'R'\n"
        ));
    }
    expected
        .push_str("JobTemplate -> externalServices:\n\tand 4 more duplicate requirement names.");
    assert_eq!(creation_err(&jt, &[provider]), expected);
}

/// Template validation reports repeated `externalServices` and `services`
/// names as job creation does: ten, then a count at the list (Q14).
#[test]
fn template_validation_reports_repeated_names_ten_then_counted() {
    let requirement = "- name: R\n  ports: [{name: main}]\n";
    let err = job_err(&format!(
        "{JT}externalServices:\n{}services:\n{}{}",
        requirement.repeat(15),
        service("S", &["p"], &[]).repeat(15),
        step(&["R", "S"])
    ));
    for (message, count) in [
        (
            "duplicate service requirement name: 'R'",
            "externalServices:\n\tand 4 more duplicate requirement names.",
        ),
        (
            "duplicate service name: 'S'",
            "services:\n\tand 4 more duplicate Service names.",
        ),
    ] {
        assert_eq!(err.matches(message).count(), 10, "{err}");
        assert!(err.contains(count), "{err}");
    }
    // Unused Services and requirements (§9.1 rule 4) likewise.
    let unused: String = (0..15)
        .map(|k| service(&format!("U{k}"), &["p"], &[]))
        .collect();
    let requirements: String = (0..15)
        .map(|k| format!("- name: R{k}\n  ports: [{{name: main}}]\n"))
        .collect();
    let err = job_err(&format!(
        "{JT}externalServices:\n{requirements}services:\n{}{unused}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    assert_eq!(err.matches("' is unused: ").count(), 20, "{err}");
    assert!(
        err.contains("services:\n\tand 5 more unused Services."),
        "{err}"
    );
    assert!(
        err.contains("externalServices:\n\tand 5 more unused requirements."),
        "{err}"
    );
    let err = env_err(&format!(
        "{ET}services:\n{}",
        service("T", &["p"], &[]).repeat(15)
    ));
    assert_eq!(
        err.matches("duplicate service name: 'T'").count(),
        10,
        "{err}"
    );
    assert!(
        err.contains("services:\n\tand 4 more duplicate Service names."),
        "{err}"
    );
}

/// The requirement-matching errors are bounded over the requirements too:
/// 15 requirements that nothing provides give ten errors and a count.
#[test]
fn unmatched_requirements_are_reported_ten_then_counted() {
    let mut jt = job(&format!(
        "{JT}externalServices:\n- name: R\n  ports: [{{name: main}}]\n{}",
        step(&["R"])
    ));
    let req = jt.external_services.as_ref().unwrap()[0].clone();
    let dep = jt.steps[0].dependencies.as_ref().unwrap()[0].clone();
    jt.external_services = Some(
        (0..15)
            .map(|i| {
                let mut r = req.clone();
                r.name = format!("R{i}");
                r
            })
            .collect(),
    );
    jt.steps[0].dependencies = Some(
        (0..15)
            .map(|i| {
                let mut d = dep.clone();
                d.service = Some(format!("R{i}"));
                d
            })
            .collect(),
    );
    let mut expected =
        String::from("Model validation error: 11 validation errors for JobTemplate\n");
    for i in 0..10 {
        expected.push_str(&format!(
            "externalServices[{i}]:\n\trequired Service 'R{i}' is not provided: no Environment \
             Template is attached (Template Schemas §1.2.2 item 2).\n"
        ));
    }
    expected.push_str("externalServices:\n\tand 5 more requirements that are not matched.");
    assert_eq!(creation_err(&jt, &[]), expected);
}

/// The `externalServices` counts of edited port lists: a requirement whose
/// 12 ports are all named `p`, matched by a provider with `p`, gives ten
/// repeats and a count at the list.
#[test]
fn repeated_requirement_ports_are_reported_ten_then_counted() {
    let mut jt = job(&format!(
        "{JT}externalServices:\n- name: R\n  ports: [{{name: p}}]\n{}",
        step(&["R"])
    ));
    let req = &mut jt.external_services.as_mut().unwrap()[0];
    req.ports = vec![req.ports[0].clone(); 12];
    let provider = env(&format!("{ET}services:\n{}", service("R", &["p"], &[])));
    let mut expected = String::from(
        "Model validation error: 12 validation errors for Submission\n\
         JobTemplate -> externalServices[0] -> ports:\n\tmust not contain more than 10 \
         elements.\n",
    );
    for j in 1..=10 {
        expected.push_str(&format!(
            "JobTemplate -> externalServices[0] -> ports[{j}]:\n\tduplicate port name 'p'.\n"
        ));
    }
    expected.push_str("JobTemplate -> externalServices:\n\tand 1 more duplicate port names.");
    assert_eq!(creation_err(&jt, &[provider]), expected);
}

/// Job creation and the check of an attached Environment Template edited to
/// hold `n` Services, each listing the one before it: the best of three
/// runs of both functions, which must succeed.
fn attached_services_timing(n: usize) -> std::time::Duration {
    let jt = job(&format!(
        "{JT}steps:\n- name: A\n  script: {{actions: {{onRun: {{command: run}}}}}}\n"
    ));
    let mut et = env(&format!(
        "{ET}services:\n{}{}",
        service("T", &["p"], &[]),
        service("S", &["p"], &["T"])
    ));
    let template_service = et.services.as_ref().unwrap()[1].clone();
    let dep = template_service.dependencies.as_ref().unwrap()[0].clone();
    et.services = Some(
        (0..n)
            .map(|k| {
                let mut s = template_service.clone();
                s.name = format!("S{k}");
                s.dependencies = (k > 0).then(|| {
                    let mut d = dep.clone();
                    d.service = Some(format!("S{}", k - 1));
                    vec![d]
                });
                s
            })
            .collect(),
    );
    let ets = [et];
    (0..3)
        .map(|_| {
            let start = std::time::Instant::now();
            assert_eq!(creation_results(&jt, &ets), (Ok(()), Ok(())));
            start.elapsed()
        })
        .min()
        .unwrap()
}

/// The Services an attached document's Services list are found by name,
/// not by a scan of the document's list for each Service: eight times the
/// Services take well under the 64 times a scan for each would.
#[test]
fn listing_an_attached_documents_services_is_not_quadratic() {
    let small = attached_services_timing(500);
    let large = attached_services_timing(4_000);
    let ratio = large.as_secs_f64() / small.as_secs_f64();
    eprintln!("500: {small:?}, 4000: {large:?}, ratio {ratio:.1}");
    assert!(
        ratio < 24.0,
        "500: {small:?}, 4000: {large:?}, ratio {ratio:.1}"
    );
}

/// Job creation and the check of a Job Template edited to hold `n`
/// Services, each listing the one before it, the last listed by Step `A`:
/// the best of three runs of both functions, which must succeed.
fn job_service_chain_timing(n: usize) -> std::time::Duration {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}{}",
        service("T", &["p"], &[]),
        service("S", &["p"], &["T"]),
        step(&["S"])
    ));
    let template_service = jt.services.as_ref().unwrap()[1].clone();
    let dep = template_service.dependencies.as_ref().unwrap()[0].clone();
    jt.services = Some(
        (0..n)
            .map(|k| {
                let mut s = template_service.clone();
                s.name = format!("S{k}");
                s.dependencies = (k > 0).then(|| {
                    let mut d = dep.clone();
                    d.service = Some(format!("S{}", k - 1));
                    vec![d]
                });
                s
            })
            .collect(),
    );
    let step_dep = &mut jt.steps[0].dependencies.as_mut().unwrap()[0];
    step_dep.service = Some(format!("S{}", n - 1));
    (0..3)
        .map(|_| {
            let start = std::time::Instant::now();
            assert_eq!(creation_results(&jt, &[]), (Ok(()), Ok(())));
            start.elapsed()
        })
        .min()
        .unwrap()
}

/// The scopes of a chain of Services are found in one pass along the
/// chain, not one pass over every Service per link: eight times the
/// Services take well under the 64 times the passes would.
#[test]
fn a_chain_of_job_template_services_is_not_quadratic() {
    let small = job_service_chain_timing(500);
    let large = job_service_chain_timing(4_000);
    let ratio = large.as_secs_f64() / small.as_secs_f64();
    eprintln!("500: {small:?}, 4000: {large:?}, ratio {ratio:.1}");
    assert!(
        ratio < 24.0,
        "500: {small:?}, 4000: {large:?}, ratio {ratio:.1}"
    );
}

/// Job creation and the check of a Job Template edited to hold `n`
/// Services named `S` and a Step listing `S` `n` times: the best of three
/// runs of both functions, which must give the same error.
fn repeated_listing_timing(n: usize) -> std::time::Duration {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}",
        service("S", &["p"], &[]),
        step(&["S"])
    ));
    let svc = jt.services.as_ref().unwrap()[0].clone();
    jt.services = Some(vec![svc; n]);
    let dep = jt.steps[0].dependencies.as_ref().unwrap()[0].clone();
    jt.steps[0].dependencies = Some(vec![dep; n]);
    (0..3)
        .map(|_| {
            let start = std::time::Instant::now();
            creation_err(&jt, &[]);
            start.elapsed()
        })
        .min()
        .unwrap()
}

/// A name a `dependencies` list repeats is looked up once, so a list of
/// `n` entries of one name, listed `n` times, is not O(n^2).
#[test]
fn a_repeated_listing_of_a_repeated_name_is_not_quadratic() {
    let small = repeated_listing_timing(250);
    let large = repeated_listing_timing(2_000);
    let ratio = large.as_secs_f64() / small.as_secs_f64();
    eprintln!("250: {small:?}, 2000: {large:?}, ratio {ratio:.1}");
    assert!(
        ratio < 24.0,
        "250: {small:?}, 2000: {large:?}, ratio {ratio:.1}"
    );
}

/// Job creation and the check of a Job Template edited to hold `m` Steps
/// and `m` Services, Step `Ak` listing `Sk` and `Sk` listing `S(k-1)`, the
/// Services declared in that order or reversed: the best of three runs of
/// both functions, which must succeed.
fn steps_on_a_chain_timing(m: usize, reversed: bool) -> std::time::Duration {
    let mut jt = job(&format!(
        "{JT}services:\n{}{}{}",
        service("T", &["p"], &[]),
        service("S", &["p"], &["T"]),
        step(&["S"])
    ));
    let template_service = jt.services.as_ref().unwrap()[1].clone();
    let dep = template_service.dependencies.as_ref().unwrap()[0].clone();
    let mut services: Vec<_> = (0..m)
        .map(|k| {
            let mut s = template_service.clone();
            s.name = format!("S{k}");
            s.dependencies = (k > 0).then(|| {
                let mut d = dep.clone();
                d.service = Some(format!("S{}", k - 1));
                vec![d]
            });
            s
        })
        .collect();
    if reversed {
        services.reverse();
    }
    jt.services = Some(services);
    let template_step = jt.steps[0].clone();
    jt.steps = (0..m)
        .map(|k| {
            let mut st = template_step.clone();
            st.name = format!("A{k}");
            st.dependencies.as_mut().unwrap()[0].service = Some(format!("S{k}"));
            st
        })
        .collect();
    (0..3)
        .map(|_| {
            let start = std::time::Instant::now();
            assert_eq!(creation_results(&jt, &[]), (Ok(()), Ok(())));
            start.elapsed()
        })
        .min()
        .unwrap()
}

/// With many Steps on one chain the scopes hold about m^2/2 Steps in all,
/// and finding them costs about that in either declaration order: twice
/// the Steps take well under the eight times a pass over each node's whole
/// set per Step it gains would.
#[test]
fn many_steps_on_a_chain_of_services_cost_the_size_of_their_scopes() {
    for reversed in [false, true] {
        let small = steps_on_a_chain_timing(150, reversed);
        let large = steps_on_a_chain_timing(300, reversed);
        let ratio = large.as_secs_f64() / small.as_secs_f64();
        eprintln!("reversed {reversed}: 150: {small:?}, 300: {large:?}, ratio {ratio:.1}");
        assert!(
            ratio < 6.5,
            "reversed {reversed}: 150: {small:?}, 300: {large:?}, ratio {ratio:.1}"
        );
    }
}
