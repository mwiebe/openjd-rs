// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The Service counterpart of `test_host_scope_literal_paths.rs` (RFC 0009,
//! Template Schemas §7.4 "Service execution" and Expression Language "Path
//! Format"). A Service's actions, `variables`, embedded files and
//! `<ServiceScript>.let` are host-context: they are evaluated on the
//! service host, whose path format isn't known when the template is
//! checked or the job is created. So a literal path there is
//! `unresolved[path]`, and so is a path that the Service's TEMPLATE-scope
//! `<Service>.let` computes when one of those fields uses it. The
//! `<Service>.let` bindings themselves are TEMPLATE scope, which is POSIX.

use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    create_job, create_job_with_environment_templates, decode_environment_template,
    decode_job_template, AttachedEnvironmentTemplate, CallerLimits, ModelError,
};
use std::collections::HashMap;

const EXTS: &[&str] = &["SERVICE", "ENV_PARAMS", "EXPR"];

/// Host-scope expressions that a Windows service host runs and that fail
/// when folded in POSIX (the Step list in `test_host_scope_literal_paths`).
const WINDOWS_RUNS: &[&str] = &[
    r#"int(path("C:\\a\\5").name)"#,
    r#""ok" if path("C:\\a").is_absolute() else fail("relative")"#,
    r#"path("C:\\a\\b").parts[2]"#,
    r#"range(len(path("C:\\a\\b").parts))[2]"#,
    r#"path(["C:\\a", "b"]).parts[2]"#,
    r#"with_number("C:\\#################################\\b", 1)"#,
    // The POSIX parent of C:\a\b is "." (1 character), which would bound
    // the value at 2049 characters, over the 2048 limit on an environment
    // variable value; a Windows service host resolves 2046.
    r#""x" * (2050 - len(path("C:\\a\\b").parent))"#,
];

/// The host-scope fields of a Service that these tests write `expr` into.
const HOST_FIELDS: &[&str] = &["arg", "command", "variable", "embedded file", "script let"];

/// A Service named `Store` with `expr` in `field`.
fn service(expr: &str, field: &str) -> serde_json::Value {
    let fs = format!("{{{{ {expr} }}}}");
    let mut script = serde_json::json!({
        "actions": {"onRun": {"command": "serve", "args": ["x"]}}
    });
    let mut variables = serde_json::Value::Null;
    match field {
        "arg" => script["actions"]["onRun"]["args"][0] = fs.into(),
        "command" => script["actions"]["onRun"]["command"] = fs.into(),
        "variable" => variables = serde_json::json!({"V": fs}),
        "embedded file" => {
            script["embeddedFiles"] = serde_json::json!([{"name": "F", "type": "TEXT", "data": fs}])
        }
        "script let" => {
            script["let"] = serde_json::json!([format!("v = {expr}")]);
            script["actions"]["onRun"]["args"][0] = "{{ v }}".into();
        }
        other => panic!("unknown field {other}"),
    }
    let mut svc = serde_json::json!({
        "name": "Store",
        "ports": [{"name": "main"}],
        "script": script,
    });
    if !variables.is_null() {
        svc["variables"] = variables;
    }
    svc
}

/// A Job Template whose one Service is `svc` and whose Step depends on it.
fn job_template(svc: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": EXTS,
        "name": "J",
        "services": [svc],
        "steps": [{
            "name": "S",
            "dependencies": [{"service": "Store"}],
            "script": {"actions": {"onRun": {"command": "echo"}}}
        }],
    })
}

fn decode(t: serde_json::Value) -> Result<JobTemplate, ModelError> {
    decode_job_template(t, Some(EXTS), &CallerLimits::default())
}

