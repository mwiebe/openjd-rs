// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW` with `ENV_PARAMS` (RFC 0011 `<Environment>`): what an
//! `environment:` entry may read (item 2), the Environment selection made
//! at Job creation and applied once a Step's `enableIf` is `true` (item 3),
//! the checks made before Job creation only for a Step known to be enabled
//! (Template Schemas §7.6 rule 5 for known, and §4 `CONTROL_FLOW` rule 3 in
//! place of rule 6), the value errors reported whatever a
//! Step's `enableIf` (RFC 0011 Open Question 16 (b)), and the
//! single-wrap-layer rule as soon as its outcome is determined (item 6).
//!
//! Failure tests assert each error's full path and message.

use openjd_expr::ExprValue;
use openjd_model::job::{
    EnvironmentScope, EnvironmentStatus, Job, ProducerState, Step, StepBinding, StepInputs,
};
use openjd_model::outputs::TaskOutputs;
use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    advance_step_binding, check_environment_templates, create_job, decode_job_template,
    AttachedEnvironmentTemplate, CallerLimits, ModelError,
};

use crate::env_params_common::{
    assert_errors, env_ok, missing_parameters_message, rendered_values, template_ctx, undeclared,
    yaml, DISABLED_NOTE, ENV_HEAD,
};

/// [`job_params_with`](crate::env_params_common::job_params_with) for the
/// Environment Templates `envs`, each attached without a label.
fn params_with_templates(
    jt: &JobTemplate,
    params: &[(&str, &str)],
    envs: &[EnvironmentTemplate],
) -> openjd_model::JobParameterValues {
    let attached: Vec<AttachedEnvironmentTemplate<'_>> =
        envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    crate::env_params_common::job_params_with(jt, params, &attached)
}

/// The constraint 7 reason for attached Environments (§3.2.1).
const EVERY_ATTACHED_ENVIRONMENT: &str = "every attached Environment with activation ALWAYS, \
     each one with activation BY_DEFAULT that the Step does not decline, and each one with \
     activation ON_REQUEST that the Step requests; Template Schemas §3.2.1";

/// The constraint 7 message for Step `step`'s missing attached parameters
/// `missing`.
fn missing_attached_parameters_message(step: &str, missing: &str) -> String {
    crate::env_params_common::must_supply(step, EVERY_ATTACHED_ENVIRONMENT, missing)
}

/// The constraint 5 error at `entry` for Step `step`'s `keys` (a sorted,
/// comma-separated list), which Environment `label` takes none of, since it
/// declares no parameters.
fn none_declared(entry: &str, step: &str, label: &str, keys: &str) -> String {
    let parameters = if keys.contains(", ") {
        "parameters"
    } else {
        "parameter"
    };
    format!(
        "{entry} -> parameters:\n\tStep '{step}' supplies {parameters} {keys} to Environment \
         {label}, which declares no parameters, so this entry must not supply any."
    )
}

/// The extensions the tests decode with.
const ALLOW: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "CONTROL_FLOW",
    "WRAP_ACTIONS",
    "FEATURE_BUNDLE_1",
];

const HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
";

const WRAP_HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, WRAP_ACTIONS]
name: J
";

fn jt_ok(body: &str, header: &str) -> JobTemplate {
    let src = format!("{header}{body}");
    decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .unwrap_or_else(|e| panic!("expected a valid Job Template, got:\n{e}\n\n{src}"))
}

fn check_err(body: &str, expected: &[&str]) {
    let src = format!("{HEADER}{body}");
    let err = decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .expect_err("expected a validation error");
    assert_errors(&err.to_string(), "JobTemplate", expected);
}

fn create_with(
    jt: &JobTemplate,
    envs: &[EnvironmentTemplate],
    params: &[(&str, &str)],
) -> Result<Job, ModelError> {
    let values = params_with_templates(jt, params, envs);
    let attached: Vec<AttachedEnvironmentTemplate<'_>> =
        envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    create_job(jt, &attached, &values, &template_ctx(jt))
}

fn created(jt: &JobTemplate, params: &[(&str, &str)]) -> Job {
    create_with(jt, &[], params).unwrap_or_else(|e| panic!("job creation failed:\n{e}"))
}

fn step<'a>(job: &'a Job, name: &str) -> &'a Step {
    job.steps
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no Step {name}"))
}

/// Step `name`'s Environment statuses, each by name and status, of scope
/// `Step` only when `step_scope_only`; `None` when it has none.
fn statuses_of(step: &Step, step_scope_only: bool) -> Option<Vec<(String, EnvironmentStatus)>> {
    step.environment_statuses.as_ref().map(|statuses| {
        statuses
            .environments
            .iter()
            .filter(|s| !step_scope_only || s.scope == EnvironmentScope::Step)
            .map(|s| (s.environment.clone(), s.status))
            .collect()
    })
}

/// Step `step`'s discarded host requirements, each by its Environment's
/// name (`None` for the Step's own) and its capability name.
fn discarded_of(step: &Step) -> Vec<(Option<String>, String)> {
    step.discarded_host_requirements
        .iter()
        .map(|d| {
            (
                d.environment.as_ref().map(|e| e.environment.clone()),
                d.name.clone(),
            )
        })
        .collect()
}

fn index(job: &Job, name: &str) -> usize {
    job.steps.iter().position(|s| s.name == name).unwrap()
}

/// Advance Step `name` with producer `producer` succeeded with `outputs`.
fn advance(
    jt: &JobTemplate,
    envs: &[EnvironmentTemplate],
    params: &[(&str, &str)],
    job: &Job,
    name: &str,
    producer: &str,
    outputs: &[(&str, ExprValue)],
) -> Result<Step, openjd_model::job::BindingError> {
    let values = params_with_templates(jt, params, envs);
    let task: TaskOutputs = outputs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    let mut inputs = StepInputs::default();
    inputs
        .add_producer(
            step(job, producer),
            ProducerState::Succeeded {
                task_outputs: &[task],
            },
        )
        .unwrap();
    advance_step_binding(
        jt,
        &values,
        &template_ctx(jt),
        job,
        index(job, name),
        &inputs,
        0,
    )
}

// ── Item 2: what an entry may read ────────────────────────────────

#[test]
fn an_entry_may_not_read_steps_loop_or_raw_loop_directly_or_through_let() {
    check_err(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{name: V, type: STRING}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.V}}"]}}}
- name: E2
  activation: ON_REQUEST
  envParameterDefinitions: [{name: V, type: STRING}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.V}}"]}}}
steps:
- name: A
  outputVariables: [{name: S, type: STRING}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  let: ["t = Steps.A.Output.S", "u = t + 'x'"]
  dependencies:
  - {dependsOn: A}
  - {environment: E, parameters: {V: "{{Steps.A.Output.S}}"}}
  - {environment: E2, enableIf: "u == 'x'", parameters: {V: "{{u}}"}}
  script: {actions: {onRun: {command: echo, args: [b]}}}
- name: L
  loop:
    maxIterations: 2
    variables: [{name: N, type: INT, initial: "0", next: "{{Loop.N + 1}}"}]
    while: "Loop.N < 1"
    steps:
    - name: Body
      dependencies:
      - {environment: E, parameters: {V: "{{Loop.N}}"}}
      - {environment: E2, enableIf: "RawLoop.N == 0", parameters: {V: "x"}}
      script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        &[
            "steps[1] -> dependencies[1] -> parameters -> V:\n\t'Steps.A.Output.S': an \
             environment entry may not read Steps.*, Loop.*, or RawLoop.* (RFC 0011 \
             <Environment> item 2): which Environments a Step's Sessions enter, and its \
             Environment parameter values, depend only on values known when the Job is \
             created.",
            "steps[1] -> dependencies[2] -> parameters -> V:\n\t'u' is a let binding that reads \
             Steps.*, Loop.*, or RawLoop.*, which an environment entry may not read, directly \
             or through a let binding (RFC 0011 <Environment> item 2).",
            "steps[1] -> dependencies[2] -> enableIf:\n\t'u' is a let binding that reads \
             Steps.*, Loop.*, or RawLoop.*, which an environment entry may not read, directly \
             or through a let binding (RFC 0011 <Environment> item 2).",
            "steps[2] -> loop -> steps[0] -> dependencies[0] -> parameters -> V:\n\t'Loop.N': an \
             environment entry may not read Steps.*, Loop.*, or RawLoop.* (RFC 0011 \
             <Environment> item 2): which Environments a Step's Sessions enter, and its \
             Environment parameter values, depend only on values known when the Job is \
             created.",
            "steps[2] -> loop -> steps[0] -> dependencies[1] -> enableIf:\n\t'RawLoop.N': an \
             environment entry may not read Steps.*, Loop.*, or RawLoop.* (RFC 0011 \
             <Environment> item 2): which Environments a Step's Sessions enter, and its \
             Environment parameter values, depend only on values known when the Job is \
             created.",
        ],
    );
}

/// An entry's errors for what it may not read are one per symbol, in symbol
/// order, so the message is the same on every run.
#[test]
fn an_entrys_run_time_references_are_reported_in_symbol_order() {
    let src = format!(
        "{HEADER}jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  envParameterDefinitions: [{{name: N, type: INT}}]\n  variables: {{V: v}}\nsteps:\n- name: P\n  outputVariables: [{{name: K, type: INT}}, {{name: J, type: INT}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: C\n  let: [\"b = Steps.P.Output.K\", \"a = b * 2\"]\n  dependencies:\n  - {{dependsOn: P}}\n  - {{environment: E, parameters: {{N: '{{{{b + a + Steps.P.Output.K + Steps.P.Output.J}}}}'}}}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
    let reported = |message: &str| {
        let at = "steps[1] -> dependencies[1] -> parameters -> N:\n\t";
        message
            .split(at)
            .skip(1)
            .map(|m| m.split(['\'', ' ']).nth(1).unwrap_or("").to_string())
            .collect::<Vec<_>>()
    };
    let err = decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .unwrap_err()
        .to_string();
    assert_eq!(
        reported(&err),
        ["Steps.P.Output.J", "Steps.P.Output.K", "a", "b"],
        "{err}"
    );
}

/// A Step whose `enableIf` reads a `Steps.*` value is known to be enabled
/// when it is `true` whatever that value is (`Steps.A.Output.Ok or true`),
/// so constraint 7 is checked for it at template validation; with
/// `Steps.A.Output.Ok` alone it is not.
#[test]
fn a_step_enable_if_true_whatever_its_steps_inputs_is_known_to_be_enabled() {
    let src = |enable_if: &str| {
        format!(
            "jobEnvironments:\n- name: E\n  envParameterDefinitions: [{{name: Pkg, type: STRING}}]\n  variables: {{V: v}}\nsteps:\n- name: A\n  dependencies: [{{environment: E, parameters: {{Pkg: a}}}}]\n  outputVariables: [{{name: Ok, type: BOOL}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: S\n  enableIf: \"{enable_if}\"\n  dependencies: [{{dependsOn: A}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    check_err(
        &src("Steps.A.Output.Ok or true"),
        &[&format!(
            "steps[1]:\n\t{}",
            missing_parameters_message("S", "'Pkg' of Environment 'E'")
        )],
    );
    jt_ok(&src("Steps.A.Output.Ok"), HEADER);
}

/// A Job Environment's non-literal `default` is checked in full when a
/// Step known to be enabled enters it with no value for the parameter,
/// even when the Step supplies a parameter of that name to another
/// Environment.
#[test]
fn a_default_a_step_takes_is_checked_whatever_it_supplies_to_another_environment() {
    check_err(
        "jobEnvironments:\n- name: E\n  envParameterDefinitions:\n  - {name: N, type: INT, default: '{{1 // 0}}'}\n  variables: {V: v}\n- name: F\n  envParameterDefinitions:\n  - {name: N, type: INT}\n  variables: {W: w}\nsteps:\n- name: S\n  dependencies:\n  - environment: F\n    parameters: {N: 2}\n  script: {actions: {onRun: {command: x}}}\n",
        &["jobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tcould not be \
           resolved as a value of type INT: Division by zero\n  1 // 0\n  ~~^~~~"],
    );
}

/// A Step whose selection is applied later has no statuses or discards
/// yet, and the Step after it has its own.
#[test]
fn a_step_whose_selection_is_made_later_has_no_statuses_at_creation() {
    let jt = jt_ok(
        "jobEnvironments:\n- name: E\n  variables: {V: v}\nsteps:\n- name: P\n  outputVariables: [{name: Go, type: BOOL}]\n  script: {actions: {onRun: {command: x}}}\n- name: A\n  dependencies: [{dependsOn: P}]\n  enableIf: Steps.P.Output.Go\n  stepEnvironments:\n  - {name: SA, variables: {X: x}}\n  script: {actions: {onRun: {command: x}}}\n- name: B\n  hostRequirements:\n    attributes: [{name: custom:attr.b, anyOf: [a]}, {name: custom:attr.c, anyOf: '{{null}}'}]\n  stepEnvironments:\n  - {name: SB, variables: {X: x}}\n  script: {actions: {onRun: {command: x}}}\n",
        HEADER,
    );
    let job = created(&jt, &[]);
    let a = step(&job, "A");
    assert!(matches!(a.binding, StepBinding::PendingInputs(_)));
    assert_eq!(statuses_of(a, false), None);
    assert!(a.discarded_host_requirements.is_empty());
    let b = step(&job, "B");
    assert_eq!(
        statuses_of(b, false),
        Some(vec![
            ("E".to_string(), EnvironmentStatus::Entered),
            ("SB".to_string(), EnvironmentStatus::Entered),
        ])
    );
    assert_eq!(discarded_of(b), [(None, "custom:attr.c".to_string())]);
}

/// A `let` binding read through a property (`p.name`) is read: an entry
/// that reads it, or a binding that reads it, reads `Steps.*`. The error
/// names the binding.
#[test]
fn a_let_binding_read_through_a_property_is_a_run_time_read() {
    let src = |lets: &str, value: &str| {
        format!(
            "jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  envParameterDefinitions: [{{name: V, type: STRING}}]\n  variables: {{W: w}}\nsteps:\n- name: A\n  outputVariables: [{{name: P, type: PATH}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: B\n  let: {lets}\n  dependencies:\n  - {{dependsOn: A}}\n  - {{environment: E, parameters: {{V: \"{value}\"}}}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let message = |binding: &str| {
        format!(
            "steps[1] -> dependencies[1] -> parameters -> V:\n\t'{binding}' is a let binding that \
             reads Steps.*, Loop.*, or RawLoop.*, which an environment entry may not read, \
             directly or through a let binding (RFC 0011 <Environment> item 2)."
        )
    };
    // A binding that reads another through a property.
    check_err(
        &src("[\"p = Steps.A.RawOutput.P\", \"u = p.name\"]", "{{u}}"),
        &[&message("u")],
    );
    // An entry that reads a binding through a property.
    check_err(
        &src("[\"p = Steps.A.RawOutput.P\"]", "{{p.name}}"),
        &[&message("p")],
    );
}

// ── Known to be enabled (§7.6 rule 5) ────────────────────────────

/// A Step whose Environment checks hold only if it runs: a disabled entry
/// for an `ALWAYS` Environment, constraints 5 and 6, and constraint 7.
fn selection_errors_step(enable_if: &str) -> String {
    format!(
        r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: false}}
jobEnvironments:
- name: Lic
  activation: ALWAYS
  envParameterDefinitions: [{{name: Seats, type: INT}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.Seats}}}}"]}}}}}}
- name: Opt
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: N, type: INT, minValue: 1}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.N}}}}"]}}}}}}
steps:
- name: S
  enableIf: {enable_if}
  dependencies:
  - {{environment: Lic, enableIf: "false"}}
  - {{environment: Opt, parameters: {{N: 0, Q: 1}}}}
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
    )
}

fn selection_errors() -> Vec<String> {
    vec![
    "steps[0] -> dependencies[0] -> enableIf:\n\tis false, so Step 'S' would decline Environment \
     'Lic', whose activation is ALWAYS: no Step can leave out an ALWAYS Environment (Template \
     Schemas §3.2 item 3.2).".to_string(),
    "steps[0] -> dependencies[1] -> parameters -> N:\n\tParameter 'N': value 0 is less than \
     minimum 1".to_string(),
    undeclared("steps[0] -> dependencies[1]", "S", "Q", "'Opt'", "N"),
    format!(
        "steps[0]:\n\t{}",
        missing_parameters_message("S", &format!("'Seats' of Environment 'Lic'{DISABLED_NOTE}"))
    ),
    ]
}

#[test]
fn selection_checks_are_made_at_template_validation_for_a_step_known_to_be_enabled() {
    check_err(
        &selection_errors_step("\"Param.F or true\""),
        &selection_errors()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
}

#[test]
fn selection_checks_wait_for_job_creation_for_a_step_not_known_to_be_enabled() {
    let jt = jt_ok(&selection_errors_step("\"Param.F\""), HEADER);
    check_environment_templates(&jt, &[], &template_ctx(&jt))
        .unwrap_or_else(|e| panic!("expected no errors before Job creation, got:\n{e}"));
    // Skipped: its selection is never made.
    let job = created(&jt, &[("F", "false")]);
    assert_eq!(step(&job, "S").binding, StepBinding::Skipped);
    // Enabled at Job creation: its selection fails Job creation. The
    // disabled entry for `ALWAYS` stops the Step (§7.4.1 step 4), so
    // constraints 5 to 7 are not reported with it.
    let err = create_with(&jt, &[], &[("F", "true")]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[0] -> dependencies[0] -> enableIf:\n\tis false, so Step 'S' would decline \
             Environment 'Lic', whose activation is ALWAYS: no Step can leave out an ALWAYS \
             Environment (Template Schemas §3.2 item 3.2).",
        ],
    );
}

fn loop_body_requests(condition: &str) -> String {
    format!(
        r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: false}}
jobEnvironments:
- name: Opt
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: N, type: INT}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.N}}}}"]}}}}}}
steps:
- name: L
  loop:
    maxIterations: 2
    {condition}
    steps:
    - name: Body
      dependencies: [{{environment: Opt}}]
      script: {{actions: {{onRun: {{command: echo, args: [b]}}}}}}
"#
    )
}

#[test]
fn a_body_step_is_known_to_be_enabled_only_when_its_loop_runs_its_first_iteration() {
    let missing = format!(
        "steps[0] -> loop -> steps[0]:\n\t{}",
        missing_parameters_message("Body", "'N' of Environment 'Opt'")
    );
    // An `until` loop runs its first iteration.
    check_err(
        &loop_body_requests("until: \"Loop.Iteration >= 0\""),
        &[&missing],
    );
    // A `while` that is not known may run none.
    jt_ok(&loop_body_requests("while: \"Param.F\""), HEADER);
    // A `while`, or the loop's `enableIf`, known to be true (Template
    // Schemas §7.6 rule 5).
    check_err(
        &loop_body_requests("while: \"Param.F or true\""),
        &[&missing],
    );
    let enabled = |enable_if: &str| {
        loop_body_requests("until: \"Loop.Iteration >= 0\"").replace(
            "  loop:\n",
            &format!("  enableIf: \"{enable_if}\"\n  loop:\n"),
        )
    };
    check_err(&enabled("Param.F or true"), &[&missing]);
    jt_ok(&enabled("Param.F"), HEADER);
}

// ── Open Question 16 (b) ──────────────────────────────────────────

#[test]
fn a_computable_value_error_is_reported_whether_or_not_the_step_is_known_to_be_enabled() {
    let src = format!(
        "{}{}",
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]
name: J
",
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
steps:
- name: S
  enableIf: "Param.F"
  stepEnvironments:
  - name: SE
    enableIf: "false"
    script: {actions: {onEnter: {command: echo, args: [x], timeout: "{{1 - 1}}"}}}
  script: {actions: {onRun: {command: echo, args: [s], timeout: "{{2 - 2}}"}}}
"#
    );
    let err = decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .expect_err("expected a validation error");
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[0] -> script -> actions -> onRun -> timeout:\n\ttimeout must be > 0.",
            "steps[0] -> stepEnvironments[0] -> script -> actions -> onEnter -> timeout:\n\t\
             timeout must be > 0.",
        ],
    );
}

// ── Item 3: the selection at Job creation and at step input binding ─

#[test]
fn entry_values_read_the_steps_creation_scope_including_let_bindings() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: P, type: STRING, default: a}
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{name: V, type: STRING}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.V}}"]}}}
steps:
- name: S
  let: ["y = Param.P + '!'", "z = y + '?'"]
  dependencies:
  - {environment: E, parameters: {V: "{{y}}-{{Param.P}}-{{Step.Name}}-{{z}}"}}
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    assert_eq!(
        rendered_values(step(&job, "S")),
        ["JobTemplate/E: V=string:a!-a-S-a!?"]
    );
}

/// Steps B and C wait on A's `enableIf` inputs, so their selections are
/// applied at step input binding.
const PENDING_SELECTION: &str = r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{name: V, type: INT, minValue: 1}]
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, max: 4}]
  script: {actions: {onEnter: {command: echo, args: ["E={{Env.Param.V}}"]}}}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}, {name: Cpu, type: INT}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{dependsOn: A}, {environment: E, parameters: {V: 0}}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
- name: C
  enableIf: "Steps.A.Output.Ok"
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, min: "{{Steps.A.Output.Cpu}}"}]
  dependencies: [{dependsOn: A}, {environment: E, parameters: {V: 2}}]
  script: {actions: {onRun: {command: echo, args: [c]}}}
"#;

fn pending_selection() -> JobTemplate {
    jt_ok(
        PENDING_SELECTION,
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]
name: J
",
    )
}

#[test]
fn a_pending_steps_selection_errors_fail_it_when_its_enable_if_becomes_true() {
    let jt = pending_selection();
    // Job creation does not report B's error: B may be skipped.
    let job = created(&jt, &[]);
    let StepBinding::PendingInputs(p) = &step(&job, "B").binding else {
        panic!("B should be pending");
    };
    let selection = p
        .environment_selection
        .as_ref()
        .expect("B keeps its selection");
    assert_eq!(selection.errors.len(), 1);
    // A selection with errors has no fixed set of Environments.
    assert_eq!(selection.environment_statuses, None);
    assert!(selection.discarded_host_requirements.is_empty());
    let err = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "A",
        &[("Ok", ExprValue::Bool(true)), ("Cpu", ExprValue::Int(1))],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Step 'B' failed in its enablement group:\nModel validation error: 1 validation error \
         for JobTemplate\nsteps[1] -> dependencies[1] -> parameters -> V:\n\tParameter 'V': \
         value 0 is less than minimum 1"
    );
    // Skipped, it never applies the selection.
    let skipped = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "A",
        &[("Ok", ExprValue::Bool(false)), ("Cpu", ExprValue::Int(1))],
    )
    .unwrap();
    assert_eq!(skipped.binding, StepBinding::Skipped);
}

