// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS`: the `ALWAYS` and `BY_DEFAULT` values of an Environment's
//! `activation` (Template Schemas §4 item 4, item 6, and §3.2.2 item 6).
//!
//! `BY_DEFAULT`, the default, is entered by every Step's Sessions except a
//! Step for which the Environment's own `enableIf` is `false`. `ALWAYS`
//! cannot be disabled: its `enableIf` being `false` for a Step is an
//! error, reported at template validation for an `enableIf` known there to
//! be `false` (the scalar or an expression such as `"false"`, §7.6 rule 5)
//! and at job creation for any other, naming the Step and the Environment.
//! Because an `ALWAYS` Environment is entered or the Job is rejected, the
//! checks made before job creation that depend on whether a Step enters
//! it (the `WRAP_ACTIONS` single-layer rule, combined host requirements)
//! treat it as entered whatever its `enableIf`. Constraint 7 and the
//! unreachable attachment's error do not depend on any Environment's
//! `enableIf` (§3.2 constraint 7).

use openjd_model::job::{Document, EnvironmentRef};

use crate::env_params_common::{
    always_false, amount_conflict, at, check_err, check_ok, jt,
    missing_attached_parameters_message, missing_parameters_message, table, two_wrap_layers,
    unreachable_by_name, Expect, Stages, ENV_HEAD, RUN, WHATEVER, WRAP_ENV_HEAD, WRAP_HEAD,
};

/// A Job Template with one Job Environment `Lic` of `activation`, with
/// `enable_if`, and one Step.
fn one_env(activation: &str, enable_if: &str) -> String {
    jt(&format!(
        "jobEnvironments:\n- {{name: Lic, activation: {activation}, enableIf: {enable_if}, \
         variables: {{V: x}}}}\n\
         steps:\n- name: A\n  {RUN}\n"
    ))
}

/// An Environment Template whose Environment `Lic` has `activation` and
/// `enableIf`.
fn one_et(activation: &str, enable_if: &str) -> String {
    format!(
        "{ENV_HEAD}environment: {{name: Lic, activation: {activation}, enableIf: {enable_if}, \
         variables: {{V: x}}}}\n"
    )
}

/// Two wrapping Job Environments of `activation`, each with an
/// expression `enableIf`.
fn two_wrappers(activation: &str) -> String {
    format!(
        "{WRAP_HEAD}jobEnvironments:\n{}{}steps:\n- name: A\n  {RUN}\n",
        wrapper("Outer", activation).replacen("  ", "- ", 1),
        wrapper("Inner", activation).replacen("  ", "- ", 1)
    )
}

/// JB-128 and JB-129: a Job Environment `Lic` of `activation` whose
/// `enableIf` is false for the `default` none; Step A supplies arnold, and
/// Steps B and C take the default.
fn per_step(activation: &str, default: &str) -> String {
    jt(&format!(
        "jobEnvironments:\n- name: Lic\n  activation: {activation}\n  \
         envParameterDefinitions: [{{name: Product, type: STRING, default: {default}}}]\n  \
         enableIf: \"Env.Param.Product != 'none'\"\n  variables: {{V: x}}\n\
         steps:\n\
         - name: A\n  dependencies: [{{environment: Lic, parameters: {{Product: arnold}}}}]\n  \
         {RUN}\n\
         - name: B\n  {RUN}\n\
         - name: C\n  {RUN}\n"
    ))
}

/// JB-131: Step A supplies Lic's Product, Step B takes the default.
fn steps_for_attached() -> String {
    jt(&format!(
        "steps:\n\
         - name: A\n  dependencies: [{{environment: Lic, parameters: {{Product: arnold}}}}]\n  \
         {RUN}\n\
         - name: B\n  {RUN}\n"
    ))
}

fn attached(activation: &str) -> String {
    format!(
        "{ENV_HEAD}environment:\n  name: Lic\n  activation: {activation}\n  \
         envParameterDefinitions: [{{name: Product, type: STRING, default: none}}]\n  \
         enableIf: \"Env.Param.Product != 'none'\"\n  variables: {{V: x}}\n"
    )
}

