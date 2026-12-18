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
    check_and_create_with(body, &attachment())
}

/// [`check_and_create`] with `env` attached in place of [`attachment`].
fn check_and_create_with(body: &str, env: &EnvironmentTemplate) -> (String, String) {
    let jt = decode(body);
    let attached = [AttachedEnvironmentTemplate::new(env)];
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

/// A two-error report for `Submission`: `first` and `second`, each a whole
/// `JobTemplate -> path:\n\tmessage`.
fn two(first: &str, second: &str) -> String {
    format!("Model validation error: 2 validation errors for Submission\n{first}\n{second}")
}

/// One error's `JobTemplate -> path:\n\tmessage` text.
fn at(path: &str, message: &str) -> String {
    format!("JobTemplate -> {path}:\n\t{message}")
}

/// `enableIf: "Job.EnvNames[<i>] == 'x'"`'s error at `path`.
fn enable_if_error(path: &str, i: usize, len: usize) -> String {
    at(
        path,
        &format!(
            "could not be evaluated: {}",
            out_of_bounds(i, len, &format!("Job.EnvNames[{i}] == 'x'"))
        ),
    )
}

/// A STRING range `[Job.EnvNames[<i>]]`'s error in Step `step`.
fn range_error(step: usize, i: usize) -> String {
    at(
        &format!("steps[{step}] -> parameterSpace -> taskParameterDefinitions[0] -> range"),
        &format!(
            "String range expression: Index {i} out of bounds for list of length 1\n  \
             [Job.EnvNames[{i}]]\n   ~~~~~~~~~~~~^~~"
        ),
    )
}

/// `let a = Job.EnvNames[5]`'s error in Step 0, with one attachment.
fn let_a_error() -> String {
    at(
        "steps[0] -> let[0]",
        "Invalid expression in let binding 'a': Index 5 out of bounds for list of length 1\n  \
         a = Job.EnvNames[5]\n      ~~~~~~~~~~~~^~~",
    )
}

/// The body of a Step `name` that aborts Job creation on a STRING range
/// `[Job.EnvNames[<i>]]`, after `fields`.
fn ranged(name: &str, fields: &str, i: usize) -> String {
    format!(
        "- name: {name}\n{fields}  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: T, \
         type: STRING, range: \"{{{{ [Job.EnvNames[{i}]] }}}}\"}}\n  {RUN}\n"
    )
}

/// `check_environment_templates` reports `check` and `create_job` reports
/// `create`, and the check's one error, an abort, is one of job creation's.
fn abort_reported(body: &str, env: Option<&EnvironmentTemplate>, check: &str, create: &str) {
    let (got_check, got_create) = match env {
        Some(env) => check_and_create_with(body, env),
        None => check_and_create(body),
    };
    assert_eq!(
        got_check, check,
        "check_environment_templates, for:\n{body}"
    );
    assert_eq!(got_create, create, "create_job, for:\n{body}");
    let Some((_, abort)) = check.split_once('\n') else {
        panic!("no error in {check:?}");
    };
    assert!(
        create.contains(abort),
        "the check's error is not job creation's, for:\n{body}"
    );
}

/// Job creation stops at the first entry whose group fails, in dependency
/// order, and reports that abort with every error it found before it: the
/// Environments' errors, the errors of the entries bound before it (their
/// `let` bindings' and their Environment selections'), and its evaluations
/// once for the Job. `check_environment_templates` reports the abort alone,
/// so every error it reports is one job creation reports. A Step whose
/// Environment selection has an error fails at its enablement group,
/// before its Task enumeration group, so its `parameterSpace` does not
/// abort; its Step Environments are decided in its remaining group, after
/// the abort, so their errors are not the selection's. A Step's
/// `parameterSpace` that reads no failed `let` binding is evaluated before
/// the binding is, and aborts. `Step.Name` in an entry's `enableIf` is the
/// entry's name. A `parameterSpace` that reads a Job Parameter is left to
/// job creation.
#[test]
fn an_abort_is_reported_alone_and_is_one_job_creation_reports() {
    let let_a = "  let: [\"a = Job.EnvNames[5]\"]\n  script: {actions: {onRun: {command: x, args: \
                 [\"{{a}}\"]}}}\n";
    let b_enable_if = "- name: B\n  enableIf: \"Job.EnvNames[6] == 'x'\"\n  script: {actions: \
                       {onRun: {command: x}}}\n";
    let alone =
        |error: &str| format!("Model validation error: 1 validation error for Submission\n{error}");
    let b_enable_if_error = enable_if_error("steps[1] -> enableIf", 6, 1);
    let step_environment_for_the_job = |step: usize, i: usize| {
        at(
            &format!("steps[{step}] -> stepEnvironments[0] -> enableIf"),
            &format!(
                "could not be evaluated: Index {i} out of bounds for list of length 1. Evaluated \
                 once for the Job, since the Step's stepEnvironments and script fields are not \
                 evaluated at Job creation, with the Step's let bindings and its Steps.*, Loop.* \
                 and RawLoop.* values unresolved.\n  Job.EnvNames[{i}] == 'x'\n  \
                 ~~~~~~~~~~~~^~~"
            ),
        )
    };
    // (template, the check's report, job creation's report)
    let rows: Vec<(String, String, String)> =
        vec![
        // A failed `let` binding of an earlier entry.
        (
            format!("steps:\n- name: A\n{let_a}{b_enable_if}"),
            alone(&b_enable_if_error),
            two(&let_a_error(), &b_enable_if_error),
        ),
        (
            format!("steps:\n- name: A\n{let_a}{}", ranged("B", "", 6)),
            alone(&range_error(1, 6)),
            two(&let_a_error(), &range_error(1, 6)),
        ),
        // A Job Environment's error.
        (
            format!(
                "jobEnvironments:\n- name: JE\n  variables: {{V: \"{{{{ Job.EnvNames[9] }}}}\"}}\n\
                 steps:\n{b_enable_if}"
            ),
            alone(&enable_if_error("steps[0] -> enableIf", 6, 2)),
            two(
                &at(
                    "jobEnvironments[0] -> variables -> V",
                    "Failed to parse interpolation expression at [0, 21]. Index 9 out of \
                     bounds for list of length 2\n  Job.EnvNames[9]\n  ~~~~~~~~~~~~^~~",
                ),
                &enable_if_error("steps[0] -> enableIf", 6, 2),
            ),
        ),
        // An earlier entry's Step Environment `enableIf`.
        (
            format!(
                "steps:\n- name: A\n  stepEnvironments:\n  - {{name: SE, enableIf: \
                 \"Job.EnvNames[5] == 'x'\", variables: {{V: v}}}}\n  {RUN}\n{b_enable_if}"
            ),
            alone(&b_enable_if_error),
            two(
                &enable_if_error("steps[0] -> stepEnvironments[0] -> enableIf", 5, 1),
                &b_enable_if_error,
            ),
        ),
        // The aborting Step's own Step Environment `enableIf`, which its
        // remaining group would decide, does not stop its abort.
        (
            format!(
                "steps:\n{}",
                ranged(
                    "A",
                    "  stepEnvironments:\n  - {name: SE, enableIf: \"Job.EnvNames[4] == 'x'\", \
                     variables: {V: v}}\n",
                    6
                )
            ),
            alone(&range_error(0, 6)),
            two(&step_environment_for_the_job(0, 4), &range_error(0, 6)),
        ),
        // A's Environment selection fails it, so B aborts.
        (
            format!(
                "steps:\n{}{}",
                ranged("A", "  dependencies: [{environment: Nope}]\n", 6),
                ranged("B", "", 7)
            ),
            alone(&range_error(1, 7)),
            two(
                &at(
                    "steps[0] -> dependencies[0] -> environment",
                    "names Environment 'Nope', which is not a jobEnvironments entry of the Job \
                     Template, and none of the attached Environment Templates \
                     (EnvironmentTemplate[0]) defines it. The entry is required; set 'required: \
                     false' if the Step can run without the Environment (Template Schemas \
                     §3.2.1 item 2).",
                ),
                &range_error(1, 7),
            ),
        ),
        // A loop's abort; its body Step's selection is left to each
        // iteration.
        (
            format!(
                "steps:\n- name: L\n  parameterSpace:\n    taskParameterDefinitions:\n    - \
                 {{name: T, type: STRING, range: \"{{{{ [Job.EnvNames[6]] }}}}\"}}\n  loop:\n    \
                 maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    steps:\n    - name: \
                 S\n      dependencies: [{{environment: Nope}}]\n      {RUN}\n"
            ),
            alone(&range_error(0, 6)),
            alone(&range_error(0, 6)),
        ),
        // `A` depends on `B`, so `B` is bound first and A's `let` binding is
        // never evaluated.
        (
            format!("steps:\n- name: A\n  dependencies: [{{dependsOn: B}}]\n{let_a}{b_enable_if}"),
            alone(&b_enable_if_error),
            alone(&b_enable_if_error),
        ),
        (
            format!(
                "steps:\n- name: A\n  dependencies: [{{dependsOn: B}}]\n  hostRequirements:\n    \
                 amounts: [{{name: amount.worker.gpu, min: \"{{{{ Job.EnvNames[5] }}}}\"}}]\n  \
                 {RUN}\n{}",
                ranged("B", "", 6)
            ),
            alone(&range_error(1, 6)),
            alone(&range_error(1, 6)),
        ),
        // The range reads no `let` binding, so it aborts first.
        (
            format!("steps:\n{}", ranged("A", "  let: [\"a = Job.EnvNames[5]\"]\n", 6)),
            alone(&range_error(0, 6)),
            alone(&range_error(0, 6)),
        ),
        (
            format!("steps:\n- name: A\n  enableIf: \"Job.EnvNames[5] == Step.Name\"\n  {RUN}\n"),
            alone(&at(
                "steps[0] -> enableIf",
                &format!(
                    "could not be evaluated: {}",
                    out_of_bounds(5, 1, "Job.EnvNames[5] == Step.Name")
                ),
            )),
            alone(&at(
                "steps[0] -> enableIf",
                &format!(
                    "could not be evaluated: {}",
                    out_of_bounds(5, 1, "Job.EnvNames[5] == Step.Name")
                ),
            )),
        ),
    ];
    for (body, check, create) in &rows {
        abort_reported(body, None, check, create);
    }
    // A Job Environment's `enableIf`, evaluated for B in B's Environment
    // selection, fails B's enablement group before its range is evaluated.
    both_report(
        &format!(
            "jobEnvironments:\n- name: JE\n  enableIf: \"Job.EnvNames[9] == 'x'\"\n  variables: \
             {{V: v}}\nsteps:\n{}",
            ranged("B", "", 6)
        ),
        &one(
            "jobEnvironments[0] -> enableIf",
            "could not be evaluated: Index 9 out of bounds for list of length 2. Evaluated for \
             Step 'B'.\n  Job.EnvNames[9] == 'x'\n  ~~~~~~~~~~~~^~~",
        ),
    );
    // A top-level Step's Step Environment error is its own, beside a loop's
    // body Step, whose step 6 errors are dropped.
    both_report(
        &format!(
            "steps:\n- name: A\n  stepEnvironments:\n  - {{name: SE, enableIf: \
             \"Job.EnvNames[5] == 'x'\", variables: {{V: v}}}}\n  {RUN}\n- name: L\n  loop:\n    \
             maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    steps:\n    - name: S\n      \
             {RUN}\n"
        ),
        &one(
            "steps[0] -> stepEnvironments[0] -> enableIf",
            &format!(
                "could not be evaluated: {}",
                out_of_bounds(5, 1, "Job.EnvNames[5] == 'x'")
            ),
        ),
    );
    both_report(
        &format!(
            "parameterDefinitions:\n- {{name: X, type: INT, default: 3}}\nsteps:\n- name: A\n  \
             parameterSpace:\n    taskParameterDefinitions:\n    - {{name: T, type: INT, range: \
             \"1-{{{{Param.X}}}}\"}}\n  {RUN}\n- name: L\n  parameterSpace:\n    \
             taskParameterDefinitions:\n    - {{name: T, type: INT, range: \
             \"1-{{{{Param.X}}}}\"}}\n  loop:\n    maxIterations: 1\n    until: \"Loop.Iteration \
             >= 0\"\n    steps:\n    - name: S\n      {RUN}\n"
        ),
        "Ok []",
    );
}

/// RFC 0011 §How a Step is bound: each group evaluates the `let` bindings
/// its fields read first, and a binding that fails stops the Step there.
/// The Task enumeration group comes before the host selection group, so a
/// `parameterSpace` that reads a failed binding stops the Step before its
/// `hostRequirements` are resolved, and a binding only the remaining group
/// reads fails after them.
#[test]
fn a_failed_let_binding_stops_its_step_in_the_group_that_reads_it() {
    let hr_error = one(
        "steps[0] -> hostRequirements -> amounts[0] -> min",
        &format!(
            "hostRequirements amount min: {}",
            out_of_bounds(7, 1, "Job.EnvNames[7]")
        ),
    );
    let hr = "  hostRequirements:\n    amounts: [{name: amount.worker.gpu, min: \"{{ \
              Job.EnvNames[7] }}\"}]\n";
    both_report(
        &format!(
            "steps:\n- name: A\n  let: [\"a = Job.EnvNames[8]\"]\n  parameterSpace:\n    \
             taskParameterDefinitions:\n    - {{name: T, type: STRING, range: \"{{{{ [a] \
             }}}}\"}}\n{hr}  {RUN}\n"
        ),
        &one(
            "steps[0] -> let[0]",
            "Invalid expression in let binding 'a': Index 8 out of bounds for list of length \
             1\n  a = Job.EnvNames[8]\n      ~~~~~~~~~~~~^~~",
        ),
    );
    both_report(
        &format!(
            "steps:\n- name: A\n  let: [\"a = Job.EnvNames[8]\"]\n{hr}  script: {{actions: \
             {{onRun: {{command: x, args: [\"{{{{a}}}}\"]}}}}}}\n"
        ),
        &hr_error,
    );
    // The range reads `b`, which does not read the failed `a`, before or
    // after it, so the host selection group is reached.
    for lets in [
        "[\"a = Job.EnvNames[5]\", \"b = 'k'\"]",
        "[\"b = 'k'\", \"a = Job.EnvNames[5]\"]",
    ] {
        both_report(
            &format!(
                "steps:\n- name: A\n  let: {lets}\n  parameterSpace:\n    \
                 taskParameterDefinitions:\n    - {{name: T, type: STRING, range: \"{{{{ [b] \
                 }}}}\"}}\n{hr}  script: {{actions: {{onRun: {{command: x, args: \
                 [\"{{{{a}}}}\"]}}}}}}\n"
            ),
            &hr_error,
        );
    }
}

/// With CONTROL_FLOW a top-level Step's own and its Environments' host
/// requirements are combined in its host selection group, whose conflict
/// aborts Job creation (RFC 0011 `<Environment>` item 5). So of two Steps
/// whose requirements conflict with an attachment's, the first bound is
/// reported, and an earlier entry's abort comes before it.
#[test]
fn a_host_requirements_conflict_is_an_abort() {
    let linux = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: Lx\n  hostRequirements:\n    attributes: [{{name: \
         attr.worker.os.family, anyOf: [linux]}}]\n  variables: {{V: v}}\n"
    ));
    let windows = "  hostRequirements:\n    attributes: [{name: attr.worker.os.family, anyOf: \
                   [windows]}]\n";
    let conflict = |step: usize, name: &str| {
        one(
            &format!("steps[{step}]"),
            &format!(
                "Step '{name}': no host can satisfy the combined host requirements for \
                 attribute 'attr.worker.os.family', of which a host has exactly one value: the \
                 anyOf and allOf values of JobTemplate -> steps[{step}] -> hostRequirements and \
                 EnvironmentTemplate[0] -> environment -> hostRequirements (Environment 'Lx') \
                 have no value in common. Template Schemas §3.3.3."
            ),
        )
    };
    let range = format!(
        "Model validation error: 1 validation error for Submission\n{}",
        range_error(0, 6)
    );
    for (body, expected) in [
        (
            format!("steps:\n- name: A\n{windows}  {RUN}\n- name: B\n{windows}  {RUN}\n"),
            conflict(0, "A"),
        ),
        (
            format!(
                "steps:\n{}- name: B\n{windows}  {RUN}\n",
                ranged("A", "  dependencies: [{dependsOn: B}]\n", 6)
            ),
            conflict(1, "B"),
        ),
        (
            format!(
                "steps:\n{}- name: B\n{windows}  {RUN}\n",
                ranged("A", "", 6)
            ),
            range,
        ),
        // A's failed `let` binding is read only by its remaining group, after
        // its host selection group, so A's conflict aborts first, with B
        // bound after it.
        (
            format!(
                "steps:\n- name: A\n  let: [\"c = Job.EnvNames[3]\"]\n{windows}  script: \
                 {{actions: {{onRun: {{command: x, args: [\"{{{{c}}}}\"]}}}}}}\n- name: B\n  \
                 dependencies: [{{dependsOn: A}}]\n{windows}  {RUN}\n"
            ),
            conflict(0, "A"),
        ),
        // A range that reads the failed binding stops A in its Task
        // enumeration group, before its host requirements are combined.
        (
            format!(
                "steps:\n- name: A\n  let: [\"c = Job.EnvNames[3]\"]\n  parameterSpace:\n    \
                 taskParameterDefinitions:\n    - {{name: T, type: STRING, range: \"{{{{ [c] \
                 }}}}\"}}\n{windows}  {RUN}\n"
            ),
            one(
                "steps[0] -> let[0]",
                "Invalid expression in let binding 'c': Index 3 out of bounds for list of \
                 length 1\n  c = Job.EnvNames[3]\n      ~~~~~~~~~~~~^~~",
            ),
        ),
    ] {
        let (check, created) = check_and_create_with(&body, &linux);
        assert_eq!(check, expected, "check_environment_templates, for:\n{body}");
        assert_eq!(created, expected, "create_job, for:\n{body}");
    }
}