/// A pending Step's Environment selection records its decisions with the
/// same key and values as a bound Step, `environmentStatuses`, and a
/// created Job's JSON reads back with it. Applying it gives the Step its
/// statuses and the Job Environments they enter.
#[test]
fn a_pending_steps_selection_serializes_its_environment_statuses() {
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [e]}}}
- name: F
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [f]}}}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: Steps.A.Output.Ok
  dependencies: [{dependsOn: A}, {environment: E}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    let b = serde_json::to_value(step(&job, "B")).unwrap();
    let statuses = serde_json::json!({
        "environments": [{
            "document": {"kind": "JobTemplate"},
            "environment": "E",
            "scope": "JOB",
            "status": "ENTERED"
        }]
    });
    assert_eq!(
        b["binding"]["environmentSelection"],
        serde_json::json!({"environmentStatuses": statuses, "model": "JobTemplate"})
    );
    assert!(b.get("enteredJobEnvironments").is_none(), "{b}");
    assert!(b.get("environmentStatuses").is_none(), "{b}");
    let read: openjd_model::job::Step = serde_json::from_value(b).unwrap();
    assert_eq!(&read, step(&job, "B"));
    let bound = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "A",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap();
    let b = serde_json::to_value(&bound).unwrap();
    assert_eq!(b["environmentStatuses"], statuses);
    assert!(b.get("enteredJobEnvironments").is_none(), "{b}");
    assert_eq!(
        job.entered_job_environments(&bound),
        [openjd_model::job::EnvironmentRef {
            document: openjd_model::job::Document::JobTemplate,
            environment: "E".to_string(),
        }]
    );
    assert!(b.get("binding").is_none(), "{b}");
}

#[test]
fn a_pending_step_gets_its_environments_and_values_when_its_selection_is_applied() {
    let jt = pending_selection();
    let job = created(&jt, &[]);
    // Before the selection is applied, C has no values.
    assert!(step(&job, "C").environment_parameters.is_none());
    let c = advance(
        &jt,
        &[],
        &[],
        &job,
        "C",
        "A",
        &[("Ok", ExprValue::Bool(true)), ("Cpu", ExprValue::Int(2))],
    )
    .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    assert_eq!(rendered_values(&c), ["JobTemplate/E: V=int:2"]);
    // It enters E, the only Job Environment, by its `Entered` status.
    assert!(c.environment_statuses.is_some());
    assert!(c.enters_job_environment(&openjd_model::job::Document::JobTemplate, "E"));
    assert_eq!(
        job.entered_job_environments(&c),
        [openjd_model::job::EnvironmentRef {
            document: openjd_model::job::Document::JobTemplate,
            environment: "E".to_string(),
        }]
    );
    // The Step's own requirement and the Environment's are combined.
    let hr = serde_json::to_value(c.host_requirements.as_ref().unwrap()).unwrap();
    assert_eq!(
        hr["amounts"],
        serde_json::json!([{"name": "amount.worker.vcpu", "min": 2.0, "max": 4.0}])
    );
}

#[test]
fn an_environment_host_requirement_conflict_fails_host_selection_at_binding() {
    let jt = pending_selection();
    let job = created(&jt, &[]);
    let err = advance(
        &jt,
        &[],
        &[],
        &job,
        "C",
        "A",
        &[("Ok", ExprValue::Bool(true)), ("Cpu", ExprValue::Int(8))],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Step 'C' failed in its host selection group:\nModel validation error: 1 validation \
         error for JobTemplate\nsteps[2]:\n\tStep 'C': no host can satisfy the combined host \
         requirements for amount 'amount.worker.vcpu': steps[2] -> hostRequirements requires \
         min 8, and jobEnvironments[0] -> hostRequirements (Environment 'E') requires max 4. \
         Template Schemas §3.3.3."
    );
    // Its one Task was known when host selection failed, and stays known.
    let Some(openjd_model::job::KnownBeforeFailure::Step(c)) = err.known_before_failure else {
        panic!("no Step with known Tasks: {:?}", err.known_before_failure);
    };
    assert_eq!(c.tasks_known(), Some(1));
}

#[test]
fn an_error_for_several_steps_is_reported_for_each_step_whose_selection_is_applied() {
    // B is listed first and pending, A is enabled at Job creation; the
    // ALWAYS Environment's `enableIf` is false for both. Job creation fails
    // for A alone, whatever the Step order.
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: true}
jobEnvironments:
- name: E
  activation: ALWAYS
  enableIf: "not Param.F"
  script: {actions: {onEnter: {command: echo, args: [e]}}}
steps:
- name: B
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{dependsOn: A}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
"#,
        HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "jobEnvironments[0] -> enableIf:\n\tEnvironment 'E' has activation ALWAYS, so it \
           cannot be disabled, but its enableIf is false for Step 'A' (Template Schemas §4 \
           item 4).",
        ],
    );
}

#[test]
fn a_pending_steps_selection_errors_keep_their_document_paths() {
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{name: K, type: INT}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.K}}"]}}}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: S
  enableIf: "Steps.A.Output.Ok"
  dependencies:
  - {dependsOn: A}
  - {environment: E, parameters: {K: 4, Q: 1}}
  - {environment: W, parameters: {Z: 1}}
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let w = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: W
  activation: ON_REQUEST
  envParameterDefinitions: [{name: Z, type: INT, minValue: 5}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.Z}}"]}}}
"#,
    );
    let envs = [w];
    let job = create_with(&jt, &envs, &[]).unwrap();
    let err = advance(
        &jt,
        &envs,
        &[],
        &job,
        "S",
        "A",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_err();
    let message = err.to_string();
    let (first, rest) = message.split_once('\n').unwrap();
    assert_eq!(first, "Step 'S' failed in its enablement group:");
    assert_errors(
        rest,
        "Submission",
        &[
            &undeclared(
                "JobTemplate -> steps[1] -> dependencies[1]",
                "S",
                "Q",
                "'E'",
                "K",
            ),
            "JobTemplate -> steps[1] -> dependencies[2] -> parameters -> Z:\n\tParameter 'Z': \
             value 1 is less than minimum 5",
        ],
    );
}

// ── Item 4: Step Environment statuses ─────────────────────────────

#[test]
fn step_environment_statuses_say_what_the_remaining_group_decided() {
    let jt = jt_ok(
        r#"
steps:
- name: P
  outputVariables: [{name: Go, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [p]}}}
- name: S
  stepEnvironments:
  - {name: SOFF, enableIf: "false", script: {actions: {onEnter: {command: echo, args: [x]}}}}
  - {name: SON, script: {actions: {onEnter: {command: echo, args: [x]}}}}
  script: {actions: {onRun: {command: echo, args: [s]}}}
- name: C
  dependencies: [{dependsOn: P}]
  stepEnvironments:
  - {name: SE, enableIf: "Steps.P.Output.Go", script: {actions: {onEnter: {command: echo, args: [x]}}}}
  script: {actions: {onRun: {command: echo, args: [c]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    assert_eq!(
        statuses_of(step(&job, "S"), true),
        Some(vec![
            ("SOFF".to_string(), EnvironmentStatus::Disabled),
            ("SON".to_string(), EnvironmentStatus::Entered),
        ])
    );
    // C's remaining group waits on P, so SE is not decided.
    assert_eq!(statuses_of(step(&job, "C"), true), Some(vec![]));
    // It is listed once the group decides it.
    let c = advance(
        &jt,
        &[],
        &[],
        &job,
        "C",
        "P",
        &[("Go", ExprValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    assert_eq!(
        statuses_of(&c, true),
        Some(vec![("SE".to_string(), EnvironmentStatus::Entered)])
    );
}

// ── Item 6: the single-wrap-layer rule ───────────────────────────

#[test]
fn the_single_wrap_layer_rule_is_checked_as_soon_as_its_outcome_is_determined() {
    // B's remaining group waits on C, but its Sessions certainly enter two
    // wrapping Environments, so Job creation fails.
    let wrap = r#"
  script:
    actions:
      onWrapEnvEnter: {command: echo, args: [x]}
      onWrapTaskRun: {command: echo, args: [x]}
      onWrapEnvExit: {command: echo, args: [x]}"#;
    let jt = jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: W, type: BOOL, default: true}}
jobEnvironments:
- name: JW{wrap}
- name: JW2
  activation: ON_REQUEST{wrap}
steps:
- name: C
  outputVariables: [{{name: X, type: STRING}}]
  script: {{actions: {{onRun: {{command: echo, args: [c]}}}}}}
- name: B
  dependencies: [{{dependsOn: C}}, {{environment: JW2, enableIf: "Param.W"}}]
  let: ["c = Steps.C.Output.X"]
  script: {{actions: {{onRun: {{command: echo, args: ["{{{{c}}}}"]}}}}}}
"#
        ),
        WRAP_HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[1]:\n\tits Sessions would enter 2 Environments that define wrap hooks \
           (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'JW', 'JW2'. A Session may have at \
           most one Environment defining wrap hooks (RFC 0008).",
        ],
    );
    // With W false, B's Sessions enter one wrapping Environment.
    let job = created(&jt, &[("W", "false")]);
    assert!(matches!(
        step(&job, "B").binding,
        StepBinding::PendingInputs(_)
    ));
}

/// At step input binding, the single-layer rule counts a Step Environment
/// only when it defines wrap hooks: a Step that enters a wrapping Job
/// Environment and a plain Step Environment its remaining group enables
/// binds, and one whose Step Environment wraps too fails.
#[test]
fn the_single_wrap_layer_rule_at_binding_counts_only_wrapping_step_environments() {
    let wrap = |indent: &str| {
        [
            "script:",
            "  actions:",
            "    onWrapEnvEnter: {command: echo, args: [x]}",
            "    onWrapTaskRun: {command: echo, args: [x]}",
            "    onWrapEnvExit: {command: echo, args: [x]}",
        ]
        .iter()
        .map(|l| format!("\n{indent}{l}"))
        .collect::<String>()
    };
    let src = |step_env: &str| {
        format!(
            r#"
jobEnvironments:
- name: W1{job_wrap}
steps:
- name: P
  outputVariables: [{{name: Go, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}]
  stepEnvironments:
  - name: SE
    enableIf: Steps.P.Output.Go{step_env}
  script: {{actions: {{onRun: {{command: echo, args: [c]}}}}}}
"#,
            job_wrap = wrap("  ")
        )
    };
    let plain = jt_ok(&src("\n    variables: {V: v}"), WRAP_HEADER);
    let job = created(&plain, &[]);
    let bound = advance(
        &plain,
        &[],
        &[],
        &job,
        "C",
        "P",
        &[("Go", ExprValue::Bool(true))],
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        matches!(bound.binding, StepBinding::Bound),
        "{:?}",
        bound.binding
    );
    let wrapping = jt_ok(&src(&wrap("    ")), WRAP_HEADER);
    let job = created(&wrapping, &[]);
    let err = advance(
        &wrapping,
        &[],
        &[],
        &job,
        "C",
        "P",
        &[("Go", ExprValue::Bool(true))],
    )
    .unwrap_err();
    assert!(
        format!("{err:?}").contains(
            "would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, \
             onWrapEnvExit): 'W1', 'SE' (stepEnvironments)"
        ),
        "{err:?}"
    );
}

#[test]
fn the_single_wrap_layer_rule_waits_for_job_creation_for_a_step_not_known_to_be_enabled() {
    let hooks = |indent: &str| {
        [
            "script:",
            "  actions:",
            "    onWrapEnvEnter: {command: echo, args: [x]}",
            "    onWrapTaskRun: {command: echo, args: [x]}",
            "    onWrapEnvExit: {command: echo, args: [x]}",
        ]
        .iter()
        .map(|l| format!("\n{indent}{l}"))
        .collect::<String>()
    };
    let (job_wrap, step_wrap) = (hooks("  "), hooks("    "));
    let src = |enable_if: &str| {
        format!(
            r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: false}}
jobEnvironments:
- name: JW{job_wrap}
steps:
- name: S
  enableIf: {enable_if}
  stepEnvironments:
  - name: SW{step_wrap}
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
        )
    };
    let decode = |body: &str| {
        decode_job_template(
            yaml(&format!("{WRAP_HEADER}{body}")),
            Some(ALLOW),
            &CallerLimits::default(),
        )
    };
    let err = decode(&src("\"Param.F or true\"")).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[0]:\n\tits Sessions would enter 2 Environments that define wrap hooks \
             (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'JW', 'SW' (stepEnvironments). A \
             Session may have at most one Environment defining wrap hooks (RFC 0008).",
        ],
    );
    let jt = decode(&src("\"Param.F\"")).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(step(&created(&jt, &[]), "S").binding, StepBinding::Skipped);
}

// ── Round 2 ───────────────────────────────────────────────────────

const FB1_HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]
name: J
";

const FB1_WRAP_HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1, WRAP_ACTIONS]
name: J
";

#[test]
fn a_steps_own_discarded_host_requirements_are_listed_first() {
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  hostRequirements:
    amounts:
    - {name: amount.worker.gpu, min: "{{ null }}"}
    - {name: amount.worker.disk.scratch, min: 1}
  script: {actions: {onEnter: {command: echo, args: [e]}}}
steps:
- name: S
  hostRequirements:
    amounts:
    - {name: amount.worker.vcpu, min: "{{ null }}", max: "{{ null }}"}
    - {name: amount.worker.memory, min: 1}
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        FB1_HEADER,
    );
    let job = created(&jt, &[]);
    assert_eq!(
        discarded_of(step(&job, "S")),
        [
            (None, "amount.worker.vcpu".to_string()),
            (Some("E".to_string()), "amount.worker.gpu".to_string()),
        ]
    );
}

#[test]
fn an_abort_at_job_creation_keeps_the_selection_errors_found_before_it() {
    // C (bound first) has a selection error; A's own host requirement
    // conflicts with its Environment's. Both are reported.
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: M, type: INT, default: 2}
jobEnvironments:
- name: E
  activation: ON_REQUEST
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, min: 4}]
  script: {actions: {onEnter: {command: echo, args: [e]}}}
- name: H
  activation: ON_REQUEST
  envParameterDefinitions: [{name: Q, type: INT}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.Q}}"]}}}
steps:
- name: C
  enableIf: "Param.M > 0"
  dependencies: [{environment: H}]
  script: {actions: {onRun: {command: echo, args: [c]}}}
- name: A
  enableIf: "Param.M > 0"
  dependencies: [{dependsOn: C}, {environment: E}]
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, max: "{{Param.M}}"}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
"#,
        FB1_HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            &format!(
                "steps[0]:\n\t{}",
                missing_parameters_message("C", "'Q' of Environment 'H'")
            ),
            "steps[1]:\n\tStep 'A': no host can satisfy the combined host requirements for amount \
             'amount.worker.vcpu': jobEnvironments[0] -> hostRequirements (Environment 'E') \
             requires min 4, and steps[1] -> hostRequirements requires max 2. Template Schemas \
             §3.3.3.",
        ],
    );
}

/// Template validation reports the single-layer rule at the Step's own
/// path: a loop's body Step B at `steps[0] -> loop -> steps[0]`, and Step S
/// after the loop at `steps[1]`, while S's index among the Job's Steps, a
/// loop's body Steps included, is 2.
#[test]
fn the_single_wrap_layer_rule_is_reported_at_the_steps_own_path_after_a_loop() {
    let body = format!(
        r#"
jobEnvironments:
- name: JW{}
- name: JW2{}
steps:
- name: L
  loop:
    maxIterations: 2
    variables: [{{name: N, type: INT, initial: "0", next: "{{{{Loop.N + 1}}}}"}}]
    until: "Loop.N >= 1"
    steps:
    - name: B
      script: {{actions: {{onRun: {{command: echo, args: [b]}}}}}}
    - name: B2
      script: {{actions: {{onRun: {{command: echo, args: [b]}}}}}}
- name: S
  stepEnvironments:
  - name: SW{}
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#,
        wrap_hooks("  "),
        wrap_hooks("  "),
        wrap_hooks("    ")
    );
    let err = decode_job_template(
        yaml(&format!("{WRAP_HEADER}{body}")),
        Some(ALLOW),
        &CallerLimits::default(),
    )
    .unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[0] -> loop -> steps[0]:\n\tthe Sessions of Steps 'B' and 'B2' would enter 2 \
             Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): \
             'JW', 'JW2'. A Session may have at most one Environment defining wrap hooks (RFC \
             0008).",
            "steps[1]:\n\tits Sessions would enter 3 Environments that define wrap hooks \
             (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'JW', 'JW2', 'SW' \
             (stepEnvironments). A Session may have at most one Environment defining wrap hooks \
             (RFC 0008).",
        ],
    );
}

fn wrap_hooks(indent: &str) -> String {
    [
        "script:",
        "  actions:",
        "    onWrapEnvEnter: {command: echo, args: [x]}",
        "    onWrapTaskRun: {command: echo, args: [x]}",
        "    onWrapEnvExit: {command: echo, args: [x]}",
    ]
    .iter()
    .map(|l| format!("\n{indent}{l}"))
    .collect()
}

/// A wrapping Job Environment JW that C declines, and Step B, whose
/// remaining group waits on C, with a wrapping Step Environment SW whose
/// `enableIf` is `sw_enable_if`. B's `enableIf` reads a Job Parameter, so
/// template validation leaves it to Job creation.
fn early_wrap_template(lets: &str, sw_enable_if: &str) -> JobTemplate {
    jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: S, type: STRING, default: "1"}}
jobEnvironments:
- name: JW{}
steps:
- name: C
  dependencies: [{{environment: JW, enableIf: "false"}}]
  outputVariables: [{{name: X, type: STRING}}]
  script: {{actions: {{onRun: {{command: echo, args: [c]}}}}}}
- name: B
  enableIf: "Param.S != ''"
  dependencies: [{{dependsOn: C}}]
  let: [{lets}"c = Steps.C.Output.X"]
  stepEnvironments:
  - name: SW
    enableIf: "{sw_enable_if}"{}
  script: {{actions: {{onRun: {{command: echo, args: ["{{{{c}}}}"]}}}}}}
"#,
            wrap_hooks("  "),
            wrap_hooks("    ")
        ),
        WRAP_HEADER,
    )
}

const B_TWO_LAYERS: &str = "steps[1]:\n\tits Sessions would enter 2 Environments that define wrap \
                            hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'JW', 'SW' \
                            (stepEnvironments). A Session may have at most one Environment \
                            defining wrap hooks (RFC 0008).";

#[test]
fn a_step_environment_known_to_be_entered_counts_in_the_early_wrap_check() {
    // Known `true` directly, and through a `let` that reads only concrete
    // values.
    for (lets, enable_if) in [
        ("", "Steps.C.Output.X == 'a' or true"),
        ("\"t = int(Param.S) > 0\", ", "t"),
    ] {
        let jt = early_wrap_template(lets, enable_if);
        let err = create_with(&jt, &[], &[]).unwrap_err();
        assert_errors(&err.to_string(), "JobTemplate", &[B_TWO_LAYERS]);
    }
    // Not known: B stays pending.
    let jt = early_wrap_template("", "Steps.C.Output.X == 'a'");
    let job = created(&jt, &[]);
    assert!(matches!(
        step(&job, "B").binding,
        StepBinding::PendingInputs(_)
    ));
}

#[test]
fn a_let_binding_that_fails_leaves_the_wrap_rule_not_known() {
    // `n` fails for S=a, so the remaining group fails on it; the early
    // check reports nothing in its place.
    let jt = early_wrap_template("\"n = int(Param.S)\", ", "n > 0 or true");
    let job = created(&jt, &[("S", "a")]);
    assert!(matches!(
        step(&job, "B").binding,
        StepBinding::PendingInputs(_)
    ));
    let err = advance(
        &jt,
        &[],
        &[("S", "a")],
        &job,
        "B",
        "C",
        &[("X", ExprValue::String("x".into()))],
    )
    .unwrap_err();
    let message = err.to_string();
    assert!(
        message.starts_with("Step 'B' failed in its remaining group:")
            && message.contains("steps[1] -> let[0]:"),
        "{message}"
    );
}

#[test]
fn a_selection_applied_at_creation_is_kept_by_later_binding_calls() {
    // S's `enableIf` is absent, so its selection is applied at Job
    // creation; its Tasks wait on P.
    let jt = jt_ok(
        &format!(
            r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: V, type: STRING}}]
  hostRequirements:
    amounts: [{{name: amount.worker.vcpu, max: 4}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.V}}}}"]}}}}}}
- name: F
  activation: ON_REQUEST
  script: {{actions: {{onEnter: {{command: echo, args: [f]}}}}}}
- name: W
  activation: ON_REQUEST{}
steps:
- name: P
  outputVariables: [{{name: N, type: INT}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: S
  dependencies: [{{dependsOn: P}}, {{environment: E, parameters: {{V: hello}}}}, {{environment: W}}]
  parameterSpace:
    taskParameterDefinitions: [{{name: I, type: INT, range: "1-{{{{Steps.P.Output.N}}}}"}}]
  hostRequirements:
    amounts: [{{name: amount.worker.vcpu, min: 2}}]
  stepEnvironments:
  - name: SW
    enableIf: "Steps.P.Output.N > 5"{}
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#,
            wrap_hooks("  "),
            wrap_hooks("    ")
        ),
        FB1_WRAP_HEADER,
    );
    let job = created(&jt, &[]);
    let s = advance(&jt, &[], &[], &job, "S", "P", &[("N", ExprValue::Int(2))]).unwrap();
    assert_eq!(s.binding, StepBinding::Bound);
    assert_eq!(rendered_values(&s), ["JobTemplate/E: V=string:hello"]);
    let doc = openjd_model::job::Document::JobTemplate;
    assert!(s.enters_job_environment(&doc, "E"));
    assert!(!s.enters_job_environment(&doc, "F"));
    let hr = serde_json::to_value(s.host_requirements.as_ref().unwrap()).unwrap();
    assert_eq!(
        hr["amounts"],
        serde_json::json!([{"name": "amount.worker.vcpu", "min": 2.0, "max": 4.0}])
    );
    // The selection's wrap layer W is still counted at the later call.
    let err = advance(&jt, &[], &[], &job, "S", "P", &[("N", ExprValue::Int(6))]).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Step 'S' failed in its remaining group:\nModel validation error: 1 validation error \
         for JobTemplate\nsteps[1]:\n\tits Sessions would enter 2 Environments that define wrap \
         hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W', 'SW' (stepEnvironments). \
         A Session may have at most one Environment defining wrap hooks (RFC 0008)."
    );
}