/// An attachment named like the Job Template's Job Environment `Lic`, so
/// unreachable (§3.2.1 item 4), with a parameter without a `default` and an
/// `enableIf` that resolves `false`.
fn unreachable(activation: &str) -> String {
    format!(
        "{ENV_HEAD}parameterDefinitions: [{{name: UseLic, type: STRING, default: 'no'}}]\n\
         environment:\n  name: Lic\n  activation: {activation}\n  \
         envParameterDefinitions: [{{name: Product, type: STRING}}]\n  \
         enableIf: \"Param.UseLic == 'yes'\"\n  variables: {{V: x}}\n"
    )
}

fn shadowing_job() -> String {
    jt(&format!(
        "jobEnvironments:\n- {{name: Lic, variables: {{V: x}}}}\n\
         steps:\n- name: A\n  {RUN}\n"
    ))
}

/// A wrapping Environment of `activation` with an expression `enableIf`,
/// as the indented fields of a block mapping.
fn wrapper(name: &str, activation: &str) -> String {
    format!(
        "  name: {name}\n  activation: {activation}\n  enableIf: \"Job.Name == 'J'\"\n  \
         script:\n    actions:\n      onWrapEnvEnter: {{command: x}}\n      \
         onWrapTaskRun: {{command: x}}\n      onWrapEnvExit: {{command: x}}\n"
    )
}

fn wrapping_job(job_env: Option<&str>) -> String {
    let envs = job_env.map_or(String::new(), |activation| {
        format!("jobEnvironments:\n-{}", &wrapper("Own", activation)[1..])
    });
    format!("{WRAP_HEAD}{envs}steps:\n- name: A\n  {RUN}\n")
}

fn wrapping_attached(activation: &str) -> String {
    format!(
        "{WRAP_ENV_HEAD}environment:\n{}",
        wrapper("Att", activation)
    )
}

/// A Job Template whose Step allows at most 2 of `amount.custom`, with a
/// Job Environment `Own` of `activation` (if any) that requires at least 4
/// and has an expression `enableIf`.
fn host_job(job_env: Option<&str>) -> String {
    let envs = job_env.map_or(String::new(), |activation| {
        format!(
            "jobEnvironments:\n- name: Own\n  activation: {activation}\n  \
             enableIf: \"Job.Name == 'J'\"\n  \
             hostRequirements: {{amounts: [{{name: amount.custom, min: 4}}]}}\n  \
             variables: {{V: x}}\n"
        )
    });
    jt(&format!(
        "{envs}steps:\n- name: A\n  hostRequirements: {{amounts: [{{name: amount.custom, max: 2}}]}}\n  \
         {RUN}\n"
    ))
}

fn host_attached(activation: &str) -> String {
    format!(
        "{ENV_HEAD}environment:\n  name: Att\n  activation: {activation}\n  enableIf: \"Job.Name == 'J'\"\n  \
         hostRequirements: {{amounts: [{{name: amount.custom, min: 4}}]}}\n  variables: {{V: x}}\n"
    )
}

// ── §4 item 4 and §7.6 rule 5: ALWAYS before job creation ────────────

