// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW` with `ENV_PARAMS` (Template Schemas §4 `CONTROL_FLOW`
//! rules 1 and 3, RFC 0011 `<Environment>` items 3 and 4): job creation
//! makes ENV_PARAMS's evaluation once for the Job (§4 items 5 and 6) after
//! the Environment selections and groups it makes. It covers each Job
//! Environment and attached Environment whose `enableIf` or
//! `hostRequirements` no Step whose selection job creation applies
//! evaluates or resolves, and the Step Environments of each Step whose group
//! of `stepEnvironments` and `script` fields job creation does not evaluate:
//! a Step whose selection waits for step input binding, a skipped Step, a
//! Step with an earlier error, and every Step of a loop's body. It reports
//! only an error that holds whatever the unresolved values are, and decides
//! nothing for any Step.
//!
//! Failure tests assert each error's full path and message.

use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    create_job, decode_job_template, AttachedEnvironmentTemplate, CallerLimits, ModelError,
};

use crate::env_params_common::{assert_errors, env_ok, template_ctx, yaml, ENV_HEAD};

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

/// The extensions the tests decode with.
const ALLOW: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "CONTROL_FLOW",
    "FEATURE_BUNDLE_1",
    "WRAP_ACTIONS",
];

const HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]
name: J
parameterDefinitions:
- {name: Run, type: BOOL, default: true}
- {name: X, type: INT, default: 10}
- {name: Y, type: INT, default: 1}
";

/// The note on an error of a Job or attached Environment's `enableIf`.
const ENABLE_IF_NOTE: &str = "Evaluated once for the Job, since no Step whose Environment \
     selection is made at Job creation evaluated it, with every Env.Param.* and Env.RawParam.* \
     unresolved.";

/// The note on an error of a Step Environment's `enableIf`.
const STEP_NOTE: &str = "Evaluated once for the Job, since the Step's stepEnvironments and \
     script fields are not evaluated at Job creation, with the Step's let bindings and its \
     Steps.*, Loop.* and RawLoop.* values unresolved.";

/// The note on an error of an Environment's `hostRequirements`.
const REQUIREMENTS_NOTE: &str = "Resolved once for the Job, since no Step whose Environment \
     selection is made at Job creation resolved them, with every Env.Param.* and \
     Env.RawParam.* unresolved.";

/// A Step script.
const SCRIPT: &str = "  script: {actions: {onRun: {command: x}}}\n";

/// A Step `P` with a BOOL output `Go`, which the Steps below depend on.
const PRODUCER: &str = "- name: P\n  outputVariables: [{name: Go, type: BOOL}]\n  script: \
     {actions: {onRun: {command: x}}}\n";

fn jt_ok(body: &str) -> JobTemplate {
    let src = format!("{HEADER}{body}");
    decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .unwrap_or_else(|e| panic!("expected a valid Job Template, got:\n{e}\n\n{src}"))
}

fn create_with(
    jt: &JobTemplate,
    envs: &[EnvironmentTemplate],
    params: &[(&str, &str)],
) -> Result<openjd_model::job::Job, ModelError> {
    let values = params_with_templates(jt, params, envs);
    let attached: Vec<AttachedEnvironmentTemplate<'_>> =
        envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    create_job(jt, &attached, &values, &template_ctx(jt))
}

/// Job creation of `body` with `params` fails with `expected`, and
/// succeeds with the default `Y` of 1.
fn creation_fails(
    body: &str,
    envs: &[EnvironmentTemplate],
    params: &[(&str, &str)],
    expected: &[&str],
) {
    let jt = jt_ok(body);
    let err = create_with(&jt, envs, params).expect_err("expected job creation to fail");
    let document = if envs.is_empty() {
        "JobTemplate"
    } else {
        "Submission"
    };
    assert_errors(&err.to_string(), document, expected);
    let defaults: Vec<(&str, &str)> = params.iter().copied().filter(|(k, _)| *k != "Y").collect();
    create_with(&jt, envs, &defaults).unwrap_or_else(|e| panic!("job creation failed:\n{e}"));
}

