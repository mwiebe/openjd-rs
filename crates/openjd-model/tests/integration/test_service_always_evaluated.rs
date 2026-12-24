// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `SERVICE` with `ENV_PARAMS`: job creation evaluates an Environment's own
//! `enableIf` and resolves its `hostRequirements` for a Service as for a
//! Step (Template Schemas §3.2, the paragraph before constraint 10; §4
//! items 5–7; §7.4.1 steps 6 and 8). `test_env_params_always_evaluated.rs`
//! covers the Steps.
//!
//! - For a Service, a Job Template's or an Environment Template's, for
//!   which an Environment is superseded, the `enableIf` is evaluated with
//!   the Service's effective values and the `hostRequirements` resolved for
//!   it, unless the `enableIf` is `false`. Their errors are reported, naming
//!   the Service; the requirements are not combined.
//! - An evaluation or resolution for a Service counts as one for a Step:
//!   an `enableIf` that a Service evaluates, or `hostRequirements` that a
//!   Service resolves, is not evaluated again once for the Job.
//! - A stopped Service evaluates nothing, as a stopped Step does, so the
//!   Environments it would have entered are evaluated once for the Job,
//!   and in a Job with Services the note names Steps and Services.
//! - An attached Service counts only when it is used: one whose scope is
//!   empty does not, and while a Step or Service is stopped none does.
//! - `check_environment_templates` evaluates nothing for the Job.

use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{decode_environment_template, decode_job_template, CallerLimits};

use crate::env_params_common::{assert_errors, template_ctx, yaml, Attached};

/// The extensions the templates are decoded with.
const ALLOW: &[&str] = &["SERVICE", "ENV_PARAMS", "EXPR"];

/// The head of a Job Template named `J` with `SERVICE`.
const HEAD: &str = "specificationVersion: jobtemplate-2023-09\n\
                    extensions: [SERVICE, ENV_PARAMS, EXPR]\nname: J\n";

/// The head of an Environment Template with `SERVICE`.
const ET_HEAD: &str = "specificationVersion: environment-2023-09\n\
                       extensions: [SERVICE, ENV_PARAMS, EXPR]\n";

/// The Job Parameters `X` (INT, default 10) and `Y` (INT, default 1);
/// `Y = 0` makes `Param.X // Param.Y` fail.
const PARAMS: &str = "parameterDefinitions:\n\
                      - {name: X, type: INT, default: 10}\n- {name: Y, type: INT, default: 1}\n";

/// A Service's `ports` and `script`.
const SERVICE_BODY: &str =
    "  ports: [{name: main}]\n  script: {actions: {onRun: {command: run}}}\n";

/// The note on an error of an Environment's `enableIf` evaluated for the
/// Job, in a Job with Services.
const ENABLE_IF_NOTE: &str = "Evaluated once for the Job, since no Step or Service evaluated it, \
                              with every Env.Param.* and Env.RawParam.* unresolved.";

/// The note on an error of an Environment's `hostRequirements` resolved for
/// the Job, in a Job with Services.
const REQUIREMENTS_NOTE: &str = "Resolved once for the Job, since no Step or Service resolved \
                                 them, with every Env.Param.* and Env.RawParam.* unresolved.";

/// The error at `path -> enableIf` of a division by zero, with `note`.
fn division_error(path: &str, note: &str) -> String {
    format!("{path} -> enableIf:\n\tcould not be evaluated: Division by zero. {note}")
}

/// The error of `custom:attr.f`'s `anyOf` of the Environment at `env`,
/// resolved: `error` (the format string error), with `note`.
fn resolved_error(env: &str, error: &str, note: &str) -> String {
    format!(
        "{env} -> hostRequirements -> attributes[0] -> anyOf:\n\tFormat string error: {error}. \
         {note}"
    )
}

/// The error of `custom:attr.f`'s `anyOf[0]` of the Environment at `env`,
/// checked as template validation checks it and worded as a full
/// resolution words it: `error`, with `note`.
fn checked_error(env: &str, error: &str, note: &str) -> String {
    format!(
        "{env} -> hostRequirements -> attributes[0] -> anyOf[0]:\n\tFormat string error: \
         {error}. {note}"
    )
}

/// An index `5` out of bounds for `['a']`.
const INDEX_5: &str = "Index 5 out of bounds for list of length 1";

/// A division by zero.
const DIVISION: &str = "Division by zero";