/// Template validation of `ALWAYS` and `BY_DEFAULT` Environments. A literal
/// `false`, or a constant expression known to be `false`, on `ALWAYS` is an
/// error, in a Job and an Environment Template (§4 item 4, §7.6 rule 5,
/// JT-170, ET-44), while `true` or an expression not known there is valid
/// (JT-172), and `BY_DEFAULT` and `ON_REQUEST` may be literally false
/// (JT-171, ET-45). An `ALWAYS` Environment is checked as entered: its
/// literal false is reported beside constraint 7 (§3.2.2 item 6), pass 8
/// checks an entry's format-string value in full, with its parameter's
/// type as the target (a list does not convert to INT), and the
/// single-layer rule counts it;
/// `BY_DEFAULT` with an expression `enableIf` leaves the last two to job
/// creation, and is held to constraint 7 whatever its `enableIf`.
#[test]
fn template_validation_treats_an_always_environment_as_entered() {
    let literal_false = always_false("jobEnvironments[0]", "Lic", "every Step");
    let c7_lic = jt(&format!(
        "jobEnvironments:\n- name: Lic\n  activation: ALWAYS\n  enableIf: false\n  \
         envParameterDefinitions: [{{name: P, type: STRING}}]\n  variables: {{V: x}}\n\
         steps:\n- name: A\n  {RUN}\n"
    ));
    let missing_p = at(
        "steps[0]",
        &missing_parameters_message("A", "'P' of Environment 'Lic'"),
    );
    let typed = |activation: &str| {
        jt(&format!(
            "jobEnvironments:\n- name: Lic\n  activation: {activation}\n  \
             enableIf: \"Job.Name == 'J'\"\n  \
             envParameterDefinitions: [{{name: N, type: INT, default: 1}}]\n  variables: {{V: x}}\n\
             steps:\n- name: A\n  dependencies: [{{environment: Lic, parameters: {{N: \
             \"{{{{ [1, 2] }}}}\"}}}}]\n  {RUN}\n"
        ))
    };
    table(
        &[
            (
                "ALWAYS false",
                Stages::of(one_env("ALWAYS", "false")).rejects(&[&literal_false]),
            ),
            (
                "ET ALWAYS false",
                Stages::of(one_et("ALWAYS", "false")).rejects(&[&always_false(
                    "environment",
                    "Lic",
                    "every Step",
                )]),
            ),
            ("ALWAYS true", Stages::of(one_env("ALWAYS", "true")).valid()),
            (
                "ALWAYS expression",
                Stages::of(one_env("ALWAYS", "\"Job.Name == 'J'\"")).valid(),
            ),
            (
                "ALWAYS \"true\"",
                Stages::of(one_env("ALWAYS", "\"true\"")).valid(),
            ),
            (
                "ALWAYS \"false\"",
                Stages::of(one_env("ALWAYS", "\"false\"")).rejects(&[&literal_false]),
            ),
            (
                "ET ALWAYS expression",
                Stages::of(one_et("ALWAYS", "\"Job.Name != ''\"")).valid(),
            ),
            (
                "BY_DEFAULT false",
                Stages::of(one_env("BY_DEFAULT", "false")).valid(),
            ),
            (
                "ON_REQUEST false",
                Stages::of(one_env("ON_REQUEST", "false")).valid(),
            ),
            (
                "ET BY_DEFAULT false",
                Stages::of(one_et("BY_DEFAULT", "false")).valid(),
            ),
            (
                "ALWAYS false beside constraint 7",
                Stages::of(c7_lic.clone()).rejects(&[&literal_false, &missing_p]),
            ),
            (
                "BY_DEFAULT false with constraint 7",
                Stages::of(c7_lic.replace("activation: ALWAYS", "activation: BY_DEFAULT"))
                    .rejects(&[&missing_p]),
            ),
            (
                "ALWAYS value typed",
                Stages::of(typed("ALWAYS")).rejects(&[
                    "steps[0] -> dependencies[0] -> parameters -> N:\n\tFailed to parse \
                     interpolation expression at [0, 12]. Cannot coerce list[int] to int\n  \
                     [1, 2]\n  ^~~~~~",
                ]),
            ),
            (
                "BY_DEFAULT value untyped",
                Stages::of(typed("BY_DEFAULT")).valid(),
            ),
            (
                "ALWAYS wrappers",
                Stages::of(two_wrappers("ALWAYS"))
                    .rejects(&[&two_wrap_layers("steps[0]", &["'Outer'", "'Inner'"])]),
            ),
            (
                "BY_DEFAULT wrappers",
                Stages::of(two_wrappers("BY_DEFAULT")).valid(),
            ),
        ],
        Stages::run,
    );
}

