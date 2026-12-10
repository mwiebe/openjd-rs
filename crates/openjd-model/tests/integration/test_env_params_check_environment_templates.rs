// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS`: `check_environment_templates`, the checks of
//! `create_job_with_environment_templates` that need no Job Parameter
//! values (Template Schemas §3.2, last paragraph).
//!
//! Each rejection is compared with what
//! `create_job_with_environment_templates` reports for the same submission,
//! so `openjd check --environment` and `openjd run` give the same messages.

use openjd_model::job::EnvironmentStatus;
use openjd_model::{check_environment_templates, ModelError};

use crate::env_params_common::{
    always_disabled, ambiguous, amount_conflict, assert_errors, at, attached_env,
    attribute_conflict, check, check_err, check_err_same_as_create, check_ok, create, create_err,
    create_ok, ext_attachment, ext_missing, job_err, job_ok, missing_attached_parameters_message,
    missing_entry, model, none_declared, rendered_values, requests_ext, submission, table,
    template_ctx, two_wrap_layers, undeclared, unreachable_by_name, Submission, CONDA, DOCKER,
    ENV_HEAD, HEAD, PLAIN_HEAD, RUN, STEP, VIDEO, WRAP, WRAP_ENV_HEAD, WRAP_HEAD,
};

/// What job creation records for the same submission, with `params`, of
/// what `check` warns about: the path of each optional entry that named
/// no Environment, from each Step's statuses. Job creation reports no
/// warnings.
fn apply(
    jt_src: &str,
    env_srcs: &[&str],
    params: &[(&str, &str)],
) -> Result<Vec<String>, ModelError> {
    let prefix = if env_srcs.is_empty() {
        ""
    } else {
        "JobTemplate -> "
    };
    create(jt_src, env_srcs, params).map(|c| {
        c.environment_statuses
            .iter()
            .enumerate()
            .flat_map(|(i, s)| {
                s.optional_entries_not_found.iter().map(move |n| {
                    format!(
                        "{prefix}steps[{i}] -> dependencies[{}] -> environment",
                        n.step_template_dependency_index
                    )
                })
            })
            .collect()
    })
}

/// The paths of `check`'s `warnings` that are about an optional entry
/// that named no Environment, which job creation records ([`apply`]).
fn not_found_paths(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .map(|w| w.split(": ").next().unwrap().to_string())
        .filter(|p| p.contains("-> dependencies["))
        .collect()
}

/// `check_environment_templates` with attachment `i` labelled `labels[i]`.
fn check_labelled(s: &Submission, labels: &[&str]) -> Result<Vec<String>, ModelError> {
    check_environment_templates(&s.jt, &s.attached(labels), &template_ctx(&s.jt))
        .map(|w| w.iter().map(ToString::to_string).collect())
}

/// `check` accepts the submission, and job creation creates it; returns
/// each Step's effective values ([`rendered_values`]).
fn check_ok_and_apply_ok(jt_src: &str, env_srcs: &[&str]) -> Vec<Vec<String>> {
    check_ok(jt_src, env_srcs);
    let created = create_ok(jt_src, env_srcs, &[]);
    created.job.steps.iter().map(rendered_values).collect()
}

/// What `check` and job creation give for a [`Case`].
enum Gives {
    /// Both fail, job creation without Job Parameter values, with the same
    /// text, exactly these errors ([`check_err_same_as_create`]).
    Same(Vec<String>),
    /// `check` fails with exactly the first errors, and job creation without
    /// Job Parameter values with exactly the second.
    Differ(Vec<String>, Vec<String>),
    /// `check` fails with exactly these errors; job creation is not run.
    Checked(Vec<String>),
    /// Both succeed, job creation without Job Parameter values, with exactly
    /// these warnings.
    Warns(Vec<String>),
    /// `check` succeeds with no warnings, then each [`Creation`].
    Deferred(Vec<Creation>),
    /// Each [`Creation`]; `check` is not run.
    Created(Vec<Creation>),
}

