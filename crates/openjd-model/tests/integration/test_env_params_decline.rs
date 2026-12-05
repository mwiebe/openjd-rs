// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS`: what a disabled `environment:` entry means (Template
//! Schemas §3.2 item 3.2). It supplies no values, and its effect depends on
//! the `activation` of the Environment it names:
//!
//! - `ON_REQUEST`: the Step does not request it;
//! - `BY_DEFAULT`: the Step declines it, so its Sessions do not enter it,
//!   its own `enableIf` is not evaluated for the Step, and constraint 7,
//!   the value checks, and its `hostRequirements` do not apply to the Step;
//! - `ALWAYS`: an error naming the Step and the Environment, at template
//!   validation for an entry known there to be `false` (§7.6 rule 5) that
//!   names a Job Environment, otherwise when the Job is created.
//!
//! An Environment from a document that does not list `ENV_PARAMS` behaves
//! as `ALWAYS` with no `enableIf`, except that a disabled entry for it has
//! no effect and is not an error (§4 item 4).
//!
//! A disabled entry's name is resolved, against `jobEnvironments` and then
//! the attached Environments (§3.2.1), to learn the `activation`; one that
//! matches no attachment has no effect, whatever `required` says, and one
//! that matches several has its effect on each (item 3).

use crate::env_params_common::JobView;
use openjd_model::job::Document;
use openjd_model::job::EnvironmentStatus;

use crate::env_params_common::{
    always_disabled, ambiguous, amount_conflict, at, attached_env, check_err_and_create_err,
    check_ok, create_err, create_ok, job_err, job_ok, left_out_refs, missing_entry,
    missing_parameters_message, not_allowed, requirement_names, table, two_wrap_layers, undeclared,
    wrap_env, wrap_job, wrap_layers_for_steps, Created, Expect, Stages, ValidationThenCreation,
    ENV_HEAD, HEAD, RUN, WRAP_HEAD,
};

/// Whether Step `step`'s Sessions enter the Environment `name` of
/// `document`.
fn enters(created: &JobView, step: usize, document: &Document, name: &str) -> bool {
    created.job.steps[step].enters_job_environment(document, name)
}

/// The §3.2 item 3.2 error for Step A's disabled entry naming the `ALWAYS`
/// attachment `doc`, `Conda`.
fn always_conda(doc: usize) -> String {
    always_disabled(
        "JobTemplate -> steps[0] -> dependencies[0] -> enableIf",
        "A",
        &format!("'Conda' (EnvironmentTemplate[{doc}])"),
    )
}

/// The rest of a Job Template with one Job Environment `Lic` of
/// `activation` `ACTIVATION` declaring `Product` (STRING, `allowedValues:
/// [maya, nuke]`, no `default`), and Steps A (whose entry for Lic has
/// `enableIf` `ENABLE`) and B (which supplies `maya`).
const LIC: &str = r#"parameterDefinitions: [{name: Mode, type: STRING, default: "off"}]
jobEnvironments:
- name: Lic
  activation: ACTIVATION
  envParameterDefinitions:
  - {name: Product, type: STRING, allowedValues: [maya, nuke]}
  variables: {P: "{{Env.Param.Product}}"}
steps:
- name: A
  dependencies:
  - environment: Lic
    enableIf: ENABLE
    parameters: {Product: VALUE}
  script: {actions: {onRun: {command: x}}}
- name: B
  dependencies: [{environment: Lic, parameters: {Product: maya}}]
  script: {actions: {onRun: {command: x}}}
"#;

fn lic(activation: &str, enable_if: &str, value: &str) -> String {
    [HEAD, LIC]
        .concat()
        .replace("ACTIVATION", activation)
        .replace("ENABLE", enable_if)
        .replace("VALUE", value)
}

/// [`lic`] (`BY_DEFAULT`) with an INT `Product`, which A's entry supplies
/// as `"{{ 'x' }}"`.
fn typed(enable_if: &str) -> String {
    lic("BY_DEFAULT", enable_if, "\"{{ 'x' }}\"")
        .replace(
            "{name: Product, type: STRING, allowedValues: [maya, nuke]}",
            "{name: Product, type: INT}",
        )
        .replace("{Product: maya}", "{Product: 1}")
}

const MODE_ON: &str = r#""Param.Mode == 'on'""#;

/// An attached Environment Template `Conda` with `activation` `activation`
/// and a parameter `Packages` with a `default`.
fn conda(activation: &str) -> String {
    attached_env(
        "Conda",
        activation,
        "  envParameterDefinitions: [{name: Packages, type: STRING, default: base}]\n  \
         variables: {P: \"{{Env.Param.Packages}}\"}\n",
    )
}

/// A Job Template whose Step A's entry for `Conda`, which it does not
/// define, has `enableIf` `enable_if`.
fn external_entry(enable_if: &str) -> String {
    format!(
        r#"{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: "off"}}]
steps:
- name: A
  dependencies:
  - environment: Conda
    enableIf: {enable_if}
    parameters: {{Packages: colmap}}
  {RUN}
"#
    )
}