/// `custom:attr.f`'s requirement, `anyOf: [<value>]`.
fn requires(value: &str) -> String {
    format!("hostRequirements: {{attributes: [{{name: custom:attr.f, anyOf: [\"{value}\"]}}]}}, ")
}

/// Decode `jt` and `ets` with `SERVICE`, submitted with `params`.
fn submission(jt: &str, ets: &[&str], params: &[(&str, &str)]) -> Attached {
    let decode_jt = |s: &str| -> JobTemplate {
        decode_job_template(yaml(s), Some(ALLOW), &CallerLimits::default())
            .unwrap_or_else(|e| panic!("expected a valid Job Template, got:\n{e}"))
    };
    let decode_et = |s: &str| -> EnvironmentTemplate {
        decode_environment_template(yaml(s), Some(ALLOW), &CallerLimits::default())
            .unwrap_or_else(|e| panic!("expected a valid Environment Template, got:\n{e}"))
    };
    Attached::of(
        decode_jt(jt),
        ets.iter().map(|s| decode_et(s)).collect(),
        params,
    )
}

/// The model an error of `sub` is reported for: `Submission` with
/// attachments, `JobTemplate` without.
fn model(sub: &Attached) -> &'static str {
    if sub.envs.is_empty() {
        "JobTemplate"
    } else {
        "Submission"
    }
}

/// Job creation of `jt` with `ets` and `params` fails with exactly
/// `expected`.
fn create_err(jt: &str, ets: &[&str], params: &[(&str, &str)], expected: &[&str]) {
    let sub = submission(jt, ets, params);
    let err = sub.create().expect_err("expected job creation to fail");
    assert_errors(&err.to_string(), model(&sub), expected);
}

/// `check_environment_templates` of `jt` with `ets` passes with no warning.
fn check_ok(jt: &str, ets: &[&str]) {
    let sub = submission(jt, ets, &[]);
    let warnings = openjd_model::check_environment_templates(
        &sub.jt,
        &sub.attachments(),
        &template_ctx(&sub.jt),
    )
    .unwrap_or_else(|e| panic!("check failed:\n{e}"));
    assert_eq!(warnings, Vec::new());
}

// ── A superseded Environment (§4 item 7, §7.4.1 steps 6 and 8) ────────