/// §3.2 constraint 7 and §3.2.2 item 2: a missing parameter an `enableIf`
/// reads is a constraint 7 error whatever the `enableIf`, and the
/// `enableIf` is not evaluated with it. Template validation (for a Job
/// Environment), and check_environment_templates and job creation (for an
/// attached one) report it alike, for ALWAYS and for BY_DEFAULT.
#[test]
fn a_missing_parameter_an_enable_if_reads_is_reported_alike_for_always_and_by_default() {
    // Lic's enableIf reads Product, which has no default and which no Step
    // supplies.
    let reads_missing = |activation: &str| {
        format!(
            "name: Lic\n  activation: {activation}\n  \
             envParameterDefinitions: [{{name: Product, type: STRING}}]\n  \
             enableIf: \"Env.Param.Product != 'none'\"\n  variables: {{V: x}}\n"
        )
    };
    // A Job Environment, at template validation (which then stops job
    // creation).
    let job_env_missing = |activation: &str| {
        Stages::of(jt(&format!(
            "jobEnvironments:\n- {}steps:\n- name: A\n  {RUN}\n",
            reads_missing(activation)
        )))
        .rejects(&[&at(
            "steps[0]",
            &missing_parameters_message("A", "'Product' of Environment 'Lic'"),
        )])
    };
    // An attachment, in check_environment_templates and at job creation.
    let attached_missing_error = at(
        "JobTemplate -> steps[0]",
        &missing_attached_parameters_message(
            "A",
            "'Product' of Environment 'Lic' (EnvironmentTemplate[0])",
        ),
    );
    let attached_missing = |activation: &str| {
        Stages::of(jt(&format!("steps:\n- name: A\n  {RUN}\n")))
            .attach(&[&format!(
                "{ENV_HEAD}environment:\n  {}",
                reads_missing(activation)
            )])
            .check_rejects(&[&attached_missing_error])
            .fails(&[], &[&attached_missing_error])
    };
    table(
        &[
            (
                "ALWAYS missing value an enableIf reads",
                job_env_missing("ALWAYS"),
            ),
            (
                "BY_DEFAULT missing value an enableIf reads",
                job_env_missing("BY_DEFAULT"),
            ),
            (
                "attached ALWAYS missing value an enableIf reads",
                attached_missing("ALWAYS"),
            ),
            (
                "attached BY_DEFAULT missing value an enableIf reads",
                attached_missing("BY_DEFAULT"),
            ),
        ],
        Stages::run,
    );
}

// ── §4 item 4 at job creation ────────────────────────────────────────

/// §4 item 4 at job creation: an `ALWAYS` Environment whose `enableIf` is
/// true for every Step is entered by all (JB-129); one whose `enableIf` is
/// false for a Step rejects the Job for it, and is still checked as
/// entered, so a failed default is reported with it rather than hidden by
/// the `enableIf`. `BY_DEFAULT` is disabled for that Step instead, and its
/// default is not checked.
#[test]
fn an_always_environment_is_entered_by_every_step_or_rejects_the_job() {
    // B takes Product's default none, for which the enableIf is false, and
    // Seats's default, which resolves to `many` and does not convert to
    // INT.
    let src = |activation: &str| {
        per_step(activation, "none")
            .replace(
                "name: J\n",
                "name: J\nparameterDefinitions: [{name: S, type: STRING, default: many}]\n",
            )
            .replace(
                "[{name: Product, type: STRING, default: none}]",
                "[{name: Product, type: STRING, default: none}, \
                 {name: Seats, type: INT, default: \"{{Param.S}}\"}]",
            )
            .replace("{Product: arnold}", "{Product: arnold, Seats: 2}")
            .replace(&format!("- name: C\n  {RUN}\n"), "")
    };
    table(
        &[
            (
                "ALWAYS true for every Step",
                Stages::of(per_step("ALWAYS", "maya")).creates(
                    &[],
                    vec![
                        Expect::EnteredOwn(0, &["Lic"]),
                        Expect::EnteredOwn(1, &["Lic"]),
                        Expect::EnteredOwn(2, &["Lic"]),
                        Expect::Rendered(0, vec!["JobTemplate/Lic: Product=string:arnold".into()]),
                        Expect::Rendered(1, vec!["JobTemplate/Lic: Product=string:maya".into()]),
                    ],
                ),
            ),
            (
                "ALWAYS false for a Step",
                Stages::of(src("ALWAYS")).fails(
                    &[],
                    &[
                        &always_false("jobEnvironments[0]", "Lic", "Step 'B'"),
                        "jobEnvironments[0] -> envParameterDefinitions[1] -> default:\n\tfor Step \
                         'B', which does not supply this parameter: could not be resolved as a \
                         value of type INT: Cannot convert 'many' to int: invalid digit found in \
                         string\n  Param.S\n  ~~~~~~^",
                    ],
                ),
            ),
            (
                "BY_DEFAULT false for a Step",
                Stages::of(src("BY_DEFAULT")).creates(&[], vec![Expect::EnteredOwn(1, &[])]),
            ),
        ],
        Stages::run,
    );
}