/// Job creation's error for `"{{ 'x' }}"` supplied to an INT parameter.
const TYPED_AT_CREATION: &str = "steps[0] -> dependencies[0] -> parameters -> Product:\n\tcould \
                                 not be resolved as a value of type INT: Cannot convert 'x' to \
                                 int: invalid digit found in string";

/// Pass 8's error for `"{{ 'x' }}"` supplied to an INT parameter.
const TYPED_ERROR: &str = "steps[0] -> dependencies[0] -> parameters -> Product:\n\tFailed to \
                           parse interpolation expression at [0, 9]. Cannot convert 'x' to int: \
                           invalid digit found in string";

/// The §3.2.1 item 3 error for Step A's `dependencies[0]`, an enabled
/// entry naming `Conda`, which two attachments define.
fn ambiguous_conda() -> String {
    ambiguous(
        "JobTemplate -> steps[0] -> dependencies[0] -> environment",
        "Conda",
        &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
    )
}

/// An attached Environment Template `name` with `activation` BY_DEFAULT, a
/// parameter `Packages` with a `default`, and a requirement of at least 4
/// `amount.worker.gpu`.
fn gpu_attachment(name: &str) -> String {
    format!(
        r#"{ENV_HEAD}environment:
  name: {name}
  envParameterDefinitions: [{{name: Packages, type: STRING, default: base}}]
  hostRequirements:
    amounts: [{{name: amount.worker.gpu, min: 4}}]
  variables: {{P: "{{{{Env.Param.Packages}}}}"}}
"#
    )
}

/// An Environment Template that does not list `ENV_PARAMS`, with a Job
/// Parameter and an Environment `Conda` that reads it, as Deadline Cloud's
/// Conda queue environment written before the extension does.
const PRE_EXTENSION_CONDA: &str = r#"
specificationVersion: environment-2023-09
parameterDefinitions: [{name: CondaPackages, type: STRING, default: ""}]
environment:
  name: Conda
  variables: {P: "{{Param.CondaPackages}}"}
"#;

/// A Job Template whose Step A has an entry for `Conda` with `required`
/// `required`, `enableIf` `enable_if`, and `parameters` `parameters` (none
/// when empty), and whose Step B has no entry.
fn pre_extension_entry(required: &str, enable_if: &str, parameters: &str) -> String {
    let parameters = if parameters.is_empty() {
        String::new()
    } else {
        format!("    parameters: {parameters}\n")
    };
    format!(
        r#"{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: "off"}}]
steps:
- name: A
  dependencies:
  - environment: Conda
    required: {required}
    enableIf: {enable_if}
{parameters}  {RUN}
- name: B
  {RUN}
"#
    )
}

// ── §3.2 item 3.2: a disabled entry declines a BY_DEFAULT Environment ───

// ── §3.2 item 3.2: a disabled entry declines a BY_DEFAULT Environment ───

#[test]
fn a_declined_environments_parameters_are_not_listed_as_missing() {
    // A declines Lic and enters Other, whose parameter it does not supply.
    // The constraint 7 error names only Other's parameter.
    let src = lic("BY_DEFAULT", "false", "maya").replace(
        "steps:\n",
        "- name: Other\n  envParameterDefinitions: [{name: Seat, type: STRING}]\n  \
         variables: {S: \"{{Env.Param.Seat}}\"}\nsteps:\n",
    );
    let src = src.replace(
        "  dependencies: [{environment: Lic, parameters: {Product: maya}}]",
        "  dependencies:\n  - {environment: Lic, parameters: {Product: maya}}\n  \
         - {environment: Other, parameters: {Seat: s}}",
    );
    job_err(
        &src,
        &[&at(
            "steps[0]",
            &missing_parameters_message("A", "'Seat' of Environment 'Other'"),
        )],
    );
}
/// §3.2 item 3.2 and §7.6 rule 5: a disabled entry's parameters are not
/// checked, so each row's undeclared key, literal or format-string value
/// outside `allowedValues`, or mistyped format string is no error at
/// template validation for an entry that is `false` or may be, nor at job
/// creation where it is disabled; enabled, each is.
#[test]
fn a_disabled_entrys_values_are_checked_only_if_enabled() {
    let houdini = not_allowed(
        "steps[0] -> dependencies[0] -> parameters -> Product",
        "Product",
        "houdini",
    );
    table(
        &[
            (
                "literal outside allowedValues: false",
                ValidationThenCreation::of(lic("BY_DEFAULT", "false", "houdini"))
                    .valid()
                    .creates(&[], Created::Ok),
            ),
            // A format-string value is resolved only when the Job is
            // created.
            (
                "format string outside allowedValues: expression",
                ValidationThenCreation::of(lic("BY_DEFAULT", MODE_ON, "\"{{ 'hou' + 'dini' }}\""))
                    .valid()
                    .creates(&[], Created::Ok)
                    .creates(&[("Mode", "on")], Created::Err(&[&houdini])),
            ),
            (
                "undeclared key and literal outside allowedValues: expression",
                ValidationThenCreation::of(lic("BY_DEFAULT", MODE_ON, "houdini").replace(
                    "parameters: {Product: houdini}",
                    "parameters: {Product: houdini, Bogus: x}",
                ))
                .valid()
                .creates(&[], Created::Ok)
                .creates(
                    &[("Mode", "on")],
                    Created::Err(&[
                        &undeclared(
                            "steps[0] -> dependencies[0]",
                            "A",
                            "Bogus",
                            "'Lic'",
                            "Product",
                        ),
                        &houdini,
                    ]),
                ),
            ),
            // Pass 8 types a format-string value only for an enabled entry.
            (
                "mistyped format string: false",
                ValidationThenCreation::of(typed("false"))
                    .valid()
                    .creates(&[], Created::Ok),
            ),
            (
                "mistyped format string: true",
                ValidationThenCreation::of(typed("true")).rejects(&[TYPED_ERROR]),
            ),
            (
                "mistyped format string: expression",
                ValidationThenCreation::of(typed(MODE_ON))
                    .valid()
                    .creates(&[], Created::Ok)
                    .creates(&[("Mode", "on")], Created::Err(&[TYPED_AT_CREATION])),
            ),
        ],
        ValidationThenCreation::run,
    );
}