/// Job creation with these Job Parameter values succeeds (`None`) or fails
/// with exactly these errors.
type Creation = (&'static [(&'static str, &'static str)], Option<Vec<String>>);

/// A table row: a Job Template, its attachments, and what `check` and job
/// creation give.
type Case = (String, Vec<String>, Gives);

/// `v`, owned.
fn own(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `v`, borrowed.
fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// A [`Creation`] that succeeds.
fn succeeds(params: &'static [(&'static str, &'static str)]) -> Creation {
    (params, None)
}

/// A [`Creation`] that fails with exactly `expected`.
fn fails(params: &'static [(&'static str, &'static str)], expected: Vec<String>) -> Creation {
    (params, Some(expected))
}

/// A [`Case`].
fn case(jt: &str, envs: &[&str], gives: Gives) -> Case {
    (jt.to_string(), own(envs), gives)
}

/// A [`Case`] that `check` and job creation reject with the same text,
/// exactly `expected`.
fn rejected(jt: &str, envs: &[&str], expected: &[&str]) -> Case {
    case(jt, envs, Gives::Same(own(expected)))
}

/// Check a [`Case`].
fn gives((jt, envs, gives): &Case) {
    let envs = strs(envs);
    let model = model(envs.len());
    let create_each = |creations: &[Creation]| {
        for (params, result) in creations {
            let created = apply(jt, &envs, params);
            match result {
                None => {
                    created.unwrap_or_else(|e| panic!("job creation failed:\n{e}"));
                }
                Some(expected) => assert_errors(
                    &created
                        .expect_err("expected job creation to fail")
                        .to_string(),
                    model,
                    &strs(expected),
                ),
            }
        }
    };
    match gives {
        Gives::Same(expected) => check_err_same_as_create(jt, &envs, &strs(expected)),
        Gives::Differ(checked, created) => {
            check_err(jt, &envs, model, &strs(checked));
            create_err(jt, &envs, &[], model, &strs(created));
        }
        Gives::Checked(expected) => check_err(jt, &envs, model, &strs(expected)),
        Gives::Warns(expected) => {
            assert_eq!(check_ok(jt, &envs), *expected);
            assert_eq!(apply(jt, &envs, &[]).unwrap(), not_found_paths(expected));
        }
        Gives::Deferred(creations) => {
            assert_eq!(check_ok(jt, &envs), Vec::<String>::new());
            create_each(creations);
        }
        Gives::Created(creations) => create_each(creations),
    }
}

/// One Step `S` with one entry for `env`.
fn steps_naming(env: &str, required: bool, params: &str) -> String {
    format!(
        "{HEAD}steps:\n- name: S\n  dependencies:\n  - environment: {env}\n    required: \
         {required}\n    parameters: {params}\n  {RUN}\n"
    )
}

/// An Environment Template written before ENV_PARAMS, declaring no
/// parameters.
const OLD_CONDA: &str = "specificationVersion: environment-2023-09\n\
                         environment: {name: Conda, script: {actions: {onEnter: {command: x}}}}\n";

/// An attached `E` with a STRING parameter `Need` without a default.
fn need_env() -> String {
    [
        ENV_HEAD,
        "environment:\n  name: E\n  envParameterDefinitions: [{name: Need, type: STRING}]\n  \
         variables: {N: \"{{Env.Param.Need}}\"}\n",
    ]
    .concat()
}

/// The body of an attached `Conda` with a STRING parameter `Packages`
/// without a default.
const REQUIRED_BODY: &str = "  envParameterDefinitions: [{name: Packages, type: STRING}]\n  \
                             variables: {V: \"{{Env.Param.Packages}}\"}\n";

/// The attached `Conda` of [`REQUIRED_BODY`], with no `activation`.
fn required_attached() -> String {
    format!("{ENV_HEAD}environment:\n  name: Conda\n{REQUIRED_BODY}")
}

/// [`required_attached`] with `activation: ALWAYS`, which no Step can leave
/// out, so a disabled entry for it is an error that stops the Step.
fn required_attached_always() -> String {
    attached_env("Conda", "ALWAYS", REQUIRED_BODY)
}

fn entry_with_enable_if(enable_if: &str) -> String {
    format!(
        "{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: \"on\"}}]\nsteps:\n- \
         name: S\n  dependencies:\n  - environment: Conda\n    enableIf: {enable_if}\n    \
         parameters: {{Packages: x}}\n  {RUN}\n"
    )
}

/// The §3.2 item 3.2 error for Step `steps[step_index]`'s disabled entry
/// `dependencies[0]` naming the attached `ALWAYS` Environment `Conda`.
fn conda_disabled(step_index: usize) -> String {
    always_disabled(
        &format!("JobTemplate -> steps[{step_index}] -> dependencies[0] -> enableIf"),
        "S",
        "'Conda' (EnvironmentTemplate[0])",
    )
}

fn wrapping_attached(name: &str, scope: &str) -> String {
    format!("{WRAP_ENV_HEAD}environment:\n  name: {name}\n  activation: {scope}\n  {WRAP}\n")
}

fn wrapping_job(dependencies: &str) -> String {
    format!(
        "{WRAP_HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: \
         \"off\"}}]\njobEnvironments:\n- name: Own\n  {WRAP}\nsteps:\n- name: S\n{dependencies}  \
         {RUN}\n"
    )
}

/// The single-layer error for Step `steps[step_index]` entering the
/// attached `Docker` and `other`.
fn docker_and(step_index: usize, other: &str) -> String {
    two_wrap_layers(
        &format!("JobTemplate -> steps[{step_index}]"),
        &["'Docker' (EnvironmentTemplate[0])", other],
    )
}

fn gpu_attached(min: &str) -> String {
    format!(
        r#"
specificationVersion: environment-2023-09
extensions: [ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]
environment:
  name: Gpu
  envParameterDefinitions: [{{name: N, type: INT, default: 2}}]
  hostRequirements:
    amounts: [{{name: amount.worker.gpu, min: "{min}"}}]
    attributes: [{{name: attr.worker.os.family, anyOf: [linux]}}]
  variables: {{V: v}}
"#
    )
}

fn gpu_job(step_requirements: &str) -> String {
    format!(
        "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, EXPR, \
         FEATURE_BUNDLE_1]\nname: J\nsteps:\n- name: S\n  hostRequirements:\n{step_requirements}  \
         {RUN}\n"
    )
}

/// The Gpu attachment with one more requirement written as `extra`.
fn gpu_attached_with(extra_amount: &str, extra_attribute: &str) -> String {
    gpu_attached("2")
        .replace(
            "    amounts: [{name: amount.worker.gpu, min: \"2\"}]\n",
            &format!("    amounts:\n    - {{name: amount.worker.gpu, min: \"2\"}}\n{extra_amount}"),
        )
        .replace(
            "    attributes: [{name: attr.worker.os.family, anyOf: [linux]}]\n",
            &format!(
                "    attributes:\n    - {{name: attr.worker.os.family, anyOf: [linux]}}\n{extra_attribute}"
            ),
        )
}

/// The §3.3.3 error for Step `steps[step_index]`, whose `max: 1` gpus
/// conflict with `source`'s `min: 2`.
fn gpu_conflict(step_index: usize, source: &str) -> String {
    let step = format!("JobTemplate -> steps[{step_index}]");
    amount_conflict(
        &step,
        "S",
        "amount.worker.gpu",
        &format!("{source} requires min 2, and {step} -> hostRequirements requires max 1"),
    )
}

/// [`gpu_conflict`] at `steps[0]` with the first attachment, `Gpu`.
fn gpu_0() -> String {
    gpu_conflict(
        0,
        "EnvironmentTemplate[0] -> environment -> hostRequirements (Environment 'Gpu')",
    )
}

/// [`gpu_conflict`] at `steps[0]` with the Job Environment `Own`.
fn own_conflict() -> String {
    gpu_conflict(
        0,
        "JobTemplate -> jobEnvironments[0] -> hostRequirements (Environment 'Own')",
    )
}

fn own_gpu_job(scope: &str, deps: &str) -> String {
    format!(
        "{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: \
         \"off\"}}]\njobEnvironments:\n- name: Own\n  activation: {scope}\n  hostRequirements:\n    \
         amounts: [{{name: amount.worker.gpu, min: 2}}]\n  variables: {{V: v}}\nsteps:\n- name: \
         S\n  hostRequirements:\n    amounts: [{{name: amount.worker.gpu, max: 1}}]\n{deps}  \
         {RUN}\n"
    )
}

/// An attachment with an unrelated literal requirement, so the Step has
/// an attached source.
fn linux_attached() -> String {
    [
        ENV_HEAD,
        "environment:\n  name: Linux\n  hostRequirements:\n    attributes: [{name: \
         attr.worker.os.family, anyOf: [linux]}]\n  variables: {V: v}\n",
    ]
    .concat()
}

// ── The RFC samples ──────────────────────────────────────────────────

#[test]
fn the_sample_job_passes_with_each_sample_environment_and_with_none() {
    // Each Step has a `required: false` entry for each of Conda and
    // Docker, so `check` warns for the four entries of whichever one is not
    // attached. With both attached, their shared exclusiveGroup decides
    // which one each Step enters (§4 item 7).
    for (envs, warned) in [
        (&[CONDA][..], 4),
        (&[DOCKER], 4),
        (&[CONDA, DOCKER], 0),
        (&[DOCKER, CONDA], 0),
    ] {
        let warnings = check_ok(VIDEO, envs);
        assert_eq!(warnings.len(), warned, "{warnings:?}");
        assert_eq!(not_found_paths(&warnings), apply(VIDEO, envs, &[]).unwrap());
    }
    let docker_warning = "steps[0] -> dependencies[1] -> environment: names \
         Environment 'Docker', which is not a jobEnvironments entry of the Job Template, and no \
         Environment Template is attached. The entry has 'required: false', so it has no effect.";
    let warnings = check(VIDEO, &[]).unwrap();
    assert_eq!(warnings.len(), 8, "{warnings:?}");
    assert_eq!(
        warnings[0],
        "steps[0] -> dependencies[0] -> environment: names Environment 'Conda', which is not a jobEnvironments entry of the Job Template, and no Environment Template \
         is attached. The entry has 'required: false', so it has no effect."
    );
    assert_eq!(warnings[1], docker_warning);
    assert_eq!(not_found_paths(&warnings), apply(VIDEO, &[], &[]).unwrap());
}

#[test]
fn the_sample_job_is_rejected_with_a_conda_environment_that_declares_none() {
    // Each Step's enabled `required: false` Conda entry supplies parameters
    // that an Environment Template without ENV_PARAMS does not declare
    // (§3.2 constraint 5): one error per entry.
    let label = "'Conda' (EnvironmentTemplate[0])";
    let expected = [
        (0, 0, "DecodeFrames", "Packages"),
        (1, 1, "SolveSfM", "Packages"),
        (2, 1, "Composite", "Channels, Packages"),
        (3, 1, "EncodeVideo", "Packages"),
    ]
    .map(|(step, dep, name, keys)| {
        none_declared(
            &format!("JobTemplate -> steps[{step}] -> dependencies[{dep}]"),
            name,
            label,
            keys,
        )
    });
    check_err_same_as_create(VIDEO, &[OLD_CONDA], &strs(&expected));
}

// ── §3.2.1 items 1–5: resolution and the attachments' names ──────────

/// §3.2.1 items 2 to 5 at `check`, as at job creation. A required entry
/// naming no Environment, an entry naming two attachments, and an
/// attachment named like a Step Environment are rejected. An entry naming X
/// refers to the Job Environment X (item 4), so item 3 never applies to two
/// attachments named X: each gets one error, item 4's, and none for the
/// ambiguous name, and a disabled entry naming X declines the Job
/// Environment, not the attachments. Two attachments of one name that no
/// entry names are accepted. An attachment shadowed by a Job Environment
/// warns when the Job Template lists `ENV_PARAMS`; without it the Job
/// Template has no entries that could reach any attachment, and the
/// submission gets no warning it did not get before the extension (RFC
/// Backward compatibility).
#[test]
fn resolution_at_check() {
    let named_x = |job_env: &str, entry: &str, activation: &str| {
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: X, {job_env}variables: {{W: w}}}}\nsteps:\n- \
             name: S\n  dependencies: [{{environment: X{entry}}}]\n  {RUN}\n"
        );
        let env = attached_env(
            "X",
            activation,
            "  envParameterDefinitions: [{name: V, type: STRING}]\n  variables: {W: w}\n",
        );
        let how = format!("Its activation is {activation}, so every Session enters it");
        let item_4 = |doc: usize| unreachable_by_name(doc, "X", "V", &how);
        rejected(&jt, &[&env, &env], &[&item_4(0), &item_4(1)])
    };
    let shadowing = |extensions: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09\n{extensions}name: J\n\
             jobEnvironments:\n- name: Conda\n  variables: {{A: a}}\n{STEP}"
        )
    };
    let declining = ("activation: BY_DEFAULT, ", ", enableIf: false");
    table(
        &[
            (
                "missing required environment",
                rejected(
                    &steps_naming("Conda", true, "{Packages: x}"),
                    &[],
                    &[&missing_entry(
                        "steps[0] -> dependencies[0] -> environment",
                        "Conda",
                        &[],
                    )],
                ),
            ),
            (
                "ambiguous name",
                rejected(
                    &steps_naming("Conda", false, "{Packages: x}"),
                    &[CONDA, CONDA],
                    &[&ambiguous(
                        "JobTemplate -> steps[0] -> dependencies[0] -> environment",
                        "Conda",
                        &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
                    )],
                ),
            ),
            (
                "attachment named like a step environment",
                rejected(
                    &format!(
                        "{PLAIN_HEAD}steps:\n- name: S\n  stepEnvironments: [{{name: E, \
                         variables: {{A: a}}}}]\n  {RUN}\n"
                    ),
                    &[&need_env()],
                    &[
                        "JobTemplate -> steps[0]:\n\tcannot supply the parameters without a \
                       default of Environment 'E' (EnvironmentTemplate[0]): Need. It has the \
                       same name as a stepEnvironments entry of this Step, so no \
                       'environment:' dependency of this Step can reach it (Template Schemas \
                       §3.2.1 item 5), and its activation is BY_DEFAULT, so it applies to this \
                       Step (§3.2 constraint 7).",
                    ],
                ),
            ),
            (
                "ambiguous attachments named like a job environment: always",
                named_x("", "", "ALWAYS"),
            ),
            (
                "ambiguous attachments named like a job environment: by default",
                named_x("", "", "BY_DEFAULT"),
            ),
            (
                "ambiguous attachments named like a declined job environment: always",
                named_x(declining.0, declining.1, "ALWAYS"),
            ),
            (
                "ambiguous attachments named like a declined job environment: by default",
                named_x(declining.0, declining.1, "BY_DEFAULT"),
            ),
            (
                "two attachments of one name that no entry names",
                case(
                    &format!("{PLAIN_HEAD}{STEP}"),
                    &[CONDA, CONDA],
                    Gives::Deferred(vec![]),
                ),
            ),
            (
                "an attachment shadowed by a job environment",
                case(
                    &shadowing("extensions: [ENV_PARAMS, EXPR]\n"),
                    &[CONDA],
                    Gives::Warns(own(&[
                        "EnvironmentTemplate[0] -> environment -> name: Environment 'Conda' has \
                         the same name as a jobEnvironments entry of the Job Template, so no \
                         'environment:' dependency of the Job Template can reach it (Template \
                         Schemas §3.2.1 item 4).",
                    ])),
                ),
            ),
            (
                "an attachment shadowed without ENV_PARAMS",
                case(&shadowing(""), &[CONDA], Gives::Warns(vec![])),
            ),
        ],
        gives,
    );
}

