// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Integration tests for the RFC 0009 declared Service dependencies: the
//! Service scope (Template Schemas §9.1), the combined dependency graph
//! (§3.2, §9.9), `service: "<name>"` on Steps, Services, and Job
//! Environments (§3.2, §4 item 8, §9 item 4), and the
//! Job Environments a Service's Sessions enter, at template validation and
//! at job creation. The composition rules that involve `activation`,
//! `enableIf`, and `environment:` entries are in
//! `test_service_composition.rs`.
//!
//! Scope is computed from the `dependencies` lists, never from references:
//!
//! 1. a Step that lists `service:X` is in `X`'s scope;
//! 2. a Service `Y` listing `service:X` puts `Y`'s scope inside `X`'s,
//!    transitively;
//! 3. a `jobEnvironments` entry listing `service:X` puts every Step in
//!    `X`'s scope;
//! 4. a Job Template Service, or an `externalServices` entry, with no Step
//!    in its scope is rejected as unused.
//!
//! `Service.X.*` is visible to a Step, Service, or Job Environment only if it
//! lists `service:X`, whether `X` is inline or required. The Step-to-Step,
//! Step-to-Service, Service-to-Step and Service-to-Service edges form one
//! graph that must be acyclic; a Job Environment's entries add an edge from
//! each Step or Service whose Sessions enter it to each Service it lists, so
//! they can close a cycle, including `X -> X` for a Service that enters an
//! Environment listing it (no exception). Under `SERVICE` a Step name may not
//! contain `:`. The structure of an Environment's `dependencies` list itself
//! (§4 item 8 constraints) is covered in `test_service_environments.rs`.
//!
//! Error assertions follow the repo convention of asserting on the full
//! Pydantic-style error path + message.

use crate::service_common;
use openjd_expr::ExprValue;
use openjd_model::job;
use openjd_model::template::{compute_service_scopes, DependencyTarget, JobTemplate, ServiceScope};
use openjd_model::{
    create_job, decode_environment_template, decode_job_template, AttachedEnvironmentTemplate,
    CallerLimits, JobParameterInputValues, ModelError,
};

const EXTS: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "SERVICE",
    "FEATURE_BUNDLE_1",
    "WRAP_ACTIONS",
];

const JOB_ERR: &str = "Model validation error: 1 validation error for JobTemplate\n";
const ENV_ERR: &str = "Model validation error: 1 validation error for EnvironmentTemplate\n";

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn decode(template: &str) -> JobTemplate {
    decode_job_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .expect("template should validate")
}

/// The full error text of a Job Template that fails validation.
fn job_err(template: &str) -> String {
    decode_job_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .expect_err("template should fail validation")
        .to_string()
}

fn env_err(template: &str) -> String {
    decode_environment_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .expect_err("environment template should fail validation")
        .to_string()
}

fn create(template: &str) -> Result<job::Job, ModelError> {
    let jt = decode(template);
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let processed = openjd_model::preprocess_job_parameters(
        &jt,
        &JobParameterInputValues::default(),
        &[],
        &openjd_model::PathParameterOptions::new(dir, dir),
    )
    .unwrap();
    create_job(&jt, &[], &processed, &jt.default_validation_context())
}

fn create_ok(template: &str) -> job::Job {
    create(template).expect("job creation should succeed")
}

/// A `dependencies:` line listing `deps` (empty for none), indented for a
/// list item's body. `service:X` stands for `{ service: "X" }`,
/// `decline:E` for the disabled entry `{ environment: E, enableIf: false }`
/// (which declines a `BY_DEFAULT` Environment `E`); any other name for
/// `{ dependsOn: "<name>" }`.
fn deps(deps: &[&str]) -> String {
    if deps.is_empty() {
        return String::new();
    }
    let items: Vec<String> = deps
        .iter()
        .map(|d| {
            if let Some(svc) = d.strip_prefix("service:") {
                format!("{{ service: \"{svc}\" }}")
            } else if let Some(env) = d.strip_prefix("decline:") {
                format!("{{ environment: {env}, enableIf: false }}")
            } else {
                format!("{{ dependsOn: \"{d}\" }}")
            }
        })
        .collect();
    format!("    dependencies: [{}]\n", items.join(", "))
}

/// One Service `name` with port `main`, `dependencies` `ds`, and
/// `variables` holding `vars` (a flow-mapping body, e.g.
/// `UP: "{{ Service.B.main.port }}"`; empty for none). Indented as a
/// `services` list item.
fn svc(name: &str, ds: &[&str], vars: &str) -> String {
    let vars = if vars.is_empty() {
        String::new()
    } else {
        format!("    variables: {{ {vars} }}\n")
    };
    format!(
        "  - name: {name}\n{}    ports: [{{ name: main }}]\n{vars}    script:\n      actions:\n        onRun: {{ command: serve }}\n",
        deps(ds)
    )
}

/// One Step `name` with `dependencies` `ds` whose `onRun` args are `args`
/// (a flow sequence).
fn step(name: &str, ds: &[&str], args: &str) -> String {
    format!(
        "  - name: {name}\n{}    script:\n      actions:\n        onRun:\n          command: run\n          args: {args}\n",
        deps(ds)
    )
}

/// A Job Template with `job_envs` (a complete `jobEnvironments:` block, or
/// empty), `services` and `steps` (list bodies).
fn job(job_envs: &str, services: &str, steps: &str) -> String {
    format!(
        "specificationVersion: \"jobtemplate-2023-09\"\nextensions: [SERVICE, ENV_PARAMS, EXPR, WRAP_ACTIONS]\nname: Test\n{job_envs}services:\n{services}steps:\n{steps}"
    )
}

/// An Environment Template whose `services` list body is `services`.
fn env_template(services: &str) -> String {
    format!(
        "specificationVersion: \"environment-2023-09\"\nextensions: [SERVICE, ENV_PARAMS, EXPR]\nservices:\n{services}"
    )
}

fn scope_of(jt: &JobTemplate, name: &str) -> ServiceScope {
    compute_service_scopes(jt)
        .expect("acyclic")
        .get(name)
        .unwrap_or_else(|| panic!("no scope for {name}"))
        .scope
        .clone()
}

/// A Job Environment that lists `service:X` and references it. Like every
/// Job Environment here it is `BY_DEFAULT`, so `X` must decline it
/// (`decline:Client`): `X`'s Sessions entering it would be the cycle
/// `X -> X` (§3.2 constraint 12).
const CLIENT_JOB_ENV: &str = "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"X\" }]\n    variables: { H: \"{{ Service.X.main.connectAddress }}\" }\n";

/// A Job Environment that lists `service:X` without referencing it: an
/// opaque consumer that reaches the Service by other means.
const OPAQUE_JOB_ENV: &str = "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"X\" }]\n    variables: { H: h }\n";

/// A Job Environment that references `Service.X.*` without listing it.
const STRAY_JOB_ENV: &str =
    "jobEnvironments:\n  - name: Client\n    variables: { H: \"{{ Service.X.main.connectAddress }}\" }\n";

// ════════════════════════════════════════════════════════════════════
// §9.1 rule 1 — a Step listing service:X is in X's scope
// ════════════════════════════════════════════════════════════════════

#[test]
fn step_listing_the_service_puts_only_that_step_in_scope() {
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("A", &["service:X"], r#"["{{ Service.X.main.port }}"]"#),
            step("B", &[], "[b]")
        ),
    );
    let jt = decode(&t);
    let dep = &jt.steps[0].dependencies.as_ref().unwrap()[0];
    assert_eq!(dep.target(), Some(DependencyTarget::Service("X")));
    assert_eq!(dep.service(), Some("X"));
    assert_eq!(dep.step(), None);

    let scopes = compute_service_scopes(&jt).unwrap();
    let x = scopes.get("X").unwrap();
    assert_eq!(x.name, "X");
    assert_eq!(x.scope, ServiceScope::steps(["A"]));
    assert!(x.scope.contains("A"));
    assert!(!x.scope.contains("B"));
    assert!(!x.scope.is_all_steps());
    assert_eq!(
        x.scope.step_names().unwrap().iter().collect::<Vec<_>>(),
        ["A"]
    );
    assert_eq!(x.scope.to_string(), "Step A");
    assert_eq!(x.dependent_steps, vec!["A".to_string()]);
    assert!(x.dependent_services.is_empty());
    assert!(x.depends_on_services.is_empty());
    assert!(x.depends_on_steps.is_empty());
    assert!(!x.listed_by_job_environment);
    assert!(!x.is_unused());
    assert_eq!(scopes.scope_of("X"), ServiceScope::steps(["A"]));
    assert_eq!(scopes.iter().count(), 1);
    assert!(scopes.get("Nope").is_none());

    // Job creation records the scope and carries the Step's dependency.
    let job = create_ok(&t);
    assert!(job.service_active());
    let svc = &job.services.as_ref().unwrap()[0];
    assert_eq!(svc.scope, ServiceScope::steps(["A"]));
    assert!(svc.depends_on_services().next().is_none());
    assert!(svc.depends_on_steps().next().is_none());
    assert!(svc.dependencies.is_none());
    let a_deps = job.steps[0].dependencies.as_ref().expect("dependencies");
    assert_eq!(a_deps.len(), 1);
    assert_eq!(
        a_deps[0],
        openjd_model::job::StepDependency::on_service("X")
    );
    assert_eq!(a_deps[0].target(), Some(DependencyTarget::Service("X")));
    assert!(job.steps[1].dependencies.is_none());
}

#[test]
fn a_listing_step_need_not_reference_the_service() {
    // The dependency alone places the Step in scope (no Service.* reference).
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("A", &[], "[a]"),
            step("B", &["service:X"], "[b]")
        ),
    );
    let jt = decode(&t);
    assert_eq!(scope_of(&jt, "X"), ServiceScope::steps(["B"]));
}

