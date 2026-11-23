// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS`: an Environment's `exclusiveGroup` (Template Schemas §4 item
//! 7).
//!
//! For each Step, of the Environments its Sessions would enter that share a
//! group and whose `enableIf` is not `false` for it, only the first in the
//! Job's Environment order (attached ones first, then the Job Template's
//! own) is entered. The others are superseded, which disables them for the
//! Step (§3.2.2): the Step's values for them are not checked, though an
//! entry's keys still are. A superseded Environment still applies to the
//! Step, so it is still held to constraint 7 (§3.2 constraint 7), checked
//! at §7.4.1 step 5, before the group is decided. Job creation takes the
//! group's members in order, and once one is entered does not evaluate the
//! later ones' `enableIf` for the Step (§7.4.1 step 6), before the value
//! checks (step 7). Before then, a grouped Environment is known to be
//! entered only when every earlier one of its group is known not to be (§4,
//! after item 10), so the Job Template alone, whose attachments are not
//! known, never counts a grouped Job Environment as entered for its value
//! checks; template validation still holds it to constraint 7.

use openjd_model::job::{AttributeRequirement, HostRequirements};
use openjd_model::{CallerLimits, ValidationContext};

use crate::env_params_common::{
    ambiguous, assert_errors, assert_message, at, below_minimum, c7, c7_attached, check, check_err,
    check_err_same_as_create, check_ok, create, create_err, create_ok, entered, env, env_err,
    env_ok, failing, job_err, job_ok, left_out, model, not_allowed, rendered_values, submission,
    table, template_ctx, two_wrap_layers, undeclared, unreachable_ambiguous, unreachable_by_name,
    EVERY_SESSION, FAILING, HEAD, STEP, UNDECLINED, UNDECLINED_PLAIN, WHATEVER, WRAP,
};

/// The constraint 7 error at `path` for Step 0 missing `P` of `label`,
/// for Job Environments (`job`) or attached ones.
fn missing(path: &str, job: bool, label: &str) -> String {
    missing_named(path, job, label, "P")
}

/// [`missing`] for parameter `name`.
fn missing_named(path: &str, job: bool, label: &str, name: &str) -> String {
    let missing = format!("'{name}' of Environment {label}");
    at(
        path,
        &if job {
            c7(&missing)
        } else {
            c7_attached(&missing)
        },
    )
}

/// The unreachable-attachment error for `U` at attachment `doc`.
fn unreachable_u(doc: usize) -> String {
    unreachable_by_name(doc, "U", "P", WHATEVER)
}

/// The unreachable-attachment error for the ambiguous `Amb` copy at
/// attachment `doc`, of two at `docs`, entered as `how` says.
fn unreachable_amb(doc: usize, docs: (usize, usize), how: &str) -> String {
    let [a, b] = [docs.0, docs.1].map(|d| format!("EnvironmentTemplate[{d}]"));
    unreachable_ambiguous(doc, "Amb", &[&a, &b], "P", how)
}

/// The ambiguous-entry error for `Amb` at Step `step`'s `dependencies[dep]`.
fn ambiguous_amb(step: usize, dep: usize, docs: (usize, usize)) -> String {
    let [a, b] = [docs.0, docs.1].map(|d| format!("EnvironmentTemplate[{d}]"));
    let path = format!("JobTemplate -> steps[{step}] -> dependencies[{dep}] -> environment");
    ambiguous(&path, "Amb", &[&a, &b])
}

const TYPED_ERROR: &str = "steps[0] -> dependencies[0] -> parameters -> N:\n\tcould not be \
                           resolved as a value of type INT: Cannot convert 'x' to int: invalid \
                           digit found in string";

/// Job Environments `A` and `B` in group `G` (when `a_group` and `b_group`
/// are set), `B` with a parameter `P` without a `default`, and `A` with
/// `enableIf: a_enable_if`.
fn a_and_b(a_group: &str, b_group: &str, a_enable_if: &str) -> String {
    format!(
        "{HEAD}jobEnvironments:\n\
         - {{name: A, exclusiveGroup: {a_group}, enableIf: {a_enable_if}, variables: {{V: a}}}}\n\
         - {{name: B, exclusiveGroup: {b_group}, envParameterDefinitions: [{{name: P, type: \
         STRING}}], variables: {{V: b}}}}\n{STEP}"
    )
}

const CONDA: &str = "name: Conda, activation: ON_REQUEST, exclusiveGroup: SoftwareProvider, \
                     envParameterDefinitions: [{name: Packages, type: STRING, default: ''}], \
                     enableIf: \"Env.Param.Packages != ''\"";
const DOCKER: &str = "name: Docker, activation: ON_REQUEST, exclusiveGroup: SoftwareProvider, \
                      envParameterDefinitions: [{name: Image, type: STRING}]";