#[test]
fn an_environment_host_requirement_error_is_reported_for_each_applied_step() {
    // E's requirement fails to resolve for every Step; P is enabled at
    // Job creation, A is pending (listed before P's dependents), B is
    // enabled. Job creation reports it for P and B; A's copy waits.
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  envParameterDefinitions: [{name: Index, type: INT, default: 5}]
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, min: "{{ [1][Env.Param.Index] }}"}]
  script: {actions: {onEnter: {command: echo, args: [e]}}}
steps:
- name: A
  enableIf: "Steps.P.Output.Ok"
  dependencies: [{dependsOn: P}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: P
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [p]}}}
- name: B
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        FB1_HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err().to_string();
    assert!(
        err.starts_with("Model validation error: 2 validation errors for JobTemplate"),
        "{err}"
    );
    assert_eq!(err.matches("Resolved for Step 'P'.").count(), 1, "{err}");
    assert_eq!(err.matches("Resolved for Step 'B'.").count(), 1, "{err}");
    assert!(!err.contains("'A'"), "{err}");
}

#[test]
fn check_environment_templates_leaves_a_step_not_known_to_be_enabled_to_job_creation() {
    let src = |enable_if: &str| {
        format!(
            r#"
jobEnvironments:
- name: Lic
  activation: ALWAYS
  script: {{actions: {{onEnter: {{command: echo, args: [l]}}}}}}
steps:
- name: P
  outputVariables: [{{name: Ok, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: S
  enableIf: {enable_if}
  dependencies:
  - {{dependsOn: P}}
  - {{environment: Missing}}
  - {{environment: X, enableIf: "false"}}
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
        )
    };
    let x = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: X
  activation: ALWAYS
  script: {actions: {onEnter: {command: echo, args: [x]}}}
"#,
    );
    let attached = [AttachedEnvironmentTemplate::new(&x)];
    let known = jt_ok(&src("\"true\""), HEADER);
    let err = check_environment_templates(&known, &attached, &template_ctx(&known)).unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[
            "JobTemplate -> steps[1] -> dependencies[1] -> environment:\n\tnames Environment \
             'Missing', which is not a jobEnvironments entry of the Job Template, and none of \
             the attached Environment Templates (EnvironmentTemplate[0]) defines it. The entry \
             is required; set 'required: false' if the Step can run without the Environment \
             (Template Schemas §3.2.1 item 2).",
            "JobTemplate -> steps[1] -> dependencies[2] -> enableIf:\n\tis false, so Step 'S' \
             would decline Environment 'X' (EnvironmentTemplate[0]), whose activation is \
             ALWAYS: no Step can leave out an ALWAYS Environment (Template Schemas §3.2 item \
             3.2).",
        ],
    );
    let pending = jt_ok(&src("\"Steps.P.Output.Ok\""), HEADER);
    check_environment_templates(&pending, &attached, &template_ctx(&pending))
        .unwrap_or_else(|e| panic!("expected no errors before Job creation, got:\n{e}"));
}

#[test]
fn check_environment_templates_reports_an_ambiguous_entry_only_for_a_step_known_to_be_enabled() {
    // An ambiguous name is an error only for an enabled entry (Template
    // Schemas §3.2.1 item 3), so before Job creation it is reported only
    // for a Step known to be enabled (RFC 0011 `<Environment>` item 3).
    let src = |enable_if: &str| {
        format!(
            r#"
steps:
- name: P
  outputVariables: [{{name: Ok, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: S
  enableIf: {enable_if}
  dependencies:
  - {{dependsOn: P}}
  - {{environment: X, required: false}}
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
        )
    };
    let envs = [attached_x("ON_REQUEST", ""), attached_x("ON_REQUEST", "")];
    let attached: Vec<_> = envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    let known = jt_ok(&src("\"true\""), HEADER);
    let err = check_environment_templates(&known, &attached, &template_ctx(&known)).unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[
            "JobTemplate -> steps[1] -> dependencies[1] -> environment:\n\tnames Environment 'X', \
           which 2 attached Environment Templates define (EnvironmentTemplate[0], \
           EnvironmentTemplate[1]); an entry must match exactly one (Template Schemas §3.2.1 \
           item 3).",
        ],
    );
    let pending = jt_ok(&src("\"Steps.P.Output.Ok\""), HEADER);
    check_environment_templates(&pending, &attached, &template_ctx(&pending))
        .unwrap_or_else(|e| panic!("expected no errors before Job creation, got:\n{e}"));
}

#[test]
fn an_entry_value_of_a_step_not_known_to_be_enabled_gets_only_its_scope_and_form_checks() {
    let src = |value: &str| {
        format!(
            r#"
parameterDefinitions:
- {{name: X, type: STRING, default: abc}}
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: N, type: INT}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.N}}}}"]}}}}}}
steps:
- name: A
  outputVariables: [{{name: Ok, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo, args: [a]}}}}}}
- name: S
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{{dependsOn: A}}, {{environment: E, parameters: {{N: "{value}"}}}}]
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
        )
    };
    // A value that does not convert, fails in evaluating known values, or
    // has a type error is left to the Step's selection, as a part of an
    // expression that a run may skip (Expression Language, "Names that
    // Resolve Nowhere").
    for value in [
        "{{ Param.X }}",
        "{{ 1 // 0 }}",
        "{{ int('abc') }}",
        "{{ Param.X + 1 }}",
        "{{ len(1) }}",
    ] {
        jt_ok(&src(value), HEADER);
    }
    // Its scope and form are checked whatever.
    check_err(
        &src("{{ Nope }}"),
        &["steps[1] -> dependencies[1] -> parameters -> N:\n\tFailed to parse interpolation expression at [0, 10]. Undefined variable: 'Nope'.\n  Nope\n  ^~~~"],
    );
}

#[test]
fn a_body_step_is_not_known_to_be_enabled_when_its_loops_enable_if_is_not() {
    let src = loop_body_requests("until: \"Loop.Iteration >= 0\"").replace(
        "- name: L\n  loop:",
        "- name: L\n  enableIf: \"Param.F\"\n  loop:",
    );
    jt_ok(&src, HEADER);
}

#[test]
fn created_job_lists_are_kept_for_a_step_whose_remaining_group_waits() {
    // S's selection is applied at creation (no enableIf), but its remaining
    // group waits on P; A's `enableIf` waits on P.
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [e]}}}
- name: G
  enableIf: "false"
  script: {actions: {onEnter: {command: echo, args: [g]}}}
steps:
- name: P
  outputVariables: [{name: Go, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [p]}}}
- name: S
  dependencies: [{dependsOn: P}, {environment: E}]
  stepEnvironments:
  - {name: SE, enableIf: "Steps.P.Output.Go", script: {actions: {onEnter: {command: echo, args: [x]}}}}
  script: {actions: {onRun: {command: echo, args: [s]}}}
- name: A
  enableIf: "Steps.P.Output.Go"
  dependencies: [{dependsOn: P}, {environment: E}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    assert_eq!(
        statuses_of(step(&job, "S"), false),
        Some(vec![
            ("E".to_string(), EnvironmentStatus::Entered),
            ("G".to_string(), EnvironmentStatus::Disabled),
        ])
    );
    // A's selection is not applied at creation.
    assert_eq!(statuses_of(step(&job, "A"), false), None);
}

// ── Round 3 ───────────────────────────────────────────────────────

#[test]
fn a_pending_steps_disabled_entry_for_an_always_environment_fails_its_binding() {
    // The error is a §7.4.1 step 4 one, which stops the Step's later
    // checks; its selection still carries it.
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: Lic
  activation: ALWAYS
  script: {actions: {onEnter: {command: echo, args: [l]}}}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{dependsOn: A}, {environment: Lic, enableIf: "false"}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    let err = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "A",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Step 'B' failed in its enablement group:\nModel validation error: 1 validation error \
         for JobTemplate\nsteps[1] -> dependencies[1] -> enableIf:\n\tis false, so Step 'B' \
         would decline Environment 'Lic', whose activation is ALWAYS: no Step can leave out an \
         ALWAYS Environment (Template Schemas §3.2 item 3.2)."
    );
}

/// C has a selection error, A and B the aborts; A's `let` error is
/// collected before the abort.
fn abort_template(b_enable_if: &str) -> JobTemplate {
    jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: Z, type: INT, default: 0}}
- {{name: M, type: INT, default: 2}}
jobEnvironments:
- name: H
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: Q, type: INT}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.Q}}}}"]}}}}}}
steps:
- name: A
  let: ["x = 10 // Param.Z"]
  script: {{actions: {{onRun: {{command: echo, args: ["{{{{x}}}}"]}}}}}}
- name: C
  enableIf: "Param.M > 0"
  dependencies: [{{dependsOn: A}}, {{environment: H}}]
  script: {{actions: {{onRun: {{command: echo, args: [c]}}}}}}
- name: B
  enableIf: "{b_enable_if}"
  dependencies: [{{dependsOn: C}}, {{environment: H}}]
  script: {{actions: {{onRun: {{command: echo, args: [b]}}}}}}
"#
        ),
        HEADER,
    )
}

/// The constraint 7 error of the abort template's Step 'C', which does not
/// supply Environment 'H''s 'Q'.
fn c_missing_q() -> String {
    format!(
        "steps[1]:\n\t{}",
        missing_parameters_message("C", "'Q' of Environment 'H'")
    )
}

#[test]
fn an_abort_is_reported_with_every_error_found_before_it_but_not_its_own_selection() {
    // B's `enableIf` fails, so its selection (also missing Q) is never
    // made; A's `let` error and C's selection error are reported with it.
    let jt = abort_template("10 // Param.Z > 0");
    let err = create_with(&jt, &[], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[0] -> let[0]:\n\tInvalid expression in let binding 'x': Division by zero",
            &c_missing_q(),
            "steps[2] -> enableIf:\n\tcould not be evaluated: Division by zero",
        ],
    );
}

#[test]
fn an_abort_with_attached_environment_templates_is_reported_for_the_submission() {
    let jt = abort_template("10 // Param.Z > 0");
    let w = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: W
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [w]}}}
"#,
    );
    let err = create_with(&jt, &[w], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[
            "JobTemplate -> steps[0] -> let[0]:\n\tInvalid expression in let binding 'x': \
             Division by zero",
            &format!("JobTemplate -> {}", c_missing_q()),
            "JobTemplate -> steps[2] -> enableIf:\n\tcould not be evaluated: Division by zero",
        ],
    );
}

#[test]
fn an_unrelated_let_that_fails_does_not_stop_the_early_wrap_check() {
    // `y` fails for S=a but SW's `enableIf` does not read it.
    let jt = early_wrap_template("\"y = int(Param.S)\", ", "true");
    let err = create_with(&jt, &[], &[("S", "a")]).unwrap_err();
    assert_errors(&err.to_string(), "JobTemplate", &[B_TWO_LAYERS]);
    // With a `let` that reads the failing one, the rule is not known either.
    let jt = early_wrap_template("\"n = int(Param.S)\", \"m = n + 1\", ", "m > 0 or true");
    let job = created(&jt, &[("S", "a")]);
    assert!(matches!(
        step(&job, "B").binding,
        StepBinding::PendingInputs(_)
    ));
}

#[test]
fn an_unreachable_attachment_is_rejected_when_every_step_is_stopped_and_skipped() {
    // S's required entry names nothing (a step 3 error, which stops it),
    // and S is skipped; the attachment named like Job Environment E, with
    // a parameter no Step can supply, is still rejected (RFC 0011
    // `<Environment>` item 3, "What stays at Job creation").
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
jobEnvironments:
- name: E
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [e]}}}
steps:
- name: S
  enableIf: "Param.F"
  dependencies: [{environment: X}]
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let e = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: E
  activation: ALWAYS
  envParameterDefinitions: [{name: P, type: STRING}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.P}}"]}}}
"#,
    );
    let err = create_with(&jt, &[e], &[]).unwrap_err().to_string();
    assert!(
        err.starts_with(
            "Model validation error: 1 validation error for Submission\n\
                         EnvironmentTemplate[0] -> environment -> envParameterDefinitions:\n\t\
                         Environment 'E' has the same name as a jobEnvironments entry"
        ),
        "{err}"
    );
}

// ── Round 4 ───────────────────────────────────────────────────────

#[test]
fn a_failed_resolved_default_is_reported_for_each_step_whose_selection_is_applied() {
    // S is skipped, T runs: T's selection still fails on E's default.
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
- {name: V, type: STRING, default: ab}
jobEnvironments:
- name: E
  envParameterDefinitions: [{name: D, type: STRING, maxLength: 1, default: "{{Param.V}}"}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.D}}"]}}}
steps:
- name: S
  enableIf: "Param.F"
  script: {actions: {onRun: {command: echo, args: [s]}}}
- name: T
  script: {actions: {onRun: {command: echo, args: [t]}}}
"#,
        HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "jobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tfor Step 'T', which \
           does not supply this parameter: Parameter 'D': value length 2 exceeds maximum 1",
        ],
    );
}

#[test]
fn an_ambiguous_entry_of_a_step_whose_enable_if_fails_is_not_checked() {
    // An ambiguous name is an error only for an enabled entry (Template
    // Schemas §3.2.1 item 3), so it is part of the Step's Environment
    // selection, which a Step whose `enableIf` fails never makes.
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: S, type: STRING, default: a}
steps:
- name: S
  enableIf: "int(Param.S) > 0"
  dependencies: [{environment: X}]
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let envs = [attached_x("ON_REQUEST", ""), attached_x("ON_REQUEST", "")];
    let err = create_with(&jt, &envs, &[]).unwrap_err().to_string();
    assert_eq!(
        err,
        "Model validation error: 1 validation error for Submission\nJobTemplate -> steps[0] -> \
         enableIf:\n\tcould not be evaluated: Cannot convert 'a' to int\n  int(Param.S) > 0\n  \
         ^~~~~~~~~~~~"
    );
}

#[test]
fn the_early_wrap_check_leaves_out_attribute_reads_of_a_failing_let() {
    // `q` fails for S=a; reading `q.name`, directly or through `m`, is not
    // determined.
    let q = "\"q = path('/a/b') if int(Param.S) > 0 else path('/x')\", ";
    for (lets, enable_if) in [
        (q.to_string(), "q.name == 'z' or true"),
        (format!("{q}\"m = q.name\", "), "m == 'z' or true"),
    ] {
        let jt = early_wrap_template(&lets, enable_if);
        let job = created(&jt, &[("S", "a")]);
        assert!(
            matches!(step(&job, "B").binding, StepBinding::PendingInputs(_)),
            "{lets}"
        );
        let err = create_with(&jt, &[], &[("S", "1")]).unwrap_err();
        assert_errors(&err.to_string(), "JobTemplate", &[B_TWO_LAYERS]);
    }
}

#[test]
fn the_early_wrap_check_counts_only_wrapping_step_environments() {
    let jt = jt_ok(
        &format!(
            r#"
jobEnvironments:
- name: JW{}
steps:
- name: C
  dependencies: [{{environment: JW, enableIf: "false"}}]
  outputVariables: [{{name: X, type: STRING}}]
  script: {{actions: {{onRun: {{command: echo, args: [c]}}}}}}
- name: B
  enableIf: "Param.S != ''"
  dependencies: [{{dependsOn: C}}]
  let: ["c = Steps.C.Output.X"]
  stepEnvironments:
  - {{name: NW, script: {{actions: {{onEnter: {{command: echo, args: [nw]}}}}}}}}
  script: {{actions: {{onRun: {{command: echo, args: ["{{{{c}}}}"]}}}}}}
parameterDefinitions:
- {{name: S, type: STRING, default: "1"}}
"#,
            wrap_hooks("  ")
        ),
        WRAP_HEADER,
    );
    let job = created(&jt, &[]);
    assert!(matches!(
        step(&job, "B").binding,
        StepBinding::PendingInputs(_)
    ));
}

#[test]
fn the_early_wrap_check_fails_the_remaining_group_at_binding() {
    // B's enableIf is decided at creation; SW's waits on C, and its
    // remaining group waits on D too. Once C's value makes SW certain, B
    // fails though D is still missing.
    let jt = jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: S, type: STRING, default: "1"}}
jobEnvironments:
- name: JW{}
steps:
- name: C
  dependencies: [{{environment: JW, enableIf: "false"}}]
  outputVariables: [{{name: X, type: STRING}}]
  script: {{actions: {{onRun: {{command: echo, args: [c]}}}}}}
- name: D
  dependencies: [{{environment: JW, enableIf: "false"}}]
  outputVariables: [{{name: Y, type: STRING}}]
  script: {{actions: {{onRun: {{command: echo, args: [d]}}}}}}
- name: B
  enableIf: "Param.S != ''"
  dependencies: [{{dependsOn: C}}, {{dependsOn: D}}]
  let: ["d = Steps.D.Output.Y"]
  stepEnvironments:
  - name: SW
    enableIf: "Steps.C.Output.X == 'a'"{}
  script: {{actions: {{onRun: {{command: echo, args: ["{{{{d}}}}"]}}}}}}
"#,
            wrap_hooks("  "),
            wrap_hooks("    ")
        ),
        WRAP_HEADER,
    );
    let job = created(&jt, &[]);
    let err = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "C",
        &[("X", ExprValue::String("a".into()))],
    )
    .unwrap_err();
    assert_eq!(
        err.group,
        openjd_model::job::MaterializationGroup::Remaining
    );
    assert_eq!(
        err.to_string(),
        "Step 'B' failed in its remaining group:\nModel validation error: 1 validation error \
         for JobTemplate\nsteps[2]:\n\tits Sessions would enter 2 Environments that define wrap \
         hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'JW', 'SW' (stepEnvironments). \
         A Session may have at most one Environment defining wrap hooks (RFC 0008)."
    );
}

#[test]
fn an_abort_is_filed_with_its_own_steps_errors() {
    // A (steps[0]) aborts in host selection; C (steps[1]), bound before it,
    // fails to resolve H's requirement. A's error comes first.
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: M, type: INT, default: 2}
jobEnvironments:
- name: E
  activation: ON_REQUEST
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, min: 4}]
  script: {actions: {onEnter: {command: echo, args: [e]}}}
- name: H
  activation: ON_REQUEST
  envParameterDefinitions: [{name: Index, type: INT, default: 5}]
  hostRequirements:
    amounts: [{name: amount.worker.memory, min: "{{ [1][Env.Param.Index] }}"}]
  script: {actions: {onEnter: {command: echo, args: [h]}}}
steps:
- name: A
  enableIf: "Param.M > 0"
  dependencies: [{dependsOn: C}, {environment: E}]
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, max: "{{Param.M}}"}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: C
  enableIf: "Param.M > 0"
  dependencies: [{environment: H}]
  script: {actions: {onRun: {command: echo, args: [c]}}}
"#,
        FB1_HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err().to_string();
    let a = err.find("Step 'A': no host can satisfy").expect(&err);
    let c = err.find("Resolved for Step 'C'.").expect(&err);
    assert!(a < c, "{err}");
}

#[test]
fn a_loops_abort_is_reported_with_the_errors_found_before_it() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: S, type: STRING, default: a}
- {name: M, type: INT, default: 0}
steps:
- name: A
  let: ["n = int(Param.S)"]
  script: {actions: {onRun: {command: echo, args: ["{{n}}"]}}}
- name: L
  dependencies: [{dependsOn: A}]
  loop:
    maxIterations: "{{Param.M}}"
    until: "true"
    steps:
    - name: B
      script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err().to_string();
    assert!(
        err.starts_with("Model validation error: 2 validation errors for JobTemplate"),
        "{err}"
    );
    assert!(
        err.contains("steps[0] -> let[0]:\n\tInvalid expression in let binding 'n'"),
        "{err}"
    );
    assert!(err.contains("steps[1] -> loop -> maxIterations:"), "{err}");
}

#[test]
fn step_environment_statuses_are_reported_for_a_pending_step_whose_remaining_group_is_known() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
steps:
- name: P
  outputVariables: [{name: R, type: RANGE_EXPR}]
  script: {actions: {onRun: {command: echo, args: [p]}}}
- name: S
  dependencies: [{dependsOn: P}]
  parameterSpace:
    taskParameterDefinitions: [{name: I, type: INT, range: "{{Steps.P.Output.R}}"}]
  stepEnvironments:
  - {name: SE, enableIf: "Param.F", script: {actions: {onEnter: {command: echo, args: [x]}}}}
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    assert!(matches!(
        step(&job, "S").binding,
        StepBinding::PendingInputs(_)
    ));
    assert_eq!(
        statuses_of(step(&job, "S"), false),
        Some(vec![("SE".to_string(), EnvironmentStatus::Disabled)])
    );
}

#[test]
fn an_environment_enable_if_error_is_reported_once_per_step() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: I, type: INT, default: 5}
jobEnvironments:
- name: E
  enableIf: "[1][Param.I] > 0"
  script: {actions: {onEnter: {command: echo, args: [e]}}}
steps:
- name: A
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err().to_string();
    assert!(
        err.starts_with("Model validation error: 2 validation errors for JobTemplate"),
        "{err}"
    );
    assert_eq!(err.matches("Evaluated for Step 'A'.").count(), 1, "{err}");
    assert_eq!(err.matches("Evaluated for Step 'B'.").count(), 1, "{err}");
}