/// A Job Template with the Job Environments `A` and `B` of group `G`, `B`
/// with `b` (its own fields) and the INT parameter `N` (default 1); the
/// Service `X`, whose entry for `B` supplies `N: <n>`; and the Step `S`,
/// which lists `X` and supplies `N: <step_n>` to `B`, or nothing when
/// `step_n` is empty. `A` is entered and `B` superseded, for both.
fn grouped(b: &str, n: &str, step_n: &str) -> String {
    let step_entry = if step_n.is_empty() {
        String::new()
    } else {
        format!(", {{environment: B, parameters: {{N: {step_n}}}}}")
    };
    format!(
        "{HEAD}{PARAMS}- {{name: Many, type: STRING, default: many}}\n\
         jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n\
         - {{name: B, exclusiveGroup: G, {b}envParameterDefinitions: [{{name: N, type: INT, \
         default: 1}}], variables: {{V: b}}}}\n\
         services:\n- name: X\n  dependencies: [{{environment: B, parameters: {{N: {n}}}}}]\n\
         {SERVICE_BODY}\
         steps:\n- name: S\n  dependencies: [{{service: X}}{step_entry}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

/// JB-212 for a Service: the `enableIf` of an Environment superseded for a
/// Job Template's Service is evaluated with the Service's value, and its
/// error names the Service. With the same value as the Step's the two share
/// one evaluation, and the error names both.
#[test]
fn a_superseded_environments_enable_if_is_evaluated_for_a_service() {
    let b = "enableIf: \"10 // Env.Param.N > 0\", ";
    create_err(
        &grouped(b, "0", ""),
        &[],
        &[],
        &[&division_error(
            "jobEnvironments[1]",
            "Evaluated for Service 'X'.",
        )],
    );
    create_err(
        &grouped(b, "0", "0"),
        &[],
        &[],
        &[&division_error(
            "jobEnvironments[1]",
            "Evaluated for Step 'S' and Service 'X'.",
        )],
    );
}

/// JB-216 for a Service: the `hostRequirements` of an Environment
/// superseded for a Job Template's Service are resolved for it, with its
/// value (the Step's, 1, resolves), or checked as `unresolved[T]` with one
/// that does not convert; an `enableIf` that is `false` for the Service
/// leaves them unresolved for it.
#[test]
fn a_superseded_environments_host_requirements_are_resolved_for_a_service() {
    let b = requires("{{ ['a'][Env.Param.N - 1] }}");
    create_err(
        &grouped(&b, "6", ""),
        &[],
        &[],
        &[&resolved_error(
            "jobEnvironments[1]",
            INDEX_5,
            "Resolved for Service 'X'.",
        )],
    );
    // `false` for the Step, whose value is 1, and unresolved for the
    // Service, whose value does not convert.
    let partial = format!(
        "enableIf: \"Env.Param.N != 1\", {}",
        requires("{{ ['a'][Param.X - 5] }}{{ Env.Param.N }}")
    );
    create_err(
        &grouped(&partial, "\"{{Param.Many}}\"", ""),
        &[],
        &[],
        &[&checked_error(
            "jobEnvironments[1]",
            INDEX_5,
            "Resolved for Service 'X'.",
        )],
    );
    let disabled = format!("enableIf: \"Env.Param.N < 5\", {b}");
    submission(&grouped(&disabled, "6", ""), &[], &[])
        .create()
        .unwrap_or_else(|e| panic!("job creation failed:\n{e}"));
}

/// An Environment Template with the `BY_DEFAULT` Environment `A` of group
/// `G`, attached before [`attached_b`].
const ATTACHED_A: &str = "environment: {name: A, exclusiveGroup: G, variables: {V: a}}\n";

/// An Environment Template with the Environment `B` of group `G`, with `b`
/// (its own fields) and the INT parameter `N` (default 1), and the Service
/// `X`, whose entry for `B` supplies `N: <n>`.
fn attached_b(b: &str, n: &str) -> String {
    format!(
        "{ET_HEAD}environment: {{name: B, exclusiveGroup: G, {b}envParameterDefinitions: \
         [{{name: N, type: INT, default: 1}}], variables: {{V: b}}}}\n\
         services:\n- name: X\n  dependencies: [{{environment: B, parameters: {{N: {n}}}}}]\n\
         {SERVICE_BODY}"
    )
}

/// A Job Template whose Step `S` lists the attached Service `X` through its
/// `externalServices` requirement, so that `X` is used.
fn requires_x(extra: &str) -> String {
    format!(
        "{HEAD}{PARAMS}{extra}externalServices:\n- {{name: X, ports: [{{name: main}}]}}\n\
         steps:\n- name: S\n  dependencies: [{{service: X}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

/// The same for an Environment Template's Service: `B`, attached after
/// `A` of the same group, is superseded for the Service `X` of its own
/// document, whose value fails `B`'s `enableIf` and `hostRequirements`.
/// Each error names the Service with its document; `B` is not evaluated
/// again for the Job.
#[test]
fn a_superseded_environment_is_evaluated_for_an_environment_templates_service() {
    let a = format!("{ET_HEAD}{ATTACHED_A}");
    create_err(
        &requires_x(""),
        &[
            &a,
            &attached_b("enableIf: \"10 // Env.Param.N > 0\", ", "0"),
        ],
        &[],
        &[&division_error(
            "EnvironmentTemplate[1] -> environment",
            "Evaluated for Service 'X' (EnvironmentTemplate[1]).",
        )],
    );
    create_err(
        &requires_x(""),
        &[
            &a,
            &attached_b(&requires("{{ ['a'][Env.Param.N - 1] }}"), "6"),
        ],
        &[],
        &[&resolved_error(
            "EnvironmentTemplate[1] -> environment",
            INDEX_5,
            "Resolved for Service 'X' (EnvironmentTemplate[1]).",
        )],
    );
}

// ── Evaluated for a Service, so not for the Job (§4 items 5 and 6) ────

/// An `ON_REQUEST` Environment `E` with `e` (its own fields) and the INT
/// parameter `N` (default 1).
fn on_request(e: &str) -> String {
    format!(
        "{{name: E, activation: ON_REQUEST, {e}envParameterDefinitions: [{{name: N, type: INT, \
         default: 1}}], variables: {{V: e}}}}"
    )
}

/// `E`'s `enableIf`, which fails with `Y = 0` whatever `N` is.
const FAILING_ENABLE_IF: &str = "enableIf: \"Param.X // Param.Y + Env.Param.N > 0\", ";

/// `E`'s `hostRequirements` value, which fails with `Y = 0` whatever `N`
/// is.
const FAILING_VALUE: &str = "{{ ['a'][Param.X // Param.Y - 5 + Env.Param.N] }}";

/// A Job Template whose `ON_REQUEST` Job Environment `E` (with `e`) only
/// its Service `X` requests, with `x_entry` (the rest of the entry); the
/// Step `S` lists `X`.
fn requested_by_the_service(e: &str, x_entry: &str) -> String {
    format!(
        "{HEAD}{PARAMS}jobEnvironments:\n- {}\n\
         services:\n- name: X\n  dependencies: [{{environment: E{x_entry}}}]\n{SERVICE_BODY}\
         steps:\n- name: S\n  dependencies: [{{service: X}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n",
        on_request(e)
    )
}

/// An `enableIf` and `hostRequirements` that only a Job Template's Service
/// evaluates and resolves are reported once, for the Service, and not
/// again for the Job.
#[test]
fn an_environment_only_a_service_requests_is_not_evaluated_again_for_the_job() {
    create_err(
        &requested_by_the_service(
            &format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE)),
            "",
        ),
        &[],
        &[("Y", "0")],
        &[
            &division_error("jobEnvironments[0]", "Evaluated for Service 'X'."),
            &resolved_error("jobEnvironments[0]", DIVISION, "Resolved for Service 'X'."),
        ],
    );
}

/// An Environment Template whose `ON_REQUEST` Environment `E` (with `e`)
/// only its Service `X` requests, with `x_entry` (the rest of the entry).
fn attached_requested_by_the_service(e: &str, x_entry: &str) -> String {
    format!(
        "{ET_HEAD}{PARAMS}environment: {}\n\
         services:\n- name: X\n  dependencies: [{{environment: E{x_entry}}}]\n{SERVICE_BODY}",
        on_request(e)
    )
}

/// The same for an Environment Template's Service that is used: its
/// evaluation and resolution count, so neither is repeated for the Job.
#[test]
fn an_environment_only_a_used_attached_service_requests_is_not_evaluated_again_for_the_job() {
    create_err(
        &requires_x(""),
        &[&attached_requested_by_the_service(
            &format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE)),
            "",
        )],
        &[("Y", "0")],
        &[
            &division_error(
                "EnvironmentTemplate[0] -> environment",
                "Evaluated for Service 'X' (EnvironmentTemplate[0]).",
            ),
            &resolved_error(
                "EnvironmentTemplate[0] -> environment",
                DIVISION,
                "Resolved for Service 'X' (EnvironmentTemplate[0]).",
            ),
        ],
    );
}