/// A Step with optional entries for Conda (with `packages`) and Docker.
fn conda_and_docker(packages: &str) -> String {
    format!(
        "{HEAD}steps:\n- name: S\n  dependencies:\n  - {{environment: Conda, required: false, \
         parameters: {{Packages: '{packages}'}}}}\n  - {{environment: Docker, required: false, \
         parameters: {{Image: img}}}}\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

fn wrapping_env(body: &str) -> String {
    format!(
        "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, EXPR]\n\
         environment: {{{body}, {WRAP}}}\n"
    )
}

/// A Job Template whose grouped Job Environment J declares a PATH `D`,
/// with C, ungrouped, before it, and a Step that names C then J with
/// `D: value`.
fn grouped_path(value: &str) -> String {
    format!(
        "{HEAD}jobEnvironments:\n- {{name: C, variables: {{V: c}}}}\n- {{name: J, \
         exclusiveGroup: G, envParameterDefinitions: [{{name: D, type: PATH}}], variables: {{V: \
         j}}}}\nsteps:\n- name: S\n  dependencies: [{{environment: C}}, {{environment: J, \
         parameters: {{D: '{value}'}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

/// [`FAILING`], with a parameter `P` that has no default.
const FAILING_WITH_P: &str = "envParameterDefinitions: [{name: S, type: STRING, default: abc}, \
                              {name: P, type: STRING}], enableIf: \"int(Env.Param.S) > 0\"";

/// A Job Template with two Steps, S0 and S1, without entries.
fn two_plain_steps() -> &'static str {
    "steps:\n- name: S0\n  script: {actions: {onRun: {command: x}}}\n\
     - name: S1\n  script: {actions: {onRun: {command: x}}}\n"
}

/// Steps S0, which has no entries, and S1, whose entry for `env`
/// supplies `params`.
fn s0_and_s1_with(env: &str, params: &str) -> String {
    format!(
        "steps:\n- name: S0\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
         - name: S1\n  dependencies: [{{environment: {env}, parameters: {{{params}}}}}]\n  \
         script: {{actions: {{onRun: {{command: x}}}}}}\n"
    )
}

// ── §4 item 7: the field ─────────────────────────────────────────────

/// A document template validation decodes.
enum Doc {
    Job(String),
    Env(String),
}

/// §4 item 7 and §7.1: where `exclusiveGroup` may be, and what it may be.
/// A row with no expected errors is accepted.
#[test]
fn the_field() {
    use Doc::{Env, Job};
    let gate = "exclusiveGroup on an Environment requires the ENV_PARAMS extension.";
    // JT-188, §7.1: `[A-Za-z_][A-Za-z0-9_]*`, at most 64 characters
    // without FEATURE_BUNDLE_1, and 512 with it.
    let group = |group: &str| {
        Job(format!(
            "{HEAD}jobEnvironments:\n- {{name: A, exclusiveGroup: '{group}', variables: {{V: \
             x}}}}\n{STEP}"
        ))
    };
    let bundled = |group: &str| {
        Job(format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, EXPR, \
             FEATURE_BUNDLE_1]\nname: J\njobEnvironments:\n- {{name: A, exclusiveGroup: \
             '{group}', variables: {{V: x}}}}\n{STEP}"
        ))
    };
    let bad = |group: &str, max: usize| {
        vec![format!(
            "jobEnvironments[0] -> exclusiveGroup:\n\t'{group}' is not a valid exclusiveGroup: \
             it must match [A-Za-z_][A-Za-z0-9_]* and be at most {max} characters (Template \
             Schemas §7.1)."
        )]
    };
    // ET-49, constraint 1.
    let always = |path: &str| {
        vec![format!(
            "{path} -> exclusiveGroup:\n\tEnvironment 'A' has activation ALWAYS, which cannot \
             be disabled, so it must not have an exclusiveGroup (Template Schemas §4 item 7 \
             constraint 1)."
        )]
    };
    let ok = Vec::new;
    let g = |n: usize| "G".repeat(n);
    table(
        &[
            (
                "needs ENV_PARAMS in a Job Template",
                (
                    Job(
                        "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR]\nname: J\n\
                         jobEnvironments:\n- {name: A, exclusiveGroup: G, variables: {V: x}}\n\
                         steps:\n- name: S\n  stepEnvironments:\n  - {name: L, exclusiveGroup: \
                         G, variables: {V: x}}\n  script: {actions: {onRun: {command: x}}}\n"
                            .to_string(),
                    ),
                    vec![
                        format!("jobEnvironments[0] -> exclusiveGroup:\n\t{gate}"),
                        format!("steps[0] -> stepEnvironments[0] -> exclusiveGroup:\n\t{gate}"),
                    ],
                ),
            ),
            (
                "needs ENV_PARAMS in an Environment Template",
                (
                    Env("specificationVersion: environment-2023-09\n\
                         environment: {name: A, exclusiveGroup: G, variables: {V: x}}\n"
                        .to_string()),
                    vec![format!("environment -> exclusiveGroup:\n\t{gate}")],
                ),
            ),
            (
                // JT-187.
                "not on a stepEnvironments entry",
                (
                    Job(format!(
                        "{HEAD}steps:\n- name: S\n  stepEnvironments:\n  - {{name: L, \
                         exclusiveGroup: G, variables: {{V: x}}}}\n  script: {{actions: {{onRun: \
                         {{command: x}}}}}}\n"
                    )),
                    vec![
                        "steps[0] -> stepEnvironments[0] -> exclusiveGroup:\n\tis not permitted \
                         on a stepEnvironments entry, which only its own Step's Sessions enter."
                            .to_string(),
                    ],
                ),
            ),
            // ET-48: an Environment Template and a Job Environment may have one.
            (
                "on an Environment Template",
                (Env(env("name: A, exclusiveGroup: G")), ok()),
            ),
            (
                "on a Job Environment",
                (
                    Job(format!(
                        "{HEAD}jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: \
                         x}}}}\n{STEP}"
                    )),
                    ok(),
                ),
            ),
            (
                "with a space",
                (group("Software Provider"), bad("Software Provider", 64)),
            ),
            ("starting with a digit", (group("1G"), bad("1G", 64))),
            ("empty", (group(""), bad("", 64))),
            ("with a hyphen", (group("G-1"), bad("G-1", 64))),
            ("65 characters", (group(&g(65)), bad(&g(65), 64))),
            ("64 characters", (group(&g(64)), ok())),
            ("with an underscore and a digit", (group("_g1"), ok())),
            (
                "100 characters with FEATURE_BUNDLE_1",
                (bundled(&g(100)), ok()),
            ),
            (
                "512 characters with FEATURE_BUNDLE_1",
                (bundled(&g(512)), ok()),
            ),
            (
                "513 characters with FEATURE_BUNDLE_1",
                (bundled(&g(513)), bad(&g(513), 512)),
            ),
            (
                "not on an ALWAYS Environment Template",
                (
                    Env(env("name: A, activation: ALWAYS, exclusiveGroup: G")),
                    always("environment"),
                ),
            ),
            (
                "not on an ALWAYS Job Environment",
                (
                    Job(format!(
                        "{HEAD}jobEnvironments:\n- {{name: A, activation: ALWAYS, exclusiveGroup: \
                         G, variables: {{V: x}}}}\n{STEP}"
                    )),
                    always("jobEnvironments[0]"),
                ),
            ),
            (
                "on a BY_DEFAULT Environment",
                (
                    Env(env("name: A, activation: BY_DEFAULT, exclusiveGroup: G")),
                    ok(),
                ),
            ),
            (
                "on an ON_REQUEST Environment",
                (
                    Env(env("name: A, activation: ON_REQUEST, exclusiveGroup: G")),
                    ok(),
                ),
            ),
        ],
        |(doc, expected)| {
            let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
            match (doc, expected.is_empty()) {
                (Job(src), true) => drop(job_ok(src)),
                (Job(src), false) => job_err(src, &expected),
                (Env(src), true) => drop(env_ok(src)),
                (Env(src), false) => env_err(src, &expected),
            }
        },
    );
}

// ── The submissions the tables below run ─────────────────────────────

/// What `check_environment_templates` gives a [`Sub`].
enum Check {
    /// It passes.
    Ok,
    /// It fails with exactly these errors.
    Err(Vec<String>),
    /// It fails with exactly these errors, and job creation fails with the
    /// same text ([`check_err_same_as_create`]).
    SameAsCreate(Vec<String>),
}

/// What job creation gives a [`Sub`].
enum Created {
    /// It succeeds, and each [`Step`] holds.
    Steps(Vec<Step>),
    /// It fails with exactly these errors.
    Errors(Vec<String>),
    /// It fails with exactly this whole message.
    Message(String),
}

/// What job creation gives Step `index`: each part is checked when set.
#[derive(Default)]
struct Step {
    index: usize,
    /// [`entered`].
    entered: Option<Vec<&'static str>>,
    /// [`left_out`].
    left_out: Option<Vec<&'static str>>,
    /// [`rendered_values`].
    values: Option<Vec<&'static str>>,
    /// Its `environment_parameters` are `None`.
    no_values: bool,
    /// Its combined `host_requirements`.
    host_requirements: Option<Option<HostRequirements>>,
}

/// One submission, a Job Template and its attachments in order, without
/// Job Parameter values, and what each stage named for it gives. [`run`]
/// takes the stages in order, template validation of the Job Template
/// alone, then `check_environment_templates`, then job creation, and skips
/// a stage not named.
struct Sub {
    jt: String,
    envs: Vec<String>,
    /// Template validation: valid when empty, else these errors.
    valid: Option<Vec<String>>,
    check: Option<Check>,
    created: Option<Created>,
}

/// A [`Sub`] of `jt` with `envs` attached, naming no stage yet.
fn sub(jt: impl Into<String>, envs: &[&str]) -> Sub {
    Sub {
        jt: jt.into(),
        envs: strings(envs),
        valid: None,
        check: None,
        created: None,
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

impl Sub {
    /// Template validation accepts the Job Template.
    fn valid(mut self) -> Self {
        self.valid = Some(Vec::new());
        self
    }

    /// Template validation rejects the Job Template with exactly `errors`.
    fn invalid(mut self, errors: &[&str]) -> Self {
        self.valid = Some(strings(errors));
        self
    }

    /// `check_environment_templates` passes.
    fn check_ok(mut self) -> Self {
        self.check = Some(Check::Ok);
        self
    }

    /// `check_environment_templates` fails with exactly `errors`.
    fn check_err(mut self, errors: &[&str]) -> Self {
        self.check = Some(Check::Err(strings(errors)));
        self
    }

    /// `check_environment_templates` and job creation fail alike, with
    /// exactly `errors`.
    fn check_same_as_create(mut self, errors: &[&str]) -> Self {
        self.check = Some(Check::SameAsCreate(strings(errors)));
        self
    }

    /// Job creation fails with exactly `errors`.
    fn fails(mut self, errors: &[&str]) -> Self {
        self.created = Some(Created::Errors(strings(errors)));
        self
    }

    /// Job creation fails with exactly the whole `message`.
    fn message(mut self, message: impl Into<String>) -> Self {
        self.created = Some(Created::Message(message.into()));
        self
    }

    /// Job creation succeeds, and `set` says what Step `index` gets.
    fn step(mut self, index: usize, set: impl FnOnce(&mut Step)) -> Self {
        if !matches!(self.created, Some(Created::Steps(_))) {
            self.created = Some(Created::Steps(Vec::new()));
        }
        let Some(Created::Steps(steps)) = &mut self.created else {
            unreachable!()
        };
        let at = match steps.iter().position(|s| s.index == index) {
            Some(at) => at,
            None => {
                steps.push(Step {
                    index,
                    ..Default::default()
                });
                steps.len() - 1
            }
        };
        set(&mut steps[at]);
        self
    }

    /// Step `index` enters exactly `labels`.
    fn enters(self, index: usize, labels: &[&'static str]) -> Self {
        self.step(index, |s| s.entered = Some(labels.to_vec()))
    }

    /// Job creation leaves exactly `labels` out of Step `index`.
    fn leaves_out(self, index: usize, labels: &[&'static str]) -> Self {
        self.step(index, |s| s.left_out = Some(labels.to_vec()))
    }

    /// Step `index`'s effective values are exactly `values`.
    fn values(self, index: usize, values: &[&'static str]) -> Self {
        self.step(index, |s| s.values = Some(values.to_vec()))
    }

    /// Step `index` has no effective values.
    fn no_values(self, index: usize) -> Self {
        self.step(index, |s| s.no_values = true)
    }

    /// Step `index`'s combined host requirements are `hr`.
    fn host_requirements(self, index: usize, hr: Option<HostRequirements>) -> Self {
        self.step(index, |s| s.host_requirements = Some(hr))
    }
}

/// Run each stage `s` names, and check what it gives.
fn run(s: &Sub) {
    let envs = strs(&s.envs);
    match &s.valid {
        Some(errors) if errors.is_empty() => drop(job_ok(&s.jt)),
        Some(errors) => job_err(&s.jt, &strs(errors)),
        None => {}
    }
    match &s.check {
        Some(Check::Ok) => drop(check_ok(&s.jt, &envs)),
        Some(Check::Err(errors)) => check_err(&s.jt, &envs, model(envs.len()), &strs(errors)),
        Some(Check::SameAsCreate(errors)) => check_err_same_as_create(&s.jt, &envs, &strs(errors)),
        None => {}
    }
    match &s.created {
        Some(Created::Errors(errors)) => {
            create_err(&s.jt, &envs, &[], model(envs.len()), &strs(errors))
        }
        Some(Created::Message(message)) => assert_message(create(&s.jt, &envs, &[]), message),
        Some(Created::Steps(steps)) => {
            let created = create_ok(&s.jt, &envs, &[]);
            for step in steps {
                let i = step.index;
                let job_step = &created.job.steps[i];
                if let Some(labels) = &step.entered {
                    assert_eq!(entered(&created, i), *labels, "step {i}");
                }
                if let Some(labels) = &step.left_out {
                    assert_eq!(left_out(&created, i), *labels, "step {i}");
                }
                if let Some(values) = &step.values {
                    assert_eq!(rendered_values(job_step), *values, "step {i}");
                }
                if step.no_values {
                    assert_eq!(job_step.environment_parameters, None);
                }
                if let Some(hr) = &step.host_requirements {
                    assert_eq!(job_step.host_requirements, *hr);
                }
            }
        }
        None => {}
    }
}

// ── §3.2 constraint 7 at template validation for grouped Job Environments ───

/// §3.2 constraint 7 and §4, after item 10: without the Environment
/// Templates, an attached one of its group may come first, so no value
/// check is made for a grouped Job Environment until the Job is created.
/// Constraint 7 does not depend on the group, so template validation holds
/// the Environment to it, grouped or not and whatever its `enableIf`,
/// unless the Step's entry for it has an `enableIf` that is not known.
#[test]
fn template_validation_holds_a_grouped_job_environment_to_constraint_7_but_not_its_values() {
    let mut rows = Vec::new();
    {
        let first = a_and_b("H", "G", "true");
        let typed = format!(
            "{HEAD}jobEnvironments:\n- {{name: A, exclusiveGroup: G, envParameterDefinitions: \
             [{{name: N, type: INT}}], variables: {{V: a}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: A, parameters: {{N: '{{{{\"x\"}}}}'}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "a grouped Job Environment's missing value",
            sub(&first, &[]).invalid(&[&missing("steps[0]", true, "'B'")]),
        ));
        rows.push((
            "a grouped Job Environment's value of the wrong type, at job creation",
            sub(&typed, &[]).valid().fails(&[TYPED_ERROR]),
        ));
        rows.push((
            "an ungrouped Job Environment's missing value",
            sub(first.replace("exclusiveGroup: G, ", ""), &[])
                .invalid(&[&missing("steps[0]", true, "'B'")]),
        ));
    }
    {
        // With no attachment of its group, J is its group's first.
        let jt = |enable_if: &str, deps: &str| {
            format!(
                "{HEAD}jobEnvironments:\n- {{name: C, variables: {{V: c}}}}\n- {{name: J, \
                 exclusiveGroup: G, envParameterDefinitions: [{{name: P, type: STRING}}, {{name: Q, \
                 type: STRING}}], enableIf: {enable_if}, variables: {{V: j}}}}\n\
                 steps:\n- name: S\n{deps}  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        let both = missing_named("steps[0]", true, "'J'", "P', 'Q");
        rows.push((
            "no entry, an enableIf that reads its own parameter",
            sub(jt("\"Env.Param.P != ''\"", ""), &[]).invalid(&[&both]),
        ));
        rows.push((
            "no entry, an enableIf that reads Job.Name",
            sub(jt("\"Job.Name == 'other'\"", ""), &[]).invalid(&[&both]),
        ));
        rows.push((
            "an entry without an enableIf supplies P",
            sub(
                jt(
                    "\"Env.Param.P != ''\"",
                    "  dependencies: [{environment: J, parameters: {P: x}}]\n",
                ),
                &[],
            )
            .invalid(&[&missing_named("steps[0]", true, "'J'", "Q")]),
        ));
        // U is not entered (no entry requests it), so a wrong index into the
        // Step's states would read a state other than J's.
        let u = env("name: U, activation: ON_REQUEST");
        let deferred = jt(
            "\"Env.Param.P != ''\"",
            "  dependencies: [{environment: J, enableIf: \"Job.Name == 'J'\"}]\n",
        );
        rows.push((
            "an entry whose enableIf is an expression leaves it to job creation",
            sub(&deferred, &[&u]).check_ok().fails(&[&missing_named(
                "JobTemplate -> steps[0]",
                true,
                "'J'",
                "P', 'Q",
            )]),
        ));
    }
    table(&rows, run);
}

// ── §4 item 7 and §7.4.1 step 6 at job creation: Job Environments ────

/// §4 item 7 and §7.4.1 step 6 for Job Environments, for each Step: the
/// first member of a group whose `enableIf` does not disable it is
/// entered. The later ones are superseded, which disables them for the
/// Step (§3.2.2): their `enableIf` is not evaluated and their values are
/// not checked, but an entry's keys still are, and each still applies to
/// the Step, so it is held to §3.2 constraint 7. Only a `false` `enableIf`
/// lets the next member in: a failed one, or one that reads a missing
/// value, takes the group.
#[test]
fn only_the_first_job_environment_of_a_group_is_entered() {
    let mut rows = Vec::new();
    {
        // JB-152: B's values are not stored; the Step supplies its P.
        let jt = a_and_b("G", "G", "true").replace(
            STEP,
            "steps:\n- name: S\n  dependencies: [{environment: B, parameters: {P: p}}]\n  \
             script: {actions: {onRun: {command: x}}}\n",
        );
        rows.push((
            "the first is entered, the second superseded",
            sub(jt, &[])
                .enters(0, &["A"])
                .leaves_out(0, &["B"])
                .no_values(0),
        ));
        rows.push((
            "a superseded member's missing value",
            sub(a_and_b("G", "G", "true"), &[]).invalid(&[&missing("steps[0]", true, "'B'")]),
        ));
        // JB-153.
        rows.push((
            "a member of another group's missing value",
            sub(a_and_b("G", "H", "true"), &[]).invalid(&[&missing("steps[0]", true, "'B'")]),
        ));
    }
    {
        // B applies to the Step whatever A does, so it is held to
        // constraint 7; the Step supplies its P.
        let supplied = |a_enable_if: &str| {
            a_and_b("G", "G", a_enable_if).replace(
                STEP,
                "steps:\n- name: S\n  dependencies: [{environment: B, parameters: {P: p}}]\n  \
                 script: {actions: {onRun: {command: x}}}\n",
            )
        };
        let missing_b = missing("steps[0]", true, "'B'");
        let expression = "\"Job.Name == 'other'\"";
        rows.push((
            "after a member disabled by false, the next one's missing value",
            sub(a_and_b("G", "G", "false"), &[]).invalid(&[&missing_b]),
        ));
        rows.push((
            "after a member disabled by an expression, the next one's missing value",
            sub(a_and_b("G", "G", expression), &[]).invalid(&[&missing_b]),
        ));
        rows.push((
            "a member disabled by false does not supersede",
            sub(supplied("false"), &[])
                .enters(0, &["B"])
                .leaves_out(0, &["A"]),
        ));
        rows.push((
            "a member disabled by an expression does not supersede",
            sub(supplied(expression), &[])
                .enters(0, &["B"])
                .leaves_out(0, &["A"]),
        ));
    }
    {
        // §3.2.2: constraint 6 does not apply to a superseded member's
        // values, constraint 5 still applies to its entry.
        let jt = |params: &str| {
            format!(
                "{HEAD}jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n\
                 - {{name: B, exclusiveGroup: G, envParameterDefinitions: [{{name: N, type: INT, \
                 minValue: 5}}], variables: {{V: b}}}}\n\
                 steps:\n- name: S\n  dependencies: [{{environment: B, parameters: {params}}}]\n  \
                 script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        rows.push((
            "a superseded member's format string value is not checked",
            sub(jt("{N: '{{1}}'}"), &[]).enters(0, &["A"]),
        ));
        rows.push((
            "a superseded member's literal value is not checked",
            sub(jt("{N: 1}"), &[]).enters(0, &["A"]),
        ));
        rows.push((
            "a superseded member's entry keys are checked",
            sub(jt("{Q: 1}"), &[]).invalid(&[
                &undeclared("steps[0] -> dependencies[0]", "Q", "'B'", "N"),
                &missing_named("steps[0]", true, "'B'", "N"),
            ]),
        ));
    }
    {
        // A is entered (or undetermined); B, disabled, comes between it and
        // C. C stays superseded (or undetermined), so check does not check
        // C's value below its minimum; C applies to S, so S supplies its P.
        let jt = |a: &str| {
            format!(
                "{HEAD}jobEnvironments:\n- {{name: A, exclusiveGroup: G, {a}variables: {{V: a}}}}\n\
                 - {{name: B, exclusiveGroup: G, enableIf: false, variables: {{V: b}}}}\n\
                 - {{name: C, exclusiveGroup: G, envParameterDefinitions: [{{name: P, type: \
                 STRING}}, {{name: N, type: INT, minValue: 5, default: 5}}], variables: {{V: c}}}}\n\
                 steps:\n- name: S\n  dependencies: [{{environment: C, parameters: {{P: p, N: 1}}}}]\n  \
                 script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        rows.push((
            "a later disabled member does not clear an entered one",
            sub(jt(""), &[])
                .check_ok()
                .enters(0, &["A"])
                .leaves_out(0, &["B", "C"]),
        ));
        rows.push((
            "a later disabled member does not clear an undetermined one",
            sub(jt("enableIf: \"Job.Name == 'J'\", "), &[])
                .check_ok()
                .enters(0, &["A"])
                .leaves_out(0, &["B", "C"]),
        ));
    }
    {
        // A's enableIf reads its Q, which has no value, so it is not
        // evaluated (§7.4.1 step 6) and A is entered: B is superseded, so its
        // value below its minimum is not checked. S's entry for A has an
        // enableIf that reads Job.Name, so template validation leaves A to
        // job creation.
        let jt = |a_entry: &str| {
            format!(
                "{HEAD}jobEnvironments:\n\
                 - {{name: A, exclusiveGroup: G, envParameterDefinitions: [{{name: Q, type: STRING}}], \
                 enableIf: \"Env.Param.Q != ''\", variables: {{V: a}}}}\n\
                 - {{name: B, exclusiveGroup: G, envParameterDefinitions: [{{name: P, type: STRING}}, \
                 {{name: N, type: INT, minValue: 5, default: 5}}], variables: {{V: b}}}}\n\
                 steps:\n- name: S\n  dependencies: [{{environment: B, parameters: {{P: p, N: 1}}}}\
                 {a_entry}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        rows.push((
            "an enableIf that reads a missing value supersedes",
            sub(jt(", {environment: A, enableIf: \"Job.Name == 'J'\"}"), &[])
                .valid()
                .fails(&[&missing_named("steps[0]", true, "'A'", "Q")]),
        ));
        rows.push((
            "a member whose enableIf reads a missing value is held to constraint 7",
            sub(jt(""), &[]).invalid(&[&missing_named("steps[0]", true, "'A'", "Q")]),
        ));
    }
    {
        // JB-154: B's enableIf would fail.
        let jt = |a_enable_if: &str| {
            format!(
                "{HEAD}jobEnvironments:\n\
                 - {{name: A, exclusiveGroup: G, enableIf: {a_enable_if}, variables: {{V: a}}}}\n\
                 - {{name: B, exclusiveGroup: G, {FAILING}, variables: {{V: b}}}}\n{STEP}"
            )
        };
        rows.push((
            "a superseded member's enableIf is not evaluated",
            sub(jt("true"), &[]).enters(0, &["A"]).leaves_out(0, &["B"]),
        ));
        rows.push((
            "after a disabled member, the next one's enableIf is evaluated",
            sub(jt("false"), &[]).fails(&[&failing("jobEnvironments[1]", "Step 'S'")]),
        ));
    }
    {
        // A's enableIf reads U, which only Step S0 supplies as 'yes': for S0,
        // B is superseded without its enableIf being evaluated; for S, A is
        // disabled, so B's enableIf is evaluated and fails.
        let a = "{name: A, exclusiveGroup: G, envParameterDefinitions: [{name: U, type: STRING, \
                 default: 'no'}], enableIf: \"Env.Param.U == 'yes'\", variables: {V: a}}";
        let steps = "steps:\n\
                     - name: S0\n  dependencies: [{environment: A, parameters: {U: 'yes'}}]\n  \
                     script: {actions: {onRun: {command: x}}}\n\
                     - name: S\n  script: {actions: {onRun: {command: x}}}\n";
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {a}\n\
             - {{name: B, exclusiveGroup: G, {FAILING}, variables: {{V: b}}}}\n{steps}"
        );
        // X, attached, of the group and disabled, comes first in the Job's
        // Environment order.
        let x = env("name: X, exclusiveGroup: G, enableIf: false");
        let neither = "steps:\n- name: S0\n  script: {actions: {onRun: {command: x}}}\n\
                       - name: S\n  script: {actions: {onRun: {command: x}}}\n";
        let both = format!(
            "{HEAD}jobEnvironments:\n- {a}\n\
             - {{name: B, exclusiveGroup: G, {FAILING}, variables: {{V: b}}}}\n{neither}"
        );
        rows.push((
            "each Step decides which enableIfs are evaluated",
            sub(&jt, &[]).fails(&[&failing("jobEnvironments[1]", "Step 'S'")]),
        ));
        rows.push((
            "each Step decides, after a disabled attachment",
            sub(&jt, &[&x]).fails(&[&failing("JobTemplate -> jobEnvironments[1]", "Step 'S'")]),
        ));
        rows.push((
            "one error names both Steps that evaluate it",
            sub(both, &[&x]).fails(&[&failing(
                "JobTemplate -> jobEnvironments[1]",
                "Steps 'S0' and 'S'",
            )]),
        ));
    }
    {
        // A's enableIf fails, so A remains in the Step's set and B is
        // superseded: B's value below its minimum is not checked.
        let jt = |b_params: &str| {
            format!(
                "{HEAD}jobEnvironments:\n\
                 - {{name: A, exclusiveGroup: G, {FAILING}, variables: {{V: a}}}}\n\
                 - {{name: B, exclusiveGroup: G, envParameterDefinitions: [{{name: P, type: STRING}}, \
                 {{name: N, type: INT, minValue: 5, default: 5}}], variables: {{V: b}}}}\n\
                 steps:\n- name: S\n  dependencies: [{{environment: B, parameters: {b_params}}}]\n  \
                 script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        rows.push((
            "a failed enableIf takes the group",
            sub(jt("{P: p, N: 1}"), &[]).fails(&[&failing("jobEnvironments[0]", "Step 'S'")]),
        ));
        rows.push((
            "after a failed enableIf, the superseded member's missing value",
            sub(jt("{N: 1}"), &[]).invalid(&[&missing("steps[0]", true, "'B'")]),
        ));
    }
    {
        // Each Step, not only the first, for Job Environments alone, for
        // attachments, and for Job Environments that share a group with an
        // attachment.
        let steps = two_plain_steps();
        let ab = format!(
            "{HEAD}jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: a}}}}\n\
             - {{name: B, exclusiveGroup: G, variables: {{V: b}}}}\n{steps}"
        );
        let (x, y) = (
            env("name: X, exclusiveGroup: G"),
            env("name: Y, exclusiveGroup: G"),
        );
        let x_off = env("name: X, exclusiveGroup: G, enableIf: false");
        let mut job = sub(&ab, &[]);
        let mut attached = sub(format!("{HEAD}{steps}"), &[&x, &y]);
        let mut deferred = sub(&ab, &[&x_off]);
        for step in 0..2 {
            job = job.enters(step, &["A"]).leaves_out(step, &["B"]);
            attached = attached.enters(step, &["X@0"]).leaves_out(step, &["Y@1"]);
            deferred = deferred
                .enters(step, &["A"])
                .leaves_out(step, &["X@0", "B"]);
        }
        rows.push(("every Step, Job Environments", job));
        rows.push(("every Step, attachments", attached));
        rows.push((
            "every Step, Job Environments after a disabled attachment",
            deferred,
        ));
    }
    {
        // Each Step reports its entry's error, and neither J2's value.
        let jt = |j2_entry: &str| {
            format!(
                "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
                 jobEnvironments:\n- {{name: J1, exclusiveGroup: G, variables: {{V: a}}}}\n\
                 - {{name: J2, exclusiveGroup: G, envParameterDefinitions: [{{name: N, type: INT, \
                 minValue: 5}}], variables: {{V: b}}}}\nsteps:\n\
                 - name: S0\n  dependencies: [{{environment: J1, enableIf: \"Param.L[4] == 1\"}}\
                 {j2_entry}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
                 - name: S1\n  dependencies: [{{environment: J1, enableIf: \"Param.L[4] == 1\"}}\
                 {j2_entry}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        let failed = |step: usize| {
            format!(
                "steps[{step}] -> dependencies[0] -> enableIf:\n\tcould not be evaluated: Index 4 out \
                 of bounds for list of length 1"
            )
        };
        rows.push((
            "a failed entry enableIf stops every Step it fails for",
            sub(jt(", {environment: J2, parameters: {N: 1}}"), &[])
                .fails(&[&failed(0), &failed(1)]),
        ));
        rows.push((
            "without an entry's value, a missing value for each Step",
            sub(jt(""), &[]).invalid(&[
                &missing_named("steps[0]", true, "'J2'", "N"),
                &missing_named("steps[1]", true, "'J2'", "N"),
            ]),
        ));
    }
    {
        // S, superseded by the attachment X, is decided after D, which its
        // own enableIf disables, but is listed first.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: S, exclusiveGroup: G, variables: {{V: s}}}}\n\
             - {{name: D, enableIf: false, variables: {{V: d}}}}\n{STEP}"
        );
        rows.push((
            "left-out Environments are in Job order",
            sub(jt, &[&env("name: X, exclusiveGroup: G")])
                .enters(0, &["X@0"])
                .leaves_out(0, &["S", "D"]),
        ));
    }
    {
        // §7.6 rule 5 at job creation: the single-layer rule counts only the
        // entered member of a group.
        let jt = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
             EXPR]\nname: J\njobEnvironments:\n- {{name: A, exclusiveGroup: G, {WRAP}}}\n\
             - {{name: B, exclusiveGroup: G, {WRAP}}}\n{STEP}"
        );
        rows.push((
            "two wrapping Job Environments in one group, only the first entered",
            sub(&jt, &[]).enters(0, &["A"]),
        ));
        // Template validation counts only the ungrouped one, and job creation
        // finds both.
        rows.push((
            "a grouped and an ungrouped wrapping Job Environment",
            sub(jt.replace("name: B, exclusiveGroup: G, ", "name: B, "), &[])
                .valid()
                .fails(&[&two_wrap_layers("steps[0]", &["'A'", "'B'"])]),
        ));
    }
    table(&rows, run);
}

// ── §4 item 7 and §7.4.1 step 6 with attached Environments ───────────

/// §4 item 7 and §7.4.1 step 6 with attached Environments: the attached
/// Environments come first in the Job's Environment order (§1.1 item 7),
/// so the first of a group, in the order of attachment, supersedes the
/// later ones and the Job Environments of its group, without their
/// `enableIf` being evaluated, their values checked or their host
/// requirements combined. A superseded one still applies to the Step, so
/// it is held to §3.2 constraint 7, and its entry's keys are checked. A
/// Job Environment grouped with an attachment keeps its place among the
/// Job Environments, is decided for every Step, and reports at the Job
/// Template's paths.
#[test]
fn the_first_attached_environment_of_a_group_is_entered() {
    let mut rows = Vec::new();
    {
        // JB-148, JB-149: the order of attachment decides.
        let (conda, docker) = (env(CONDA), env(DOCKER));
        let jt = conda_and_docker("colmap");
        rows.push((
            "the first attachment of a group is entered",
            sub(&jt, &[&conda, &docker])
                .enters(0, &["Conda@0"])
                .leaves_out(0, &["Docker@1"])
                .values(0, &["EnvironmentTemplate[0]/Conda: Packages=string:colmap"]),
        ));
        rows.push((
            "the order of attachment decides",
            sub(&jt, &[&docker, &conda])
                .enters(0, &["Docker@0"])
                .leaves_out(0, &["Conda@1"]),
        ));
        // JB-150: Conda's enableIf is false for the Step.
        rows.push((
            "an attachment its enableIf disables lets the next one in",
            sub(conda_and_docker(""), &[&conda, &docker])
                .enters(0, &["Docker@1"])
                .leaves_out(0, &["Conda@0"]),
        ));
    }
    {
        // JB-151: Docker's Image has no default and the Step does not supply
        // it; Docker is superseded, but the Step must supply Image (§3.2.1).
        let by_default = |s: &str| s.replace("activation: ON_REQUEST, ", "");
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Conda, parameters: {{Packages: \
             p}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let (conda, docker) = (by_default(&env(CONDA)), by_default(&env(DOCKER)));
        rows.push((
            "a superseded attachment's missing value",
            sub(&jt, &[&conda, &docker]).check_same_as_create(&[&missing_named(
                "JobTemplate -> steps[0]",
                false,
                "'Docker' (EnvironmentTemplate[1])",
                "Image",
            )]),
        ));
        rows.push((
            "an entered attachment's missing value",
            sub(&jt, &[&docker, &conda]).check_same_as_create(&[&missing_named(
                "JobTemplate -> steps[0]",
                false,
                "'Docker' (EnvironmentTemplate[0])",
                "Image",
            )]),
        ));
    }
    {
        // A value Docker's definitions reject.
        let jt = conda_and_docker("p").replace("Image: img", "Image: bad");
        let docker = env(&DOCKER.replace("type: STRING}", "type: STRING, allowedValues: [ok]}"));
        assert_ne!(docker, env(DOCKER));
        rows.push((
            "a superseded attachment's value is not checked",
            sub(&jt, &[&env(CONDA), &docker])
                .enters(0, &["Conda@0"])
                .leaves_out(0, &["Docker@1"]),
        ));
        rows.push((
            "an entered attachment's value is checked",
            sub(&jt, &[&docker, &env(CONDA)]).fails(&[&not_allowed(
                "JobTemplate -> steps[0] -> dependencies[1] -> parameters -> Image",
                "Image",
                "bad",
            )]),
        ));
    }
    {
        // The entry, which supplies no Image, still requests Docker, so its
        // missing Image is reported too.
        let jt = conda_and_docker("p").replace("Image: img", "Tag: img");
        let tag = &undeclared(
            "JobTemplate -> steps[0] -> dependencies[1]",
            "Tag",
            "'Docker' (EnvironmentTemplate[1])",
            "Image",
        );
        rows.push((
            "a superseded attachment's entry keys are checked",
            sub(jt, &[&env(CONDA), &env(DOCKER)]).check_same_as_create(&[
                tag,
                &missing_named(
                    "JobTemplate -> steps[0]",
                    false,
                    "'Docker' (EnvironmentTemplate[1])",
                    "Image",
                ),
            ]),
        ));
    }
    {
        // B has a parameter without a default, which the Step supplies.
        let jt = |deps: &str| {
            format!(
                "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: \
                 [{{name: P, type: STRING}}], variables: {{V: b}}}}\n\
                 steps:\n- name: S\n{deps}  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        let supplied = jt("  dependencies: [{environment: B, parameters: {P: p}}]\n");
        let x = |enable_if: &str| {
            env(&format!(
                "name: X, exclusiveGroup: G, enableIf: {enable_if}"
            ))
        };
        rows.push((
            "an attachment supersedes a Job Environment of its group",
            sub(&supplied, &[&x("true")])
                .enters(0, &["X@0"])
                .leaves_out(0, &["B"]),
        ));
        rows.push((
            "an attachment disabled by false does not supersede",
            sub(&supplied, &[&x("false")])
                .enters(0, &["B"])
                .leaves_out(0, &["X@0"]),
        ));
        rows.push((
            "an attachment disabled by an expression does not supersede",
            sub(&supplied, &[&x("\"Job.Name == 'other'\"")])
                .enters(0, &["B"])
                .leaves_out(0, &["X@0"]),
        ));
        rows.push((
            "an attachment of another group does not supersede",
            sub(&supplied, &[&env("name: X, exclusiveGroup: H")]).enters(0, &["X@0", "B"]),
        ));
        // Without P, B is held to constraint 7 whichever is entered: at
        // template validation, and, with an entry whose enableIf leaves B to
        // job creation, at job creation, at the Job Template's path.
        rows.push((
            "a Job Environment of an attachment's group, missing a value",
            sub(jt(""), &[]).invalid(&[&missing("steps[0]", true, "'B'")]),
        ));
        let deferred = jt("  dependencies: [{environment: B, enableIf: \"Job.Name == 'J'\"}]\n");
        let missing_b = missing("JobTemplate -> steps[0]", true, "'B'");
        rows.push((
            "a superseded Job Environment's missing value at job creation",
            sub(&deferred, &[&x("true")]).fails(&[&missing_b]),
        ));
        rows.push((
            "an entered Job Environment's missing value at job creation",
            sub(&deferred, &[&x("false")]).fails(&[&missing_b]),
        ));
    }
    {
        // B shares a group with the attachment X, which is decided first;
        // its values stay in written order among the Job Environments', and
        // C, superseded by B, is not entered, though the Step supplies its
        // P.
        let jt = format!(
            "{HEAD}jobEnvironments:\n\
             - {{name: B, exclusiveGroup: G, envParameterDefinitions: [{{name: P, type: STRING, \
             default: b}}], variables: {{V: b}}}}\n\
             - {{name: C, exclusiveGroup: G, envParameterDefinitions: [{{name: P, type: STRING}}], \
             variables: {{V: c}}}}\n\
             - {{name: D, envParameterDefinitions: [{{name: P, type: STRING, default: d}}], \
             variables: {{V: d}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: C, parameters: {{P: c}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "a Job Environment grouped with a disabled attachment keeps its place",
            sub(&jt, &[&env("name: X, exclusiveGroup: G, enableIf: false")])
                .enters(0, &["B", "D"])
                .leaves_out(0, &["X@0", "C"])
                .values(
                    0,
                    &["JobTemplate/B: P=string:b", "JobTemplate/D: P=string:d"],
                ),
        ));
        rows.push((
            "a Job Environment superseded by an attachment gives no values",
            sub(&jt, &[&env("name: X, exclusiveGroup: G")])
                .enters(0, &["X@0", "D"])
                .leaves_out(0, &["B", "C"])
                .values(0, &["JobTemplate/D: P=string:d"]),
        ));
    }
    {
        let jt = conda_and_docker("p");
        let docker = env(&format!(
            "{DOCKER}, hostRequirements: {{attributes: [{{name: attr.worker.os.family, anyOf: \
             [linux]}}]}}"
        ));
        rows.push((
            "a superseded attachment's host requirements are not combined",
            sub(&jt, &[&env(CONDA), &docker]).host_requirements(0, None),
        ));
        rows.push((
            "an entered attachment's host requirements are combined",
            sub(&jt, &[&docker, &env(CONDA)]).host_requirements(
                0,
                Some(HostRequirements {
                    amounts: None,
                    attributes: Some(vec![AttributeRequirement {
                        name: "attr.worker.os.family".to_string(),
                        any_of: Some(vec!["linux".to_string()]),
                        all_of: None,
                    }]),
                }),
            ),
        ));
    }
    {
        let x = |enable_if: &str| {
            env(&format!(
                "name: X, exclusiveGroup: G, enableIf: {enable_if}"
            ))
        };
        let y = env(&format!("name: Y, exclusiveGroup: G, {FAILING}"));
        rows.push((
            "a superseded attachment's enableIf is not evaluated",
            sub(format!("{HEAD}{STEP}"), &[&x("true"), &y])
                .enters(0, &["X@0"])
                .leaves_out(0, &["Y@1"]),
        ));
        rows.push((
            "after a disabled attachment, the next one's enableIf is evaluated",
            sub(format!("{HEAD}{STEP}"), &[&x("false"), &y]).fails(&[&failing(
                "EnvironmentTemplate[1] -> environment",
                "Step 'S'",
            )]),
        ));
        // A Job Environment's failure is reported at the Job Template's path.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, {FAILING}, variables: {{V: b}}}}\n\
             {STEP}"
        );
        rows.push((
            "an attachment supersedes a Job Environment without evaluating its enableIf",
            sub(&jt, &[&x("true")])
                .enters(0, &["X@0"])
                .leaves_out(0, &["B"]),
        ));
        rows.push((
            "after a disabled attachment, a Job Environment's enableIf is evaluated",
            sub(&jt, &[&x("false")])
                .fails(&[&failing("JobTemplate -> jobEnvironments[0]", "Step 'S'")]),
        ));
    }
    {
        // B shares group G with the attachment X, which is decided first, for
        // each Step.
        let jt = |entry: &str| {
            format!(
                "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: \
                 [{{name: P, type: INT}}], variables: {{V: b}}}}\nsteps:\n- name: S0\n  dependencies: \
                 [{entry}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n- name: S1\n  \
                 dependencies: [{entry}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        let supplied = jt("{environment: B, parameters: {P: 1}}");
        let (x, x_off) = (
            env("name: X, exclusiveGroup: G"),
            env("name: X, exclusiveGroup: G, enableIf: false"),
        );
        let mut superseded = sub(&supplied, &[&x]);
        let mut entering = sub(&supplied, &[&x_off]);
        for step in 0..2 {
            superseded = superseded.enters(step, &["X@0"]).leaves_out(step, &["B"]);
            entering = entering.enters(step, &["B"]).leaves_out(step, &["X@0"]);
        }
        rows.push((
            "a Job Environment grouped with an attachment is superseded for every Step",
            superseded,
        ));
        rows.push((
            "a Job Environment grouped with a disabled attachment is entered for every Step",
            entering,
        ));
        // B applies to both Steps either way, so its missing P is reported
        // for both, at job creation when the entries' enableIf leaves B to it.
        let deferred = jt("{environment: B, enableIf: \"Job.Name == 'J'\"}");
        let both = [
            missing("JobTemplate -> steps[0]", true, "'B'"),
            missing("JobTemplate -> steps[1]", true, "'B'"),
        ];
        rows.push((
            "a superseded Job Environment's missing value for every Step",
            sub(&deferred, &[&x]).fails(&strs(&both)),
        ));
        rows.push((
            "an entered Job Environment's missing value for every Step",
            sub(&deferred, &[&x_off]).fails(&strs(&both)),
        ));
    }
    {
        // X is disabled, so B and C are decided as if alone; B's own enableIf
        // disables it.
        let jt = format!(
            "{HEAD}jobEnvironments:\n\
             - {{name: B, exclusiveGroup: G, enableIf: false, variables: {{V: b}}}}\n\
             - {{name: C, exclusiveGroup: G, variables: {{V: c}}}}\n{STEP}"
        );
        rows.push((
            "a grouped Job Environment its enableIf disables does not supersede",
            sub(jt, &[&env("name: X, exclusiveGroup: G, enableIf: false")])
                .enters(0, &["C"])
                .leaves_out(0, &["X@0", "B"]),
        ));
    }
    {
        // B is written after A and C.
        let jt = format!(
            "{HEAD}jobEnvironments:\n\
             - {{name: A, envParameterDefinitions: [{{name: Q, type: STRING, default: a}}], \
             variables: {{V: a}}}}\n\
             - {{name: C, envParameterDefinitions: [{{name: R, type: STRING, default: c}}], \
             variables: {{V: c}}}}\n\
             - {{name: B, exclusiveGroup: G, envParameterDefinitions: [{{name: N, type: STRING, \
             default: b}}], variables: {{V: b}}}}\n{STEP}"
        );
        rows.push((
            "a grouped Job Environment's values follow earlier ones",
            sub(jt, &[&env("name: X, exclusiveGroup: G, enableIf: false")]).values(
                0,
                &[
                    "JobTemplate/A: Q=string:a",
                    "JobTemplate/C: R=string:c",
                    "JobTemplate/B: N=string:b",
                ],
            ),
        ));
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: \
             [{{name: N, type: STRING, default: b}}], variables: {{V: b}}}}\n{}",
            two_plain_steps()
        );
        let mut kept = sub(jt, &[&env("name: X, exclusiveGroup: G, enableIf: false")]);
        for step in 0..2 {
            kept = kept.values(step, &["JobTemplate/B: N=string:b"]);
        }
        rows.push((
            "a grouped Job Environment's values are kept for every Step",
            kept,
        ));
    }
    {
        // X is disabled, so B's values and constraint 7 are checked, at the
        // Job Template's paths, with the jobEnvironments wording.
        let x = env("name: X, exclusiveGroup: G, enableIf: false");
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: \
             [{{name: N, type: INT, minValue: 5}}], variables: {{V: b}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: B, parameters: {{N: 1}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "a grouped Job Environment's value at the Job Template's path",
            sub(jt, &[&x]).check_same_as_create(&[&below_minimum(
                "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> N",
                "N",
                1,
                5,
            )]),
        ));
        // The Step's entry for B has an enableIf that reads Job.Name, so
        // template validation and check leave B to job creation.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: \
             [{{name: P, type: STRING}}], enableIf: \"Env.Param.P != ''\", variables: {{V: b}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: B, enableIf: \"Job.Name == 'J'\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "a grouped Job Environment's missing value at the Job Template's path",
            sub(jt, &[&x])
                .check_ok()
                .fails(&[&missing("JobTemplate -> steps[0]", true, "'B'")]),
        ));
    }
    table(&rows, run);
}

// ── §7.4.1 order with attached Environments ──────────────────────────

/// §7.4.1 with attached Environments and groups: a failed `enableIf`, or
/// one that reads a missing value, takes the group across documents, so
/// only the first failure of a group is reported; constraint 7 (step 5) is
/// reported for each Step, before the `enableIf` errors (step 6), which
/// name only the Steps that evaluate them; the attachments' errors come
/// before the Job Environments' within a step; and an unreachable
/// attachment's error, filed at step 5, comes before every step 6 error.
#[test]
fn job_creation_reports_a_groups_errors_in_order() {
    let x = env("name: X, exclusiveGroup: G, enableIf: false");
    let two = |a: String, b: String| {
        format!("Model validation error: 2 validation errors for Submission\n{a}\n{b}")
    };
    let mut rows = Vec::new();
    {
        // B's enableIf reads only S, whose default converts, and fails; its
        // missing P is reported, with no note, first. S's entry for B has an
        // enableIf that reads Job.Name, so template validation leaves B to
        // job creation.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: \
             [{{name: S, type: STRING, default: abc}}, {{name: P, type: STRING}}], enableIf: \
             \"int(Env.Param.S) > 0\", variables: {{V: b}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: B, enableIf: \"Job.Name == 'J'\"}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "constraint 7 before a grouped Job Environment's failed enableIf",
            sub(jt, &[&x]).message(two(
                missing("JobTemplate -> steps[0]", true, "'B'"),
                failing("JobTemplate -> jobEnvironments[0]", "Step 'S'"),
            )),
        ));
    }
    {
        let y = |name: &str| env(&format!("name: {name}, exclusiveGroup: G, {FAILING}"));
        rows.push((
            "a failed enableIf takes the group across attachments",
            sub(format!("{HEAD}{STEP}"), &[&y("X"), &y("Y")]).fails(&[&failing(
                "EnvironmentTemplate[0] -> environment",
                "Step 'S'",
            )]),
        ));
        let jt = format!(
            "{HEAD}jobEnvironments:\n\
             - {{name: B, exclusiveGroup: G, {FAILING}, variables: {{V: b}}}}\n\
             - {{name: C, exclusiveGroup: G, {FAILING}, variables: {{V: c}}}}\n{STEP}"
        );
        rows.push((
            "a failed enableIf takes the group of a disabled attachment",
            sub(jt, &[&x]).fails(&[&failing("JobTemplate -> jobEnvironments[0]", "Step 'S'")]),
        ));
    }
    {
        // The first member's enableIf reads its Q, which has no value: it is
        // entered, and the later one superseded, so its value below its
        // minimum is not checked. Both apply to the Step (§3.2 constraint 7).
        let unresolved = "envParameterDefinitions: [{name: Q, type: STRING}], enableIf: \
                          \"Env.Param.Q != ''\"";
        let ux = env(&format!("name: X, exclusiveGroup: G, {unresolved}"));
        let y = env(
            "name: Y, exclusiveGroup: G, envParameterDefinitions: [{name: P, type: STRING}, {name: \
             N, type: INT, minValue: 5, default: 5}]",
        );
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Y, parameters: {{N: 1}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "an enableIf that reads a missing value takes the group across attachments",
            sub(jt, &[&ux, &y]).fails(&[&missing_named(
                "JobTemplate -> steps[0]",
                false,
                "'X' (EnvironmentTemplate[0]); 'P' of Environment 'Y' (EnvironmentTemplate[1])",
                "Q",
            )]),
        ));
        // S's entries have an enableIf that reads Job.Name, so template
        // validation leaves B and C to job creation.
        let jt = format!(
            "{HEAD}jobEnvironments:\n\
             - {{name: B, exclusiveGroup: G, {unresolved}, variables: {{V: b}}}}\n\
             - {{name: C, exclusiveGroup: G, envParameterDefinitions: [{{name: P, type: STRING}}, \
             {{name: N, type: INT, minValue: 5, default: 5}}], variables: {{V: c}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: B, enableIf: \"Job.Name == 'J'\"}}, \
             {{environment: C, enableIf: \"Job.Name == 'J'\", parameters: {{N: 1}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "an enableIf that reads a missing value takes the group of a disabled attachment",
            sub(jt, &[&x]).fails(&[&missing_named(
                "JobTemplate -> steps[0]",
                true,
                "'B'; 'P' of Environment 'C'",
                "Q",
            )]),
        ));
    }
    {
        // The attachment Y (group H) and the Job Environment B (group G,
        // which the disabled X shares) both fail.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, {FAILING}, variables: {{V: b}}}}\n\
             {STEP}"
        );
        let y = env(&format!("name: Y, exclusiveGroup: H, {FAILING}"));
        rows.push((
            "the attachments' failed enableIf before a grouped Job Environment's",
            sub(jt, &[&y, &x]).message(two(
                failing("EnvironmentTemplate[0] -> environment", "Step 'S'"),
                failing("JobTemplate -> jobEnvironments[0]", "Step 'S'"),
            )),
        ));
    }
    {
        // U, attached under a Job Environment's name, has a parameter no
        // Step can supply, filed at step 5 after every Step's errors of step
        // 5; B fails its enableIf (step 6).
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: U, variables: {{V: u}}}}\n\
             - {{name: B, exclusiveGroup: G, {FAILING}, variables: {{V: b}}}}\n{STEP}"
        );
        let u = env("name: U, envParameterDefinitions: [{name: P, type: STRING}]");
        rows.push((
            "an unreachable attachment before a grouped Job Environment's failed enableIf",
            sub(jt, &[&x, &u]).message(two(
                unreachable_by_name(1, "U", "P", EVERY_SESSION),
                failing("JobTemplate -> jobEnvironments[1]", "Step 'S'"),
            )),
        ));
    }
    {
        // U's enableIf fails for S0. For S1, A comes first in the group and
        // supersedes U, whose enableIf is not evaluated there. U applies to
        // both Steps, so its unreachable P is an error, filed first.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: U, variables: {{V: u}}}}\nsteps:\n- name: S0\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n- name: S1\n  dependencies: \
             [{{environment: A}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let a = env("name: A, activation: ON_REQUEST, exclusiveGroup: G");
        let u = env(&format!("name: U, exclusiveGroup: G, {FAILING_WITH_P}"));
        rows.push((
            "an unreachable attachment superseded for one Step, reported once",
            sub(jt, &[&a, &u]).message(two(
                unreachable_u(1),
                failing("EnvironmentTemplate[1] -> environment", "Step 'S0'"),
            )),
        ));
    }
    {
        // Y (group H) is attached and missing P; B, grouped with the
        // disabled X, is missing P and has a value below its minimum. S's
        // entry for B has an enableIf that reads Job.Name.
        let jt = format!(
            "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: \
             [{{name: N, type: INT, minValue: 5}}, {{name: P, type: STRING}}], variables: {{V: b}}}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: B, enableIf: \"Job.Name == 'J'\", \
             parameters: {{N: 1}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let y =
            env("name: Y, exclusiveGroup: H, envParameterDefinitions: [{name: P, type: STRING}]");
        rows.push((
            "within a step, the attachments' errors before the Job Environments'",
            sub(jt, &[&y, &x]).message(format!(
                "Model validation error: 3 validation errors for Submission\n{}\n{}\n{}",
                missing(
                    "JobTemplate -> steps[0]",
                    false,
                    "'Y' (EnvironmentTemplate[0])"
                ),
                missing("JobTemplate -> steps[0]", true, "'B'"),
                below_minimum(
                    "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> N",
                    "N",
                    1,
                    5
                ),
            )),
        ));
    }
    {
        // The constraint 7 message carries no note about the Environment's
        // own enableIf; what stays per Step is the enableIf itself. S0 takes
        // S's default, so the enableIf fails for S0 alone (or, reading the
        // missing Q, is not evaluated for S0); S1 supplies a value that makes
        // it true. The Steps' entries for B have an enableIf that reads
        // Job.Name, so template validation leaves B to job creation.
        let unresolved_with_p = "envParameterDefinitions: [{name: Q, type: STRING}, {name: P, \
                                 type: STRING}], enableIf: \"Env.Param.Q != ''\"";
        let job = |body: &str, params: &str| {
            format!(
                "{HEAD}jobEnvironments:\n- {{name: B, exclusiveGroup: G, {body}, variables: {{V: b}}}}\n\
                 steps:\n- name: S0\n  dependencies: [{{environment: B, enableIf: \"Job.Name == 'J'\"}}]\n  \
                 script: {{actions: {{onRun: {{command: x}}}}}}\n\
                 - name: S1\n  dependencies: [{{environment: B, enableIf: \"Job.Name == 'J'\", \
                 parameters: {{{params}}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
            )
        };
        let y = |body: &str| env(&format!("name: Y, {body}"));
        let (s0_b, s1_b) = ("JobTemplate -> steps[0]", "JobTemplate -> steps[1]");
        let y_label = "'Y' (EnvironmentTemplate[0])";
        rows.push((
            "a grouped Job Environment whose enableIf fails for S0",
            sub(job(FAILING_WITH_P, "S: '5'"), &[&x]).fails(&[
                &missing(s0_b, true, "'B'"),
                &missing(s1_b, true, "'B'"),
                &failing("JobTemplate -> jobEnvironments[0]", "Step 'S0'"),
            ]),
        ));
        rows.push((
            "a grouped Job Environment whose enableIf reads the missing Q for S0",
            sub(job(unresolved_with_p, "Q: q"), &[&x]).fails(&[
                &missing_named(s0_b, true, "'B'", "Q', 'P"),
                &missing(s1_b, true, "'B'"),
            ]),
        ));
        rows.push((
            "an attachment whose enableIf fails for S0",
            sub(
                format!("{HEAD}{}", s0_and_s1_with("Y", "S: '5'")),
                &[&y(FAILING_WITH_P)],
            )
            .fails(&[
                &missing(s0_b, false, y_label),
                &missing(s1_b, false, y_label),
                &failing("EnvironmentTemplate[0] -> environment", "Step 'S0'"),
            ]),
        ));
        rows.push((
            "an attachment whose enableIf reads the missing Q for S0",
            sub(
                format!("{HEAD}{}", s0_and_s1_with("Y", "Q: q")),
                &[&y(unresolved_with_p)],
            )
            .fails(&[
                &missing_named(s0_b, false, y_label, "Q', 'P"),
                &missing(s1_b, false, y_label),
            ]),
        ));
    }
    {
        // B shares group G with the disabled X. N's default fails; S0
        // supplies N and S1 takes the default.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- {{name: B, exclusiveGroup: G, envParameterDefinitions: [{{name: N, \
             type: INT, default: '{{{{Param.L[4]}}}}'}}], variables: {{V: b}}}}\nsteps:\n\
             - name: S0\n  dependencies: [{{environment: B, parameters: {{N: 1}}}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S1\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "a grouped Job Environment's failed default names the Step that takes it",
            sub(jt, &[&x]).fails(&[
                "JobTemplate -> jobEnvironments[0] -> envParameterDefinitions[0] -> default:\n\tfor \
               Step 'S1', which does not supply this parameter: could not be resolved as a value of \
               type INT: Index 4 out of bounds for list of length 1",
            ]),
        ));
    }
    table(&rows, run);
}