/// The division-by-zero error of the expression field `expr` at `path`,
/// with `note` after its first line and `caret` under `expr`.
fn division_error(path: &str, expr: &str, caret: &str, note: &str) -> String {
    format!("{path}:\n\tcould not be evaluated: Division by zero. {note}\n  {expr}\n  {caret}")
}

// ── Job and attached Environments ─────────────────────────────────

/// An `ON_REQUEST` Job Environment that only a Step whose selection waits
/// for step input binding requests has its `enableIf` evaluated once for
/// the Job at Job creation, so an error that holds whatever its values
/// fails Job creation.
#[test]
fn an_enable_if_only_a_pending_step_evaluates_is_evaluated_for_the_job() {
    let body = format!(
        "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  enableIf: Param.X // Param.Y > 0\n  variables: {{V: v}}\nsteps:\n{PRODUCER}- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic}}]\n{SCRIPT}"
    );
    creation_fails(
        &body,
        &[],
        &[("Y", "0")],
        &[&division_error(
            "jobEnvironments[0] -> enableIf",
            "Param.X // Param.Y > 0",
            "~~~~~~~~^~~~~~~~~~",
            ENABLE_IF_NOTE,
        )],
    );
}

/// An `ON_REQUEST` Job Environment that no Step requests has its `enableIf`
/// evaluated once for the Job, once.
#[test]
fn an_enable_if_no_step_requests_is_evaluated_for_the_job_once() {
    creation_fails(
        &format!(
            "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  enableIf: Param.X // Param.Y > 0\n  variables: {{V: v}}\nsteps:\n- name: S\n{SCRIPT}"
        ),
        &[],
        &[("Y", "0")],
        &[&division_error(
            "jobEnvironments[0] -> enableIf",
            "Param.X // Param.Y > 0",
            "~~~~~~~~^~~~~~~~~~",
            ENABLE_IF_NOTE,
        )],
    );
}

/// The evaluation once for the Job reads `Job.EnvNames`, with the names of
/// the Job's Environments: in a Job Environment's `enableIf` that only a
/// pending Step requests, and in that Step's Step Environment's `enableIf`.
/// With the one Job Environment and a `Y` of 2, each divides by zero.
#[test]
fn the_evaluation_for_the_job_reads_job_env_names() {
    let expr = "Param.X // (len(Job.EnvNames) + 1 - Param.Y) > 0";
    let body = format!(
        "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  enableIf: {expr}\n  variables: {{V: v}}\nsteps:\n{PRODUCER}- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic}}]\n  stepEnvironments:\n  - name: CEnv\n    enableIf: {expr}\n    variables: {{V: v}}\n{SCRIPT}"
    );
    let caret = format!("{}^{}", "~".repeat(8), "~".repeat(35));
    creation_fails(
        &body,
        &[],
        &[("Y", "2")],
        &[
            &division_error(
                "jobEnvironments[0] -> enableIf",
                expr,
                &caret,
                ENABLE_IF_NOTE,
            ),
            &division_error(
                "steps[1] -> stepEnvironments[0] -> enableIf",
                expr,
                &caret,
                STEP_NOTE,
            ),
        ],
    );
}

