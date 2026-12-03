// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS`: job creation always evaluates an Environment's own
//! `enableIf` and resolves its `hostRequirements` (Template Schemas §4
//! items 5–7, §7.4.1 steps 6 and 8).
//!
//! - For a Step for which the Environment is superseded, the `enableIf` is
//!   evaluated with the Step's effective values, and a value that fails to
//!   resolve or does not convert is `unresolved[T]`; a missing value is
//!   still a constraint 7 error. Unless the `enableIf` is `false` for the
//!   Step, the `hostRequirements` are resolved the same way, and not
//!   combined with the Step's.
//! - An `enableIf` that no Step evaluates, and `hostRequirements` that no
//!   Step resolves, whatever the reason, are evaluated once for the Job,
//!   with every `Env.Param.*` and `Env.RawParam.*` unresolved (defaults
//!   unused), and for a Step Environment its Step's `let` bindings too. An
//!   error is reported only where it holds whatever those values are.

use openjd_model::job::HostRequirements;

use crate::env_params_common::{
    assert_errors, assert_message, at, check, create, create_err, create_ok, env, job_err, job_ok,
    missing_parameters_message, Submission, HEAD, STEP,
};

/// The constraint 7 error at `steps[0]` for Job Environment `label`'s
/// parameter `name`.
fn missing_named(label: &str, name: &str) -> String {
    at(
        "steps[0]",
        &missing_parameters_message("S", &format!("'{name}' of Environment {label}")),
    )
}

/// The note on an error of an Environment's `enableIf` evaluated for the Job.
const ENABLE_IF_NOTE: &str = "Evaluated once for the Job, since no Step evaluated it, with every \
                              Env.Param.* and Env.RawParam.* unresolved.";

/// The note on an error of a Step Environment's `enableIf` evaluated for the Job.
const STEP_ENABLE_IF_NOTE: &str = "Evaluated once for the Job, since the Step has an earlier \
                                   error, with the Step's let bindings unresolved.";

/// The note on an error of an Environment's `hostRequirements` resolved for the Job.
const REQUIREMENTS_NOTE: &str = "Resolved once for the Job, since no Step resolved them, with \
                                 every Env.Param.* and Env.RawParam.* unresolved.";