/// An Environment Template's Service whose scope is empty is never
/// started, and its errors from §7.4.1 steps 5–7 are not reported, so its
/// evaluation and resolution do not count: the Environment only it
/// requests is evaluated once for the Job, and the note names Steps and
/// Services, since the Job has one.
#[test]
fn an_environment_only_an_unused_attached_service_requests_is_evaluated_for_the_job() {
    let jt = format!(
        "{HEAD}{PARAMS}steps:\n- name: S\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
    create_err(
        &jt,
        &[&attached_requested_by_the_service(
            &format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE)),
            "",
        )],
        &[("Y", "0")],
        &[
            &division_error("EnvironmentTemplate[0] -> environment", ENABLE_IF_NOTE),
            &checked_error(
                "EnvironmentTemplate[0] -> environment",
                DIVISION,
                REQUIREMENTS_NOTE,
            ),
        ],
    );
}

// ── A stopped Service (§7.4.1 steps 2–4) ──────────────────────────────

/// An entry `enableIf` that fails with `Y = 0`.
const FAILING_ENTRY: &str = ", enableIf: \"Param.X // Param.Y > 0\"";

/// The step 2 error of [`FAILING_ENTRY`] on the first entry of the
/// Service at `path`.
fn entry_error(path: &str) -> String {
    format!("{path} -> dependencies[0] -> enableIf:\n\tcould not be evaluated: Division by zero")
}

