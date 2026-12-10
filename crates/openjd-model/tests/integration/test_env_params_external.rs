// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS` at submission: `create_job_with_environment_templates`
//! resolving `environment:` entries against attached Environment Templates
//! (Template Schemas §3.2.1), computing their effective values (§3.2.2),
//! and checking constraints 5–7 over the combined Job.

use crate::env_params_common::JobView;
use openjd_model::job::{Document, Job};
use openjd_model::{AttachedEnvironmentTemplate, ModelError};

use crate::env_params_common::{
    ambiguous, assert_errors, at, attached_env, below_minimum, check_err_and_create_err,
    check_err_same_as_create, check_ok, create_err, create_ok, entered_unless_every, env, env_ok,
    ext_attachment, ext_missing, job_env_ref, jt, left_out_refs,
    missing_attached_parameters_message, missing_entry, none_declared, rendered_values,
    requests_ext, submission, table, template_ctx, undeclared, Submission, CONDA, ENV_HEAD, HEAD,
    PLAIN_HEAD, STEP,
};

/// The created Job, and the text of the warnings `check_environment_templates`
/// reports for the same submission (job creation reports none); both must
/// succeed.
fn combined(s: &Submission) -> (Job, Vec<String>) {
    let created = s
        .create()
        .unwrap_or_else(|e| panic!("create_job_with_environment_templates failed:\n{e}"));
    let warnings = s
        .check()
        .unwrap_or_else(|e| panic!("check_environment_templates failed:\n{e}"));
    (created.job, warnings)
}

/// Create the Job with attachment `i` labelled `labels[i]` when that is
/// given and `Some`, which the shared `Submission::create_with` cannot
/// leave out before a later label.
fn create_labelled(s: &Submission, labels: &[Option<&str>]) -> Result<JobView, ModelError> {
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = s
        .envs
        .iter()
        .enumerate()
        .map(|(i, t)| match labels.get(i).copied().flatten() {
            Some(l) => AttachedEnvironmentTemplate::new(t).with_label(l),
            None => AttachedEnvironmentTemplate::new(t),
        })
        .collect();
    openjd_model::create_job_with_environment_templates(
        &s.jt,
        &attached,
        &s.params,
        &template_ctx(&s.jt),
    )
    .map(JobView::of)
}

