// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The order of job creation's errors, for every Job Template, with or
//! without `ENV_PARAMS`.
//!
//! Template Schemas §7.4.1 says which errors an implementation reports, and
//! in what order, is not specified. These tests pin this implementation's
//! order, which `create_job_with_environment_templates` documents
//! (`src/job/create_job/mod.rs`), so a change to it is deliberate.
//!
//! Job creation takes §7.4.1's steps 1–8 over the Job Template and the
//! attached Environment Templates together, and reports every error in one
//! `ModelValidation`: the template-validation-style checks first, then by
//! §7.4.1 step, then by Step, then by the Environment's place in the Job's
//! Environment order (an entry's error by its place in the Step's
//! `dependencies`). A Step with an error from steps 1–4 gets no checks from
//! steps 5–8; the other Steps do. The error is for `JobTemplate`, at paths
//! relative to it, without attached Environment Templates, and for
//! `Submission`, with every path starting at its document, with them.
//!
//! [`create`], which most tests here use, also creates every failing Job
//! Template that lists `ENV_PARAMS` again with `ENV_PARAMS` removed in
//! code, and checks that the error is the same, so each of these tests also
//! pins the order for a Job Template without `ENV_PARAMS`. (When the
//! template has entries or Environment parameters, that twin is one
//! template validation would reject, a template built or edited in code.)

use crate::env_params_common::JobView;
use openjd_model::template::{EnvironmentParameterValue, EnvironmentTemplate, JobTemplate};
use openjd_model::{CallerLimits, ModelError};

use crate::env_params_common::{
    always_false, ambiguous, assert_errors, assert_message, at, env, env_ok, failing, job_ok,
    job_params_with, jt_with, missing_attached_parameters_message, missing_entry,
    missing_parameters_message, submission, table, template_ctx, unreachable_by_name, Submission,
    EVERY_SESSION, FAILING, HEAD, STEP, WRAP,
};

/// Create the Job from `jt_src` with `env_srcs` attached, in order, and
/// Job Parameter values `params`.
fn create(jt_src: &str, env_srcs: &[&str], params: &[(&str, &str)]) -> Result<JobView, ModelError> {
    let sub = submission(jt_src, env_srcs, params);
    let result = sub.create();
    // Every error order test is also a test of a Job Template without
    // ENV_PARAMS: the one-pass order applies to every Job Template, so with
    // ENV_PARAMS removed in code the template's errors are the same.
    if let Err(e) = &result {
        if lists_env_params(&sub.jt) {
            let mut plain = sub.jt.clone();
            plain
                .extensions
                .as_mut()
                .unwrap()
                .retain(|x| x.as_str() != "ENV_PARAMS");
            let twin = Submission {
                jt: plain,
                envs: sub.envs,
                params: sub.params,
            }
            .create();
            assert_eq!(
                twin.err().map(|e| e.to_string()),
                Some(e.to_string()),
                "the same Job Template without ENV_PARAMS"
            );
        }
    }
    result
}

fn lists_env_params(jt: &JobTemplate) -> bool {
    jt.extensions
        .iter()
        .flatten()
        .any(|x| x.as_str() == "ENV_PARAMS")
}

/// Job creation fails with exactly `expected`, the whole message, in order.
fn create_err(jt_src: &str, env_srcs: &[&str], params: &[(&str, &str)], expected: &str) {
    assert_message(create(jt_src, env_srcs, params), expected);
}

/// A submission without Job Parameter values, and the whole message
/// [`create_err`] expects for it.
struct Case {
    jt: String,
    envs: Vec<String>,
    expected: String,
}

fn case(jt: &str, envs: &[&str], expected: &str) -> Case {
    Case {
        jt: jt.to_string(),
        envs: envs.iter().map(|s| s.to_string()).collect(),
        expected: expected.to_string(),
    }
}

/// Run every row's [`Case`] through [`create_err`].
fn create_errs(rows: &[(&str, Case)]) {
    table(rows, |c| {
        let envs: Vec<&str> = c.envs.iter().map(String::as_str).collect();
        create_err(&c.jt, &envs, &[], &c.expected);
    });
}

/// A literal INT `default` of 1, to edit into a decoded template.
fn one() -> Option<EnvironmentParameterValue> {
    env_ok(&env(
        "name: O, envParameterDefinitions: [{name: N, type: INT, default: 1}]",
    ))
    .environment
    .env_parameter_definitions
    .unwrap()[0]
        .default
        .clone()
}

/// An attached Environment `name` whose INT `N` (at least 5) has its
/// literal `default` edited after decoding to 1, so job creation's
/// template-validation-style check of the default rejects it.
fn below_minimum_default(name: &str) -> EnvironmentTemplate {
    let mut x = env_ok(&env(&format!(
        "name: {name}, envParameterDefinitions: [{{name: N, type: INT, minValue: 5, default: 5}}]"
    )));
    x.environment.env_parameter_definitions.as_mut().unwrap()[0].default = one();
    x
}

