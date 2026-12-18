// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! With `CONTROL_FLOW`, `check_environment_templates` gives the errors that
//! `create_job` gives for a field that reads only what is known before the
//! Job is created (here `Job.EnvNames`, with one attached Environment
//! Template), at the same paths and in the same order. Where the two stages
//! differ by design, a test says why and asserts both.
//!
//! Each test asserts every error's full path, message, expression and caret.

use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    check_environment_templates, create_job, decode_job_template, AttachedEnvironmentTemplate,
    CallerLimits,
};

use super::env_params_common::{env_ok, job_params_with, template_ctx, yaml, ENV_HEAD};

const ALLOW: &[&str] = &["EXPR", "ENV_PARAMS", "CONTROL_FLOW", "FEATURE_BUNDLE_1"];

const HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]
name: J
";

/// The one Environment Template the tests attach, so `Job.EnvNames` is
/// `['Att']` without Job Environments.
fn attachment() -> EnvironmentTemplate {
    env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: Att\n  variables: {{V: v}}\n"
    ))
}

fn decode(body: &str) -> JobTemplate {
    let src = format!("{HEADER}{body}");
    decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .unwrap_or_else(|e| panic!("expected a valid Job Template, got:\n{e}\n\n{src}"))
}

/// What `check_environment_templates` and `create_job` (with no Job
/// Parameter values) report for the Job Template `body` with
/// [`attachment`]: each error's text, or `Ok`.
fn check_and_create(body: &str) -> (String, String) {
    let jt = decode(body);
    let env = attachment();
    let attached = [AttachedEnvironmentTemplate::new(&env)];
    let check = match check_environment_templates(&jt, &attached, &template_ctx(&jt)) {
        Ok(warnings) => format!("Ok {warnings:?}"),
        Err(e) => e.to_string(),
    };
    let values = job_params_with(&jt, &[], &attached);
    let created = match create_job(&jt, &attached, &values, &template_ctx(&jt)) {
        Ok(_) => "Ok []".to_string(),
        Err(e) => e.to_string(),
    };
    (check, created)
}

/// Both stages report exactly `expected`.
fn both_report(body: &str, expected: &str) {
    let (check, created) = check_and_create(body);
    assert_eq!(check, expected, "check_environment_templates, for:\n{body}");
    assert_eq!(created, expected, "create_job, for:\n{body}");
}

/// The one-error report at `path` with `message`.
fn one(path: &str, message: &str) -> String {
    format!(
        "Model validation error: 1 validation error for Submission\nJobTemplate -> {path}:\n\t{message}"
    )
}

/// `Index <i> out of bounds` for `Job.EnvNames[<i>]` at the start of
/// `expr`, with the expression and caret, of a list of `len` names.
fn out_of_bounds(i: usize, len: usize, expr: &str) -> String {
    format!("Index {i} out of bounds for list of length {len}\n  {expr}\n  ~~~~~~~~~~~~^~~")
}

const RUN: &str = "script: {actions: {onRun: {command: x}}}";