/// The evaluation once for the Job is filed after every Step's errors of
/// its stage: the error S's selection finds in Lic2, then Lic's, which only
/// a pending Step requests, then S's Step Environment's, which S's failed
/// selection leaves unevaluated.
#[test]
fn the_evaluation_for_the_job_is_filed_after_the_steps_errors() {
    let body = format!(
        "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  enableIf: Param.X // Param.Y > 0\n  variables: {{V: v}}\n- name: Lic2\n  activation: ON_REQUEST\n  enableIf: Param.X // Param.Y > 1\n  variables: {{V: v}}\nsteps:\n{PRODUCER}- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic}}]\n{SCRIPT}- name: S\n  dependencies: [{{environment: Lic2}}]\n  stepEnvironments:\n  - name: SEnv\n    enableIf: Param.X // Param.Y > 0\n    variables: {{V: v}}\n{SCRIPT}"
    );
    creation_fails(
        &body,
        &[],
        &[("Y", "0")],
        &[
            &division_error(
                "jobEnvironments[1] -> enableIf",
                "Param.X // Param.Y > 1",
                "~~~~~~~~^~~~~~~~~~",
                "Evaluated for Step 'S'.",
            ),
            &division_error(
                "jobEnvironments[0] -> enableIf",
                "Param.X // Param.Y > 0",
                "~~~~~~~~^~~~~~~~~~",
                ENABLE_IF_NOTE,
            ),
            &division_error(
                "steps[2] -> stepEnvironments[0] -> enableIf",
                "Param.X // Param.Y > 0",
                "~~~~~~~~^~~~~~~~~~",
                STEP_NOTE,
            ),
        ],
    );
}

/// An `ON_REQUEST` Job Environment that no Step requests has its
/// `hostRequirements` resolved once for the Job, once.
#[test]
fn host_requirements_no_step_requests_are_resolved_for_the_job_once() {
    creation_fails(
        &format!(
            "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  hostRequirements:\n    amounts: [{{name: amount.custom, min: '{{{{Param.X // Param.Y}}}}'}}]\n  variables: {{V: v}}\nsteps:\n- name: S\n{SCRIPT}"
        ),
        &[],
        &[("Y", "0")],
        &[&format!(
            "jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Division by zero. {REQUIREMENTS_NOTE}\n  Param.X // Param.Y\n  ~~~~~~~~^~~~~~~~~~"
        )],
    );
}

/// With `CONTROL_FLOW`, an Environment's list-form `anyOf` is held to the
/// count rules of a full resolution where it is resolved once for the Job
/// (only a pending Step requests it) and where it is superseded for a Step
/// with a value unresolved: fifty values and one that is a string whatever
/// `N` is make more than fifty, and fifty and one that may be null do not,
/// so Job creation succeeds.
#[test]
fn an_attribute_list_count_is_checked_for_the_job_and_when_superseded() {
    let values: Vec<String> = (0..50).map(|i| format!("'v{i}'")).collect();
    let fifty = format!("\"{{{{ [{}] }}}}\"", values.join(", "));
    let env = |name: &str, extra: &str, last: &str| {
        format!(
            "- name: {name}\n{extra}  envParameterDefinitions: [{{name: N, type: INT}}]\n  hostRequirements:\n    attributes: [{{name: custom:attr.f, anyOf: [{fifty}, {last}]}}]\n  variables: {{V: v}}\n"
        )
    };
    let body = |last: &str| {
        format!(
            "jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n{}{}steps:\n{PRODUCER}- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic, parameters: {{N: 1}}}}]\n{SCRIPT}- name: S\n  dependencies: [{{environment: E, parameters: {{N: '{{{{Param.X // Param.Y}}}}'}}}}]\n{SCRIPT}",
            env("E", "  activation: ON_REQUEST\n  exclusiveGroup: G\n", last),
            env("Lic", "  activation: ON_REQUEST\n", last),
        )
    };
    let more = |i: usize, note: &str| {
        format!(
            "jobEnvironments[{i}] -> hostRequirements -> attributes[0] -> anyOf:\n\tattribute \
             'custom:attr.f' of Environment '{}' has more than 50 anyOf values after resolution, \
             exceeding the maximum of 50 (Template Schemas §3.3.2). {note}",
            if i == 1 { "E" } else { "Lic" }
        )
    };
    // Y of 0 makes S's value of N fail to resolve, so E's are checked with
    // N unresolved. The last item reads Param.X, so template validation
    // does not know its type, or its count (a `string` item would be
    // counted there); with X known, it is one string.
    let jt = jt_ok(&body("\"{{ 'x' if Param.X > 0 else ['a', 'b'] }}\""));
    assert_errors(
        &create_with(&jt, &[], &[("Y", "0")])
            .unwrap_err()
            .to_string(),
        "JobTemplate",
        &[
            &more(1, "Resolved for Step 'S'."),
            &more(2, REQUIREMENTS_NOTE),
        ],
    );
    let jt = jt_ok(&body("\"{{ None if Env.Param.N > 0 else 'z' }}\""));
    create_with(&jt, &[], &[("Y", "0")]).unwrap_or_else(|e| panic!("job creation failed:\n{e}"));
}