/// `template_scope_paths_are_unresolved_in_host_scope`'s `let` bindings and
/// the expressions that use them.
const TEMPLATE_SCOPE_PATHS: &[(&str, &str)] = &[
    (r#"p = path("C:\\a\\b")"#, "p.parts[2]"),
    (r#"p = path("/x")"#, r#"int((p / "a\\5").name)"#),
    (r#"q = [path("C:\\a\\b")]"#, "q[0].parts[2]"),
    (
        r#"p = path("C:\\#################################\\b")"#,
        "p.with_number(1)",
    ),
];

/// Check a Job Template, then create the job, and report each failure.
fn check_and_create(t: serde_json::Value, label: &str, failures: &mut Vec<String>) {
    let jt = match decode(t) {
        Ok(jt) => jt,
        Err(e) => {
            failures.push(format!("{label}\n  validation: {e}"));
            return;
        }
    };
    let ctx = jt.default_validation_context();
    if let Err(e) = create_job(&jt, &HashMap::new(), &ctx) {
        failures.push(format!("{label}\n  create_job: {e}"));
    }
}

#[test]
fn service_host_scope_literal_paths_pass_validation_and_job_creation() {
    let mut failures = Vec::new();
    for expr in WINDOWS_RUNS {
        for field in HOST_FIELDS {
            check_and_create(
                job_template(service(expr, field)),
                &format!("{field}: {expr}"),
                &mut failures,
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn service_template_scope_paths_are_unresolved_in_host_scope() {
    // A path a `<Service>.let` builds is TEMPLATE scope (POSIX), but the
    // Service Session converts it to the service host's format before the
    // host-scope fields use it (`build_symbol_table` in
    // `crates/openjd-sessions/src/session.rs`, `to_symtab(PathFormat::host())`),
    // so a host-scope check can't fold it in POSIX either.
    let mut failures = Vec::new();
    for (binding, expr) in TEMPLATE_SCOPE_PATHS {
        for field in ["arg", "variable", "embedded file", "script let"] {
            let mut svc = service(expr, field);
            svc["let"] = serde_json::json!([binding]);
            check_and_create(
                job_template(svc),
                &format!("{field}: {binding:?} {expr}"),
                &mut failures,
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn service_template_scope_literal_paths_stay_posix() {
    // A `<Service>.let` binding is TEMPLATE scope, which is POSIX: C:\a\b is
    // one path component there, as in a Step's `let`.
    let mut svc = service("1", "arg");
    svc["let"] = serde_json::json!([r#"v = path("C:\\a\\b").parts[2]"#]);
    let err = decode(job_template(svc)).unwrap_err().to_string();
    assert!(
        err.contains(
            "services[0] -> let[0]:\n\tInvalid expression in let binding 'v': Index 2 out of \
             bounds for list of length 1\n  v = path(\"C:\\\\a\\\\b\").parts[2]\n      \
             ~~~~~~~~~~~~~~~~~~~~~~^~~"
        ),
        "{err}"
    );
    // So is a Service's `ports[].port`, a job-creation field.
    let mut svc = service("1", "arg");
    svc["ports"][0]["port"] = r#"{{ 8000 + len(path("C:\\a\\b").parts) }}"#.into();
    svc["let"] = serde_json::Value::Null;
    let jt = decode(job_template(svc)).unwrap();
    let job = create_job(&jt, &HashMap::new(), &jt.default_validation_context()).unwrap();
    assert_eq!(job.services.unwrap()[0].ports[0].port, Some(8001));
}

#[test]
fn service_host_scope_literal_path_type_errors_are_still_reported() {
    let err = decode(job_template(service(
        r#"path("/a").startswith("/")"#,
        "arg",
    )))
    .unwrap_err()
    .to_string();
    assert!(
        err.contains(
            "services[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse \
             interpolation expression at [0, 32]. startswith() is not available for path. \
             Available for: string\n  path(\"/a\").startswith(\"/\")\n  ~~~~~~~~~~~^~~~~~~~~~~~~~~"
        ),
        "{err}"
    );
}

/// An Environment Template whose one Service is `svc`, attached to a Job
/// Template whose Step depends on nothing.
fn environment_template(svc: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "specificationVersion": "environment-2023-09",
        "extensions": EXTS,
        "services": [svc],
    })
}

#[test]
fn environment_template_service_host_scope_paths_pass_check_and_submission() {
    // The same rule for a Service an Environment Template declares, which
    // pass 8 and the submission check through the same functions.
    let jt = decode(serde_json::json!({
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": EXTS,
        "name": "J",
        "steps": [{"name": "S", "script": {"actions": {"onRun": {"command": "echo"}}}}],
    }))
    .unwrap();
    let mut failures = Vec::new();
    let mut cases: Vec<(String, serde_json::Value)> = Vec::new();
    for expr in WINDOWS_RUNS {
        for field in HOST_FIELDS {
            cases.push((format!("{field}: {expr}"), service(expr, field)));
        }
    }
    for (binding, expr) in TEMPLATE_SCOPE_PATHS {
        let mut svc = service(expr, "arg");
        svc["let"] = serde_json::json!([binding]);
        cases.push((format!("arg: {binding:?} {expr}"), svc));
    }
    for (label, svc) in cases {
        let et: EnvironmentTemplate = match decode_environment_template(
            environment_template(svc),
            Some(EXTS),
            &CallerLimits::default(),
        ) {
            Ok(et) => et,
            Err(e) => {
                failures.push(format!("{label}\n  validation: {e}"));
                continue;
            }
        };
        if let Err(e) = create_job_with_environment_templates(
            &jt,
            &[AttachedEnvironmentTemplate::new(&et)],
            &HashMap::new(),
            &jt.default_validation_context(),
        ) {
            failures.push(format!("{label}\n  submission: {e}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