#[test]
fn labels_name_the_attachments() {
    let s = submission(&steps_naming("Conda", false, "{Bogus: y}"), &[CONDA], &[]);
    let err = check_labelled(&s, &["conda.yaml"]).unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[&undeclared(
            "JobTemplate -> steps[0] -> dependencies[0]",
            "S",
            "Bogus",
            "'Conda' (conda.yaml)",
            "Packages, Channels",
        )],
    );
}

// ── §3.2 constraint 5: an entry's parameters to an Environment that declares none ───

/// `ENV_HEAD`'s `Conda`, which lists `ENV_PARAMS` and declares no
/// parameters.
fn bare_conda(activation: &str) -> String {
    format!(
        "{ENV_HEAD}environment: {{name: Conda,{activation} script: {{actions: {{onEnter: \
         {{command: x}}}}}}}}\n"
    )
}

/// Constraint 5 at `check`, as at job creation, for an enabled entry that
/// supplies parameters to an attached Environment that declares none: it is
/// rejected whatever `required` says (`required` absent means `true`), with
/// one error naming the entry, the Environment and the keys, whether or
/// not the Environment Template lists `ENV_PARAMS`, and before any value is
/// checked, so a wrong-typed literal adds no error. A `required: false`
/// entry naming an Environment no one attached is still accepted with its
/// warning (§3.2.1 item 2), and a disabled entry supplies nothing, so its
/// parameters are not checked (§3.2 item 3.2).
#[test]
fn an_entrys_parameters_to_an_environment_that_declares_none() {
    let entry = "JobTemplate -> steps[0] -> dependencies[0]";
    let label = "'Conda' (EnvironmentTemplate[0])";
    let packages = none_declared(entry, "S", label, "Packages");
    let both = none_declared(entry, "S", label, "Channels, Packages");
    let optional = steps_naming("Conda", false, "{Packages: [a, b], Channels: x}");
    let required_jt = steps_naming("Conda", true, "{Packages: x}");
    let bare = bare_conda("");
    let other = OLD_CONDA.replace("name: Conda", "name: Other");
    table(
        &[
            (
                "optional, without ENV_PARAMS: rejected",
                rejected(&optional, &[OLD_CONDA], &[&both]),
            ),
            (
                "optional, with ENV_PARAMS and no definitions: rejected",
                rejected(&optional, &[&bare], &[&both]),
            ),
            (
                "required: rejected",
                rejected(&required_jt, &[OLD_CONDA], &[&packages]),
            ),
            (
                "required absent: rejected",
                rejected(
                    &required_jt.replace("    required: true\n", ""),
                    &[OLD_CONDA],
                    &[&packages],
                ),
            ),
            (
                "optional, enabled by an expression: rejected at job creation",
                case(
                    &optional.replace(
                        "    required: false\n",
                        "    required: false\n    enableIf: \"Job.Name == 'J'\"\n",
                    ),
                    &[OLD_CONDA],
                    Gives::Deferred(vec![fails(&[], own(&[&both]))]),
                ),
            ),
            (
                "optional, no such attachment: accepted",
                case(
                    &optional,
                    &[&other],
                    Gives::Warns(own(&[
                        "JobTemplate -> steps[0] -> dependencies[0] -> environment: names \
                         Environment 'Conda', which is not a jobEnvironments entry of the Job \
                         Template, and none of the attached Environment Templates \
                         (EnvironmentTemplate[0]) defines it. The entry has 'required: false', \
                         so it has no effect.",
                    ])),
                ),
            ),
            (
                "optional and disabled: unchecked",
                case(
                    &optional.replace(
                        "    required: false\n",
                        "    required: false\n    enableIf: false\n",
                    ),
                    &[OLD_CONDA],
                    Gives::Warns(vec![]),
                ),
            ),
            (
                "required and disabled: unchecked",
                case(
                    &required_jt.replace(
                        "    required: true\n",
                        "    required: true\n    enableIf: false\n",
                    ),
                    &[&bare_conda(" activation: BY_DEFAULT,")],
                    Gives::Warns(vec![]),
                ),
            ),
        ],
        gives,
    );
}

#[test]
fn an_environment_that_declares_none_rejects_an_optional_entrys_parameters_whatever_its_activation()
{
    // Constraint 5 holds whatever the attachment's `activation`.
    let jt = steps_naming("Conda", false, "{Packages: [a, b]}");
    let expected = none_declared(
        "JobTemplate -> steps[0] -> dependencies[0]",
        "S",
        "'Conda' (EnvironmentTemplate[0])",
        "Packages",
    );
    for activation in ["ALWAYS", "BY_DEFAULT", "ON_REQUEST"] {
        let env = bare_conda(&format!(" activation: {activation},"));
        check_err_same_as_create(&jt, &[&env], &[&expected]);
    }
    // Without the parameters, the Step's Sessions enter it, an `ON_REQUEST`
    // one because the entry requests it.
    let jt = jt.replace("    parameters: {Packages: [a, b]}\n", "");
    for activation in ["ALWAYS", "BY_DEFAULT", "ON_REQUEST"] {
        let env = bare_conda(&format!(" activation: {activation},"));
        assert_eq!(check_ok(&jt, &[&env]), Vec::<String>::new(), "{activation}");
        let created = create_ok(&jt, &[&env], &[]);
        assert!(
            created.environment_statuses[0]
                .optional_entries_not_found
                .is_empty(),
            "{activation}"
        );
        assert_eq!(
            created.environment_statuses[0].environments[0].status,
            EnvironmentStatus::Entered,
            "{activation}"
        );
    }
}

#[test]
fn a_job_environment_that_declares_none_rejects_an_entrys_parameters() {
    // Template validation reports constraint 5 for an enabled entry naming
    // a Job Environment, which must not have `required: false` (constraint
    // 8), and leaves a disabled one unchecked (§3.2 item 3.2).
    let jt = |required: &str, enable_if: &str| {
        format!(
            "{HEAD}jobEnvironments:\n- {{name: Plain, activation: BY_DEFAULT, variables: {{V: \
             x}}}}\nsteps:\n- name: S\n  dependencies:\n  - {{environment: \
             Plain{required}{enable_if}, parameters: {{A: x, B: y}}}}\n  {RUN}\n"
        )
    };
    let expected = none_declared("steps[0] -> dependencies[0]", "S", "'Plain'", "A, B");
    for required in ["", ", required: true"] {
        job_err(&jt(required, ""), &[&expected]);
    }
    job_err(
        &jt(", required: false", ""),
        &[
            "steps[0] -> dependencies[0] -> required:\n\tmust not be false: 'Plain' is a \
             jobEnvironments entry, which is always present.",
            &expected,
        ],
    );
    job_ok(&jt("", ", enableIf: false"));
}

#[test]
fn warnings_keep_step_and_entry_order_in_check_and_job_creation() {
    // An unreachable attachment's warning comes first, then each Step's
    // entries' warnings in Step and entry order; job creation records the
    // entries in the same order.
    let jt = [
        HEAD,
        r#"jobEnvironments:
- {name: Shadow, variables: {V: x}}
steps:
- name: S
  dependencies:
  - {environment: Missing, required: false}
  - {environment: Conda, required: false}
  - {environment: Missing3, required: false}
  script: {actions: {onRun: {command: x}}}
- name: T
  dependencies:
  - {environment: Missing2, required: false}
  script: {actions: {onRun: {command: x}}}
"#,
    ]
    .concat();
    let shadow = OLD_CONDA.replace("name: Conda", "name: Shadow");
    let envs = [OLD_CONDA, &shadow];
    let paths = |w: Vec<String>| -> Vec<String> {
        w.iter()
            .map(|w| w.split(": ").next().unwrap().to_string())
            .collect()
    };
    let checked = check_ok(&jt, &envs);
    let applied = apply(&jt, &envs, &[]).unwrap();
    assert_eq!(not_found_paths(&checked), applied);
    assert_eq!(
        paths(checked),
        [
            "EnvironmentTemplate[1] -> environment -> name",
            "JobTemplate -> steps[0] -> dependencies[0] -> environment",
            "JobTemplate -> steps[0] -> dependencies[2] -> environment",
            "JobTemplate -> steps[1] -> dependencies[0] -> environment",
        ]
    );
}

#[test]
fn every_optional_entry_of_any_step_gets_its_own_error_with_the_documents_label() {
    // Each enabled `required: false` entry is checked on its own, on any
    // Step, and the error names the attachment by its label.
    let jt = [
        HEAD,
        "steps:\n- name: S\n  ",
        RUN,
        "\n- name: T\n  dependencies:\n  - {environment: Conda, required: false, parameters: {P: \
         a}}\n  - {environment: Other, required: false, parameters: {Q: b}}\n  ",
        RUN,
        "\n",
    ]
    .concat();
    let other = OLD_CONDA.replace("name: Conda", "name: Other");
    let s = submission(&jt, &[OLD_CONDA, &other], &[]);
    let labels = ["queue/conda.yaml"];
    let expected = [
        none_declared(
            "JobTemplate -> steps[1] -> dependencies[0]",
            "T",
            "'Conda' (queue/conda.yaml)",
            "P",
        ),
        none_declared(
            "JobTemplate -> steps[1] -> dependencies[1]",
            "T",
            "'Other' (EnvironmentTemplate[1])",
            "Q",
        ),
    ];
    let expected = strs(&expected);
    let checked = check_labelled(&s, &labels).unwrap_err().to_string();
    assert_errors(&checked, "Submission", &expected);
    let created = s
        .create_with(&labels, &template_ctx(&s.jt))
        .unwrap_err()
        .to_string();
    assert_eq!(checked, created);
}

// ── §3.2 constraints 5–7 against the resolved Environment ────────────