/// Job creation evaluates a top-level Step's Step Environments' `enableIf`s
/// once for the Job when it does not evaluate the Step's group of
/// `stepEnvironments` and `script` fields: when its `enableIf` is `false`,
/// or reads a `Steps.*` value not known then.
#[test]
fn a_step_environments_enable_if_of_a_step_not_known_to_be_enabled_is_evaluated_once_for_the_job() {
    let error = |step: usize| {
        one(
            &format!("steps[{step}] -> stepEnvironments[0] -> enableIf"),
            "could not be evaluated: Index 5 out of bounds for list of length 1. Evaluated once \
             for the Job, since the Step's stepEnvironments and script fields are not evaluated \
             at Job creation, with the Step's let bindings and its Steps.*, Loop.* and RawLoop.* \
             values unresolved.\n  Job.EnvNames[5] == 'x'\n  ~~~~~~~~~~~~^~~",
        )
    };
    let step_environment =
        "  stepEnvironments:\n  - {name: SE, enableIf: \"Job.EnvNames[5] == 'x'\", variables: \
         {V: v}}\n";
    both_report(
        &format!(
            "steps:\n- name: A\n  enableIf: \"len(Job.EnvNames) == 0\"\n{step_environment}  {RUN}\n"
        ),
        &error(0),
    );
    both_report(
        &format!(
            "steps:\n- name: P\n  outputVariables: [{{name: Go, type: BOOL}}]\n  {RUN}\n- name: \
             A\n  dependencies: [{{dependsOn: P}}]\n  enableIf: \"Steps.P.Output.Go\"\n\
             {step_environment}  {RUN}\n"
        ),
        &error(1),
    );
}