/// A Job Template's Service stopped by an error in its entry's `enableIf`
/// evaluates nothing, as a stopped Step does: the `ON_REQUEST` Environment
/// only it requests is evaluated once for the Job, and the note names
/// Steps and Services.
#[test]
fn a_stopped_services_environments_are_evaluated_for_the_job() {
    create_err(
        &requested_by_the_service(
            &format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE)),
            FAILING_ENTRY,
        ),
        &[],
        &[("Y", "0")],
        &[
            &entry_error("services[0]"),
            &division_error("jobEnvironments[0]", ENABLE_IF_NOTE),
            &checked_error("jobEnvironments[0]", DIVISION, REQUIREMENTS_NOTE),
        ],
    );
}

/// The same for an Environment Template's Service, which with an error
/// from steps 2–4 is reported whatever its scope.
#[test]
fn a_stopped_attached_services_environments_are_evaluated_for_the_job() {
    create_err(
        &requires_x(""),
        &[&attached_requested_by_the_service(
            &format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE)),
            FAILING_ENTRY,
        )],
        &[("Y", "0")],
        &[
            &entry_error("EnvironmentTemplate[0] -> services[0]"),
            &division_error("EnvironmentTemplate[0] -> environment", ENABLE_IF_NOTE),
            &checked_error(
                "EnvironmentTemplate[0] -> environment",
                DIVISION,
                REQUIREMENTS_NOTE,
            ),
        ],
    );
}

/// While a Step is stopped, job creation computes no scopes and so uses
/// no attached Service, as when its scope is empty: the Environment that
/// only the attached Service `X` requests is evaluated once for the Job,
/// though `X` evaluated it, and the note names Steps and Services. The
/// Step `S` lists `X` and is stopped by the error in its entry for the
/// Job Environment `J`.
#[test]
fn an_environment_only_an_attached_service_requests_is_evaluated_for_the_job_while_a_step_is_stopped(
) {
    let jt = format!(
        "{HEAD}{PARAMS}jobEnvironments:\n- {{name: J, activation: ON_REQUEST, variables: {{V: j}}}}\n\
         externalServices:\n- {{name: X, ports: [{{name: main}}]}}\n\
         steps:\n- name: S\n  dependencies: [{{service: X}}, {{environment: J{FAILING_ENTRY}}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
    create_err(
        &jt,
        &[&attached_requested_by_the_service(
            &format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE)),
            "",
        )],
        &[("Y", "0")],
        &[
            "JobTemplate -> steps[0] -> dependencies[1] -> enableIf:\n\tcould not be evaluated: \
             Division by zero",
            &division_error("EnvironmentTemplate[0] -> environment", ENABLE_IF_NOTE),
            &checked_error(
                "EnvironmentTemplate[0] -> environment",
                DIVISION,
                REQUIREMENTS_NOTE,
            ),
        ],
    );
}

// ── check_environment_templates ───────────────────────────────────────

/// `check_environment_templates` evaluates nothing for the Job, for the
/// Services as for the Steps: the templates above pass it, since no Job
/// Parameter value is known.
#[test]
fn check_evaluates_nothing_for_the_job_for_services() {
    let both = format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE));
    check_ok(&requested_by_the_service(&both, ""), &[]);
    check_ok(&requested_by_the_service(&both, FAILING_ENTRY), &[]);
    check_ok(
        &requires_x(""),
        &[&attached_requested_by_the_service(&both, "")],
    );
    check_ok(
        &requires_x(""),
        &[&attached_requested_by_the_service(&both, FAILING_ENTRY)],
    );
}

/// The same beside a used attached Service of another document: only the
/// Services that are used count, each for the Environments it evaluated,
/// so the Environment only the unused one requests is still evaluated once
/// for the Job.
#[test]
fn an_environment_only_an_unused_attached_service_requests_is_evaluated_for_the_job_beside_a_used_one(
) {
    let jt = format!(
        "{HEAD}{PARAMS}externalServices:\n- {{name: W, ports: [{{name: main}}]}}\n\
         steps:\n- name: S\n  dependencies: [{{service: W}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
    let used = format!("{ET_HEAD}services:\n- name: W\n{SERVICE_BODY}");
    create_err(
        &jt,
        &[
            &attached_requested_by_the_service(
                &format!("{FAILING_ENABLE_IF}{}", requires(FAILING_VALUE)),
                "",
            ),
            &used,
        ],
        &[("Y", "0")],
        &[
            &division_error("EnvironmentTemplate[0] -> environment", ENABLE_IF_NOTE),
            &checked_error(
                "EnvironmentTemplate[0] -> environment",
                DIVISION,
                REQUIREMENTS_NOTE,
            ),
        ],
    );
}