/// §3.2 constraints 5–7 against an attached Environment at `check`, as at
/// job creation, for what `check` is certain of. The rows: an undeclared
/// key, a LIST[PATH] value written as a multi-segment format string, and a
/// Step that omits a parameter without a default are rejected. A literal of
/// the wrong type is rejected where the Environment is certainly not
/// disabled: without an `enableIf`; with the sample's `enableIf`, which
/// reads `Packages`, a literal that does not convert, so it is never
/// evaluated for the Step (Template Schemas §3.2.2 item 2); and with an
/// `enableIf` that also reads a Job Parameter. One that reads only a Job
/// Parameter is undetermined before job creation (§7.6 rule 5), so `check`
/// leaves the value to job creation, which rejects it. A requesting Step is
/// held to an `ON_REQUEST` attachment, but a Step that does not enter `Ext`
/// is not, a disabled entry naming no attachment has no effect (§3.2.1),
/// and entries with an expression `enableIf` are checked at job creation;
/// an `ALWAYS` `Ext` holds every Step. An `enableIf` such as `"false and
/// Env.Param.Y > 0"` is known to be `false` but reads `Y`, whose literal
/// `abc` does not convert, so job creation does not evaluate it and the
/// Environment is not disabled (§3.2.2 item 2): `check` reports the value,
/// as job creation does, for an attachment, where `GA` then takes the group
/// and supersedes `GB`, so only `Y` is reported, and for a grouped Job
/// Environment with no attachment of its group. And whatever an `enableIf`
/// makes of a literal path (§4.5 item 3), `check` reports the missing
/// parameter, as job creation does (§3.2 constraint 7).
#[test]
fn constraints_5_to_7_at_check() {
    let wrong_type = "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> Packages:\n\tis \
                      not a valid STRING value: invalid type: integer `7`, expected a string";
    let wrong_jt = steps_naming("Conda", false, "{Packages: 7}");
    let no_enable_if = CONDA.replace("  enableIf: \"Env.Param.Packages != ''\"\n", "");
    assert_ne!(no_enable_if, CONDA);
    let also_a_job_parameter = CONDA.replace(
        "\"Env.Param.Packages != ''\"",
        "\"Env.Param.Packages != '' and Param.CondaPackages != 'x'\"",
    );
    assert_ne!(also_a_job_parameter, CONDA);
    let only_a_job_parameter = CONDA.replace(
        "\"Env.Param.Packages != ''\"",
        "\"Param.CondaPackages != 'x'\"",
    );
    assert_ne!(only_a_job_parameter, CONDA);
    let early = [
        HEAD,
        r#"steps:
- name: Requests
  dependencies: [{environment: Ext, parameters: {Product: maya}}]
  script: {actions: {onRun: {command: x}}}
- name: Plain
  script: {actions: {onRun: {command: x}}}
- name: Disabled
  dependencies: [{environment: Missing, enableIf: false}]
  script: {actions: {onRun: {command: x}}}
- name: Deferred
  dependencies: [{environment: Ext, enableIf: "Job.Name == 'K'"}, {environment: Gone, enableIf: "false"}]
  script: {actions: {onRun: {command: x}}}
"#,
    ]
    .concat();
    let ga = format!(
        "{ENV_HEAD}environment:\n  name: GA\n  exclusiveGroup: g\n  enableIf: \"false and \
         Env.Param.Y > 0\"\n  envParameterDefinitions: [{{name: Y, type: INT}}]\n  variables: \
         {{V: x}}\n"
    );
    let gb = format!(
        "{ENV_HEAD}environment:\n  name: GB\n  exclusiveGroup: g\n  envParameterDefinitions: \
         [{{name: Z, type: INT}}]\n  variables: {{V: x}}\n"
    );
    let y_not_int = "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> Y:\n\tis not a \
                     valid INT value: Cannot parse 'abc' as integer";
    let reads_a_literal_path = [
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions:
  - {name: P, type: PATH}
  - {name: Q, type: STRING}
  enableIf: "Env.RawParam.P != 'C:/x' or Env.Param.Q == 'z'"
  variables: {D: "{{Env.Param.Q}}"}
"#,
    ]
    .concat();
    let missing_q = at(
        "JobTemplate -> steps[0]",
        &missing_attached_parameters_message(
            "S",
            "'Q' of Environment 'E' (EnvironmentTemplate[0])",
        ),
    );
    table(
        &[
            (
                "undeclared key",
                rejected(
                    &steps_naming("Conda", false, "{Packages: x, Bogus: y}"),
                    &[CONDA],
                    &[
                        "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> \
                       Bogus:\n\tStep 'S' supplies parameter 'Bogus' to Environment 'Conda' \
                       (EnvironmentTemplate[0]), which declares no such parameter. Declared: \
                       Packages, Channels.",
                    ],
                ),
            ),
            (
                "list parameter as a multi-segment format string",
                rejected(
                    &[
                        HEAD,
                        "steps:\n- name: S\n  dependencies:\n  - environment: Docker\n    \
                         parameters: {Mounts: \"/a{{ 'b' }}\"}\n  ",
                        RUN,
                        "\n",
                    ]
                    .concat(),
                    &[DOCKER],
                    &[
                        "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> \
                       Mounts:\n\ta LIST[PATH] parameter has no string form, so a format-string \
                       value for it must be a single '{{ }}' expression.",
                    ],
                ),
            ),
            (
                "parameter without a default omitted by a step",
                rejected(
                    &[
                        HEAD,
                        "steps:\n- name: Gives\n  dependencies: [{environment: E, parameters: \
                         {Need: n}}]\n  ",
                        RUN,
                        "\n- name: Omits\n  ",
                        RUN,
                        "\n",
                    ]
                    .concat(),
                    &[&need_env()],
                    &[&format!(
                        "JobTemplate -> steps[1]:\n\t{}",
                        missing_attached_parameters_message(
                            "Omits",
                            "'Need' of Environment 'E' (EnvironmentTemplate[0])"
                        )
                    )],
                ),
            ),
            (
                "wrong type: no enableIf",
                rejected(&wrong_jt, &[&no_enable_if], &[wrong_type]),
            ),
            (
                "wrong type: an enableIf reading it",
                rejected(&wrong_jt, &[CONDA], &[wrong_type]),
            ),
            (
                "wrong type: an enableIf also reading a job parameter",
                rejected(&wrong_jt, &[&also_a_job_parameter], &[wrong_type]),
            ),
            (
                "wrong type: an enableIf reading only a job parameter",
                case(
                    &wrong_jt,
                    &[&only_a_job_parameter],
                    Gives::Deferred(vec![fails(&[], own(&[wrong_type]))]),
                ),
            ),
            (
                "a requesting step and an on request attachment",
                case(
                    &requests_ext().replace(", parameters: {Product: maya}", ""),
                    &[&ext_attachment("ON_REQUEST")],
                    Gives::Checked(vec![ext_missing(0, "Requests")]),
                ),
            ),
            (
                "activation and literal enableIf: on request",
                case(
                    &early,
                    &[&ext_attachment("ON_REQUEST")],
                    Gives::Deferred(vec![]),
                ),
            ),
            (
                "activation and literal enableIf: always",
                case(
                    &early,
                    &[&ext_attachment("ALWAYS")],
                    Gives::Checked(vec![ext_missing(1, "Plain"), ext_missing(2, "Disabled")]),
                ),
            ),
            (
                "a known false enableIf reading a bad value: attachment",
                case(
                    &format!(
                        "{HEAD}steps:\n- name: A\n  dependencies:\n  - {{environment: GA, \
                         parameters: {{Y: abc}}}}\n  - {{environment: GB, parameters: {{Z: \
                         xyz}}}}\n  {RUN}\n"
                    ),
                    &[&ga, &gb],
                    Gives::Differ(own(&[y_not_int]), own(&[y_not_int])),
                ),
            ),
            (
                "a known false enableIf reading a bad value: grouped job environment",
                case(
                    &format!(
                        "{HEAD}jobEnvironments:\n- name: G1\n  exclusiveGroup: g\n  enableIf: \
                         \"false and Env.Param.Y > 0\"\n  envParameterDefinitions: [{{name: Y, \
                         type: INT}}]\n  variables: {{V: x}}\nsteps:\n- name: A\n  dependencies: \
                         [{{environment: G1, parameters: {{Y: abc}}}}]\n  {RUN}\n"
                    ),
                    &[],
                    Gives::Checked(own(&[
                        "steps[0] -> dependencies[0] -> parameters -> Y:\n\tis not a valid INT \
                         value: Cannot parse 'abc' as integer",
                    ])),
                ),
            ),
            (
                "a missing parameter whatever an enableIf on a literal path gives",
                case(
                    &steps_naming("E", true, "{P: 'C:/x'}"),
                    &[&reads_a_literal_path],
                    Gives::Differ(vec![missing_q.clone()], vec![missing_q.clone()]),
                ),
            ),
        ],
        gives,
    );
}

#[test]
fn format_string_values_are_left_to_submission() {
    // An INT parameter given a format string that will not convert to an
    // INT for these Job Parameter values: check cannot know, apply
    // rejects.
    let env = [
        ENV_HEAD,
        "environment:\n  name: E\n  envParameterDefinitions: [{name: N, type: INT, default: \
         1}]\n  variables: {N: \"{{Env.Param.N}}\"}\n",
    ]
    .concat();
    let jt = [
        HEAD,
        "parameterDefinitions: [{name: S, type: STRING, default: \"abc\"}]\nsteps:\n- name: S\n  \
         dependencies: [{environment: E, parameters: {N: \"{{Param.S}}\"}}]\n  ",
        RUN,
        "\n",
    ]
    .concat();
    assert_eq!(check_ok(&jt, &[&env]), Vec::<String>::new());
    let err = apply(&jt, &[&env], &[]).unwrap_err().to_string();
    assert_errors(
        &err,
        "Submission",
        &[
            "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tcould not be \
           resolved as a value of type INT: Cannot convert 'abc' to int: invalid digit found in \
           string\n  Param.S\n  ~~~~~~^",
        ],
    );
    // With a value that parses, apply accepts it too.
    assert!(apply(&jt, &[&env], &[("S", "5")]).is_ok());
}