/// Without an attached Environment Template, `Job.EnvNames` is `[]`, and
/// both stages report for `JobTemplate`, with paths relative to it.
#[test]
fn without_attachments_both_stages_report_for_the_job_template() {
    for (body, expected) in [
        (
            format!("steps:\n- name: A\n  enableIf: \"Job.EnvNames[0] == 'x'\"\n  {RUN}\n"),
            format!(
                "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> \
                 enableIf:\n\tcould not be evaluated: {}",
                out_of_bounds(0, 0, "Job.EnvNames[0] == 'x'")
            ),
        ),
        (
            format!(
                "jobOutputDefinitions:\n- {{name: O, type: STRING, value: \"{{{{ Job.EnvNames[0] \
                 }}}}\"}}\nsteps:\n- name: S\n  {RUN}\n"
            ),
            format!(
                "Model validation error: 1 validation error for JobTemplate\n\
                 jobOutputDefinitions[0] -> value:\n\tJob output 'O': {}",
                out_of_bounds(0, 0, "Job.EnvNames[0]")
            ),
        ),
    ] {
        let jt = decode(&body);
        let check = check_environment_templates(&jt, &[], &template_ctx(&jt)).unwrap_err();
        assert_eq!(
            check.to_string(),
            expected,
            "check_environment_templates, for:\n{body}"
        );
        let values = job_params_with(&jt, &[], &[]);
        let created = create_job(&jt, &[], &values, &template_ctx(&jt)).unwrap_err();
        assert_eq!(created.to_string(), expected, "create_job, for:\n{body}");
    }
}