// ── §3.2.1 items 3 and 4 with groups: unreachable and ambiguous attachments ───

/// §3.2.1 items 3 and 4 with groups. An unreachable attachment, named like
/// a Job Environment or defined twice, with a parameter without a default,
/// applies to every Step whatever its group (§3.2 constraint 7), so check
/// and job creation report it, whatever of its group is entered, for any
/// Step job creation does not stop. An ambiguous attachment an enabled
/// entry names takes its group, so the later members' values are not
/// checked, but does not lift constraint 7 from them; the entry stops its
/// Step after §7.4.1 step 4 at job creation. An entry whose `enableIf` is
/// not known leaves the group undetermined at check (§7.6 rule 5), and the
/// single-layer rule counts the copies by their group.
#[test]
fn unreachable_and_ambiguous_attachments_with_groups() {
    let mut rows = Vec::new();
    {
        let jt = format!("{HEAD}jobEnvironments:\n- {{name: U, variables: {{V: u}}}}\n{STEP}");
        // S1 requests A, which then supersedes U for S1; S0 does not.
        let s1_requests_a = format!(
            "{HEAD}jobEnvironments:\n- {{name: U, variables: {{V: u}}}}\nsteps:\n- name: S0\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n- name: S1\n  dependencies: \
             [{{environment: A}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let u =
            env("name: U, exclusiveGroup: G, envParameterDefinitions: [{name: P, type: STRING}]");
        let x = env("name: X, exclusiveGroup: G");
        let a = env("name: A, activation: ON_REQUEST, exclusiveGroup: G");
        let off = env("name: Off, exclusiveGroup: G, enableIf: false");
        let on = env("name: Off, exclusiveGroup: G");
        for (name, jt, envs, doc) in [
            (
                "an unreachable attachment superseded by X",
                &jt,
                [&x, &u],
                1,
            ),
            (
                "an unreachable attachment first, before X",
                &jt,
                [&u, &x],
                0,
            ),
            (
                "an unreachable attachment superseded for one Step",
                &s1_requests_a,
                [&a, &u],
                1,
            ),
            (
                "an unreachable attachment after a disabled member",
                &jt,
                [&off, &u],
                1,
            ),
            (
                "an unreachable attachment after an entered member",
                &jt,
                [&on, &u],
                1,
            ),
        ] {
            let envs = envs.map(String::as_str);
            rows.push((
                name,
                sub(jt, &envs).check_same_as_create(&[&unreachable_u(doc)]),
            ));
        }
    }
    {
        // The entry naming Amb is rejected. Amb would be entered, so check
        // does not check the value of B, later in its group; job creation
        // stops S after the ambiguous entry. With Amb in another group, B is
        // its group's first, so check rejects B's value.
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Amb}}, {{environment: B, \
             parameters: {{N: 1}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let b = env(
            "name: B, exclusiveGroup: G, envParameterDefinitions: [{name: N, type: INT, minValue: \
             5, default: 5}]",
        );
        let ambiguous = &ambiguous_amb(0, 0, (0, 1));
        let amb = env("name: Amb, exclusiveGroup: G");
        rows.push((
            "an ambiguous attachment takes its group",
            sub(&jt, &[&amb, &amb, &b]).check_same_as_create(&[ambiguous]),
        ));
        let amb = env("name: Amb, exclusiveGroup: H");
        rows.push((
            "an ambiguous attachment of another group",
            sub(&jt, &[&amb, &amb, &b])
                .check_err(&[
                    ambiguous,
                    &below_minimum(
                        "JobTemplate -> steps[0] -> dependencies[1] -> parameters -> N",
                        "N",
                        1,
                        5,
                    ),
                ])
                .fails(&[ambiguous]),
        ));
    }
    {
        // No entry resolves to the ambiguous Amb; B of its group still
        // applies to S whatever Amb is.
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Amb}}]\n  script: \
             {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let b =
            env("name: B, exclusiveGroup: G, envParameterDefinitions: [{name: P, type: STRING}]");
        let ambiguous = &ambiguous_amb(0, 0, (0, 1));
        let b_missing = missing(
            "JobTemplate -> steps[0]",
            false,
            "'B' (EnvironmentTemplate[2])",
        );
        for (name, amb) in [
            (
                "an ON_REQUEST ambiguous attachment does not lift constraint 7",
                "name: Amb, activation: ON_REQUEST, exclusiveGroup: G",
            ),
            (
                "a disabled ambiguous attachment does not lift constraint 7",
                "name: Amb, exclusiveGroup: G, enableIf: false",
            ),
            (
                "an entered ambiguous attachment does not lift constraint 7",
                "name: Amb, exclusiveGroup: G",
            ),
        ] {
            let amb = env(amb);
            rows.push((
                name,
                sub(&jt, &[&amb, &amb, &b])
                    .check_err(&[ambiguous, &b_missing])
                    .fails(&[ambiguous]),
            ));
        }
    }
    {
        // Every Step's entry for Amb is ambiguous; both copies apply to S
        // whatever their group, and the entry stops S, the only Step, at job
        // creation.
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Amb}}]\n  script: \
             {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let ambiguous = &ambiguous_amb(0, 0, (0, 1));
        let ungrouped = env("name: Amb, envParameterDefinitions: [{name: P, type: STRING}]");
        let grouped =
            env("name: Amb, exclusiveGroup: G, envParameterDefinitions: [{name: P, type: STRING}]");
        for (name, amb, how) in [
            (
                "every ungrouped ambiguous copy",
                &ungrouped,
                UNDECLINED_PLAIN,
            ),
            ("every grouped ambiguous copy", &grouped, UNDECLINED),
        ] {
            rows.push((
                name,
                sub(&jt, &[amb, amb])
                    .check_err(&[
                        ambiguous,
                        &unreachable_amb(0, (0, 1), how),
                        &unreachable_amb(1, (0, 1), how),
                    ])
                    .fails(&[ambiguous]),
            ));
        }
        // Disabled, an entry whose enableIf is not known would decline both
        // copies (§3.2.1 item 3), so check reports nothing; job creation
        // finds it enabled.
        let expr = jt.replace(
            "[{environment: Amb}]",
            "[{environment: Amb, enableIf: \"Job.Name == 'J'\"}]",
        );
        rows.push((
            "the ambiguous copies an unknown entry may decline",
            sub(expr, &[&ungrouped, &ungrouped])
                .check_ok()
                .fails(&[ambiguous]),
        ));
    }
    {
        let amb =
            env("name: Amb, exclusiveGroup: G, envParameterDefinitions: [{name: P, type: STRING}]");
        // S1 names Amb; S0 requests A, which supersedes both copies for S0.
        // S0 is not stopped and both copies apply to it.
        let a = env("name: A, activation: ON_REQUEST, exclusiveGroup: G");
        let jt = format!(
            "{HEAD}steps:\n- name: S0\n  dependencies: [{{environment: A}}]\n  script: {{actions: \
             {{onRun: {{command: x}}}}}}\n- name: S1\n  dependencies: [{{environment: Amb}}]\n  \
             script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        rows.push((
            "an ambiguous copy that applies to a Step not stopped",
            sub(jt, &[&a, &amb, &amb]).check_same_as_create(&[
                &ambiguous_amb(1, 0, (1, 2)),
                &unreachable_amb(1, (1, 2), UNDECLINED),
                &unreachable_amb(2, (1, 2), UNDECLINED),
            ]),
        ));
        // S1 declines X and names Amb; S2 names Amb. Both Steps are stopped
        // at job creation, so only check reports the copies.
        let x = env("name: X, exclusiveGroup: G");
        let jt = format!(
            "{HEAD}steps:\n- name: S1\n  dependencies: [{{environment: X, enableIf: false}}, \
             {{environment: Amb}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S2\n  dependencies: [{{environment: Amb}}]\n  script: {{actions: {{onRun: \
             {{command: x}}}}}}\n"
        );
        rows.push((
            "the ambiguous copies when every Step is stopped",
            sub(jt, &[&x, &amb, &amb])
                .check_err(&[
                    &ambiguous_amb(0, 1, (1, 2)),
                    &ambiguous_amb(1, 0, (1, 2)),
                    &unreachable_amb(1, (1, 2), UNDECLINED),
                    &unreachable_amb(2, (1, 2), UNDECLINED),
                ])
                .fails(&[&ambiguous_amb(0, 1, (1, 2)), &ambiguous_amb(1, 0, (1, 2))]),
        ));
    }
    {
        // Two wrapping copies of an ambiguous Amb: in one group only the
        // first would be entered, and with enableIf false neither would.
        let jt = format!(
            "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Amb}}]\n  script: \
             {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        for (name, amb) in [
            (
                "the single-layer rule counts the first wrapping copy of a group",
                "name: Amb, exclusiveGroup: G",
            ),
            (
                "the single-layer rule counts no disabled wrapping copy",
                "name: Amb, enableIf: false",
            ),
        ] {
            let amb = wrapping_env(amb);
            rows.push((
                name,
                sub(&jt, &[&amb, &amb]).check_same_as_create(&[&ambiguous_amb(0, 0, (0, 1))]),
            ));
        }
    }
    {
        // E, attached twice, is ON_REQUEST in group G, and L, attached after
        // both, is in G too. S's entry for E has an enableIf that check does
        // not know. Enabled, the entry is the §3.2.1 item 3 error, which
        // stops S; disabled, it requests neither copy of E, so S enters L,
        // and L's value `bad` is an error. Neither error holds for every
        // value, so check reports neither.
        let jt = |mode: &str| {
            format!(
                "{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: {mode}}}]\nsteps:\n\
                 - name: S\n  dependencies:\n  - {{environment: E, enableIf: \"Param.Mode == 'on'\"}}\n  \
                 - {{environment: L, parameters: {{Q: bad}}}}\n  script: {{actions: {{onRun: {{command: \
                 x}}}}}}\n"
            )
        };
        let e = env("name: E, activation: ON_REQUEST, exclusiveGroup: G");
        let l = env(
            "name: L, activation: ON_REQUEST, exclusiveGroup: G, envParameterDefinitions: [{name: Q, \
             type: STRING, allowedValues: [good]}]",
        );
        rows.push((
            "an unknown entry for an ambiguous attachment, disabled at job creation",
            sub(jt("off"), &[&e, &e, &l])
                .check_ok()
                .fails(&[&not_allowed(
                    "JobTemplate -> steps[0] -> dependencies[1] -> parameters -> Q",
                    "Q",
                    "bad",
                )]),
        ));
        rows.push((
            "an unknown entry for an ambiguous attachment, enabled at job creation",
            sub(jt("on"), &[&e, &e, &l]).check_ok().fails(&[&ambiguous(
                "JobTemplate -> steps[0] -> dependencies[0] -> environment",
                "E",
                &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
            )]),
        ));
    }
    table(&rows, run);
}