/// A Step whose selection job creation applies evaluates the Environment's
/// `enableIf` with its own values, so it is not also evaluated for the
/// Job, and an error that depends on the unresolved values is not reported.
#[test]
fn an_enable_if_an_applied_step_evaluates_is_not_evaluated_for_the_job_again() {
    let body = format!(
        "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  enableIf: Param.X // Param.Y > 0\n  variables: {{V: v}}\nsteps:\n{PRODUCER}- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic}}]\n{SCRIPT}- name: S\n  dependencies: [{{environment: Lic}}]\n{SCRIPT}"
    );
    creation_fails(
        &body,
        &[],
        &[("Y", "0")],
        &[&division_error(
            "jobEnvironments[0] -> enableIf",
            "Param.X // Param.Y > 0",
            "~~~~~~~~^~~~~~~~~~",
            "Evaluated for Step 'S'.",
        )],
    );
    // 10 // N fails only for an N of 0, which no Step supplies.
    let jt = jt_ok(
        &format!(
            "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  envParameterDefinitions: [{{name: N, type: INT}}]\n  enableIf: 10 // Env.Param.N > 0\n  variables: {{V: v}}\nsteps:\n{PRODUCER}- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic, parameters: {{N: 0}}}}]\n{SCRIPT}"
        ),
    );
    create_with(&jt, &[], &[]).unwrap_or_else(|e| panic!("job creation failed:\n{e}"));
}

/// An attached Environment that only a skipped Step requests is evaluated
/// for the Job too.
#[test]
fn an_attached_environments_enable_if_is_evaluated_for_the_job() {
    let attached = env_ok(
        "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_PARAMS]\nenvironment:\n  name: Lic\n  activation: ON_REQUEST\n  enableIf: 1 // (Job.Name == 'J' and 0 or 1) > 0\n  variables: {V: v}\n",
    );
    let body = format!(
        "steps:\n- name: S\n  enableIf: Param.Run\n  dependencies: [{{environment: Lic}}]\n{SCRIPT}"
    );
    let jt = jt_ok(&body);
    let err = create_with(&jt, std::slice::from_ref(&attached), &[("Run", "false")])
        .expect_err("expected job creation to fail");
    assert_errors(
        &err.to_string(),
        "Submission",
        &[&division_error(
            "EnvironmentTemplate[0] -> environment -> enableIf",
            "1 // (Job.Name == 'J' and 0 or 1) > 0",
            "~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~",
            ENABLE_IF_NOTE,
        )],
    );
}

/// An Environment's `hostRequirements` that only a pending Step's selection
/// resolves are resolved once for the Job at Job creation.
#[test]
fn host_requirements_only_a_pending_step_resolves_are_resolved_for_the_job() {
    let env = "jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  hostRequirements:\n    amounts: [{name: amount.custom, min: '{{Param.X // Param.Y}}'}]\n  variables: {V: v}\n";
    let pending = format!(
        "- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic}}]\n{SCRIPT}"
    );
    let error = |note: &str| {
        format!(
            "jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Division by zero. {note}\n  Param.X // Param.Y\n  ~~~~~~~~^~~~~~~~~~"
        )
    };
    creation_fails(
        &format!("{env}steps:\n{PRODUCER}{pending}"),
        &[],
        &[("Y", "0")],
        &[&error(REQUIREMENTS_NOTE)],
    );
    // A Step whose selection is applied resolves them, once.
    creation_fails(
        &format!("{env}steps:\n{PRODUCER}{pending}- name: S\n  dependencies: [{{environment: Lic}}]\n{SCRIPT}"),
        &[],
        &[("Y", "0")],
        &[
            "jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Division by zero. Resolved for Step 'S'.\n  Param.X // Param.Y\n  ~~~~~~~~^~~~~~~~~~",
        ],
    );
}