/// With CONTROL_FLOW, job creation evaluates an Environment's `enableIf`
/// once for the Job when no Step whose Environment selection it makes then
/// evaluated it: here the only Step is known to be disabled. A failure
/// fails Job creation, before the job outputs are evaluated.
#[test]
fn an_environment_enable_if_no_applied_step_evaluates_is_evaluated_once_for_the_job() {
    let note = "Evaluated once for the Job, since no Step whose Environment selection is made \
                at Job creation evaluated it, with every Env.Param.* and Env.RawParam.* \
                unresolved.";
    let disabled = "steps:\n- name: A\n  enableIf: \"len(Job.EnvNames) > 100\"\n  script: \
                    {actions: {onRun: {command: x}}}\n";
    both_report(
        &format!(
            "jobEnvironments:\n- name: JE\n  enableIf: \"Job.EnvNames[5] == 'x'\"\n  variables: \
             {{V: v}}\n{disabled}"
        ),
        &one(
            "jobEnvironments[0] -> enableIf",
            &format!(
                "could not be evaluated: Index 5 out of bounds for list of length 2. {note}\n  \
                 Job.EnvNames[5] == 'x'\n  ~~~~~~~~~~~~^~~"
            ),
        ),
    );
    let failing_enable_if = env_ok(&format!(
        "{ENV_HEAD}environment:\n  name: Ei\n  enableIf: \"Job.EnvNames[9] == 'x'\"\n  \
         variables: {{V: v}}\n"
    ));
    let body = format!(
        "jobOutputDefinitions: [{{name: O, type: STRING, value: \"{{{{ Job.EnvNames[5] \
         }}}}\"}}]\n{disabled}"
    );
    let (check, created) = check_and_create_with(&body, &failing_enable_if);
    let expected = format!(
        "Model validation error: 1 validation error for Submission\nEnvironmentTemplate[0] -> \
         environment -> enableIf:\n\tcould not be evaluated: Index 9 out of bounds for list of \
         length 1. {note}\n  Job.EnvNames[9] == 'x'\n  ~~~~~~~~~~~~^~~"
    );
    assert_eq!(check, expected, "check_environment_templates, for:\n{body}");
    assert_eq!(created, expected, "create_job, for:\n{body}");
}