#[test]
fn a_step_environment_enable_if_that_fails_is_not_counted_as_a_wrap_layer() {
    let jt = jt_ok(
        &format!(
            r#"
jobEnvironments:
- name: JW{}
steps:
- name: P
  dependencies: [{{environment: JW, enableIf: "false"}}]
  outputVariables: [{{name: Go, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: B
  dependencies: [{{dependsOn: P}}]
  stepEnvironments:
  - name: SW
    enableIf: "None if Steps.P.Output.Go else False"{}
  script: {{actions: {{onRun: {{command: echo, args: [b]}}}}}}
"#,
            wrap_hooks("  "),
            wrap_hooks("    ")
        ),
        WRAP_HEADER,
    );
    let job = created(&jt, &[]);
    let err = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "P",
        &[("Go", ExprValue::Bool(true))],
    )
    .unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains("1 validation error for JobTemplate"),
        "{message}"
    );
    assert!(
        message.contains("steps[1] -> stepEnvironments[0] -> enableIf:"),
        "{message}"
    );
}

// ── Round 5 ───────────────────────────────────────────────────────

fn attached_x(activation: &str, params: &str) -> EnvironmentTemplate {
    env_ok(&format!(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: X
  activation: {activation}{params}
  script: {{actions: {{onEnter: {{command: echo, args: [x]}}}}}}
"#
    ))
}

#[test]
fn an_ambiguous_entry_is_not_checked_for_a_skipped_step() {
    // Whether its own `enableIf` fails or is absent, an entry of a skipped
    // Step is never checked, an ambiguous name included (Template Schemas
    // §3.2.1 item 3, RFC 0011 `<Environment>` item 3).
    for entry_enable_if in [", enableIf: \"int(Param.S) > 0\"", ""] {
        let jt = jt_ok(
            &format!(
                r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: false}}
- {{name: S, type: STRING, default: abc}}
steps:
- name: A
  enableIf: "Param.F"
  dependencies: [{{environment: X{entry_enable_if}}}]
  script: {{actions: {{onRun: {{command: echo, args: [a]}}}}}}
"#
            ),
            HEADER,
        );
        let envs = [attached_x("ON_REQUEST", ""), attached_x("ON_REQUEST", "")];
        let job = create_with(&jt, &envs, &[]).unwrap_or_else(|e| panic!("{entry_enable_if}: {e}"));
        assert!(
            matches!(step(&job, "A").binding, StepBinding::Skipped),
            "{entry_enable_if}"
        );
    }
}

/// `check_environment_templates` warns about an optional entry that names
/// nothing only for a Step known to be enabled; job creation reports no
/// warnings, and a Step whose selection it applies records the entries.
#[test]
fn an_entry_warning_is_reported_only_for_a_step_known_to_be_enabled() {
    let src = |enable_if: &str| {
        format!(
            r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: false}}
steps:
- name: P
  outputVariables: [{{name: Ok, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: A
  enableIf: {enable_if}
  dependencies:
  - {{dependsOn: P}}
  - {{environment: Missing, required: false}}
  - {{environment: Gone, required: false}}
  script: {{actions: {{onRun: {{command: echo, args: [a]}}}}}}
"#
        )
    };
    let envs = [attached_x("ON_REQUEST", "")];
    let attached = [AttachedEnvironmentTemplate::new(&envs[0])];
    // Skipped at creation, pending, or not known to be enabled: none.
    for enable_if in ["\"Param.F\"", "\"Steps.P.Output.Ok\""] {
        let jt = jt_ok(&src(enable_if), HEADER);
        let job = create_with(&jt, &envs, &[]).unwrap();
        // Skipped, or pending its `enableIf`: no selection is applied.
        assert_eq!(step(&job, "A").environment_statuses, None, "{enable_if}");
        let warnings = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap();
        assert!(warnings.is_empty(), "{enable_if}");
    }
    // Enabled at creation: both.
    let described = |warnings: &[openjd_model::SubmissionWarning]| -> Vec<String> {
        warnings
            .iter()
            .map(|w| format!("{:?}: {}", w.path, w.message))
            .collect()
    };
    let warning = |j: usize, name: &str| {
        format!(
            "[Field(\"JobTemplate\"), Field(\"steps\"), Index(1), Field(\"dependencies\"), Index({j}), Field(\"environment\")]: \
             names Environment '{name}', which is not a jobEnvironments entry of the Job Template, and none of the \
             attached Environment Templates (EnvironmentTemplate[0]) defines it. The entry has 'required: false', \
             so it has no effect (Template Schemas §3.2.1 item 2)."
        )
    };
    let expected = [warning(1, "Missing"), warning(2, "Gone")];
    let jt = jt_ok(&src("\"Param.F\""), HEADER);
    let job = create_with(&jt, &envs, &[("F", "true")]).unwrap();
    let not_found: Vec<(usize, &str)> = step(&job, "A")
        .environment_statuses
        .as_ref()
        .unwrap()
        .optional_entries_not_found
        .iter()
        .map(|n| (n.step_template_dependency_index, n.environment.as_str()))
        .collect();
    assert_eq!(not_found, [(1, "Missing"), (2, "Gone")]);
    let jt = jt_ok(&src("\"true\""), HEADER);
    let warnings = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap();
    assert_eq!(described(&warnings), expected);
}

/// Template Schemas §4 `CONTROL_FLOW` rule 3 and §3.2 constraint 5: an
/// enabled entry that supplies parameters to an attached Environment that
/// declares none is an error of its Step's Environment selection, whatever
/// `required` says. For a Step not known to be enabled it is checked when
/// the selection is applied, so the Step fails then, and a skipped Step
/// never reports it.
#[test]
fn parameters_for_an_attachment_that_declares_none_fail_the_selection_when_applied() {
    let jt = jt_ok(
        r#"
steps:
- name: P
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [p]}}}
- name: A
  enableIf: "Steps.P.Output.Ok"
  dependencies:
  - {dependsOn: P}
  - {environment: X, required: false, parameters: {K: 1}}
  script: {actions: {onRun: {command: echo, args: [a]}}}
"#,
        HEADER,
    );
    let envs = [attached_x("ON_REQUEST", "")];
    let attached = [AttachedEnvironmentTemplate::new(&envs[0])];
    check_environment_templates(&jt, &attached, &template_ctx(&jt))
        .unwrap_or_else(|e| panic!("{e}"));
    let job = create_with(&jt, &envs, &[]).unwrap_or_else(|e| panic!("{e}"));
    let err = advance(
        &jt,
        &envs,
        &[],
        &job,
        "A",
        "P",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_err()
    .to_string();
    let (first, rest) = err.split_once('\n').unwrap();
    assert_eq!(first, "Step 'A' failed in its enablement group:");
    assert_errors(
        rest,
        "Submission",
        &[&none_declared(
            "JobTemplate -> steps[1] -> dependencies[1]",
            "A",
            "'X' (EnvironmentTemplate[0])",
            "K",
        )],
    );
    let skipped = advance(
        &jt,
        &envs,
        &[],
        &job,
        "A",
        "P",
        &[("Ok", ExprValue::Bool(false))],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(skipped.binding, StepBinding::Skipped));
}

#[test]
fn a_failed_resolved_default_of_an_attachment_is_reported_for_each_step() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
steps:
- name: A
  enableIf: "Param.F"
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let lic = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
parameterDefinitions:
- {name: S, type: STRING, default: many}
environment:
  name: Lic
  envParameterDefinitions: [{name: Seats, type: INT, default: "{{Param.S}}"}]
  script: {actions: {onEnter: {command: echo, args: ["{{Env.Param.Seats}}"]}}}
"#,
    );
    let err = create_with(&jt, &[lic], &[]).unwrap_err().to_string();
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> envParameterDefinitions[0] -> default:\n\t\
             for Step 'B', which does not supply this parameter:"
        ),
        "{err}"
    );
    assert!(!err.contains("'A'"), "{err}");
}

#[test]
fn a_remaining_group_error_unrelated_to_step_environments_keeps_the_wrap_check() {
    // B's own timeout fails and its Sessions enter two wrapping
    // Environments: both are reported.
    let jt = jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: T, type: INT, default: 0}}
- {{name: R, type: BOOL, default: true}}
jobEnvironments:
- name: W1{}
- name: W2
  activation: ON_REQUEST{}
steps:
- name: B
  enableIf: "Param.R"
  dependencies: [{{environment: W2, enableIf: "Param.R"}}]
  script: {{actions: {{onRun: {{command: echo, args: [b], timeout: "{{{{Param.T}}}}"}}}}}}
"#,
            wrap_hooks("  "),
            wrap_hooks("  ")
        ),
        FB1_WRAP_HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err().to_string();
    assert!(
        err.starts_with("Model validation error: 2 validation errors for JobTemplate"),
        "{err}"
    );
    assert!(err.contains("timeout must be > 0."), "{err}");
    assert!(err.contains("'W1', 'W2'"), "{err}");
}

// ── Round 6 ───────────────────────────────────────────────────────

#[test]
fn the_early_wrap_check_reads_pending_outputs_with_their_declared_types() {
    // `Steps.A.Output.Ok or true` is known `true` for a BOOL `Ok`.
    let jt = jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: true}}
jobEnvironments:
- name: W1
  enableIf: "Param.F"{}
steps:
- name: A
  dependencies: [{{environment: W1, enableIf: "false"}}]
  outputVariables: [{{name: Ok, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo, args: [a]}}}}}}
- name: S
  dependencies: [{{dependsOn: A}}]
  stepEnvironments:
  - name: W2
    enableIf: "Steps.A.Output.Ok or true"{}
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#,
            wrap_hooks("  "),
            wrap_hooks("    ")
        ),
        WRAP_HEADER,
    );
    let err = create_with(&jt, &[], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[1]:\n\tits Sessions would enter 2 Environments that define wrap hooks \
           (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W1', 'W2' (stepEnvironments). A \
           Session may have at most one Environment defining wrap hooks (RFC 0008).",
        ],
    );
}

/// A pending Step's selection records an enabled `required: false` entry
/// that names nothing, and the Step keeps the record once its selection is
/// applied; job creation reports no warning for it.
#[test]
fn a_pending_steps_selection_carries_its_optional_entries_not_found() {
    let jt = jt_ok(
        r#"
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{dependsOn: A}, {environment: Missing, required: false}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let envs = [attached_x("ON_REQUEST", "")];
    let job = create_with(&jt, &envs, &[]).unwrap();
    let StepBinding::PendingInputs(p) = &step(&job, "B").binding else {
        panic!("B should be pending");
    };
    let expected = [openjd_model::job::OptionalEntryNotFound {
        step_template_dependency_index: 1,
        environment: "Missing".to_string(),
    }];
    let selection = p.environment_selection.as_ref().unwrap();
    assert_eq!(
        selection
            .environment_statuses
            .as_ref()
            .unwrap()
            .optional_entries_not_found,
        expected
    );
    assert_eq!(step(&job, "B").environment_statuses, None);
    let b = advance(
        &jt,
        &envs,
        &[],
        &job,
        "B",
        "A",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(b.binding, StepBinding::Bound);
    assert_eq!(
        b.environment_statuses
            .as_ref()
            .unwrap()
            .optional_entries_not_found,
        expected
    );
}

#[test]
fn a_host_requirement_conflict_names_the_steps_own_source_from_its_document() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: M, type: INT, default: 2}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: C
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{dependsOn: A}, {environment: R, parameters: {P: 4}}]
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, max: "{{Param.M}}"}]
  script: {actions: {onRun: {command: echo, args: [c]}}}
"#,
        FB1_HEADER,
    );
    let r = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS, FEATURE_BUNDLE_1]
environment:
  name: R
  activation: ON_REQUEST
  envParameterDefinitions: [{name: P, type: INT}]
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, min: "{{Env.Param.P}}"}]
  script: {actions: {onEnter: {command: echo, args: [r]}}}
"#,
    );
    let envs = [r];
    let job = create_with(&jt, &envs, &[]).unwrap();
    let err = advance(
        &jt,
        &envs,
        &[],
        &job,
        "C",
        "A",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains(
            "EnvironmentTemplate[0] -> environment -> hostRequirements (Environment 'R') requires \
             min 4, and JobTemplate -> steps[1] -> hostRequirements requires max 2."
        ),
        "{err}"
    );
}

#[test]
fn a_failing_literal_default_is_reported_once() {
    // A literal default edited below its minValue after decoding, on an
    // ALWAYS attachment that every Step takes.
    let jt = jt_ok(
        r#"
steps:
- name: S1
  script: {actions: {onRun: {command: echo, args: [s1]}}}
- name: S2
  script: {actions: {onRun: {command: echo, args: [s2]}}}
"#,
        HEADER,
    );
    let src = |default: u32| {
        format!(
            r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: X
  activation: ALWAYS
  envParameterDefinitions: [{{name: N, type: INT, minValue: {min}, default: {default}}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.N}}}}"]}}}}}}
"#,
            min = if default == 1 { 1 } else { 5 }
        )
    };
    let mut x = env_ok(&src(6));
    // The default of a decodable template with minValue 1, moved onto X,
    // whose minValue is 5.
    let one = env_ok(&src(1))
        .environment
        .env_parameter_definitions
        .unwrap()[0]
        .default
        .clone();
    x.environment.env_parameter_definitions.as_mut().unwrap()[0].default = one;
    let err = create_with(&jt, &[x], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[
            "EnvironmentTemplate[0] -> environment -> envParameterDefinitions[0] -> default:\n\t\
           Parameter 'N': value 1 is less than minimum 5",
        ],
    );
}

#[test]
fn an_undecided_entry_naming_a_job_environment_is_not_checked_against_attachments() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
- {name: S, type: STRING, default: abc}
jobEnvironments:
- name: X
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [x]}}}
steps:
- name: A
  enableIf: "Param.F"
  dependencies: [{environment: X, enableIf: "int(Param.S) > 0"}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
"#,
        HEADER,
    );
    let envs = [attached_x("ON_REQUEST", ""), attached_x("ON_REQUEST", "")];
    create_with(&jt, &envs, &[]).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn an_ambiguous_enabled_entry_fails_the_steps_selection() {
    // At Job creation for a Step enabled then, and at step input binding
    // for one whose `enableIf` is decided then (Template Schemas §3.2.1
    // item 3, RFC 0011 `<Environment>` item 3).
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: true}
steps:
- name: P
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [p]}}}
- name: A
  enableIf: "Param.F"
  dependencies: [{environment: X, required: false}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: "Steps.P.Output.Ok"
  dependencies: [{dependsOn: P}, {environment: X}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let envs = [
        attached_x("ON_REQUEST", ""),
        attached_x("ON_REQUEST", ""),
        attached_x("ON_REQUEST", ""),
    ];
    let err = create_with(&jt, &envs, &[]).unwrap_err().to_string();
    assert_eq!(
        err,
        "Model validation error: 1 validation error for Submission\nJobTemplate -> steps[1] -> \
         dependencies[0] -> environment:\n\tnames Environment 'X', which 3 attached Environment \
         Templates define (EnvironmentTemplate[0], EnvironmentTemplate[1], \
         EnvironmentTemplate[2]); an entry must match exactly one (Template Schemas §3.2.1 item \
         3)."
    );
    let job = create_with(&jt, &envs, &[("F", "false")]).unwrap_or_else(|e| panic!("{e}"));
    let err = advance(
        &jt,
        &envs,
        &[("F", "false")],
        &job,
        "B",
        "P",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Step 'B' failed in its enablement group:\nModel validation error: 1 validation error \
         for Submission\nJobTemplate -> steps[2] -> dependencies[1] -> environment:\n\tnames \
         Environment 'X', which 3 attached Environment Templates define \
         (EnvironmentTemplate[0], EnvironmentTemplate[1], EnvironmentTemplate[2]); an entry \
         must match exactly one (Template Schemas §3.2.1 item 3)."
    );
}

#[test]
fn without_control_flow_a_failed_entry_enable_if_is_reported_alone() {
    let src = r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS]
name: J
parameterDefinitions:
- {name: S, type: STRING, default: abc}
steps:
- name: A
  dependencies: [{environment: X, enableIf: "int(Param.S) > 0"}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
"#;
    let jt = decode_job_template(yaml(src), Some(ALLOW), &CallerLimits::default()).unwrap();
    let envs = [attached_x("ON_REQUEST", ""), attached_x("ON_REQUEST", "")];
    let err = create_with(&jt, &envs, &[]).unwrap_err().to_string();
    assert!(
        err.starts_with("Model validation error: 1 validation error for Submission"),
        "{err}"
    );
    assert!(err.contains("dependencies[0] -> enableIf:"), "{err}");
}

#[test]
fn a_loop_may_not_have_an_environment_entry() {
    check_err(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [e]}}}
steps:
- name: L
  dependencies: [{environment: E}]
  loop:
    until: "true"
    maxIterations: 1
    steps:
    - name: B
      script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        &[
            "steps[0] -> dependencies[0]:\n\ta loop's dependencies may not have an 'environment' \
           entry: a loop has no Sessions. Put the entry on the body Steps that need the \
           Environment (RFC 0011).",
        ],
    );
}

// ── Round 7 ───────────────────────────────────────────────────────

/// Step S's entry reads `x`, which fails for D=0; S's `enableIf` is
/// `s_enable_if`, and a loop L has a body Step B with the same entry.
fn failing_let_template(entry: &str, s_enable_if: &str, loop_enable_if: &str) -> JobTemplate {
    jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: D, type: INT, default: 0}}
jobEnvironments:
- name: JE
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: Q, type: INT}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.Q}}}}"]}}}}}}
steps:
- name: S
  enableIf: "{s_enable_if}"
  let: ["x = 10 // Param.D"]
  dependencies: [{{environment: JE, {entry}}}]
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
- name: L
  enableIf: "{loop_enable_if}"
  loop:
    until: "true"
    maxIterations: 1
    steps:
    - name: B
      let: ["x = 10 // Param.D"]
      dependencies: [{{environment: JE, {entry}}}]
      script: {{actions: {{onRun: {{command: echo, args: [b]}}}}}}
"#
        ),
        HEADER,
    )
}

const S_LET_ERROR: &str = "steps[0] -> let[0]:\n\tInvalid expression in let binding 'x': Division \
                           by zero";

#[test]
fn a_let_an_entry_reads_that_fails_fails_the_steps_selection() {
    for entry in [
        r#"enableIf: "x > 0", parameters: {Q: 1}"#,
        r#"parameters: {Q: "{{x}}"}"#,
    ] {
        // Enabled at creation: the let error, as without CONTROL_FLOW.
        let jt = failing_let_template(entry, "true", "false");
        let err = create_with(&jt, &[], &[]).unwrap_err();
        assert_errors(&err.to_string(), "JobTemplate", &[S_LET_ERROR]);
        // Skipped, and a skipped loop's body Step: nothing.
        let jt = failing_let_template(entry, "Param.D > 0", "false");
        let job = created(&jt, &[]);
        assert_eq!(step(&job, "S").binding, StepBinding::Skipped, "{entry}");
    }
}

#[test]
fn a_let_an_entry_reads_that_fails_fails_a_body_step_instance() {
    let jt = failing_let_template(
        r#"enableIf: "x > 0", parameters: {Q: 1}"#,
        "Param.D > 0",
        "true",
    );
    let job = created(&jt, &[]);
    let values = params_with_templates(&jt, &[], &[]);
    let progress = openjd_model::job::LoopProgress::new(&job.loops[0]).unwrap();
    let err = openjd_model::start_iteration(
        &jt,
        &values,
        &template_ctx(&jt),
        &job,
        0,
        &progress,
        &StepInputs::default(),
        0,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with(
            "Step 'L[0].B' failed in its enablement group:\nModel validation error: 1 validation \
             error for JobTemplate\nsteps[1] -> loop -> steps[0] -> let[0]:\n\tInvalid \
             expression in let binding 'x': Division by zero"
        ),
        "{err}"
    );
}

#[test]
fn a_pending_steps_failed_entry_enable_if_fails_its_binding() {
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: S, type: STRING, default: abc}
jobEnvironments:
- name: E
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [e]}}}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{dependsOn: A}, {environment: E, enableIf: "int(Param.S) > 0"}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    let err = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "A",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with(
            "Step 'B' failed in its enablement group:\nModel validation error: 1 validation \
             error for JobTemplate\nsteps[1] -> dependencies[1] -> enableIf:\n\tcould not be \
             evaluated: "
        ),
        "{err}"
    );
}

// ── Round 8 ───────────────────────────────────────────────────────

#[test]
fn a_failing_let_an_entry_reads_indirectly_or_with_others_fails_the_selection() {
    for (lets, entry, error) in [
        (
            r#"["x = 10 // Param.D", "y = x + 1"]"#,
            r#"enableIf: "y > 0", parameters: {Q: 1}"#,
            "steps[0] -> let[0]:\n\tInvalid expression in let binding 'x': Division by zero",
        ),
        (
            r#"["x = 10 // Param.D", "y = x + 1"]"#,
            r#"parameters: {Q: "{{y}}"}"#,
            "steps[0] -> let[0]:\n\tInvalid expression in let binding 'x': Division by zero",
        ),
        (
            r#"["g = 1", "x = 10 // Param.D"]"#,
            r#"enableIf: "g > 0 and x > 0", parameters: {Q: 1}"#,
            "steps[0] -> let[1]:\n\tInvalid expression in let binding 'x': Division by zero",
        ),
    ] {
        let jt = jt_ok(
            &format!(
                r#"
parameterDefinitions:
- {{name: D, type: INT, default: 0}}
jobEnvironments:
- name: JE
  activation: ON_REQUEST
  envParameterDefinitions: [{{name: Q, type: INT}}]
  script: {{actions: {{onEnter: {{command: echo, args: ["{{{{Env.Param.Q}}}}"]}}}}}}
steps:
- name: S
  enableIf: "true"
  let: {lets}
  dependencies: [{{environment: JE, {entry}}}]
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
            ),
            HEADER,
        );
        let err = create_with(&jt, &[], &[]).unwrap_err();
        assert_errors(&err.to_string(), "JobTemplate", &[error]);
    }
}

// ── Ambiguous names in a Step's Environment selection ──

/// Two attached `X` with `activation`, each with a parameter `V` that has
/// no `default`, so no Step can supply it (Template Schemas §3.2.1 item 3).
fn ambiguous_required_x(activation: &str) -> [EnvironmentTemplate; 2] {
    let params = "\n  envParameterDefinitions: [{name: V, type: STRING}]";
    [
        attached_x(activation, params),
        attached_x(activation, params),
    ]
}

/// The errors a Step at `step_path` gets for the two attachments of
/// [`ambiguous_required_x`], `prefix` before each path (the Job Template's
/// document, at Job creation), and `decline` true for `BY_DEFAULT` ones.
fn ambiguous_required_step_errors(prefix: &str, step_path: &str, decline: bool) -> Vec<String> {
    (0..2)
        .map(|doc| {
            format!(
                "{prefix}{step_path}:\n\tEnvironment 'X' (EnvironmentTemplate[{doc}]) applies to \
                 this Step, and it is defined by 2 attached Environment Templates \
                 (EnvironmentTemplate[0], EnvironmentTemplate[1]), so no enabled 'environment:' \
                 dependency can reach it (Template Schemas §3.2.1 item 3). It has parameters \
                 without a default that the Step cannot supply: V (§3.2 constraint 7).{}",
                if decline {
                    " A disabled 'environment:' dependency of the Step can decline it."
                } else {
                    ""
                }
            )
        })
        .collect()
}

/// `errors` as one Submission error.
fn submission_error(errors: &[String]) -> String {
    format!(
        "Model validation error: {} validation error{} for Submission\n{}",
        errors.len(),
        if errors.len() == 1 { "" } else { "s" },
        errors.join("\n")
    )
}