/// An attribute's `anyOf` written as one expression that is a list of
/// lists whatever `Env.Param.P` is fails wherever Job creation resolves an
/// Environment's `hostRequirements` (§4 `<Environment>` items 5 and 7):
/// once for the Job with `CONTROL_FLOW`'s note when no Step whose selection
/// is made at Job creation resolves them (no Step, only a pending Step, a
/// skipped Step, or a loop body Step requests the Environment), and for
/// the Step otherwise, once in either case. The Environment Template is
/// attached without template validation, which would reject it first.
#[test]
fn a_list_of_lists_attribute_is_rejected_wherever_job_creation_resolves_it() {
    let expr = "[Env.Param.P]";
    let attached: EnvironmentTemplate = serde_json::from_value(yaml(&format!(
        "{ENV_HEAD}environment:\n  name: Lic\n  activation: ON_REQUEST\n  \
         envParameterDefinitions: [{{name: P, type: 'LIST[STRING]', default: [a]}}]\n  \
         hostRequirements: {{attributes: [{{name: custom:attr.a, anyOf: \"{{{{ {expr} }}}}\"}}]}}\n  \
         variables: {{V: v}}\n"
    )))
    .expect("deserializes without validation");
    let request = "  dependencies: [{environment: Lic}]\n";
    let error = |note: &str| {
        format!(
            "EnvironmentTemplate[0] -> environment -> hostRequirements -> attributes[0] -> \
             anyOf:\n\tFormat string error: Cannot coerce list[list[string]] to \
             list[string]?. {note}\n  {expr}\n  ^{}",
            "~".repeat(expr.len() - 1)
        )
    };
    let once_for_the_job = error(REQUIREMENTS_NOTE);
    let pending = format!(
        "{PRODUCER}- name: C\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}, {{environment: Lic}}]\n{SCRIPT}"
    );
    let for_s = error("Resolved for Step 'S'.");
    for (steps, expected) in [
        (format!("- name: S\n{SCRIPT}"), &once_for_the_job),
        (pending.clone(), &once_for_the_job),
        (
            format!("- name: S\n  enableIf: 'false'\n{request}{SCRIPT}"),
            &once_for_the_job,
        ),
        (
            "- name: L\n  loop:\n    until: Loop.Iteration >= 1\n    maxIterations: 3\n    steps:\n    - name: B\n      dependencies: [{environment: Lic}]\n      script: {actions: {onRun: {command: x}}}\n".to_string(),
            &once_for_the_job,
        ),
        (format!("{pending}- name: S\n{request}{SCRIPT}"), &for_s),
    ] {
        let jt = jt_ok(&format!("steps:\n{steps}"));
        let err = create_with(&jt, std::slice::from_ref(&attached), &[])
            .expect_err("expected job creation to fail");
        assert_errors(&err.to_string(), "Submission", &[expected]);
    }
    // Superseded for S by an earlier member of its group, and resolved for
    // S, once.
    let first: EnvironmentTemplate = serde_json::from_value(yaml(&format!(
        "{ENV_HEAD}environment:\n  name: First\n  exclusiveGroup: G\n  variables: {{V: v}}\n"
    )))
    .expect("deserializes");
    let grouped: EnvironmentTemplate = serde_json::from_value(yaml(&format!(
        "{ENV_HEAD}environment:\n  name: Lic\n  exclusiveGroup: G\n  \
         envParameterDefinitions: [{{name: P, type: 'LIST[STRING]', default: [a]}}]\n  \
         hostRequirements: {{attributes: [{{name: custom:attr.a, anyOf: \"{{{{ {expr} }}}}\"}}]}}\n  \
         variables: {{V: v}}\n"
    )))
    .expect("deserializes without validation");
    let jt = jt_ok(&format!("steps:\n- name: S\n{SCRIPT}"));
    let err = create_with(&jt, &[first, grouped], &[]).expect_err("expected job creation to fail");
    assert_errors(
        &err.to_string(),
        "Submission",
        &[&for_s.replace("EnvironmentTemplate[0]", "EnvironmentTemplate[1]")],
    );
}