/// §3.2 item 3.2: Lic's own `enableIf` fails for a Step that takes the
/// default Index 5; A declines Lic, so it is not evaluated for A, and B,
/// which supplies Index 0, enters it, for a Job Environment and an
/// attachment alike.
#[test]
fn a_declined_environments_enable_if_is_not_evaluated() {
    struct Case<'a> {
        jt: String,
        envs: &'a [&'a str],
        document: Document,
        /// The Job Template with A's entry removed, and its errors.
        undeclined: Option<(String, &'a [&'a str])>,
    }
    let lic = "  envParameterDefinitions: [{name: Index, type: INT, default: 5}]\n  \
               enableIf: \"[true][Env.Param.Index]\"\n  variables: {V: x}\n";
    let steps = [
        "steps:\n- name: A\n  dependencies: [{environment: Lic, enableIf: false}]\n  ",
        RUN,
        "\n- name: B\n  dependencies: [{environment: Lic, parameters: {Index: 0}}]\n  ",
        RUN,
        "\n",
    ]
    .concat();
    let job_env = [HEAD, "jobEnvironments:\n- name: Lic\n", lic, &steps].concat();
    table(
        &[
            (
                "job environment",
                Case {
                    jt: job_env.clone(),
                    envs: &[],
                    document: Document::JobTemplate,
                    // A Step that does not decline it evaluates it, and it
                    // fails.
                    undeclined: Some((
                        job_env.replace(
                            "  dependencies: [{environment: Lic, enableIf: false}]\n",
                            "",
                        ),
                        &[
                            "jobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 5 \
                           out of bounds for list of length 1. Evaluated for Step 'A'.",
                        ],
                    )),
                },
            ),
            (
                "attachment",
                Case {
                    jt: [HEAD, &steps].concat(),
                    envs: &[&[ENV_HEAD, "environment:\n  name: Lic\n", lic].concat()],
                    document: Document::environment_template(0, None),
                    undeclined: None,
                },
            ),
        ],
        |case| {
            let created = create_ok(&case.jt, case.envs, &[]);
            assert!(!enters(&created, 0, &case.document, "Lic"));
            assert!(enters(&created, 1, &case.document, "Lic"));
            if let Some((jt, expected)) = &case.undeclined {
                create_err(jt, &[], &[], "JobTemplate", expected);
            }
        },
    );
}