fn ambiguous_required_template(enable_if: &str) -> JobTemplate {
    jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: false}}
steps:
- name: P
  outputVariables: [{{name: Ok, type: BOOL}}]
  dependencies: [{{environment: X, enableIf: "false"}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: S
  enableIf: {enable_if}
  dependencies: [{{dependsOn: P}}]
  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
        ),
        HEADER,
    )
}

#[test]
fn an_ambiguous_attachment_no_step_can_supply_fails_only_a_step_it_applies_to_that_runs() {
    // `BY_DEFAULT` X ×2: P declines both with a disabled entry (§3.2.1 item
    // 3), so only S's selection meets X's constraint 7 (RFC 0011
    // `<Environment>` item 3).
    let envs = ambiguous_required_x("BY_DEFAULT");
    let expected = submission_error(&ambiguous_required_step_errors(
        "JobTemplate -> ",
        "steps[1]",
        true,
    ));
    // Skipped at Job creation: the Job is created.
    let skipped = ambiguous_required_template("\"Param.F\"");
    let job = create_with(&skipped, &envs, &[]).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(step(&job, "S").binding, StepBinding::Skipped);
    // Enabled at Job creation: Job creation fails.
    let err = create_with(&skipped, &envs, &[("F", "true")]).unwrap_err();
    assert_eq!(err.to_string(), expected);
    // Decided at step input binding: S fails then.
    let pending = ambiguous_required_template("\"Steps.P.Output.Ok\"");
    let job = create_with(&pending, &envs, &[]).unwrap_or_else(|e| panic!("{e}"));
    let err = advance(
        &pending,
        &envs,
        &[],
        &job,
        "S",
        "P",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("Step 'S' failed in its enablement group:\n{expected}")
    );
    // Before Job creation: only for a Step known to be enabled.
    let attached: Vec<_> = envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    check_environment_templates(&pending, &attached, &template_ctx(&pending))
        .unwrap_or_else(|e| panic!("expected no errors before Job creation, got:\n{e}"));
    let known = ambiguous_required_template("\"true\"");
    let err = check_environment_templates(&known, &attached, &template_ctx(&known)).unwrap_err();
    assert_eq!(err.to_string(), expected);
}

#[test]
fn an_ambiguous_always_attachment_no_step_can_supply_is_reported_for_each_step_it_applies_to() {
    // `ALWAYS` X ×2: a skipped Step has no Environment selection, so the
    // Job is created; each enabled Step gets the errors at its own path.
    let envs = ambiguous_required_x("ALWAYS");
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
steps:
- name: S
  enableIf: "Param.F"
  script: {actions: {onRun: {command: echo, args: [s]}}}
- name: T
  enableIf: "Param.F"
  script: {actions: {onRun: {command: echo, args: [t]}}}
"#,
        HEADER,
    );
    create_with(&jt, &envs, &[]).unwrap_or_else(|e| panic!("{e}"));
    let err = create_with(&jt, &envs, &[("F", "true")]).unwrap_err();
    let mut expected = ambiguous_required_step_errors("JobTemplate -> ", "steps[0]", false);
    expected.extend(ambiguous_required_step_errors(
        "JobTemplate -> ",
        "steps[1]",
        false,
    ));
    assert_eq!(err.to_string(), submission_error(&expected));
}

#[test]
fn an_ambiguous_attachment_error_does_not_stop_the_steps_other_checks() {
    // The error is the Step's constraint 7 error (§7.4.1 step 5), so its
    // other step 5 errors, here an unsupplied parameter of Y, are reported
    // too.
    let mut envs = ambiguous_required_x("ALWAYS").to_vec();
    envs.push(env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: Y
  activation: ALWAYS
  envParameterDefinitions: [{name: W, type: STRING}]
  script: {actions: {onEnter: {command: echo, args: [y]}}}
"#,
    ));
    let jt = jt_ok(
        r#"
steps:
- name: S
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let err = create_with(&jt, &envs, &[]).unwrap_err();
    let errors = ambiguous_required_step_errors("JobTemplate -> ", "steps[0]", false);
    assert_eq!(
        err.to_string(),
        format!(
            "Model validation error: 3 validation errors for Submission\n{}\n{}\nJobTemplate -> \
             steps[0]:\n\t{}",
            errors[0],
            errors[1],
            missing_attached_parameters_message(
                "S",
                "'W' of Environment 'Y' (EnvironmentTemplate[2])"
            )
        )
    );
}

#[test]
fn an_enabled_entry_naming_an_ambiguous_attachment_gets_only_the_ambiguous_name_error() {
    // Job creation stops the Step at the §3.2.1 item 3 error, so neither it
    // nor check_environment_templates adds the attachment's constraint 7
    // error for that Step.
    let envs = ambiguous_required_x("BY_DEFAULT");
    let jt = jt_ok(
        r#"
steps:
- name: S
  dependencies: [{environment: X}]
  script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let expected = submission_error(&["JobTemplate -> steps[0] -> dependencies[0] -> \
                                       environment:\n\tnames Environment 'X', which 2 attached \
                                       Environment Templates define (EnvironmentTemplate[0], \
                                       EnvironmentTemplate[1]); an entry must match exactly one \
                                       (Template Schemas §3.2.1 item 3)."
        .to_string()]);
    let err = create_with(&jt, &envs, &[]).unwrap_err();
    assert_eq!(err.to_string(), expected);
    let attached: Vec<_> = envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    let err = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap_err();
    assert_eq!(err.to_string(), expected);
}

#[test]
fn an_ambiguous_attachment_also_named_like_a_job_environment_is_rejected_whatever_enable_if() {
    // §3.2.1 item 4 holds whatever any Step's `enableIf` (RFC 0011
    // `<Environment>` item 3, "What stays at Job creation"); no entry can
    // name the attachments, so item 3's error is not added, neither at
    // the attachments nor for a Step that runs (`enable_if` absent) or
    // may not (`Param.F`).
    for enable_if in ["", "  enableIf: \"Param.F\"\n"] {
        an_ambiguous_attachment_named_like_a_job_environment_gets_only_item_4(enable_if);
    }
}

fn an_ambiguous_attachment_named_like_a_job_environment_gets_only_item_4(enable_if: &str) {
    let envs = ambiguous_required_x("ALWAYS");
    let jt = jt_ok(
        &format!(
            r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: false}}
jobEnvironments:
- name: X
  script: {{actions: {{onEnter: {{command: echo, args: [jx]}}}}}}
steps:
- name: S
{enable_if}  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}
"#
        ),
        HEADER,
    );
    let item_4 = |doc: usize| {
        format!(
            "EnvironmentTemplate[{doc}] -> environment -> envParameterDefinitions:\n\tEnvironment \
             'X' has the same name as a jobEnvironments entry of the Job Template, so no \
             'environment:' dependency can reach it (Template Schemas §3.2.1 item 4), and it has \
             parameters without a default that no Step can supply: V. Its activation is ALWAYS, \
             so every Session enters it, and the submission is rejected (§3.2.1)."
        )
    };
    let expected = submission_error(&[item_4(0), item_4(1)]);
    let err = create_with(&jt, &envs, &[]).unwrap_err();
    assert_eq!(err.to_string(), expected);
    let attached: Vec<_> = envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    let err = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap_err();
    assert_eq!(err.to_string(), expected);
}

#[test]
fn an_ambiguous_attachment_fails_a_loop_body_step_in_its_iteration() {
    // A body Step's Environment selection is made in each iteration, so
    // Job creation succeeds; before Job creation the error is reported
    // only when the body Step is known to be enabled.
    let envs = ambiguous_required_x("ALWAYS");
    let src = |condition: &str| {
        format!(
            r#"
parameterDefinitions:
- {{name: F, type: BOOL, default: true}}
steps:
- name: L
  loop:
    {condition}
    maxIterations: 2
    steps:
    - name: W
      script: {{actions: {{onRun: {{command: echo, args: [w]}}}}}}
"#
        )
    };
    let attached: Vec<_> = envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    let not_known = jt_ok(&src("while: \"Param.F\""), HEADER);
    check_environment_templates(&not_known, &attached, &template_ctx(&not_known))
        .unwrap_or_else(|e| panic!("expected no errors before Job creation, got:\n{e}"));
    let job = create_with(&not_known, &envs, &[]).unwrap_or_else(|e| panic!("{e}"));
    let values = params_with_templates(&not_known, &[], &envs);
    let progress = openjd_model::job::LoopProgress::new(&job.loops[0]).unwrap();
    let err = openjd_model::start_iteration(
        &not_known,
        &values,
        &template_ctx(&not_known),
        &job,
        0,
        &progress,
        &StepInputs::default(),
        0,
    )
    .unwrap_err();
    let body =
        ambiguous_required_step_errors("JobTemplate -> ", "steps[0] -> loop -> steps[0]", false);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'L[0].W' failed in its enablement group:\n{}",
            submission_error(&body)
        )
    );
    let known = jt_ok(&src("until: \"Loop.Iteration >= 0\""), HEADER);
    let err = check_environment_templates(&known, &attached, &template_ctx(&known)).unwrap_err();
    assert_eq!(err.to_string(), submission_error(&body));
}

#[test]
fn a_disabled_entry_with_an_ambiguous_name_declines_each_match_in_a_steps_selection() {
    // §3.2.1 item 3: not an error, before Job creation, at Job creation, or
    // at step input binding, and each `BY_DEFAULT` match is declined.
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: F, type: BOOL, default: false}
steps:
- name: P
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [p]}}}
- name: A
  dependencies: [{environment: X, enableIf: "Param.F"}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: "Steps.P.Output.Ok"
  dependencies: [{dependsOn: P}, {environment: X, enableIf: "false"}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let envs = [attached_x("BY_DEFAULT", ""), attached_x("BY_DEFAULT", "")];
    let attached: Vec<_> = envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    check_environment_templates(&jt, &attached, &template_ctx(&jt))
        .unwrap_or_else(|e| panic!("expected no errors before Job creation, got:\n{e}"));
    let job = create_with(&jt, &envs, &[]).unwrap_or_else(|e| panic!("{e}"));
    let b = advance(
        &jt,
        &envs,
        &[],
        &job,
        "B",
        "P",
        &[("Ok", ExprValue::Bool(true))],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(b.binding, StepBinding::Bound);
    for doc in 0..2 {
        let document = openjd_model::job::Document::EnvironmentTemplate {
            index: doc,
            label: None,
        };
        // P has no entry, so it enters both; A and B decline both.
        assert!(
            step(&job, "P").enters_job_environment(&document, "X"),
            "P {doc}"
        );
        assert!(
            !step(&job, "A").enters_job_environment(&document, "X"),
            "A {doc}"
        );
        assert!(!b.enters_job_environment(&document, "X"), "B {doc}");
    }
}

/// A pending Step whose host selection group is known keeps no Environment
/// host requirements of its own: the group has combined them.
#[test]
fn a_known_host_group_holds_no_environment_host_requirements() {
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{name: V, type: INT, minValue: 1}]
  hostRequirements:
    amounts: [{name: amount.worker.vcpu, max: 4}]
  script: {actions: {onEnter: {command: echo, args: ["E={{Env.Param.V}}"]}}}
steps:
- name: A
  outputVariables: [{name: Num, type: INT}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: D
  parameterSpace:
    taskParameterDefinitions: [{name: X, type: INT, range: "{{range(Steps.A.Output.Num)}}"}]
  dependencies: [{dependsOn: A}, {environment: E, parameters: {V: 2}}]
  script: {actions: {onRun: {command: echo, args: [d]}}}
"#,
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]
name: J
",
    );
    let job = created(&jt, &[]);
    let StepBinding::PendingInputs(p) = &step(&job, "D").binding else {
        panic!("D waits on A's output");
    };
    assert!(matches!(
        p.tasks,
        openjd_model::job::GroupState::Waiting { .. }
    ));
    let openjd_model::job::GroupState::Known(Some(_)) = &p.host_requirements else {
        panic!("D's host group is known: {:?}", p.host_requirements);
    };
    assert!(p.environment_host_requirements.is_empty());
}

/// A `CONTROL_FLOW` Job keeps its Job Environments, and one without any has
/// none (not an empty list).
#[test]
fn a_control_flow_job_keeps_its_job_environments() {
    let header = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
";
    let with = jt_ok(
        r#"
jobEnvironments:
- name: E
  script: {actions: {onEnter: {command: echo}}}
steps:
- name: S
  script: {actions: {onRun: {command: echo}}}
"#,
        header,
    );
    let names: Vec<String> = created(&with, &[])
        .job_environments
        .expect("the Job has its Environment")
        .iter()
        .map(|e| e.name.clone())
        .collect();
    assert_eq!(names, ["E"]);
    let without = jt_ok(
        "
steps:
- name: S
  script: {actions: {onRun: {command: echo}}}
",
        header,
    );
    assert!(created(&without, &[]).job_environments.is_none());
    // With an Environment Template attached, the Job names each
    // Environment's document; without one it names none.
    assert_eq!(created(&with, &[]).job_environment_documents, None);
    let job = create_with(&with, &[attached_x("ALWAYS", "")], &[]).unwrap();
    assert_eq!(
        job.job_environment_documents,
        Some(vec![
            openjd_model::job::Document::EnvironmentTemplate {
                index: 0,
                label: None
            },
            openjd_model::job::Document::JobTemplate,
        ])
    );
}

/// A loop pending at Job creation keeps its body Steps' Environment
/// selections when it is bound later (RFC 0013 §Iterations item 2, RFC 0011
/// `<Environment>` item 3), so each instance enters the Environment with its
/// parameter values.
#[test]
fn a_loop_bound_after_creation_keeps_its_body_environment_selections() {
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  envParameterDefinitions: [{name: V, type: INT}]
  script: {actions: {onEnter: {command: echo, args: ["E={{Env.Param.V}}"]}}}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: L
  dependencies: [{dependsOn: A}]
  enableIf: "Steps.A.Output.Ok"
  loop:
    until: "true"
    maxIterations: 2
    steps:
    - name: B
      dependencies: [{environment: E, parameters: {V: 5}}]
      script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    assert!(matches!(
        job.loops[0].binding,
        openjd_model::job::LoopBinding::PendingInputs(_)
    ));
    let values = params_with_templates(&jt, &[], &[]);
    let ctx = template_ctx(&jt);
    let mut inputs = StepInputs::default();
    let task: TaskOutputs = [("Ok".to_string(), ExprValue::Bool(true))]
        .into_iter()
        .collect();
    inputs
        .add_producer(
            step(&job, "A"),
            ProducerState::Succeeded {
                task_outputs: &[task],
            },
        )
        .unwrap();
    let mut job = job;
    job.loops[0] =
        openjd_model::advance_loop_binding(&jt, &values, &ctx, &job, 0, &inputs).unwrap();
    let progress = openjd_model::job::LoopProgress::new(&job.loops[0]).expect("L is bound");
    let it =
        openjd_model::start_iteration(&jt, &values, &ctx, &job, 0, &progress, &inputs, 0).unwrap();
    assert_eq!(rendered_values(&it.steps[0]), ["JobTemplate/E: V=int:5"]);
}

/// With Environment Templates attached, an error a later binding call finds
/// is shaped as `create_job` shapes its own (Template Schemas §7.4.1): for
/// `Submission`, with its path starting `JobTemplate`. Without them it is
/// for `JobTemplate`.
#[test]
fn a_binding_error_after_creation_is_shaped_as_creation_shapes_it() {
    let jt = jt_ok(
        r#"
jobOutputDefinitions:
- {name: J, type: INT, value: "{{fail('bad output') if Steps.Z.Output.Num < 0 else 1}}"}
steps:
- name: Z
  outputVariables: [{name: Num, type: INT}]
  script: {actions: {onRun: {command: echo, args: [z]}}}
- name: C
  dependencies: [{dependsOn: Z}]
  parameterSpace:
    taskParameterDefinitions: [{name: X, type: INT, range: "{{range(Steps.Z.Output.Num) if Steps.Z.Output.Num > 0 else fail('no items')}}"}]
  script: {actions: {onRun: {command: echo, args: [c]}}}
"#,
        HEADER,
    );
    let att = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: Att
  script: {actions: {onEnter: {command: echo, args: [att]}}}
"#,
    );
    let range_error = |envs: &[EnvironmentTemplate]| {
        let job = create_with(&jt, envs, &[]).unwrap();
        let values = params_with_templates(&jt, &[], envs);
        let mut inputs = StepInputs::default();
        let task: TaskOutputs = [("Num".to_string(), ExprValue::Int(-1))]
            .into_iter()
            .collect();
        inputs
            .add_producer(
                step(&job, "Z"),
                ProducerState::Succeeded {
                    task_outputs: &[task],
                },
            )
            .unwrap();
        let output =
            openjd_model::evaluate_job_output(&jt, &values, &template_ctx(&jt), &job, 0, &inputs)
                .unwrap_err()
                .to_string();
        let binding = advance_step_binding(&jt, &values, &template_ctx(&jt), &job, 1, &inputs, 0)
            .unwrap_err()
            .to_string();
        (binding, output)
    };
    let detail = "\tno items\n  \
         range(Steps.Z.Output.Num) if Steps.Z.Output.Num > 0 else fail('no items')\n  \
         \x20                                                        ^~~~~~~~~~~~~~~~";
    let output = |model: &str, prefix: &str| {
        format!(
            "Model validation error: 1 validation error for {model}\n\
             {prefix}jobOutputDefinitions[0] -> value:\n\
             \tJob output 'J': bad output\n  \
             fail('bad output') if Steps.Z.Output.Num < 0 else 1\n  \
             ^~~~~~~~~~~~~~~~~~"
        )
    };
    // A job output that fails at Job creation is shaped the same way.
    let at_creation = jt_ok(
        r#"
parameterDefinitions:
- {name: Bad, type: INT, default: 1}
jobOutputDefinitions:
- {name: J, type: INT, value: "{{fail('bad output') if Param.Bad > 0 else 1}}"}
steps:
- name: Z
  script: {actions: {onRun: {command: echo, args: [z]}}}
"#,
        HEADER,
    );
    let creation_error = |envs: &[EnvironmentTemplate]| {
        create_with(&at_creation, envs, &[])
            .unwrap_err()
            .to_string()
    };
    let created_output = |model: &str, prefix: &str| {
        format!(
            "Model validation error: 1 validation error for {model}\n\
             {prefix}jobOutputDefinitions[0] -> value:\n\
             \tJob output 'J': bad output\n  \
             fail('bad output') if Param.Bad > 0 else 1\n  \
             ^~~~~~~~~~~~~~~~~~"
        )
    };
    assert_eq!(creation_error(&[]), created_output("JobTemplate", ""));
    assert_eq!(
        creation_error(std::slice::from_ref(&att)),
        created_output("Submission", "JobTemplate -> ")
    );
    assert_eq!(range_error(&[]).1, output("JobTemplate", ""));
    assert_eq!(
        range_error(std::slice::from_ref(&att)).1,
        output("Submission", "JobTemplate -> ")
    );
    assert_eq!(
        range_error(&[]).0,
        format!(
            "Step 'C' failed in its Task enumeration group:\n\
             Model validation error: 1 validation error for JobTemplate\n\
             steps[1] -> parameterSpace -> taskParameterDefinitions[0] -> range:\n{detail}"
        )
    );
    assert_eq!(
        range_error(std::slice::from_ref(&att)).0,
        format!(
            "Step 'C' failed in its Task enumeration group:\n\
             Model validation error: 1 validation error for Submission\n\
             JobTemplate -> steps[1] -> parameterSpace -> taskParameterDefinitions[0] -> range:\n{detail}"
        )
    );
}

/// The loop functions shape their errors as `create_job` does: for
/// `Submission`, with paths starting `JobTemplate`, when the Job was created
/// with Environment Templates attached.
#[test]
fn loop_function_errors_are_shaped_as_creation_shapes_them() {
    use openjd_model::job::{BoundaryOutcome, LoopProgress};
    let jt = jt_ok(
        r#"
parameterDefinitions:
- {name: W, type: BOOL, default: false}
steps:
- name: A
  outputVariables: [{name: Num, type: INT}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: Start
  dependencies: [{dependsOn: A}]
  loop:
    variables: [{name: K, type: INT, initial: "{{10 // Steps.A.Output.Num}}", next: "{{Loop.K}}"}]
    until: "true"
    maxIterations: 2
    steps:
    - name: S1
      script: {actions: {onRun: {command: echo, args: [s]}}}
- name: Iter
  loop:
    until: "true"
    maxIterations: 2
    steps:
    - name: I1
      parameterSpace:
        taskParameterDefinitions: [{name: X, type: INT, range: "{{fail('no range') if Loop.Iteration == 0 else range(1)}}"}]
      script: {actions: {onRun: {command: echo, args: [i]}}}
- name: Body
  loop:
    until: "true"
    maxIterations: 2
    steps:
    - name: P1
      outputVariables: [{name: Num, type: INT}]
      script: {actions: {onRun: {command: echo, args: [p]}}}
    - name: C1
      dependencies: [{dependsOn: P1}]
      parameterSpace:
        taskParameterDefinitions: [{name: X, type: INT, range: "{{range(10 // Steps.P1.Output.Num)}}"}]
      script: {actions: {onRun: {command: echo, args: [c]}}}
- name: Edge
  loop:
    until: "10 // Loop.Iteration > 0"
    maxIterations: 2
    steps:
    - name: E1
      script: {actions: {onRun: {command: echo, args: [e]}}}
- name: Zero
  loop:
    while: "Param.W"
    maxIterations: 2
    steps:
    - name: Z1
      script: {actions: {onRun: {command: echo, args: [z]}}}
  outputVariables:
  - {name: All, type: 'LIST[INT]', collect: APPEND, value: "{{1}}", minLength: 1}
"#,
        HEADER,
    );
    let att = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: Att
  script: {actions: {onEnter: {command: echo, args: [att]}}}
"#,
    );
    let num = |job: &Job, name: &str, n: i64| {
        let mut inputs = StepInputs::default();
        let task: TaskOutputs = [("Num".to_string(), ExprValue::Int(n))]
            .into_iter()
            .collect();
        inputs
            .add_producer(
                step(job, name),
                ProducerState::Succeeded {
                    task_outputs: &[task],
                },
            )
            .unwrap();
        inputs
    };
    // Each function's error, for a Job created with `envs`.
    let errors = |envs: &[EnvironmentTemplate]| -> Vec<String> {
        let job = create_with(&jt, envs, &[]).unwrap();
        let values = params_with_templates(&jt, &[], envs);
        let ctx = template_ctx(&jt);
        let start =
            openjd_model::advance_loop_binding(&jt, &values, &ctx, &job, 0, &num(&job, "A", 0))
                .unwrap_err()
                .to_string();
        let none = StepInputs::default();
        let progress = |li: usize| LoopProgress::new(&job.loops[li]).unwrap();
        let iter =
            openjd_model::start_iteration(&jt, &values, &ctx, &job, 1, &progress(1), &none, 0)
                .unwrap_err()
                .to_string();
        let it = openjd_model::start_iteration(&jt, &values, &ctx, &job, 2, &progress(2), &none, 0)
            .unwrap();
        let mut body_inputs = StepInputs::default();
        let task: TaskOutputs = [("Num".to_string(), ExprValue::Int(0))]
            .into_iter()
            .collect();
        body_inputs
            .add_producer(
                &it.steps[0],
                ProducerState::Succeeded {
                    task_outputs: &[task],
                },
            )
            .unwrap();
        let body = openjd_model::advance_body_step_binding(
            &jt,
            &values,
            &ctx,
            &job,
            2,
            &progress(2),
            &it,
            1,
            &body_inputs,
            0,
        )
        .unwrap_err()
        .to_string();
        let edge = match openjd_model::evaluate_iteration_boundary(
            &jt,
            &values,
            &ctx,
            &job,
            3,
            &progress(3),
            &none,
        ) {
            Err(e) => e.to_string(),
            Ok(BoundaryOutcome::Continue(_) | BoundaryOutcome::Succeeded(_)) => {
                panic!("the until fails")
            }
        };
        let zero = openjd_model::end_without_iterations(&jt, &job, 4, 0)
            .unwrap_err()
            .to_string();
        vec![start, iter, body, edge, zero]
    };
    let paths = [
        "steps[1] -> loop -> variables[0] -> initial",
        "steps[2] -> loop -> steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
        "steps[3] -> loop -> steps[1] -> parameterSpace -> taskParameterDefinitions[0] -> range",
        "steps[4] -> loop -> until",
        "steps[5] -> outputVariables[0] -> minLength",
    ];
    for (e, path) in errors(&[]).iter().zip(paths) {
        assert!(
            e.contains(&format!("1 validation error for JobTemplate\n{path}:\n")),
            "{e}"
        );
    }
    for (e, path) in errors(std::slice::from_ref(&att)).iter().zip(paths) {
        assert!(
            e.contains(&format!(
                "1 validation error for Submission\nJobTemplate -> {path}:\n"
            )),
            "{e}"
        );
    }
}