/// RFC 0011 §Job outputs items 1 and 3: a job output that reads only
/// `Job.EnvNames` (or nothing) is evaluated at Job creation, and its failure
/// fails Job creation, so `check_environment_templates`, which knows
/// `Job.EnvNames`, evaluates it with Job creation's evaluator and reports
/// every failing one, in template order. Job creation evaluates the job
/// outputs only once every Step is bound without an error, so with a Step's
/// error neither stage reports them.
#[test]
fn a_job_output_that_reads_only_job_env_names_fails_the_check_as_it_fails_job_creation() {
    let outputs = "jobOutputDefinitions:
- {name: O, type: STRING, value: \"{{ Job.EnvNames[5] }}\"}
- {name: P, type: INT, value: \"{{ len(Job.EnvNames) }}\", maxValue: 0}
- {name: Q, type: INT, value: \"7\"}
- {name: R, type: STRING, value: \"{{ Param.X }}\"}
parameterDefinitions:
- {name: X, type: STRING, default: x}
";
    both_report(
        &format!("{outputs}steps:\n- name: S\n  {RUN}\n"),
        &format!(
            "Model validation error: 2 validation errors for Submission\nJobTemplate -> \
             jobOutputDefinitions[0] -> value:\n\tJob output 'O': {}\nJobTemplate -> \
             jobOutputDefinitions[1] -> value:\n\tJob output 'P': value 1 exceeds \
             maximum 0\n  {{{{ len(Job.EnvNames) }}}}",
            out_of_bounds(5, 1, "Job.EnvNames[5]")
        ),
    );
    both_report(
        &format!("{outputs}steps:\n- name: S\n  let: [\"a = Job.EnvNames[3]\"]\n  {RUN}\n"),
        &one(
            "steps[0] -> let[0]",
            "Invalid expression in let binding 'a': Index 3 out of bounds for list of length 1\n  \
             a = Job.EnvNames[3]\n      ~~~~~~~~~~~~^~~",
        ),
    );
}

/// RFC 0011 §How a Step is bound item 3, RFC 0013 §Loop binding: a
/// `parameterSpace` that reads only `Job.EnvNames` is evaluated at Job
/// creation, a Step's in its Task enumeration group and a loop's in its
/// strand enumeration group, and its error is at its range's path. A Step's
/// Task enumeration group comes before its host selection group, so its
/// `parameterSpace` error is the one reported. A loop's body Step's is
/// reported whatever the loop's `enableIf` (RFC 0011 Validation item 10),
/// at its path, and Job creation does not evaluate it.
#[test]
fn a_parameter_space_error_from_job_env_names_has_its_path() {
    let range = "{name: T, type: STRING, range: \"{{ [Job.EnvNames[5]] }}\"}";
    let message = "String range expression: Index 5 out of bounds for list of length 1\n  \
                   [Job.EnvNames[5]]\n   ~~~~~~~~~~~~^~~";
    let at = |prefix: &str| {
        one(
            &format!("{prefix}parameterSpace -> taskParameterDefinitions[0] -> range"),
            message,
        )
    };
    both_report(
        &format!(
            "steps:\n- name: S\n  parameterSpace:\n    taskParameterDefinitions:\n    - {range}\n  \
             hostRequirements:\n    amounts: [{{name: amount.worker.gpu, min: \"{{{{ \
             Job.EnvNames[6] }}}}\"}}]\n  {RUN}\n"
        ),
        &at("steps[0] -> "),
    );
    both_report(
        &format!(
            "steps:\n- name: L\n  parameterSpace:\n    taskParameterDefinitions:\n    - {range}\n  \
             loop:\n    maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    steps:\n    - \
             name: S\n      {RUN}\n"
        ),
        &at("steps[0] -> "),
    );
    let (check, created) = check_and_create(&format!(
        "steps:\n- name: L\n  loop:\n    maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    \
         steps:\n    - name: S\n      parameterSpace:\n        taskParameterDefinitions:\n        \
         - {range}\n      {RUN}\n"
    ));
    assert_eq!(check, at("steps[0] -> loop -> steps[0] -> "));
    assert_eq!(created, "Ok []");
}

/// A Step's own `hostRequirements` that read only `Job.EnvNames` are
/// resolved in its host selection group at Job creation, and their error
/// is at the item's path.
#[test]
fn a_host_requirements_error_from_job_env_names_has_its_path() {
    both_report(
        &format!(
            "steps:\n- name: S\n  hostRequirements:\n    amounts: [{{name: amount.worker.gpu, min: \
             \"{{{{ Job.EnvNames[5] }}}}\"}}]\n  {RUN}\n"
        ),
        &one(
            "steps[0] -> hostRequirements -> amounts[0] -> min",
            &format!(
                "hostRequirements amount min: {}",
                out_of_bounds(5, 1, "Job.EnvNames[5]")
            ),
        ),
    );
}

/// Template Schemas §4 `CONTROL_FLOW` rule 3: Job creation evaluates a body
/// Step's Step Environments' `enableIf`s once for the Job, since it never
/// evaluates the body Step's `stepEnvironments`, so its error is reported
/// once, with that evaluation's note.
#[test]
fn a_body_step_environments_enable_if_error_is_reported_once() {
    both_report(
        &format!(
            "steps:\n- name: L\n  loop:\n    maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    \
             steps:\n    - name: S\n      stepEnvironments:\n      - name: SE\n        enableIf: \
             \"Job.EnvNames[5] == 'x'\"\n        variables: {{V: v}}\n      {RUN}\n"
        ),
        &one(
            "steps[0] -> loop -> steps[0] -> stepEnvironments[0] -> enableIf",
            "could not be evaluated: Index 5 out of bounds for list of length 1. Evaluated once \
             for the Job, since the Step's stepEnvironments and script fields are not evaluated \
             at Job creation, with the Step's let bindings and its Steps.*, Loop.* and RawLoop.* \
             values unresolved.\n  Job.EnvNames[5] == 'x'\n  ~~~~~~~~~~~~^~~",
        ),
    );
}

/// A body Step's `environment:` entry's `enableIf` and `parameters` are
/// checked before Job creation for a body Step known to be enabled (RFC 0011
/// `<Environment>` item 3), by the steps Job creation takes for a Step, once
/// each. Job creation leaves the body Step's Environment selection to each
/// iteration.
#[test]
fn a_body_steps_entry_errors_are_reported_once() {
    let job_environment = "jobEnvironments:
- name: JE
  envParameterDefinitions: [{name: N, type: INT, default: 1}]
  variables: {V: v}
";
    let body = |entry: &str| {
        format!(
            "{job_environment}steps:\n- name: L\n  loop:\n    maxIterations: 1\n    until: \
             \"Loop.Iteration >= 0\"\n    steps:\n    - name: S\n      dependencies: [{{environment: \
             JE, {entry}}}]\n      {RUN}\n"
        )
    };
    let path = "steps[0] -> loop -> steps[0] -> dependencies[0]";
    let (check, created) = check_and_create(&body("enableIf: \"Job.EnvNames[5] == 'x'\""));
    assert_eq!(
        check,
        one(
            &format!("{path} -> enableIf"),
            &format!(
                "could not be evaluated: {}",
                out_of_bounds(5, 2, "Job.EnvNames[5] == 'x'")
            )
        )
    );
    assert_eq!(created, "Ok []");
    let (check, created) =
        check_and_create(&body("parameters: {N: \"{{ len(Job.EnvNames[5]) }}\"}"));
    assert_eq!(
        check,
        one(
            &format!("{path} -> parameters -> N"),
            "could not be resolved as a value of type INT: Index 5 out of bounds for list of \
             length 2\n  len(Job.EnvNames[5])\n      ~~~~~~~~~~~~^~~"
        )
    );
    assert_eq!(created, "Ok []");
}

/// RFC 0011 §How a Step is bound item 1, RFC 0013 §Loop binding: a
/// top-level Step's or loop's `enableIf` that reads only `Job.EnvNames` is
/// evaluated at Job creation, and its error fails Job creation (Template
/// Schemas §7.6). Job creation binds the entries in dependency order and
/// stops at the first that fails, so with `A` depending on `B`, `B`'s error
/// is the one reported.
#[test]
fn an_entry_enable_if_error_from_job_env_names_fails_the_check() {
    let enable_if = "enableIf: \"Job.EnvNames[5] == 'x'\"";
    let error = one(
        "steps[0] -> enableIf",
        &format!(
            "could not be evaluated: {}",
            out_of_bounds(5, 1, "Job.EnvNames[5] == 'x'")
        ),
    );
    both_report(
        &format!("steps:\n- name: S\n  {enable_if}\n  {RUN}\n"),
        &error,
    );
    both_report(
        &format!(
            "steps:\n- name: L\n  {enable_if}\n  loop:\n    maxIterations: 1\n    until: \
             \"Loop.Iteration >= 0\"\n    steps:\n    - name: S\n      {RUN}\n"
        ),
        &error,
    );
    let b = "- name: B\n  enableIf: \"Job.EnvNames[6] == 'x'\"\n  script: {actions: {onRun: {command: x}}}\n";
    let b_error = one(
        "steps[1] -> enableIf",
        &format!(
            "could not be evaluated: {}",
            out_of_bounds(6, 1, "Job.EnvNames[6] == 'x'")
        ),
    );
    both_report(
        &format!(
            "steps:\n- name: A\n  dependencies: [{{dependsOn: B}}]\n  {enable_if}\n  {RUN}\n{b}"
        ),
        &b_error,
    );
    both_report(
        &format!("steps:\n- name: A\n  {enable_if}\n  {RUN}\n{b}"),
        &error,
    );
}

/// RFC 0013 §Validation: a loop's `until` is evaluated only at the
/// iteration boundary, never at Job creation, and item 11 has template
/// validation report an error it can compute in the loop's own expressions
/// whatever ends the loop before them. `check_environment_templates` is
/// template validation with `Job.EnvNames` known (RFC 0011 Validation item
/// 10 names attached Environment Templates among the inputs), so it
/// reports the error, and Job creation, which does not evaluate `until`,
/// does not.
#[test]
fn a_loop_until_error_from_job_env_names_is_reported_before_job_creation_only() {
    let (check, created) = check_and_create(&format!(
        "steps:\n- name: L\n  loop:\n    maxIterations: 1\n    until: \"Job.EnvNames[5] == 'x'\"\n    \
         steps:\n    - name: S\n      {RUN}\n"
    ));
    assert_eq!(
        check,
        one(
            "steps[0] -> loop -> until",
            &format!(
                "Invalid expression: {}",
                out_of_bounds(5, 1, "Job.EnvNames[5] == 'x'")
            )
        )
    );
    assert_eq!(created, "Ok []");
}

/// Job creation reports the Steps' `let` errors entry by entry, in template
/// order, after the Job Environments' errors, whether or not a Step has
/// `hostRequirements`; and a Step's failed `let` binding fails only its own
/// Step, so a later Step's Step Environment `enableIf` error is reported
/// too.
#[test]
fn the_steps_let_errors_are_in_job_creations_order() {
    let let_error = |step: usize, name: &str, i: usize| {
        format!(
            "JobTemplate -> steps[{step}] -> let[0]:\n\tInvalid expression in let binding \
             '{name}': Index {i} out of bounds for list of length 2\n  {name} = \
             Job.EnvNames[{i}]\n      ~~~~~~~~~~~~^~~"
        )
    };
    both_report(
        "jobEnvironments:
- name: JE
  variables: {V: \"{{ Job.EnvNames[9] }}\"}
steps:
- name: A
  let: [\"a = Job.EnvNames[5]\"]
  script: {actions: {onRun: {command: x, args: [\"{{a}}\"]}}}
- name: B
  let: [\"b = Job.EnvNames[6]\"]
  hostRequirements:
    amounts: [{name: amount.worker.gpu, min: 1}]
  script: {actions: {onRun: {command: x, args: [\"{{b}}\"]}}}
",
        &format!(
            "Model validation error: 3 validation errors for Submission\nJobTemplate -> \
             jobEnvironments[0] -> variables -> V:\n\tFailed to parse interpolation expression \
             at [0, 21]. Index 9 out of bounds for list of length 2\n  Job.EnvNames[9]\n  \
             ~~~~~~~~~~~~^~~\n{}\n{}",
            let_error(0, "a", 5),
            let_error(1, "b", 6)
        ),
    );
    both_report(
        "jobEnvironments:
- {name: JE, variables: {V: v}}
steps:
- name: A
  let: [\"a = Job.EnvNames[5]\"]
  script: {actions: {onRun: {command: x}}}
- name: B
  stepEnvironments:
  - name: SE
    enableIf: \"Job.EnvNames[7] == 'x'\"
    variables: {V: v}
  script: {actions: {onRun: {command: x}}}
",
        &format!(
            "Model validation error: 2 validation errors for Submission\n{}\nJobTemplate -> \
             steps[1] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: {}",
            let_error(0, "a", 5),
            out_of_bounds(7, 2, "Job.EnvNames[7] == 'x'")
        ),
    );
}