/// §3.2 item 3.2 and §3.3.3: Gpu's host requirements conflict with Step
/// A's own; declined, Gpu adds none of them to A, at check (run where an
/// attachment is present) and at job creation, and enabled, they combine
/// and conflict.
#[test]
fn a_declined_environments_host_requirements_do_not_apply() {
    struct Case<'a> {
        /// Step A's entry for Gpu has `enableIf` `false` or an expression
        /// that is false.
        jt: String,
        envs: &'a [&'a str],
        /// The document of the Gpu that A does not enter, when asserted.
        declined: Option<Document>,
        /// A's host requirement names.
        names: &'a [&'a str],
        /// The Job Template with the entry `true`, and its errors.
        enabled: Option<(String, &'a [&'a str])>,
    }
    // JB-142.
    let job_env = |enable_if: &str| {
        format!(
            r#"{HEAD}jobEnvironments:
- name: Gpu
  hostRequirements:
    attributes: [{{name: attr.custom.flavor, anyOf: [b]}}]
    amounts: [{{name: amount.custom.gpus, min: 2}}]
  variables: {{V: x}}
steps:
- name: A
  dependencies: [{{environment: Gpu, enableIf: {enable_if}}}]
  hostRequirements:
    attributes: [{{name: attr.custom.flavor, anyOf: [a]}}]
    amounts: [{{name: amount.custom.gpus, max: 1}}]
  {RUN}
"#
        )
    };
    let gpu = format!(
        r#"{ENV_HEAD}environment:
  name: Gpu
  hostRequirements:
    amounts: [{{name: amount.custom.gpus, min: 2}}]
  variables: {{V: x}}
"#
    );
    let attached = |enable_if: &str| {
        format!(
            r#"{HEAD}steps:
- name: A
  dependencies: [{{environment: Gpu, enableIf: {enable_if}}}]
  hostRequirements:
    amounts: [{{name: amount.custom.gpus, max: 1}}]
  {RUN}
"#
        )
    };
    // With an unrelated attachment, check combines each Step's host
    // requirements with those of the Environments it enters.
    let beside = format!(
        r#"{HEAD}jobEnvironments:
- name: Gpu
  hostRequirements:
    amounts: [{{name: amount.worker.gpu, min: 4}}]
  variables: {{V: x}}
steps:
- name: A
  dependencies: [{{environment: Gpu, enableIf: false}}]
  hostRequirements:
    amounts: [{{name: amount.worker.gpu, max: 1}}]
  {RUN}
"#
    );
    let other = conda("BY_DEFAULT").replace("name: Conda", "name: Other");
    table(
        &[
            (
                "job environment: false",
                Case {
                    jt: job_env("false"),
                    envs: &[],
                    declined: Some(Document::JobTemplate),
                    names: &["amount.custom.gpus", "attr.custom.flavor"],
                    enabled: Some((
                        job_env("true"),
                        &[&amount_conflict(
                            "steps[0]",
                            "A",
                            "amount.custom.gpus",
                            "jobEnvironments[0] -> hostRequirements (Environment 'Gpu') requires \
                             min 2, and steps[0] -> hostRequirements requires max 1",
                        )],
                    )),
                },
            ),
            (
                "job environment: expression",
                Case {
                    jt: job_env("\"'Nope' in Job.EnvNames\""),
                    envs: &[],
                    declined: Some(Document::JobTemplate),
                    names: &["amount.custom.gpus", "attr.custom.flavor"],
                    enabled: None,
                },
            ),
            (
                "attachment",
                Case {
                    jt: attached("false"),
                    envs: &[&gpu],
                    declined: None,
                    names: &["amount.custom.gpus"],
                    enabled: Some((
                        attached("true"),
                        &[&amount_conflict(
                            "JobTemplate -> steps[0]",
                            "A",
                            "amount.custom.gpus",
                            "EnvironmentTemplate[0] -> environment -> hostRequirements \
                             (Environment 'Gpu') requires min 2, and JobTemplate -> steps[0] -> \
                             hostRequirements requires max 1",
                        )],
                    )),
                },
            ),
            (
                "job environment beside an attachment",
                Case {
                    jt: beside,
                    envs: &[&other],
                    declined: Some(Document::JobTemplate),
                    names: &["amount.worker.gpu"],
                    enabled: None,
                },
            ),
        ],
        |case| {
            if !case.envs.is_empty() {
                assert_eq!(check_ok(&case.jt, case.envs), Vec::<String>::new());
            }
            let created = create_ok(&case.jt, case.envs, &[]);
            if let Some(document) = &case.declined {
                assert!(!enters(&created, 0, document, "Gpu"));
            }
            assert_eq!(requirement_names(&created.job, 0), case.names);
            match &case.enabled {
                Some((jt, expected)) if case.envs.is_empty() => {
                    create_err(jt, &[], &[], "JobTemplate", expected)
                }
                Some((jt, expected)) => check_err_and_create_err(jt, case.envs, expected, expected),
                None => {}
            }
        },
    );
}

// ── §3.2.1: resolving a disabled entry's name ────────────────────────