// ── Step Environments ─────────────────────────────────────────────

/// A Step whose script reads a `Steps.*` value has its remaining group
/// evaluated at step input binding, so its Step Environments' `enableIf`
/// is evaluated once for the Job at Job creation, with `Steps.*` and the
/// Step's `let` bindings unresolved and `Step.Name` concrete.
#[test]
fn a_pending_steps_step_environment_enable_if_is_evaluated_for_the_job() {
    let step = |enable_if: &str| {
        format!(
            "steps:\n{PRODUCER}- name: C\n  let: ['k = Param.X']\n  dependencies: [{{dependsOn: P}}]\n  stepEnvironments:\n  - name: CEnv\n    enableIf: {enable_if}\n    variables: {{V: v}}\n  script: {{actions: {{onRun: {{command: '{{{{Steps.P.Output.Go}}}}'}}}}}}\n"
        )
    };
    creation_fails(
        &step("\"Param.X // Param.Y > 0 and Steps.P.Output.Go\""),
        &[],
        &[("Y", "0")],
        &[&division_error(
            "steps[1] -> stepEnvironments[0] -> enableIf",
            "Param.X // Param.Y > 0 and Steps.P.Output.Go",
            "~~~~~~~~^~~~~~~~~~",
            STEP_NOTE,
        )],
    );
    // `Step.Name` is concrete.
    let jt = jt_ok(&step(
        "\"1 // (0 if Step.Name == 'C' else 1) > 0 or Steps.P.Output.Go\"",
    ));
    assert_errors(
        &create_with(&jt, &[], &[]).unwrap_err().to_string(),
        "JobTemplate",
        &[&division_error(
            "steps[1] -> stepEnvironments[0] -> enableIf",
            "1 // (0 if Step.Name == 'C' else 1) > 0 or Steps.P.Output.Go",
            "~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~",
            STEP_NOTE,
        )],
    );
    // An error that depends on a `Steps.*` value or a `let` binding, which
    // are unresolved, is not reported.
    for enable_if in [
        "\"1 // (1 if Steps.P.Output.Go else 0) > 0\"",
        "\"1 // (k - 10) > 0 or Steps.P.Output.Go\"",
    ] {
        let jt = jt_ok(&step(enable_if));
        create_with(&jt, &[], &[]).unwrap_or_else(|e| panic!("{enable_if}: {e}"));
    }
}

/// A Step skipped at Job creation has its Step Environments' `enableIf`
/// evaluated once for the Job. A Step whose remaining group job creation
/// evaluates evaluates it with its own values instead, once.
#[test]
fn a_skipped_steps_step_environment_enable_if_is_evaluated_for_the_job() {
    let body = format!(
        "steps:\n- name: S\n  enableIf: Param.Run\n  stepEnvironments:\n  - name: SEnv\n    enableIf: Param.X // Param.Y > 0\n    variables: {{V: v}}\n{SCRIPT}"
    );
    creation_fails(
        &body,
        &[],
        &[("Run", "false"), ("Y", "0")],
        &[&division_error(
            "steps[0] -> stepEnvironments[0] -> enableIf",
            "Param.X // Param.Y > 0",
            "~~~~~~~~^~~~~~~~~~",
            STEP_NOTE,
        )],
    );
    let jt = jt_ok(&body);
    assert_errors(
        &create_with(&jt, &[], &[("Y", "0")]).unwrap_err().to_string(),
        "JobTemplate",
        &["steps[0] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Division by zero\n  Param.X // Param.Y > 0\n  ~~~~~~~~^~~~~~~~~~"],
    );
}