#[test]
fn step_environment_script_let_and_embedded_file_references_need_the_dependency() {
    // With the dependency listed, every place a Step may reference Service.*
    // (stepEnvironments variables/let, script let, embedded files) is valid.
    let t = job(
        "",
        &format!(
            "{}{}{}{}",
            svc("ByEnvVar", &[], ""),
            svc("ByEnvLet", &[], ""),
            svc("ByScriptLet", &[], ""),
            svc("ByFile", &[], "")
        ),
        &format!(
            "{}{}{}",
            "  - name: Env\n    dependencies: [{ service: \"ByEnvVar\" }, { service: \"ByEnvLet\" }]\n    stepEnvironments:\n      - name: E\n        variables: { P: \"{{ Service.ByEnvVar.main.port }}\" }\n      - name: F\n        script:\n          let: [\"u = Service.ByEnvLet.main.connectAddress\"]\n          actions:\n            onEnter: { command: echo, args: [\"{{ u }}\"] }\n    script:\n      actions:\n        onRun: { command: run, args: [x] }\n",
            "  - name: Let\n    dependencies: [{ service: \"ByScriptLet\" }]\n    script:\n      let: [\"p = Service.ByScriptLet.main.port\"]\n      actions:\n        onRun: { command: run, args: [\"{{ p }}\"] }\n",
            "  - name: File\n    dependencies: [{ service: \"ByFile\" }]\n    script:\n      actions:\n        onRun: { command: run, args: [\"{{ Task.File.F }}\"] }\n      embeddedFiles:\n        - name: F\n          type: TEXT\n          data: \"{{ Service.ByFile.main.connectAddress }}\"\n",
        ),
    );
    let jt = decode(&t);
    assert_eq!(scope_of(&jt, "ByEnvVar"), ServiceScope::steps(["Env"]));
    assert_eq!(scope_of(&jt, "ByEnvLet"), ServiceScope::steps(["Env"]));
    assert_eq!(scope_of(&jt, "ByScriptLet"), ServiceScope::steps(["Let"]));
    assert_eq!(scope_of(&jt, "ByFile"), ServiceScope::steps(["File"]));
}

#[test]
fn two_listing_steps_are_both_in_scope() {
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}{}",
            step("A", &["service:X"], r#"["{{ Service.X.main.port }}"]"#),
            step("B", &[], "[b]"),
            step(
                "C",
                &["service:X"],
                r#"["{{ Service.X.main.connectAddress }}"]"#
            )
        ),
    );
    let jt = decode(&t);
    let scopes = compute_service_scopes(&jt).unwrap();
    let x = scopes.get("X").unwrap();
    assert_eq!(x.scope, ServiceScope::steps(["A", "C"]));
    assert_eq!(x.scope.to_string(), "Steps A, C");
    assert_eq!(x.dependent_steps, vec!["A".to_string(), "C".to_string()]);
    let job = create_ok(&t);
    let json = serde_json::to_value(&job.services.as_ref().unwrap()[0]).unwrap();
    assert_eq!(
        json["scope"],
        serde_json::json!({"kind": "steps", "steps": ["A", "C"]})
    );
}

#[test]
fn own_references_need_no_dependency_and_are_not_edges() {
    // The Service's own bindAddress / port references are always visible.
    let t = job(
        "",
        &svc(
            "X",
            &[],
            r#"BIND: "{{ Service.X.main.bindAddress }}", PORT: "{{ Service.X.main.port }}""#,
        ),
        &step("A", &["service:X"], "[a]"),
    );
    let jt = decode(&t);
    let scopes = compute_service_scopes(&jt).unwrap();
    assert!(scopes.get("X").unwrap().depends_on_services.is_empty());
    assert_eq!(scopes.get("X").unwrap().scope, ServiceScope::steps(["A"]));
    assert!(create_ok(&t).services.unwrap()[0]
        .depends_on_services()
        .next()
        .is_none());
}

// ════════════════════════════════════════════════════════════════════
// Visibility — a reference without the dependency is rejected
// ════════════════════════════════════════════════════════════════════