/// §3.2.1: a disabled entry's name is resolved, against `jobEnvironments`
/// and then the attachments, to learn the `activation`. One that names no
/// attachment has no effect, `required: true` (the default) included:
/// item 2 does not apply to a disabled entry, with or without other
/// attachments, at check or at job creation, and nothing is warned. A Job
/// Environment shadows an attachment of its name (item 4), so the entry
/// declines the Job Environment and is not the §3.2 item 3.2 error against
/// an `ALWAYS` attachment. One whose name two attachments define (item 3)
/// is not an error, and has a disabled entry's effect on each of them: it
/// declines each `BY_DEFAULT` one, leaving out its host requirements, has
/// no effect on an `ON_REQUEST` one or on one from a document that does
/// not list `ENV_PARAMS` (which behaves as `ALWAYS`, §4 item 4), and is an
/// error for each `ALWAYS` one. An ambiguous entry whose `enableIf` is not
/// known is not reported at check, since the item 3 error holds only if
/// it is enabled (§7.6 rule 5), nor is a disabled entry's error for each
/// `ALWAYS` one, and check does not combine their host requirements with
/// the Step's, as job creation, which stops the Step, does not; job
/// creation reports whichever holds.
#[test]
fn a_disabled_entrys_name_is_resolved_against_the_attachments() {
    let other = conda("BY_DEFAULT").replace("name: Conda", "name: Other");
    let no_attachment = |enable_if: &str| {
        external_entry(enable_if).replace("environment: Conda", "environment: Missing")
    };
    let shadowed = format!(
        r#"{HEAD}jobEnvironments:
- name: Conda
  envParameterDefinitions: [{{name: Packages, type: STRING, default: base}}]
  variables: {{P: "{{{{Env.Param.Packages}}}}"}}
steps:
- name: A
  dependencies: [{{environment: Conda, enableIf: false}}]
  {RUN}
"#
    );
    let by_default = conda("BY_DEFAULT");
    let on_request = conda("ON_REQUEST");
    let always = conda("ALWAYS");
    let first = || Document::environment_template(0, None);
    let second = || Document::environment_template(1, None);
    let pre_extension = "specificationVersion: environment-2023-09\nenvironment:\n  name: \
                         Conda\n  variables: {V: x}\n";
    let always_each = [always_conda(0), always_conda(1)];
    let always_each: Vec<&str> = always_each.iter().map(String::as_str).collect();
    let declining_gpu = format!(
        r#"{HEAD}steps:
- name: A
  dependencies: [{{environment: Conda, enableIf: false}}]
  hostRequirements:
    amounts: [{{name: amount.worker.gpu, max: 1}}]
  {RUN}
"#
    );
    let gpu = gpu_attachment("Conda");
    let ambiguous = ambiguous_conda();
    let expression_gpu = format!(
        r#"{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: "off"}}]
steps:
- name: A
  dependencies: [{{environment: Conda, enableIf: "Param.Mode == 'on'"}}]
  hostRequirements:
    amounts: [{{name: amount.worker.gpu, max: 1}}]
  {RUN}
"#
    );
    let always_gpu = gpu_attachment("Conda").replace(
        "  envParameterDefinitions",
        "  activation: ALWAYS\n  envParameterDefinitions",
    );
    table(
        &[
            (
                "no attachment, false",
                Stages::of(no_attachment("false"))
                    .checks_clean()
                    .creates(&[], vec![Expect::NoneNotFound]),
            ),
            (
                "no attachment of its name, false",
                Stages::of(no_attachment("false"))
                    .attach(&[&other])
                    .checks_clean()
                    .creates(&[], vec![Expect::NoneNotFound]),
            ),
            (
                "no attachment, expression",
                Stages::of(no_attachment(MODE_ON))
                    .checks_clean()
                    .creates(&[], vec![Expect::NoneNotFound]),
            ),
            (
                "no attachment of its name, expression",
                Stages::of(no_attachment(MODE_ON))
                    .attach(&[&other])
                    .checks_clean()
                    .creates(&[], vec![Expect::NoneNotFound]),
            ),
            (
                "a Job Environment shadowing an ALWAYS attachment",
                Stages::of(shadowed).attach(&[&always]).creates(
                    &[],
                    vec![Expect::Enters(0, Document::JobTemplate, "Conda", false)],
                ),
            ),
            (
                "ambiguous, both BY_DEFAULT",
                Stages::of(external_entry("false"))
                    .attach(&[&by_default, &by_default])
                    .checks_clean()
                    .creates(
                        &[],
                        vec![
                            Expect::Enters(0, first(), "Conda", false),
                            Expect::Enters(0, second(), "Conda", false),
                            Expect::Statuses(
                                0,
                                vec![EnvironmentStatus::Declined, EnvironmentStatus::Declined],
                            ),
                        ],
                    ),
            ),
            // The first is declined, and the second is not requested.
            (
                "ambiguous, BY_DEFAULT and ON_REQUEST",
                Stages::of(external_entry("false"))
                    .attach(&[&by_default, &on_request])
                    .creates(
                        &[],
                        vec![
                            Expect::Enters(0, first(), "Conda", false),
                            Expect::Enters(0, second(), "Conda", false),
                        ],
                    ),
            ),
            // Only the first is declined.
            (
                "ambiguous, BY_DEFAULT and a document without ENV_PARAMS",
                Stages::of(external_entry("false"))
                    .attach(&[&by_default, pre_extension])
                    .checks_clean()
                    .creates(
                        &[],
                        vec![
                            Expect::Enters(0, first(), "Conda", false),
                            Expect::Enters(0, second(), "Conda", true),
                        ],
                    ),
            ),
            (
                "ambiguous, both ALWAYS",
                Stages::of(external_entry("false"))
                    .attach(&[&always, &always])
                    .check_rejects(&always_each)
                    .fails(&[], &always_each),
            ),
            (
                "ambiguous, both BY_DEFAULT, host requirements",
                Stages::of(declining_gpu)
                    .attach(&[&gpu, &gpu])
                    .checks_clean()
                    .creates(
                        &[],
                        vec![
                            Expect::Enters(0, first(), "Conda", false),
                            Expect::Enters(0, second(), "Conda", false),
                            Expect::RequirementNames(0, &["amount.worker.gpu"]),
                        ],
                    ),
            ),
            (
                "ambiguous, known \"false\"",
                Stages::of(external_entry(r#""false""#))
                    .attach(&[&by_default, &by_default])
                    .checks_clean()
                    .creates(&[], vec![]),
            ),
            (
                "ambiguous, not known",
                Stages::of(external_entry(MODE_ON))
                    .attach(&[&by_default, &by_default])
                    .checks_clean()
                    .creates(
                        &[("Mode", "off")],
                        vec![Expect::Enters(0, first(), "Conda", false)],
                    )
                    .fails(&[("Mode", "on")], &[&ambiguous]),
            ),
            // An enabled entry is an error at check too.
            (
                "ambiguous, enabled",
                Stages::of(external_entry("true"))
                    .attach(&[&by_default, &by_default])
                    .check_rejects(&[&ambiguous])
                    .fails(&[], &[&ambiguous]),
            ),
            (
                "ambiguous, not known, both ALWAYS",
                Stages::of(expression_gpu)
                    .attach(&[&always_gpu, &always_gpu])
                    .checks_clean()
                    .fails(&[("Mode", "on")], &[&ambiguous])
                    .fails(&[("Mode", "off")], &always_each),
            ),
        ],
        Stages::run,
    );
}

// ── RFC 0008: a declined wrapper is not a layer ──────────────────────

/// A Step's declining entry is found among its other dependencies: Step
/// `B` lists Step `A` before declining `W1`, so each Step's Sessions enter
/// one wrapping Environment and template validation accepts the Job.
#[test]
fn a_declining_entry_after_another_dependency_leaves_one_layer() {
    let envs = [
        wrap_env("W1", "activation: BY_DEFAULT"),
        wrap_env("W2", "activation: BY_DEFAULT"),
    ];
    let src = wrap_job(
        &envs,
        "- name: A\n  dependencies: [{environment: W2, enableIf: false}]\n  \
         script: {actions: {onRun: {command: x}}}\n\
         - name: B\n  dependencies: [{step: A}, {environment: W1, enableIf: false}]\n  \
         script: {actions: {onRun: {command: x}}}\n",
    );
    job_ok(&src);
    let created = create_ok(&src, &[], &[]);
    assert!(!enters(&created, 1, &Document::JobTemplate, "W1"));
    assert!(enters(&created, 1, &Document::JobTemplate, "W2"));
}

/// RFC 0008: a Step that declines a wrapping Environment does not count it
/// as a layer. Every Step declining one leaves one layer each; a Step that
/// declines none has two, reported at the Step, and Steps over the limit
/// with the same layers get one error naming them, at the first,
/// while different layers get one each. An expression entry may decline
/// it, so the rule is left to job creation, which checks the final set and
/// groups the Steps with the same final layers too. A Step stopped by a
/// §7.4.1 step 1–4 error enters no Environment for the rule, so it is
/// neither named in nor first of a group, and the other Steps' error is
/// still reported. A declined Job Environment wrapper leaves an
/// attached one the only layer, at check and at job creation.
#[test]
fn a_declined_wrapper_is_not_a_layer() {
    let envs = [
        wrap_env("W1", "activation: BY_DEFAULT"),
        wrap_env("W2", "activation: BY_DEFAULT"),
    ];
    let declines = |step: &str, env: &str| {
        format!(
            "- name: {step}\n  dependencies: [{{environment: {env}, enableIf: false}}]\n  {RUN}\n"
        )
    };
    let plain = |step: &str| format!("- name: {step}\n  {RUN}\n");
    let three = [
        envs[0].clone(),
        envs[1].clone(),
        wrap_env("W3", "activation: BY_DEFAULT"),
    ];
    let w1_w2 = |path: &str| two_wrap_layers(path, &["'W1'", "'W2'"]);
    let expression = wrap_job(
        &envs,
        &format!("- name: A\n  dependencies: [{{environment: W1, enableIf: \"Job.Name == 'J'\"}}]\n  {RUN}\n"),
    );
    // No layer is certainly entered, so template validation leaves the
    // rule to job creation. With name K every Step enters all three; with
    // J, A and C enter W1 and W2, and B W2 and W3.
    let step = |name: &str, conditions: [&str; 3]| {
        let entries: Vec<String> = ["W1", "W2", "W3"]
            .iter()
            .zip(conditions)
            .map(|(env, c)| format!("{{environment: {env}, enableIf: \"Job.Name {c}\"}}"))
            .collect();
        format!(
            "- name: {name}\n  dependencies: [{}]\n  {RUN}\n",
            entries.join(", ")
        )
    };
    let a = ["!= 'Q'", "!= 'Q'", "== 'K'"];
    let grouped = wrap_job(
        &three,
        &[
            step("A", a),
            step("B", ["== 'K'", "!= 'Q'", "!= 'Q'"]),
            step("C", a),
        ]
        .concat(),
    );
    let a_and_c_then_b = [
        wrap_layers_for_steps("steps[0]", "'A' and 'C'", &["'W1'", "'W2'"]),
        two_wrap_layers("steps[1]", &["'W2'", "'W3'"]),
    ];
    // Both Step Environments may be disabled, so only job creation counts
    // them; the Job's name enables them.
    let wrapper = |name: &str| {
        wrap_env(name, "enableIf: \"Job.Name == 'J'\"").replacen("- name", "  - name", 1)
    };
    let step_envs = |name: &str, deps: &str| {
        format!(
            "- name: {name}\n{deps}  stepEnvironments:\n{}{}  {RUN}\n",
            wrapper("W1").replace("\n  ", "\n    "),
            wrapper("W2").replace("\n  ", "\n    "),
        )
    };
    let stopped = step_envs("A", "  dependencies: [{environment: Missing}]\n");
    let missing = |i: usize| {
        missing_entry(
            &format!("steps[{i}] -> dependencies[0] -> environment"),
            "Missing",
            &[],
        )
    };
    let step_layers = ["'W1' (stepEnvironments)", "'W2' (stepEnvironments)"];
    let attached = "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR, \
                    WRAP_ACTIONS]\nenvironment:\n  name: W2\n  script:\n    actions:\n      \
                    onWrapEnvEnter: {command: x}\n      onWrapTaskRun: {command: x}\n      \
                    onWrapEnvExit: {command: x}\n";
    table(
        &[
            (
                "every Step declines one",
                Stages::of(wrap_job(
                    &envs,
                    &format!("{}{}", declines("A", "W1"), declines("B", "W2")),
                ))
                .valid()
                .creates(
                    &[],
                    vec![
                        Expect::Enters(0, Document::JobTemplate, "W1", false),
                        Expect::Enters(0, Document::JobTemplate, "W2", true),
                    ],
                ),
            ),
            (
                "no Step declines",
                Stages::of(wrap_job(&envs, &plain("A"))).rejects(&[&w1_w2("steps[0]")]),
            ),
            (
                "only one Step declines",
                Stages::of(wrap_job(
                    &envs,
                    &format!("{}{}", declines("A", "W1"), plain("B")),
                ))
                .rejects(&[&w1_w2("steps[1]")]),
            ),
            (
                "the same layers",
                Stages::of(wrap_job(&envs, &format!("{}{}", plain("A"), plain("B")))).rejects(&[
                    &wrap_layers_for_steps("steps[0]", "'A' and 'B'", &["'W1'", "'W2'"]),
                ]),
            ),
            (
                "different layers",
                Stages::of(wrap_job(
                    &three,
                    &format!(
                        "{}{}{}",
                        declines("A", "W3"),
                        declines("B", "W1"),
                        declines("C", "W3")
                    ),
                ))
                .rejects(&[&a_and_c_then_b[0], &a_and_c_then_b[1]]),
            ),
            (
                "an expression entry, enabled",
                Stages::of(expression.clone())
                    .valid()
                    .fails(&[], &[&w1_w2("steps[0]")]),
            ),
            (
                "an expression entry, disabled",
                Stages::of(expression.replace("name: J\n", "name: K\n")).creates(&[], vec![]),
            ),
            (
                "grouped at job creation",
                Stages::of(grouped.clone())
                    .valid()
                    .fails(&[], &[&a_and_c_then_b[0], &a_and_c_then_b[1]]),
            ),
            (
                "grouped at job creation, all three",
                Stages::of(grouped.replace("name: J\n", "name: K\n")).fails(
                    &[],
                    &[&wrap_layers_for_steps(
                        "steps[0]",
                        "'A', 'B', 'C'",
                        &["'W1'", "'W2'", "'W3'"],
                    )],
                ),
            ),
            (
                "a stopped Step first",
                Stages::of(format!(
                    "{WRAP_HEAD}steps:\n{}",
                    [stopped.clone(), step_envs("B", "")].concat()
                ))
                .valid()
                .fails(
                    &[],
                    &[&missing(0), &two_wrap_layers("steps[1]", &step_layers)],
                ),
            ),
            (
                "a stopped Step second",
                Stages::of(format!(
                    "{WRAP_HEAD}steps:\n{}",
                    [step_envs("B", ""), stopped].concat()
                ))
                .valid()
                .fails(
                    &[],
                    &[&missing(1), &two_wrap_layers("steps[0]", &step_layers)],
                ),
            ),
            (
                "a declined Job Environment beside an attached wrapper",
                Stages::of(wrap_job(
                    &[wrap_env("W1", "activation: BY_DEFAULT")],
                    &declines("A", "W1"),
                ))
                .attach(&[attached])
                .checks_clean()
                .creates(
                    &[],
                    vec![
                        Expect::Enters(0, Document::JobTemplate, "W1", false),
                        Expect::Enters(0, Document::environment_template(0, None), "W2", true),
                    ],
                ),
            ),
            // Two Steps that do not decline it: check reports them in one
            // error, and a third with other layers in its own.
            (
                "an attached wrapper, grouped",
                Stages::of(wrap_job(
                    &[
                        wrap_env("W1", "activation: BY_DEFAULT"),
                        wrap_env("W3", "activation: BY_DEFAULT"),
                    ],
                    &format!(
                        "{}{}{}",
                        declines("A", "W3"),
                        declines("B", "W1"),
                        declines("C", "W3")
                    ),
                ))
                .attach(&[attached])
                .check_rejects(&[
                    &wrap_layers_for_steps(
                        "JobTemplate -> steps[0]",
                        "'A' and 'C'",
                        &["'W2' (EnvironmentTemplate[0])", "'W1'"],
                    ),
                    &two_wrap_layers(
                        "JobTemplate -> steps[1]",
                        &["'W2' (EnvironmentTemplate[0])", "'W3'"],
                    ),
                ]),
            ),
        ],
        Stages::run,
    );
}

// ── §4 item 4: an Environment from a document without ENV_PARAMS ─────

#[test]
fn a_disabled_entry_has_no_effect_on_an_environment_from_a_document_without_env_params() {
    // JB-169–JB-171: the attachment behaves as ALWAYS with no enableIf, so
    // a disabled entry naming it neither declines it nor is the error it
    // is for an ALWAYS one, whatever `required` says, and whether its enableIf is a literal or
    // an expression that resolves to false. Both Steps enter it.
    let att = Document::environment_template(0, None);
    for required in ["true", "false"] {
        for enable_if in ["false", MODE_ON] {
            for parameters in ["", "{Packages: colmap}"] {
                let case = format!("required {required}, enableIf {enable_if}, {parameters:?}");
                let src = pre_extension_entry(required, enable_if, parameters);
                job_ok(&src);
                assert_eq!(
                    check_ok(&src, &[PRE_EXTENSION_CONDA]),
                    Vec::<String>::new(),
                    "{case}"
                );
                let created = create_ok(&src, &[PRE_EXTENSION_CONDA], &[]);
                for step in 0..2 {
                    assert!(enters(&created, step, &att, "Conda"), "{case}, step {step}");
                    let statuses = &created.environment_statuses[step].environments;
                    assert_eq!(statuses.len(), 1, "{case}");
                    assert_eq!(statuses[0].status, EnvironmentStatus::Entered, "{case}");
                }
                // A disabled entry supplies nothing, so nothing is ignored
                // and nothing is recorded as not found.
                assert!(
                    created.environment_statuses[0]
                        .optional_entries_not_found
                        .is_empty(),
                    "{case}"
                );
                assert_eq!(created.job.steps[0].environment_parameters, None, "{case}");
                assert!(left_out_refs(&created, 0).is_empty(), "{case}");
            }
        }
    }
}

#[test]
fn an_attached_wrapper_from_a_document_without_env_params_is_a_layer_whatever_the_entry_says() {
    // JB-173, JB-174: the attachment lists WRAP_ACTIONS but not ENV_PARAMS,
    // so it behaves as ALWAYS, and with the Job Environment W1 every Step
    // has two layers, whatever its entry for Docker says. `check` knows it
    // even for an expression entry, which job creation also rejects. With
    // ENV_PARAMS listed, Docker is BY_DEFAULT and a literal false entry
    // declines it.
    let attached = "specificationVersion: environment-2023-09\nextensions: [WRAP_ACTIONS, \
                    EXPR]\nenvironment:\n  name: Docker\n  script:\n    actions:\n      \
                    onWrapEnvEnter: {command: x}\n      onWrapTaskRun: {command: x}\n      \
                    onWrapEnvExit: {command: x}\n";
    let src = |entry: &str| {
        wrap_job(
            &[wrap_env("W1", "activation: BY_DEFAULT")],
            &format!("- name: A\n{entry}  {RUN}\n"),
        )
    };
    let two = two_wrap_layers(
        "JobTemplate -> steps[0]",
        &["'Docker' (EnvironmentTemplate[0])", "'W1'"],
    );
    for entry in [
        "",
        "  dependencies: [{environment: Docker, enableIf: false}]\n",
        "  dependencies: [{environment: Docker, required: false, enableIf: false}]\n",
        "  dependencies: [{environment: Docker, enableIf: \"Job.Name == 'J'\"}]\n",
        "  dependencies: [{environment: Docker, enableIf: \"Job.Name == 'K'\"}]\n",
        "  dependencies: [{environment: Docker}]\n",
    ] {
        let src = src(entry);
        job_ok(&src);
        check_err_and_create_err(&src, &[attached], &[&two], &[&two]);
    }
    let listed = attached.replace("[WRAP_ACTIONS, ", "[ENV_PARAMS, WRAP_ACTIONS, ");
    let declined = src("  dependencies: [{environment: Docker, enableIf: false}]\n");
    assert_eq!(check_ok(&declined, &[&listed]), Vec::<String>::new());
    create_ok(&declined, &[&listed], &[]);
}
