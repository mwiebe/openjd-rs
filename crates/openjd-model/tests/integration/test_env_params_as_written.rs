// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS` PATH and LIST[PATH] values written with a backslash, or of
//! any form, are read as written at every site that reads them: an
//! Environment's own `enableIf` (a Job Environment's and an attachment's,
//! and the decision cache keyed by the values), constraints at template
//! validation and in `check_environment_templates`,
//! `reads_unconvertible_literal`, `hostRequirements` reading
//! `Env.RawParam`, and §3.2.2 equality (Template Schemas §4.5 item 3;
//! Expression Language §1.2.1). A conversion between path formats, or a
//! re-added form check, at any of these sites changes a result these
//! tests pin. An attached `default` is a row of
//! `test_env_params_check_environment_templates::path_values_of_any_form_are_used_as_given`.

use crate::env_params_common::{
    at, check, check_err, check_ok, create_ok, entered_own, entered_unless_every, env_ok,
    missing_attached_parameters_message, rendered_values, ENV_HEAD, HEAD, RUN,
};

/// One Step `S` with an entry for `E` and nothing else.
const STEP_E: &str = "steps:\n- name: S\n  dependencies: [{environment: E}]\n  script: {actions: {onRun: {command: x}}}\n";

fn eif_env(enable_if: &str, defs: &str) -> String {
    format!(
        "  activation: ON_REQUEST\n  envParameterDefinitions: {defs}\n  enableIf: \"{enable_if}\"\n  variables: {{V: x}}\n"
    )
}

/// a Job Environment's and an attachment's own enableIf
/// read Env.RawParam of a backslash PATH and LIST[PATH] value as written.
#[test]
fn an_environments_enable_if_reads_a_backslash_raw_param_as_written() {
    let defs = r#"[{name: D, type: PATH, default: 'C:\d'}, {name: L, type: "LIST[PATH]", default: ['C:\d']}]"#;
    for cond in [
        r"Env.RawParam.D == 'C:\\\\d'",
        r"Env.RawParam.L[0] == 'C:\\\\d'",
    ] {
        let body = eif_env(cond, defs);
        let job = create_ok(
            &format!("{HEAD}jobEnvironments:\n- name: E\n{body}{STEP_E}"),
            &[],
            &[],
        )
        .job;
        assert_eq!(entered_own(&job, 0), ["E"], "job env: {cond}");
        let env = format!("{ENV_HEAD}environment:\n  name: E\n{body}");
        let job = create_ok(&format!("{HEAD}{STEP_E}"), &[&env], &[]).job;
        assert_eq!(
            rendered_values(&job.steps[0]),
            [r#"EnvironmentTemplate[0]/E: D=path:C:\d, L=list[path]:["C:\\d"]"#],
            "attached: {cond}"
        );
    }
}

/// a Job Environment's own
/// enableIf reads an empty, URI and relative PATH / LIST[PATH] value as given:
/// it is `false`, so E is disabled. The Step still supplies Q, since E
/// applies to it and a disabled Environment is held to constraint 7 too
/// (Template Schemas §3.2 constraint 7).
#[test]
fn a_job_environments_enable_if_reads_path_values_of_any_form() {
    for value in ["''", "'s3://b/k'", "'rel/x'"] {
        let job = create_ok(
            &format!(
                "{HEAD}jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  envParameterDefinitions: \
             [{{name: P, type: PATH}}, {{name: L, type: \"LIST[PATH]\"}}, {{name: Q, type: STRING}}]\n  \
             enableIf: \"Env.RawParam.P != {value} or Env.RawParam.L != [{value}]\"\n  \
             variables: {{V: \"{{{{Env.Param.Q}}}}\"}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {{P: {value}, L: [{value}], Q: q}}}}]\n  \
             {RUN}\n"
            ),
            &[],
            &[],
        )
        .job;
        assert_eq!(entered_own(&job, 0), Vec::<String>::new(), "{value}");
    }
}

/// template validation checks constraints against
/// the literal as written, backslashes and slashes included.
#[test]
fn template_validation_checks_constraints_against_the_literal_as_written() {
    env_ok(
        &[
            ENV_HEAD,
            r#"environment:
  name: E
  envParameterDefinitions:
  - {name: P, type: PATH, allowedValues: ['C:\x'], default: 'C:\x'}
  - {name: L, type: "LIST[PATH]", item: {allowedValues: [/a, 'C:\b']}, default: [/a, 'C:\b']}
  variables: {V: x}
"#,
        ]
        .concat(),
    );
}

/// check_environment_templates checks
/// an attachment's literal default and entry, and a grouped Job
/// Environment's entry, against constraints as written.
#[test]
fn check_checks_constraints_against_the_literal_as_written() {
    let env = [
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions:
  - {name: P, type: PATH, allowedValues: ['C:\x', /a], default: 'C:\x'}
  - {name: R, type: PATH, allowedValues: [/a], default: /a}
  - {name: Q, type: PATH, allowedValues: ['C:\x', /a]}
  variables: {V: x}
"#,
    ]
    .concat();
    for q in [r"'C:\x'", "/a"] {
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {{Q: {q}}}}}]\n  \
             {RUN}\n"
        );
        check(&jt, &[&env]).unwrap_or_else(|e| panic!("{q}: {e}"));
        let grouped = format!(
            "{HEAD}jobEnvironments:\n- {{name: C, variables: {{V: c}}}}\n- {{name: J, exclusiveGroup: G, \
             envParameterDefinitions: [{{name: D, type: PATH, allowedValues: ['C:\\x', /a]}}], variables: {{V: j}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: C}}, {{environment: J, parameters: {{D: {q}}}}}]\n  \
             {RUN}\n"
        );
        check(&grouped, &[]).unwrap_or_else(|e| panic!("grouped {q}: {e}"));
    }
}