#[test]
fn step_script_reference_without_dependency_is_rejected() {
    let t = job(
        "",
        &svc("Cache", &[], ""),
        &format!(
            "{}{}",
            step("Render", &[], r#"["{{ Service.Cache.main.port }}"]"#),
            step("Use", &["service:Cache"], "[u]")
        ),
    );
    let err = job_err(&t);
    assert!(err.starts_with(JOB_ERR), "{err}");
    assert!(
        err.contains(
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse interpolation expression at ["
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "Step 'Render' references Service.Cache.main.port but does not list service: Cache in dependencies."
        ),
        "{err}"
    );
    assert!(!err.contains("Undefined variable"), "{err}");
}

#[test]
fn step_environment_reference_without_dependency_is_rejected() {
    let t = job(
        "",
        &svc("Cache", &[], ""),
        &format!(
            "{}{}",
            "  - name: Render\n    stepEnvironments:\n      - name: Tools\n        variables: { P: \"{{ Service.Cache.main.port }}\" }\n    script:\n      actions:\n        onRun: { command: run }\n",
            step("Use", &["service:Cache"], "[u]")
        ),
    );
    let err = job_err(&t);
    assert!(err.starts_with(JOB_ERR), "{err}");
    assert!(
        err.contains(
            "steps[0] -> stepEnvironments[0] -> variables -> P:\n\tFailed to parse interpolation expression at ["
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "Step 'Render' references Service.Cache.main.port in stepEnvironments 'Tools' but does not list service: Cache in dependencies."
        ),
        "{err}"
    );
}

#[test]
fn service_reference_without_dependency_is_rejected() {
    let t = job(
        "",
        &format!(
            "{}{}",
            svc("Front", &[], r#"UP: "{{ Service.Back.main.port }}""#),
            svc("Back", &[], "")
        ),
        &step("S", &["service:Front", "service:Back"], "[s]"),
    );
    let err = job_err(&t);
    assert!(err.starts_with(JOB_ERR), "{err}");
    assert!(
        err.contains(
            "services[0] -> variables -> UP:\n\tFailed to parse interpolation expression at ["
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "Service 'Front' references Service.Back.main.port but does not list service: Back in dependencies."
        ),
        "{err}"
    );
}

// ════════════════════════════════════════════════════════════════════
// §9.1 rule 3 — a Job Environment reference puts every Step in scope
// ════════════════════════════════════════════════════════════════════

#[test]
fn job_environment_dependency_puts_every_step_in_scope() {
    let t = job(
        CLIENT_JOB_ENV,
        &svc("X", &["decline:Client"], ""),
        &format!(
            "{}{}",
            step("A", &["service:X"], r#"["{{ Service.X.main.port }}"]"#),
            step("B", &[], "[b]")
        ),
    );
    let jt = decode(&t);
    let scopes = compute_service_scopes(&jt).unwrap();
    let x = scopes.get("X").unwrap();
    assert_eq!(x.scope, ServiceScope::AllSteps);
    assert!(x.scope.is_all_steps());
    assert!(x.scope.contains("B"));
    assert_eq!(x.scope.step_names(), None);
    assert_eq!(x.scope.to_string(), "every Step");
    assert!(x.listed_by_job_environment);
    assert!(!x.is_unused());
    // The Step's dependency is still recorded.
    assert_eq!(x.dependent_steps, vec!["A".to_string()]);

    let job = create_ok(&t);
    let svc = &job.services.as_ref().unwrap()[0];
    assert_eq!(svc.scope, ServiceScope::AllSteps);
    let json = serde_json::to_value(svc).unwrap();
    assert_eq!(json["scope"], serde_json::json!({"kind": "allSteps"}));
    let back: job::Service = serde_json::from_value(json).unwrap();
    assert_eq!(&back, svc);
}

#[test]
fn job_environment_dependency_alone_keeps_the_service_used() {
    // No Step lists the Service and nothing references it; the Job
    // Environment's dependency suffices (an opaque consumer).
    let t = job(
        OPAQUE_JOB_ENV,
        &svc("X", &["decline:Client"], ""),
        &step("A", &[], "[a]"),
    );
    let jt = decode(&t);
    let scopes = compute_service_scopes(&jt).unwrap();
    let x = scopes.get("X").unwrap();
    assert_eq!(x.scope, ServiceScope::AllSteps);
    assert!(x.dependent_steps.is_empty());
    assert!(x.listed_by_job_environment);
    let env = &jt.job_environments.as_ref().unwrap()[0];
    assert!(env.depends_on_service());
    assert!(!env.references_service());
    assert_eq!(env.listed_services().collect::<Vec<_>>(), vec!["X"]);
    // The dependency is carried into the Job and serialized as written.
    let job = create_ok(&t);
    let env = &job.job_environments.as_ref().unwrap()[0];
    assert_eq!(env.depends_on_services().collect::<Vec<_>>(), vec!["X"]);
    assert!(env.depends_on_service("X"));
    assert!(!env.depends_on_service("Other"));
    assert_eq!(
        job.services.as_ref().unwrap()[0].scope,
        ServiceScope::AllSteps
    );
    let json = serde_json::to_value(env).unwrap();
    assert_eq!(json["dependencies"], serde_json::json!([{"service": "X"}]));
    let back: job::Environment = serde_json::from_value(json).unwrap();
    assert_eq!(&back, env);
}

#[test]
fn job_environment_without_dependencies_serializes_none() {
    let t = job(
        "jobEnvironments:\n  - name: Plain\n    variables: { K: v }\n",
        &svc("X", &[], ""),
        &step("A", &["service:X"], "[a]"),
    );
    let job = create_ok(&t);
    let env = &job.job_environments.as_ref().unwrap()[0];
    assert!(env.dependencies.is_none());
    assert_eq!(env.depends_on_services().count(), 0);
    let json = serde_json::to_value(env).unwrap();
    assert!(json.get("dependencies").is_none(), "{json}");
    let back: job::Environment = serde_json::from_value(json).unwrap();
    assert_eq!(&back, env);
}

#[test]
fn job_environment_reference_without_a_dependency_is_rejected() {
    // §9 scope rule 4: the reference is not taken as a
    // dependency, and the Service is not placed in a Job-wide scope by it.
    // Step A keeps X used so the one error is the reference's.
    let t = job(
        STRAY_JOB_ENV,
        &svc("X", &[], ""),
        &step("A", &["service:X"], "[a]"),
    );
    let err = job_err(&t);
    assert!(err.starts_with(JOB_ERR), "{err}");
    assert!(
        err.contains(
            "jobEnvironments[0] -> variables -> H:\n\tFailed to parse interpolation expression at ["
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "Environment 'Client' references Service.X.main.connectAddress but does not list \
             service: X in dependencies."
        ),
        "{err}"
    );
    assert!(err.contains("\n  Service.X.main.connectAddress\n"), "{err}");
}

#[test]
fn job_environment_reference_without_a_dependency_leaves_the_service_unused() {
    // The stray reference is reported, and so is the Service it failed to
    // put in scope.
    let t = job(STRAY_JOB_ENV, &svc("X", &[], ""), &step("A", &[], "[a]"));
    let err = job_err(&t);
    assert!(
        err.starts_with("Model validation error: 2 validation errors for JobTemplate\n"),
        "{err}"
    );
    assert!(
        err.contains(
            "Environment 'Client' references Service.X.main.connectAddress but does not list \
             service: X in dependencies."
        ),
        "{err}"
    );
    assert!(
        err.contains(&format!("services[0]:\n\t{}", unused_message("X"))),
        "{err}"
    );
}

#[test]
fn job_environment_reference_in_script_without_a_dependency_is_rejected() {
    // Actions, embedded files and `let` are sites too.
    let t = job(
        "jobEnvironments:\n  - name: Client\n    script:\n      let: [\"p = Service.X.main.port + 1\"]\n      actions:\n        onEnter: { command: echo, args: [\"{{ Env.File.F }}\", \"{{ p }}\"] }\n      embeddedFiles:\n        - { name: F, type: TEXT, data: \"{{ Service.X.main.connectAddress }}\" }\n",
        &svc("X", &[], ""),
        &step("A", &["service:X"], "[a]"),
    );
    let err = job_err(&t);
    assert!(
        err.starts_with("Model validation error: 2 validation errors for JobTemplate\n"),
        "{err}"
    );
    assert!(
        err.contains(
            "jobEnvironments[0] -> script -> let[0]:\n\tInvalid expression in let binding 'p': \
             Environment 'Client' references Service.X.main.port but does not list service: X in \
             dependencies."
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "jobEnvironments[0] -> script -> embeddedFiles[0] -> data:\n\tFailed to parse \
             interpolation expression at ["
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "Environment 'Client' references Service.X.main.connectAddress but does not list \
             service: X in dependencies."
        ),
        "{err}"
    );
}

#[test]
fn job_environment_sees_only_the_services_it_lists() {
    // Listing X does not open Z (§9 scope rule 4); the message names the
    // missing entry for Z, and X resolves. X declines Client, which lists it.
    let t = job(
        "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"X\" }]\n    variables: { H: \"{{ Service.X.main.port }}\", Z: \"{{ Service.Z.main.port }}\" }\n",
        &format!("{}{}", svc("X", &["decline:Client"], ""), svc("Z", &[], "")),
        &step("A", &["service:Z"], "[a]"),
    );
    let err = job_err(&t);
    assert!(err.starts_with(JOB_ERR), "{err}");
    assert!(
        err.contains("jobEnvironments[0] -> variables -> Z:\n\t"),
        "{err}"
    );
    assert!(
        err.contains(
            "Environment 'Client' references Service.Z.main.port but does not list service: Z \
             in dependencies."
        ),
        "{err}"
    );
}

#[test]
fn service_listed_by_a_job_environment_listed_service_has_every_step() {
    // Rule 3 then rule 2. (Not named `Y`: YAML reads a bare `Y` as a boolean.)
    // Client is ON_REQUEST, requested by the one Step: were it ALWAYS, X's
    // Sessions would enter it and wait for Up, which lists X (§3.2
    // constraint 12).
    let t = job(
        "jobEnvironments:\n  - name: Client\n    activation: ON_REQUEST\n    dependencies: [{ service: \"Up\" }]\n    variables: { H: \"{{ Service.Up.main.connectAddress }}\" }\n",
        &format!(
            "{}{}",
            svc("X", &[], ""),
            svc("Up", &["service:X"], r#"UP: "{{ Service.X.main.port }}""#)
        ),
        &step("A", &[], "[a]").replace(
            "  - name: A\n",
            "  - name: A\n    dependencies: [{ environment: Client }]\n",
        ),
    );
    let jt = decode(&t);
    let scopes = compute_service_scopes(&jt).unwrap();
    assert!(scopes.get("Up").unwrap().listed_by_job_environment);
    assert!(!scopes.get("X").unwrap().listed_by_job_environment);
    assert_eq!(scopes.get("X").unwrap().scope, ServiceScope::AllSteps);
    assert_eq!(
        scopes.get("X").unwrap().dependent_services,
        vec!["Up".to_string()]
    );
}

// ════════════════════════════════════════════════════════════════════
// §9.1 rule 4 — an unused Service is rejected
// ════════════════════════════════════════════════════════════════════

/// §9.1 rule 4's message when nothing lists the Service.
fn unused_message(name: &str) -> String {
    format!("Service '{name}' is unused: no Step, Service, or Job Environment lists it.")
}

/// §9.1 rule 4's message when only another — unused — Service lists it.
fn unused_chain_message(name: &str, lister: &str) -> String {
    format!(
        "Service '{name}' is unused: no Step is in its scope (Service '{lister}' lists it, but \
         no Step is in {lister}'s scope either)."
    )
}

#[test]
fn unused_service_is_rejected() {
    let t = job(
        "",
        &format!("{}{}", svc("X", &[], ""), svc("Cache", &[], "")),
        &step("A", &["service:X"], "[a]"),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}services[1]:\n\t{}", unused_message("Cache"))
    );
}

#[test]
fn computed_scope_of_an_unused_service_is_empty() {
    // compute_service_scopes reports what validation then rejects.
    let mut jt = decode(&job(
        "",
        &svc("X", &[], ""),
        &step("A", &["service:X"], "[a]"),
    ));
    jt.steps[0].dependencies = None;
    let scopes = compute_service_scopes(&jt).unwrap();
    let x = scopes.get("X").unwrap();
    assert!(x.is_unused());
    assert_eq!(x.scope, ServiceScope::steps(Vec::<String>::new()));
    assert_eq!(x.scope.to_string(), "no Step");
}

#[test]
fn service_listed_only_by_an_unused_service_is_unused_too() {
    let t = job(
        "",
        &format!(
            "{}{}{}",
            svc("Used", &[], ""),
            svc("Sidecar", &["service:Back"], ""),
            svc("Back", &[], "")
        ),
        &step("A", &["service:Used"], "[a]"),
    );
    let err = job_err(&t);
    assert!(
        err.starts_with("Model validation error: 2 validation errors for JobTemplate\n"),
        "{err}"
    );
    assert!(
        err.contains(&format!("services[1]:\n\t{}", unused_message("Sidecar"))),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "services[2]:\n\t{}",
            unused_chain_message("Back", "Sidecar")
        )),
        "{err}"
    );
}

/// A Service listed by two unused Services names both.
#[test]
fn service_listed_only_by_two_unused_services_names_both() {
    let t = job(
        "",
        &format!(
            "{}{}{}{}",
            svc("Used", &[], ""),
            svc("Side", &["service:Back"], ""),
            svc("Car", &["service:Back"], ""),
            svc("Back", &[], "")
        ),
        &step("A", &["service:Used"], "[a]"),
    );
    let err = job_err(&t);
    assert!(
        err.starts_with("Model validation error: 3 validation errors for JobTemplate\n"),
        "{err}"
    );
    assert!(
        err.contains(
            "services[3]:\n\tService 'Back' is unused: no Step is in its scope (Services 'Side' \
             and 'Car' list it, but no Step is in their scope either)."
        ),
        "{err}"
    );
}

// ════════════════════════════════════════════════════════════════════
// §9.1 rule 2 — Service-to-Service dependencies, transitively
// ════════════════════════════════════════════════════════════════════

/// `Front` (listed by Step A) lists `Mid`, which lists `Back`; Step B lists
/// `Mid` directly. List order is the reverse of the dependency order.
const CHAIN: &str = "specificationVersion: \"jobtemplate-2023-09\"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: Chain
services:
  - name: Back
    ports: [{ name: main }]
    script: { actions: { onRun: { command: back } } }
  - name: Front
    dependencies: [{ service: \"Mid\" }]
    ports: [{ name: main }]
    variables: { UP: \"{{ Service.Mid.main.connectAddress }}\" }
    script: { actions: { onRun: { command: front } } }
  - name: Mid
    dependencies: [{ service: \"Back\" }]
    ports: [{ name: main }]
    variables: { UP: \"{{ Service.Back.main.port }}\" }
    script: { actions: { onRun: { command: mid } } }
steps:
  - name: A
    dependencies: [{ service: \"Front\" }]
    script: { actions: { onRun: { command: a, args: [\"{{ Service.Front.main.port }}\"] } } }
  - name: B
    dependencies: [{ service: \"Mid\" }]
    script: { actions: { onRun: { command: b, args: [\"{{ Service.Mid.main.port }}\"] } } }
  - name: C
    script: { actions: { onRun: { command: c } } }
";

#[test]
fn listed_service_scope_contains_the_listing_services_transitively() {
    let jt = decode(CHAIN);
    let scopes = compute_service_scopes(&jt).unwrap();
    let front = scopes.get("Front").unwrap();
    let mid = scopes.get("Mid").unwrap();
    let back = scopes.get("Back").unwrap();
    assert_eq!(front.scope, ServiceScope::steps(["A"]));
    // scope(Mid) ⊇ scope(Front) ∪ {B}.
    assert_eq!(mid.scope, ServiceScope::steps(["A", "B"]));
    // scope(Back) ⊇ scope(Mid), though no Step lists Back directly.
    assert_eq!(back.scope, ServiceScope::steps(["A", "B"]));
    assert!(back.dependent_steps.is_empty());
    assert_eq!(back.dependent_services, vec!["Mid".to_string()]);
    assert_eq!(mid.dependent_services, vec!["Front".to_string()]);
    assert_eq!(mid.dependent_steps, vec!["B".to_string()]);
    assert!(front.dependent_services.is_empty());
    assert_eq!(front.dependent_steps, vec!["A".to_string()]);
    // depends_on_services are the direct edges only.
    assert_eq!(
        front.depends_on_services.iter().collect::<Vec<_>>(),
        ["Mid"]
    );
    assert_eq!(mid.depends_on_services.iter().collect::<Vec<_>>(), ["Back"]);
    assert!(back.depends_on_services.is_empty());
    assert!(front.depends_on_steps.is_empty());

    let job = create_ok(CHAIN);
    let services = job.services.as_ref().unwrap();
    let by_name = |n: &str| services.iter().find(|s| s.name == n).unwrap();
    assert_eq!(
        by_name("Front").depends_on_services().collect::<Vec<_>>(),
        vec!["Mid"]
    );
    assert!(by_name("Front").depends_on_service("Mid"));
    assert!(!by_name("Front").depends_on_service("Back"));
    assert_eq!(
        by_name("Mid").depends_on_services().collect::<Vec<_>>(),
        vec!["Back"]
    );
    assert!(by_name("Back").depends_on_services().next().is_none());
    assert_eq!(by_name("Back").scope, ServiceScope::steps(["A", "B"]));
    let json = serde_json::to_value(by_name("Front")).unwrap();
    assert!(json.get("references").is_none(), "{json}");
    assert_eq!(
        json["dependencies"],
        serde_json::json!([{ "service": "Mid" }])
    );
    assert!(serde_json::to_value(by_name("Back"))
        .unwrap()
        .get("dependencies")
        .is_none());
}

#[test]
fn a_diamond_is_not_a_cycle() {
    // Top lists Left and Right, both of which list Bottom.
    let t = job(
        "",
        &format!(
            "{}{}{}{}",
            svc("Top", &["service:Left", "service:Right"], ""),
            svc("Left", &["service:Bottom"], ""),
            svc("Right", &["service:Bottom"], ""),
            svc("Bottom", &[], "")
        ),
        &step("S", &["service:Top"], "[s]"),
    );
    let jt = decode(&t);
    let scopes = compute_service_scopes(&jt).unwrap();
    assert_eq!(
        scopes
            .get("Top")
            .unwrap()
            .depends_on_services
            .iter()
            .collect::<Vec<_>>(),
        ["Left", "Right"]
    );
    assert_eq!(
        scopes.get("Bottom").unwrap().dependent_services,
        vec!["Left".to_string(), "Right".to_string()]
    );
    for name in ["Top", "Left", "Right", "Bottom"] {
        assert_eq!(
            scopes.get(name).unwrap().scope,
            ServiceScope::steps(["S"]),
            "{name}"
        );
    }
}

// ════════════════════════════════════════════════════════════════════
// Combined graph acyclicity (§3.2 constraint 12, §9.9)
// ════════════════════════════════════════════════════════════════════

#[test]
fn step_service_step_cycle_is_rejected() {
    let t = job(
        "",
        &svc("Indexer", &["Use"], ""),
        &step("Use", &["service:Indexer"], "[u]"),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Step Use -> Service Indexer -> Step Use."
        )
    );
}

#[test]
fn service_service_cycle_is_rejected() {
    let t = job(
        "",
        &format!(
            "{}{}",
            svc("A", &["service:B"], ""),
            svc("B", &["service:A"], "")
        ),
        &step("S", &["service:A"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}JobTemplate: dependencies contain a cycle: Service A -> Service B -> Service A.")
    );
}

#[test]
fn three_service_cycle_is_rejected() {
    let t = job(
        "",
        &format!(
            "{}{}{}",
            svc("A", &["service:B"], ""),
            svc("B", &["service:C"], ""),
            svc("C", &["service:A"], "")
        ),
        &step("S", &["service:A"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Service A -> Service B -> Service C -> Service A."
        )
    );
}

#[test]
fn step_cycle_under_service_uses_the_combined_message() {
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("A", &["B", "service:X"], "[a]"),
            step("B", &["A"], "[b]")
        ),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}JobTemplate: dependencies contain a cycle: Step A -> Step B -> Step A.")
    );
}

#[test]
fn service_depending_on_a_step_in_its_scope_is_a_cycle() {
    // Render lists service:X and X lists Render.
    let t = job(
        "",
        &svc("X", &["Render"], ""),
        &format!(
            "{}{}",
            step("Prep", &[], "[p]"),
            step("Render", &["Prep", "service:X"], "[r]")
        ),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Step Render -> Service X -> Step Render."
        )
    );
}

#[test]
fn service_depending_on_a_step_in_its_transitive_scope_is_a_cycle() {
    // Render lists Up; Up lists X; X lists Render.
    let t = job(
        "",
        &format!(
            "{}{}",
            svc("X", &["Render"], ""),
            svc("Up", &["service:X"], "")
        ),
        &step("Render", &["service:Up"], "[r]"),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Step Render -> Service Up -> Service X -> Step Render."
        )
    );
}

#[test]
fn cycle_in_an_environment_template_is_rejected() {
    let t = env_template(&format!(
        "{}{}",
        svc("A", &["service:B"], ""),
        svc("B", &["service:A"], "")
    ));
    assert_eq!(
        env_err(&t),
        format!(
            "{ENV_ERR}services:\n\tdependencies contain a cycle: Service A -> Service B -> Service A."
        )
    );
}

// ════════════════════════════════════════════════════════════════════
// §9 item 4 — <Service>.dependencies lists Steps and Services
// ════════════════════════════════════════════════════════════════════

#[test]
fn service_dependencies_on_steps_and_services_are_carried_into_the_job() {
    let t = job(
        "",
        &format!(
            "{}{}",
            svc(
                "X",
                &["Prep", "service:Db"],
                r#"DB: "{{ Service.Db.main.port }}""#
            ),
            svc("Db", &[], "")
        ),
        &format!(
            "{}{}",
            step("Prep", &[], "[p]"),
            step(
                "Render",
                &["Prep", "service:X"],
                r#"["{{ Service.X.main.port }}"]"#
            )
        ),
    );
    let jt = decode(&t);
    let deps = jt.services.as_ref().unwrap()[0]
        .dependencies
        .as_ref()
        .unwrap();
    assert_eq!(deps.len(), 2);
    assert_eq!(deps[0].step(), Some("Prep"));
    assert_eq!(deps[1].service(), Some("Db"));
    let scopes = compute_service_scopes(&jt).unwrap();
    let x = scopes.get("X").unwrap();
    assert_eq!(x.scope, ServiceScope::steps(["Render"]));
    assert_eq!(x.depends_on_steps, vec!["Prep".to_string()]);
    assert_eq!(x.depends_on_services.iter().collect::<Vec<_>>(), ["Db"]);
    let db = scopes.get("Db").unwrap();
    assert_eq!(db.scope, ServiceScope::steps(["Render"]));
    assert_eq!(db.dependent_services, vec!["X".to_string()]);

    let job = create_ok(&t);
    let svc = &job.services.as_ref().unwrap()[0];
    assert_eq!(svc.scope, ServiceScope::steps(["Render"]));
    assert_eq!(svc.depends_on_steps().collect::<Vec<_>>(), vec!["Prep"]);
    assert_eq!(svc.depends_on_services().collect::<Vec<_>>(), vec!["Db"]);
    let json = serde_json::to_value(svc).unwrap();
    assert_eq!(
        json["dependencies"],
        serde_json::json!([{ "dependsOn": "Prep" }, { "service": "Db" }])
    );
    let back: job::Service = serde_json::from_value(json).unwrap();
    assert_eq!(&back, svc);
}

#[test]
fn dependencies_must_not_be_empty() {
    let t = job(
        "",
        &svc("X", &[], "").replace("    ports:", "    dependencies: []\n    ports:"),
        &step("S", &["service:X"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}services[0] -> dependencies:\n\tmust not be empty.")
    );
}

#[test]
fn service_dependency_on_an_unknown_step_is_rejected() {
    let t = job(
        "",
        &svc("X", &["Prep", "Nope"], ""),
        &format!(
            "{}{}",
            step("Prep", &[], "[p]"),
            step("S", &["service:X"], "[s]")
        ),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}services[0] -> dependencies[1]:\n\tdependency 'Nope' not found.")
    );
}

fn unknown_service_message() -> &'static str {
    "dependency 'service: Nope' not found: no Service of that name in services or externalServices."
}

// ── The wrong-key hint (Template Schemas §3.2) ───────────────────────────────

/// A Step's `dependsOn` that names no Step but names a declared Service:
/// the author wrote the Step key for a Service. The hint gives the
/// `service` key; the Step's reference and the Service's scope errors
/// are still reported after it.
#[test]
fn step_dependency_with_the_step_key_for_a_service_gets_a_hint() {
    let t = job(
        "",
        &svc("X", &[], ""),
        &step("S", &["X"], "[\"{{ Service.X.main.port }}\"]"),
    );
    let err = job_err(&t);
    assert!(
        err.starts_with("Model validation error: 3 validation errors for JobTemplate\n"),
        "{err}"
    );
    assert!(
        err.contains(
            "steps[0] -> dependencies[0]:\n\tdependency 'X' names no Step; did you mean \
             'service: X'?"
        ),
        "{err}"
    );
    assert!(
        err.contains(
            "Step 'S' references Service.X.main.port but does not list service: X in \
             dependencies."
        ),
        "{err}"
    );
    assert!(
        err.contains(&format!("services[0]:\n\t{}", unused_message("X"))),
        "{err}"
    );
}

/// The hint names a required Service too.
#[test]
fn step_dependency_with_the_step_key_hints_at_a_required_service() {
    // `T` lists `service: Cache` correctly so that the entry is used; the
    // subject is `S`'s `dependsOn: Cache`.
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("S", &["service:X", "Cache"], "[s]"),
            step("T", &["service:Cache"], "[t]")
        ),
    )
    .replace(
        "services:\n",
        "externalServices:\n  - name: Cache\n    ports: [{ name: main }]\nservices:\n",
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}steps[0] -> dependencies[1]:\n\tdependency 'Cache' names no Step; did you \
             mean 'service: Cache'?"
        )
    );
}

/// No hint when no Service matches: a plain typo is a plain `not found`.
#[test]
fn step_dependency_on_an_unknown_name_gets_no_hint() {
    let t = job(
        "",
        &svc("X", &[], ""),
        &step("S", &["service:X", "Y"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}steps[0] -> dependencies[1]:\n\tdependency 'Y' not found.")
    );
}

/// A Service's `dependsOn` gets the same hint; a `service` entry naming a
/// Step gets the mirror.
#[test]
fn service_dependency_with_the_wrong_key_gets_a_hint() {
    // `Back`, listed by nothing that counts, is unused beside the hint.
    let t = job(
        "",
        &format!("{}{}", svc("X", &["Back"], ""), svc("Back", &[], "")),
        &step("S", &["service:X"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "Model validation error: 2 validation errors for JobTemplate\n\
             services[0] -> dependencies[0]:\n\tdependency 'Back' names no Step; did you mean \
             'service: Back'?\nservices[1]:\n\t{}",
            unused_message("Back")
        )
    );
    let t = job(
        "",
        &svc("X", &["service:Prep"], ""),
        &format!(
            "{}{}",
            step("Prep", &[], "[p]"),
            step("S", &["service:X"], "[s]")
        ),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}services[0] -> dependencies[0]:\n\tdependency 'Prep' names no Service; did \
             you mean 'dependsOn: Prep'?"
        )
    );
}

/// In an Environment Template a Service's dependency has only the
/// `service` key; a `dependsOn` naming a Service of the document is hinted
/// at too.
#[test]
fn env_template_service_dependency_with_the_step_key_gets_a_hint() {
    let t = env_template(&format!(
        "{}{}",
        svc("X", &["Back"], ""),
        svc("Back", &[], "")
    ));
    assert_eq!(
        env_err(&t),
        format!(
            "{ENV_ERR}services[0] -> dependencies[0]:\n\tdependency 'dependsOn: Back' names a \
             Step, but an Environment Template has no Steps; a Service here may depend only on a \
             Service of the same document, as 'service: <name>'; did you mean 'service: Back'?"
        )
    );
}

#[test]
fn step_dependency_on_an_unknown_service_is_rejected() {
    let t = job(
        "",
        &svc("X", &[], ""),
        &step("S", &["service:X", "service:Nope"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}steps[0] -> dependencies[1]:\n\t{}",
            unknown_service_message()
        )
    );
}

#[test]
fn service_dependency_on_an_unknown_service_is_rejected() {
    let t = job(
        "",
        &svc("X", &["service:Nope"], ""),
        &step("S", &["service:X"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}services[0] -> dependencies[0]:\n\t{}",
            unknown_service_message()
        )
    );
}

#[test]
fn duplicate_service_dependency_is_rejected() {
    let t = job(
        "",
        &svc("X", &[], ""),
        &step("S", &["service:X", "service:X"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}steps[0] -> dependencies[1]:\n\tduplicate dependency 'service: X'.")
    );
}

#[test]
fn service_self_dependency_is_rejected() {
    let t = job(
        "",
        &svc("X", &["service:X"], ""),
        &step("S", &["service:X"], "[s]"),
    );
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}services[0] -> dependencies[0]:\n\tcannot depend on itself.")
    );
}

#[test]
fn job_environment_listed_service_listing_a_step_is_a_cycle() {
    // §3.2 constraint 12: Client lists X, so every Step gains an edge to X;
    // X listing Step Prep closes a cycle, which names the Job Environment.
    // X declines Client, so that X -> X is not a cycle too.
    let t = job(
        OPAQUE_JOB_ENV,
        &svc("X", &["Prep", "decline:Client"], ""),
        &format!("{}{}", step("Prep", &[], "[p]"), step("S", &[], "[s]")),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Step Prep -> Service X -> Step \
             Prep (the Sessions of Step Prep enter Job Environment 'Client', which lists Service \
             'X', so Step Prep depends on it; Template Schemas §3.2 constraint 12)."
        )
    );
    // The transitive variant: Client lists Front, Front lists X, X lists
    // Prep.
    let t = job(
        "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"Front\" }]\n    variables: { H: h }\n",
        &format!(
            "{}{}",
            svc("Front", &["service:X", "decline:Client"], ""),
            svc("X", &["Prep", "decline:Client"], "")
        ),
        &format!("{}{}", step("Prep", &[], "[p]"), step("S", &[], "[s]")),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Step Prep -> Service Front -> \
             Service X -> Step Prep (the Sessions of Step Prep enter Job Environment 'Client', \
             which lists Service 'Front', so Step Prep depends on it; Template Schemas §3.2 \
             constraint 12)."
        )
    );
}

#[test]
fn job_environment_scope_edges_join_the_one_graph() {
    // A Job Environment listing a Service that lists a Service is fine (the
    // scope edges run Step -> Service and the Services depend on no Step;
    // both Services decline Client, which lists them), and the cycle
    // detector reports a Service-only cycle as such.
    let t = job(
        "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"Front\" }, { service: \"Back\" }]\n    variables: { H: h }\n",
        &format!(
            "{}{}",
            svc("Front", &["service:Back", "decline:Client"], ""),
            svc("Back", &["decline:Client"], "")
        ),
        &step("A", &[], "[a]"),
    );
    let jt = decode(&t);
    let scopes = compute_service_scopes(&jt).unwrap();
    assert_eq!(scopes.scope_of("Front"), ServiceScope::AllSteps);
    assert_eq!(scopes.scope_of("Back"), ServiceScope::AllSteps);
    assert!(scopes.get("Back").unwrap().listed_by_job_environment);
    let cyclic = t.replace(
        "  - name: Back\n    dependencies: [",
        "  - name: Back\n    dependencies: [{ service: \"Front\" }, ",
    );
    assert_eq!(
        job_err(&cyclic),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Service Front -> Service Back -> \
             Service Front."
        )
    );
}

// ════════════════════════════════════════════════════════════════════
// Required Services (externalServices)
// ════════════════════════════════════════════════════════════════════

const REQUIRED: &str = "specificationVersion: \"jobtemplate-2023-09\"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: Required
externalServices:
  - name: R
    ports: [{ name: main }]
services:
  - name: X
    dependencies: [{ service: \"R\" }]
    ports: [{ name: main }]
    variables: { R: \"{{ Service.R.main.port }}\" }
    script: { actions: { onRun: { command: serve } } }
jobEnvironments:
  - name: RClient
    dependencies: [{ service: \"R\" }]
    variables: { R: \"{{ Service.R.main.connectAddress }}\" }
steps:
  - name: A
    dependencies: [{ service: \"R\" }, { service: \"X\" }]
    script: { actions: { onRun: { command: a, args: [\"{{ Service.R.main.port }}\"] } } }
  - name: B
    dependencies: [{ service: \"R\" }]
    script: { actions: { onRun: { command: b, args: [\"{{ Service.R.main.connectAddress }}\"] } } }
";

#[test]
fn depending_on_a_required_service_is_valid_and_scopes_the_matched_service() {
    let jt = decode(REQUIRED);
    let scopes = compute_service_scopes(&jt).unwrap();
    // R is external: no computed entry among the inline Services. The scope
    // its entry confers on the attached Service it is matched to follows
    // §9.1 over this template: a Job Environment lists it, so every Step.
    assert!(scopes.get("R").is_none());
    assert_eq!(
        scopes.required_service_scopes().get("R"),
        Some(&ServiceScope::AllSteps)
    );
    let x = scopes.get("X").unwrap();
    assert_eq!(x.scope, ServiceScope::steps(["A"]));
    // A required Service is not an edge among the inline Services.
    assert!(x.depends_on_services.is_empty());
    let env = &jt.job_environments.as_ref().unwrap()[0];
    assert_eq!(env.listed_services().collect::<Vec<_>>(), vec!["R"]);

    // Job creation matches R to an attached Service (Template Schemas §1.2.2
    // item 2), which every Step's Sessions reach through `RClient`.
    let provider = decode_environment_template(
        yaml_val(
            "specificationVersion: \"environment-2023-09\"
extensions: [SERVICE, ENV_PARAMS, EXPR]
services:
  - name: R
    ports: [{ name: main }]
    healthCheck: { type: STDOUT }
    script: { actions: { onRun: { command: serve } } }
",
        ),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .expect("environment template should validate");
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let attached = [AttachedEnvironmentTemplate::new(&provider)];
    let processed = openjd_model::preprocess_job_parameters(
        &jt,
        &JobParameterInputValues::default(),
        &attached,
        &openjd_model::PathParameterOptions::new(dir, dir),
    )
    .unwrap();
    let job = create_job(&jt, &attached, &processed, &jt.default_validation_context()).unwrap();
    let services = job.services.as_ref().unwrap();
    assert_eq!(services[0].name, "R");
    assert_eq!(services[0].scope, ServiceScope::AllSteps);
    let svc = &services[1];
    assert_eq!(svc.scope, ServiceScope::steps(["A"]));
    // The job::Service still lists the required Service it waits for.
    assert_eq!(svc.depends_on_services().collect::<Vec<_>>(), vec!["R"]);
}

// ════════════════════════════════════════════════════════════════════
// Environment Templates — `service:` only
// ════════════════════════════════════════════════════════════════════

#[test]
fn environment_template_service_may_list_a_service_of_the_same_document() {
    let t = env_template(&format!(
        "{}{}",
        svc("A", &[], ""),
        svc("B", &["service:A"], r#"UP: "{{ Service.A.main.port }}""#)
    ));
    let et = decode_environment_template(yaml_val(&t), Some(EXTS), &CallerLimits::default())
        .expect("environment template should validate");
    let b = &et.services.as_ref().unwrap()[1];
    assert_eq!(
        b.dependencies.as_ref().unwrap()[0].target(),
        Some(DependencyTarget::Service("A"))
    );
}

#[test]
fn environment_template_service_listing_a_step_is_rejected() {
    let t = env_template(&svc("A", &["Prepare"], ""));
    assert_eq!(
        env_err(&t),
        format!(
            "{ENV_ERR}services[0] -> dependencies[0]:\n\tdependency 'dependsOn: Prepare' names a \
             Step, but an Environment Template has no Steps; a Service here may depend only on a \
             Service of the same document, as 'service: <name>'."
        )
    );
}

#[test]
fn environment_template_unknown_service_dependency_is_rejected() {
    let t = env_template(&svc("A", &["service:Nope"], ""));
    assert_eq!(
        env_err(&t),
        format!(
            "{ENV_ERR}services[0] -> dependencies[0]:\n\tdependency 'service: Nope' not found: no \
             Service of that name in this document's services."
        )
    );
}

// ════════════════════════════════════════════════════════════════════
// §3.2 — one of two keys; `:` is an ordinary character in a Step name
// ════════════════════════════════════════════════════════════════════

#[test]
fn step_name_with_colon_is_accepted_under_service() {
    // No character of a Step name is reserved: `dependsOn` names a Step and
    // `service` a Service, so `Layer: Beauty` is an ordinary Step name.
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("\"Layer: Beauty\"", &[], "[a]"),
            step("Use", &["Layer: Beauty", "service:X"], "[b]"),
        ),
    );
    let job = create_ok(&t);
    assert!(job.service_active());
    let deps = job.steps[1].dependencies.as_ref().unwrap();
    assert_eq!(deps[0].step(), Some("Layer: Beauty"));
    assert_eq!(deps[1].service(), Some("X"));
}

#[test]
fn service_key_without_the_extension_is_gated() {
    // Without SERVICE the `service` key is an unknown field, gated like
    // every other SERVICE property; the Step it names is not consulted.
    let t = "specificationVersion: \"jobtemplate-2023-09\"
name: Gated
steps:
  - name: Prep
    script: { actions: { onRun: { command: prep } } }
  - name: Use
    dependencies: [{ service: Prep }]
    script: { actions: { onRun: { command: use } } }
";
    assert_eq!(
        job_err(t),
        format!(
            "{JOB_ERR}steps[1] -> dependencies[0] -> service:\n\tservice requires the SERVICE \
             extension."
        )
    );
}

#[test]
fn a_dependency_gives_exactly_one_key() {
    // Both keys: rejected at the entry, even though each alone is valid.
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("Prep", &[], "[a]"),
            step("Use", &["service:X"], "[b]"),
        ),
    )
    .replace(
        "dependencies: [{ service: \"X\" }]",
        "dependencies: [{ dependsOn: Prep, service: X }]",
    );
    // A malformed entry is no dependency, so X is unused beside it.
    assert_eq!(
        job_err(&t),
        format!(
            "Model validation error: 2 validation errors for JobTemplate\n\
             steps[1] -> dependencies[0]:\n\tmust have exactly one of 'dependsOn', 'step', \
             'service', or 'environment', not both 'dependsOn' and 'service'.\nservices[0]:\n\t{}",
            unused_message("X")
        )
    );
    // Neither key: rejected at the entry.
    let t = job("", &svc("X", &[], ""), &step("Use", &["service:X"], "[b]")).replace(
        "dependencies: [{ service: \"X\" }]",
        "dependencies: [{ service: X }, {}]",
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}steps[0] -> dependencies[1]:\n\tmust have exactly one of 'dependsOn', \
             'step', 'service', or 'environment'."
        )
    );
    // On a Service's list too.
    let t = job(
        "",
        &svc("X", &["Prep"], ""),
        &format!(
            "{}{}",
            step("Prep", &[], "[a]"),
            step("Use", &["service:X"], "[b]"),
        ),
    )
    .replace(
        "dependencies: [{ dependsOn: \"Prep\" }]",
        "dependencies: [{ dependsOn: Prep, service: Prep }]",
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}services[0] -> dependencies[0]:\n\tmust have exactly one of 'dependsOn', \
             'step', 'service', or 'environment', not both 'dependsOn' and 'service'."
        )
    );
}

#[test]
fn the_wrong_key_for_a_name_gets_the_mirror_hint() {
    // `dependsOn: X` where X is a Service: did you mean `service: X`?
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("A", &["X"], "[a]"),
            step("B", &["service:X"], "[b]"),
        ),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}steps[0] -> dependencies[0]:\n\tdependency 'X' names no Step; did you mean \
             'service: X'?"
        )
    );
    // `service: Prep` where Prep is a Step: did you mean `dependsOn: Prep`?
    let t = job(
        "",
        &svc("X", &[], ""),
        &format!(
            "{}{}",
            step("Prep", &[], "[a]"),
            step("Use", &["service:Prep", "service:X"], "[b]"),
        ),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}steps[1] -> dependencies[0]:\n\tdependency 'Prep' names no Service; did you \
             mean 'dependsOn: Prep'?"
        )
    );
    // The same two hints on a Service's list.
    let t = job(
        "",
        &format!(
            "{}{}",
            svc("X", &["Side", "service:Prep"], ""),
            svc("Side", &[], "")
        ),
        &format!(
            "{}{}",
            step("Prep", &[], "[a]"),
            step("Use", &["service:X", "service:Side"], "[b]"),
        ),
    );
    assert_eq!(
        job_err(&t),
        "Model validation error: 2 validation errors for JobTemplate\n\
         services[0] -> dependencies[0]:\n\tdependency 'Side' names no Step; did you \
         mean 'service: Side'?\n\
         services[0] -> dependencies[1]:\n\tdependency 'Prep' names no Service; did you mean \
         'dependsOn: Prep'?"
    );
    // No hint when nothing of that name exists, in either kind.
    let t = job(
        "",
        &svc("X", &["Nope", "service:Nada"], ""),
        &format!(
            "{}{}",
            step("A", &["Gone"], "[a]"),
            step("B", &["service:X"], "[b]"),
        ),
    );
    assert_eq!(
        job_err(&t),
        "Model validation error: 3 validation errors for JobTemplate\n\
         steps[0] -> dependencies[0]:\n\tdependency 'Gone' not found.\n\
         services[0] -> dependencies[0]:\n\tdependency 'Nope' not found.\n\
         services[0] -> dependencies[1]:\n\tdependency 'service: Nada' not found: no Service \
         of that name in services or externalServices."
    );
}

// ════════════════════════════════════════════════════════════════════
// Template Schemas §4 item 8: a Service's Sessions select
// Job Environments as a Step's do, with no exception for one that lists it
// ════════════════════════════════════════════════════════════════════

const LISTING_ENVIRONMENTS: &str = "specificationVersion: \"jobtemplate-2023-09\"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: Listing
jobEnvironments:
  - name: Client
    dependencies: [{ service: \"X\" }]
    variables: { HOST: \"{{ Service.X.main.connectAddress }}\" }
  - name: Plain
    variables: { K: v }
  - name: Opaque
    dependencies: [{ service: \"X\" }]
    variables: { K: v }
services:
  - name: X
    ports: [{ name: main }]
    script: { actions: { onRun: { command: serve } } }
steps:
  - name: S
    dependencies: [{ service: \"X\" }]
    stepEnvironments:
      - name: StepClient
        script:
          actions:
            onEnter: { command: echo, args: [\"{{ Service.X.main.port }}\"] }
    script: { actions: { onRun: { command: run } } }
";

#[test]
fn a_service_entering_a_by_default_environment_that_lists_it_is_a_cycle() {
    // RFC 0009 has no exception for an Environment that lists a Service:
    // X's Sessions enter the BY_DEFAULT Client and Opaque, which list X, so
    // the graph has the edge X -> X, rejected naming the first Environment.
    let jt = decode_job_template(
        yaml_val(LISTING_ENVIRONMENTS),
        Some(EXTS),
        &CallerLimits::default(),
    );
    let err = jt.expect_err("a Service entering its client is a cycle");
    assert_eq!(
        err.to_string(),
        "Model validation error: 1 validation error for JobTemplate\n\
         JobTemplate: dependencies contain a cycle: Service X -> Service X (the Sessions of \
         Service X enter Job Environment 'Client', which lists Service 'X', so it would wait for \
         itself to be READY. There is no exception for an Environment that lists the Service: keep \
         the Service's Sessions out of it: drop any 'environment:' dependency of the Service that \
         requests it, and decline a BY_DEFAULT one with a disabled 'environment:' dependency of \
         the Service, or make it ON_REQUEST and request it only from the Steps that need it; \
         Template Schemas §3.2 constraint 12)."
    );
}

/// [`LISTING_ENVIRONMENTS`] with X declining both Environments that list
/// it.
fn listing_environments_declined() -> String {
    LISTING_ENVIRONMENTS.replace(
        "  - name: X\n    ports:",
        "  - name: X\n    dependencies:\n      - { environment: Client, enableIf: false }\n      \
         - { environment: Opaque, enableIf: false }\n    ports:",
    )
}

#[test]
fn a_service_declining_the_environments_that_list_it_does_not_enter_them() {
    let text = listing_environments_declined();
    let jt = decode(&text);
    let envs = jt.job_environments.as_ref().unwrap();
    // The listing alone decides, with or without a reference.
    assert!(envs[0].depends_on_service() && envs[0].references_service());
    assert!(envs[2].depends_on_service() && !envs[2].references_service());
    let entrances = openjd_model::template::Entrances::of(&jt);
    use openjd_model::template::Entrance::{DoesNotEnter, Enters};
    assert_eq!(
        entrances.services,
        vec![vec![DoesNotEnter, Enters, DoesNotEnter]]
    );
    assert_eq!(entrances.steps, vec![vec![Enters, Enters, Enters]]);

    let job = create_ok(&text);
    let jt_doc = job::Document::JobTemplate;
    let svc = &job.services.as_ref().unwrap()[0];
    assert_eq!(
        job.service_entered_job_environments(svc),
        vec![job::EnvironmentRef {
            document: jt_doc.clone(),
            environment: "Plain".to_string(),
        }]
    );
    assert_eq!(svc.scope, ServiceScope::AllSteps);
    for name in ["Client", "Plain", "Opaque"] {
        assert!(job.steps[0].enters_job_environment(&jt_doc, name), "{name}");
    }
    // A Step Environment carries no `dependencies` of its own.
    let step_envs = job.steps[0].step_environments.as_ref().unwrap();
    assert!(step_envs[0].dependencies.is_none());
}

#[test]
fn attached_environment_listing_its_service_is_not_entered_by_it() {
    // The RFC's queue-cache Environment Template: its Cache declines the
    // CacheClient Environment that lists it, so Cache's Sessions do not
    // enter it; the Job's Step does, and so is in Cache's scope.
    let et_text = include_str!("../fixtures/rfc0009/queue-cache.environment.yaml");
    let et = decode_environment_template(yaml_val(et_text), Some(EXTS), &CallerLimits::default())
        .expect("environment template should validate");
    let jt = decode(include_str!(
        "../fixtures/rfc0009/queue-cache-consumer.job.yaml"
    ));
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let mut input = JobParameterInputValues::default();
    input.insert(
        "CacheMemoryMiB".to_string(),
        ExprValue::String("1024".to_string()),
    );
    let processed = openjd_model::preprocess_job_parameters(
        &jt,
        &input,
        &[AttachedEnvironmentTemplate::from(&et)],
        &openjd_model::PathParameterOptions::new(dir, dir),
    )
    .unwrap();
    let applied =
        service_common::apply(&jt, &[AttachedEnvironmentTemplate::new(&et)], &processed).unwrap();
    assert_eq!(
        applied.environments[0]
            .depends_on_services()
            .collect::<Vec<_>>(),
        vec!["Cache"]
    );
    let cache = &applied.external_services[0];
    assert!(!cache.enters_job_environment(&applied.environment_documents[0], "CacheClient"));
    assert_eq!(
        applied.job().service_entered_job_environments(cache),
        vec![]
    );
    assert_eq!(cache.scope, ServiceScope::AllSteps);
}

// ════════════════════════════════════════════════════════════════════
// Environment Templates — a Service's `environment:` entries (§1.2 item 6
// constraint 5)
// ════════════════════════════════════════════════════════════════════

/// An Environment Template whose `services` list body is `services` and
/// whose own `environment` is `Own`, with `activation` `activation` and
/// `dependencies` `own_deps` (a flow sequence, or empty for none).
fn env_template_with_own(services: &str, activation: &str, own_deps: &str) -> String {
    let own_deps = if own_deps.is_empty() {
        String::new()
    } else {
        format!("  dependencies: {own_deps}\n")
    };
    format!(
        "{}environment:\n  name: Own\n  activation: {activation}\n{own_deps}  variables: {{ V: v }}\n",
        env_template(services)
    )
}

/// One Service `name` with port `main` whose `dependencies` list is the
/// flow sequence `deps`. Indented as a `services` list item.
fn svc_with(name: &str, deps: &str) -> String {
    format!(
        "  - name: {name}\n    dependencies: {deps}\n    ports: [{{ name: main }}]\n    script:\n      actions:\n        onRun: {{ command: serve }}\n"
    )
}

/// §1.2 item 6 constraint 5 with RFC 0010 §3.2 item 3.2: a disabled
/// `environment:` entry of an Environment Template's Service may carry
/// `parameters`, as a Step's may; they are not checked, so a key `Own` does
/// not declare is no error.
#[test]
fn environment_template_service_disabled_entry_with_parameters_is_accepted() {
    let t = env_template_with_own(
        &svc_with(
            "S",
            "[{ environment: Own, enableIf: false, parameters: { A: a } }]",
        ),
        "BY_DEFAULT",
        "",
    );
    decode_environment_template(yaml_val(&t), Some(EXTS), &CallerLimits::default())
        .expect("a disabled entry's parameters are not checked");
}

/// §1.2 item 6 constraint 5 with RFC 0010 §3.2 item 3.2: a disabled
/// entry naming the document's own `environment` declines it, which is an
/// error when its `activation` is `ALWAYS`.
#[test]
fn environment_template_service_declining_its_own_always_environment_is_rejected() {
    let t = env_template_with_own(
        &svc_with("S", "[{ environment: Own, enableIf: false }]"),
        "ALWAYS",
        "",
    );
    assert_eq!(
        env_err(&t),
        format!(
            "{ENV_ERR}services[0] -> dependencies[0] -> enableIf:\n\tis false, so Service 'S' \
             would decline Environment 'Own', whose activation is ALWAYS: no Service can leave \
             out an ALWAYS Environment (Template Schemas §3.2 item 3.2)."
        )
    );
}

/// RFC 0010 constraint 3 for an Environment Template's Service: two
/// `environment:` entries naming the same Environment are rejected at the
/// second one's `environment`.
#[test]
fn environment_template_service_duplicate_environment_entry_is_rejected() {
    let t = env_template_with_own(
        &svc_with(
            "S",
            "[{ environment: Own, enableIf: false }, { environment: Own, enableIf: false }]",
        ),
        "BY_DEFAULT",
        "",
    );
    assert_eq!(
        env_err(&t),
        format!(
            "{ENV_ERR}services[0] -> dependencies[1] -> environment:\n\tduplicate environment \
             dependency 'Own'."
        )
    );
}

/// `required`, `enableIf` and `parameters` belong only to `environment:`
/// entries: on a `service:` entry of an Environment Template's Service
/// each is reported at its own key.
#[test]
fn environment_template_service_entry_with_environment_keys_is_rejected() {
    let t = env_template(&format!(
        "{}{}",
        svc("A", &[], ""),
        svc_with(
            "B",
            "[{ service: \"A\", required: false, enableIf: true, parameters: { P: p } }]"
        )
    ));
    assert_eq!(
        env_err(&t),
        "Model validation error: 3 validation errors for EnvironmentTemplate\n\
         services[1] -> dependencies[0] -> required:\n\t'required' is permitted only with \
         'environment'.\n\
         services[1] -> dependencies[0] -> enableIf:\n\t'enableIf' is permitted only with \
         'environment'.\n\
         services[1] -> dependencies[0] -> parameters:\n\t'parameters' is permitted only with \
         'environment'."
    );
}

/// I1: the same keys on a Job Template Service's `step:`, `dependsOn:` and
/// `service:` entries are rejected at their own keys, with the message a
/// Step's entry gets (§3.2 constraint 1).
#[test]
fn job_template_service_step_and_service_entries_with_environment_keys_are_rejected() {
    let t = job(
        "",
        &format!(
            "{}{}",
            svc("T", &[], ""),
            "  - name: S\n    dependencies:\n      - { step: A, enableIf: \"undefined_name.x + 1\", \
             parameters: { \"bad key!\": 1 } }\n      - { service: T, required: false, enableIf: \
             42 }\n      - { dependsOn: C, required: true }\n    ports: [{ name: main }]\n    \
             script:\n      actions:\n        onRun: { command: serve }\n"
        ),
        &(step("A", &[], "[a]")
            + &step("C", &[], "[c]")
            + &step("B", &["service:S", "service:T"], "[b]")),
    );
    assert_eq!(
        job_err(&t),
        "Model validation error: 5 validation errors for JobTemplate\n\
         services[1] -> dependencies[0] -> enableIf:\n\t'enableIf' is permitted only with \
         'environment'.\n\
         services[1] -> dependencies[0] -> parameters:\n\t'parameters' is permitted only with \
         'environment'.\n\
         services[1] -> dependencies[1] -> required:\n\t'required' is permitted only with \
         'environment'.\n\
         services[1] -> dependencies[1] -> enableIf:\n\t'enableIf' is permitted only with \
         'environment'.\n\
         services[1] -> dependencies[2] -> required:\n\t'required' is permitted only with \
         'environment'."
    );
}

/// §3.2 constraint 12 in an Environment Template: only a disabled entry
/// naming the document's own `environment` declines it. A Service whose
/// disabled entry names a different Environment still enters `Own`, so
/// `Own` listing it is the cycle `S -> S`.
#[test]
fn environment_template_service_declining_another_environment_still_enters_its_own() {
    let t = env_template_with_own(
        &svc_with("S", "[{ environment: Other, enableIf: false }]"),
        "BY_DEFAULT",
        "[{ service: S }]",
    );
    assert_eq!(
        env_err(&t),
        format!(
            "{ENV_ERR}services:\n\tdependencies contain a cycle: Service S -> Service S (the \
             Sessions of Service S enter Environment 'Own', which lists Service 'S', so it would \
             wait for itself to be READY. There is no exception for an Environment that lists \
             the Service: keep the Service's Sessions out of it: drop any 'environment:' \
             dependency of the Service that requests it, and decline a BY_DEFAULT one with a \
             disabled 'environment:' dependency of the Service, or make it ON_REQUEST and \
             request it only from the Steps that need it; Template Schemas §3.2 constraint 12)."
        )
    );
}

/// §3.2 constraint 12: a cycle closed through an Environment edge in the
/// middle of the DFS path names, as `the Sessions of <from>`, the entity
/// whose Sessions enter the Environment, also when the cycle does not
/// start at the first node on the DFS stack. Step S reaches the cycle
/// `W -> X -> W` through V; W's Sessions enter Job Environment E, which
/// lists X; every other entity declines E.
#[test]
fn cycle_through_an_environment_names_the_entity_entering_it() {
    let t = job(
        "jobEnvironments:\n  - name: E\n    dependencies: [{ service: \"X\" }]\n    variables: { H: h }\n",
        &format!(
            "{}{}{}",
            svc("V", &["service:W", "decline:E"], ""),
            svc("W", &[], ""),
            svc("X", &["service:W", "decline:E"], "")
        ),
        &format!(
            "{}{}",
            step("First", &["decline:E"], "[f]"),
            step("S", &["service:V", "decline:E"], "[s]")
        ),
    );
    assert_eq!(
        job_err(&t),
        format!(
            "{JOB_ERR}JobTemplate: dependencies contain a cycle: Service W -> Service X -> \
             Service W (the Sessions of Service W enter Job Environment 'E', which lists Service \
             'X', so Service W depends on it; Template Schemas §3.2 constraint 12)."
        )
    );
}

// ════════════════════════════════════════════════════════════════════
// `externalServices` entries and Job-wide Services
// ════════════════════════════════════════════════════════════════════

/// §9.1 rule 4 for an `externalServices` entry: a Job Environment in an
/// `exclusiveGroup` may be superseded at submission, so whether the Steps
/// that enter it by `activation` do so is not known at template
/// validation. An entry only such an Environment lists can be in use, so
/// it is not rejected as unused.
#[test]
fn requirement_listed_only_by_a_grouped_job_environment_is_possibly_used() {
    let t = "specificationVersion: \"jobtemplate-2023-09\"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: Grouped
externalServices:
  - name: R
    ports: [{ name: main }]
jobEnvironments:
  - name: RClient
    exclusiveGroup: g
    dependencies: [{ service: \"R\" }]
    variables: { H: \"{{ Service.R.main.connectAddress }}\" }
steps:
  - name: A
    script: { actions: { onRun: { command: a } } }
";
    let jt = decode(t);
    let scopes = compute_service_scopes(&jt).unwrap();
    assert!(scopes.requirement_possibly_used("R"));
    assert_eq!(
        scopes.required_service_scopes().get("R"),
        Some(&ServiceScope::steps(Vec::<String>::new()))
    );
}

/// §9.1 rules 2 and 3 for an `externalServices` entry: an inline Service
/// `X` that a `BY_DEFAULT` Job Environment lists has every Step in its
/// scope (`X` declines the Environment, so there is no cycle `X -> X`),
/// and the entry `R` that `X` lists gets `X`'s scope, every Step, though
/// no Step lists `R`.
#[test]
fn requirement_listed_by_a_job_wide_service_has_every_step_in_scope() {
    let t = "specificationVersion: \"jobtemplate-2023-09\"
extensions: [SERVICE, ENV_PARAMS, EXPR]
name: JobWide
externalServices:
  - name: R
    ports: [{ name: main }]
services:
  - name: X
    dependencies: [{ service: \"R\" }, { environment: Client, enableIf: false }]
    ports: [{ name: main }]
    script: { actions: { onRun: { command: serve } } }
jobEnvironments:
  - name: Client
    dependencies: [{ service: \"X\" }]
    variables: { H: h }
steps:
  - name: A
    script: { actions: { onRun: { command: a } } }
  - name: B
    script: { actions: { onRun: { command: b } } }
";
    let jt = decode(t);
    let scopes = compute_service_scopes(&jt).unwrap();
    assert_eq!(scopes.get("X").unwrap().scope, ServiceScope::AllSteps);
    assert_eq!(
        scopes.required_service_scopes().get("R"),
        Some(&ServiceScope::AllSteps)
    );
    assert!(scopes.requirement_possibly_used("R"));
}

/// A complex expression in a Service's `script.embeddedFiles[*].data` is
/// accepted when the document lists `EXPR`, for a Job Template's Service
/// and for an Environment Template's Service.
#[test]
fn service_embedded_file_data_with_a_complex_expression_is_accepted_under_expr() {
    let t = job(
        "",
        "  - name: X
    ports: [{ name: main }]
    script:
      actions:
        onRun: { command: serve }
      embeddedFiles:
        - { name: conf, type: TEXT, data: \"{{ 1 + 2 }}\" }
",
        &step("A", &["service:X"], "[a]"),
    );
    decode(&t);
    let et = env_template(
        "  - name: S
    ports: [{ name: main }]
    script:
      actions:
        onRun: { command: serve }
      embeddedFiles:
        - { name: conf, type: TEXT, data: \"{{ 1 + 2 }}\" }
",
    );
    decode_environment_template(yaml_val(&et), Some(EXTS), &CallerLimits::default())
        .expect("a complex expression in an embedded file is accepted under EXPR");
}

/// §1.2 item 6 constraint 5 with §3.2 constraint 12: an enabled
/// `environment:` entry of an Environment Template's Service for its own
/// document's `environment` does not decline it, so the Service enters its
/// document's `BY_DEFAULT` `Own`, which lists it: the cycle `S -> S`. An
/// enabled entry also requests an `ON_REQUEST` `Own`, with the same cycle;
/// without the entry the Service does not enter that one.
#[test]
fn environment_template_service_enabled_entry_for_its_listing_environment_is_a_cycle() {
    for activation in ["BY_DEFAULT", "ON_REQUEST"] {
        let t = env_template_with_own(
            &svc_with("S", "[{ environment: Own }]"),
            activation,
            "[{ service: S }]",
        );
        assert_eq!(
            env_err(&t),
            format!(
                "{ENV_ERR}services:\n\tdependencies contain a cycle: Service S -> Service S (the \
                 Sessions of Service S enter Environment 'Own', which lists Service 'S', so it \
                 would wait for itself to be READY. There is no exception for an Environment that \
                 lists the Service: keep the Service's Sessions out of it: drop any \
                 'environment:' dependency of the Service that requests it, and decline a \
                 BY_DEFAULT one with a disabled 'environment:' dependency of the Service, or make \
                 it ON_REQUEST and request it only from the Steps that need it; Template Schemas \
                 §3.2 constraint 12)."
            ),
            "{activation}"
        );
        // The public function finds the same cycle in the document as
        // written.
        let et: openjd_model::template::EnvironmentTemplate =
            serde_json::from_value(yaml_val(&t)).unwrap();
        assert_eq!(
            openjd_model::template::environment_template_service_cycle(&et)
                .map(|c| c.to_string())
                .as_deref(),
            Some(
                "dependencies contain a cycle: Service S -> Service S (the Sessions of Service S \
                 enter Environment 'Own', which lists Service 'S', so it would wait for itself to \
                 be READY. There is no exception for an Environment that lists the Service: keep \
                 the Service's Sessions out of it: drop any 'environment:' dependency of the \
                 Service that requests it, and decline a BY_DEFAULT one with a disabled \
                 'environment:' dependency of the Service, or make it ON_REQUEST and request it \
                 only from the Steps that need it; Template Schemas §3.2 constraint 12)."
            ),
            "{activation}"
        );
    }
    let t = env_template_with_own(
        &format!("{}{}", svc_with("S", "[{ service: T }]"), svc("T", &[], "")),
        "ON_REQUEST",
        "[{ service: S }]",
    );
    decode_environment_template(yaml_val(&t), Some(EXTS), &CallerLimits::default())
        .expect("a Service that does not request an ON_REQUEST Environment does not enter it");
}

/// §1.2 item 6 constraint 5 and Template Schemas §7.6: an Environment
/// Template's Service's `environment:` entry may have an `enableIf`
/// expression, as a Step's may. The string `"false"` is an expression known
/// to be `false` at template validation, so the entry declines its
/// document's `BY_DEFAULT` `Own`, which lists it, and there is no cycle.
#[test]
fn environment_template_service_entry_with_an_expression_false_enable_if_declines() {
    let t = env_template_with_own(
        &svc_with("S", "[{ environment: Own, enableIf: \"false\" }]"),
        "BY_DEFAULT",
        "[{ service: S }]",
    );
    decode_environment_template(yaml_val(&t), Some(EXTS), &CallerLimits::default())
        .expect("an expression enableIf known to be false declines the Environment");
}

/// A Job Template Service's `dependencies` may not repeat a `service:` or
/// a `step:` entry: template validation rejects the repeat, at its place,
/// as it does a Step's.
#[test]
fn a_job_template_services_repeated_service_or_step_dependency_is_rejected() {
    let services = "  - name: X\n    dependencies: [{ service: Zed }, { service: Zed }]\n    \
                    ports: [{ name: main }]\n    script:\n      actions:\n        onRun: { command: \
                    serve }\n"
        .to_string()
        + &svc("Zed", &[], "");
    let t = job("", &services, &step("S", &["service:X"], "[s]"));
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}services[0] -> dependencies[1]:\n\tduplicate dependency 'service: Zed'.")
    );
    let services = "  - name: X\n    dependencies: [{ step: A }, { step: A }]\n    ports: [{ \
                    name: main }]\n    script:\n      actions:\n        onRun: { command: serve }\n";
    let steps = step("A", &[], "[a]") + &step("S", &["service:X"], "[s]");
    let t = job("", services, &steps);
    assert_eq!(
        job_err(&t),
        format!("{JOB_ERR}services[0] -> dependencies[1]:\n\tduplicate dependency 'A'.")
    );
}