#[test]
fn check_environment_templates_checks_a_grouped_environment_whose_enable_if_reads_an_unconvertible_literal(
) {
    // G1 is grouped, so template validation does not check its values
    // (an attachment of its group could supersede it). Its enableIf reads
    // N, whose literal "abc" does not convert, so it is certainly not
    // evaluated, and with no attachment of its group it is entered: the
    // value is an error for `check_environment_templates` and job creation
    // (§3.2.2 item 2).
    let jt_src = format!(
        "{HEAD}jobEnvironments:\n- name: G1\n  exclusiveGroup: G\n  enableIf: \"Env.Param.N > \
         0\"\n  envParameterDefinitions: [{{name: N, type: INT}}]\n  variables: {{V: \
         x}}\nsteps:\n- name: A\n  dependencies: [{{environment: G1, parameters: {{N: abc}}}}]\n  \
         {RUN}\n"
    );
    let not_int = "steps[0] -> dependencies[0] -> parameters -> N:\n\tis not a valid INT value: \
                   Cannot parse 'abc' as integer";
    check_err(&jt_src, &[], "JobTemplate", &[not_int]);
    // With a literal that converts, nothing is certain before job
    // creation.
    check_ok(&jt_src.replace("N: abc", "N: '3'"), &[]);
}

/// What `check` counts as entered for the single-layer rule and host
/// requirements, as job creation does. The attached `A` (`ON_REQUEST`, group
/// `G`) has an `enableIf` known to be `false` that reads `N`, and the Step
/// supplies the literal `abc`, which does not convert, so job creation does
/// not evaluate it (§3.2.2 item 2): `A` takes the group and supersedes the
/// Job Environment `JG` (§4 item 7), and `check` must not count `JG` as
/// entered, so both report only the value. The same holds when the
/// `enableIf` reads a parameter without a `default` that the Step does not
/// supply, where the attached `A` (`BY_DEFAULT`) takes `G` and only
/// constraint 7 is reported. A disabled entry naming two `ALWAYS`
/// attachments refers to each (§3.2.1 item 3), and is an error for each
/// (§3.2 item 3.2), which stops the Step, so `check`, like job creation,
/// does not combine their host requirements. An attachment whose `enableIf` is known to
/// be `false` but reads a value that is missing or does not convert is not
/// evaluated, so it is entered, but job creation skips its requirements,
/// which it combines only once the value is fixed, when the `enableIf`
/// disables it: `check` does not combine them either. An enabled entry
/// naming an Environment two attachments define is an error (§3.2.1 item
/// 3) and requests neither, so `check` counts neither.
#[test]
fn what_check_counts_as_entered() {
    let superseding = format!(
        "{ENV_HEAD}environment:\n  name: A\n  activation: ON_REQUEST\n  exclusiveGroup: G\n  \
         enableIf: \"Env.Param.N > 5 and false\"\n  envParameterDefinitions: [{{name: N, type: \
         INT}}]\n  variables: {{V: x}}\n"
    );
    let n_not_int = "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tis not a \
                     valid INT value: Cannot parse 'abc' as integer";
    let step = "steps:\n- name: S\n  dependencies: [{environment: A, parameters: {N: abc}}]\n";
    let os = "attributes: [{name: attr.worker.os.family, anyOf: [";
    let missing_n = at(
        "JobTemplate -> steps[0]",
        &missing_attached_parameters_message(
            "S",
            "'N' of Environment 'A' (EnvironmentTemplate[0])",
        ),
    );
    let always_linux = format!(
        "{ENV_HEAD}environment:\n  name: C\n  activation: ALWAYS\n  envParameterDefinitions: \
         [{{name: P, type: INT, default: 1}}]\n  hostRequirements: {{attributes: [{{name: \
         attr.worker.os.family, anyOf: [linux]}}]}}\n  variables: {{V: x}}\n"
    );
    let entry = "JobTemplate -> steps[0] -> dependencies[0] -> enableIf";
    let declines = [
        always_disabled(entry, "S", "'C' (EnvironmentTemplate[0])"),
        always_disabled(entry, "S", "'C' (EnvironmentTemplate[1])"),
    ];
    let not_evaluated = format!(
        "{ENV_HEAD}environment:\n  name: A\n  activation: ON_REQUEST\n  enableIf: \"Env.Param.N \
         > 5 and false\"\n  envParameterDefinitions: [{{name: N, type: INT}}]\n  hostRequirements: \
         {{attributes: [{{name: attr.worker.os.family, anyOf: [linux]}}]}}\n  variables: {{V: x}}\n"
    );
    let requests_a = |params: &str| {
        format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: A{params}}}]\n  \
             hostRequirements: {{attributes: [{{name: attr.worker.os.family, anyOf: [windows]}}]}}\n  \
             {RUN}\n"
        )
    };
    let on_request_linux = format!(
        "{ENV_HEAD}environment:\n  name: C\n  activation: ON_REQUEST\n  hostRequirements: \
         {{attributes: [{{name: attr.worker.os.family, anyOf: [linux]}}]}}\n  variables: {{V: x}}\n"
    );
    let windows =
        "  hostRequirements: {attributes: [{name: attr.worker.os.family, anyOf: [windows]}]}\n";
    let ambiguous_c = ambiguous(
        "JobTemplate -> steps[0] -> dependencies[0] -> environment",
        "C",
        &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
    );
    let wrapping = wrapping_attached("C", "ON_REQUEST");
    table(
        &[
            (
                "superseded by an enableIf not evaluated: wrap layers",
                rejected(
                    &format!(
                        "{WRAP_HEAD}jobEnvironments:\n- name: JG\n  exclusiveGroup: G\n  \
                         {WRAP}\n{step}  stepEnvironments:\n  - name: SW\n    {WRAP}\n  {RUN}\n"
                    ),
                    &[&superseding],
                    &[n_not_int],
                ),
            ),
            (
                "superseded by an enableIf not evaluated: host requirements",
                rejected(
                    &format!(
                        "{HEAD}jobEnvironments:\n- name: JG\n  exclusiveGroup: G\n  \
                         hostRequirements: {{{os}linux]}}]}}\n  variables: {{V: x}}\n{step}  \
                         hostRequirements: {{{os}windows]}}]}}\n  {RUN}\n"
                    ),
                    &[&superseding],
                    &[n_not_int],
                ),
            ),
            (
                "superseded by an enableIf reading a missing value",
                rejected(
                    &format!(
                        "{WRAP_HEAD}jobEnvironments:\n- name: JG\n  exclusiveGroup: G\n  \
                         {WRAP}\nsteps:\n- name: S\n  stepEnvironments:\n  - name: SW\n    \
                         {WRAP}\n  {RUN}\n"
                    ),
                    &[&format!(
                        "{ENV_HEAD}environment:\n  name: A\n  exclusiveGroup: G\n  enableIf: \
                         \"Env.Param.N > 5 and false\"\n  envParameterDefinitions: [{{name: N, \
                         type: INT}}]\n  variables: {{V: x}}\n"
                    )],
                    &[&missing_n],
                ),
            ),
            (
                "always attachments a disabled entry names ambiguously",
                case(
                    &format!(
                        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: C, enableIf: \
                         false}}]\n  hostRequirements: {{attributes: [{{name: \
                         attr.worker.os.family, anyOf: [windows]}}]}}\n  {RUN}\n"
                    ),
                    &[&always_linux, &always_linux],
                    Gives::Same(own(&[&declines[0], &declines[1]])),
                ),
            ),
            (
                "entered because its enableIf is not evaluated: a bad value",
                rejected(
                    &requests_a(", parameters: {N: abc}"),
                    &[&not_evaluated],
                    &[
                        "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> N:\n\tis not \
                         a valid INT value: Cannot parse 'abc' as integer",
                    ],
                ),
            ),
            (
                "entered because its enableIf is not evaluated: a missing value",
                rejected(&requests_a(""), &[&not_evaluated], &[&missing_n]),
            ),
            (
                "attachments an enabled entry names ambiguously: wrap layers",
                rejected(
                    &format!(
                        "{WRAP_HEAD}steps:\n- name: S\n  dependencies: [{{environment: C}}]\n  \
                         {RUN}\n"
                    ),
                    &[&wrapping, &wrapping],
                    &[&ambiguous_c],
                ),
            ),
            (
                "attachments an enabled entry names ambiguously: host requirements",
                rejected(
                    &format!(
                        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: \
                         C}}]\n{windows}  {RUN}\n"
                    ),
                    &[&on_request_linux, &on_request_linux],
                    &[&ambiguous_c],
                ),
            ),
        ],
        gives,
    );
}

// ── §3.2 item 3.2: a disabled entry ──────────────────────────────────

// A disabled entry for a `BY_DEFAULT` attachment declines it (§3.2 item
// 3.2), so most rows below use an `ALWAYS` one: the entry is an error,
// which stops the Step (§7.4.1 step 4). The "declines" rows cover the
// `BY_DEFAULT` case.