// ── Host requirements known at template validation ─────────────────

const HR_HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]
name: J
parameterDefinitions:
- {name: Run, type: BOOL, default: true}
";

fn fb1_check_err(body: &str, expected: &[&str]) {
    let src = format!("{HR_HEADER}{body}");
    let err = decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .expect_err("expected a validation error");
    assert_errors(&err.to_string(), "JobTemplate", expected);
}

/// RFC 0011 §Validation item 10: an error that template validation can
/// compute in a Step's own host requirements is reported whatever the
/// Step's `enableIf`, including one over two fields.
#[test]
fn a_steps_own_host_requirement_values_known_at_validation_are_checked_whatever_its_enable_if() {
    for enable_if in ["false", "Param.Run"] {
        for (hr, path, message) in [
            (
                "{amounts: [{name: amount.worker.vcpu, min: '{{5}}', max: '{{2}}'}]}",
                "steps[0] -> hostRequirements -> amounts[0]",
                "min (5) > max (2).",
            ),
            (
                "{amounts: [{name: amount.worker.vcpu, min: '{{5}}', max: 2}]}",
                "steps[0] -> hostRequirements -> amounts[0]",
                "min (5) > max (2).",
            ),
            // A bound that is text with interpolations is read as a number,
            // as Job creation reads it.
            (
                "{amounts: [{name: amount.worker.vcpu, min: '{{5}}.5', max: 2}]}",
                "steps[0] -> hostRequirements -> amounts[0]",
                "min (5.5) > max (2).",
            ),
            (
                "{amounts: [{name: amount.worker.vcpu, min: ' {{3}}{{0}} ', max: '{{2}}'}]}",
                "steps[0] -> hostRequirements -> amounts[0]",
                "min (30) > max (2).",
            ),
            (
                "{attributes: [{name: attr.worker.os.family, allOf: [\"{{'linux'}}\", \"{{'windows'}}\"]}]}",
                "steps[0] -> hostRequirements -> attributes[0] -> allOf",
                "single-valued attribute cannot have more than 1 element.",
            ),
            (
                "{attributes: [{name: attr.worker.os.family, allOf: [\"{{['linux', 'windows']}}\"]}]}",
                "steps[0] -> hostRequirements -> attributes[0] -> allOf",
                "single-valued attribute cannot have more than 1 element.",
            ),
            (
                "{attributes: [{name: custom:attr.a, anyOf: [\"{{null}}\"]}]}",
                "steps[0] -> hostRequirements -> attributes[0] -> anyOf",
                "resolves to no values: every item resolves to null or an empty list. An empty list is not allowed (Template Schemas §3.3.2); to have no requirement, write the field as one expression that resolves to null.",
            ),
            // A literal and a known value, and a known value and text with
            // interpolations, each add a value.
            (
                "{attributes: [{name: attr.worker.os.family, allOf: [linux, \"{{'windows'}}\"]}]}",
                "steps[0] -> hostRequirements -> attributes[0] -> allOf",
                "single-valued attribute cannot have more than 1 element.",
            ),
            (
                "{attributes: [{name: attr.worker.os.family, allOf: [\"{{'linux'}}\", \"x{{Param.Run}}\"]}]}",
                "steps[0] -> hostRequirements -> attributes[0] -> allOf",
                "single-valued attribute cannot have more than 1 element.",
            ),
            // Two literals are reported once, by structure.
            (
                "{attributes: [{name: attr.worker.os.family, allOf: [linux, windows]}]}",
                "steps[0] -> hostRequirements -> attributes[0] -> allOf",
                "single-valued attribute cannot have more than 1 element.",
            ),
            // More than 50 known values (Template Schemas §3.3.2).
            (
                "{attributes: [{name: custom:attr.a, anyOf: [\"{{['v' + string(x) for x in range(30)]}}\", \"{{['w' + string(x) for x in range(30)]}}\", z]}]}",
                "steps[0] -> hostRequirements -> attributes[0] -> anyOf",
                "resolves to at least 61 values, exceeding the maximum of 50 (Template Schemas §3.3.2).",
            ),
        ] {
            fb1_check_err(
                &format!(
                    "steps:\n- name: S\n  enableIf: '{enable_if}'\n  hostRequirements: {hr}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
                ),
                &[&format!("{path}:\n\t{message}")],
            );
        }
    }
}