// ── §3.2.1: attached ALWAYS Environments ─────────────────────────────

/// §3.2.1: an attached `ALWAYS` Environment whose `enableIf` is false for a
/// Step rejects the Job, where `BY_DEFAULT` leaves the Step out. An
/// unreachable one (item 4) with a parameter without a default rejects the
/// submission whatever its `enableIf` resolves to, since every Step's
/// Sessions enter it or its `enableIf` is an error, and
/// check_environment_templates reports it before any value is known; a
/// `BY_DEFAULT` one applies to every Step whatever its `enableIf` (§3.2
/// constraint 7, JB-123, JB-124), and the message says so. One named like
/// a Step Environment (item 5) is hidden from that Step, and the message
/// names the activation that makes it apply.
#[test]
fn an_attached_always_environment_is_entered_or_rejects_the_job() {
    let lic = EnvironmentRef {
        document: Document::environment_template(0, None),
        environment: "Lic".to_string(),
    };
    let job = shadowing_job();
    let unreachable_error = unreachable_by_name(
        0,
        "Lic",
        "Product",
        "Its activation is ALWAYS, so every Session enters it",
    );
    let by_default = unreachable_by_name(0, "Lic", "Product", WHATEVER);
    let enabled = unreachable("BY_DEFAULT").replace("default: 'no'", "default: 'yes'");
    let named_like = |activation: &str| {
        let att = format!(
            "{ENV_HEAD}environment:\n  name: X\n  activation: {activation}\n  \
             envParameterDefinitions: [{{name: S, type: STRING}}]\n  variables: {{V: v}}\n"
        );
        Stages::of(jt(&format!(
            "steps:\n- name: A\n  stepEnvironments: [{{name: X, variables: {{Q: r}}}}]\n  {RUN}\n"
        )))
        .attach(&[&att])
        .fails(
            &[],
            &[&format!(
                "JobTemplate -> steps[0]:\n\tcannot supply the parameters without a default of \
                 Environment 'X' (EnvironmentTemplate[0]): S. It has the same name as a \
                 stepEnvironments entry of this Step, so no 'environment:' dependency of this \
                 Step can reach it (Template Schemas §3.2.1 item 5), and its activation is \
                 {activation}, so it applies to this Step (§3.2 constraint 7)."
            )],
        )
    };
    table(
        &[
            (
                "ALWAYS false for a Step",
                Stages::of(steps_for_attached())
                    .attach(&[&attached("ALWAYS")])
                    .fails(
                        &[],
                        &[&always_false(
                            "EnvironmentTemplate[0] -> environment",
                            "Lic",
                            "Step 'B'",
                        )],
                    ),
            ),
            (
                "BY_DEFAULT false for a Step",
                Stages::of(steps_for_attached())
                    .attach(&[&attached("BY_DEFAULT")])
                    .creates(
                        &[],
                        vec![
                            Expect::Environments(0, None),
                            Expect::Environments(1, Some(vec![])),
                            Expect::LeftOut(1, vec![lic]),
                        ],
                    ),
            ),
            (
                "unreachable ALWAYS",
                Stages::of(job.clone())
                    .attach(&[&unreachable("ALWAYS")])
                    .check_rejects(&[&unreachable_error])
                    .fails(
                        &[],
                        &[
                            &unreachable_error,
                            &always_false(
                                "EnvironmentTemplate[0] -> environment",
                                "Lic",
                                "Step 'A'",
                            ),
                        ],
                    ),
            ),
            (
                "unreachable BY_DEFAULT, enableIf false",
                Stages::of(job.clone())
                    .attach(&[&unreachable("BY_DEFAULT")])
                    .check_rejects(&[&by_default])
                    .fails(&[], &[&by_default]),
            ),
            (
                "unreachable BY_DEFAULT, enableIf true",
                Stages::of(job)
                    .attach(&[&enabled])
                    .check_rejects(&[&by_default])
                    .fails(&[], &[&by_default]),
            ),
            (
                "named like a Step Environment, ALWAYS",
                named_like("ALWAYS"),
            ),
            (
                "named like a Step Environment, BY_DEFAULT",
                named_like("BY_DEFAULT"),
            ),
        ],
        Stages::run,
    );
}