/// Two skipped Steps' Step Environment errors evaluated once for the Job
/// are filed by Step, in template order, and then by entry: S's second
/// entry's before T's first.
#[test]
fn two_skipped_steps_step_environment_errors_follow_the_template_order() {
    let body = format!(
        "steps:\n- name: S\n  enableIf: Param.Run\n  stepEnvironments:\n  - name: SEnv0\n    variables: {{V: v}}\n  - name: SEnv1\n    enableIf: Param.X // Param.Y > 0\n    variables: {{V: v}}\n{SCRIPT}- name: T\n  enableIf: Param.Run\n  stepEnvironments:\n  - name: TEnv0\n    enableIf: Param.X // Param.Y > 1\n    variables: {{V: v}}\n{SCRIPT}"
    );
    creation_fails(
        &body,
        &[],
        &[("Run", "false"), ("Y", "0")],
        &[
            &division_error(
                "steps[0] -> stepEnvironments[1] -> enableIf",
                "Param.X // Param.Y > 0",
                "~~~~~~~~^~~~~~~~~~",
                STEP_NOTE,
            ),
            &division_error(
                "steps[1] -> stepEnvironments[0] -> enableIf",
                "Param.X // Param.Y > 1",
                "~~~~~~~~^~~~~~~~~~",
                STEP_NOTE,
            ),
        ],
    );
}

/// Nothing of a Step of a loop's body is evaluated at Job creation, so its
/// Step Environments' `enableIf` is evaluated once for the Job, with
/// `Loop.*` unresolved and the body Step's `Step.Name` concrete.
#[test]
fn a_body_steps_step_environment_enable_if_is_evaluated_for_the_job() {
    let body = |enable_if: &str| {
        format!(
            "steps:\n- name: L\n  loop:\n    until: Loop.Iteration >= 1\n    maxIterations: 3\n    steps:\n    - name: B\n      stepEnvironments:\n      - name: BEnv\n        enableIf: {enable_if}\n        variables: {{V: v}}\n      script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    creation_fails(
        &body("Param.X // Param.Y > Loop.Iteration"),
        &[],
        &[("Y", "0")],
        &[&division_error(
            "steps[0] -> loop -> steps[0] -> stepEnvironments[0] -> enableIf",
            "Param.X // Param.Y > Loop.Iteration",
            "~~~~~~~~^~~~~~~~~~",
            STEP_NOTE,
        )],
    );
    let jt = jt_ok(&body(
        "\"1 // (0 if Step.Name == 'B' else 1) > Loop.Iteration\"",
    ));
    assert_errors(
        &create_with(&jt, &[], &[]).unwrap_err().to_string(),
        "JobTemplate",
        &[&division_error(
            "steps[0] -> loop -> steps[0] -> stepEnvironments[0] -> enableIf",
            "1 // (0 if Step.Name == 'B' else 1) > Loop.Iteration",
            "~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~",
            STEP_NOTE,
        )],
    );
    // An error that depends on a `Loop.*` value is not reported.
    let jt = jt_ok(&body("\"1 // Loop.Iteration > 0\""));
    create_with(&jt, &[], &[]).unwrap_or_else(|e| panic!("job creation failed:\n{e}"));
}

/// A Step whose Environment selection fails at Job creation evaluates no
/// other group, so its Step Environments' `enableIf` is evaluated once for
/// the Job too, after the selection's error.
#[test]
fn a_step_with_a_failed_selection_has_its_step_environments_evaluated_for_the_job() {
    let body = format!(
        "steps:\n- name: S\n  dependencies: [{{environment: Missing}}]\n  stepEnvironments:\n  - name: SEnv\n    enableIf: Param.X // Param.Y > 0\n    variables: {{V: v}}\n{SCRIPT}"
    );
    let jt = jt_ok(&body);
    let err = create_with(&jt, &[], &[("Y", "0")]).expect_err("expected job creation to fail");
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            "steps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).",
            &division_error(
                "steps[0] -> stepEnvironments[0] -> enableIf",
                "Param.X // Param.Y > 0",
                "~~~~~~~~^~~~~~~~~~",
                STEP_NOTE,
            ),
        ],
    );
}