// ── §7.6 rule 5: check_environment_templates ─────────────────────────

/// §7.6 rule 5: `check_environment_templates` decides each Step's groups
/// with its own entries, as far as the templates know them. Every member
/// of a group applies to the Step, so it is held to constraint 7 (§3.2.1,
/// §3.2 constraint 7). The single-layer rule counts only the first of a
/// group, and template validation, which does not know the attachments,
/// counts no grouped Job Environment, which check, knowing there are no
/// attachments of their groups, does. A member after one that is known not
/// to be entered is its group's first; one after a member an entry whose
/// `enableIf` reads a Job Parameter may request is undetermined, so its
/// values and the single-layer rule are left to job creation.
#[test]
fn check_decides_each_steps_groups_as_far_as_it_knows_them() {
    let mut rows = Vec::new();
    {
        // A and B share a group and both have P without a default.
        let a = |enable_if: &str| {
            env(&format!(
                "name: A, exclusiveGroup: G, enableIf: {enable_if}, envParameterDefinitions: \
                 [{{name: P, type: STRING}}]"
            ))
        };
        let b =
            env("name: B, exclusiveGroup: G, envParameterDefinitions: [{name: P, type: STRING}]");
        let both = missing(
            "JobTemplate -> steps[0]",
            false,
            "'A' (EnvironmentTemplate[0]); 'P' of Environment 'B' (EnvironmentTemplate[1])",
        );
        for (name, enable_if) in [
            ("every member's missing value, the first entered", "true"),
            ("every member's missing value, the first disabled", "false"),
            (
                "every member's missing value, the first undetermined",
                "\"Job.Name == 'J'\"",
            ),
        ] {
            rows.push((
                name,
                sub(format!("{HEAD}{STEP}"), &[&a(enable_if), &b]).check_same_as_create(&[&both]),
            ));
        }
    }
    {
        let jt = format!("{HEAD}{STEP}");
        let (a, b) = (
            wrapping_env("name: A, exclusiveGroup: G"),
            wrapping_env("name: B, exclusiveGroup: G"),
        );
        rows.push((
            "two wrapping attachments in one group are one layer",
            sub(&jt, &[&a, &b]).check_ok().enters(0, &["A@0"]),
        ));
        let c = wrapping_env("name: C, exclusiveGroup: H");
        rows.push((
            "two wrapping attachments in two groups are two layers",
            sub(&jt, &[&a, &c]).check_same_as_create(&[&two_wrap_layers(
                "JobTemplate -> steps[0]",
                &[
                    "'A' (EnvironmentTemplate[0])",
                    "'C' (EnvironmentTemplate[1])",
                ],
            )]),
        ));
    }
    {
        // W wraps and is attached; X is attached in group `x_group`; the Job
        // Template's C does not wrap and B wraps in group G. B is superseded
        // only when X shares its group, and it sits at index 1 of the Job
        // Environments.
        let jt = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, \
             WRAP_ACTIONS, EXPR]\nname: J\njobEnvironments:\n- {{name: C, variables: {{V: \
             c}}}}\n- {{name: B, exclusiveGroup: G, {WRAP}}}\n{STEP}"
        );
        let x = |x_group: &str| env(&format!("name: X, exclusiveGroup: {x_group}"));
        let w = wrapping_env("name: W");
        rows.push((
            "a grouped Job Environment superseded by an attachment is no layer",
            sub(&jt, &[&w, &x("G")])
                .check_ok()
                .enters(0, &["W@0", "X@1", "C"]),
        ));
        rows.push((
            "a grouped Job Environment after the attachments is a layer",
            sub(&jt, &[&w, &x("H")]).check_same_as_create(&[&two_wrap_layers(
                "JobTemplate -> steps[0]",
                &["'W' (EnvironmentTemplate[0])", "'B'"],
            )]),
        ));
    }
    {
        // A, B and C wrap; A and B are in group G.
        let (b, c) = (
            wrapping_env("name: B, exclusiveGroup: G"),
            wrapping_env("name: C, exclusiveGroup: H"),
        );
        let layers = &two_wrap_layers(
            "JobTemplate -> steps[0]",
            &[
                "'B' (EnvironmentTemplate[1])",
                "'C' (EnvironmentTemplate[2])",
            ],
        );
        for (name, a) in [
            (
                "after a member disabled by false",
                "name: A, exclusiveGroup: G, enableIf: false",
            ),
            (
                "after an ON_REQUEST member not requested",
                "name: A, exclusiveGroup: G, activation: ON_REQUEST",
            ),
        ] {
            rows.push((
                name,
                sub(format!("{HEAD}{STEP}"), &[&wrapping_env(a), &b, &c])
                    .check_same_as_create(&[layers]),
            ));
        }
        let requests_a = format!(
            "{HEAD}parameterDefinitions: [{{name: UseA, type: STRING, default: 'no'}}]\n\
             steps:\n- name: S\n  dependencies: [{{environment: A, enableIf: \"Param.UseA == \
             'yes'\"}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let a = wrapping_env("name: A, exclusiveGroup: G, activation: ON_REQUEST");
        rows.push((
            "after a member an unknown entry may request",
            sub(requests_a, &[&a, &b, &c]).check_ok().fails(&[layers]),
        ));
    }
    {
        // Whether the entry requests A is decided at job creation, so B may
        // be superseded, and its values are not checked before then; here it
        // is superseded, so its value below its minimum is not checked at all.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: UseA, type: STRING, default: 'yes'}}]\n\
             steps:\n- name: S\n  dependencies: [{{environment: A, enableIf: \"Param.UseA == \
             'yes'\"}}, {{environment: B, parameters: {{N: 1}}}}]\n  script: {{actions: {{onRun: \
             {{command: x}}}}}}\n"
        );
        let a = env("name: A, activation: ON_REQUEST, exclusiveGroup: G");
        let b = env(
            "name: B, exclusiveGroup: G, envParameterDefinitions: [{name: N, type: INT, minValue: \
             5, default: 5}]",
        );
        rows.push((
            "an attachment an unknown entry may request is undetermined",
            sub(&jt, &[&a, &b])
                .check_ok()
                .enters(0, &["A@0"])
                .leaves_out(0, &["B@1"]),
        ));
        // B applies to S whatever A does.
        let b = env(
            "name: B, exclusiveGroup: G, envParameterDefinitions: [{name: N, type: INT, minValue: \
             5, default: 5}, {name: P, type: STRING}]",
        );
        rows.push((
            "a member after one an unknown entry may request, missing a value",
            sub(&jt, &[&a, &b]).check_same_as_create(&[&missing(
                "JobTemplate -> steps[0]",
                false,
                "'B' (EnvironmentTemplate[1])",
            )]),
        ));
    }
    {
        let jt = |a: &str, b: &str| {
            format!(
                "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
                 EXPR]\nname: J\njobEnvironments:\n- {{name: A, {a}{WRAP}}}\n- {{name: B, {b}{WRAP}}}\n\
                 {STEP}"
            )
        };
        let layers = &two_wrap_layers("JobTemplate -> steps[0]", &["'A'", "'B'"]);
        let u = env("name: U");
        for (alone, attached, a, b) in [
            (
                "two grouped wrapping Job Environments, nothing attached",
                "two grouped wrapping Job Environments, an attachment of no group",
                "exclusiveGroup: H, ",
                "exclusiveGroup: G, ",
            ),
            (
                "an ungrouped and a grouped wrapping Job Environment, nothing attached",
                "an ungrouped and a grouped wrapping Job Environment, an attachment of no group",
                "",
                "exclusiveGroup: G, ",
            ),
        ] {
            rows.push((
                alone,
                sub(jt(a, b), &[])
                    .valid()
                    .check_same_as_create(&[layers.trim_start_matches("JobTemplate -> ")]),
            ));
            rows.push((
                attached,
                sub(jt(a, b), &[&u]).check_same_as_create(&[layers]),
            ));
        }
    }
    {
        // S0's entry for Conda has an enableIf that reads a Job Parameter;
        // S1 has no entry, so Conda applies to S1 and its P is missing.
        let jt = format!(
            "{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: 'on'}}]\n\
             steps:\n- name: S0\n  dependencies: [{{environment: Conda, enableIf: \"Param.Mode == \
             'on'\", parameters: {{P: x}}}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n\
             - name: S1\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        );
        let conda = env(
            "name: Conda, exclusiveGroup: G, envParameterDefinitions: [{name: P, type: STRING}]",
        );
        rows.push((
            "an unknown entry in one Step leaves another Step known",
            sub(jt, &[&conda]).check_same_as_create(&[&missing(
                "JobTemplate -> steps[1]",
                false,
                "'Conda' (EnvironmentTemplate[0])",
            )]),
        ));
    }
    {
        // S1 requests B; S0 does not. Only S1's Sessions enter B, so only S1
        // has two wrap layers and only S1 misses B's P: as an attachment, by
        // check and job creation, and as a grouped Job Environment, by
        // template validation, whatever its group.
        let two_steps = "steps:\n- name: S0\n  script: {actions: {onRun: {command: x}}}\n\
                         - name: S1\n  dependencies: [{environment: B}]\n  script: {actions: \
                         {onRun: {command: x}}}\n";
        let jt = format!(
            "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
             EXPR]\nname: J\njobEnvironments:\n- {{name: B, activation: ON_REQUEST, {WRAP}}}\n\
             {two_steps}"
        );
        rows.push((
            "only the Step that requests a wrapping Job Environment has two layers",
            sub(jt, &[&wrapping_env("name: W")]).check_same_as_create(&[&two_wrap_layers(
                "JobTemplate -> steps[1]",
                &["'W' (EnvironmentTemplate[0])", "'B'"],
            )]),
        ));
        let b = "name: B, activation: ON_REQUEST, exclusiveGroup: G, envParameterDefinitions: \
                 [{name: P, type: STRING}]";
        rows.push((
            "only the Step that requests a grouped attachment misses its value",
            sub(format!("{HEAD}{two_steps}"), &[&env(b)]).check_same_as_create(&[&missing(
                "JobTemplate -> steps[1]",
                false,
                "'B' (EnvironmentTemplate[0])",
            )]),
        ));
        rows.push((
            "only the Step that requests a grouped Job Environment misses its value",
            sub(
                format!("{HEAD}jobEnvironments:\n- {{{b}, variables: {{V: b}}}}\n{two_steps}"),
                &[],
            )
            .invalid(&[&missing("steps[1]", true, "'B'")]),
        ));
    }
    table(&rows, run);
}

#[test]
fn check_applies_the_value_checks_to_a_grouped_job_environment() {
    // As job creation does: the definition's constraints and the caller's
    // limits, and the error at the entry's own index. No form of PATH value
    // is an error (§4.5 item 3): a relative path, a drive-relative one, an
    // empty one and a URI pass both, and so does a LIST[PATH] value of
    // elements of any form, relative ones included.
    let list = grouped_path("X")
        .replace("{name: D, type: PATH}", "{name: D, type: \"LIST[PATH]\"}")
        .replace(
            "D: 'X'",
            r"D: ['C:\x', '/y', '\\srv\s', 'rel', 'C:z', '\w', '', 's3://b/k']",
        );
    table(
        &[
            ("relative/x", grouped_path("relative/x")),
            ("C:x", grouped_path("C:x")),
            ("s3://bucket/key", grouped_path("s3://bucket/key")),
            (r"C:\x", grouped_path(r"C:\x")),
            ("empty", grouped_path("")),
            ("a LIST[PATH] of every form", list),
        ],
        |src| {
            check(src, &[]).unwrap_or_else(|e| panic!("{e}"));
            create(src, &[], &[]).unwrap_or_else(|e| panic!("{e}"));
        },
    );
    let constrained = grouped_path("relative/x").replace(
        "{name: D, type: PATH}",
        "{name: D, type: PATH, allowedValues: [/ok]}",
    );
    let not_allowed = &not_allowed(
        "steps[0] -> dependencies[1] -> parameters -> D",
        "D",
        "relative/x",
    );
    let err = check(&constrained, &[]).expect_err("expected check to fail");
    assert_errors(&err.to_string(), "JobTemplate", &[not_allowed]);
    create_err(&constrained, &[], &[], "JobTemplate", &[not_allowed]);
    // A constant enableIf is known `true` before job creation, so the value
    // is checked; one whose evaluation exceeds the caller's limit is not
    // known, so J is not known to be entered and the value is left to job
    // creation.
    let constant = constrained.replace(
        "exclusiveGroup: G, envParameterDefinitions",
        "exclusiveGroup: G, enableIf: \"1 + 1 == 2\", envParameterDefinitions",
    );
    assert_ne!(constant, constrained);
    let limited = |c: ValidationContext| {
        c.with_caller_limits(CallerLimits {
            max_eval_operations: Some(1),
            ..Default::default()
        })
    };
    let sub = submission(&constant, &[], &[]);
    sub.check_with(&limited(template_ctx(&sub.jt))).unwrap();
    let err = check(&constant, &[]).expect_err("expected check to fail");
    assert_errors(&err.to_string(), "JobTemplate", &[not_allowed]);
    create_err(&constant, &[], &[], "JobTemplate", &[not_allowed]);
}