/// §3.2 item 3.2 at `check` and job creation. A literal `false` and a
/// constant expression that is `false` (known before the Job is created,
/// §7.6 rule 5) disable an entry for an `ALWAYS` attachment: `check` and
/// job creation both give the §3.2 item 3.2 error and stop the Step after
/// it, of §7.4.1 step 4, so constraint 7 is not reported. `check`
/// cannot tell whether an entry with an expression `enableIf` is enabled,
/// and job creation names it when it is disabled. The disabled entry's name
/// resolves to a `BY_DEFAULT` attachment, which the Step then declines, so
/// constraint 7 does not apply to it (§3.2.1). A second Step's disabled
/// entry stops that Step, and the expression form, decided at job
/// creation, names the second Step, which job creation then stops after
/// §7.4.1 step 4.
#[test]
fn a_disabled_entry_at_check_and_job_creation() {
    let always = required_attached_always();
    let by_default = required_attached();
    let expression = entry_with_enable_if(r#""Param.Mode == 'on'""#);
    let first = format!(
        "steps:\n- name: First\n  dependencies: [{{environment: Conda, parameters: {{Packages: \
         y}}}}]\n  {RUN}\n- name: S\n"
    );
    let second_step =
        |enable_if: &str| entry_with_enable_if(enable_if).replace("steps:\n- name: S\n", &first);
    let disabled_always = |enable_if: &str| {
        case(
            &entry_with_enable_if(enable_if),
            &[&always],
            Gives::Same(vec![conda_disabled(0)]),
        )
    };
    table(
        &[
            ("literal false", disabled_always("false")),
            ("constant expression", disabled_always(r#""false""#)),
            (
                "an expression, decided at job creation",
                case(
                    &expression,
                    &[&always],
                    Gives::Deferred(vec![
                        succeeds(&[]),
                        fails(&[("Mode", "off")], vec![conda_disabled(0)]),
                    ]),
                ),
            ),
            (
                "declines a by default attachment: literal false",
                case(
                    &entry_with_enable_if("false"),
                    &[&by_default],
                    Gives::Deferred(vec![succeeds(&[])]),
                ),
            ),
            (
                "declines a by default attachment: expression",
                case(
                    &expression,
                    &[&by_default],
                    Gives::Deferred(vec![succeeds(&[("Mode", "off")])]),
                ),
            ),
            (
                "a second step's literal false entry",
                case(
                    &second_step("false"),
                    &[&always],
                    Gives::Same(vec![conda_disabled(1)]),
                ),
            ),
            (
                "a second step's expression entry",
                case(
                    &second_step(r#""Param.Mode == 'on'""#),
                    &[&always],
                    Gives::Created(vec![fails(&[("Mode", "off")], vec![conda_disabled(1)])]),
                ),
            ),
        ],
        gives,
    );
}

// ── §4.5 item 3: PATH values of any form ─────────────────────────────

/// §4.5 item 3: values of any form are used as given, pass
/// `check_environment_templates` and job creation, and are stored
/// unchanged. The rows: an attachment's literal `default` a Step takes, its
/// literal `default` no Step takes, and a Step's literal entry value, of
/// any form, relative ones included, as a PATH value and as LIST[PATH]
/// elements; a Job Environment's literal `default`s and a Step's relative
/// literal value for it when Environment Templates are attached
/// (`check_environment_templates` does not examine Job Environment
/// `default`s; `specs/cli/check.md`); an attachment's empty value and URI as
/// a literal `default`, a format-string `default`, a Step's literal entry
/// value and a Step's format-string entry value; an attachment's empty, URI
/// and relative results of a multi-segment or single-expression `default`
/// or entry value; and an attachment's `default`s written with a backslash,
/// as a literal PATH, a single-expression LIST[PATH] and a multi-segment
/// PATH.
///
/// Rules 1 and 2 at the attached sites: a single expression's string or
/// `list[string]` result is the text as written (a non-POSIX conversion
/// would turn `/` into `\`); literal LIST[PATH] elements of any form are
/// used as given; and the path operations inside a multi-segment value
/// have POSIX semantics. Each holds for an attached `default` and for a
/// Step's entry value, which resolves in the Step's template scope.
///
/// `check_environment_templates` decides an attached Environment's
/// `enableIf` from the literal values a Step supplies, of any form: with
/// each value read as given the `enableIf` is `false`, so the Environment
/// is disabled, as at job creation. The Step still supplies `Q`: the
/// Environment applies to it, so constraint 7 holds it to `Q` whatever its
/// `enableIf` is (Template Schemas §3.2 constraint 7).
#[test]
fn path_values_of_any_form_are_used_as_given() {
    let any_form = [
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions:
  - {name: Taken, type: PATH, default: 'C:tools'}
  - {name: Unused, type: PATH, default: 'rel\share'}
  - {name: Supplied, type: PATH}
  - {name: List, type: "LIST[PATH]", default: ['C:\x', 'y', '\\srv\s', '\z']}
  - {name: SuppliedList, type: "LIST[PATH]"}
  variables: {D: "{{Env.Param.Taken}}"}
"#,
    ]
    .concat();
    let job_environment = [
        HEAD,
        r#"jobEnvironments:
- name: J
  envParameterDefinitions:
  - {name: Taken, type: PATH, default: 'tools\bin'}
  - {name: Unused, type: PATH, default: '/opt/u'}
  variables: {V: v}
steps:
- name: S
  dependencies: [{environment: J, parameters: {Unused: 'rel'}}]
  script: {actions: {onRun: {command: x}}}
"#,
    ]
    .concat();
    let empty_and_uri = [
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions:
  - {name: LitEmpty, type: PATH, default: ''}
  - {name: LitUri, type: PATH, default: 's3://b/lit'}
  - {name: FsEmpty, type: PATH, default: "{{ '' }}"}
  - {name: FsUri, type: PATH, default: "{{ 's3://b/fs' }}"}
  - {name: EntryEmpty, type: PATH}
  - {name: EntryUri, type: PATH}
  - {name: EntryFs, type: "LIST[PATH]"}
  variables: {D: "{{Env.Param.LitEmpty}}"}
"#,
    ]
    .concat();
    let format_strings = [
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions:
  - {name: ME, type: PATH, default: "{{ '' }}{{ '' }}"}
  - {name: MU, type: PATH, default: "s3://b/{{ 'k' }}"}
  - {name: MR, type: PATH, default: "rel/{{ 'k' }}"}
  - {name: OL, type: "LIST[PATH]", default: "{{ ['', 's3://b/x', 'rel/y'] }}"}
  - {name: EOE, type: PATH}
  - {name: EOU, type: PATH}
  - {name: EME, type: PATH}
  - {name: EMU, type: PATH}
  variables: {D: "{{Env.Param.ME}}"}
"#,
    ]
    .concat();
    let backslash = [
        ENV_HEAD,
        r#"parameterDefinitions: [{name: W, type: STRING, default: 'C:\y'}]
environment:
  name: E
  envParameterDefinitions:
  - {name: P, type: PATH, default: 'C:\x'}
  - {name: L, type: "LIST[PATH]", default: "{{ [Param.W] }}"}
  - {name: M, type: PATH, default: '{{Param.W}}\z'}
  variables: {D: "{{Env.Param.P}}"}
"#,
    ]
    .concat();
    let text_as_written = [
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions:
  - {name: DefP, type: PATH, default: "{{ '/d/p' }}"}
  - {name: DefL, type: "LIST[PATH]", default: "{{ ['/d/l', 'C:/x'] }}"}
  - {name: DefLit, type: "LIST[PATH]", default: ['', 's3://b/d', 'rel/d']}
  - {name: DefMulti, type: PATH, default: "{{ path('C:/d') / 'e' }}/f"}
  - {name: EntP, type: PATH}
  - {name: EntL, type: "LIST[PATH]"}
  - {name: EntLit, type: "LIST[PATH]"}
  - {name: EntMulti, type: PATH}
  variables: {D: "{{Env.Param.DefP}}"}
"#,
    ]
    .concat();
    // The Job Template, the attachment, and each Step's effective values.
    type Row = (String, String, Vec<Vec<String>>);
    let mut rows: Vec<(String, Row)> = vec![
            (
                "job environment with an attachment".to_string(),
                (
                    job_environment,
                    "specificationVersion: environment-2023-09\nenvironment:\n  name: A\n  \
                     variables: {V: v}\n"
                        .to_string(),
                    vec![vec![r"JobTemplate/J: Taken=path:tools\bin, Unused=path:rel".to_string()]],
                ),
            ),
            (
                "attachment's empty and URI values at every site".to_string(),
                (
                    steps_naming(
                        "E",
                        true,
                        r#"{EntryEmpty: '', EntryUri: 's3://b/entry', EntryFs: "{{ ['', 's3://b/l'] }}"}"#,
                    ),
                    empty_and_uri,
                    vec![vec![r#"EnvironmentTemplate[0]/E: EntryEmpty=path:, EntryFs=list[path]:["","s3://b/l"], EntryUri=path:s3://b/entry, FsEmpty=path:, FsUri=path:s3://b/fs, LitEmpty=path:, LitUri=path:s3://b/lit"#.to_string()]],
                ),
            ),
            (
                "attachment's format-string values of any form".to_string(),
                (
                    steps_naming(
                        "E",
                        true,
                        r#"{EOE: "{{ '' }}", EOU: "{{ 's3://b/e' }}", EME: "{{ '' }}{{ '' }}", EMU: "s3://b/{{ 'm' }}"}"#,
                    ),
                    format_strings,
                    vec![vec![r#"EnvironmentTemplate[0]/E: EME=path:, EMU=path:s3://b/m, EOE=path:, EOU=path:s3://b/e, ME=path:, MR=path:rel/k, MU=path:s3://b/k, OL=list[path]:["","s3://b/x","rel/y"]"#.to_string()]],
                ),
            ),
            (
                "attachment's defaults written with a backslash".to_string(),
                (
                    format!(
                        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: E}}]\n  {RUN}\n"
                    ),
                    backslash,
                    vec![vec![r#"EnvironmentTemplate[0]/E: L=list[path]:["C:\\y"], M=path:C:\y\z, P=path:C:\x"#.to_string()]],
                ),
            ),
    ];
    for (unused, supplied) in [("/opt/u", r"C:\x"), ("u/v", r"\x"), ("D:u", "./x")] {
        let jt = steps_naming(
            "E",
            true,
            &format!(
                "{{Unused: '{unused}', Supplied: '{supplied}', SuppliedList: ['{supplied}', '{unused}']}}"
            ),
        );
        let json = |s: &str| serde_json::to_string(s).unwrap();
        rows.push((
            format!("an attachment's paths of any form: {unused}, {supplied}"),
            (jt, any_form.clone(), vec![vec![format!(
                r#"EnvironmentTemplate[0]/E: List=list[path]:["C:\\x","y","\\\\srv\\s","\\z"], Supplied=path:{supplied}, SuppliedList=list[path]:[{},{}], Taken=path:C:tools, Unused=path:{unused}"#,
                json(supplied),
                json(unused)
            )]]),
        ));
    }
    for dir in ["/r/dir", r"C:\x", "C:/y", r"\\server\share"] {
        let jt = format!(
            r#"{HEAD}parameterDefinitions: [{{name: Dir, type: STRING, default: '{dir}'}}]
steps:
- name: S
  dependencies:
  - environment: E
    parameters:
      EntP: "{{{{ Param.Dir }}}}"
      EntL: "{{{{ [Param.Dir, 'rel/l'] }}}}"
      EntLit: ['', 's3://b/e', 'rel/e']
      EntMulti: "{{{{ path('C:/a') / 'b' }}}}/x"
  {RUN}
"#
        );
        let json = serde_json::to_string(dir).unwrap();
        rows.push((
            format!("an attachment's text as written: {dir}"),
            (jt, text_as_written.clone(), vec![vec![format!(
                r#"EnvironmentTemplate[0]/E: DefL=list[path]:["/d/l","C:/x"], DefLit=list[path]:["","s3://b/d","rel/d"], DefMulti=path:C:/d/e/f, DefP=path:/d/p, EntL=list[path]:[{json},"rel/l"], EntLit=list[path]:["","s3://b/e","rel/e"], EntMulti=path:C:/a/b/x, EntP=path:{dir}"#
            )]]),
        ));
    }
    for value in ["''", "'s3://b/k'", "'rel/x'", "'C:/x'"] {
        let env = format!(
            r#"{ENV_HEAD}environment:
  name: E
  envParameterDefinitions:
  - {{name: P, type: PATH}}
  - {{name: L, type: "LIST[PATH]"}}
  - {{name: Q, type: STRING}}
  enableIf: "Env.RawParam.P != {value} or Env.RawParam.L != [{value}]"
  variables: {{D: "{{{{Env.Param.Q}}}}"}}
"#
        );
        let jt = steps_naming("E", true, &format!("{{P: {value}, L: [{value}], Q: q}}"));
        rows.push((
            format!("an enableIf reading a literal path: {value}"),
            (jt, env, vec![vec![]]),
        ));
    }
    let rows: Vec<(&str, &Row)> = rows
        .iter()
        .map(|(name, row)| (name.as_str(), row))
        .collect();
    table(&rows, |row| {
        let (jt, env, expected) = *row;
        assert_eq!(check_ok_and_apply_ok(jt, &[env]), *expected);
    });
}

// ── RFC 0008: one wrap layer over the Environments a Step certainly enters ───

/// RFC 0008 at `check`, as at job creation, over the Environments a Step
/// certainly enters. A second wrap layer, an attached `ALWAYS` or a
/// requested `ON_REQUEST` wrapper beside the Job's own, or beside a
/// wrapping Step Environment, at the first or a later Step, is rejected,
/// and its error comes before the Step's host requirements conflict. An
/// attached `ON_REQUEST` wrapper that no entry requests is never entered,
/// and one requested by an entry whose `enableIf` is an expression is
/// decided at job creation, which rejects it when the entry is enabled; the
/// same holds for an `ON_REQUEST` Job Environment beside an attached
/// `ALWAYS` wrapper, which is a layer when an entry without an `enableIf`
/// requests it. A Job or Step Environment without wrap hooks is not a
/// layer. A Step stopped by a step 2–4 error is not counted: with two
/// attached `ALWAYS` wrappers, the error names only the Step that is not
/// stopped.
#[test]
fn the_single_layer_rule_at_check() {
    let own = docker_and(0, "'Own'");
    let always = wrapping_attached("Docker", "ALWAYS");
    let on_request = wrapping_attached("Docker", "ON_REQUEST");
    let inner_step = wrapping_job("")
        .replace(
            "jobEnvironments:\n- name: Own\n",
            "jobEnvironments:\n- name: Own\n  activation: ON_REQUEST\n",
        )
        .replace(
            "- name: S\n",
            &format!("- name: S\n  stepEnvironments:\n  - name: Inner\n    {WRAP}\n"),
        );
    let second_step = wrapping_job("").replace(
        "steps:\n- name: S\n",
        &format!("steps:\n- name: First\n  {RUN}\n- name: S\n  dependencies: [{{environment: Docker}}]\n"),
    );
    let host_att = wrapping_attached("W", "ON_REQUEST").replace(
        "  activation: ON_REQUEST\n",
        "  activation: ON_REQUEST\n  hostRequirements:\n    \
         attributes: [{name: attr.worker.os.family, anyOf: [linux]}]\n",
    );
    let host_src = wrapping_job("  dependencies: [{environment: W}]\n").replace(
        &format!("  {RUN}\n"),
        &format!(
            "  hostRequirements:\n    attributes: [{{name: attr.worker.os.family, anyOf: \
             [windows]}}]\n  {RUN}\n"
        ),
    );
    let mode_on =
        "  dependencies:\n  - environment: Docker\n    enableIf: \"Param.Mode == 'on'\"\n";
    let own_on_request = |deps: &str| {
        wrapping_job(deps).replace("- name: Own\n", "- name: Own\n  activation: ON_REQUEST\n")
    };
    let job_env = wrapping_job("").replace(
        &format!("- name: Own\n  {WRAP}\n"),
        "- name: Plain\n  variables: {A: b}\n",
    );
    assert!(job_env.contains("- name: Plain\n"), "{job_env}");
    let step_env = wrapping_job("")
        .replace(
            "jobEnvironments:\n- name: Own\n",
            "jobEnvironments:\n- name: Own\n  activation: ON_REQUEST\n",
        )
        .replace(
            "- name: S\n",
            "- name: S\n  stepEnvironments:\n  - name: Plain\n    variables: {P: p}\n",
        );
    let first_stopped = format!(
        "{WRAP_HEAD}steps:\n- name: S1\n  dependencies: [{{environment: Nope}}]\n  {RUN}\n\
         - name: S2\n  {RUN}\n"
    );
    table(
        &[
            (
                "attached ALWAYS wrapper",
                rejected(&wrapping_job(""), &[&always], &[&own]),
            ),
            (
                "a stopped Step is not counted",
                rejected(
                    &first_stopped,
                    &[
                        &wrapping_attached("W1", "ALWAYS"),
                        &wrapping_attached("W2", "ALWAYS"),
                    ],
                    &[
                        &missing_entry(
                            "JobTemplate -> steps[0] -> dependencies[0] -> environment",
                            "Nope",
                            &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
                        ),
                        &two_wrap_layers(
                            "JobTemplate -> steps[1]",
                            &["'W1' (EnvironmentTemplate[0])", "'W2' (EnvironmentTemplate[1])"],
                        ),
                    ],
                ),
            ),
            (
                "requested ON_REQUEST attached wrapper",
                rejected(
                    &wrapping_job("  dependencies: [{environment: Docker}]\n"),
                    &[&on_request],
                    &[&own],
                ),
            ),
            (
                "wrapping step environment",
                rejected(
                    &inner_step,
                    &[&always],
                    &[&docker_and(0, "'Inner' (stepEnvironments)")],
                ),
            ),
            (
                "second step's own entries",
                rejected(&second_step, &[&on_request], &[&docker_and(1, "'Own'")]),
            ),
            (
                "the wrap layer error before the host requirements conflict",
                rejected(
                    &host_src,
                    &[&host_att],
                    &[
                        &two_wrap_layers(
                            "JobTemplate -> steps[0]",
                            &["'W' (EnvironmentTemplate[0])", "'Own'"],
                        ),
                        &attribute_conflict(
                            "JobTemplate -> steps[0]",
                            "S",
                            "attr.worker.os.family",
                            "JobTemplate -> steps[0] -> hostRequirements and EnvironmentTemplate[0] -> \
                             environment -> hostRequirements (Environment 'W')",
                        ),
                    ],
                ),
            ),
            (
                "an unrequested attached wrapper",
                case(
                    &wrapping_job(""),
                    &[&on_request],
                    Gives::Deferred(vec![succeeds(&[])]),
                ),
            ),
            (
                "an attached wrapper requested by an expression",
                case(
                    &wrapping_job(mode_on),
                    &[&on_request],
                    Gives::Deferred(vec![succeeds(&[]), fails(&[("Mode", "on")], vec![own.clone()])]),
                ),
            ),
            (
                "an unrequested on request job environment",
                case(&own_on_request(""), &[&always], Gives::Deferred(vec![])),
            ),
            (
                "an on request job environment requested",
                rejected(
                    &own_on_request("  dependencies: [{environment: Own}]\n"),
                    &[&always],
                    &[&own],
                ),
            ),
            (
                "an on request job environment requested by an expression",
                case(
                    &own_on_request(
                        "  dependencies:\n  - environment: Own\n    enableIf: \"Param.Mode == 'on'\"\n",
                    ),
                    &[&always],
                    Gives::Deferred(vec![succeeds(&[]), fails(&[("Mode", "on")], vec![own.clone()])]),
                ),
            ),
            (
                "a job environment without wrap hooks",
                case(&job_env, &[&always], Gives::Deferred(vec![succeeds(&[])])),
            ),
            (
                "a step environment without wrap hooks",
                case(&step_env, &[&always], Gives::Deferred(vec![succeeds(&[])])),
            ),
        ],
        gives,
    );
}

// ── §3.3.3: the literal host requirements combined ───────────────────

/// §3.3.3 at `check`: the literal requirements of the sources a Step
/// certainly enters are combined, and a conflict is rejected as by job
/// creation. A requirement that reads a value, the Environment's or the
/// Step's, is left to job creation, and the literal sources alone show no
/// conflict. The rows reject: the literal requirements of a partly literal
/// source; none from an attachment with parameters that an ambiguous entry
/// names (job creation computes no values for it, so it skips its
/// requirements, and `check` reports only the ambiguity); those of a second
/// attachment and a second Job Environment, each with its own path; a
/// second Step's, at that Step; and the literal requirements beside a
/// non-literal name or value, a list that mixes a literal and a
/// non-literal item, or an `anyOf` or `allOf` written as one expression
/// (`ENV_PARAMS`, §3.3.2), which are never literal and so are left out like
/// the others. Compatible requirements pass. An Environment a Step does not
/// enter contributes nothing, nor does one a literal-false entry does not
/// request; requested, it conflicts. A Job Environment's requirements
/// combine when the Step enters it: `ALWAYS`, or `ON_REQUEST` and requested
/// by an entry without an `enableIf`; with an expression `enableIf` they are
/// left to job creation. An enabled entry that names an attachment without
/// parameters ambiguously stops the Step (§7.4.1 step 3), so `check`, like
/// job creation, reports the ambiguity alone. A Step's Sessions enter an `ALWAYS`
/// attachment whatever the entry's `enableIf` decides, so its literal
/// requirements conflict either way; a `BY_DEFAULT` one is declined where
/// the entry is disabled (§3.2 item 3.2), so whether the Step enters it is
/// known only at job creation, and declined, it adds no requirements.
#[test]
fn literal_host_requirements_at_check() {
    let max_1 = gpu_job("    amounts: [{name: amount.worker.gpu, max: 1}]\n");
    let requests_gpu = |jt: &str| {
        jt.replace(
            "  hostRequirements:\n",
            "  dependencies: [{environment: Gpu}]\n  hostRequirements:\n",
        )
    };
    let job_environments = [
        HEAD,
        r#"jobEnvironments:
- name: First
  variables: {V: v}
- name: Own
  hostRequirements:
    attributes: [{name: attr.worker.os.family, anyOf: [windows]}]
  variables: {V: v}
steps:
- name: S
  hostRequirements:
    amounts: [{name: amount.worker.gpu, max: 1}]
  script: {actions: {onRun: {command: x}}}
"#,
    ]
    .concat();
    let second_step = max_1.replace(
        "steps:\n- name: S\n",
        &format!(
            "steps:\n- name: First\n  {RUN}\n- name: S\n  dependencies: [{{environment: Gpu}}]\n"
        ),
    );
    let gpu_on_request =
        gpu_attached("2").replace("  name: Gpu\n", "  name: Gpu\n  activation: ON_REQUEST\n");
    let non_literal = |amount: &str, attribute: &str| {
        rejected(
            &max_1,
            &[&gpu_attached_with(amount, attribute)],
            &[&gpu_0()],
        )
    };
    let linux = linux_attached();
    let own_on_request = |deps: &str| own_gpu_job("ON_REQUEST", deps);
    let without_parameters = gpu_attached("2").replace(
        "  envParameterDefinitions: [{name: N, type: INT, default: 2}]\n",
        "",
    );
    let ambiguous_gpu = ambiguous(
        "JobTemplate -> steps[0] -> dependencies[0] -> environment",
        "Gpu",
        &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
    );
    let by_expression = max_1
        .replace(
            "name: J\n",
            "name: J\nparameterDefinitions: [{name: Mode, type: STRING, default: \"on\"}]\n",
        )
        .replace(
            "  hostRequirements:\n",
            "  dependencies:\n  - environment: Gpu\n    enableIf: \"Param.Mode == 'on'\"\n  \
             hostRequirements:\n",
        );
    table(
        &[
            (
                "a non-literal environment requirement",
                case(
                    &max_1,
                    &[&gpu_attached("{{ Env.Param.N }}")],
                    Gives::Deferred(vec![fails(&[], vec![gpu_0()])]),
                ),
            ),
            (
                "a non-literal step requirement",
                case(
                    &gpu_job("    amounts: [{name: amount.worker.gpu, max: \"{{ 1 }}\"}]\n"),
                    &[&gpu_attached("2")],
                    Gives::Deferred(vec![]),
                ),
            ),
            (
                "partly literal source",
                rejected(
                    &gpu_job("    attributes: [{name: attr.worker.os.family, anyOf: [windows]}]\n"),
                    &[&gpu_attached("{{ Env.Param.N }}")],
                    &[&attribute_conflict(
                        "JobTemplate -> steps[0]",
                        "S",
                        "attr.worker.os.family",
                        "JobTemplate -> steps[0] -> hostRequirements and EnvironmentTemplate[0] \
                         -> environment -> hostRequirements (Environment 'Gpu')",
                    )],
                ),
            ),
            (
                "ambiguous attachment with parameters",
                rejected(
                    &requests_gpu(&max_1),
                    &[&gpu_attached("2"), &gpu_attached("2")],
                    &[&ambiguous_gpu],
                ),
            ),
            (
                "second attachment and job environment",
                rejected(
                    &job_environments,
                    &[&linux, &gpu_attached("2")],
                    &[
                        &gpu_conflict(
                            0,
                            "EnvironmentTemplate[1] -> environment -> hostRequirements \
                             (Environment 'Gpu')",
                        ),
                        &attribute_conflict(
                            "JobTemplate -> steps[0]",
                            "S",
                            "attr.worker.os.family",
                            "EnvironmentTemplate[0] -> environment -> hostRequirements \
                             (Environment 'Linux'), EnvironmentTemplate[1] -> environment -> \
                             hostRequirements (Environment 'Gpu'), JobTemplate -> \
                             jobEnvironments[1] -> hostRequirements (Environment 'Own')",
                        ),
                    ],
                ),
            ),
            (
                "second step's conflict",
                rejected(
                    &second_step,
                    &[&gpu_on_request],
                    &[&gpu_conflict(
                        1,
                        "EnvironmentTemplate[0] -> environment -> hostRequirements (Environment \
                         'Gpu')",
                    )],
                ),
            ),
            (
                "beside a non-literal amount name",
                non_literal(
                    "    - {name: \"amount.custom.c{{ Env.Param.N }}\", min: 1}\n",
                    "",
                ),
            ),
            (
                "beside a non-literal attribute name",
                non_literal(
                    "",
                    "    - {name: \"attr.custom.c{{ Env.Param.N }}\", anyOf: [x]}\n",
                ),
            ),
            (
                "beside a non-literal anyOf value",
                non_literal(
                    "",
                    "    - {name: attr.custom.a, anyOf: [\"v{{ Env.Param.N }}\"]}\n",
                ),
            ),
            (
                "beside a non-literal allOf value",
                non_literal(
                    "",
                    "    - {name: attr.custom.b, allOf: [\"v{{ Env.Param.N }}\"]}\n",
                ),
            ),
            (
                "beside a list mixing a literal and a non-literal item",
                non_literal(
                    "",
                    "    - {name: attr.custom.m, anyOf: [x, \"v{{ Env.Param.N }}\"]}\n",
                ),
            ),
            (
                "beside an anyOf written as one expression",
                non_literal(
                    "",
                    "    - {name: attr.custom.e, anyOf: \"{{ [Env.Param.N > 0] }}\"}\n",
                ),
            ),
            (
                "beside an allOf written as one expression",
                non_literal(
                    "",
                    "    - {name: attr.custom.f, allOf: \"{{ [Env.Param.N > 0] }}\"}\n",
                ),
            ),
            (
                "compatible literal requirements",
                case(
                    &gpu_job("    amounts: [{name: amount.worker.gpu, max: 4}]\n"),
                    &[&gpu_attached("2")],
                    Gives::Deferred(vec![succeeds(&[])]),
                ),
            ),
            (
                "an environment the step does not enter",
                case(&max_1, &[&gpu_on_request], Gives::Deferred(vec![succeeds(&[])])),
            ),
            (
                "an environment a literal false entry does not request",
                case(
                    &max_1.replace(
                        "  hostRequirements:\n",
                        "  dependencies: [{environment: Gpu, enableIf: false}]\n  hostRequirements:\n",
                    ),
                    &[&gpu_on_request],
                    Gives::Deferred(vec![]),
                ),
            ),
            (
                "an environment the step requests",
                rejected(&requests_gpu(&max_1), &[&gpu_on_request], &[&gpu_0()]),
            ),
            (
                "an always job environment",
                rejected(&own_gpu_job("ALWAYS", ""), &[&linux], &[&own_conflict()]),
            ),
            (
                "an on request job environment, requested",
                rejected(
                    &own_on_request("  dependencies: [{environment: Own}]\n"),
                    &[&linux],
                    &[&own_conflict()],
                ),
            ),
            (
                "an on request job environment, not requested",
                case(&own_on_request(""), &[&linux], Gives::Deferred(vec![succeeds(&[])])),
            ),
            (
                "an on request job environment, requested by an expression",
                case(
                    &own_on_request(
                        "  dependencies:\n  - environment: Own\n    enableIf: \"Param.Mode == 'on'\"\n",
                    ),
                    &[&linux],
                    Gives::Deferred(vec![
                        succeeds(&[]),
                        fails(&[("Mode", "on")], vec![own_conflict()]),
                    ]),
                ),
            ),
            (
                "an ambiguous attachment without parameters",
                case(
                    &requests_gpu(&max_1),
                    &[&without_parameters, &without_parameters],
                    Gives::Same(vec![ambiguous_gpu.clone()]),
                ),
            ),
            (
                "an always attachment named by an enableIf expression",
                rejected(
                    &by_expression,
                    &[&gpu_attached("2").replace("  name: Gpu\n", "  name: Gpu\n  activation: ALWAYS\n")],
                    &[&gpu_0()],
                ),
            ),
            (
                "a by default attachment named by an enableIf expression",
                case(
                    &by_expression,
                    &[&gpu_attached("2")],
                    Gives::Deferred(vec![fails(&[], vec![gpu_0()]), succeeds(&[("Mode", "off")])]),
                ),
            ),
        ],
        gives,
    );
}