/// A Step whose Task enumeration fails at Job creation stops Job creation
/// before its remaining group, so its Step Environments' `enableIf` is
/// evaluated once for the Job, filed with the step 6 errors, before the
/// abort's.
#[test]
fn a_step_whose_task_enumeration_fails_has_its_step_environments_evaluated_for_the_job() {
    let body = format!(
        "steps:\n- name: S\n  parameterSpace:\n    taskParameterDefinitions: [{{name: I, type: INT, range: '{{{{[Param.X // Param.Y]}}}}'}}]\n  stepEnvironments:\n  - name: SEnv\n    enableIf: Param.X // Param.Y > 0\n    variables: {{V: v}}\n{SCRIPT}"
    );
    let jt = jt_ok(&body);
    let err = create_with(&jt, &[], &[("Y", "0")]).expect_err("expected job creation to fail");
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[
            &division_error(
                "steps[0] -> stepEnvironments[0] -> enableIf",
                "Param.X // Param.Y > 0",
                "~~~~~~~~^~~~~~~~~~",
                STEP_NOTE,
            ),
            "steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range:\n\tDivision by zero\n  [Param.X // Param.Y]\n   ~~~~~~~~^~~~~~~~~~",
        ],
    );
}

/// The wrap hooks of an Environment's `script`, at `indent`.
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

/// The single-layer rule's error, found before a Step's remaining group's
/// inputs are concrete (RFC 0011 `<Environment>` item 6), fails the group
/// without evaluating it, so the Step's Step Environments' `enableIf` is
/// still evaluated once for the Job. B's remaining group waits on C, and B
/// is known to enter the wrapping JW and SW.
#[test]
fn an_early_wrap_layer_error_leaves_the_step_environments_to_the_job() {
    let src = format!(
        "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, WRAP_ACTIONS]\nname: J\nparameterDefinitions:\n- {{name: X, type: INT, default: 10}}\n- {{name: Y, type: INT, default: 1}}\njobEnvironments:\n- name: JW{}\nsteps:\n- name: C\n  dependencies: [{{environment: JW, enableIf: 'false'}}]\n  outputVariables: [{{name: Out, type: STRING}}]\n{SCRIPT}- name: B\n  enableIf: Param.X > 0\n  dependencies: [{{dependsOn: C}}]\n  stepEnvironments:\n  - name: SE\n    enableIf: Param.X // Param.Y > 0\n    variables: {{V: v}}\n  - name: SW\n    enableIf: \"Steps.C.Output.Out == 'a' or true\"{}\n  script: {{actions: {{onRun: {{command: echo, args: ['{{{{Steps.C.Output.Out}}}}']}}}}}}\n",
        wrap_hooks("  "),
        wrap_hooks("    ")
    );
    let jt = decode_job_template(yaml(&src), Some(ALLOW), &CallerLimits::default())
        .unwrap_or_else(|e| panic!("expected a valid Job Template, got:\n{e}\n\n{src}"));
    assert_errors(
        &create_with(&jt, &[], &[("Y", "0")]).unwrap_err().to_string(),
        "JobTemplate",
        &[
            "steps[1]:\n\tits Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'JW', 'SW' (stepEnvironments). A Session may have at most one Environment defining wrap hooks (RFC 0008).",
            &division_error(
                "steps[1] -> stepEnvironments[0] -> enableIf",
                "Param.X // Param.Y > 0",
                "~~~~~~~~^~~~~~~~~~",
                STEP_NOTE,
            ),
        ],
    );
}