/// A Job Template with the Job Parameters `X` (INT, default 10), `Y` (INT,
/// default 1), `I` (INT, default 0) and `Many` (STRING, default `many`),
/// the Job Environments `A` and `B` of group `G`, `B` with `b` (its own
/// fields) and the INT parameter `N` with `n_def` (for example `minValue:
/// 5`), and one Step `S` whose entry for `B` supplies `N: <n>`, or none
/// when `n` is empty, and then has an `enableIf` that reads `Job.Name`, so
/// that template validation leaves `N` to job creation. `A` is entered and
/// `B` superseded.
fn grouped(b: &str, n_def: &str, n: &str) -> String {
    let params = if n.is_empty() {
        ", enableIf: \"Job.Name == 'J'\"".to_string()
    } else {
        format!(", parameters: {{N: {n}}}")
    };
    format!(
        "{HEAD}parameterDefinitions:\n\
         - {{name: X, type: INT, default: 10}}\n- {{name: Y, type: INT, default: 1}}\n\
         - {{name: I, type: INT, default: 0}}\n- {{name: Many, type: STRING, default: many}}\n\
         jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n\
         - {{name: B, exclusiveGroup: G, {b}envParameterDefinitions: [{{name: N, type: INT{n_def}}}], \
         variables: {{V: b}}}}\n\
         steps:\n- name: S\n  dependencies: [{{environment: B{params}}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

/// The `hostRequirements` field of an Environment requiring
/// `custom:attr.f` with `anyOf: ["<value>"]`.
fn requires(value: &str) -> String {
    format!("hostRequirements: {{attributes: [{{name: custom:attr.f, anyOf: [\"{value}\"]}}]}}, ")
}

/// The error at `path` of an index `5` out of bounds for `['a']` in a
/// resolved format string, with `note`.
fn index_error(path: &str, note: &str) -> String {
    format!("{path}:\n\tFormat string error: Index 5 out of bounds for list of length 1. {note}")
}

/// The error at `path` of an index `5` out of bounds for `['a']` that
/// template validation's checks find, at a list element's path, with
/// `note`: worded as a full resolution words it ([`index_error`]).
fn checked_index_error(path: &str, note: &str) -> String {
    index_error(path, note)
}

/// The error at `path -> enableIf` of a division by zero, with `note`.
fn division_error(path: &str, note: &str) -> String {
    format!("{path} -> enableIf:\n\tcould not be evaluated: Division by zero. {note}")
}

// ── A superseded Environment's enableIf (§4 item 7, §7.4.1 step 6) ───

/// JB-212, JB-213, JB-154: a superseded Environment's `enableIf` is
/// evaluated with the Step's value, which is used as it is: one that
/// breaks a constraint is not checked, and one that does not convert or
/// fails to resolve is `unresolved[int]`, so an error that depends on it is
/// not reported. A missing value it reads is only a constraint 7 error, and
/// one it does not read does not stop it.
#[test]
fn a_superseded_environments_enable_if_is_evaluated_for_the_step() {
    let b = "enableIf: \"10 // Env.Param.N > 0\", ";
    create_err(
        &grouped(b, "", "0"),
        &[],
        &[],
        "JobTemplate",
        &[&division_error(
            "jobEnvironments[1]",
            "Evaluated for Step 'S'.",
        )],
    );
    // A value below its minimum is not checked, and is used.
    create_err(
        &grouped(b, ", minValue: 5", "0"),
        &[],
        &[],
        "JobTemplate",
        &[&division_error(
            "jobEnvironments[1]",
            "Evaluated for Step 'S'.",
        )],
    );
    for (why, n) in [
        ("does not convert", "\"{{Param.Many}}\""),
        ("fails to resolve", "\"{{ [1][Param.I + 5] }}\""),
    ] {
        let job = create_ok(&grouped(b, "", n), &[], &[]);
        assert_eq!(
            job.job.steps[0].environment_parameters, None,
            "a value that {why}"
        );
    }
    create_err(
        &grouped(b, "", ""),
        &[],
        &[],
        "JobTemplate",
        &[&missing_named("'B'", "N")],
    );
    // A missing value it does not read does not stop it.
    let other = grouped(
        "enableIf: \"10 // Env.Param.K > 0\", ",
        "}, {name: K, type: INT",
        "0",
    )
    .replace(
        "parameters: {N: 0}",
        "parameters: {K: 0}, enableIf: \"Job.Name == 'J'\"",
    );
    create_err(
        &other,
        &[],
        &[],
        "JobTemplate",
        &[
            &missing_named("'B'", "N"),
            &division_error("jobEnvironments[1]", "Evaluated for Step 'S'."),
        ],
    );
}

// ── A superseded Environment's hostRequirements (§4 item 7, §7.4.1 step 8)

/// JB-218 to JB-221: a superseded Environment's `hostRequirements` are
/// resolved for the Step unless its `enableIf` is `false` for it, and are
/// not combined with the Step's, nor their discards recorded. With a value
/// that does not convert they are checked as at template validation: an
/// error that depends on it is not reported, and one that holds whatever
/// it is, is.
#[test]
fn a_superseded_environments_requirements_are_resolved_for_the_step() {
    let reqs = requires("{{ ['a'][Env.Param.N] }}");
    create_err(
        &grouped(&reqs, "", "5"),
        &[],
        &[],
        "JobTemplate",
        &[&index_error(
            "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf",
            "Resolved for Step 'S'.",
        )],
    );
    // false for the Step: not resolved.
    let job = create_ok(
        &grouped(&format!("enableIf: \"Env.Param.N < 1\", {reqs}"), "", "5"),
        &[],
        &[],
    );
    assert_eq!(job.job.steps[0].host_requirements, None);
    // An enableIf that is unresolved, since N does not convert, is not
    // false: the requirements are checked, and only the error that holds
    // whatever N is, is reported.
    let both =
        "hostRequirements: {attributes: [{name: custom:attr.f, anyOf: [\"{{ ['a'][Env.Param.N] \
                }}\"]}, {name: custom:attr.g, anyOf: [\"{{ ['a'][Param.X // 2] }}\"]}]}, \
                enableIf: \"Env.Param.N < 1\", ";
    create_err(
        &grouped(both, "", "\"{{Param.Many}}\""),
        &[],
        &[],
        "JobTemplate",
        &[&checked_index_error(
            "jobEnvironments[1] -> hostRequirements -> attributes[1] -> anyOf[0]",
            "Resolved for Step 'S'.",
        )],
    );
    let job = create_ok(&grouped(&reqs, "", "\"{{Param.Many}}\""), &[], &[]);
    assert_eq!(job.job.steps[0].host_requirements, None);
    // A missing value: only the constraint 7 error.
    create_err(
        &grouped(&reqs, "", ""),
        &[],
        &[],
        "JobTemplate",
        &[&missing_named("'B'", "N")],
    );
    // Not combined, and nothing discarded is recorded.
    let own = "  hostRequirements: {amounts: [{name: amount.custom, max: 1}]}\n";
    let b = "hostRequirements: {amounts: [{name: amount.custom, min: 2}], attributes: [{name: \
             custom:attr.c, anyOf: \"{{ None }}\"}]}, ";
    let jt = grouped(b, "", "5").replace("  script:", &format!("{own}  script:"));
    let job = create_ok(&jt, &[], &[]);
    let hr: &Option<HostRequirements> = &job.job.steps[0].host_requirements;
    let amounts = hr
        .as_ref()
        .and_then(|h| h.amounts.as_ref())
        .expect("amounts");
    assert_eq!(amounts.len(), 1);
    assert_eq!((amounts[0].min, amounts[0].max), (None, Some(1.0)));
    assert_eq!(job.discarded_host_requirements, vec![vec![]]);
}

// ── An enableIf evaluated once for the Job (§4 item 6) ───────────────

/// JB-214 to JB-217: an `enableIf` that no Step evaluates is evaluated once
/// for the Job, with the Job Parameters concrete and every Environment
/// parameter unresolved, its default unused. Where some Step evaluates it,
/// it is not evaluated again; where none does because a value it reads is
/// missing, it is.
#[test]
fn an_enable_if_no_step_evaluates_is_evaluated_for_the_job() {
    let on_request = |enable_if: &str| {
        format!(
            "{HEAD}parameterDefinitions:\n- {{name: X, type: INT, default: 10}}\n\
             - {{name: Y, type: INT, default: 1}}\njobEnvironments:\n\
             - {{name: L, activation: ON_REQUEST, enableIf: \"{enable_if}\", envParameterDefinitions: \
             [{{name: N, type: INT, default: 0}}], variables: {{V: l}}}}\n{STEP}"
        )
    };
    let job_param = on_request("Param.X // Param.Y > 0");
    create_err(
        &job_param,
        &[],
        &[("Y", "0")],
        "JobTemplate",
        &[&division_error("jobEnvironments[0]", ENABLE_IF_NOTE)],
    );
    create_ok(&job_param, &[], &[]);
    // Template validation cannot know Y, so it does not report it.
    assert_eq!(check(&job_param, &[]).unwrap(), Vec::<String>::new());
    // The default 0 is unused, so N is unresolved.
    create_ok(&on_request("10 // Env.Param.N > 0"), &[], &[]);

    // An attachment that no Step requests.
    let attached = env("name: E, activation: ON_REQUEST, enableIf: \"Job.EnvNames[5] == 'x'\"");
    create_err(
        &format!("{HEAD}{STEP}"),
        &[&attached],
        &[],
        "Submission",
        &[&format!(
            "EnvironmentTemplate[0] -> environment -> enableIf:\n\tcould not be evaluated: \
             Index 5 out of bounds for list of length 1. {ENABLE_IF_NOTE}"
        )],
    );

    // Entered by S, so evaluated for S only.
    let entered = job_param.replace("activation: ON_REQUEST, ", "");
    create_err(
        &entered,
        &[],
        &[("Y", "0")],
        "JobTemplate",
        &[&division_error(
            "jobEnvironments[0]",
            "Evaluated for Step 'S'.",
        )],
    );
    // N has no default and S supplies none, so it is not evaluated for S.
    // S's entry reads Job.Name, so template validation leaves N to job
    // creation.
    let missing = entered
        .replace("Param.X // Param.Y > 0", "Param.X // Param.Y > Env.Param.N")
        .replace(", default: 0}", "}")
        .replace(
            "- name: S\n",
            "- name: S\n  dependencies: [{environment: L, enableIf: \"Job.Name == 'J'\"}]\n",
        );
    create_err(
        &missing,
        &[],
        &[("Y", "0")],
        "JobTemplate",
        &[
            &missing_named("'L'", "N"),
            &division_error("jobEnvironments[0]", ENABLE_IF_NOTE),
        ],
    );
}

/// §4 item 6: the Step Environments of a Step that an error of §7.4.1
/// steps 2–4 stops are evaluated for no Step, so once for the Job, with
/// `Step.Name` concrete and the Step's `let` bindings unresolved.
#[test]
fn a_stopped_steps_step_environment_enable_if_is_evaluated_for_the_job() {
    let jt = |enable_if: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             steps:\n- name: S\n  let: [i = 4]\n  dependencies: [{{environment: Missing}}]\n  \
             stepEnvironments:\n  - {{name: SE, enableIf: \"{enable_if}\", variables: {{V: s}}}}\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let missing = "steps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', \
                   which is not a jobEnvironments entry of the Job Template, and no Environment \
                   Template is attached. The entry is required; set 'required: false' if the Step \
                   can run without the Environment (Template Schemas §3.2.1 item 2).";
    create_err(
        &jt("Param.L[4] == 1 and Step.Name == 'S'"),
        &[],
        &[],
        "JobTemplate",
        &[
            missing,
            &format!(
                "steps[0] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 \
                 out of bounds for list of length 1. {STEP_ENABLE_IF_NOTE}"
            ),
        ],
    );
    // After the Job Environments' errors evaluated for the Job, in the
    // Step Environments' order.
    let with_env = jt("Param.L[4] == 1")
        .replace(
            "steps:\n",
            "jobEnvironments:\n- {name: E, activation: ON_REQUEST, enableIf: \"Param.L[5] == \
             1\", variables: {V: e}}\nsteps:\n",
        )
        .replace(
            "  script:",
            "  - {name: SE2, enableIf: \"Param.L[6] == 1\", variables: {V: t}}\n  script:",
        );
    create_err(
        &with_env,
        &[],
        &[],
        "JobTemplate",
        &[
            missing,
            &format!(
                "jobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 5 out of bounds \
                 for list of length 1. {ENABLE_IF_NOTE}"
            ),
            &format!(
                "steps[0] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 \
                 out of bounds for list of length 1. {STEP_ENABLE_IF_NOTE}"
            ),
            &format!(
                "steps[0] -> stepEnvironments[1] -> enableIf:\n\tcould not be evaluated: Index 6 \
                 out of bounds for list of length 1. {STEP_ENABLE_IF_NOTE}"
            ),
        ],
    );
    // i is unresolved, and Step.Name is concrete.
    create_err(
        &jt("Param.L[i] == 1 and Step.Name == 'S'"),
        &[],
        &[],
        "JobTemplate",
        &[missing],
    );
}

/// Two stopped Steps' Step Environment `enableIf` errors evaluated for the
/// Job are reported in template order: every error of the first Step, in
/// its entries' order, then the second's.
#[test]
fn stopped_steps_step_environment_errors_follow_the_template_order() {
    let step = |name: &str, a: usize, b: usize| {
        format!(
            "- name: {name}\n  dependencies: [{{environment: Missing}}]\n  stepEnvironments:\n  \
             - {{name: SE1, enableIf: \"Param.L[{a}] == 1\", variables: {{V: s}}}}\n  \
             - {{name: SE2, enableIf: \"Param.L[{b}] == 1\", variables: {{V: t}}}}\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let jt = format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\nsteps:\n{}{}",
        step("S0", 4, 5),
        step("S1", 6, 7)
    );
    let missing = |s: usize| {
        format!(
            "steps[{s}] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', \
             which is not a jobEnvironments entry of the Job Template, and no Environment \
             Template is attached. The entry is required; set 'required: false' if the Step \
             can run without the Environment (Template Schemas §3.2.1 item 2)."
        )
    };
    let error = |s: usize, e: usize, index: usize| {
        format!(
            "steps[{s}] -> stepEnvironments[{e}] -> enableIf:\n\tcould not be evaluated: Index \
             {index} out of bounds for list of length 1. {STEP_ENABLE_IF_NOTE}\n  Param.L[{index}] \
             == 1\n  ~~~~~~~^~~"
        )
    };
    assert_message(
        create(&jt, &[], &[]),
        &[
            "Model validation error: 6 validation errors for JobTemplate".to_string(),
            missing(0),
            missing(1),
            error(0, 0, 4),
            error(0, 1, 5),
            error(1, 0, 6),
            error(1, 1, 7),
        ]
        .join("\n"),
    );
}

/// The whole messages of the same evaluation error in an Environment's
/// `hostRequirements` resolved for a Step it is superseded for and once
/// for the Job: the same wording as a full resolution, `Format string
/// error:` and the field, with only the note differing; and an `enableIf`
/// error's note says it was evaluated, not resolved.
#[test]
fn errors_evaluated_for_a_step_or_the_job_read_alike() {
    let head = HEAD.replace("EXPR]", "EXPR, FEATURE_BUNDLE_1]");
    let jt = format!(
        "{head}parameterDefinitions:\n- {{name: Two, type: INT, default: 2}}\n\
         jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n\
         - name: E\n  exclusiveGroup: G\n  enableIf: \"1 // (Param.Two - 2) > Env.Param.N\"\n  \
         envParameterDefinitions: [{{name: N, type: INT}}]\n  \
         hostRequirements: {{amounts: [{{name: amount.worker.vcpu, min: \"{{{{ 1 // (Param.Two - 2) \
         }}}}\"}}]}}\n  variables: {{V: e}}\n\
         - name: F\n  enableIf: false\n  \
         hostRequirements: {{amounts: [{{name: amount.worker.vcpu, min: \"{{{{ 1 // (Param.Two - 2) \
         }}}}\"}}]}}\n  variables: {{V: f}}\n\
         steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {{N: 1}}}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
    let min = |env: usize, note: &str| {
        format!(
            "jobEnvironments[{env}] -> hostRequirements -> amounts[0] -> min:\n\tFormat string \
             error: hostRequirements amount min: Division by zero. {note}\n  1 // (Param.Two - \
             2)\n  ~~^~~~~~~~~~~~~~~~~~"
        )
    };
    assert_message(
        create(&jt, &[], &[]),
        &format!(
            "Model validation error: 3 validation errors for JobTemplate\n\
             jobEnvironments[1] -> enableIf:\n\tcould not be evaluated: Division by zero. \
             Evaluated for Step 'S'.\n  1 // (Param.Two - 2) > Env.Param.N\n  \
             ~~^~~~~~~~~~~~~~~~~~\n{}\n{}",
            min(1, "Resolved for Step 'S'."),
            min(2, REQUIREMENTS_NOTE)
        ),
    );
    // A capability name's evaluation error, for the Job, names the field.
    for (kind, field, other) in [
        ("amount", "amounts", ", min: 1"),
        ("attribute", "attributes", ", anyOf: [x]"),
    ] {
        let jt = format!(
            "{head}parameterDefinitions:\n- {{name: Two, type: INT, default: 2}}\n\
             jobEnvironments:\n- name: F\n  enableIf: false\n  hostRequirements: \
             {{{field}: [{{name: \"{kind}.worker.{{{{ ['a'][Param.Two] }}}}\"{other}}}]}}\n  \
             variables: {{V: f}}\n\
             steps:\n- name: S\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        assert_message(
            create(&jt, &[], &[]),
            &format!(
                "Model validation error: 1 validation error for JobTemplate\n\
                 jobEnvironments[0] -> hostRequirements -> {field}[0] -> name:\n\tFormat string \
                 error: hostRequirements {kind} name: Index 2 out of bounds for list of length 1. \
                 {REQUIREMENTS_NOTE}\n  ['a'][Param.Two]\n  ~~~~~^~~~~~~~~~~"
            ),
        );
    }
}

// ── hostRequirements resolved once for the Job (§4 item 5) ───────────

/// JB-222 to JB-225: `hostRequirements` that no Step resolves, whatever
/// the reason, are checked once for the Job, with the Job Parameters
/// concrete and every Environment parameter unresolved.
#[test]
fn requirements_no_step_resolves_are_resolved_for_the_job() {
    let job = |activation: &str, value: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: I, type: INT, default: 0}}]\njobEnvironments:\n\
             - {{name: L, {activation}{}envParameterDefinitions: [{{name: N, type: INT, default: 5, \
             minValue: 5}}], variables: {{V: l}}}}\n{STEP}",
            requires(value)
        )
    };
    let path = "jobEnvironments[0] -> hostRequirements -> attributes[0] -> anyOf[0]";
    let on_request = job("activation: ON_REQUEST, ", "{{ ['a'][Param.I] }}");
    create_err(
        &on_request,
        &[],
        &[("I", "5")],
        "JobTemplate",
        &[&checked_index_error(path, REQUIREMENTS_NOTE)],
    );
    create_ok(&on_request, &[], &[]);
    create_ok(
        &job("activation: ON_REQUEST, ", "{{ ['a'][Env.Param.N] }}"),
        &[],
        &[],
    );
    // Resolved for S, which enters L: not again for the Job.
    create_err(
        &job("", "{{ ['a'][Param.I] }}"),
        &[],
        &[("I", "5")],
        "JobTemplate",
        &[&index_error(
            "jobEnvironments[0] -> hostRequirements -> attributes[0] -> anyOf",
            "Resolved for Step 'S'.",
        )],
    );
    // S's value for N breaks its minimum, so they are resolved for no Step.
    let bad_value = job("", "{{ ['a'][Param.I] }}").replace(
        "- name: S\n",
        "- name: S\n  dependencies: [{environment: L, parameters: {N: \"{{Param.I - 4}}\"}}]\n",
    );
    create_err(
        &bad_value,
        &[],
        &[("I", "5")],
        "JobTemplate",
        &[
            "steps[0] -> dependencies[0] -> parameters -> N:\n\tParameter 'N': value 1 is less \
             than minimum 5",
            &checked_index_error(path, REQUIREMENTS_NOTE),
        ],
    );
}

// ── Superseded and Job-level edge cases ──────────────────────────────

/// A superseded Environment whose literal `enableIf` is `false` for the
/// Step has its `hostRequirements` resolved for no Step, so they are
/// checked once for the Job, where an error that depends on `N` is not
/// reported.
#[test]
fn a_superseded_environments_literal_false_enable_if_skips_its_requirements() {
    let reqs = requires("{{ ['a'][Env.Param.N] }}");
    let job = create_ok(
        &grouped(&format!("enableIf: false, {reqs}"), "", "5"),
        &[],
        &[],
    );
    assert_eq!(job.job.steps[0].host_requirements, None);
}

/// A missing value stops a superseded Environment's `enableIf` and
/// `hostRequirements` for the Step, so neither is evaluated for it, and
/// each is evaluated once for the Job.
#[test]
fn a_missing_value_stops_a_superseded_environments_fields_for_the_step() {
    let b = format!(
        "enableIf: \"Param.X // Param.Y > Env.Param.N\", {}",
        requires("{{ ['a'][Param.X - 5] }}")
    );
    create_err(
        &grouped(&b, "", ""),
        &[],
        &[("Y", "0")],
        "JobTemplate",
        &[
            &missing_named("'B'", "N"),
            &division_error("jobEnvironments[1]", ENABLE_IF_NOTE),
            &checked_index_error(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf[0]",
                REQUIREMENTS_NOTE,
            ),
        ],
    );
}

/// `check_environment_templates` evaluates nothing for the Job, and no
/// superseded Environment's `enableIf` for a Step.
#[test]
fn check_evaluates_no_field_only_job_creation_evaluates() {
    let superseded = grouped("enableIf: \"Param.X // Param.Y > 0\", ", "", "5");
    assert_eq!(check(&superseded, &[]).unwrap(), Vec::<String>::new());
    let stopped = format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
         steps:\n- name: S\n  dependencies: [{{environment: Missing}}]\n  \
         stepEnvironments:\n  - {{name: SE, enableIf: \"Param.L[4] == 1\", variables: {{V: s}}}}\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
    let err = check(&stopped, &[]).expect_err("the missing entry");
    assert!(!err.to_string().contains("stepEnvironments"), "{err}");
}

/// A stopped Step's Step Environment `enableIf` is evaluated for the Job
/// with `Step.Name` concrete: `Step.Name == 'T'` makes it `false` whatever
/// the rest is, so the later error is not reached.
#[test]
fn a_stopped_steps_step_environment_enable_if_has_step_name_concrete() {
    let jt = |name: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             steps:\n- name: S\n  dependencies: [{{environment: Missing}}]\n  \
             stepEnvironments:\n  - {{name: SE, enableIf: \"Step.Name == '{name}' and Param.L[4] == \
             1\", variables: {{V: s}}}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let err = |name: &str| {
        crate::env_params_common::create(&jt(name), &[], &[])
            .expect_err("the missing entry")
            .to_string()
    };
    assert!(
        err("S").contains("stepEnvironments[0] -> enableIf"),
        "{}",
        err("S")
    );
    assert!(!err("T").contains("stepEnvironments"), "{}", err("T"));
}

/// `hostRequirements` checked for the Job come after every Step's step 8
/// errors, and an amount's bounds are compared there and where a value is
/// unresolved, as when they are resolved for a Step.
#[test]
fn requirements_checked_for_the_job_order_and_bounds() {
    let head = "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, EXPR, \
                FEATURE_BUNDLE_1]\nname: J\n";
    // Step S1 enters E, whose requirements fail for it; L, which no Step
    // enters, is checked for the Job, after S1's error.
    let jt = format!(
        "{head}parameterDefinitions: [{{name: I, type: INT, default: 0}}, {{name: X, type: INT, \
         default: 10}}]\njobEnvironments:\n\
         - {{name: L, activation: ON_REQUEST, {}variables: {{V: l}}}}\n\
         - {{name: E, activation: ON_REQUEST, {}variables: {{V: e}}}}\n\
         steps:\n- name: S0\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S1\n  dependencies: [{{environment: E}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n",
        requires("{{ ['a'][Param.I] }}"),
        requires("{{ ['a'][Param.I // 1] }}"),
    );
    create_err(
        &jt,
        &[],
        &[("I", "5")],
        "JobTemplate",
        &[
            &index_error(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf",
                "Resolved for Step 'S1'.",
            ),
            &checked_index_error(
                "jobEnvironments[0] -> hostRequirements -> attributes[0] -> anyOf[0]",
                REQUIREMENTS_NOTE,
            ),
        ],
    );
    let bounds =
        "hostRequirements: {amounts: [{name: amount.custom, min: \"{{Param.X}}\", max: 1}]}, ";
    let bounds_error = |note: &str| {
        format!(
            "jobEnvironments[1] -> hostRequirements -> amounts[0]:\n\tmin (10) > max (1). {note}"
        )
    };
    let with_head = |s: String| s.replacen(HEAD, head, 1);
    create_err(
        &with_head(grouped(bounds, "", "1")),
        &[],
        &[],
        "JobTemplate",
        &[&bounds_error("Resolved for Step 'S'.")],
    );
    create_err(
        &with_head(grouped(bounds, "", "\"{{Param.Many}}\"")),
        &[],
        &[],
        "JobTemplate",
        &[&bounds_error("Resolved for Step 'S'.")],
    );
    create_err(
        &with_head(grouped(&format!("enableIf: false, {bounds}"), "", "1")),
        &[],
        &[],
        "JobTemplate",
        &[&bounds_error(REQUIREMENTS_NOTE)],
    );
    // Equal bounds are within the rule, on both paths.
    for b in [bounds.to_string(), format!("enableIf: false, {bounds}")] {
        create_ok(
            &with_head(grouped(&b, "", "\"{{Param.Many}}\"")),
            &[],
            &[("X", "1")],
        );
    }
}

/// Two Steps for which `B`, of group `G` after `A`, is superseded, each
/// supplying `N: <n0>` and `N: <n1>` and `M` as `{{Param.Many}}`, which does
/// not convert, so `M` is unresolved for both; `b` is `B`'s own fields.
fn two_superseded(b: &str, n0: &str, n1: &str) -> String {
    format!(
        "{HEAD}parameterDefinitions: [{{name: Many, type: STRING, default: many}}]\n\
         jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n\
         - {{name: B, exclusiveGroup: G, {b}envParameterDefinitions: [{{name: N, type: INT}}, \
         {{name: M, type: INT}}], variables: {{V: b}}}}\nsteps:\n\
         - name: S1\n  dependencies: [{{environment: B, parameters: {{N: {n0}, M: \"{{{{Param.Many}}}}\"}}}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S2\n  dependencies: [{{environment: B, parameters: {{N: {n1}, M: \"{{{{Param.Many}}}}\"}}}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

/// Steps whose concrete values differ, with the same parameter unresolved,
/// get separate evaluations of a superseded Environment's `enableIf` and
/// separate checks of its `hostRequirements`: only the Step whose value
/// makes the error certain reports it.
#[test]
fn superseded_steps_with_an_unresolved_value_are_evaluated_by_their_values() {
    create_err(
        &two_superseded("enableIf: \"10 // Env.Param.N > Env.Param.M\", ", "1", "0"),
        &[],
        &[],
        "JobTemplate",
        &[&division_error(
            "jobEnvironments[1]",
            "Evaluated for Step 'S2'.",
        )],
    );
    create_err(
        &two_superseded(&requires("{{ ['a'][Env.Param.N] }}"), "0", "5"),
        &[],
        &[],
        "JobTemplate",
        &[&checked_index_error(
            "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf[0]",
            "Resolved for Step 'S2'.",
        )],
    );
}

/// A bound that depends on an unresolved value is not compared, whether a
/// Step's value for it is unresolved or it is checked for the Job.
#[test]
fn a_bound_that_depends_on_an_unresolved_value_is_not_compared() {
    let head = "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, EXPR, \
                FEATURE_BUNDLE_1]\nname: J\n";
    let bounds =
        "hostRequirements: {amounts: [{name: amount.custom, min: \"{{Env.Param.N}}\", max: \
                  1}, {name: amount.other, min: 1, max: \"{{Env.Param.N}}\"}]}, ";
    for b in [bounds.to_string(), format!("enableIf: false, {bounds}")] {
        create_ok(
            &grouped(&b, "", "\"{{Param.Many}}\"").replacen(HEAD, head, 1),
            &[],
            &[],
        );
    }
}

/// A Job Environment named like an earlier one (a template-validation
/// error, made here by editing a decoded template), which no Step reaches,
/// has its `enableIf` evaluated for the Job.
#[test]
fn a_duplicate_named_job_environments_enable_if_is_evaluated_for_the_job() {
    let src = format!(
        "{HEAD}parameterDefinitions:\n- {{name: X, type: INT, default: 10}}\n\
         - {{name: Y, type: INT, default: 1}}\njobEnvironments:\n- {{name: A, variables: {{V: a}}}}\n\
         - {{name: D, enableIf: \"Param.X // Param.Y > 0\", variables: {{V: d}}}}\n{STEP}"
    );
    let mut jt = job_ok(&src);
    jt.job_environments.as_mut().unwrap()[1].name = "A".to_string();
    let err = Submission::of(jt, Vec::new(), &[("Y", "0")])
        .create()
        .expect_err("the enableIf fails for the Job");
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[&division_error("jobEnvironments[1]", ENABLE_IF_NOTE)],
    );
}

/// A superseded Environment whose `enableIf` fails for the Step still has
/// its `hostRequirements` resolved for it: a failed result is not `false`.
#[test]
fn a_superseded_environments_failed_enable_if_still_resolves_its_requirements() {
    let b = format!(
        "enableIf: \"10 // Env.Param.N > 0\", {}",
        requires("{{ ['a'][Env.Param.N + 5] }}")
    );
    create_err(
        &grouped(&b, "", "0"),
        &[],
        &[],
        "JobTemplate",
        &[
            &division_error("jobEnvironments[1]", "Evaluated for Step 'S'."),
            &index_error(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf",
                "Resolved for Step 'S'.",
            ),
        ],
    );
}

/// A Job whose Environment E, superseded for Step S by A unless `activation`
/// says otherwise, has one attribute requirement `name` with the list-form
/// `field` written as the YAML flow items `items`; S gives E's INT
/// parameter N a value that does not convert, so it is unresolved there.
fn attribute_job(name: &str, activation: &str, field: &str, items: &str) -> String {
    format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[STRING]', default: []}}, \
         {{name: Many, type: STRING, default: many}}, {{name: A, type: STRING, default: f}}, \
         {{name: Os, type: STRING, default: custom:attr.os}}]\n\
         jobEnvironments:\n\
         - {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n\
         - {{name: E, {activation}hostRequirements: {{attributes: [{{name: \"{name}\", \
         {field}: [{items}]}}]}}, envParameterDefinitions: [{{name: N, type: INT}}], \
         variables: {{V: e}}}}\n\
         steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {{N: \
         \"{{{{Param.Many}}}}\"}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

/// A list-form `anyOf` or `allOf` whose items resolve to no values, to
/// more than 50, or, for an `allOf` of a single-valued attribute, to more
/// than one, whatever the unresolved values are, is an error where it is
/// checked with a value unresolved or for the Job, as when it is resolved
/// for a Step, and the error names the attribute by its resolved name; one
/// that depends on an unresolved value is not.
#[test]
fn an_attribute_list_that_resolves_empty_or_too_long_is_checked_everywhere() {
    let job_named = |name: &str, activation: &str, field: &str, value: &str| {
        attribute_job(name, activation, field, &format!("\"{value}\""))
    };
    // The name resolves, so the errors name the attribute 'custom:attr.f'.
    let job = |activation: &str, field: &str, value: &str| {
        job_named("custom:attr.{{Param.A}}", activation, field, value)
    };
    let empty = |field: &str, note: &str| {
        format!(
            "jobEnvironments[1] -> hostRequirements -> attributes[0] -> {field}:\n\tattribute \
             'custom:attr.f' of Environment 'E' has no {field} values after resolution. An empty \
             list is not allowed (Template Schemas §3.3.2); to have no requirement, write the \
             field as one expression that resolves to null. {note}"
        )
    };
    // Superseded for S with N unresolved, and with enableIf false (so for
    // the Job).
    for (activation, note) in [
        ("exclusiveGroup: G, ", "Resolved for Step 'S'."),
        ("exclusiveGroup: G, enableIf: false, ", REQUIREMENTS_NOTE),
    ] {
        for field in ["anyOf", "allOf"] {
            create_err(
                &job(activation, field, "{{Param.L}}"),
                &[],
                &[],
                "JobTemplate",
                &[&empty(field, note)],
            );
            create_ok(
                &job(activation, field, "{{ [] if Env.Param.N > 0 else ['x'] }}"),
                &[],
                &[],
            );
        }
        let many: Vec<String> = (0..51).map(|i| format!("v{i}")).collect();
        create_err(
            &job(activation, "anyOf", "{{Param.L}}"),
            &[],
            &[("L", &serde_json::to_string(&many).unwrap())],
            "JobTemplate",
            &[&format!(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf:\n\tattribute \
                 'custom:attr.f' of Environment 'E' has more than 50 anyOf values after \
                 resolution, exceeding the maximum of 50 (Template Schemas §3.3.2). {note}"
            )],
        );
        let os = "attr.worker.os.family";
        create_err(
            &job_named(os, activation, "allOf", "{{Param.L}}"),
            &[],
            &[("L", r#"["linux", "windows"]"#)],
            "JobTemplate",
            &[&format!(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> allOf:\n\t\
                 single-valued attribute cannot have more than 1 element after resolution. \
                 {note}"
            )],
        );
        create_ok(
            &job_named(
                os,
                activation,
                "allOf",
                "{{ ['linux', 'windows'] if Env.Param.N > 0 else ['linux'] }}",
            ),
            &[],
            &[],
        );
    }
}

/// The count rules on a list-form `anyOf` or `allOf` checked with a value
/// unresolved or for the Job count an element whose value depends on the
/// unresolved value as any number of values, unless its type is `string`,
/// so a list is reported only when a rule holds whatever that value is. A name
/// that embeds an unresolved value is named by its template text, and the
/// single-valued rule is reported once where pass 8 already reports it. A
/// list known at template validation to hold more than 50 values is
/// reported there, by pass 8, before the Job is created.
#[test]
fn an_attribute_list_count_that_depends_on_an_unresolved_value_is_not_reported() {
    let os = "attr.worker.os.family";
    let maybe = "\"{{ None if Env.Param.N > 0 else 'z' }}\"";
    let values = |n: usize| {
        let vals: Vec<String> = (0..n).map(|i| format!("'v{i}'")).collect();
        format!("\"{{{{ [{}] }}}}\"", vals.join(", "))
    };
    for (activation, note) in [
        ("exclusiveGroup: G, ", "Resolved for Step 'S'."),
        ("exclusiveGroup: G, enableIf: false, ", REQUIREMENTS_NOTE),
    ] {
        // One certain value, and one that may be null.
        create_ok(
            &attribute_job(os, activation, "allOf", &format!("linux, {maybe}")),
            &[],
            &[],
        );
        // Fifty values, and one that may be null.
        create_ok(
            &attribute_job(
                "custom:attr.f",
                activation,
                "anyOf",
                &format!("{}, {maybe}", values(50)),
            ),
            &[],
            &[],
        );
        // One certain value, and one that is null whatever N is.
        create_ok(
            &attribute_job(
                os,
                activation,
                "allOf",
                "linux, \"{{ None if Param.Many == 'many' else 'windows' }}\"",
            ),
            &[],
            &[],
        );
        // Fifty values, and one string whatever N is: fifty-one. Template
        // validation's pass 8 counts the values known there, so it reports
        // this before the Job is created.
        job_err(
            &attribute_job(
                "custom:attr.f",
                activation,
                "anyOf",
                &format!("{}, \"x{{{{Env.Param.N}}}}\"", values(50)),
            ),
            &[
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf:\n\tresolves to \
               at least 51 values, exceeding the maximum of 50 (Template Schemas §3.3.2).",
            ],
        );
        // One certain value, and one string whatever N is.
        for second in [
            "\"{{ 'linux' if Env.Param.N > 0 else 'windows' }}\"",
            "\"{{Env.RawParam.N}}\"",
        ] {
            create_err(
                &attribute_job(os, activation, "allOf", &format!("linux, {second}")),
                &[],
                &[],
                "JobTemplate",
                &[&format!(
                    "jobEnvironments[1] -> hostRequirements -> attributes[0] -> allOf:\n\t\
                     single-valued attribute cannot have more than 1 element after resolution. \
                     {note}"
                )],
            );
        }
        // Fifty values, and one INT, so one string, whatever N is.
        create_err(
            &attribute_job(
                "custom:attr.f",
                activation,
                "anyOf",
                &format!("{}, \"{{{{Env.Param.N}}}}\"", values(50)),
            ),
            &[],
            &[],
            "JobTemplate",
            &[&format!(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf:\n\tattribute \
                 'custom:attr.f' of Environment 'E' has more than 50 anyOf values after \
                 resolution, exceeding the maximum of 50 (Template Schemas §3.3.2). {note}"
            )],
        );
        // Fifty-one values whatever the other one is, which pass 8 also
        // reports before the Job is created.
        job_err(
            &attribute_job(
                "custom:attr.f",
                activation,
                "anyOf",
                &format!("{}, {maybe}", values(51)),
            ),
            &[
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf:\n\tresolves to \
               at least 51 values, exceeding the maximum of 50 (Template Schemas §3.3.2).",
            ],
        );
        // A name with an unresolved part, so not known: its template text.
        create_err(
            &attribute_job(
                "custom:attr.f{{Env.Param.N}}",
                activation,
                "anyOf",
                "\"{{Param.L}}\"",
            ),
            &[],
            &[],
            "JobTemplate",
            &[&format!(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> anyOf:\n\tattribute \
                 'custom:attr.f{{{{Env.Param.N}}}}' of Environment 'E' has no anyOf values after \
                 resolution. An empty list is not allowed (Template Schemas §3.3.2); to have no \
                 requirement, write the field as one expression that resolves to null. {note}"
            )],
        );
        // A name known only with the Job's values, and two certain values:
        // pass 8 reports the single-valued rule, and only it.
        create_err(
            &attribute_job("{{Param.Os}}", activation, "allOf", "linux, windows"),
            &[],
            &[("Os", os)],
            "JobTemplate",
            &[&format!(
                "jobEnvironments[1] -> hostRequirements -> attributes[0] -> allOf:\n\t\
                 single-valued attribute cannot have more than 1 element. {note}"
            )],
        );
    }
}