/// An attachment's enableIf reads a backslash literal that a Step supplies
/// for a PATH or LIST[PATH] parameter as written (§3.2.2 item 2, §4.5 item
/// 3). The enableIf compares it with the expression string `'C:\\x'`, whose
/// value is `C:\x`: the literal `C:\x` is equal, so E is disabled, and the
/// literal `C:\\x` is not, so E is entered. Without Q,
/// `check_environment_templates` reports it whatever the enableIf (§3.2
/// constraint 7).
#[test]
fn an_attachments_enable_if_reads_a_backslash_literal_as_written() {
    for (defs, cond, supplied) in [
        (
            "{name: P, type: PATH}",
            r"Env.RawParam.P != 'C:\\\\x'",
            r"{P: 'C:\x'}",
        ),
        (
            "{name: P, type: \"LIST[PATH]\"}",
            r"Env.RawParam.P != ['C:\\\\x']",
            r"{P: ['C:\x']}",
        ),
    ] {
        let env = format!(
            "{ENV_HEAD}environment:\n  name: E\n  \
             envParameterDefinitions:\n  - {defs}\n  - {{name: Q, type: STRING}}\n  \
             enableIf: \"{cond} or Env.Param.Q == 'z'\"\n  variables: {{D: \"{{{{Env.Param.Q}}}}\"}}\n"
        );
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {supplied}}}]\n  \
             {RUN}\n"
        );
        check_err(
            &jt,
            &[&env],
            "Submission",
            &[&at(
                "JobTemplate -> steps[0]",
                &missing_attached_parameters_message(
                    "S",
                    "'Q' of Environment 'E' (EnvironmentTemplate[0])",
                ),
            )],
        );
        // Q supplied: the enableIf is evaluated with P as written, equal to
        // the compared text, so E is disabled.
        let supplied_q = supplied.replacen('{', "{Q: y, ", 1);
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {supplied_q}}}]\n  \
             {RUN}\n"
        );
        check_ok(&jt, &[&env]);
        let job = create_ok(&jt, &[&env], &[]).job;
        assert_eq!(entered_unless_every(&job, &job.steps[0]), Some(vec![]));
        // With a second backslash, P differs, the enableIf is true, and E
        // is entered (`None`: every Environment of the Job).
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {}}}]\n  \
             {RUN}\n",
            supplied_q.replace(r"C:\x", r"C:\\x")
        );
        let job = create_ok(&jt, &[&env], &[]).job;
        assert_eq!(entered_unless_every(&job, &job.steps[0]), None);
    }
}

/// hostRequirements read Env.RawParam of a backslash PATH as written.
#[test]
fn host_requirements_read_a_backslash_raw_param_as_written() {
    let job = create_ok(
        &format!(
            "{HEAD}jobEnvironments:\n- name: E\n  envParameterDefinitions: [{{name: D, type: PATH, default: 'C:\\d'}}]\n  \
         hostRequirements:\n    attributes: [{{name: attr.custom.dir, anyOf: [\"{{{{ 'bs' if Env.RawParam.D.count('/') == 0 else 'fs' }}}}\"]}}]\n  \
         variables: {{V: x}}\n{STEP_E}"
        ),
        &[],
        &[],
    )
    .job;
    let attrs = job.steps[0]
        .host_requirements
        .as_ref()
        .and_then(|h| h.attributes.clone())
        .unwrap();
    assert_eq!(attrs[0].any_of, Some(vec!["bs".to_string()]));
}

/// an attachment's enableIf decisions are keyed by its PATH
/// values: two Steps that differ only in P are decided separately.
#[test]
fn an_attachments_enable_if_is_decided_per_path_value() {
    let env = [
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions: [{name: P, type: PATH}]
  enableIf: "Env.RawParam.P != '/off'"
  variables: {V: x}
"#,
    ]
    .concat();
    let jt = format!(
        "{HEAD}steps:\n\
         - name: A\n  dependencies: [{{environment: E, parameters: {{P: /on}}}}]\n  {RUN}\n\
         - name: B\n  dependencies: [{{environment: E, parameters: {{P: /off}}}}]\n  {RUN}\n",
    );
    let job = create_ok(&jt, &[&env], &[]).job;
    assert_eq!(
        rendered_values(&job.steps[0]),
        ["EnvironmentTemplate[0]/E: P=path:/on"]
    );
    assert_eq!(rendered_values(&job.steps[1]), Vec::<String>::new());
}

/// PATH values that differ by a trailing separator, or
/// '' and '/', are different values.
#[test]
fn a_trailing_separator_and_an_empty_path_make_different_values() {
    let job = create_ok(
        &[
            HEAD,
            "jobEnvironments:\n- name: E\n  envParameterDefinitions: [{name: P, type: PATH, default: /p}]\n  variables: {V: v}\n\
         steps:\n\
         - name: A\n  dependencies: [{environment: E, parameters: {P: /a/}}]\n  script: {actions: {onRun: {command: x}}}\n\
         - name: B\n  dependencies: [{environment: E, parameters: {P: /a}}]\n  script: {actions: {onRun: {command: x}}}\n\
         - name: C\n  dependencies: [{environment: E, parameters: {P: ''}}]\n  script: {actions: {onRun: {command: x}}}\n\
         - name: D\n  dependencies: [{environment: E, parameters: {P: /}}]\n  script: {actions: {onRun: {command: x}}}\n",
        ]
        .concat(),
        &[],
        &[],
    )
    .job;
    let s = &job.steps;
    assert!(
        !s[0].environment_parameters_equal(&s[1]),
        "trailing separator"
    );
    assert!(!s[2].environment_parameters_equal(&s[3]), "empty and root");
}