/// RFC 0011 §Validation item 10: a Step's `anyOf` written as one
/// expression that is always a list of lists, or the empty list, fails
/// wherever Job creation resolves it, so template validation rejects it
/// with Job creation's coercion message in a Step whatever its `enableIf`,
/// and in a loop body Step whatever its loop's `enableIf` and `while`, although Job
/// creation resolves neither when the Step is skipped or the loop runs no
/// iteration.
#[test]
fn a_steps_list_of_lists_attribute_is_rejected_whatever_its_enable_if_or_loop() {
    let expr = "[['linux']] if Job.Name == 'X' else []";
    let hr = format!(
        "hostRequirements: {{attributes: [{{name: custom:attr.a, anyOf: \"{{{{ {expr} }}}}\"}}]}}"
    );
    let message = |path: &str| {
        format!(
            "{path} -> hostRequirements -> attributes[0] -> anyOf:\n\tFailed to parse interpolation \
             expression at [0, {}]. Cannot coerce list[list[string]] | list[nulltype] to \
             list[string]?\n  {expr}\n  ^{}",
            expr.len() + 6,
            "~".repeat(expr.len() - 1)
        )
    };
    for enable_if in ["false", "Param.Run"] {
        fb1_check_err(
            &format!(
                "steps:\n- name: S\n  enableIf: '{enable_if}'\n  {hr}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            ),
            &[&message("steps[0]")],
        );
    }
    for (enable_if, loop_condition) in [
        ("true", "while: 'false'"),
        ("true", "while: 'Param.Run'"),
        ("false", "until: 'true'"),
    ] {
        fb1_check_err(
            &format!(
                "steps:\n- name: L\n  enableIf: '{enable_if}'\n  loop:\n    {loop_condition}\n    maxIterations: 2\n    steps:\n    - name: B\n      {hr}\n      script: {{actions: {{onRun: {{command: x}}}}}}\n"
            ),
            &[&message("steps[0] -> loop -> steps[0]")],
        );
    }
}

/// RFC 0011 `<Environment>` item 3 ("Before Job creation") and Template
/// Schemas §4 `CONTROL_FLOW` rule 3: a Job Environment's host requirements
/// are never a value that Job creation may not evaluate, since Job creation
/// resolves them for a Step or once for the Job whatever any Step's
/// `enableIf`. So an error in them that holds whatever the Environment's
/// values, in their resolved values or a type error, among them an
/// `anyOf` that is always a list of lists, is reported at template
/// validation, once, whether a Step known to be enabled, only a Step not
/// known to be enabled, only a loop body Step, or no Step may enter the
/// Environment.
#[test]
fn a_job_environments_host_requirements_are_checked_whatever_any_steps_enable_if() {
    let step = |name: &str, enable_if: &str, entry: &str| {
        format!(
            "- name: {name}\n{enable_if}{entry}  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let body_step = |enable_if: &str, condition: &str| {
        format!(
            "- name: L\n{enable_if}  loop:\n    {condition}\n    maxIterations: 2\n    steps:\n    - name: B\n      dependencies: [{{environment: E}}]\n      script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let request = "  dependencies: [{environment: E}]\n";
    let request_if =
        |enable_if: &str| format!("  dependencies: [{{environment: E, enableIf: {enable_if}}}]\n");
    let pending = "  enableIf: Param.Run\n";
    let braces = "  dependencies: [{environment: '{{\\\"E\\\" if Param.Run else \\\"X\\\"}}', required: false}]\n";
    // The Environment E's fields other than its name and variables, and the
    // Steps: those a Step not known to be enabled may enter, those a Step
    // known to be enabled is known to enter, and those no Step may enter.
    let cases = [
        ("  activation: BY_DEFAULT\n", step("T", pending, "")),
        ("  activation: ON_REQUEST\n", step("T", pending, request)),
        (
            "  activation: ON_REQUEST\n",
            format!(
                "{}{}",
                step("T", pending, request),
                step("S", "", &request_if("Param.Run"))
            ),
        ),
        ("  exclusiveGroup: G\n", step("S", pending, "")),
        ("  exclusiveGroup: G\n", step("S", "", "")),
        (
            "  activation: ALWAYS\n  enableIf: Param.Run\n",
            step("T", pending, ""),
        ),
        ("  activation: ON_REQUEST\n", step("T", pending, braces)),
        ("  activation: BY_DEFAULT\n", step("S", "", "")),
        ("  activation: ON_REQUEST\n", step("S", "", request)),
        ("  enableIf: 'false'\n", step("T", pending, "")),
        ("", step("T", pending, &request_if("'false'"))),
        // Only a loop body Step requests E: the loop may be skipped, or may
        // run no iteration.
        (
            "  activation: ON_REQUEST\n",
            body_step("  enableIf: Param.Run\n", "until: 'true'"),
        ),
        (
            "  activation: ON_REQUEST\n",
            body_step("", "while: 'false'"),
        ),
    ];
    // An attribute's `anyOf` written as one expression that is a list of
    // lists whatever `Param.Run` is, which Job creation fails to coerce
    // wherever it resolves the requirements (§4 `<Environment>` items 5
    // and 7).
    let list_of_lists = "[[\"a\"] if Param.Run else [\"b\"]]";
    let list_of_lists_hr =
        format!("attributes: [{{name: custom:attr.a, anyOf: '{{{{{list_of_lists}}}}}'}}]");
    let list_of_lists_message = format!(
        "jobEnvironments[0] -> hostRequirements -> attributes[0] -> anyOf:\n\tFailed to parse \
         interpolation expression at [0, {}]. Cannot coerce list[list[string]] to \
         list[string]?\n  {list_of_lists}\n  ^{}",
        list_of_lists.len() + 4,
        "~".repeat(list_of_lists.len() - 1)
    );
    for (hr, message) in [
        (list_of_lists_hr.as_str(), list_of_lists_message.as_str()),
        (
            "amounts: [{name: amount.custom, min: '{{-1}}'}]",
            "jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tmust be non-negative.",
        ),
        (
            "attributes: [{name: custom:attr.a, anyOf: [\"{{null}}\"]}]",
            "jobEnvironments[0] -> hostRequirements -> attributes[0] -> anyOf:\n\tresolves to no values: every item resolves to null or an empty list. An empty list is not allowed (Template Schemas §3.3.2); to have no requirement, write the field as one expression that resolves to null.",
        ),
        (
            "attributes: [{name: custom:attr.a, anyOf: '{{[]}}'}]",
            "jobEnvironments[0] -> hostRequirements -> attributes[0] -> anyOf:\n\tresolves to an empty list. An empty list is not allowed; an expression that resolves to null omits the field instead (Template Schemas §3.3.2).",
        ),
        (
            "amounts: [{name: amount.custom, min: '{{[1]}}'}]",
            "jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tFailed to parse interpolation expression at [0, 7]. Cannot coerce list[int] to float?\n  [1]\n  ^~~",
        ),
    ] {
        for (fields, steps) in &cases {
            fb1_check_err(
                &format!(
                    "jobEnvironments:\n- name: E\n{fields}  hostRequirements:\n    {hr}\n  variables: {{V: v}}\nsteps:\n{steps}"
                ),
                &[message],
            );
        }
    }
}

/// A Job Environment's non-literal `default` that a Step known to be
/// enabled takes is deferred only when a Step not known to be enabled may
/// take it too (Template Schemas §4 `CONTROL_FLOW` rule 3): a Step whose
/// entry for the Environment is disabled may not. S, known to be enabled,
/// takes N's `default`, which ENV_PARAMS checks for S because E's `enableIf`
/// reads S's literal value for M, which does not convert, so it is not
/// evaluated (§3.2.2 item 2), but S is not known to enter E.
#[test]
fn a_default_is_deferred_only_for_a_step_that_may_enter_its_environment() {
    let template = |t_entry: &str| {
        format!(
            "parameterDefinitions:\n- {{name: Run, type: BOOL, default: true}}\njobEnvironments:\n- name: E\n  enableIf: Env.Param.M > 0\n  envParameterDefinitions:\n  - {{name: N, type: INT, default: '{{{{1 // 0}}}}'}}\n  - {{name: M, type: INT, default: 1}}\n  variables: {{V: v}}\nsteps:\n- name: S\n  dependencies: [{{environment: E, parameters: {{M: abc}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: T\n  enableIf: Param.Run\n  dependencies: [{t_entry}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let m_error =
        "steps[0] -> dependencies[0] -> parameters -> M:\n\tis not a valid INT value: Cannot parse 'abc' as integer";
    check_err(
        &template("{environment: E, enableIf: 'false'}"),
        &[
            "jobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tcould not be resolved as a value of type INT: Division by zero\n  1 // 0\n  ~~^~~~",
            m_error,
        ],
    );
    check_err(&template("{environment: E}"), &[m_error]);
}

/// RFC 0011 `<Environment>` item 3 ("Before Job creation") and Template
/// Schemas §4.5 item 2: a Job Environment's non-literal parameter `default`
/// that fails to resolve or convert is reported at template validation only
/// when a Step known to be enabled takes it, and otherwise for each Step
/// that takes it, in its Environment selection. Where no Step known to be
/// enabled takes it, a type error is left to those Steps too.
#[test]
fn a_job_environment_default_is_checked_only_for_a_step_known_to_take_it() {
    let template = |default: &str, enable_if: &str, entry: &str| {
        format!(
            "parameterDefinitions:\n- {{name: F, type: BOOL, default: false}}\njobEnvironments:\n- name: E\n  envParameterDefinitions:\n  - {{name: N, type: INT, default: '{default}'}}\n  variables: {{V: v}}\nsteps:\n- name: S\n{enable_if}{entry}  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let path = "jobEnvironments[0] -> envParameterDefinitions[0] -> default";
    let supplies = "  dependencies: [{environment: E, parameters: {N: 1}}]\n";
    for (default, message) in [
        (
            "{{1 // 0}}",
            "could not be resolved as a value of type INT: Division by zero\n  1 // 0\n  ~~^~~~",
        ),
        (
            "{{\"abc\"}}",
            "could not be resolved as a value of type INT: Cannot convert 'abc' to int: invalid digit found in string\n  \"abc\"\n  ^~~~~",
        ),
    ] {
        // Taken by a Step known to be enabled.
        check_err(&template(default, "", ""), &[&format!("{path}:\n\t{message}")]);
        // Not known to be taken: the Step may be skipped, or supplies N.
        for (enable_if, entry) in [
            ("  enableIf: Param.F\n", ""),
            ("  enableIf: 'false'\n", ""),
            ("", supplies),
        ] {
            jt_ok(&template(default, enable_if, entry), HEADER);
        }
    }
    // Then a Step that takes it fails at Job creation, and one skipped
    // never does.
    let jt = jt_ok(&template("{{1 // 0}}", "  enableIf: Param.F\n", ""), HEADER);
    created(&jt, &[("F", "false")]);
    assert_errors(
        &create_with(&jt, &[], &[("F", "true")]).unwrap_err().to_string(),
        "JobTemplate",
        &[&format!(
            "{path}:\n\tfor Step 'S', which does not supply this parameter: could not be resolved as a value of type INT: Division by zero\n  1 // 0\n  ~~^~~~"
        )],
    );
    // A type error is reported where a Step known to be enabled takes it,
    // and otherwise left to the Steps that take it.
    check_err(
        &template("{{[1]}}", "", ""),
        &[&format!(
            "{path}:\n\tcould not be resolved as a value of type INT: Cannot coerce list[int] to int\n  [1]\n  ^~~"
        )],
    );
    jt_ok(&template("{{[1]}}", "  enableIf: 'false'\n", ""), HEADER);
    // K, known to be enabled, is not known to enter E, but certainly uses
    // N's default for E's `enableIf`, which reads it (§7.4.2), so the
    // default is checked as without CONTROL_FLOW, which reports its type
    // error, even where T, which is not known to be enabled, may take it
    // (Template Schemas §4 CONTROL_FLOW rule 3).
    let read = |steps: &str| {
        format!(
            "parameterDefinitions:\n- {{name: F, type: BOOL, default: false}}\njobEnvironments:\n- name: E\n  enableIf: \"Env.Param.N > 0\"\n  envParameterDefinitions:\n  - {{name: N, type: INT, default: '{{{{[1]}}}}'}}\n  variables: {{V: v}}\n- name: Y\n  envParameterDefinitions:\n  - {{name: N, type: INT, default: 1}}\n  variables: {{W: w}}\nsteps:\n- name: K\n  script: {{actions: {{onRun: {{command: x}}}}}}\n{steps}"
        )
    };
    let type_error = format!(
        "{path}:\n\tcould not be resolved as a value of type INT: Cannot coerce list[int] to int\n  [1]\n  ^~~"
    );
    let t = |entry: &str| {
        read(&format!(
            "- name: T\n  enableIf: Param.F\n{entry}  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        ))
    };
    check_err(&read(""), &[&type_error]);
    // T may take it: it has no entry, or one that gives N no value, or
    // one that is not known to be enabled, or one for another Environment.
    for entry in [
        "",
        "  dependencies: [{environment: E}]\n",
        "  dependencies: [{environment: E, enableIf: Param.F, parameters: {N: 1}}]\n",
        "  dependencies: [{environment: Y, parameters: {N: 1}}]\n",
    ] {
        check_err(&t(entry), &[&type_error]);
    }
    // K does not use the default for E's `enableIf` when it supplies N, or
    // when its entry for E is not known to be enabled, or declines E; then
    // T, which may take it, leaves it to Job creation.
    let k = |k_entry: &str| {
        read("- name: T\n  enableIf: Param.F\n  script: {actions: {onRun: {command: x}}}\n")
            .replace(
                "- name: K\n  script",
                &format!("- name: K\n{k_entry}  script"),
            )
    };
    for k_entry in [
        "  dependencies: [{environment: E, parameters: {N: 1}}]\n",
        "  dependencies: [{environment: E, enableIf: Param.F}]\n",
        "  dependencies: [{environment: E, enableIf: 'false'}]\n",
    ] {
        jt_ok(&k(k_entry), HEADER);
    }
    // S, known to be enabled, is known to take N's default of a BY_DEFAULT
    // E even with T present: its entry for another Environment does not
    // give E's N a value.
    let other = "parameterDefinitions:\n- {name: F, type: BOOL, default: false}\njobEnvironments:\n- name: E\n  envParameterDefinitions:\n  - {name: N, type: INT, default: '{{[1]}}'}\n  variables: {V: v}\n- name: Y\n  envParameterDefinitions:\n  - {name: N, type: INT, default: 1}\n  variables: {W: w}\nsteps:\n- name: S\n  dependencies: [{environment: Y, parameters: {N: 1}}]\n  script: {actions: {onRun: {command: x}}}\n- name: T\n  enableIf: Param.F\n  script: {actions: {onRun: {command: x}}}\n";
    check_err(other, &[&type_error]);
    // T's entry gives N a value, so T cannot take it.
    check_err(
        &t("  dependencies: [{environment: E, parameters: {N: 1}}]\n"),
        &[&type_error],
    );
    // K is known to take N's default of an ALWAYS E whatever E's `enableIf`,
    // which cannot disable it (§3.2.2 item 6, §7.4.2 case 4), so it is
    // checked as without CONTROL_FLOW even where T may take it; with only T
    // it is left to T, and with K's entry giving N a value K does not take
    // it.
    let always = |k_entry: &str| {
        format!(
            "parameterDefinitions:\n- {{name: F, type: BOOL, default: false}}\njobEnvironments:\n- name: E\n  activation: ALWAYS\n  enableIf: Param.F\n  envParameterDefinitions:\n  - {{name: N, type: INT, default: '{{{{[1]}}}}'}}\n  variables: {{V: v}}\nsteps:\n- name: K\n{k_entry}  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: T\n  enableIf: Param.F\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    check_err(&always(""), &[&type_error]);
    check_err(
        &always("  dependencies: [{environment: E}]\n"),
        &[&type_error],
    );
    jt_ok(
        &always("  dependencies: [{environment: E, parameters: {N: 1}}]\n"),
        HEADER,
    );
    jt_ok(
        &always("").replace("- name: K\n", "- name: K\n  enableIf: Param.F\n"),
        HEADER,
    );
}

/// A Step that is not known to be enabled may take a `default` unless one
/// of its entries for the Environment both gives the parameter a value and
/// has an `enableIf` that is absent or known to be `true` (Template Schemas
/// §4 `CONTROL_FLOW` rule 3). Here K, known to be enabled, takes N's
/// default without being known to enter E: its entry gives M, which E's
/// `enableIf` reads, a literal that does not convert, so job creation does
/// not evaluate that `enableIf` for K (§3.2.2 item 2) and resolves every
/// value of K's. N's default is then deferred exactly when T may take it.
#[test]
fn a_step_not_known_to_be_enabled_cannot_take_a_default_its_enabled_entry_supplies() {
    let src = |t_entry: &str| {
        format!(
            "parameterDefinitions:\n- {{name: F, type: BOOL, default: false}}\njobEnvironments:\n- name: E\n  enableIf: \"Env.Param.M > 0\"\n  envParameterDefinitions:\n  - {{name: M, type: INT, default: 1}}\n  - {{name: N, type: INT, default: '{{{{[1]}}}}'}}\n  variables: {{V: v}}\nsteps:\n- name: K\n  dependencies: [{{environment: E, parameters: {{M: abc}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: T\n  enableIf: Param.F\n  dependencies: [{t_entry}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let m = "steps[0] -> dependencies[0] -> parameters -> M:\n\tis not a valid INT value: Cannot parse 'abc' as integer";
    let n = "jobEnvironments[0] -> envParameterDefinitions[1] -> default:\n\tcould not be resolved as a value of type INT: Cannot coerce list[int] to int\n  [1]\n  ^~~";
    // T's entry gives N a value and is enabled, so T cannot take N's
    // default: only K does, and it is checked in full.
    check_err(&src("{environment: E, parameters: {N: 1}}"), &[n, m]);
    // T may take it: its entry that gives N a value is not known to be
    // enabled, or names another Environment, or gives N no value.
    for t_entry in [
        "{environment: E, enableIf: Param.F, parameters: {N: 1}}",
        "{environment: E, parameters: {M: 1}}",
    ] {
        check_err(&src(t_entry), &[m]);
    }
}

/// What a field whose values are checked only for the Steps that take it
/// (a Job Environment's non-literal `default`) reports at template
/// validation when no Step known to be enabled takes it: what an
/// evaluation that a Step may skip reports (a parse error, a name that
/// resolves nowhere, an exceeded budget), but not an error in its types or
/// in evaluating known values.
#[test]
fn a_field_checked_per_step_reports_only_names_that_resolve_nowhere_otherwise() {
    let template = |ty: &str, default: &str| {
        format!(
            "parameterDefinitions:\n- {{name: S, type: STRING, default: x}}\n- {{name: N, type: INT, default: 1}}\n- {{name: L, type: 'LIST[INT]', default: [1]}}\njobEnvironments:\n- name: E\n  envParameterDefinitions:\n  - {{name: V, type: {ty}, default: '{default}'}}\n  variables: {{X: x}}\nsteps:\n- name: S\n  enableIf: 'false'\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    // Evaluation of known values: left to the Steps that take it.
    for (ty, default) in [
        ("INT", "{{1 // 0}}"),
        ("INT", "{{int(\"abc\")}}"),
        ("BOOL", "{{bool(\"maybe\")}}"),
        ("'LIST[INT]'", "{{[1, 2][::0]}}"),
        ("INT", "{{9223372036854775807 + 1}}"),
        ("FLOAT", "{{1e308 * 10.0}}"),
        ("INT", "{{[1][5]}}"),
        // A type static checking finds only from a literal's value, next to
        // a value error: the two evaluations fail differently.
        (
            "'LIST[STRING]'",
            "{{re_findall(\"v1.2\", \"v([0-9]+)[.]([0-9]+)\")[0] + [string(1 // 0)]}}",
        ),
        ("INT", "{{len(range_expr(\"1-5\")[::-1] * 2) + 1 // 0}}"),
        // The target type is part of evaluation: arguments and list elements
        // that convert to their targets, as at Job creation.
        ("INT", "{{abs(\"5\")}}"),
        ("'LIST[STRING]'", "{{[Param.S, Param.N]}}"),
        ("'LIST[STRING]'", "{{[\"a\", 1]}}"),
        ("'LIST[INT]'", "{{range(Param.S)}}"),
        // A budget only the deferred evaluation reaches, past where the
        // ordinary one stops.
        (
            "INT",
            "{{len([1 // 0 for x in range(1000000)] if Param.N > 5 else [1])}}",
        ),
        ("INT", "{{len([1 // 0 for x in range(1000000)])}}"),
        ("INT", "{{\"abc\"}}"),
        ("INT", "{{Param.N + (1 // 0)}}"),
        ("INT", "{{int(Param.S)}}"),
        ("INT", "{{Param.N + int(\"Param.N\")}}"),
        ("'LIST[INT]'", "{{Param.L[::0]}}"),
        ("INT", "{{len(\"éééééééééééééééé\" + string(1 // 0))}}"),
        // Valid expressions whose type depends on a literal's value, which
        // static type checking alone would reject.
        (
            "'LIST[STRING]'",
            "{{re_findall(\"v1.2\", \"v([0-9]+)[.]([0-9]+)\")[0] + [\"x\"]}}",
        ),
        ("INT", "{{len(range_expr(\"1-5\")[::-1] * 2)}}"),
    ] {
        jt_ok(&template(ty, default), HEADER);
    }
    // Its types, which an evaluation that a Step may skip does not report
    // (Expression Language, "Names that Resolve Nowhere"): left to the
    // Steps that take it too.
    for (ty, default) in [
        ("INT", "{{Param.S + 1}}"),
        ("INT", "{{len(Param.N)}}"),
        ("INT", "{{Param.L}}"),
        ("INT", "{{\"a\" + 1}}"),
        ("INT", "{{len(1)}}"),
        ("INT", "{{fail(\"x\")}}"),
        ("INT", "{{[1][5] + len(Param.N)}}"),
        ("INT", "{{1 if false else \"a\" + 1}}"),
        // A name that resolves nowhere after a value error, which the
        // evaluation stops at first.
        ("INT", "{{1 // 0 + nope}}"),
    ] {
        jt_ok(&template(ty, default), HEADER);
    }
    // A name that resolves nowhere: reported whatever.
    check_err(
        &template("INT", "{{nope}}"),
        &["jobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tFailed to parse interpolation expression at [0, 8]. Undefined variable: 'nope'.\n  nope\n  ^~~~"],
    );
    // A Job Environment's host requirements are not such a field: Job
    // creation resolves them for a Step or once for the Job whatever any
    // Step's `enableIf`, so an error in evaluating known values is reported
    // (Template Schemas §4 `CONTROL_FLOW` rule 3).
    for (min, message) in [
        (
            "{{1 // 0}}",
            "Failed to parse interpolation expression at [0, 10]. Division by zero\n  1 // 0\n  ~~^~~~",
        ),
        (
            "{{[1][5]}}",
            "Failed to parse interpolation expression at [0, 10]. Index 5 out of bounds for list of length 1\n  [1][5]\n  ~~~^~~",
        ),
        (
            "{{float(\"x\")}}",
            "Failed to parse interpolation expression at [0, 14]. Cannot convert 'x' to float\n  float(\"x\")\n  ^~~~~~~~~~",
        ),
    ] {
        fb1_check_err(
            &format!(
                "jobEnvironments:\n- name: E\n  hostRequirements:\n    amounts: [{{name: amount.custom, min: '{min}'}}]\n  variables: {{X: x}}\nsteps:\n- name: S\n  enableIf: 'false'\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            ),
            &[&format!(
                "jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\t{message}"
            )],
        );
    }
}

/// A Step that enters a Job Environment and supplies one of its parameters
/// still takes the default of another, which is then checked at template
/// validation. A default no Step takes gets only the check of a value that
/// job creation may not evaluate, with or without CONTROL_FLOW (Template
/// Schemas §4.5 item 2).
#[test]
fn a_default_is_checked_for_each_parameter_a_known_step_takes() {
    let body = |entry: &str| {
        format!(
            "jobEnvironments:\n- name: E\n  envParameterDefinitions:\n  - {{name: N, type: INT, default: '{{{{1 // 0}}}}'}}\n  - {{name: M, type: INT}}\n  variables: {{X: x}}\nsteps:\n- name: S\n  dependencies: [{{environment: E, parameters: {entry}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let error = "jobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tcould not be resolved as a value of type INT: Division by zero\n  1 // 0\n  ~~^~~~";
    check_err(&body("{M: 1}"), &[error]);
    jt_ok(&body("{M: 1, N: 2}"), HEADER);
    let env_params_only =
        "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, ENV_PARAMS]\nname: J\n";
    let src = format!("{env_params_only}{}", body("{M: 1}"));
    let err = decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .expect_err("expected a validation error");
    assert_errors(&err.to_string(), "JobTemplate", &[error]);
    jt_ok(&body("{M: 1, N: 2}"), env_params_only);
}

/// An Environment Template's non-literal `default`, which no Step is known
/// to take, gets only the check of a value that job creation may not
/// evaluate (Template Schemas §4.5 item 2): an error in evaluating it is
/// left to job creation, and a name that resolves nowhere is reported.
#[test]
fn an_environment_templates_default_is_checked_as_job_creation_may_not_evaluate_it() {
    let decode = |default: &str| {
        openjd_model::decode_environment_template(
            yaml(&format!(
                "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_PARAMS]\nenvironment:\n  name: X\n  envParameterDefinitions:\n  - {{name: N, type: INT, default: '{default}'}}\n  variables: {{V: v}}\n"
            )),
            Some(ALLOW),
            &CallerLimits::default(),
        )
    };
    decode("{{1 // 0}}").unwrap_or_else(|e| panic!("{e}"));
    assert_errors(
        &decode("{{nope}}").unwrap_err().to_string(),
        "EnvironmentTemplate",
        &["environment -> envParameterDefinitions[0] -> default:\n\tFailed to parse interpolation expression at [0, 8]. Undefined variable: 'nope'.\n  nope\n  ^~~~"],
    );
}

/// `check_environment_templates` checks the single-wrap-layer rule only for
/// a Step known to be enabled, and one that is not neither heads nor joins
/// the error of the Steps with the same layers (RFC 0011 `<Environment>`
/// item 3). Here `S0` is not known to be enabled and `S1` is, with the same
/// two layers: the error names `S1` alone, whichever comes first.
#[test]
fn check_environment_templates_checks_wrap_layers_of_known_enabled_steps_only() {
    let wrap = "  script:\n    actions:\n      onWrapEnvEnter: {command: echo, args: [x]}\n      onWrapTaskRun: {command: echo, args: [x]}\n      onWrapEnvExit: {command: echo, args: [x]}\n";
    let attached = env_ok(&format!(
        "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_PARAMS, WRAP_ACTIONS]\nenvironment:\n  name: W\n{wrap}"
    ));
    let step = |name: &str, enable_if: &str| {
        format!("- name: {name}\n{enable_if}  script: {{actions: {{onRun: {{command: x}}}}}}\n")
    };
    let s0 = step("S0", "  enableIf: \"Param.On\"\n");
    let s1 = step("S1", "");
    for (steps, at) in [(format!("{s0}{s1}"), 1), (format!("{s1}{s0}"), 0)] {
        let jt = jt_ok(
            &format!(
                "parameterDefinitions:\n- {{name: On, type: BOOL, default: true}}\njobEnvironments:\n- name: J\n{wrap}steps:\n{steps}"
            ),
            WRAP_HEADER,
        );
        let attached = [AttachedEnvironmentTemplate::new(&attached)];
        let err = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap_err();
        assert_errors(
            &err.to_string(),
            "Submission",
            &[&format!(
                "JobTemplate -> steps[{at}]:\n\tits Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W' (EnvironmentTemplate[0]), 'J'. A Session may have at most one Environment defining wrap hooks (RFC 0008)."
            )],
        );
    }
}

/// A body Step instance that takes its loop over the memory limit
/// (`max_loop_memory_bytes`, an openjd-rs limit) as it is bound fails with
/// the error shaped for the Submission when Environment Templates are
/// attached, as every other instance error is.
#[test]
fn a_loop_memory_error_names_the_submission_with_attached_environments() {
    let jt = jt_ok(
        r#"
steps:
- name: L
  loop:
    until: "true"
    maxIterations: 1
    steps:
    - name: B
      script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let w = env_ok(
        r#"
specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: W
  script: {actions: {onEnter: {command: echo, args: [w]}}}
"#,
    );
    let envs = [w];
    let job = create_with(&jt, &envs, &[]).unwrap();
    let values = params_with_templates(&jt, &[], &envs);
    let progress = openjd_model::job::LoopProgress::new(&job.loops[0]).unwrap();
    let mut ctx = template_ctx(&jt);
    ctx.caller_limits.max_loop_memory_bytes = Some(1);
    let err = openjd_model::start_iteration(
        &jt,
        &values,
        &ctx,
        &job,
        0,
        &progress,
        &StepInputs::default(),
        0,
    )
    .unwrap_err();
    // B's table, `[]`, is a 64-byte slot, held 8 times while its Task runs.
    assert_eq!(
        err.to_string(),
        "Step 'L[0].B' failed in its remaining group:\nModel validation error: 1 validation \
         error for Submission\nJobTemplate -> steps[0] -> loop -> steps[0]:\n\tLoop 'L': the \
         loop variable and loop output values of iteration 0, with the symbol tables of its body \
         Step instances so far, take 512 bytes of memory, counting each copy this implementation \
         holds, over its limit of 1 byte."
    );
}

/// A Job Environment whose `enableIf` is an expression known to be `true`
/// is known to be entered by a Step known to be enabled, as one with none
/// is (Template Schemas §4, after item 10; §7.6 rule 5), so its host
/// requirements are checked even beside a Step not known to be enabled.
#[test]
fn a_job_environment_enable_if_known_to_be_true_is_known_to_be_entered() {
    fb1_check_err(
        "jobEnvironments:\n- name: E\n  enableIf: Param.Run or true\n  hostRequirements:\n    amounts: [{name: amount.custom, min: '{{-1}}'}]\n  variables: {V: v}\nsteps:\n- name: S\n  script: {actions: {onRun: {command: x}}}\n- name: T\n  enableIf: Param.Run\n  script: {actions: {onRun: {command: x}}}\n",
        &["jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tmust be non-negative."],
    );
}

// ── Decisions kept on the Step when its selection is applied later ──

/// The template of the tests below: `B` requests `E`, whose `custom:attr.e`
/// resolves to nothing, and not `G`, names a missing optional Environment,
/// and has a requirement of its own and a Step Environment that wait on
/// `P`.
fn decisions_after_creation(steps: &str) -> JobTemplate {
    jt_ok(
        &format!(
            r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  hostRequirements:
    attributes: [{{name: custom:attr.e, anyOf: '{{{{null}}}}'}}, {{name: custom:attr.f, anyOf: [f]}}]
  script: {{actions: {{onEnter: {{command: echo, args: [e]}}}}}}
- name: G
  activation: ON_REQUEST
  script: {{actions: {{onEnter: {{command: echo, args: [g]}}}}}}
steps:
{steps}"#
        ),
        HEADER,
    )
}

/// `B`'s fields, indented by `indent`.
fn decisions_step_b(indent: &str) -> String {
    [
        "- name: B",
        "  dependencies: [{dependsOn: P}, {environment: E}, {environment: Missing, required: false}]",
        "  hostRequirements:",
        "    attributes: [{name: custom:attr.b, anyOf: \"{{null if Steps.P.Output.Go else ['b']}}\"}, {name: custom:attr.c, anyOf: [c]}]",
        "  stepEnvironments:",
        "  - {name: SB, enableIf: \"Steps.P.Output.Go\", script: {actions: {onEnter: {command: echo, args: [x]}}}}",
        "  script: {actions: {onRun: {command: echo, args: [b]}}}",
    ]
    .iter()
    .map(|l| format!("{indent}{l}\n"))
    .collect()
}

/// `P`'s fields, indented by `indent`.
fn decisions_step_p(indent: &str) -> String {
    [
        "- name: P",
        "  outputVariables: [{name: Go, type: BOOL}]",
        "  script: {actions: {onRun: {command: echo, args: [p]}}}",
    ]
    .iter()
    .map(|l| format!("{indent}{l}\n"))
    .collect()
}

/// `P` succeeded with `Go: true`.
fn p_succeeded(p: &Step) -> StepInputs {
    let task: TaskOutputs = [("Go".to_string(), ExprValue::Bool(true))]
        .into_iter()
        .collect();
    let mut inputs = StepInputs::default();
    inputs
        .add_producer(
            p,
            ProducerState::Succeeded {
                task_outputs: &[task],
            },
        )
        .unwrap();
    inputs
}

/// What `B` keeps once bound: `E` and `SB` entered (`G`, which it does not
/// request, is not considered), the missing optional entry, and its own
/// discarded requirement before `E`'s.
fn assert_b_bound(b: &Step) {
    assert_eq!(b.binding, StepBinding::Bound);
    assert_eq!(
        statuses_of(b, false),
        Some(vec![
            ("E".to_string(), EnvironmentStatus::Entered),
            ("SB".to_string(), EnvironmentStatus::Entered),
        ])
    );
    let not_found: Vec<(usize, &str)> = b
        .environment_statuses
        .as_ref()
        .unwrap()
        .optional_entries_not_found
        .iter()
        .map(|n| (n.step_template_dependency_index, n.environment.as_str()))
        .collect();
    assert_eq!(not_found, [(2, "Missing")]);
    assert_eq!(
        discarded_of(b),
        [
            (None, "custom:attr.b".to_string()),
            (Some("E".to_string()), "custom:attr.e".to_string()),
        ]
    );
    // It enters E of the two Job Environments.
    assert!(b.enters_job_environment(&openjd_model::job::Document::JobTemplate, "E"));
    assert!(!b.enters_job_environment(&openjd_model::job::Document::JobTemplate, "G"));
}

/// A top-level Step whose selection is applied at Job creation but whose
/// host selection and remaining groups wait keeps the selection's
/// decisions, and adds its own discarded requirement and its Step
/// Environment when a later binding call evaluates those groups.
#[test]
fn a_steps_decisions_made_at_a_later_binding_call_are_kept_on_it() {
    let jt = decisions_after_creation(&(decisions_step_p("") + &decisions_step_b("")));
    let job = created(&jt, &[]);
    let b = step(&job, "B");
    assert!(matches!(b.binding, StepBinding::PendingInputs(_)));
    assert_eq!(
        statuses_of(b, false),
        Some(vec![("E".to_string(), EnvironmentStatus::Entered)])
    );
    assert_eq!(
        discarded_of(b),
        [(Some("E".to_string()), "custom:attr.e".to_string())]
    );
    let values = params_with_templates(&jt, &[], &[]);
    let bound = advance_step_binding(
        &jt,
        &values,
        &template_ctx(&jt),
        &job,
        index(&job, "B"),
        &p_succeeded(step(&job, "P")),
        0,
    )
    .unwrap();
    assert_b_bound(&bound);
    // It reads back from its JSON.
    let json = serde_json::to_string(&bound).unwrap();
    let read: Step = serde_json::from_str(&json).unwrap();
    assert_eq!(read, bound);
}

/// A loop body Step instance applies its Step's selection when its
/// iteration starts, keeping its decisions, and adds its own discarded
/// requirement and its Step Environment when it is bound.
#[test]
fn a_body_step_instances_decisions_are_kept_on_it() {
    let body = decisions_step_p("    ") + &decisions_step_b("    ");
    let jt = decisions_after_creation(&format!(
        "- name: L\n  loop:\n    until: \"true\"\n    maxIterations: 1\n    steps:\n{body}"
    ));
    let job = created(&jt, &[]);
    let values = params_with_templates(&jt, &[], &[]);
    let ctx = template_ctx(&jt);
    let progress = openjd_model::job::LoopProgress::new(&job.loops[0]).unwrap();
    let none = StepInputs::default();
    let it =
        openjd_model::start_iteration(&jt, &values, &ctx, &job, 0, &progress, &none, 0).unwrap();
    let b = &it.steps[1];
    assert!(matches!(b.binding, StepBinding::PendingInputs(_)));
    assert_eq!(
        statuses_of(b, false),
        Some(vec![("E".to_string(), EnvironmentStatus::Entered)])
    );
    assert_eq!(
        discarded_of(b),
        [(Some("E".to_string()), "custom:attr.e".to_string())]
    );
    let bound = openjd_model::advance_body_step_binding(
        &jt,
        &values,
        &ctx,
        &job,
        0,
        &progress,
        &it,
        1,
        &p_succeeded(&it.steps[0]),
        0,
    )
    .unwrap();
    assert_b_bound(&bound);
}

/// A Step's selection with errors keeps neither statuses nor the entered
/// Environments' discarded requirements: `E`, whose requirement resolves to
/// nothing, is entered, but the values for `F` fail.
#[test]
fn a_selection_with_errors_keeps_no_discarded_requirements() {
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  hostRequirements:
    attributes: [{name: custom:attr.e, anyOf: '{{null}}'}, {name: custom:attr.f, anyOf: [f]}]
  script: {actions: {onEnter: {command: echo, args: [e]}}}
- name: F
  activation: ON_REQUEST
  envParameterDefinitions: [{name: V, type: INT, minValue: 1}]
  script: {actions: {onEnter: {command: echo, args: [f]}}}
steps:
- name: A
  outputVariables: [{name: Ok, type: BOOL}]
  script: {actions: {onRun: {command: echo, args: [a]}}}
- name: B
  enableIf: "Steps.A.Output.Ok"
  dependencies: [{dependsOn: A}, {environment: E}, {environment: F, parameters: {V: 0}}]
  script: {actions: {onRun: {command: echo, args: [b]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    let StepBinding::PendingInputs(p) = &step(&job, "B").binding else {
        panic!("B should be pending");
    };
    let selection = p.environment_selection.as_ref().unwrap();
    assert_eq!(selection.errors.len(), 1, "{:?}", selection.errors);
    assert_eq!(selection.environment_statuses, None);
    assert_eq!(selection.discarded_host_requirements, []);
}

/// A selection with a key it does not have, such as
/// `enteredJobEnvironments` or `warnings`, is rejected when read.
#[test]
fn a_selection_with_an_unknown_key_is_rejected_when_read() {
    let old = serde_json::json!({
        "enteredJobEnvironments": [{"document": {"kind": "JobTemplate"}, "environment": "E"}],
        "model": "JobTemplate"
    });
    let err = serde_json::from_value::<openjd_model::job::EnvironmentSelection>(old)
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "unknown field `enteredJobEnvironments`, expected one of `environmentStatuses`, \
         `environmentParameters`, `hostRequirements`, `discardedHostRequirements`, `wrapLayers`, \
         `errors`, `model`"
    );
    let warnings = serde_json::json!({"warnings": [], "model": "JobTemplate"});
    let err = serde_json::from_value::<openjd_model::job::EnvironmentSelection>(warnings)
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "unknown field `warnings`, expected one of `environmentStatuses`, \
         `environmentParameters`, `hostRequirements`, `discardedHostRequirements`, `wrapLayers`, \
         `errors`, `model`"
    );
}

/// The caller limits measure every Environment of the Job with
/// `CONTROL_FLOW`, as without it: an attached Environment larger than
/// `max_environment_size` is rejected, named with its document, and the
/// Job Template's own is measured too.
#[test]
fn the_environment_size_limit_measures_every_environment_of_the_job() {
    let big = env_ok(&format!(
        "specificationVersion: environment-2023-09\nenvironment:\n  name: Big\n  variables: {{V: {}}}\n",
        "x".repeat(200)
    ));
    let body = "jobEnvironments:\n- name: Own\n  variables: {W: w}\nsteps:\n- name: S\n  script: {actions: {onRun: {command: x}}}\n";
    for header in [
        HEADER,
        "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, ENV_PARAMS]\nname: J\n",
    ] {
        let jt = jt_ok(body, header);
        let values = params_with_templates(&jt, &[], std::slice::from_ref(&big));
        let attached = [AttachedEnvironmentTemplate::new(&big)];
        let mut ctx = template_ctx(&jt);
        ctx.caller_limits.max_environment_size = Some(288);
        create_job(&jt, &attached, &values, &ctx).unwrap_or_else(|e| panic!("{header}: {e}"));
        ctx.caller_limits.max_environment_size = Some(287);
        let err = create_job(&jt, &attached, &values, &ctx)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Model validation error: 1 validation error for Template\nTemplate: Environment \
             'Big' (EnvironmentTemplate[0]) size (288 bytes) exceeds caller limit of 287 bytes.",
            "{header}"
        );
        // Without the attachment, the Job Template's own is measured.
        ctx.caller_limits.max_environment_size = Some(1);
        let own = params_with_templates(&jt, &[], &[]);
        let err = create_job(&jt, &[], &own, &ctx).unwrap_err().to_string();
        assert_eq!(
            err,
            "Model validation error: 1 validation error for Template\nTemplate: Environment \
             'Own' size (89 bytes) exceeds caller limit of 1 bytes.",
            "{header}"
        );
    }
}

/// `check_environment_templates` checks a Step's literal combined host
/// requirements only for a Step known to be enabled; job creation checks
/// the others once their `enableIf` is decided.
#[test]
fn check_environment_templates_checks_combined_host_requirements_of_known_enabled_steps_only() {
    let src = |enable_if: &str| {
        format!(
            "parameterDefinitions:\n- {{name: N, type: INT, default: 0}}\njobEnvironments:\n- name: E\n  hostRequirements:\n    amounts: [{{name: amount.worker.vcpu, max: 4}}]\n  script: {{actions: {{onEnter: {{command: echo, args: [e]}}}}}}\nsteps:\n- name: S{enable_if}\n  hostRequirements:\n    amounts: [{{name: amount.worker.vcpu, min: 8}}]\n  script: {{actions: {{onRun: {{command: echo, args: [s]}}}}}}\n"
        )
    };
    let known = jt_ok(&src(""), FB1_HEADER);
    let err = check_environment_templates(&known, &[], &template_ctx(&known)).unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &["steps[0]:\n\tStep 'S': no host can satisfy the combined host requirements for amount \
           'amount.worker.vcpu': steps[0] -> hostRequirements requires min 8, and jobEnvironments[0] \
           -> hostRequirements (Environment 'E') requires max 4. Template Schemas §3.3.3."],
    );
    let not_known = jt_ok(&src("\n  enableIf: \"Param.N == 1\""), FB1_HEADER);
    assert_eq!(
        check_environment_templates(&not_known, &[], &template_ctx(&not_known)).unwrap(),
        []
    );
}

/// A loop's body Step selections are kept only when one of them has
/// something to apply, so a loop whose body Steps enter no Environment
/// serializes without `bodyEnvironmentSelections`.
#[test]
fn a_loop_without_body_selections_to_apply_keeps_none() {
    let jt = jt_ok(
        "steps:\n- name: L\n  loop:\n    until: \"true\"\n    maxIterations: 1\n    steps:\n    - name: B\n      script: {actions: {onRun: {command: echo, args: [b]}}}\n",
        HEADER,
    );
    let job = created(&jt, &[]);
    assert!(job.loops[0].body_environment_selections.is_empty());
    let json = serde_json::to_value(&job.loops[0]).unwrap();
    assert!(json.get("bodyEnvironmentSelections").is_none(), "{json}");
}

/// A Job's loops take part in its equality and hash.
#[test]
fn loops_take_part_in_job_equality_and_hash() {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    let hash = |job: &Job| BuildHasherDefault::<DefaultHasher>::default().hash_one(job);
    let jt = jt_ok(
        "steps:\n- name: L\n  loop:\n    until: \"true\"\n    maxIterations: 1\n    steps:\n    - name: B\n      script: {actions: {onRun: {command: echo, args: [b]}}}\n",
        HEADER,
    );
    let job = created(&jt, &[]);
    let mut other = job.clone();
    other.loops[0].description = Some("d".to_string());
    assert_ne!(job, other);
    assert_ne!(hash(&job), hash(&other));
    assert_eq!(hash(&job), hash(&job.clone()));
}

/// A body Step instance enters the Job Environments its statuses list as
/// `Entered`, both when that is every Job Environment and when it is some.
#[test]
fn a_body_step_instance_enters_the_job_environments_its_statuses_enter() {
    let jt = jt_ok(
        r#"
jobEnvironments:
- name: E
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [e]}}}
- name: G
  activation: ON_REQUEST
  script: {actions: {onEnter: {command: echo, args: [g]}}}
steps:
- name: L
  loop:
    until: "true"
    maxIterations: 1
    steps:
    - name: All
      dependencies: [{environment: E}, {environment: G}]
      script: {actions: {onRun: {command: echo, args: [a]}}}
    - name: Some
      dependencies: [{environment: G}]
      script: {actions: {onRun: {command: echo, args: [s]}}}
"#,
        HEADER,
    );
    let job = created(&jt, &[]);
    let values = params_with_templates(&jt, &[], &[]);
    let ctx = template_ctx(&jt);
    let progress = openjd_model::job::LoopProgress::new(&job.loops[0]).unwrap();
    let it = openjd_model::start_iteration(
        &jt,
        &values,
        &ctx,
        &job,
        0,
        &progress,
        &StepInputs::default(),
        0,
    )
    .unwrap();
    let job_env = |name: &str| openjd_model::job::EnvironmentRef {
        document: openjd_model::job::Document::JobTemplate,
        environment: name.to_string(),
    };
    assert!(it.steps.iter().all(|s| s.environment_statuses.is_some()));
    assert_eq!(
        job.entered_job_environments(&it.steps[0]),
        [job_env("E"), job_env("G")]
    );
    assert_eq!(job.entered_job_environments(&it.steps[1]), [job_env("G")]);
}

/// A loop body Step instance counts the attached Environments among the
/// Job's Environments: with `X` and `Y` attached and the Job Template's
/// own `E` not requested, `B` lists the two it enters, for a loop bound at
/// creation and one bound later.
#[test]
fn a_body_step_instance_lists_the_attached_environments_it_enters() {
    let x = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: X\n  activation: ON_REQUEST\n  variables: {{V: x}}\n"
    ));
    let y = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: Y\n  variables: {{V: y}}\n"
    ));
    let envs = [x, y];
    for later in [false, true] {
        let (producer, enable_if) = if later {
            (
                "- name: A\n  outputVariables: [{name: Ok, type: BOOL}]\n  script: {actions: {onRun: {command: echo, args: [a]}}}\n",
                "  dependencies: [{dependsOn: A}]\n  enableIf: \"Steps.A.Output.Ok\"\n",
            )
        } else {
            ("", "")
        };
        let jt = jt_ok(
            &format!(
                "jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  variables: {{W: e}}\nsteps:\n{producer}- name: L\n{enable_if}  loop:\n    until: \"true\"\n    maxIterations: 1\n    steps:\n    - name: B\n      dependencies: [{{environment: X}}]\n      script: {{actions: {{onRun: {{command: echo, args: [b]}}}}}}\n"
            ),
            HEADER,
        );
        let mut job = create_with(&jt, &envs, &[]).unwrap();
        let values = params_with_templates(&jt, &[], &envs);
        let ctx = template_ctx(&jt);
        if later {
            let task: TaskOutputs = [("Ok".to_string(), ExprValue::Bool(true))]
                .into_iter()
                .collect();
            let mut inputs = StepInputs::default();
            inputs
                .add_producer(
                    step(&job, "A"),
                    ProducerState::Succeeded {
                        task_outputs: &[task],
                    },
                )
                .unwrap();
            job.loops[0] =
                openjd_model::advance_loop_binding(&jt, &values, &ctx, &job, 0, &inputs).unwrap();
        }
        let progress = openjd_model::job::LoopProgress::new(&job.loops[0]).unwrap();
        let it = openjd_model::start_iteration(
            &jt,
            &values,
            &ctx,
            &job,
            0,
            &progress,
            &StepInputs::default(),
            0,
        )
        .unwrap();
        let attached = |index: usize, name: &str| openjd_model::job::EnvironmentRef {
            document: openjd_model::job::Document::EnvironmentTemplate { index, label: None },
            environment: name.to_string(),
        };
        assert_eq!(
            job.entered_job_environments(&it.steps[0]),
            [attached(0, "X"), attached(1, "Y")],
            "later: {later}"
        );
    }
}

// ── An attached Environment's resolved-value checks ──────────────

/// An Environment Template that lists `FEATURE_BUNDLE_1`, whose `onEnter`
/// `timeout` is the Job Parameter `Wait`, entered only by a Step that
/// requests it.
const ATTACHED_TIMEOUT: &str = r#"
specificationVersion: environment-2023-09
extensions: [ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]
parameterDefinitions:
- {name: Wait, type: INT, default: 0}
environment:
  name: Slow
  activation: ON_REQUEST
  script:
    actions:
      onEnter: {command: echo, args: [enter], timeout: "{{ Param.Wait }}"}
"#;

/// Job Template bodies, each with one kind of Step that requests `Slow`:
/// one bound at job creation; one whose `enableIf` waits on another
/// Step's output, so its selection is applied at step input binding; a
/// loop's body Step, whose selection is applied for each iteration; and
/// one whose `enableIf` is `false`, so it is skipped and `Slow` is
/// evaluated once for the Job (Template Schemas §4 `CONTROL_FLOW`
/// rule 3).
const ATTACHED_TIMEOUT_JOBS: &[(&str, &str)] = &[
    (
        "bound",
        "steps:\n- name: S\n  dependencies: [{environment: Slow}]\n  script: {actions: {onRun: {command: x}}}\n",
    ),
    (
        "pending",
        "steps:\n- name: A\n  outputVariables: [{name: Ok, type: BOOL}]\n  script: {actions: {onRun: {command: x}}}\n- name: B\n  enableIf: \"Steps.A.Output.Ok\"\n  dependencies: [{dependsOn: A}, {environment: Slow}]\n  script: {actions: {onRun: {command: x}}}\n",
    ),
    (
        "loop body",
        "parameterDefinitions:\n- {name: F, type: BOOL, default: true}\nsteps:\n- name: L\n  loop:\n    maxIterations: 2\n    while: \"Param.F\"\n    steps:\n    - name: Body\n      dependencies: [{environment: Slow}]\n      script: {actions: {onRun: {command: x}}}\n",
    ),
    (
        "skipped",
        "steps:\n- name: S\n  enableIf: \"false\"\n  dependencies: [{environment: Slow}]\n  script: {actions: {onRun: {command: x}}}\n",
    ),
];

/// Job creation checks an attached Environment's resolved values with
/// `CONTROL_FLOW` as without it, once, whichever kind of Step enters it
/// and whenever its selection is applied: the values the checks read are
/// the Job Parameters, known at job creation (Template Schemas §7.4), and
/// a `timeout` that resolves to `0` is an error whether or not a Session
/// enters the Environment (§3.2.2).
#[test]
fn an_attached_environments_resolved_values_are_checked_once_at_job_creation() {
    let env = env_ok(ATTACHED_TIMEOUT);
    for (kind, body) in ATTACHED_TIMEOUT_JOBS {
        let jt = jt_ok(body, HEADER);
        let err = create_with(&jt, std::slice::from_ref(&env), &[])
            .expect_err(kind)
            .to_string();
        assert_eq!(
            err,
            "Model validation error: 1 validation error for Submission\nEnvironmentTemplate[0] \
             -> environment -> script -> actions -> onEnter -> timeout:\n\ttimeout must be > 0.",
            "{kind}"
        );
        let job = create_with(&jt, std::slice::from_ref(&env), &[("Wait", "30")])
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        // No Step's selection carries the attachment's checks.
        for s in &job.steps {
            if let StepBinding::PendingInputs(p) = &s.binding {
                if let Some(selection) = &p.environment_selection {
                    assert_eq!(selection.errors, [], "{kind}");
                }
            }
        }
        for l in &job.loops {
            for selection in &l.body_environment_selections {
                assert_eq!(selection.errors, [], "{kind}");
            }
        }
    }
}

/// An attachment's checks, then every attachment's literal `default`s, come
/// before the Steps' errors (Error order, Validation), and `CONTROL_FLOW`
/// reports them with a Step's failed `let` binding, where job creation
/// without it reports the `let` binding's error alone
/// (`test_attached_environment_resolved_values.rs`).
#[test]
fn an_attached_environments_checks_are_reported_with_a_failing_step_let_binding() {
    let jt = jt_ok(
        "parameterDefinitions:\n- {name: Z, type: INT, default: 0}\nsteps:\n- name: S\n  let: [\"r = 1 // Param.Z\"]\n  dependencies: [{environment: Slow}]\n  script: {actions: {onRun: {command: x, args: [\"{{ r }}\"]}}}\n",
        HEADER,
    );
    // Template validation rejects a literal `default` below its
    // `minValue`, so the second attachment's is edited after decoding.
    let mut below = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: Low\n  envParameterDefinitions: [{{name: N, type: INT, minValue: 5, default: 5}}]\n  variables: {{V: x}}\n"
    ));
    below
        .environment
        .env_parameter_definitions
        .as_mut()
        .unwrap()[0]
        .default = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: One\n  envParameterDefinitions: [{{name: N, type: INT, default: 1}}]\n  variables: {{V: x}}\n"
    ))
    .environment
    .env_parameter_definitions
    .unwrap()[0]
        .default
        .clone();
    let err = create_with(&jt, &[env_ok(ATTACHED_TIMEOUT), below], &[]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[
            "EnvironmentTemplate[0] -> environment -> script -> actions -> onEnter -> timeout:\n\t\
             timeout must be > 0.",
            "EnvironmentTemplate[1] -> environment -> envParameterDefinitions[0] -> default:\n\t\
             Parameter 'N': value 1 is less than minimum 5",
            "JobTemplate -> steps[0] -> let[0]:\n\tInvalid expression in let binding 'r': \
             Division by zero\n  r = 1 // Param.Z\n      ~~^~~~~~~~~~",
        ],
    );
}

/// With `CONTROL_FLOW`, `check_environment_templates` reports an error in
/// a Step's own fields that `Job.EnvNames` makes (here an action `timeout`
/// the one attachment makes 0) whatever the Step's `enableIf` and, for a
/// loop's body Step, the loop's: RFC 0011 Validation item 10, whose
/// exception to Template Schemas §7.6 rule 6 names attached Environment
/// Templates through `Job.EnvNames`. Job creation reports it for a Step it
/// enables and nothing for one it skips.
#[test]
fn check_environment_templates_reports_a_steps_own_field_errors_whatever_its_enable_if() {
    let env = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: Att\n  variables: {{V: v}}\n"
    ));
    let attached = [AttachedEnvironmentTemplate::new(&env)];
    // FEATURE_BUNDLE_1 allows a format string in a `timeout`.
    const FB1_HEADER: &str = "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, \
                              ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]\nname: J\n";
    let step = |indent: &str, enable_if: &str| {
        format!(
            "{indent}- name: S\n{enable_if}{indent}  script:\n{indent}    actions:\n{indent}      onRun: {{command: x, timeout: \"{{{{ len(Job.EnvNames) - 1 }}}}\"}}\n"
        )
    };
    let top = |enable_if: &str| {
        format!(
            "parameterDefinitions:\n- {{name: Run, type: BOOL, default: false}}\nsteps:\n{}",
            step("", enable_if)
        )
    };
    let body = |enable_if: &str| {
        format!(
            "parameterDefinitions:\n- {{name: Run, type: BOOL, default: false}}\nsteps:\n- name: L\n{enable_if}  loop:\n    maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    steps:\n{}",
            step("    ", "")
        )
    };
    let timeout = |path: &str| {
        format!(
            "Model validation error: 1 validation error for Submission\nJobTemplate -> {path} -> \
             script -> actions -> onRun -> timeout:\n\ttimeout must be > 0."
        )
    };
    for (src, path) in [
        (top(""), "steps[0]"),
        (body(""), "steps[0] -> loop -> steps[0]"),
    ] {
        let jt = jt_ok(&src, FB1_HEADER);
        let err = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap_err();
        assert_eq!(err.to_string(), timeout(path), "{src}");
    }
    for (src, path) in [
        (top("  enableIf: Param.Run\n"), "steps[0]"),
        (
            body("  enableIf: Param.Run\n"),
            "steps[0] -> loop -> steps[0]",
        ),
    ] {
        let jt = jt_ok(&src, FB1_HEADER);
        let err = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap_err();
        assert_eq!(err.to_string(), timeout(path), "{src}");
        // Skipped at job creation, so nothing is reported.
        create_with(&jt, std::slice::from_ref(&env), &[]).unwrap_or_else(|e| panic!("{e}"));
    }
    // Enabled at job creation, the top-level Step's error is job creation's.
    let jt = jt_ok(&top("  enableIf: Param.Run\n"), FB1_HEADER);
    let err = create_with(&jt, std::slice::from_ref(&env), &[("Run", "true")]).unwrap_err();
    assert_eq!(err.to_string(), timeout("steps[0]"));
}

/// With `CONTROL_FLOW`, `check_environment_templates` reports an error that
/// `Job.EnvNames` makes in a loop's body Step's `enableIf`, a
/// materialization expression of the Step that RFC 0011 Validation item 10
/// has template validation report whatever the loop's `enableIf`, and that
/// job creation evaluates only when the loop runs. A top-level Step's
/// `enableIf` is left to job creation, which evaluates it.
#[test]
fn check_environment_templates_reports_a_body_steps_enable_if_error_from_job_env_names() {
    let env = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: Att\n  variables: {{V: v}}\n"
    ));
    let attached = [AttachedEnvironmentTemplate::new(&env)];
    let jt = jt_ok(
        "steps:\n- name: L\n  loop:\n    maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    steps:\n    - name: B\n      enableIf: \"Job.EnvNames[5] == 'x'\"\n      script: {actions: {onRun: {command: x}}}\n",
        HEADER,
    );
    let err = check_environment_templates(&jt, &attached, &template_ctx(&jt)).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Model validation error: 1 validation error for Submission\nJobTemplate -> steps[0] -> \
         loop -> steps[0] -> enableIf:\n\tInvalid expression: Index 5 out of bounds for list of \
         length 1\n  Job.EnvNames[5] == 'x'\n  ~~~~~~~~~~~~^~~"
    );
}

/// The single-layer rule found early, while the remaining group still waits
/// on Q, fails the Step in the same call as its Task enumeration group, and
/// the Tasks stay known (RFC 0011 §How a Step is bound, item 3).
#[test]
fn an_early_wrap_layers_failure_keeps_the_tasks_known() {
    let jt = jt_ok(
        &format!(
            r#"
jobEnvironments:
- name: JW{}
steps:
- name: P
  outputVariables: [{{name: Go, type: BOOL}}, {{name: N, type: INT}}]
  script: {{actions: {{onRun: {{command: echo, args: [p]}}}}}}
- name: Q
  dependencies: [{{dependsOn: P}}]
  outputVariables: [{{name: T, type: INT}}]
  script: {{actions: {{onRun: {{command: echo, args: [q]}}}}}}
- name: B
  dependencies: [{{dependsOn: P}}, {{dependsOn: Q}}]
  parameterSpace:
    taskParameterDefinitions:
    - {{name: I, type: INT, range: "{{{{range(Steps.P.Output.N)}}}}"}}
  stepEnvironments:
  - name: SW
    enableIf: "Steps.P.Output.Go"{}
  script: {{actions: {{onRun: {{command: echo, args: [b], timeout: "{{{{Steps.Q.Output.T}}}}"}}}}}}
"#,
            wrap_hooks("  "),
            wrap_hooks("    ")
        ),
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, WRAP_ACTIONS, FEATURE_BUNDLE_1]
name: J
",
    );
    let job = created(&jt, &[]);
    let err = advance(
        &jt,
        &[],
        &[],
        &job,
        "B",
        "P",
        &[("Go", ExprValue::Bool(true)), ("N", ExprValue::Int(3))],
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Step 'B' failed in its remaining group:\nModel validation error: 1 validation error for \
         JobTemplate\nsteps[2]:\n\tits Sessions would enter 2 Environments that define wrap hooks \
         (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'JW', 'SW' (stepEnvironments). A \
         Session may have at most one Environment defining wrap hooks (RFC 0008)."
    );
    let Some(openjd_model::job::KnownBeforeFailure::Step(b)) = err.known_before_failure else {
        panic!("no Step with known Tasks: {:?}", err.known_before_failure);
    };
    assert_eq!(b.tasks_known(), Some(3));
    let StepBinding::PendingInputs(p) = &b.binding else {
        panic!("{:?}", b.binding);
    };
    assert_eq!(
        format!("{:?}", p.remaining),
        "Waiting { on: [\"Steps.Q.Output.T\"] }"
    );
}