/// A Job Template, its attachments, and the model and text of the error
/// `check_environment_templates` reports, if any.
type CheckRow = (String, Vec<String>, Option<(&'static str, String)>);

/// `check_environment_templates` counts an `ALWAYS` Environment as entered
/// whatever its expression `enableIf`, for the single-layer rule (an
/// attached or a Job Environment wrapper, beside a certainly entered one
/// on the other side) and for combining literal host requirements (a Job
/// Environment or an attachment); `BY_DEFAULT` with an expression
/// `enableIf` is left to job creation. Each row is the Job Template, the
/// attachments, and the error's model and text, if any.
#[test]
fn check_environment_templates_counts_an_always_environment_as_entered() {
    let layers = two_wrap_layers(
        "JobTemplate -> steps[0]",
        &["'Att' (EnvironmentTemplate[0])", "'Own'"],
    );
    // A literal-true BY_DEFAULT on the other side, so only the ALWAYS
    // one's expression enableIf is in question.
    let certain = |s: String| s.replace("enableIf: \"Job.Name == 'J'\"", "enableIf: true");
    // `job` is the Job Template's path prefix: none without attachments.
    let conflict = |job: &str, source: &str, env: &str| {
        amount_conflict(
            &format!("{job}steps[0]"),
            "A",
            "amount.custom",
            &format!(
                "{source} -> hostRequirements (Environment '{env}') requires min 4, and \
                 {job}steps[0] -> hostRequirements requires max 2"
            ),
        )
    };
    let rows: Vec<(&str, CheckRow)> = vec![
        (
            "attached ALWAYS wrapper",
            (
                certain(wrapping_job(Some("BY_DEFAULT"))),
                vec![wrapping_attached("ALWAYS")],
                Some(("Submission", layers.clone())),
            ),
        ),
        (
            "Job Environment ALWAYS wrapper",
            (
                wrapping_job(Some("ALWAYS")),
                vec![certain(wrapping_attached("BY_DEFAULT"))],
                Some(("Submission", layers)),
            ),
        ),
        (
            "attached BY_DEFAULT wrapper",
            (
                certain(wrapping_job(Some("BY_DEFAULT"))),
                vec![wrapping_attached("BY_DEFAULT")],
                None,
            ),
        ),
        (
            "Job Environment BY_DEFAULT wrapper",
            (
                wrapping_job(Some("BY_DEFAULT")),
                vec![certain(wrapping_attached("BY_DEFAULT"))],
                None,
            ),
        ),
        (
            "Job Environment ALWAYS host requirements",
            (
                host_job(Some("ALWAYS")),
                vec![],
                Some(("JobTemplate", conflict("", "jobEnvironments[0]", "Own"))),
            ),
        ),
        (
            "Job Environment BY_DEFAULT host requirements",
            (host_job(Some("BY_DEFAULT")), vec![], None),
        ),
        (
            "attached ALWAYS host requirements",
            (
                host_job(None),
                vec![host_attached("ALWAYS")],
                Some((
                    "Submission",
                    conflict(
                        "JobTemplate -> ",
                        "EnvironmentTemplate[0] -> environment",
                        "Att",
                    ),
                )),
            ),
        ),
        (
            "attached BY_DEFAULT host requirements",
            (host_job(None), vec![host_attached("BY_DEFAULT")], None),
        ),
    ];
    table(&rows, |(job, envs, expected)| {
        let envs: Vec<&str> = envs.iter().map(String::as_str).collect();
        match expected {
            None => {
                check_ok(job, &envs);
            }
            Some((model, e)) => check_err(job, &envs, model, &[e]),
        }
    });
}