/// Step `Solve`'s optional entry for `Conda` supplies `Packages`; Step
/// `Plain` has no entries.
fn steps_for_conda() -> String {
    jt(r#"steps:
- name: Solve
  dependencies:
  - environment: Conda
    required: false
    parameters: {Packages: "colmap=3.11"}
  script: {actions: {onRun: {command: x}}}
- name: Plain
  script: {actions: {onRun: {command: x}}}
"#)
}

/// An Environment Template written before ENV_PARAMS: an Environment
/// named `Conda` that declares no parameters, configured by a Job
/// Parameter.
const OLD_CONDA: &str = r#"
specificationVersion: environment-2023-09
parameterDefinitions:
- {name: CondaPackages, type: STRING, default: ""}
environment:
  name: Conda
  script: {actions: {onEnter: {command: x, args: ["{{Param.CondaPackages}}"]}}}
"#;

/// The constraint 5 error for [`steps_for_conda`]'s entry when `OLD_CONDA`,
/// which declares no parameters, is attached, listing `keys`.
fn none_declared_error(keys: &str) -> String {
    none_declared(
        "JobTemplate -> steps[0] -> dependencies[0]",
        "Solve",
        "'Conda' (EnvironmentTemplate[0])",
        keys,
    )
}

/// Step S's entries for `Conda` and `Docker` are required; its entry for
/// `Gpu` is not.
fn required() -> String {
    jt(r#"steps:
- name: S
  dependencies:
  - {environment: Conda}
  - {environment: Docker, required: true}
  - {environment: Gpu, required: false}
  script: {actions: {onRun: {command: x}}}
"#)
}

fn seats_env() -> String {
    [
        ENV_HEAD,
        r#"environment:
  name: License
  envParameterDefinitions:
  - {name: Seats, type: INT}
  - {name: Server, type: STRING}
  - {name: Region, type: STRING, default: us}
  variables: {V: v}
"#,
    ]
    .concat()
}

fn typed_env() -> String {
    [
        ENV_HEAD,
        r#"environment:
  name: Typed
  envParameterDefinitions:
  - {name: N, type: INT, minValue: 1, default: 1}
  - {name: On, type: BOOL, default: false}
  - {name: Mounts, type: "LIST[PATH]", default: []}
  - {name: Dir, type: PATH, default: /opt/tool}
  variables: {V: v}
"#,
    ]
    .concat()
}

/// An attached Environment with `n` STRING parameters without default,
/// each name `len` characters (FEATURE_BUNDLE_1 allows up to 512).
fn many_params_env(name: &str, prefix: char, n: usize, len: usize) -> (String, Vec<String>) {
    let names: Vec<String> = (0..n)
        .map(|i| format!("{prefix}{i:0>w$}", w = len - 1))
        .collect();
    let defs: String = names
        .iter()
        .map(|n| format!("  - {{name: {n}, type: STRING}}\n"))
        .collect();
    (
        format!(
            "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]\n\
             environment:\n  name: {name}\n  envParameterDefinitions:\n{defs}  variables: {{V: v}}\n"
        ),
        names,
    )
}

fn quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("'{n}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

// ── §3.2.1 items 1 and 2: one match, no match ────────────────────────

#[test]
fn an_entry_resolves_to_the_attached_environment_of_its_name() {
    let s = submission(
        &steps_for_conda(),
        &[CONDA],
        &[("CondaChannels", "bioconda")],
    );
    let applied = s.create().unwrap();
    assert!(s.check().unwrap().is_empty());
    assert_eq!(
        applied.environment_documents,
        [Document::environment_template(0, None)]
    );
    assert_eq!(
        applied.job.job_environments.as_ref().unwrap()[0].name,
        "Conda"
    );
    let job = applied.job.clone();
    assert_eq!(
        rendered_values(&job.steps[0]),
        ["EnvironmentTemplate[0]/Conda: Channels=string:bioconda, Packages=string:colmap=3.11"]
    );
    // A Step that names the Environment in no entry takes the defaults,
    // and with the empty default Packages the sample's enableIf disables
    // the Environment for it (§4 item 6), so it has no values for it.
    assert_eq!(rendered_values(&job.steps[1]), Vec::<String>::new());
    assert!(!job.steps[1].enters_job_environment(&Document::environment_template(0, None), "Conda"));
    assert_eq!(
        left_out_refs(&applied, 1),
        [openjd_model::job::EnvironmentRef {
            document: Document::environment_template(0, None),
            environment: "Conda".to_string(),
        }]
    );
    let names: Vec<&str> = job
        .job_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, ["Conda"]);
}

#[test]
fn an_attached_on_request_environment_is_entered_by_requesting_steps() {
    let created = create_ok(&requests_ext(), &[&ext_attachment("ON_REQUEST")], &[]);
    let job = &created.job;
    assert_eq!(
        created.environment_documents,
        [
            Document::environment_template(0, None),
            Document::JobTemplate
        ]
    );
    assert_eq!(entered_unless_every(job, &job.steps[0]), None);
    assert_eq!(
        rendered_values(&job.steps[0]),
        ["EnvironmentTemplate[0]/Ext: Product=string:maya"]
    );
    // The non-requesting Step neither enters it nor has to supply its
    // parameter without a default (§3.2.1, last paragraph).
    assert_eq!(
        entered_unless_every(job, &job.steps[1]),
        Some(vec![job_env_ref("Own")])
    );
    assert_eq!(job.steps[1].environment_parameters, None);
}

#[test]
fn attached_values_precede_the_job_environments_values() {
    let jt = &jt(r#"jobEnvironments:
- name: Own
  envParameterDefinitions: [{name: X, type: STRING, default: own}]
  variables: {V: v}
steps:
- name: S
  dependencies: [{environment: Conda, parameters: {Packages: p}}]
  script: {actions: {onRun: {command: x}}}
"#);
    let s = submission(jt, &[CONDA], &[]);
    let applied = s.create().unwrap();
    assert_eq!(
        applied.environment_documents,
        [
            Document::environment_template(0, None),
            Document::JobTemplate
        ]
    );
    let (job, _) = combined(&s);
    assert_eq!(
        rendered_values(&job.steps[0]),
        [
            "EnvironmentTemplate[0]/Conda: Channels=string:conda-forge, Packages=string:p",
            "JobTemplate/Own: X=string:own",
        ]
    );
}

#[test]
fn an_optional_entrys_parameters_are_rejected_by_an_environment_that_declares_none() {
    // §3.2 constraint 5, whatever `required` says: one error naming the
    // entry, the Environment and the keys. The values are not resolved or
    // checked (constraint 6), so an index out of range and a list for what
    // would be a STRING add no errors.
    let jt = steps_for_conda().replace(
        "name: J\n",
        "name: J\nparameterDefinitions:\n- {name: L, type: \"LIST[INT]\", default: [1]}\n",
    );
    let jt = jt.replace(
        "{Packages: \"colmap=3.11\"}",
        "{Packages: \"{{ Param.L[5] }}\", Channels: [a, b], Zzz: 3}",
    );
    let err = submission(&jt, &[OLD_CONDA], &[])
        .create()
        .expect_err("expected job creation to fail");
    assert_errors(
        &err.to_string(),
        "Submission",
        &[&none_declared_error("Channels, Packages, Zzz")],
    );
}

#[test]
fn an_optional_entry_without_parameters_gets_no_warning() {
    let jt = steps_for_conda().replace("    parameters: {Packages: \"colmap=3.11\"}\n", "");
    let (job, warnings) = combined(&submission(&jt, &[OLD_CONDA], &[]));
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(job.steps[0].environment_parameters, None);
}

#[test]
fn an_optional_entry_enabled_by_an_expression_is_rejected_at_job_creation() {
    // The entry's `enableIf` is decided when the Job is created; once it is
    // `true`, constraint 5 applies as for an entry without one.
    let jt = steps_for_conda().replace(
        "    required: false\n",
        "    required: false\n    enableIf: \"Job.Name == 'J'\"\n",
    );
    let err = submission(&jt, &[OLD_CONDA], &[])
        .create()
        .expect_err("expected job creation to fail");
    assert_errors(
        &err.to_string(),
        "Submission",
        &[&none_declared_error("Packages")],
    );
    // Once it is `false`, it supplies nothing.
    let jt = jt.replace("Job.Name == 'J'", "Job.Name == 'K'");
    let (job, warnings) = combined(&submission(&jt, &[OLD_CONDA], &[]));
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(job.steps[0].environment_parameters, None);
}

// ── §3.2.1 items 3 to 5: ambiguous and shadowed names ────────────────

/// §3.2.1 items 2 to 5: the names job creation rejects, each reported once,
/// with the attached documents named by their labels. The rows: a required
/// entry naming no Environment lists the attachments; an entry naming an
/// Environment three attachments define gets only the ambiguity, not "must
/// supply" or "does not supply" errors for each copy, though each copy has
/// a parameter without a default and one whose default fails for a Step
/// that takes it, because the ambiguity stops the Step after §7.4.1 step 4
/// and no other Step is known to enter the copies; two attachments of one
/// name that no entry can name (item 3) each get their parameter without a
/// default reported at the attachment, not as "must supply" advice; a Step
/// whose own Step Environment X hides the attachment X (item 5), which
/// constraint 2 forbids an entry to name, is told it cannot reach it, as is
/// Step C, whose Step Environment X is disabled, while Step B gets the
/// usual message; and three 300-character labels, which are
/// caller-supplied, do not fit in a 512-character list.
#[test]
fn names_job_creation_rejects() {
    let failing_copy = [
        ENV_HEAD,
        r#"parameterDefinitions: [{name: Word, type: STRING, default: w}]
environment:
  name: Q
  envParameterDefinitions:
  - {name: R, type: INT}
  - {name: Bad, type: INT, default: "{{Param.Word}}"}
  variables: {V: v}
"#,
    ]
    .concat();
    let required_x = [
        ENV_HEAD,
        r#"environment:
  name: X
  envParameterDefinitions: [{name: P, type: STRING}]
  variables: {V: v}
"#,
    ]
    .concat();
    let unreachable = |doc: &str| {
        format!(
            "{doc} -> environment -> envParameterDefinitions:\n\tEnvironment 'X' is defined by 2 attached Environment Templates (a.yaml, b.yaml), so no enabled 'environment:' dependency can reach it (Template Schemas §3.2.1 item 3), and it has parameters without a default that no Step can supply: P. Its activation is BY_DEFAULT, so it applies to every Step that does not decline it with a disabled entry, and at least one Step does not decline it, and the submission is rejected (§3.2.1)."
        )
    };
    let hidden = [
        ENV_HEAD,
        r#"environment:
  name: X
  envParameterDefinitions: [{name: S, type: STRING}]
  variables: {V: v}
"#,
    ]
    .concat();
    // A Step Environment hides the attachment whether or not it is
    // disabled, since constraint 2 is about its name.
    let hidden_at = |i: usize| {
        format!(
            "JobTemplate -> steps[{i}]:\n\tcannot supply the parameters without a default of Environment 'X' (EnvironmentTemplate[0]): S. It has the same name as a stepEnvironments entry of this Step, so no 'environment:' dependency of this Step can reach it (Template Schemas §3.2.1 item 5), and its activation is BY_DEFAULT, so it applies to this Step (§3.2 constraint 7)."
        )
    };
    let long: Vec<String> = (0..3).map(|i| format!("{i}{}", "x".repeat(299))).collect();
    // The Job Template, the attachments, their labels, and the errors.
    type Row<'a> = (String, Vec<String>, Vec<Option<&'a str>>, Vec<String>);
    let rows: [(&str, Row); 5] = [
        (
            "a missing environment names the attached documents",
            (
                required(),
                vec![
                    CONDA.to_string(),
                    CONDA.replace("  name: Conda\n", "  name: Other\n"),
                ],
                vec![None, Some("queue/other.yaml")],
                vec![missing_entry(
                    "JobTemplate -> steps[0] -> dependencies[1] -> environment",
                    "Docker",
                    &["EnvironmentTemplate[0]", "queue/other.yaml"],
                )],
            ),
        ),
        (
            "an ambiguous entry is reported once",
            (
                jt(r#"steps:
- name: A
  dependencies: [{environment: Q, parameters: {R: 1, Bad: 2}}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![failing_copy.clone(), failing_copy.clone(), failing_copy],
                vec![],
                vec![ambiguous(
                    "JobTemplate -> steps[0] -> dependencies[0] -> environment",
                    "Q",
                    &[
                        "EnvironmentTemplate[0]",
                        "EnvironmentTemplate[1]",
                        "EnvironmentTemplate[2]",
                    ],
                )],
            ),
        ),
        (
            "ambiguous attachments with a required parameter",
            (
                jt(r#"steps:
- name: A
  script: {actions: {onRun: {command: x}}}
"#),
                vec![required_x.clone(), required_x],
                vec![Some("a.yaml"), Some("b.yaml")],
                vec![unreachable("a.yaml"), unreachable("b.yaml")],
            ),
        ),
        (
            "a step that cannot reach an attachment is told why",
            (
                jt(r#"steps:
- name: A
  stepEnvironments: [{name: X, variables: {Q: r}}]
  script: {actions: {onRun: {command: x}}}
- name: B
  script: {actions: {onRun: {command: x}}}
- name: C
  stepEnvironments: [{name: X, enableIf: false, variables: {Q: r}}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![hidden],
                vec![],
                vec![
                    hidden_at(0),
                    at(
                        "JobTemplate -> steps[1]",
                        &missing_attached_parameters_message("B", "'S' of Environment 'X' (EnvironmentTemplate[0])"),
                    ),
                    hidden_at(2),
                ],
            ),
        ),
        (
            "lists of attachments are capped",
            (
                jt(r#"steps:
- name: S
  dependencies: [{environment: Missing}, {environment: Conda}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![CONDA.to_string(), CONDA.to_string(), CONDA.to_string()],
                long.iter().map(|l| Some(l.as_str())).collect(),
                vec![
                    format!(
                        "JobTemplate -> steps[0] -> dependencies[0] -> environment:\n\tnames Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and none of the attached Environment Templates ({}, and 2 more) defines it. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).",
                        long[0]
                    ),
                    format!(
                        "JobTemplate -> steps[0] -> dependencies[1] -> environment:\n\tnames Environment 'Conda', which 3 attached Environment Templates define ({}, and 2 more); an entry must match exactly one (Template Schemas §3.2.1 item 3).",
                        long[0]
                    ),
                ],
            ),
        ),
    ];
    table(&rows, |(jt, envs, labels, expected)| {
        let envs: Vec<&str> = envs.iter().map(String::as_str).collect();
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        let err = create_labelled(&submission(jt, &envs, &[]), labels).unwrap_err();
        assert_errors(&err.to_string(), "Submission", &expected);
    });
}

#[test]
fn an_ambiguous_entry_in_a_later_step_gets_no_values_there() {
    // Only S1 names the ambiguous Gpu, so only S1's Sessions skip its
    // values and host requirements: the copies' GPU minimum does not
    // conflict with S1's maximum, and only the ambiguity is reported.
    let jt = format!(
        "{HEAD}steps:\n- name: S0\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S1\n  dependencies: [{{environment: Gpu}}]\n  hostRequirements: {{amounts: \
         [{{name: amount.worker.gpu, max: 1}}]}}\n  script: {{actions: {{onRun: {{command: \
         x}}}}}}\n"
    );
    // Gpu declares a parameter, so job creation gives a Step whose entry
    // for it is ambiguous no values for it, and skips its requirements.
    let gpu = env(
        "name: Gpu, envParameterDefinitions: [{name: N, type: INT, default: 2}], \
         hostRequirements: {amounts: [{name: amount.worker.gpu, min: 2}]}",
    );
    let gpu_ambiguous = &ambiguous(
        "JobTemplate -> steps[1] -> dependencies[0] -> environment",
        "Gpu",
        &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
    );
    check_err_same_as_create(&jt, &[&gpu, &gpu], &[gpu_ambiguous]);
}

#[test]
fn an_attached_environment_named_like_a_job_environment_is_unreachable() {
    let jt = &jt(r#"jobEnvironments:
- name: Conda
  envParameterDefinitions: [{name: Mine, type: STRING, default: m}]
  variables: {V: v}
steps:
- name: S
  dependencies: [{environment: Conda, parameters: {Mine: s}}]
  script: {actions: {onRun: {command: x}}}
"#);
    // Non-empty Packages, so the sample's enableIf enters the attachment.
    let s = submission(jt, &[CONDA], &[("CondaPackages", "p")]);
    let (job, warnings) = combined(&s);
    assert_eq!(
        warnings,
        ["EnvironmentTemplate[0] -> environment -> name: Environment 'Conda' has the same name as a jobEnvironments entry of the Job Template, so no 'environment:' dependency of the Job Template can reach it (Template Schemas §3.2.1 item 4)."]
    );
    // The entry goes to the Job Environment; the attachment keeps its
    // defaults.
    assert_eq!(
        rendered_values(&job.steps[0]),
        [
            "EnvironmentTemplate[0]/Conda: Channels=string:conda-forge, Packages=string:p",
            "JobTemplate/Conda: Mine=string:s",
        ]
    );
    // Equality keys values on (document, environment), so the two
    // same-named Environments stay apart.
    let step = &job.steps[0];
    assert!(step.environment_parameters_equal(&step.clone()));
    let mut other = step.clone();
    other.environment_parameters.as_mut().unwrap().swap(0, 1);
    assert!(step.environment_parameters_equal(&other));
}

#[test]
fn an_unreachable_on_request_attachment_is_not_an_error() {
    // Named like a Job Environment, so no entry can request it; no Session
    // enters it, so its parameter without a default needs no value.
    let jt = requests_ext().replace(
        "environment: Ext, parameters: {Product: maya}",
        "environment: Own",
    );
    let env = attached_env(
        "Own",
        "ON_REQUEST",
        "  envParameterDefinitions: [{name: Product, type: STRING}]\n  variables: {V: v}\n",
    );
    let created = create_ok(&jt, &[&env], &[]);
    assert_eq!(
        check_ok(&jt, &[&env]),
        ["EnvironmentTemplate[0] -> environment -> name: Environment 'Own' has the same name as a jobEnvironments entry of the Job Template, so no 'environment:' dependency of the Job Template can reach it (Template Schemas §3.2.1 item 4)."]
    );
    assert_eq!(
        entered_unless_every(&created.job, &created.job.steps[0]),
        Some(vec![job_env_ref("Own")])
    );
}

// ── §3.2 constraints 5 to 7 over the combined Job ────────────────────

/// §3.2 constraints 5 to 7 over the combined Job (§3.2.1, last
/// paragraph), and the caps on their messages. The rows: every Step must
/// supply an attached parameter without a default, and a Step supplying
/// some is told only the rest; an `ALWAYS` attachment applies to every
/// Step, so one that does not request it must supply it too; the
/// missing-parameters list spans
/// attachments and stops at 50 names, saying how many more; with 50
/// parameters of 500-character names, one name fills most of the
/// 512-character list, so each list shows one name and "and N more"; and
/// external values are checked against the definitions, reported Step by
/// Step and within an entry in the Environment's definition order, where a
/// relative `Dir` is no error (§4.5 item 3).
#[test]
fn constraints_5_to_7_over_the_combined_job() {
    let (a, an) = many_params_env("A", 'a', 30, 3);
    let (b30, bn) = many_params_env("B", 'b', 30, 3);
    let (b21, _) = many_params_env("B", 'b', 21, 3);
    let (long, names) = many_params_env("E", 'n', 50, 500);
    let label = "'E' (EnvironmentTemplate[0])";
    let fifty = |more: usize| {
        at(
            "JobTemplate -> steps[0]",
            &missing_attached_parameters_message(
                "S",
                &format!(
                    "{} of Environment 'A' (EnvironmentTemplate[0]); {} of Environment 'B' \
                 (EnvironmentTemplate[1]); and {more} more",
                    quoted(&an),
                    quoted(&bn[..20])
                ),
            ),
        )
    };
    let rows = [
        (
            "every step must supply",
            (
                jt(r#"steps:
- name: A
  dependencies: [{environment: License, parameters: {Seats: 2, Server: s}}]
  script: {actions: {onRun: {command: x}}}
- name: B
  dependencies: [{environment: License, parameters: {Seats: 2}}]
  script: {actions: {onRun: {command: x}}}
- name: C
  script: {actions: {onRun: {command: x}}}
"#),
                vec![seats_env()],
                vec![
                    at(
                        "JobTemplate -> steps[1]",
                        &missing_attached_parameters_message("B", "'Server' of Environment 'License' (EnvironmentTemplate[0])"),
                    ),
                    at(
                        "JobTemplate -> steps[2]",
                        &missing_attached_parameters_message("C", 
                            "'Seats', 'Server' of Environment 'License' (EnvironmentTemplate[0])",
                        ),
                    ),
                ],
            ),
        ),
        (
            "an ALWAYS attachment applies to every Step",
            (
                requests_ext(),
                vec![ext_attachment("ALWAYS")],
                vec![ext_missing(1, "Plain")],
            ),
        ),
        (
            "the list stops at 50 names",
            (
                [PLAIN_HEAD, STEP].concat(),
                vec![a.clone(), b30],
                vec![fifty(10)],
            ),
        ),
        (
            "the list stops at 50 names, one more",
            (
                [PLAIN_HEAD, STEP].concat(),
                vec![a.clone(), b21],
                vec![fifty(1)],
            ),
        ),
        (
            "long names",
            (
                r#"
specificationVersion: jobtemplate-2023-09
extensions: [ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]
name: J
steps:
- name: S
  dependencies: [{environment: E, parameters: {Zbad1: x, Zbad2: y}}]
  script: {actions: {onRun: {command: x}}}
"#
                .to_string(),
                vec![long],
                vec![
                    undeclared(
                        "JobTemplate -> steps[0] -> dependencies[0]", "S",
                        "Zbad1",
                        label,
                        &format!("{}, and 49 more", names[0]),
                    ),
                    format!(
                        "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> \
                         Zbad2:\n\tStep 'S' supplies parameter 'Zbad2' to Environment {label}, which \
                         declares no such parameter."
                    ),
                    at(
                        "JobTemplate -> steps[0]",
                        &missing_attached_parameters_message("S", &format!(
                            "'{}' of Environment {label}; and 49 more",
                            names[0]
                        )),
                    ),
                ],
            ),
        ),
        (
            "external values are checked against the definitions",
            (
                jt(r#"steps:
- name: S
  dependencies:
  - environment: Typed
    parameters: {N: 0, On: maybe, Mounts: "x{{ 1 }}", Dir: relative}
  script: {actions: {onRun: {command: x}}}
- name: T
  dependencies:
  - environment: Typed
    parameters: {Mounts: ["{{RawParam.X}}"], N: "{{ 'abc' }}"}
  script: {actions: {onRun: {command: x}}}
"#),
                vec![typed_env()],
                vec![
                    below_minimum(
                        "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> N",
                        "N",
                        0,
                        1,
                    ),
                    "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> On:\n\tis not a valid BOOL value: Invalid bool value: 'maybe'".to_string(),
                    "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> Mounts:\n\ta LIST[PATH] parameter has no string form, so a format-string value for it must be a single '{{ }}' expression.".to_string(),
                    "JobTemplate -> steps[1] -> dependencies[0] -> parameters -> N:\n\tcould not be resolved as a value of type INT: Cannot convert 'abc' to int: invalid digit found in string".to_string(),
                    "JobTemplate -> steps[1] -> dependencies[0] -> parameters -> Mounts[0]:\n\tthe elements of a list literal are literals, not format strings. Write the whole value as one '{{ }}' expression, for example '{{ [RawParam.Dir] }}'.".to_string(),
                ],
            ),
        ),
    ];
    table(&rows, |(jt, envs, expected)| {
        let envs: Vec<&str> = envs.iter().map(String::as_str).collect();
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        create_err(jt, &envs, &[], "Submission", &expected);
    });
}

#[test]
fn an_attached_environment_applies_whatever_its_enable_if() {
    // An attached BY_DEFAULT Environment whose enableIf is false
    // still applies to A, which must supply Product.
    let env = [
        ENV_HEAD,
        "environment:\n  name: Lic\n  enableIf: \"Param.F and false\"\n  \
               envParameterDefinitions: [{name: Product, type: STRING}]\n  variables: {V: x}\n",
    ]
    .concat();
    let env = env.replace(
        "environment:\n",
        "parameterDefinitions: [{name: F, type: BOOL, default: true}]\nenvironment:\n",
    );
    let jt = &jt("steps:\n- name: A\n  script: {actions: {onRun: {command: x}}}\n");
    let missing = at(
        "JobTemplate -> steps[0]",
        &missing_attached_parameters_message(
            "A",
            "'Product' of Environment 'Lic' (EnvironmentTemplate[0])",
        ),
    );
    check_err_and_create_err(jt, &[&env], &[&missing], &[&missing]);
}

// ── §3.2.2: the attached Environments' effective values ──────────────

/// §3.2.1 items 1, 3 and 5 and §3.2.2: each Step's effective values of the
/// attached Environments, with no warning. The rows: a Job Template without
/// `ENV_PARAMS` takes every default (RFC Backward compatibility bullet 3:
/// the extension applies to its own document); an entry resolves to the
/// attachment it names, not the first; two same-named attachments that no
/// entry names are both kept (no error unless an entry names the
/// ambiguous name), with non-empty `Packages` so the sample's enableIf
/// enters both and the second copy without the sample's exclusiveGroup,
/// which would supersede it (§4 item 7); an attachment named like one
/// Step's Step Environment is reached by the other Steps; external values
/// resolve in the Step's template scope (`let`, a relative PATH joined
/// with the template directory); literal values of each type convert; a
/// default uses its own document's extensions (EXPR only in the
/// Environment Template), and a URI PATH value is used as given (§4.5
/// item 3); a default may read `Job.Name`, the resolved name, also with a
/// Job Template that does not list `ENV_PARAMS` (§4.5 item 1, §7.3.2); and
/// path operations, in a default, an entry value and a `let`, use
/// POSIX rules because these are TEMPLATE-scope fields (Expression
/// Language §1.2.1), so a Windows drive path is one POSIX path name.
#[test]
fn the_effective_values_of_attached_environments() {
    let named = |name: &str, param: &str, default: i64| {
        format!(
            "{ENV_HEAD}environment:\n  name: {name}\n  envParameterDefinitions: [{{name: \
             {param}, type: INT, default: {default}}}]\n  variables: {{V: v}}\n"
        )
    };
    let ungrouped = CONDA.replace("  exclusiveGroup: SoftwareProvider\n", "");
    assert_ne!(ungrouped, CONDA);
    // The Job Template, the attachments, the Job Parameter values, and each
    // Step's expected values.
    type Row<'a> = (
        String,
        Vec<String>,
        &'a [(&'a str, &'a str)],
        &'a [&'a [&'a str]],
    );
    let rows: [(&str, Row); 10] = [
        (
            "a job template without ENV_PARAMS takes every default",
            (
                [PLAIN_HEAD, STEP].concat(),
                vec![CONDA.to_string()],
                &[("CondaPackages", "numpy")],
                &[&["EnvironmentTemplate[0]/Conda: Channels=string:conda-forge, Packages=string:numpy"]],
            ),
        ),
        (
            "an entry resolves to the attachment it names",
            (
                jt(r#"steps:
- name: S
  dependencies: [{environment: B, parameters: {Y: "5"}}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![named("A", "X", 1), named("B", "Y", 2)],
                &[],
                &[&["EnvironmentTemplate[0]/A: X=int:1", "EnvironmentTemplate[1]/B: Y=int:5"]],
            ),
        ),
        (
            "two same-named attachments no entry names",
            (
                steps_for_conda().replace(
                    "  dependencies:\n  - environment: Conda\n    required: false\n    parameters: \
                     {Packages: \"colmap=3.11\"}\n",
                    "",
                ),
                vec![CONDA.to_string(), ungrouped.clone()],
                &[("CondaPackages", "p")],
                &[&[
                    "EnvironmentTemplate[0]/Conda: Channels=string:conda-forge, Packages=string:p",
                    "EnvironmentTemplate[1]/Conda: Channels=string:conda-forge, Packages=string:p",
                ]],
            ),
        ),
        (
            "an attachment named like a step environment",
            (
                jt(r#"steps:
- name: Own
  stepEnvironments:
  - {name: Conda, variables: {V: v}}
  script: {actions: {onRun: {command: x}}}
- name: Other
  dependencies: [{environment: Conda, parameters: {Packages: other}}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![CONDA.to_string()],
                &[("CondaPackages", "p")],
                &[
                    &["EnvironmentTemplate[0]/Conda: Channels=string:conda-forge, Packages=string:p"],
                    &["EnvironmentTemplate[0]/Conda: Channels=string:conda-forge, Packages=string:other"],
                ],
            ),
        ),
        (
            "the frozen step scope",
            (
                jt(r#"parameterDefinitions:
- {name: Work, type: PATH, default: work}
- {name: Count, type: INT, default: 3}
steps:
- name: S
  let: ["n = Param.Count * 2"]
  dependencies:
  - environment: Typed
    parameters: {N: "{{ n }}", On: "yes", Mounts: "{{ [RawParam.Work, '/scratch'] }}", Dir: "{{RawParam.Work}}/bin"}
  script: {actions: {onRun: {command: x}}}
"#),
                vec![typed_env()],
                &[],
                &[&["EnvironmentTemplate[0]/Typed: Dir=path:/templates/work/bin, Mounts=list[path]:[\"/templates/work\",\"/scratch\"], N=int:6, On=bool:true"]],
            ),
        ),
        (
            "literal values convert",
            (
                jt(r#"steps:
- name: S
  dependencies: [{environment: E, parameters: {F: 1.5, N: 2, S: t, P: /q}}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![[
                    ENV_HEAD,
                    r#"environment:
  name: E
  envParameterDefinitions:
  - {name: F, type: FLOAT, default: 1}
  - {name: N, type: INT, default: 1}
  - {name: S, type: STRING, default: s}
  - {name: P, type: PATH, default: /p}
  variables: {V: v}
"#,
                ]
                .concat()],
                &[],
                &[&["EnvironmentTemplate[0]/E: F=float:1.5, N=int:2, P=path:/q, S=string:t"]],
            ),
        ),
        (
            "a default uses its own document's extensions",
            (
                [PLAIN_HEAD, STEP].concat(),
                vec![[
                    ENV_HEAD,
                    r#"parameterDefinitions: [{name: Base, type: INT, default: 4}]
environment:
  name: E
  envParameterDefinitions:
  - {name: Twice, type: INT, default: "{{ Param.Base * 2 }}"}
  - {name: Uri, type: PATH, default: "s3://b/k"}
  variables: {V: v}
"#,
                ]
                .concat()],
                &[],
                &[&["EnvironmentTemplate[0]/E: Twice=int:8, Uri=path:s3://b/k"]],
            ),
        ),
        (
            "a default reads Job.Name",
            (
                r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR]
name: "J{{Param.N}}"
parameterDefinitions: [{name: N, type: INT, default: 7}]
steps:
- name: S
  script: {actions: {onRun: {command: x}}}
"#
                .to_string(),
                vec![[
                    ENV_HEAD,
                    r#"environment:
  name: E
  envParameterDefinitions: [{name: T, type: STRING, default: "job-{{Job.Name}}"}]
  variables: {V: "{{Env.Param.T}}"}
"#,
                ]
                .concat()],
                &[],
                &[&["EnvironmentTemplate[0]/E: T=string:job-J7"]],
            ),
        ),
        (
            "posix path operations",
            (
                jt(r#"parameterDefinitions: [{name: Base, type: STRING, default: 'D:\out'}]
steps:
- name: S
  dependencies: [{environment: Ext, parameters: {Given: "{{ path(Param.Base) / 'run' }}"}}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![[
                    ENV_HEAD,
                    r#"parameterDefinitions: [{name: Root, type: STRING, default: 'C:\data\proj'}]
environment:
  name: Ext
  envParameterDefinitions:
  - {name: Sub, type: PATH, default: "{{ path(Param.Root) / 'sub' }}"}
  - {name: Up, type: PATH, default: "{{ path(Param.Root).parent }}"}
  - {name: Given, type: PATH, default: 'C:\x'}
  variables: {V: v}
"#,
                ]
                .concat()],
                &[],
                &[&[r"EnvironmentTemplate[0]/Ext: Given=path:D:\out/run, Sub=path:C:\data\proj/sub, Up=path:."]],
            ),
        ),
        (
            "a posix path let binding",
            (
                jt(r#"parameterDefinitions: [{name: Root, type: STRING, default: 'D:\out'}]
steps:
- name: S
  let: ["p = path(Param.Root) / 'run'"]
  dependencies: [{environment: Ext, parameters: {A: "{{ p.parent / 'y' }}"}}]
  script: {actions: {onRun: {command: x}}}
"#),
                vec![[
                    ENV_HEAD,
                    r#"environment:
  name: Ext
  envParameterDefinitions: [{name: A, type: PATH, default: 'C:\a'}]
  variables: {V: v}
"#,
                ]
                .concat()],
                &[],
                &[&[r"EnvironmentTemplate[0]/Ext: A=path:D:\out/y"]],
            ),
        ),
    ];
    table(&rows, |(jt, envs, params, steps)| {
        let envs: Vec<&str> = envs.iter().map(String::as_str).collect();
        let (job, warnings) = combined(&submission(jt, &envs, params));
        assert_eq!(warnings, Vec::<String>::new());
        for (i, want) in steps.iter().enumerate() {
            assert_eq!(rendered_values(&job.steps[i]), *want, "step {i}");
        }
    });
}

#[test]
fn an_attached_environment_freezes_the_job_parameters_and_job_name_with_expr() {
    let env = |exts: &str, vars: &str| {
        format!(
            "specificationVersion: environment-2023-09\nextensions: [{exts}]\n\
             parameterDefinitions: [{{name: Q, type: STRING, default: q}}]\n\
             environment:\n  name: E\n  variables: {{{vars}}}\n"
        )
    };
    let jt = r#"
specificationVersion: jobtemplate-2023-09
name: TheJob
steps:
- name: S
  script: {actions: {onRun: {command: x}}}
"#;
    let names = |e: &str| -> Vec<String> {
        let s = submission(jt, &[e], &[]);
        let applied = s.create().unwrap();
        applied.job.job_environments.as_ref().unwrap()[0]
            .resolved_symtab
            .as_ref()
            .unwrap()
            .as_value()
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let value = &e["value"];
                format!(
                    "{}={}",
                    e["name"].as_str().unwrap(),
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_string)
                )
            })
            .collect()
    };
    assert_eq!(
        names(&env("EXPR", r#"A: "{{Param.Q}}", B: "{{Job.Name}}""#)),
        ["Job.Name=TheJob", "Param.Q=q"]
    );
    // Only the symbols the Environment references are frozen, so one that
    // reads no `Job.*` freezes none, whatever its document lists.
    assert_eq!(
        names(&env("ENV_PARAMS, EXPR", r#"A: "{{Param.Q}}""#)),
        ["Param.Q=q"]
    );
    // The attachment is converted under its own profile, which lists
    // `EXPR` and `ENV_PARAMS`, so `Job.EnvNames` is bound, though the Job
    // Template lists neither.
    assert_eq!(
        names(&env("ENV_PARAMS, EXPR", r#"A: "{{Job.EnvNames[0]}}""#)),
        [r#"Job.EnvNames=["E"]"#]
    );
}

#[test]
fn an_attachment_is_evaluated_with_posix_paths_under_the_callers_limits() {
    let env = &[
        ENV_HEAD,
        r#"environment:
  name: E
  envParameterDefinitions:
  - {name: Big, type: STRING, default: "{{ 'ab' * 50 }}"}
  - {name: P, type: PATH, default: "{{ path('C:/tools') / 'bin' }}"}
  variables: {V: v}
"#,
    ]
    .concat();
    let jt = &[PLAIN_HEAD, STEP].concat();
    let s = submission(jt, &[env], &[]);
    // The attachment's format strings are TEMPLATE-scope fields, so they
    // evaluate with POSIX semantics (Expression Language §1.2.1): `/` joins.
    let job = s.create().unwrap().job;
    assert_eq!(
        rendered_values(&job.steps[0]),
        [format!(
            "EnvironmentTemplate[0]/E: Big=string:{}, P=path:C:/tools/bin",
            "ab".repeat(50)
        )]
    );
    // The caller's evaluation budget applies to the attachment.
    let limits = openjd_model::CallerLimits {
        max_eval_memory_bytes: Some(10),
        ..Default::default()
    };
    let err = s
        .create_with(&[], &template_ctx(&s.jt).with_caller_limits(limits))
        .unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[
            "EnvironmentTemplate[0] -> environment -> envParameterDefinitions[0] -> default:\n\tfor Step 'S', which does not supply this parameter: could not be resolved as a value of type STRING: Expression memory usage (72 bytes) exceeded limit (10 bytes)\n  'ab' * 50\n  ^~~~",
            "EnvironmentTemplate[0] -> environment -> envParameterDefinitions[1] -> default:\n\tfor Step 'S', which does not supply this parameter: could not be resolved as a value of type PATH: Expression memory usage (72 bytes) exceeded limit (10 bytes)\n  path('C:/tools') / 'bin'\n       ^~~~~~~~~~",
        ],
    );
}

// ── The combined Job: JobView and Document ────────────────────────

#[test]
fn combined_job_environments_are_attachments_then_the_jobs_own() {
    let jt = &[
        PLAIN_HEAD,
        r#"jobEnvironments:
- {name: Own1, variables: {V: v}}
- {name: Own2, variables: {V: v}}
steps:
- name: S
  script: {actions: {onRun: {command: x}}}
"#,
    ]
    .concat();
    let s = submission(jt, &[CONDA], &[]);
    let applied = s.create().unwrap();
    assert_eq!(
        applied.environment_documents,
        [
            Document::environment_template(0, None),
            Document::JobTemplate,
            Document::JobTemplate
        ]
    );
    let job = applied.job;
    let names: Vec<&str> = job
        .job_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, ["Conda", "Own1", "Own2"]);
}

#[test]
fn with_nothing_to_combine_the_job_is_unchanged() {
    let jt = &[PLAIN_HEAD, STEP].concat();
    let s = submission(jt, &[], &[]);
    let applied = s.create().unwrap();
    assert_eq!(applied.environment_documents, []);
    let job = applied.job;
    assert_eq!(job.job_environments, None);
    assert_eq!(job.steps[0].environment_parameters, None);
    assert_eq!(entered_unless_every(&job, &job.steps[0]), None);
    assert_eq!(
        job,
        openjd_model::create_job(&s.jt, &s.params, &template_ctx(&s.jt)).unwrap()
    );
}

#[test]
fn an_attachments_label_names_its_document_everywhere() {
    let jt = steps_for_conda().replace("{Packages: \"colmap=3.11\"}", "{Nope: x}");
    let s = submission(&jt, &[CONDA], &[]);
    let err = s
        .create_with(&["q.yaml"], &template_ctx(&s.jt))
        .unwrap_err();
    assert_errors(
        &err.to_string(),
        "Submission",
        &[&undeclared(
            "JobTemplate -> steps[0] -> dependencies[0]",
            "Solve",
            "Nope",
            "'Conda' (q.yaml)",
            "Packages, Channels",
        )],
    );
    let s = submission(&steps_for_conda(), &[CONDA], &[]);
    let applied = s.create_with(&["q.yaml"], &template_ctx(&s.jt)).unwrap();
    let labelled = Document::environment_template(0, Some("q.yaml"));
    assert_eq!(
        applied.environment_documents,
        std::slice::from_ref(&labelled)
    );
    assert_eq!(
        applied.job.steps[0]
            .environment_parameters
            .as_ref()
            .unwrap()[0]
            .document,
        labelled
    );
    assert_eq!(labelled.to_string(), "q.yaml");
    assert_eq!(
        Document::environment_template(3, None).to_string(),
        "EnvironmentTemplate[3]"
    );
    assert_eq!(Document::JobTemplate.to_string(), "JobTemplate");
    assert_eq!(
        serde_json::to_value(&labelled).unwrap(),
        serde_json::json!({"kind": "EnvironmentTemplate", "index": 0, "label": "q.yaml"})
    );
}

#[test]
fn attaching_by_from_has_no_label() {
    let env = env_ok(CONDA);
    let attached: AttachedEnvironmentTemplate<'_> = (&env).into();
    assert_eq!(attached.label, None);
    assert_eq!(attached.with_label("l").label, Some("l"));
}

#[test]
fn the_combined_job_round_trips_through_serde() {
    let s = submission(&steps_for_conda(), &[CONDA], &[]);
    let (job, _) = combined(&s);
    let json = serde_json::to_string(&job.steps[0]).unwrap();
    let back: openjd_model::job::Step = serde_json::from_str(&json).unwrap();
    assert_eq!(back, job.steps[0]);
}

#[test]
fn serde_form_of_documents() {
    assert_eq!(
        serde_json::to_string(&Document::environment_template(0, None)).unwrap(),
        r#"{"kind":"EnvironmentTemplate","index":0}"#
    );
}