/// Steps S0, S1 and S2; only S1 has `s1_extra` (YAML lines for the Step).
fn three_steps(s1_extra: &str) -> String {
    format!(
        "steps:\n- name: S0\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S1\n{s1_extra}  script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S2\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

/// A Job Template with the Job Environments R (P INT, at least 5) and F
/// (Q, with a default), the Job Parameters N (1), T (true) and B
/// (false), and Steps S0 (`s0`, YAML lines) and S1 (`s1`). An entry
/// `{environment: R, parameters: {P: "{{Param.N}}"}}` fails at §7.4.1
/// step 7.
fn s0_s1(s0: &str, s1: &str) -> String {
    format!(
        "{HEAD}parameterDefinitions: [{{name: N, type: INT, default: 1}}, {{name: T, type: BOOL, \
         default: true}}, {{name: B, type: BOOL, default: false}}]\njobEnvironments:\n\
         - {{name: R, activation: ON_REQUEST, envParameterDefinitions: [{{name: P, type: INT, \
         minValue: 5}}], variables: {{V: r}}}}\n- {{name: F, activation: ON_REQUEST, \
         envParameterDefinitions: [{{name: Q, type: INT, default: 1}}], variables: {{V: f}}}}\n\
         - {{name: A, activation: ALWAYS, variables: {{V: a}}}}\nsteps:\n- name: S0\n{s0}  script: \
         {{actions: {{onRun: {{command: x}}}}}}\n- name: S1\n{s1}  script: {{actions: {{onRun: \
         {{command: x}}}}}}\n"
    )
}

const R_BAD: &str = "{environment: R, parameters: {P: \"{{Param.N}}\"}}";

/// An attachment whose `hostRequirements` fail for every Step that enters
/// it (§7.4.1 step 8).
const B_HOST: &str = "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR, \
                      FEATURE_BUNDLE_1]\nenvironment: {name: B, envParameterDefinitions: [{name: \
                      L, type: 'LIST[INT]', default: [1]}], hostRequirements: {amounts: [{name: \
                      amount.worker.vcpu, min: \"{{Env.Param.L[4]}}\"}]}, variables: {V: b}}\n";

/// A Step `name` with `extra` (lines indented two spaces) before its script.
fn step(name: &str, extra: &str) -> String {
    format!("- name: {name}\n{extra}  script: {{actions: {{onRun: {{command: x}}}}}}\n")
}

/// An attached Environment whose `enableIf` fails for every Step (step 6).
fn failing_enable_if(name: &str) -> String {
    env(&format!(
        "name: {name}, envParameterDefinitions: [{{name: X, type: INT, default: 1}}], enableIf: \
         \"Env.Param.X / (Env.Param.X - Env.Param.X) > 0\""
    ))
}

/// An attached Environment whose `hostRequirements` fail for every Step
/// that enters it (step 8).
fn failing_host(name: &str) -> String {
    B_HOST.replace("name: B,", &format!("name: {name},"))
}

/// An attached Environment with `Q` and no default for it (step 5 for
/// every Step that enters it).
fn missing_q(name: &str) -> String {
    env(&format!(
        "name: {name}, envParameterDefinitions: [{{name: Q, type: STRING}}]"
    ))
}

// ── The template-validation-style checks come first ──────────────────

/// Job Parameters L, Root and Base; Step S0's entry for R has an
/// `enableIf` that fails (§7.4.1 step 2), and Step S1's entry value reads
/// its `let` binding, evaluated once with POSIX semantics; the attachment X's
/// literal default is edited below its minimum. With Job Parameter values
/// `params`.
fn validation_and_step_2(params: &[(&str, &str)]) -> Submission {
    let jt = job_ok(&format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}, {{name: Root, \
         type: STRING, default: /a/b}}, {{name: Base, type: STRING, default: /a}}]\n\
         jobEnvironments:\n- {{name: R, activation: ON_REQUEST, envParameterDefinitions: \
         [{{name: P, type: STRING}}], variables: {{V: r}}}}\nsteps:\n\
         - name: S0\n  dependencies: [{{environment: R, enableIf: \"Param.L[4] == 1\"}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S1\n  let: [\"r = string(path(Param.Root).relative_to(Param.Base))\"]\n  dependencies: \
         [{{environment: R, parameters: {{P: \"{{{{r}}}}\"}}}}]\n  script: {{actions: {{onRun: \
         {{command: x}}}}}}\n"
    ));
    Submission::of(jt, vec![below_minimum_default("X")], params)
}

/// A row of [`the_template_validation_style_checks_come_first`]: a
/// submission of edited templates, and the whole message its job creation
/// fails with.
type Edited = (fn() -> Submission, &'static str);

/// The template-validation-style checks come before every §7.4.1 step's
/// errors, in the order they are made, the Job Template's before the
/// attachments'. Decode rejects a literal default that fails its
/// definition, so the rows edit decoded templates, and create them
/// without [`create`]'s twin.
#[test]
fn the_template_validation_style_checks_come_first() {
    let rows: [(&str, Edited); 5] = [
        (
            // J's and X's N default to 1. S's entry for J has an enableIf
            // that reads Job.Name, so template validation leaves J to job creation.
            "the Job Template's default, the attachment's, then step 5",
            (
                || {
                let mut jt = job_ok(&format!(
                    "{HEAD}jobEnvironments:\n- {{name: J, envParameterDefinitions: [{{name: N, type: INT, \
                     minValue: 5, default: 5}}, {{name: P, type: STRING}}], enableIf: \"Job.Name == 'J'\", \
                     variables: {{V: j}}}}\n{}",
                    "steps:\n- name: S\n  dependencies: [{environment: J, enableIf: \"Job.Name == 'J'\"}]\n  \
                     script: {actions: {onRun: {command: x}}}\n"
                ));
                jt.job_environments.as_mut().unwrap()[0]
                    .env_parameter_definitions
                    .as_mut()
                    .unwrap()[0]
                    .default = one();
                let x = below_minimum_default("X");
                    Submission::of(jt, vec![x], &[])
                },
                "Model validation error: 3 validation errors for Submission\nJobTemplate -> jobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tParameter 'N': value 1 is less than minimum 5\nEnvironmentTemplate[0] -> environment -> envParameterDefinitions[0] -> default:\n\tParameter 'N': value 1 is less than minimum 5\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'P' of Environment 'J'. In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2 constraint 7), whatever that Environment's own enableIf is.",
            ),
        ),
        (
            // J's variable and S's command read Param.L[4]; J's N default is edited to 1.
            "in the order they are made",
            (
                || {
                let mut jt = job_ok(&format!(
                    "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
                     jobEnvironments:\n- {{name: J, envParameterDefinitions: [{{name: N, type: INT, \
                     minValue: 5, default: 5}}], variables: {{V: \"{{{{Param.L[4]}}}}\"}}}}\nsteps:\n- name: \
                     S\n  script: {{actions: {{onRun: {{command: \"{{{{Param.L[4]}}}}\"}}}}}}\n"
                ));
                jt.job_environments.as_mut().unwrap()[0]
                    .env_parameter_definitions
                    .as_mut()
                    .unwrap()[0]
                    .default = one();
                    Submission::of(jt, vec![], &[])
                },
                "Model validation error: 3 validation errors for JobTemplate\njobEnvironments[0] -> variables -> V:\n\tFailed to parse interpolation expression at [0, 14]. Index 4 out of bounds for list of length 1\n  Param.L[4]\n  ~~~~~~~^~~\njobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tParameter 'N': value 1 is less than minimum 5\nsteps[0] -> script -> actions -> onRun -> command:\n\tFailed to parse interpolation expression at [0, 14]. Index 4 out of bounds for list of length 1\n  Param.L[4]\n  ~~~~~~~^~~",
            ),
        ),
        (
            "before a step 2 error",
            (|| validation_and_step_2(&[]), "Model validation error: 2 validation errors for Submission\nEnvironmentTemplate[0] -> environment -> envParameterDefinitions[0] -> default:\n\tParameter 'N': value 1 is less than minimum 5\nJobTemplate -> steps[0] -> dependencies[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~"),
        ),
        (
            // S1's binding fails, so S1 is uninstantiable and the attachments
            // are not applied (`create_job_with_environment_templates`).
            "an uninstantiable Step gives the Job Template's own checks, in Step order",
            (|| validation_and_step_2(&[("Base", "/c")]), "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[1] -> let[0]:\n\tInvalid expression in let binding 'r': relative_to failed: '/a/b' is not relative to '/c'\n  r = string(path(Param.Root).relative_to(Param.Base))\n             ~~~~~~~~~~~~~~~~~^~~~~~~~~~~~~~~~~~~~~~~\nJobTemplate -> steps[0] -> dependencies[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~"),
        ),
        (
            "without ENV_PARAMS, the Job Template's timeout before the attachment's default",
            (
                || {
                let jt = jt_with(
                    "EXPR, FEATURE_BUNDLE_1",
                    "parameterDefinitions: [{name: T, type: INT, default: 0}]\nsteps:\n- name: S\n  \
                     script: {actions: {onRun: {command: x, timeout: '{{Param.T}}'}}}\n",
                );
                let a = below_minimum_default("A");
                    Submission::of(job_ok(&jt), vec![a], &[])
                },
                "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0] -> script -> actions -> onRun -> timeout:\n\ttimeout must be > 0.\nEnvironmentTemplate[0] -> environment -> envParameterDefinitions[0] -> default:\n\tParameter 'N': value 1 is less than minimum 5",
            ),
        ),
    ];
    table(&rows, |(submission, expected)| {
        assert_message(submission().create(), expected)
    });
}

// ── Then by §7.4.1 step, then by Step ────────────────────────────────

/// §7.4.1: the errors are reported by step, then by Step, whatever the
/// order they were found in, for a Job Template with or without
/// `ENV_PARAMS`, with the single-layer rule (RFC 0008) at step 7.
#[test]
fn errors_are_reported_by_step_then_by_step() {
    let mut rows = Vec::new();
    {
        // A step 3 error (an entry that names nothing) comes before a step 4
        // error (a disabled entry for an ALWAYS Environment).
        let src = |steps: &str| {
            format!(
                "{HEAD}parameterDefinitions: [{{name: P, type: STRING, default: a}}]\n\
                 jobEnvironments:\n- {{name: E, activation: ALWAYS, variables: {{V: v}}}}\nsteps:\n{steps}"
            )
        };
        let declines = "{environment: E, enableIf: \"Param.P == 'b'\"}";
        let script = "  script: {actions: {onRun: {command: x}}}\n";
        let missing = "\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).";
        let always = "\tis false, so Step 'S0' would decline Environment 'E', whose activation is ALWAYS: no Step can leave out an ALWAYS Environment (Template Schemas §3.2 item 3.2).";
        rows.push(("a step 3 error before another Step's step 4 error", case(&src(&format!("- name: S0\n  dependencies: [{declines}]\n{script}- name: S1\n  dependencies: [{{environment: Missing}}]\n{script}")), &[], &format!("Model validation error: 2 validation errors for JobTemplate\nsteps[1] -> dependencies[0] -> environment:\n{missing}\nsteps[0] -> dependencies[0] -> enableIf:\n{always}"))));
        rows.push(("a step 3 error before the same Step's step 4 error", case(&src(&format!("- name: S0\n  dependencies: [{declines}, {{environment: Missing}}]\n{script}")), &[], &format!("Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> dependencies[1] -> environment:\n{missing}\nsteps[0] -> dependencies[0] -> enableIf:\n{always}"))));
    }
    {
        // Step A misses Seats (§7.4.1 step 5; its entry's enableIf is an
        // expression, so template validation leaves it to job creation); Step B
        // names Missing (step 3). Both are reported, B's first: by step before
        // Step order. B misses Seats too, which is not reported: the step 3
        // error stops B after step 4.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: UseLic, type: BOOL, default: true}}]\n\
             jobEnvironments:\n- {{name: Lic, activation: ON_REQUEST, envParameterDefinitions: \
             [{{name: Seats, type: INT}}], variables: {{V: v}}}}\nsteps:\n\
             - name: A\n  dependencies: [{{environment: Lic, enableIf: \"Param.UseLic\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: B\n  dependencies: [{{environment: Missing}}, {{environment: Lic, enableIf: \
             \"Param.UseLic\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "a step 3 error before another Step's step 5 error",
            case(
                &jt,
                &[],
                &format!(
                    "Model validation error: 2 validation errors for JobTemplate\n{}\n{}",
                    missing_entry("steps[1] -> dependencies[0] -> environment", "Missing", &[]),
                    at(
                        "steps[0]",
                        &missing_parameters_message("A", "'Seats' of Environment 'Lic'")
                    )
                ),
            ),
        ));
    }
    {
        // One submission failing at every stage:
        // - template-validation style: Step B's script reads Param.L[4];
        // - §7.4.1 step 2: Step B's entry for Y has an enableIf that fails, so
        //   B gets no checks from steps 5-8 (B also misses Q of K, unreported);
        // - step 5: Step A misses P of the attached Y and Q of the Job
        //   Environment K (each Step's entry for K has an enableIf that reads a
        //   Job Parameter, so template validation leaves K to job creation);
        // - step 6: for Step A, the enableIf of the attached X and of the Job
        //   Environment J fail;
        // - step 8: Step A's own host requirements conflict with H's.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n\
             - {{name: J, {FAILING}, variables: {{V: j}}}}\n\
             - {{name: K, enableIf: \"Param.L[0] == 1\", envParameterDefinitions: [{{name: Q, \
             type: INT}}], variables: {{V: k}}}}\n\
             - {{name: H, hostRequirements: {{amounts: [{{name: amount.custom, min: 4}}]}}, \
             variables: {{V: h}}}}\n\
             steps:\n\
             - name: A\n  hostRequirements: {{amounts: [{{name: amount.custom, max: 2}}]}}\n  \
             dependencies: [{{environment: K, enableIf: \"Param.L[0] == 1\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: B\n  dependencies: [{{environment: Y, enableIf: \"Param.L[4] == 1\"}}, \
             {{environment: K, enableIf: \"Param.L[0] == 1\"}}]\n  \
             script: {{actions: {{onRun: {{command: x, args: ['{{{{Param.L[4]}}}}']}}}}}}\n"
        );
        let x = env(&format!("name: X, {FAILING}"));
        let y = env("name: Y, envParameterDefinitions: [{name: P, type: STRING}]");
        let errors = [
            "JobTemplate -> steps[1] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse \
             interpolation expression at [0, 14]. Index 4 out of bounds for list of length 1\n  \
             Param.L[4]\n  ~~~~~~~^~~"
                .to_string(),
            "JobTemplate -> steps[1] -> dependencies[0] -> enableIf:\n\tcould not be evaluated: \
             Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~"
                .to_string(),
            at(
                "JobTemplate -> steps[0]",
                &missing_attached_parameters_message(
                    "A",
                    "'P' of Environment 'Y' (EnvironmentTemplate[1])",
                ),
            ),
            at(
                "JobTemplate -> steps[0]",
                &missing_parameters_message("A", "'Q' of Environment 'K'"),
            ),
            failing("EnvironmentTemplate[0] -> environment", "Step 'A'"),
            failing("JobTemplate -> jobEnvironments[0]", "Step 'A'"),
            "JobTemplate -> steps[0]:\n\tStep 'A': no host can satisfy the combined host \
             requirements for amount 'amount.custom': JobTemplate -> jobEnvironments[2] -> \
             hostRequirements (Environment 'H') requires min 4, and JobTemplate -> steps[0] -> \
             hostRequirements requires max 2. Template Schemas §3.3.3."
                .to_string(),
        ];
        rows.push((
            "every stage",
            case(
                &jt,
                &[&x, &y],
                &format!(
                    "Model validation error: 7 validation errors for Submission\n{}",
                    errors.join("\n")
                ),
            ),
        ));
    }
    {
        // X, attached, fails its enableIf only for Step S1 (S0 supplies S); the
        // Job Environment J fails for S0. By Step before Environment, J's error
        // comes first.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: J, {FAILING}, variables: {{V: j}}}}\nsteps:\n\
             - name: S0\n  dependencies: [{{environment: X, parameters: {{S: '1'}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S1\n  dependencies: [{{environment: J, parameters: {{S: '1'}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let x = env(&format!("name: X, {FAILING}"));
        rows.push((
            "by Step before the Environment order",
            case(
                &jt,
                &[&x],
                &format!(
                    "Model validation error: 2 validation errors for Submission\n{}\n{}",
                    failing("JobTemplate -> jobEnvironments[0]", "Step 'S0'"),
                    failing("EnvironmentTemplate[0] -> environment", "Step 'S1'")
                ),
            ),
        ));
    }
    {
        // In one Step: a carried-forward check of its script (template-
        // validation style), an undeclared key and a missing value (both step
        // 5, at J's place, the key found first), and a failed enableIf (step
        // 6). J's enableIf does not read the missing P, so it is evaluated.
        let jt = format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}, {{name: B, \
             type: BOOL, default: true}}]\n\
             jobEnvironments:\n\
             - {{name: J, envParameterDefinitions: [{{name: P, type: STRING}}], enableIf: \
             \"Param.L[4] == 1\", variables: {{V: j}}}}\nsteps:\n\
             - name: S\n  dependencies: [{{environment: J, enableIf: \"Param.B\", parameters: \
             {{Z: 1}}}}]\n  script: {{actions: {{onRun: {{command: x, args: \
             ['{{{{Param.L[4]}}}}']}}}}}}\n"
    );
        rows.push(("stages within one Step", case(&jt, &[], "Model validation error: 4 validation errors for JobTemplate\nsteps[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse interpolation expression at [0, 14]. Index 4 out of bounds for list of length 1\n  Param.L[4]\n  ~~~~~~~^~~\nsteps[0] -> dependencies[0] -> parameters -> Z:\n\tStep 'S' supplies parameter 'Z' to Environment 'J', which declares no such parameter. Declared: P.\nsteps[0]:\n\tStep 'S' does not supply required parameter 'P' of Environment 'J'. In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2 constraint 7), whatever that Environment's own enableIf is.\njobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1. Evaluated for Step 'S'.\n  Param.L[4] == 1\n  ~~~~~~~^~~")));
    }
    {
        // In S: Y's missing P (step 5, at the second place) and the Job
        // Environment J's undeclared key (step 5, at J's later place), the
        // attachment X's failed enableIf (step 6, at the first place), and the
        // Step Environment SE's failed enableIf (step 6, after every
        // Environment).
        let jt = format!(
        "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: true}}, {{name: L, type: \
             'LIST[INT]', default: [1]}}]\njobEnvironments:\n- {{name: J, envParameterDefinitions: \
             [{{name: P, type: STRING, default: p}}], variables: {{V: j}}}}\nsteps:\n- name: S\n  \
             dependencies: [{{environment: J, enableIf: \"Param.B\", parameters: {{Q: 1}}}}]\n  \
             stepEnvironments:\n  - {{name: SE, enableIf: \"Param.L[4] == 1\", variables: {{V: \
             s}}}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
        let x = env(&format!("name: X, {FAILING}"));
        let y = env("name: Y, envParameterDefinitions: [{name: P, type: STRING}]");
        rows.push(("step 5 before an earlier Environment's step 6", case(&jt, &[&x, &y], "Model validation error: 4 validation errors for Submission\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'P' of Environment 'Y' (EnvironmentTemplate[1]). In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1), whatever that Environment's own enableIf is.\nJobTemplate -> steps[0] -> dependencies[0] -> parameters -> Q:\n\tStep 'S' supplies parameter 'Q' to Environment 'J', which declares no such parameter. Declared: P.\nEnvironmentTemplate[0] -> environment -> enableIf:\n\tcould not be evaluated: Cannot convert 'abc' to int. Evaluated for Step 'S'.\n  int(Env.Param.S) > 0\n  ^~~~~~~~~~~~~~~~\nJobTemplate -> steps[0] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~")));
    }
    {
        // X (first attached) has a value below its minimum (§7.4.1 step 7); Y
        // (second) misses P (step 5), so Y's constraint 7 error comes first.
        let jt = format!(
        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: X, parameters: {{N: 1}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
        let x = env(
            "name: X, activation: ON_REQUEST, envParameterDefinitions: [{name: N, type: INT, \
             minValue: 5}]",
        );
        let y = env("name: Y, envParameterDefinitions: [{name: P, type: STRING}]");
        rows.push(("a later attachment's missing value before an earlier one's value", case(&jt, &[&x, &y], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'P' of Environment 'Y' (EnvironmentTemplate[1]). In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1), whatever that Environment's own enableIf is.\nJobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tParameter 'N': value 1 is less than minimum 5")));
    }
    {
        // A, X1 and X are attached. X is named like S's Step Environment and
        // has P without a default (step 5, at X's place); J's enableIf fails
        // (step 6); and X1 has a value below its minimum (step 7, at X1's
        // place).
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: J, {FAILING}, variables: {{V: j}}}}\nsteps:\n- \
             name: S\n  dependencies: [{{environment: X1, parameters: {{N: 1}}}}]\n  \
             stepEnvironments:\n  - {{name: X, variables: {{V: s}}}}\n  script: {{actions: {{onRun: \
             {{command: x}}}}}}\n"
        );
        let a = env("name: A");
        let x1 = env(
            "name: X1, activation: ON_REQUEST, envParameterDefinitions: [{name: N, type: INT, \
             minValue: 5}]",
        );
        let x = env("name: X, envParameterDefinitions: [{name: P, type: STRING}]");
        rows.push(("an unreachable Step Environment's error at its attachment", case(&jt, &[&a, &x1, &x], "Model validation error: 3 validation errors for Submission\nJobTemplate -> steps[0]:\n\tcannot supply the parameters without a default of Environment 'X' (EnvironmentTemplate[2]): P. It has the same name as a stepEnvironments entry of this Step, so no 'environment:' dependency of this Step can reach it (Template Schemas §3.2.1 item 5), and its activation is BY_DEFAULT, so it applies to this Step (§3.2 constraint 7).\nJobTemplate -> jobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Cannot convert 'abc' to int. Evaluated for Step 'S'.\n  int(Env.Param.S) > 0\n  ^~~~~~~~~~~~~~~~\nJobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tParameter 'N': value 1 is less than minimum 5")));
    }
    {
        // U (first) is named like the Job Environment U, so no Step can supply
        // its P (step 5, about no Step); Y's missing Q is S's (step 5, Step 0),
        // and comes first.
        let jt = jt_with(
            "EXPR",
            &format!(
                "jobEnvironments:\n- {{name: U, variables: {{V: u}}}}\nsteps:\n{}",
                step("S", "")
            ),
        );
        let u = env("name: U, envParameterDefinitions: [{name: P, type: STRING}]");
        rows.push(("without ENV_PARAMS, an unreachable attachment after the Steps' constraint 7 errors", case(&jt, &[&u, &missing_q("Y")], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'Q' of Environment 'Y' (EnvironmentTemplate[1]). In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1), whatever that Environment's own enableIf is.\nEnvironmentTemplate[0] -> environment -> envParameterDefinitions:\n\tEnvironment 'U' has the same name as a jobEnvironments entry of the Job Template, so no 'environment:' dependency can reach it (Template Schemas §3.2.1 item 4), and it has parameters without a default that no Step can supply: P. Its activation is BY_DEFAULT, so every Session enters it, and the submission is rejected (§3.2.1).")));
    }
    {
        // No ENV_PARAMS in the Job Template. S1's timeout is a
        // template-validation-style check, found first and reported first. A,
        // attached, misses Y for both Steps (step 5) and its enableIf fails
        // (step 6, filed under S0);
        // B's hostRequirements fail for both (step 8, filed under S0). So the
        // order is by §7.4.1 step, then by Step, whatever the order the errors
        // were found in.
        let jt = "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, FEATURE_BUNDLE_1]\nname: J\n\
                  parameterDefinitions: [{name: T, type: INT, default: 0}]\nsteps:\n- name: S0\n  script: {actions: {onRun: \
                  {command: x}}}\n- name: S1\n  script: {actions: {onRun: {command: x, timeout: \
                  '{{Param.T}}'}}}\n";
        let a = env(
            "name: A, envParameterDefinitions: [{name: X, type: INT, default: 1}, {name: Y, type: \
             STRING}], enableIf: \"Env.Param.X / (Env.Param.X - Env.Param.X) > 0\"",
        );
        let b = "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR, \
                 FEATURE_BUNDLE_1]\nenvironment: {name: B, envParameterDefinitions: [{name: L, \
                 type: 'LIST[INT]', default: [1]}], hostRequirements: {amounts: [{name: \
                 amount.worker.vcpu, min: \"{{Env.Param.L[4]}}\"}]}, variables: {V: b}}\n";
        let missing_parameters_message = |step: usize| {
            format!(
                "JobTemplate -> steps[{step}]:\n\t{}",
                missing_attached_parameters_message(
                    &format!("S{step}"),
                    "'Y' of Environment 'A' (EnvironmentTemplate[0])"
                )
            )
        };
        let enable_if = "EnvironmentTemplate[0] -> environment -> enableIf:\n\tcould not be \
                         evaluated: Division by zero. Evaluated for Steps 'S0' and 'S1'.\n  \
                         Env.Param.X / (Env.Param.X - Env.Param.X) > 0\n  \
                         ~~~~~~~~~~~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~";
        let host = "EnvironmentTemplate[1] -> environment -> hostRequirements -> amounts[0] -> \
                    min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds \
                    for list of length 1. Resolved for Steps 'S0' and 'S1'.\n  Env.Param.L[4]\n  \
                    ~~~~~~~~~~~^~~";
        rows.push((
            "without ENV_PARAMS, job and attachment errors by step then Step",
            case(
                jt,
                &[&a, b],
                &format!(
                    "Model validation error: 5 validation errors for Submission\nJobTemplate -> \
                 steps[1] -> script -> actions -> onRun -> timeout:\n\ttimeout must be > \
                 0.\n{}\n{}\n{enable_if}\n{host}",
                    missing_parameters_message(0),
                    missing_parameters_message(1)
                ),
            ),
        ));
    }
    {
        // S0 has two wrapping Step Environments (the second's enableIf is an
        // expression) and a conflict with E's requirement; S1 misses P of the
        // ON_REQUEST Q it requests, and E1's requirement fails to resolve for
        // it. By §7.4.1 step, then Step: S1's missing P (step 5), S0's single
        // layer error (step 7), then S0's conflict and S1's requirement (step
        // 8).
        let jt =
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
                  EXPR, FEATURE_BUNDLE_1]\nname: J\n\
                  parameterDefinitions: [{name: L, type: 'LIST[INT]', default: [1]}, {name: B, \
                  type: BOOL, default: true}]\n\
                  jobEnvironments:\n\
                  - {name: E, hostRequirements: {amounts: [{name: amount.custom, min: 4}]}, \
                  variables: {V: e}}\n\
                  - {name: Q, activation: ON_REQUEST, envParameterDefinitions: [{name: P, type: \
                  STRING}], variables: {V: q}}\n\
                  - {name: E1, activation: ON_REQUEST, hostRequirements: {amounts: [{name: \
                  amount.other, min: \"{{Param.L[4]}}\"}]}, variables: {V: e1}}\nsteps:\n\
                  - name: S0\n  hostRequirements: {amounts: [{name: amount.custom, max: 2}]}\n  \
                  stepEnvironments:\n  - {name: W1, script: {actions: {onWrapEnvEnter: {command: x}, \
                  onWrapTaskRun: {command: x}, onWrapEnvExit: {command: x}}}}\n  - {name: W2, \
                  enableIf: \"Job.Name == 'J'\", script: {actions: {onWrapEnvEnter: {command: x}, \
                  onWrapTaskRun: {command: x}, onWrapEnvExit: {command: x}}}}\n  script: {actions: \
                  {onRun: {command: x}}}\n\
                  - name: S1\n  dependencies: [{environment: Q, enableIf: \"Param.B\"}, \
                  {environment: E1}]\n  hostRequirements: {amounts: [{name: amount.custom, max: \
                  9}]}\n  script: {actions: {onRun: {command: x}}}\n";
        rows.push(("the single-layer and conflict errors under their Step", case(jt, &[], "Model validation error: 4 validation errors for JobTemplate\nsteps[1]:\n\tStep 'S1' does not supply required parameter 'P' of Environment 'Q'. In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2 constraint 7), whatever that Environment's own enableIf is.\nsteps[0]:\n\tits Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W1' (stepEnvironments), 'W2' (stepEnvironments). A Session may have at most one Environment defining wrap hooks (RFC 0008).\nsteps[0]:\n\tStep 'S0': no host can satisfy the combined host requirements for amount 'amount.custom': jobEnvironments[0] -> hostRequirements (Environment 'E') requires min 4, and steps[0] -> hostRequirements requires max 2. Template Schemas §3.3.3.\njobEnvironments[2] -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Step 'S1'.\n  Param.L[4]\n  ~~~~~~~^~~")));
    }
    {
        // In Step S: J's value below its minimum (step 7, at J's place), the
        // single-layer rule over W1 and W2 (step 7, after the Environments),
        // and H's requirements failing to resolve (step 8).
        let jt = "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
                  EXPR, FEATURE_BUNDLE_1]\nname: J\n\
                  parameterDefinitions: [{name: L, type: 'LIST[INT]', default: [1]}]\n\
                  jobEnvironments:\n\
                  - {name: W1, script: {actions: {onWrapEnvEnter: {command: x}, onWrapTaskRun: \
                  {command: x}, onWrapEnvExit: {command: x}}}}\n\
                  - {name: W2, enableIf: \"Job.Name == 'J'\", script: {actions: {onWrapEnvEnter: \
                  {command: x}, onWrapTaskRun: {command: x}, onWrapEnvExit: {command: x}}}}\n\
                  - {name: J, envParameterDefinitions: [{name: N, type: INT, minValue: 5}], variables: \
                  {V: j}}\n\
                  - {name: H, hostRequirements: {amounts: [{name: amount.custom, min: \
                  \"{{Param.L[4]}}\"}]}, variables: {V: h}}\nsteps:\n\
                  - name: S\n  dependencies: [{environment: J, parameters: {N: \"{{Param.L[0]}}\"}}]\n  \
                  script: {actions: {onRun: {command: x}}}\n";
        rows.push(("the single-layer rule after the Step's values, before step 8", case(jt, &[], "Model validation error: 3 validation errors for JobTemplate\nsteps[0] -> dependencies[0] -> parameters -> N:\n\tParameter 'N': value 1 is less than minimum 5\nsteps[0]:\n\tits Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W1', 'W2'. A Session may have at most one Environment defining wrap hooks (RFC 0008).\njobEnvironments[3] -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Step 'S'.\n  Param.L[4]\n  ~~~~~~~^~~")));
    }
    {
        // No ENV_PARAMS in the Job Template, whose Job Environment W1 wraps.
        // Attached: A, whose enableIf fails (step 6); W2, which wraps too, so S
        // breaks the single-layer rule (step 7); and B, whose hostRequirements
        // fail (step 8). The single-layer error comes between them, by its
        // step.
        let jt = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [WRAP_ACTIONS, EXPR]\nname: \
             J\njobEnvironments:\n- {{name: W1, {WRAP}}}\nsteps:\n- name: S\n  script: {{actions: \
             {{onRun: {{command: x}}}}}}\n"
        );
        let a = env(
            "name: A, envParameterDefinitions: [{name: X, type: INT, default: 1}], enableIf: \
             \"Env.Param.X / (Env.Param.X - Env.Param.X) > 0\"",
        );
        let w2 = format!(
            "specificationVersion: environment-2023-09\nextensions: [WRAP_ACTIONS, EXPR]\n\
             environment: {{name: W2, {WRAP}}}\n"
        );
        let b = B_HOST;
        rows.push(("without ENV_PARAMS, the single-layer rule between steps 6 and 8", case(&jt, &[&a, &w2, b], "Model validation error: 3 validation errors for Submission\nEnvironmentTemplate[0] -> environment -> enableIf:\n\tcould not be evaluated: Division by zero. Evaluated for Step 'S'.\n  Env.Param.X / (Env.Param.X - Env.Param.X) > 0\n  ~~~~~~~~~~~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~\nJobTemplate -> steps[0]:\n\tits Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W2' (EnvironmentTemplate[1]), 'W1'. A Session may have at most one Environment defining wrap hooks (RFC 0008).\nEnvironmentTemplate[2] -> environment -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Step 'S'.\n  Env.Param.L[4]\n  ~~~~~~~~~~~^~~")));
    }
    {
        // W2 (first) wraps, as does the Job Environment W1; Y (second) misses Q.
        // The single-layer error (step 7) comes after Y's missing Q (step 5).
        let jt = jt_with(
            "WRAP_ACTIONS, EXPR",
            &format!(
                "jobEnvironments:\n- {{name: W1, {WRAP}}}\nsteps:\n{}",
                step("S", "")
            ),
        );
        let w2 = format!(
            "specificationVersion: environment-2023-09\nextensions: [WRAP_ACTIONS, EXPR]\n\
             environment: {{name: W2, {WRAP}}}\n"
        );
        rows.push(("without ENV_PARAMS, the single-layer rule after the Step's Environments", case(&jt, &[&w2, &missing_q("Y")], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'Q' of Environment 'Y' (EnvironmentTemplate[1]). In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1), whatever that Environment's own enableIf is.\nJobTemplate -> steps[0]:\n\tits Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W2' (EnvironmentTemplate[0]), 'W1'. A Session may have at most one Environment defining wrap hooks (RFC 0008).")));
    }
    {
        // Inner's enableIf fails (step 6), so it is checked as if enabled: with
        // Outer, the Step enters two wrapping Environments (step 7).
        let jt = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, EXPR, \
             WRAP_ACTIONS]\nname: J\nparameterDefinitions: [{{name: L, type: 'LIST[INT]', default: \
             [1]}}]\nsteps:\n- name: S\n  stepEnvironments:\n  - {{name: Outer, {WRAP}}}\n  - \
             {{name: Inner, enableIf: \"Param.L[4] == 1\", {WRAP}}}\n  script: {{actions: {{onRun: \
             {{command: x}}}}}}\n"
        );
        rows.push(("a failed Step Environment enableIf counts for the single-layer rule", case(&jt, &[], "Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> stepEnvironments[1] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~\nsteps[0]:\n\tits Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'Outer' (stepEnvironments), 'Inner' (stepEnvironments). A Session may have at most one Environment defining wrap hooks (RFC 0008).")));
    }
    create_errs(&rows);
}

#[test]
fn an_unreachable_attachments_error_follows_the_steps_values() {
    // The error is reported after every Step's values (job-creation.md,
    // Error order), since it depends on the attachment's
    // enableIf, which is decided with them.
    let own = "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR]\n\
               environment:\n  name: Own\n  envParameterDefinitions: [{name: Q, type: STRING}]\n  \
               variables: {V: x}\n";
    let other = "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR]\n\
                 environment:\n  name: Other\n  envParameterDefinitions: [{name: R, type: STRING}]\n  \
                 variables: {V: x}\n";
    let jt = format!("{HEAD}jobEnvironments: [{{name: Own, variables: {{V: x}}}}]\n{STEP}");
    assert_errors(
        &submission(&jt, &[own, other], &[])
            .create()
            .expect_err("expected job creation to fail")
            .to_string(),
        "Submission",
        &[
            &at(
                "JobTemplate -> steps[0]",
                &missing_attached_parameters_message(
                    "S",
                    "'R' of Environment 'Other' (EnvironmentTemplate[1])",
                ),
            ),
            &unreachable_by_name(0, "Own", "Q", EVERY_SESSION),
        ],
    );
}

// ── Within a step: the Job's Environment order, then the entry index ───

/// Within a §7.4.1 step, a Step's errors follow the Job's Environment
/// order (Template Schemas §1.1 item 7), whatever the order they were found
/// in, and an error naming several Environments is filed at the first. A
/// Step's entry errors (steps 2–5) follow the entries' order in its
/// `dependencies`. §1.1 item 7's order covers only the attached and Job
/// Environments; openjd-rs files a Step's Step Environments after all of
/// them, in their written order.
#[test]
fn within_a_step_errors_follow_the_environment_order_then_the_entry_order() {
    let mut rows = Vec::new();
    {
        // R2's entry comes first, but R1 comes first in the Job's order: the
        // step 7 value errors follow the Job's order.
        let r = |name: &str| {
            format!(
                "- {{name: {name}, activation: ON_REQUEST, envParameterDefinitions: [{{name: X, type: \
                 INT, minValue: 5}}], variables: {{V: r}}}}\n"
            )
        };
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n{}{}steps:\n- name: S0\n  dependencies: [{{environment: R2, \
             parameters: {{X: \"{{{{Param.L[0]}}}}\"}}}}, {{environment: R1, parameters: {{X: \
             \"{{{{Param.L[0]}}}}\"}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n",
            r("R1"),
            r("R2")
        );
        rows.push(("step 7 by Environment order, not entry order", case(&jt, &[], "Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> dependencies[1] -> parameters -> X:\n\tParameter 'X': value 1 is less than minimum 5\nsteps[0] -> dependencies[0] -> parameters -> X:\n\tParameter 'X': value 1 is less than minimum 5")));
    }
    {
        // X (first attached) misses P, which is found after the Step's values;
        // Y (second) has a value below its minimum, found while they are
        // computed. X's error comes first.
        let jt = format!(
        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Y, parameters: {{N: 1}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
        let x = env("name: X, envParameterDefinitions: [{name: P, type: STRING}]");
        let y = env(
            "name: Y, activation: ON_REQUEST, envParameterDefinitions: [{name: N, type: INT, \
             minValue: 5}]",
        );
        rows.push(("the Environment order, not the order found", case(&jt, &[&x, &y], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'P' of Environment 'X' (EnvironmentTemplate[0]). In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1), whatever that Environment's own enableIf is.\nJobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tParameter 'N': value 1 is less than minimum 5")));
    }
    {
        // Entry 0 names the Job Environment J (an expression enableIf, so
        // template validation leaves its keys), entry 1 the attached X; both
        // supply an undeclared key. X comes first in the Job's order.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: true}}]\n\
             jobEnvironments:\n- {{name: J, envParameterDefinitions: [{{name: P, type: STRING, \
             default: p}}], variables: {{V: j}}}}\nsteps:\n- name: S\n  dependencies: [{{environment: \
             J, enableIf: \"Param.B\", parameters: {{Q: 1}}}}, {{environment: X, parameters: {{Q: \
             1}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let x = env(
            "name: X, activation: ON_REQUEST, envParameterDefinitions: [{name: P, type: \
                     STRING, default: p}]",
        );
        rows.push(("step 5 by Environment order", case(&jt, &[&x], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0] -> dependencies[1] -> parameters -> Q:\n\tStep 'S' supplies parameter 'Q' to Environment 'X' (EnvironmentTemplate[0]), which declares no such parameter. Declared: P.\nJobTemplate -> steps[0] -> dependencies[0] -> parameters -> Q:\n\tStep 'S' supplies parameter 'Q' to Environment 'J', which declares no such parameter. Declared: P.")));
    }
    {
        // The attachment X, named like S's Step Environment, has a parameter
        // without a default that no entry can reach, and J1 misses P: both
        // §7.4.1 step 5, by the Job's Environment order, X then J1. J2's value
        // is below its minimum (step 7), so it comes after them. S's entry for
        // J1 has an enableIf that reads a Job Parameter, so template validation
        // leaves J1 to job creation.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: true}}]\n\
             jobEnvironments:\n\
             - {{name: J1, envParameterDefinitions: [{{name: P, type: STRING}}], enableIf: \
             \"Param.B\", variables: {{V: a}}}}\n\
             - {{name: J2, envParameterDefinitions: [{{name: N, type: INT, minValue: 5}}], \
             variables: {{V: b}}}}\nsteps:\n- name: S\n  dependencies: [{{environment: J2, \
             enableIf: \"Param.B\", parameters: {{N: 1}}}}, {{environment: J1, enableIf: \
             \"Param.B\"}}]\n  stepEnvironments:\n  - {{name: X, \
             variables: {{V: s}}}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let x = env("name: X, envParameterDefinitions: [{name: Q, type: STRING}]");
        rows.push(("step 5 by Environment order, before step 7", case(&jt, &[&x], "Model validation error: 3 validation errors for Submission\nJobTemplate -> steps[0]:\n\tcannot supply the parameters without a default of Environment 'X' (EnvironmentTemplate[0]): Q. It has the same name as a stepEnvironments entry of this Step, so no 'environment:' dependency of this Step can reach it (Template Schemas §3.2.1 item 5), and its activation is BY_DEFAULT, so it applies to this Step (§3.2 constraint 7).\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'P' of Environment 'J1'. In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2 constraint 7), whatever that Environment's own enableIf is.\nJobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tParameter 'N': value 1 is less than minimum 5")));
    }
    {
        // X0 needs nothing; X1 has an undeclared key (step 5, at X1's place)
        // and a value below its minimum (step 7); X2 misses P (step 5). The
        // constraint 7 error is filed at the first Environment it names: at X2,
        // so after X1's key. Then with X0 missing P too: at X0, so before X1's
        // key. Both before X1's value.
        let jt = format!(
        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: X1, parameters: {{N: 1, Z: 1}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
        let x0 = env("name: X0");
        let x1 = env(
            "name: X1, activation: ON_REQUEST, envParameterDefinitions: [{name: N, type: INT, \
             minValue: 5}]",
        );
        let x2 = env("name: X2, envParameterDefinitions: [{name: P, type: STRING}]");
        let x0p = env("name: X0, envParameterDefinitions: [{name: P, type: STRING}]");
        let missing_parameters_message = |missing: &str| {
            format!(
                "JobTemplate -> steps[0]:\n\t{}",
                missing_attached_parameters_message("S", missing)
            )
        };
        let key = "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> Z:\n\tStep 'S' \
                   supplies parameter 'Z' to Environment 'X1' (EnvironmentTemplate[1]), which \
                   declares no such parameter. Declared: N.";
        let value = "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tParameter \
                     'N': value 1 is less than minimum 5";
        rows.push((
            "the attachments' constraint 7 at its first Environment, X2",
            case(
                &jt,
                &[&x0, &x1, &x2],
                &format!(
            "Model validation error: 3 validation errors for Submission\n{key}\n{}\n{value}",
            missing_parameters_message("'P' of Environment 'X2' (EnvironmentTemplate[2])")
        ),
            ),
        ));
        rows.push((
            "the attachments' constraint 7 at its first Environment, X0",
            case(
                &jt,
                &[&x0p, &x1, &x2],
                &format!(
            "Model validation error: 3 validation errors for Submission\n{}\n{key}\n{value}",
            missing_parameters_message(
                "'P' of Environment 'X0' (EnvironmentTemplate[0]); 'P' of Environment 'X2' \
                    (EnvironmentTemplate[2])"
            )
        ),
            ),
        ));
    }
    {
        // J0 misses P; J1 misses Q, has an undeclared key Z (step 5, at J1's
        // place) and R below its minimum (step 7). The constraint 7 error
        // (step 5) names J0 first, so it is filed at J0 and precedes J1's key.
        // S's entry for J0 has an enableIf that reads a Job Parameter, so
        // template validation leaves J0 to job creation.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: true}}]\n\
             jobEnvironments:\n\
             - {{name: J0, envParameterDefinitions: [{{name: P, type: STRING}}], enableIf: \
             \"Param.B\", variables: {{V: a}}}}\n\
             - {{name: J1, envParameterDefinitions: [{{name: Q, type: STRING}}, {{name: R, type: \
             INT, minValue: 5}}], enableIf: \"Param.B\", variables: {{V: b}}}}\nsteps:\n- name: S\n  \
             dependencies: [{{environment: J1, enableIf: \"Param.B\", parameters: {{R: 1, Z: 1}}}}, \
             {{environment: J0, enableIf: \"Param.B\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("the Job Environments' constraint 7 at its first Environment", case(&jt, &[], "Model validation error: 3 validation errors for JobTemplate\nsteps[0]:\n\tStep 'S' does not supply required parameters 'P' of Environment 'J0'; 'Q' of Environment 'J1'. In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2 constraint 7), whatever that Environment's own enableIf is.\nsteps[0] -> dependencies[0] -> parameters -> Z:\n\tStep 'S' supplies parameter 'Z' to Environment 'J1', which declares no such parameter. Declared: Q, R.\nsteps[0] -> dependencies[0] -> parameters -> R:\n\tParameter 'R': value 1 is less than minimum 5")));
    }
    {
        // For Step S, the attachment X1, the Job Environment J, and the Step
        // Environment SE fail their enableIf; X0 does not. X1 is filed after J
        // was found, and SE before either.
        let jt = format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- {{name: J, {FAILING}, variables: {{V: j}}}}\nsteps:\n- name: S\n  \
             stepEnvironments:\n  - {{name: SE, enableIf: \"Param.L[4] == 1\", variables: {{V: s}}}}\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
    );
        let x0 = env("name: X0");
        let x1 = env(&format!("name: X1, {FAILING}"));
        rows.push(("step 6 by Environment order", case(&jt, &[&x0, &x1], "Model validation error: 3 validation errors for Submission\nEnvironmentTemplate[1] -> environment -> enableIf:\n\tcould not be evaluated: Cannot convert 'abc' to int. Evaluated for Step 'S'.\n  int(Env.Param.S) > 0\n  ^~~~~~~~~~~~~~~~\nJobTemplate -> jobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Cannot convert 'abc' to int. Evaluated for Step 'S'.\n  int(Env.Param.S) > 0\n  ^~~~~~~~~~~~~~~~\nJobTemplate -> steps[0] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~")));
    }
    {
        // Attachments 0 and 2 are both named A (§3.2.1 item 3), and attachment
        // 1 is named E, like a Job Environment (item 4). Each has a parameter
        // without a default, so each gets one error, in attachment order, not
        // with the item 4 error first.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: E, activation: ON_REQUEST, variables: {{V: \
             e}}}}\n{STEP}"
        );
        let e0 = env("name: A, envParameterDefinitions: [{name: X, type: INT}]");
        let e1 = env("name: E, envParameterDefinitions: [{name: Y, type: INT}]");
        let e2 = env("name: A, envParameterDefinitions: [{name: Z, type: INT}]");
        rows.push(("the unreachable attachments' errors by the attachment order", case(&jt, &[&e0, &e1, &e2], "Model validation error: 3 validation errors for Submission\nEnvironmentTemplate[0] -> environment -> envParameterDefinitions:\n\tEnvironment 'A' is defined by 2 attached Environment Templates (EnvironmentTemplate[0], EnvironmentTemplate[2]), so no enabled 'environment:' dependency can reach it (Template Schemas §3.2.1 item 3), and it has parameters without a default that no Step can supply: X. Its activation is BY_DEFAULT, so it applies to every Step that does not decline it with a disabled entry, and at least one Step does not decline it, and the submission is rejected (§3.2.1).\nEnvironmentTemplate[1] -> environment -> envParameterDefinitions:\n\tEnvironment 'E' has the same name as a jobEnvironments entry of the Job Template, so no 'environment:' dependency can reach it (Template Schemas §3.2.1 item 4), and it has parameters without a default that no Step can supply: Y. Its activation is BY_DEFAULT, so every Session enters it, and the submission is rejected (§3.2.1).\nEnvironmentTemplate[2] -> environment -> envParameterDefinitions:\n\tEnvironment 'A' is defined by 2 attached Environment Templates (EnvironmentTemplate[0], EnvironmentTemplate[2]), so no enabled 'environment:' dependency can reach it (Template Schemas §3.2.1 item 3), and it has parameters without a default that no Step can supply: Z. Its activation is BY_DEFAULT, so it applies to every Step that does not decline it with a disabled entry, and at least one Step does not decline it, and the submission is rejected (§3.2.1).")));
    }
    {
        // A Step's entries' errors follow the entries' order.
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Missing}}, {{environment: \
                 Amb}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let amb = env("name: Amb");
        let docs = ["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"];
        rows.push((
            "an unresolved entry before an ambiguous one",
            case(
                &jt,
                &[&amb, &amb],
                &format!(
                    "Model validation error: 2 validation errors for Submission\n{}\n{}",
                    missing_entry(
                        "JobTemplate -> steps[0] -> dependencies[0] -> environment",
                        "Missing",
                        &docs
                    ),
                    ambiguous(
                        "JobTemplate -> steps[0] -> dependencies[1] -> environment",
                        "Amb",
                        &docs
                    )
                ),
            ),
        ));
    }
    {
        // Both entries are disabled (by an expression, so template validation
        // leaves them) and name ALWAYS Environments: the attached one at entry
        // 0 and the Job Environment's at entry 1 are both step 4 errors,
        // reported in entry order.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: false}}]\n\
             jobEnvironments:\n- {{name: J, activation: ALWAYS, variables: {{V: j}}}}\nsteps:\n\
             - name: S\n  dependencies: [{{environment: X, enableIf: \"Param.B\"}}, {{environment: J, \
             enableIf: \"Param.B\"}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let x = env("name: X, activation: ALWAYS");
        rows.push(("step 4 by entry index", case(&jt, &[&x], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0] -> dependencies[0] -> enableIf:\n\tis false, so Step 'S' would decline Environment 'X' (EnvironmentTemplate[0]), whose activation is ALWAYS: no Step can leave out an ALWAYS Environment (Template Schemas §3.2 item 3.2).\nJobTemplate -> steps[0] -> dependencies[1] -> enableIf:\n\tis false, so Step 'S' would decline Environment 'J', whose activation is ALWAYS: no Step can leave out an ALWAYS Environment (Template Schemas §3.2 item 3.2).")));
    }
    {
        // Entry 1 names the ALWAYS Job Environment J and entry 2 the ALWAYS
        // attachment X, both disabled: J's error first.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: false}}]\n\
             jobEnvironments:\n- {{name: E, activation: ON_REQUEST, variables: {{V: e}}}}\n\
             - {{name: J, activation: ALWAYS, variables: {{V: j}}}}\nsteps:\n\
             - name: S\n  dependencies: [{{environment: E}}, {{environment: J, enableIf: \
             \"Param.B\"}}, {{environment: X, enableIf: \"Param.B\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let x = env("name: X, activation: ALWAYS");
        let decline = |dep: usize, label: &str| {
            format!(
                "JobTemplate -> steps[0] -> dependencies[{dep}] -> enableIf:\n\tis false, so Step \
                 'S' would decline Environment {label}, whose activation is ALWAYS: no Step can \
                 leave out an ALWAYS Environment (Template Schemas §3.2 item 3.2)."
            )
        };
        rows.push((
            "step 4 by entry index after a Job Environment entry",
            case(
                &jt,
                &[&x],
                &format!(
                    "Model validation error: 2 validation errors for Submission\n{}\n{}",
                    decline(1, "'J'"),
                    decline(2, "'X' (EnvironmentTemplate[0])")
                ),
            ),
        ));
    }
    {
        // Both Step Environments of S fail their enableIf (§7.4.1 step 6),
        // whichever fails which way. A Step Environment declares no
        // parameters, so each enableIf reads a Job Parameter.
        let se_t = "{name: ST, enableIf: \"int(Param.T) > 0\", variables: {V: a}}";
        let se_l = "{name: SL, enableIf: \"Param.L[4] == 1\", variables: {V: b}}";
        let t_err = |i: usize| {
            format!(
                "steps[0] -> stepEnvironments[{i}] -> enableIf:\n\tcould not be evaluated: Cannot \
                 convert 'abc' to int\n  int(Param.T) > 0\n  ^~~~~~~~~~~~"
            )
        };
        let l_err = |i: usize| {
            format!(
                "steps[0] -> stepEnvironments[{i}] -> enableIf:\n\tcould not be evaluated: Index 4 \
                 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~"
            )
        };
        let jt = |first: &str, second: &str| {
            format!(
                "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}, {{name: \
                 T, type: STRING, default: abc}}]\nsteps:\n- name: S\n  stepEnvironments:\n  - \
                 {first}\n  - {second}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        let two = |errors: [String; 2]| {
            format!(
                "Model validation error: 2 validation errors for JobTemplate\n{}",
                errors.join("\n")
            )
        };
        rows.push((
            "step 6 by the stepEnvironments order, ST first",
            case(&jt(se_t, se_l), &[], &two([t_err(0), l_err(1)])),
        ));
        rows.push((
            "step 6 by the stepEnvironments order, SL first",
            case(&jt(se_l, se_t), &[], &two([l_err(0), t_err(1)])),
        ));
    }
    {
        // Two attachments with the same kind of error, at steps 6 and 8: each
        // pair in attachment order, with ENV_PARAMS in the Job Template or
        // without it.
        let jt = |exts: &str| jt_with(exts, &format!("steps:\n{}", step("S", "")));
        let enable_ifs = [failing_enable_if("A1"), failing_enable_if("A2")];
        let hosts = [failing_host("H1"), failing_host("H2")];
        let enable_ifs: Vec<&str> = enable_ifs.iter().map(String::as_str).collect();
        let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
        let enable_if_errors = "Model validation error: 2 validation errors for Submission\nEnvironmentTemplate[0] -> environment -> enableIf:\n\tcould not be evaluated: Division by zero. Evaluated for Step 'S'.\n  Env.Param.X / (Env.Param.X - Env.Param.X) > 0\n  ~~~~~~~~~~~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~\nEnvironmentTemplate[1] -> environment -> enableIf:\n\tcould not be evaluated: Division by zero. Evaluated for Step 'S'.\n  Env.Param.X / (Env.Param.X - Env.Param.X) > 0\n  ~~~~~~~~~~~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~";
        let host_errors = "Model validation error: 2 validation errors for Submission\nEnvironmentTemplate[0] -> environment -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Step 'S'.\n  Env.Param.L[4]\n  ~~~~~~~~~~~^~~\nEnvironmentTemplate[1] -> environment -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Step 'S'.\n  Env.Param.L[4]\n  ~~~~~~~~~~~^~~";
        for (name, exts, envs, expected) in [
            (
                "step 6 by the attachment order, without ENV_PARAMS",
                "EXPR",
                &enable_ifs,
                enable_if_errors,
            ),
            (
                "step 6 by the attachment order, with ENV_PARAMS",
                "ENV_PARAMS, EXPR",
                &enable_ifs,
                enable_if_errors,
            ),
            (
                "step 8 by the attachment order, without ENV_PARAMS",
                "EXPR",
                &hosts,
                host_errors,
            ),
            (
                "step 8 by the attachment order, with ENV_PARAMS",
                "ENV_PARAMS, EXPR",
                &hosts,
                host_errors,
            ),
        ] {
            rows.push((name, case(&jt(exts), envs, expected)));
        }
    }
    create_errs(&rows);
}

#[test]
fn order_step_2_by_entry_index_in_an_edited_template() {
    // Entries 1 and 3 have enableIfs that fail; entry 2 duplicates entry 0
    // (possible only in a template edited after decoding).
    let mut jt = job_ok(&format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
         jobEnvironments:\n- {{name: E, variables: {{V: e}}}}\n- {{name: F, variables: {{V: \
         f}}}}\n- {{name: G, variables: {{V: g}}}}\nsteps:\n- name: S\n  dependencies: \
         [{{environment: E}}, {{environment: F, enableIf: \"Param.L[4] == 1\"}}, \
         {{environment: G, enableIf: \"Param.L[4] == 1\"}}]\n  script: {{actions: {{onRun: \
         {{command: x}}}}}}\n"
    ));
    let deps = jt.steps[0]
        .as_step_mut()
        .unwrap()
        .dependencies
        .as_mut()
        .unwrap();
    let e = deps[0].clone();
    deps.insert(2, e);
    let values = job_params_with(&jt, &[], &[]);
    assert_message(openjd_model::create_job(&jt, &values, &template_ctx(&jt)), "Model validation error: 3 validation errors for JobTemplate\nsteps[0] -> dependencies[1] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~\nsteps[0] -> dependencies[2] -> environment:\n\tduplicate environment dependency 'E'.\nsteps[0] -> dependencies[3] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~");
}

// ── An error about several Steps is filed under the first; one about none after the Steps ───

/// §7.4.1: an error about several Steps (a failed or false `enableIf`, a
/// host requirement that fails to resolve) is filed under the first of
/// them, at its Environment's place, a Step Environment's under its own
/// Step, and a Step's host requirement conflict after its Environments'.
#[test]
fn an_error_about_several_steps_is_filed_under_the_first() {
    let mut rows = Vec::new();
    {
        // J's enableIf fails for S0 and S2, one error filed under S0; S1, which
        // supplies S, has a failing Step Environment enableIf.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- {{name: J, {FAILING}, variables: {{V: j}}}}\n{}",
            three_steps(
                "  dependencies: [{environment: J, parameters: {S: '1'}}]\n  stepEnvironments:\n  \
                 - {name: SE, enableIf: \"Param.L[4] == 1\", variables: {V: s}}\n"
            )
        );
        rows.push(("an enableIf error naming two Steps", case(&jt, &[], "Model validation error: 2 validation errors for JobTemplate\njobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Cannot convert 'abc' to int. Evaluated for Steps 'S0' and 'S2'.\n  int(Env.Param.S) > 0\n  ^~~~~~~~~~~~~~~~\nsteps[1] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~")));
    }
    {
        // A's enableIf is false for S0 and S2, which take P's default; S1
        // supplies 'yes' and has a failing Step Environment enableIf.
        let jt = format!(
        "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- {{name: A, activation: ALWAYS, envParameterDefinitions: [{{name: P, \
             type: STRING, default: 'no'}}], enableIf: \"Env.Param.P == 'yes'\", variables: {{V: \
             a}}}}\n{}",
        three_steps(
            "  dependencies: [{environment: A, parameters: {P: 'yes'}}]\n  stepEnvironments:\n  \
                 - {name: SE, enableIf: \"Param.L[4] == 1\", variables: {V: s}}\n"
        )
    );
        rows.push(("an ALWAYS error naming two Steps", case(&jt, &[], &format!("Model validation error: 2 validation errors for JobTemplate\n{}\nsteps[1] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~", always_false("jobEnvironments[0]", "A", "Steps 'S0' and 'S2'")))));
    }
    {
        // A (ALWAYS) is false only for S1, which supplies P: 'no'; J fails only
        // for S0, which does not supply S. S0's error comes first although A is
        // earlier in the Job's order.
        let jt = format!(
            "{HEAD}jobEnvironments:\n\
             - {{name: A, activation: ALWAYS, envParameterDefinitions: [{{name: P, type: STRING, \
             default: 'yes'}}], enableIf: \"Env.Param.P == 'yes'\", variables: {{V: a}}}}\n\
             - {{name: J, {FAILING}, variables: {{V: j}}}}\nsteps:\n\
             - name: S0\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S1\n  dependencies: [{{environment: A, parameters: {{P: 'no'}}}}, {{environment: \
             J, parameters: {{S: '1'}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("a step 6 ALWAYS error under its first Step", case(&jt, &[], &format!("Model validation error: 2 validation errors for JobTemplate\njobEnvironments[1] -> enableIf:\n\tcould not be evaluated: Cannot convert 'abc' to int. Evaluated for Step 'S0'.\n  int(Env.Param.S) > 0\n  ^~~~~~~~~~~~~~~~\n{}", always_false("jobEnvironments[0]", "A", "Step 'S1'")))));
    }
    {
        // S0 is stopped by its entry's failed enableIf; S1's Step Environment's
        // enableIf fails too, and is reported.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- {{name: E, variables: {{V: e}}}}\nsteps:\n- name: S0\n  \
             dependencies: [{{environment: E, enableIf: \"Param.L[4] == 1\"}}]\n  script: \
             {{actions: {{onRun: {{command: x}}}}}}\n- name: S1\n  stepEnvironments:\n  - {{name: \
             SE, enableIf: \"Param.L[4] == 1\", variables: {{V: s}}}}\n  script: {{actions: \
             {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("a Step Environment's error under its own Step", case(&jt, &[], "Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> dependencies[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~\nsteps[1] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~")));
    }
    {
        // E1's requirements fail to resolve, for S0 and S1 alike (one error,
        // filed under S0); E0's conflict with each Step's own. S0's errors, then
        // S1's.
        let jt = String::from(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, EXPR, \
             FEATURE_BUNDLE_1]\nname: J\n\
             parameterDefinitions: [{name: L, type: 'LIST[INT]', default: [1]}]\n\
             jobEnvironments:\n\
             - {name: E0, hostRequirements: {amounts: [{name: amount.custom, min: 4}]}, \
             variables: {V: a}}\n\
             - {name: E1, hostRequirements: {amounts: [{name: amount.other, min: \
             \"{{Param.L[4]}}\"}]}, variables: {V: b}}\nsteps:\n\
             - name: S0\n  hostRequirements: {amounts: [{name: amount.custom, max: 2}]}\n  \
             script: {actions: {onRun: {command: x}}}\n\
             - name: S1\n  hostRequirements: {amounts: [{name: amount.custom, max: 2}]}\n  \
             script: {actions: {onRun: {command: x}}}\n",
        );
        rows.push(("step 8 by Step, then Environment", case(&jt, &[], "Model validation error: 3 validation errors for JobTemplate\njobEnvironments[1] -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Steps 'S0' and 'S1'.\n  Param.L[4]\n  ~~~~~~~^~~\nsteps[0]:\n\tStep 'S0': no host can satisfy the combined host requirements for amount 'amount.custom': jobEnvironments[0] -> hostRequirements (Environment 'E0') requires min 4, and steps[0] -> hostRequirements requires max 2. Template Schemas §3.3.3.\nsteps[1]:\n\tStep 'S1': no host can satisfy the combined host requirements for amount 'amount.custom': jobEnvironments[0] -> hostRequirements (Environment 'E0') requires min 4, and steps[1] -> hostRequirements requires max 2. Template Schemas §3.3.3.")));
    }
    {
        // H's hostRequirements fail for S0 and S1 (filed under S0), and D's
        // literal min 4 conflicts with S0's max 2 (S0's step 8, after its
        // Environments).
        let jt = jt_with(
            "EXPR",
            &format!(
                "steps:\n{}{}",
                step(
                    "S0",
                    "  hostRequirements: {amounts: [{name: amount.custom, max: 2}]}\n"
                ),
                step("S1", "")
            ),
        );
        let d = env("name: D, hostRequirements: {amounts: [{name: amount.custom, min: 4}]}");
        rows.push(("without ENV_PARAMS, an attachment's requirements before the first Step's conflict", case(&jt, &[&failing_host("H"), &d], "Model validation error: 2 validation errors for Submission\nEnvironmentTemplate[0] -> environment -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Steps 'S0' and 'S1'.\n  Env.Param.L[4]\n  ~~~~~~~~~~~^~~\nJobTemplate -> steps[0]:\n\tStep 'S0': no host can satisfy the combined host requirements for amount 'amount.custom': EnvironmentTemplate[1] -> environment -> hostRequirements (Environment 'D') requires min 4, and JobTemplate -> steps[0] -> hostRequirements requires max 2. Template Schemas §3.3.3.")));
    }
    create_errs(&rows);
}

// ── An error of steps 2 to 4 stops its Step, and only its Step ───────

/// §7.4.1: a Step with an error from steps 1–4 gets no checks from steps
/// 5–8, and loses the step 5 errors found before the stop; the other
/// Steps keep theirs.
#[test]
fn an_error_of_steps_2_to_4_stops_its_step() {
    let mut rows = Vec::new();
    {
        // The entry for the ALWAYS A is disabled (step 4), so SE's enableIf,
        // which fails with S's let binding i (step 6), is evaluated only for
        // the Job, with i unresolved, and reports nothing.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: false}}, {{name: L, \
             type: 'LIST[INT]', default: [1]}}]\njobEnvironments:\n- {{name: A, activation: ALWAYS, \
             variables: {{V: a}}}}\nsteps:\n- name: S\n  let: [i = 4]\n  dependencies: \
             [{{environment: A, enableIf: \"Param.B\"}}]\n  stepEnvironments:\n  - {{name: SE, \
             enableIf: \"Param.L[i] == 1\", variables: {{V: s}}}}\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("a step 4 error", case(&jt, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> dependencies[0] -> enableIf:\n\tis false, so Step 'S' would decline Environment 'A', whose activation is ALWAYS: no Step can leave out an ALWAYS Environment (Template Schemas §3.2 item 3.2).")));
    }
    {
        // S has an undeclared key Q (step 5) and names Missing (step 3);
        // the step 3 error stops S, so Q is not reported.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: B, type: BOOL, default: true}}]\n\
             jobEnvironments:\n- {{name: A, envParameterDefinitions: [{{name: P, type: STRING, \
             default: p}}], variables: {{V: a}}}}\nsteps:\n- name: S\n  dependencies: \
             [{{environment: A, enableIf: \"Param.B\", parameters: {{Q: 2}}}}, {{environment: \
             Missing}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("a stopped Step's undeclared keys are not reported", case(&jt, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> dependencies[1] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).")));
    }
    {
        // specs/model/job-creation.md's example: Lic's Seats has no default
        // and S supplies none (step 5), but the entry naming Missing (step 3)
        // stops S, so only that is reported; without it, the Seats error.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: UseLic, type: BOOL, default: true}}]\n\
             jobEnvironments:\n- {{name: Lic, enableIf: \"Param.UseLic\", envParameterDefinitions: \
             [{{name: Seats, type: INT}}], variables: {{V: v}}}}\nsteps:\n- name: S\n  \
             dependencies: [{{environment: Lic, enableIf: \"Param.UseLic\"}}, {{environment: \
             Missing}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("the spec's example: the step 3 error alone", case(&jt, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> dependencies[1] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).")));
        let fixed = jt.replace(", {environment: Missing}", "");
        rows.push(("the spec's example without the step 3 error", case(&fixed, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0]:\n\tStep 'S' does not supply required parameter 'Seats' of Environment 'Lic'. In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2 constraint 7), whatever that Environment's own enableIf is.")));
    }
    {
        // Step S enters the wrapping W1 and W2 (W2's enableIf is an expression,
        // so template validation leaves the rule to job creation), and H, whose
        // requirements conflict with S's own. Its entry naming Missing stops it
        // after §7.4.1 step 4, so only that is reported.
        let jt = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
             EXPR]\nname: J\njobEnvironments:\n\
             - {{name: W1, {WRAP}}}\n- {{name: W2, enableIf: \"Job.Name == 'J'\", {WRAP}}}\n\
             - {{name: H, hostRequirements: {{amounts: [{{name: amount.custom, min: 4}}]}}, \
             variables: {{V: h}}}}\nsteps:\n- name: S\n  dependencies: [{{environment: Missing}}]\n  \
             hostRequirements: {{amounts: [{{name: amount.custom, max: 2}}]}}\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "no single-layer or host requirements check",
            case(
                &jt,
                &[],
                &format!(
                    "Model validation error: 1 validation error for JobTemplate\n{}",
                    missing_entry("steps[0] -> dependencies[0] -> environment", "Missing", &[])
                ),
            ),
        ));
        // Without the entry, both are reported, the single-layer rule (step 7)
        // before the host requirements (step 8).
        let fixed = jt.replace("  dependencies: [{environment: Missing}]\n", "");
        rows.push((
            "without the stop, both checks",
            case(
                &fixed,
                &[],
                "Model validation error: 2 validation errors for JobTemplate\nsteps[0]:\n\tits \
             Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, \
             onWrapTaskRun, onWrapEnvExit): 'W1', 'W2'. A Session may have at most one Environment \
             defining wrap hooks (RFC 0008).\nsteps[0]:\n\tStep 'S': no host can satisfy the \
             combined host requirements for amount 'amount.custom': jobEnvironments[2] -> \
             hostRequirements (Environment 'H') requires min 4, and steps[0] -> hostRequirements \
             requires max 2. Template Schemas §3.3.3.",
            ),
        ));
    }
    {
        // S's two wrapping Step Environments are both entered (Inner's enableIf
        // is an expression, so template validation leaves the rule to job
        // creation), but S's entry naming Missing stops it after §7.4.1 step 4.
        let jt = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
             EXPR]\nname: J\nsteps:\n- name: S\n  dependencies: [{{environment: Missing}}]\n  \
             stepEnvironments:\n  - {{name: Outer, {WRAP}}}\n  - {{name: Inner, enableIf: \
             \"Job.Name == 'J'\", {WRAP}}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "no single-layer check of its Step Environments",
            case(
                &jt,
                &[],
                &format!(
                    "Model validation error: 1 validation error for JobTemplate\n{}",
                    missing_entry("steps[0] -> dependencies[0] -> environment", "Missing", &[])
                ),
            ),
        ));
        let fixed = jt.replace("  dependencies: [{environment: Missing}]\n", "");
        rows.push(("without the stop, the Step Environments' check", case(&fixed, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0]:\n\tits Sessions \
             would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, \
             onWrapEnvExit): 'Outer' (stepEnvironments), 'Inner' (stepEnvironments). A Session may \
             have at most one Environment defining wrap hooks (RFC 0008).")));
    }
    {
        // HR's requirements fail to resolve for every Step that enters it. S0
        // is stopped by Missing, so the error names S1 alone.
        let jt = "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, EXPR, \
                  FEATURE_BUNDLE_1]\nname: J\n\
                  parameterDefinitions: [{name: L, type: 'LIST[INT]', default: [1]}]\n\
                  jobEnvironments:\n- {name: HR, hostRequirements: {amounts: [{name: amount.custom, \
                  min: \"{{Param.L[4]}}\"}]}, variables: {V: h}}\nsteps:\n\
                  - name: S0\n  dependencies: [{environment: Missing}]\n  script: {actions: {onRun: \
                  {command: x}}}\n- name: S1\n  script: {actions: {onRun: {command: x}}}\n";
        rows.push(("no resolving of an Environment's host requirements", case(jt, &[], "Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).\njobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Step 'S1'.\n  Param.L[4]\n  ~~~~~~~^~~")));
    }
    {
        // S0 is stopped by Missing. S1 does not enter J (its enableIf is
        // false for S1) and enters G, whose requirement conflicts with S1's.
        let jt = format!(
            "{HEAD}jobEnvironments:\n\
             - {{name: J, envParameterDefinitions: [{{name: U, type: STRING, default: 'no'}}], \
             enableIf: \"Env.Param.U == 'yes'\", hostRequirements: {{amounts: [{{name: amount.j, \
             min: 4}}]}}, variables: {{V: j}}}}\n\
             - {{name: G, envParameterDefinitions: [{{name: M, type: INT, default: 1}}], \
             hostRequirements: {{amounts: [{{name: amount.g, min: 4}}]}}, variables: {{V: g}}}}\n\
             steps:\n- name: S0\n  dependencies: [{{environment: Missing}}, {{environment: J, \
             parameters: {{U: 'yes'}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S1\n  hostRequirements: {{amounts: [{{name: amount.j, max: 2}}, {{name: \
             amount.g, max: 2}}]}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("the later Steps' Environments stay aligned", case(&jt, &[], "Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).\nsteps[1]:\n\tStep 'S1': no host can satisfy the combined host requirements for amount 'amount.g': jobEnvironments[1] -> hostRequirements (Environment 'G') requires min 4, and steps[1] -> hostRequirements requires max 2. Template Schemas §3.3.3.")));
        // The same with G attached.
        let jt2 = jt.replace(
            "\n- {name: G, envParameterDefinitions: [{name: M, type: INT, default: 1}], \
             hostRequirements: {amounts: [{name: amount.g, min: 4}]}, variables: {V: g}}",
            "",
        );
        let g = env(
            "name: G, envParameterDefinitions: [{name: M, type: INT, default: 1}], \
             hostRequirements: {amounts: [{name: amount.g, min: 4}]}",
        );
        rows.push(("the later Steps' attachments stay aligned", case(&jt2, &[&g], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and none of the attached Environment Templates (EnvironmentTemplate[0]) defines it. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).\nJobTemplate -> steps[1]:\n\tStep 'S1': no host can satisfy the combined host requirements for amount 'amount.g': EnvironmentTemplate[0] -> environment -> hostRequirements (Environment 'G') requires min 4, and JobTemplate -> steps[1] -> hostRequirements requires max 2. Template Schemas §3.3.3.")));
        // S1 enters K0, which supersedes K, whose requirement would conflict
        // with S1's.
        let jt3 = format!(
            "{HEAD}jobEnvironments:\n- {{name: K0, exclusiveGroup: G, variables: {{V: a}}}}\n\
             - {{name: K, exclusiveGroup: G, hostRequirements: {{amounts: [{{name: amount.k, min: \
             4}}]}}, variables: {{V: k}}}}\nsteps:\n- name: S0\n  dependencies: [{{environment: \
             Missing}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: S1\n  \
             hostRequirements: {{amounts: [{{name: amount.k, max: 2}}]}}\n  script: {{actions: \
             {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("the later Steps' groups stay aligned", case(&jt3, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).")));
    }
    {
        // S0 is stopped by Missing. S1 has, in its own Environments: X's
        // undeclared key Z (step 5) and value below the minimum (step 7), Y's
        // missing P (step 5), R's value (step 7, a Job Environment), and F's
        // undeclared key Z (step 5, a Job Environment). Step 5's errors by the
        // Job's Environment order (X, Y, then F), then step 7's (X, then R).
        let jt = s0_s1(
            "  dependencies: [{environment: Missing}]\n",
            &format!(
                "  dependencies: [{{environment: X, parameters: {{N: 1, Z: 1}}}}, {R_BAD}, \
                 {{environment: F, enableIf: \"Param.T\", parameters: {{Z: 1}}}}]\n"
            ),
        );
        let x = env(
            "name: X, activation: ON_REQUEST, envParameterDefinitions: [{name: N, type: INT, \
             minValue: 5}]",
        );
        let y = env("name: Y, envParameterDefinitions: [{name: P, type: STRING}]");
        rows.push(("a later Step's step 5 and 7 errors are kept", case(&jt, &[&x, &y], "Model validation error: 6 validation errors for Submission\nJobTemplate -> steps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and none of the attached Environment Templates (EnvironmentTemplate[0], EnvironmentTemplate[1]) defines it. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).\nJobTemplate -> steps[1] -> dependencies[0] -> parameters -> Z:\n\tStep 'S1' supplies parameter 'Z' to Environment 'X' (EnvironmentTemplate[0]), which declares no such parameter. Declared: N.\nJobTemplate -> steps[1]:\n\tStep 'S1' does not supply required parameter 'P' of Environment 'Y' (EnvironmentTemplate[1]). In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1), whatever that Environment's own enableIf is.\nJobTemplate -> steps[1] -> dependencies[2] -> parameters -> Z:\n\tStep 'S1' supplies parameter 'Z' to Environment 'F', which declares no such parameter. Declared: Q.\nJobTemplate -> steps[1] -> dependencies[0] -> parameters -> N:\n\tParameter 'N': value 1 is less than minimum 5\nJobTemplate -> steps[1] -> dependencies[1] -> parameters -> P:\n\tParameter 'P': value 1 is less than minimum 5")));
    }
    create_errs(&rows);
}

#[test]
fn a_later_steps_step_2_to_4_error_stops_that_step_not_the_first() {
    // S0's only error is its R value (step 7). S1 has an error from one of
    // steps 1–4 and its own R value: S1 is stopped, S0 is not.
    let s0 = format!("  dependencies: [{R_BAD}]\n");
    // Step 4: S1's entry for the ALWAYS A is disabled.
    let jt = s0_s1(
        &s0,
        &format!("  dependencies: [{{environment: A, enableIf: \"Param.B\"}}, {R_BAD}]\n"),
    );
    create_err(&jt, &[], &[], "Model validation error: 2 validation errors for JobTemplate\nsteps[1] -> dependencies[0] -> enableIf:\n\tis false, so Step 'S1' would decline Environment 'A', whose activation is ALWAYS: no Step can leave out an ALWAYS Environment (Template Schemas §3.2 item 3.2).\nsteps[0] -> dependencies[0] -> parameters -> P:\n\tParameter 'P': value 1 is less than minimum 5");
    // Step 3: S1's enabled entry names the ambiguous X (a disabled one
    // would decline both, §3.2.1 item 3).
    let jt = s0_s1(
        &s0,
        &format!("  dependencies: [{{environment: X}}, {R_BAD}]\n"),
    );
    let x = env("name: X");
    create_err(&jt, &[&x, &x], &[], "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[1] -> dependencies[0] -> environment:\n\tnames Environment 'X', which 2 attached Environment Templates define (EnvironmentTemplate[0], EnvironmentTemplate[1]); an entry must match exactly one (Template Schemas §3.2.1 item 3).\nJobTemplate -> steps[0] -> dependencies[0] -> parameters -> P:\n\tParameter 'P': value 1 is less than minimum 5");
    // Step 2: S1 has a duplicate entry (a template edited after decoding).
    let mut jt = job_ok(&s0_s1(
        &s0,
        &format!("  dependencies: [{R_BAD}, {{environment: F}}]\n"),
    ));
    let deps = jt.steps[1]
        .as_step_mut()
        .unwrap()
        .dependencies
        .as_mut()
        .unwrap();
    let f = deps[1].clone();
    deps.push(f);
    let values = job_params_with(&jt, &[], &[]);
    assert_message(openjd_model::create_job(&jt, &values, &template_ctx(&jt)), "Model validation error: 2 validation errors for JobTemplate\nsteps[1] -> dependencies[2] -> environment:\n\tduplicate environment dependency 'F'.\nsteps[0] -> dependencies[0] -> parameters -> P:\n\tParameter 'P': value 1 is less than minimum 5");
}

#[test]
fn a_stopped_step_of_a_job_template_without_env_params_does_not_stop_the_others() {
    // A Job Template edited in code: S0 has a duplicate entry (step 2),
    // then ENV_PARAMS is removed. S0 is stopped, so B's hostRequirements
    // (step 8) are resolved for S1 only, and both errors are reported, for
    // Submission.
    let mut jt = job_ok(&format!(
        "{HEAD}jobEnvironments:\n- {{name: E, variables: {{V: e}}}}\nsteps:\n- name: S0\n  \
         dependencies: [{{environment: E}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S1\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    ));
    let deps = jt.steps[0]
        .as_step_mut()
        .unwrap()
        .dependencies
        .as_mut()
        .unwrap();
    let e = deps[0].clone();
    deps.push(e);
    jt.extensions
        .as_mut()
        .unwrap()
        .retain(|x| x.as_str() != "ENV_PARAMS");
    assert_message(Submission::of(jt, vec![env_ok(B_HOST)], &[]).create(), "Model validation error: 2 validation errors for Submission\nJobTemplate -> steps[0] -> dependencies[1] -> environment:\n\tduplicate environment dependency 'E'.\nEnvironmentTemplate[0] -> environment -> hostRequirements -> amounts[0] -> min:\n\tFormat string error: hostRequirements amount min: Index 4 out of bounds for list of length 1. Resolved for Step 'S1'.\n  Env.Param.L[4]\n  ~~~~~~~~~~~^~~");
}

// ── A Step that cannot be instantiated ───────────────────────────────

/// §7.4.1: when a Step cannot be instantiated (a `let` binding fails), the
/// attachments are not applied, and the error has the shape the inputs
/// give.
#[test]
fn an_uninstantiable_step_reports_the_job_templates_own_errors() {
    let mut rows = Vec::new();
    {
        // S0's let binding fails, so the attachments are not applied: S1's
        // unresolved entry (step 3) is not reported, its failing entry enableIf
        // (step 2) is.
        let src = |s1_entry: &str| {
            format!(
                "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
                 steps:\n- name: S0\n  let: [\"z = Param.L[5]\"]\n  script: {{actions: {{onRun: \
                 {{command: x}}}}}}\n- name: S1\n  dependencies: [{s1_entry}]\n  script: {{actions: \
                 {{onRun: {{command: x}}}}}}\n"
            )
        };
        rows.push(("an unresolved entry is not reported", case(&src("{environment: Missing}"), &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> let[0]:\n\tInvalid expression in let binding 'z': Index 5 out of bounds for list of length 1\n  z = Param.L[5]\n      ~~~~~~~^~~")));
        rows.push(("another Step's step 2 error is", case(&src("{environment: Missing, enableIf: \"Param.L[4] == 1\"}"), &[], "Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> let[0]:\n\tInvalid expression in let binding 'z': Index 5 out of bounds for list of length 1\n  z = Param.L[5]\n      ~~~~~~~^~~\nsteps[1] -> dependencies[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~")));
    }
    {
        // S0's let binding fails, so the other Steps get only step 2: S1's
        // disabled entry for an ALWAYS Environment (step 4), S2's undeclared
        // key (step 5) and its Step Environment's failing enableIf (step 6)
        // are not reported.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- {{name: E, activation: ALWAYS, envParameterDefinitions: \
             [{{name: X, type: STRING, default: d}}], variables: {{V: v}}}}\nsteps:\n\
             - name: S0\n  let: [\"z = Param.L[5]\"]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S1\n  dependencies: [{{environment: E, enableIf: \"Job.Name == 'no'\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S2\n  dependencies: [{{environment: E, enableIf: \"Job.Name == 'J'\", \
             parameters: {{Y: 1}}}}]\n  stepEnvironments: [{{name: SE, enableIf: \"Param.L[4] == 1\", \
             variables: {{V: v}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push(("the other Steps' steps 4 to 6 are not reported", case(&jt, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> let[0]:\n\tInvalid expression in let binding 'z': Index 5 out of bounds for list of length 1\n  z = Param.L[5]\n      ~~~~~~~^~~")));
    }
    {
        // No ENV_PARAMS: a failed step-level let binding is reported in the
        // shape the inputs give, as with ENV_PARAMS: for Submission, with the
        // document's path, when an Environment Template is attached, and for
        // JobTemplate, at its own paths, when none is.
        let jt = "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR]\nname: J\n\
                  parameterDefinitions: [{name: L, type: 'LIST[INT]', default: [1]}]\nsteps:\n\
                  - name: S\n  let: [\"a = Param.L[4]\"]\n  script: {actions: {onRun: {command: \
                  x}}}\n";
        let x = "specificationVersion: environment-2023-09\nenvironment: {name: X, variables: {V: \
                 x}}\n";
        rows.push(("without ENV_PARAMS, attached", case(jt, &[x], "Model validation error: 1 validation error for Submission\nJobTemplate -> steps[0] -> let[0]:\n\tInvalid expression in let binding 'a': Index 4 out of bounds for list of length 1\n  a = Param.L[4]\n      ~~~~~~~^~~")));
        rows.push(("without ENV_PARAMS, unattached", case(jt, &[], "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> let[0]:\n\tInvalid expression in let binding 'a': Index 4 out of bounds for list of length 1\n  a = Param.L[4]\n      ~~~~~~~^~~")));
    }
    create_errs(&rows);
}

// ── Caller limits are checked only when there is no other error ──────

/// One limits case: a Job Template, and its attachments when given,
/// created under the caller limits `limits`, and the whole message.
struct Limited {
    jt: String,
    envs: Option<Vec<String>>,
    limits: CallerLimits,
    expected: String,
}

/// §7.4.1: the caller limits abort job creation, but only when no other
/// error was found; with an error they are not reported, and the errors
/// are. A row without attachments calls `create_job`, one with them, even
/// none, `create_job_with_environment_templates`.
#[test]
fn the_caller_limits_are_checked_only_when_there_is_no_other_error() {
    let tasks = |n| CallerLimits {
        max_task_count: Some(n),
        ..Default::default()
    };
    let size = CallerLimits {
        max_environment_size: Some(20),
        ..Default::default()
    };
    let row = |jt: &str, envs: Option<&[&str]>, limits: CallerLimits, expected: &str| Limited {
        jt: jt.to_string(),
        envs: envs.map(|e| e.iter().map(|s| s.to_string()).collect()),
        limits,
        expected: expected.to_string(),
    };
    // Here the other error is a failed entry enableIf (§7.4.1 step 2).
    let entry = |enable_if: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- {{name: E, variables: {{V: e}}}}\nsteps:\n- name: S\n  \
             dependencies: [{{environment: E, enableIf: \"{enable_if}\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    // With ENV_PARAMS the Job Environments are decided in the submission
    // stage, so the caller limits are checked after it: the ALWAYS E's
    // enableIf error, and an unresolved entry's, are reported, not the task
    // count.
    let always = |deps: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: N, type: INT, default: 3}}]\n\
             jobEnvironments:\n- {{name: E, activation: ALWAYS, enableIf: \"Param.N < 2\", \
             variables: {{V: e}}}}\nsteps:\n- name: S\n{deps}  parameterSpace:\n    \
             taskParameterDefinitions: [{{name: T, type: INT, range: \"1-{{{{Param.N}}}}\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        )
    };
    let not_always =
        |deps: &str| always(deps).replace("activation: ALWAYS, enableIf: \"Param.N < 2\", ", "");
    // As with ENV_PARAMS, the caller limits are checked after every other
    // check: the attachment's missing Y is reported, not the
    // task count. With Y given a default, the task count.
    let three_tasks = "specificationVersion: jobtemplate-2023-09\nname: J\nsteps:\n- name: S\n  \
                       parameterSpace:\n    taskParameterDefinitions: [{name: T, type: INT, \
                       range: \"1-3\"}]\n  script: {actions: {onRun: {command: x}}}\n";
    let a = |y: &str| env(&format!("name: A, envParameterDefinitions: [{y}]"));
    // No ENV_PARAMS and nothing attached: the errors are the Job
    // Template's own, for JobTemplate, at its own paths, in the order they
    // are found (here every one is a template-validation-style check), and
    // a caller limit only when there is no other error.
    let timeouts = |t: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, FEATURE_BUNDLE_1]\nname: J\n\
             parameterDefinitions: [{{name: T, type: INT, default: {t}}}]\nsteps:\n- name: S0\n  parameterSpace:\n    \
             taskParameterDefinitions: [{{name: P, type: INT, range: \"1-3\"}}]\n  script: \
             {{actions: {{onRun: {{command: x, timeout: '{{{{Param.T}}}}'}}}}}}\n- name: S1\n  \
             script: {{actions: {{onRun: {{command: x, timeout: '{{{{Param.T}}}}'}}}}}}\n"
        )
    };
    let big_step_environment = |head: &str| {
        format!(
            "{head}steps:\n- name: S\n  stepEnvironments:\n  - {{name: SE, variables: {{V: \
             aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}}}}\n  script: {{actions: {{onRun: \
             {{command: x}}}}}}\n"
        )
    };
    let se_size = "Model validation error: 1 validation error for Template\nTemplate: Environment 'SE' size (107 bytes) exceeds caller limit of 20 bytes.";
    table(
        &[
            (
                "an entry's failed enableIf, not the task count",
                row(&entry("Param.L[4] == 1"), None, tasks(0), "Model validation error: 1 validation error for JobTemplate\n\
                 steps[0] -> dependencies[0] -> enableIf:\n\tcould not be evaluated: Index 4 out of \
                 bounds for list of length 1\n  Param.L[4] == 1\n  ~~~~~~~^~~"),
            ),
            (
                "the task count with no other error",
                row(&entry("Param.L[0] == 1"), None, tasks(0), "Model validation error: 1 validation error for Template\nTemplate: Total task count \
                 (1) exceeds caller limit of 0."),
            ),
            (
                "an ALWAYS Environment's enableIf error, not the task count",
                row(&always(""), None, tasks(2), &format!("Model validation error: 1 validation error for JobTemplate\n{}", always_false("jobEnvironments[0]", "E", "Step 'S'"))),
            ),
            (
                "an unresolved entry, not the task count",
                row(&not_always("  dependencies: [{environment: Missing}]\n"), None, tasks(2), "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2)."),
            ),
            (
                "the task count after every other check",
                row(&not_always(""), None, tasks(2), "Model validation error: 1 validation error for Template\nTemplate: Total task count (3) exceeds caller limit of 2."),
            ),
            (
                "without ENV_PARAMS, an attachment's missing value, not the task count",
                row(three_tasks, Some(&[&a("{name: Y, type: STRING}")]), tasks(2), "Model validation error: 1 validation error for Submission\nJobTemplate -> steps[0]:\n\tStep 'S' does not supply required parameter 'Y' of Environment 'A' (EnvironmentTemplate[0]). In an 'environment:' dependency, a Step must supply every parameter without a default of each Environment that applies to it (every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that the Step does not decline, and each one with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1), whatever that Environment's own enableIf is."),
            ),
            (
                "without ENV_PARAMS, the task count with an attachment",
                row(three_tasks, Some(&[&a("{name: Y, type: STRING, default: y}")]), tasks(2), "Model validation error: 1 validation error for Template\nTemplate: Total task count (3) exceeds caller limit of 2."),
            ),
            (
                "without ENV_PARAMS or attachments, the template's own errors",
                row(&timeouts("0"), Some(&[]), tasks(2), "Model validation error: 2 validation errors for JobTemplate\nsteps[0] -> script -> actions -> onRun -> timeout:\n\ttimeout must be > 0.\nsteps[1] -> script -> actions -> onRun -> timeout:\n\ttimeout must be > 0."),
            ),
            (
                "without ENV_PARAMS or attachments, the task count",
                row(&timeouts("5"), Some(&[]), tasks(2), "Model validation error: 1 validation error for Template\nTemplate: Total task count (4) exceeds caller limit of 2."),
            ),
            (
                "the Environment size limit applies to Step Environments",
                row(&big_step_environment(HEAD), None, size.clone(), se_size),
            ),
            (
                "the Environment size limit applies to Step Environments without ENV_PARAMS",
                row(&big_step_environment("specificationVersion: jobtemplate-2023-09\nname: J\n"), None, size, se_size),
            ),
        ],
        |row| {
            let jt = job_ok(&row.jt);
            let ctx = template_ctx(&jt).with_caller_limits(row.limits.clone());
            match &row.envs {
                None => {
                    let values = job_params_with(&jt, &[], &[]);
                    assert_message(openjd_model::create_job(&jt, &values, &ctx), &row.expected);
                }
                Some(envs) => {
                    let envs = envs.iter().map(|s| env_ok(s)).collect();
                    let sub = Submission::of(jt, envs, &[]);
                    assert_message(sub.create_with(&[], &ctx), &row.expected);
                }
            }
        },
    );
}
