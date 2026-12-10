// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS`: `enableIf` on an `<Environment>` (Template Schemas §4
//! item 6), an expression field of type `bool` (§7.6).
//!
//! Template validation: gating (§4 item 6), placement on every
//! position, the two scopes (§7.3.2), the §7.6 form rules, and
//! the single-layer rule counting only Environments certainly entered.
//! Job creation (§7.4.1): resolution once per Step with its effective
//! values, and every effect of a disabled Environment (not entered, no
//! values, no host requirements, `Job.EnvNames` unchanged, no value
//! checks, the Environment-set comparison, the single-layer rule over the
//! final set), the `enableIf` evaluated with the Step's concrete values
//! and not evaluated when it reads one that is missing or does not convert
//! (§3.2.2 item 2), constraint 7 held whatever the `enableIf` (§3.2
//! constraint 7), and `check_environment_templates` treating only
//! certainly entered Environments as entered.

use openjd_model::CallerLimits;

use crate::env_params_common::{
    amount_conflict, assert_errors, at, check_err, check_ok, create, create_err, create_ok,
    doc_expect, entered_own, entered_unless_every, gate, job_env_ref, job_err, jt, left_out_refs,
    left_out_step_environments, missing_attached_parameters_message, missing_parameters_message,
    rendered_values, submission, table, template_ctx, two_wrap_layers, Expect, Stages, ENV_HEAD,
    HEAD, RUN, STEP, WRAP, WRAP_ENV_HEAD, WRAP_HEAD,
};

const NOT_FIT_INT: &str = "the integer scalar 1 does not fit type bool: an expression field of \
                           type bool takes a boolean scalar or a string holding one expression \
                           (Template Schemas §7.6).";

/// A Job Template whose Job Environment `E` (beside `Other`) has `enableIf: "<expr>"`.
fn job_env_enable_if(expr: &str) -> String {
    jt(&format!(
        "parameterDefinitions:\n\
         - {{name: N, type: INT, default: 1}}\n\
         - {{name: Dir, type: PATH, default: d}}\n\
         jobEnvironments:\n\
         - name: Other\n  envParameterDefinitions: [{{name: O, type: STRING, default: o}}]\n  \
         variables: {{V: x}}\n\
         - name: E\n  envParameterDefinitions:\n  - {{name: S, type: STRING, default: s}}\n  \
         - {{name: P, type: PATH, default: /p}}\n  \
         script:\n    actions: {{onEnter: {{command: x}}}}\n    \
         embeddedFiles: [{{name: F, type: TEXT, data: d}}]\n  \
         enableIf: \"{expr}\"\n\
         steps:\n- name: S\n  let: [l = 1]\n  \
         parameterSpace: {{taskParameterDefinitions: [{{name: T, type: INT, range: [1]}}]}}\n  \
         {RUN}\n"
    ))
}

/// A Job Template whose Step Environment `L` has `enableIf: "<expr>"`.
fn step_env_enable_if(expr: &str) -> String {
    jt(&format!(
        "parameterDefinitions:\n- {{name: N, type: INT, default: 1}}\n\
         - {{name: Dir, type: PATH, default: d}}\n\
         jobEnvironments:\n- name: Job\n  \
         envParameterDefinitions: [{{name: S, type: STRING, default: s}}]\n  variables: {{V: x}}\n\
         steps:\n- name: S\n  let: [l = Param.N + 1]\n  \
         parameterSpace: {{taskParameterDefinitions: [{{name: T, type: INT, range: [1]}}]}}\n  \
         stepEnvironments:\n  - name: L\n    enableIf: \"{expr}\"\n    \
         script:\n      actions: {{onEnter: {{command: x}}}}\n      \
         embeddedFiles: [{{name: F, type: TEXT, data: d}}]\n  \
         {RUN}\n"
    ))
}

/// An Environment Template whose Environment `E` has `enableIf: "<expr>"`.
fn et_enable_if(expr: &str) -> String {
    format!(
        "{ENV_HEAD}parameterDefinitions: [{{name: Q, type: STRING, default: q}}]\n\
         environment:\n  name: E\n  \
         envParameterDefinitions: [{{name: S, type: STRING, default: s}}]\n  \
         enableIf: \"{expr}\"\n  variables: {{V: x}}\n"
    )
}

/// Two wrapping Job Environments, `Outer` and `Inner`, with the given
/// `enableIf`s (`None` for absent), and parameter `UseInner`.
fn two_wrappers(outer: Option<&str>, inner: Option<&str>) -> String {
    let field = |e: Option<&str>| e.map(|e| format!("  enableIf: {e}\n")).unwrap_or_default();
    format!(
        "{WRAP_HEAD}parameterDefinitions: [{{name: UseInner, type: STRING, default: 'yes'}}]\n\
         jobEnvironments:\n- name: Outer\n{}  {WRAP}\n- name: Inner\n{}  {WRAP}\n{STEP}",
        field(outer),
        field(inner)
    )
}

/// The conflict of a Step's `max: 1` GPU with an Environment's `min: 4`, as
/// `check_environment_templates` and job creation report it, for
/// `environment` at `path`.
fn gpu_conflict(path: &str, environment: &str) -> String {
    amount_conflict(
        "JobTemplate -> steps[0]",
        "S",
        "amount.worker.gpu",
        &format!(
            "{path} -> hostRequirements (Environment '{environment}') requires min 4, and \
             JobTemplate -> steps[0] -> hostRequirements requires max 1"
        ),
    )
}

/// A Step whose `let` binding `r` fails (`/a/b` is not relative to
/// `/c`), and an entry for ON_REQUEST `R` whose value reads it, with
/// `enable_if`.
fn failing_let_entry(enable_if: &str) -> String {
    jt(&format!(
        "parameterDefinitions: [{{name: Root, type: STRING, default: /a/b}}, \
         {{name: Base, type: STRING, default: /c}}]\n\
         jobEnvironments:\n- {{name: R, activation: ON_REQUEST, \
         envParameterDefinitions: [{{name: P, type: STRING, default: d}}], variables: {{V: x}}}}\n\
         steps:\n- name: S\n  let: [\"r = string(path(Param.Root).relative_to(Param.Base))\"]\n  \
         dependencies: [{{environment: R, enableIf: {enable_if}, parameters: {{P: \"{{{{r}}}}\"}}}}]\n  \
         {RUN}\n"
    ))
}

const FAILING_LET_ERROR: &str = "steps[0] -> let[0]:\n\tInvalid expression in let binding \
     'r': relative_to failed: '/a/b' is not relative to '/c'\n  r = \
     string(path(Param.Root).relative_to(Param.Base))\n             \
     ~~~~~~~~~~~~~~~~~^~~~~~~~~~~~~~~~~~~~~~~";

// ── §4 item 6 and §7.6: the field ────────────────────────────────────

/// The `ENV_PARAMS` gate on `enableIf` in a Job, Step and Environment
/// Template's Environment (§4 item 6), and the §7.6 form rules on it.
#[test]
fn enable_if_needs_env_params_and_takes_an_expression_field_form() {
    let job = |exts: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09\n{exts}name: J\n\
             jobEnvironments:\n- {{name: E, enableIf: true, variables: {{V: x}}}}\n\
             steps:\n- name: S\n  stepEnvironments:\n  - {{name: L, enableIf: false, variables: {{V: x}}}}\n  \
             {RUN}\n"
        )
    };
    let et = |exts: &str| {
        format!(
            "specificationVersion: environment-2023-09\n{exts}\
             environment: {{name: E, enableIf: true, variables: {{V: x}}}}\n"
        )
    };
    let gated = |path: &str| gate(&format!("{path} -> enableIf"), "enableIf");
    let job_gates = vec![
        gated("jobEnvironments[0]"),
        gated("steps[0] -> stepEnvironments[0]"),
    ];
    let forms = jt(
        "parameterDefinitions: [{name: Mode, type: STRING, default: 'on'}]\n\
         jobEnvironments:\n\
         - {name: A, enableIf: \"{{ true }}\", variables: {V: x}}\n\
         - {name: B, enableIf: Param.Mode, variables: {V: x}}\n\
         - {name: C, enableIf: null, variables: {V: x}}\n\
         - {name: D, enableIf: 1, variables: {V: x}}\n\
         - {name: F, enableIf: \"None\", variables: {V: x}}\n\
         steps:\n- name: S\n  stepEnvironments:\n  - {name: L, enableIf: \"'x'\", variables: {V: x}}\n  \
         script: {actions: {onRun: {command: x}}}\n",
    );
    let form_errors = vec![
        "jobEnvironments[0] -> enableIf:\n\tInvalid expression: Set literals are not supported. \
         An expression field takes an expression without '{{ }}' (Template Schemas §7.6).\n  \
         {{ true }}\n  ^~~~~~~~~~"
            .to_string(),
        "jobEnvironments[1] -> enableIf:\n\thas type string, which does not fit type bool; an \
         expression field converts no type except int to float (Template Schemas §7.6)."
            .to_string(),
        "jobEnvironments[2] -> enableIf:\n\tmust not be null: an expression field of type bool \
         takes a boolean scalar or a string holding one expression (Template Schemas §7.6)."
            .to_string(),
        format!("jobEnvironments[3] -> enableIf:\n\t{NOT_FIT_INT}"),
        "jobEnvironments[4] -> enableIf:\n\thas type nulltype, which does not fit type bool \
         (Template Schemas §7.6)."
            .to_string(),
        "steps[0] -> stepEnvironments[0] -> enableIf:\n\thas type string, which does not fit \
         type bool; an expression field converts no type except int to float (Template \
         Schemas §7.6)."
            .to_string(),
    ];
    table(
        &[
            (
                "JT with EXPR only",
                (job("extensions: [EXPR]\n"), job_gates.clone()),
            ),
            ("JT with no extensions", (job(""), job_gates.clone())),
            (
                // Pass 8 checks an Environment's `enableIf` only with
                // ENV_PARAMS, so an undefined name adds nothing to the gate.
                "JT with no extensions, undefined names",
                (
                    "specificationVersion: jobtemplate-2023-09\nname: J\n\
                     jobEnvironments:\n- {name: E, enableIf: Param.Nope, variables: {V: x}}\n\
                     steps:\n- name: S\n  stepEnvironments:\n  \
                     - {name: L, enableIf: Param.Nope, variables: {V: x}}\n  \
                     script: {actions: {onRun: {command: x}}}\n"
                        .to_string(),
                    job_gates,
                ),
            ),
            (
                "JT with ENV_PARAMS",
                (job("extensions: [ENV_PARAMS, EXPR]\n"), vec![]),
            ),
            (
                "ET with EXPR only",
                (et("extensions: [EXPR]\n"), vec![gated("environment")]),
            ),
            (
                "ET with no extensions",
                (et(""), vec![gated("environment")]),
            ),
            (
                "ET with ENV_PARAMS",
                (et("extensions: [ENV_PARAMS, EXPR]\n"), vec![]),
            ),
            ("JT field forms", (forms, form_errors)),
            (
                "ET integer",
                (
                    format!(
                        "{ENV_HEAD}environment: {{name: E, enableIf: 1, variables: {{V: x}}}}\n"
                    ),
                    vec![format!("environment -> enableIf:\n\t{NOT_FIT_INT}")],
                ),
            ),
        ],
        |(doc, expected)| doc_expect(doc, expected),
    );
}

// ── §7.3.2: the enableIf's scopes ────────────────────────────────────

/// One position's `enableIf` scope: the names it reads, and the error for
/// each name it may not.
struct Scope {
    name: &'static str,
    doc: fn(&str) -> String,
    path: &'static str,
    ok: &'static [&'static str],
    err: &'static [(&'static str, &'static str)],
}

/// §7.3.2: a Job Environment's `enableIf` reads exactly its
/// `hostRequirements` scope (constraint 1: the Job Parameters' RawParam.*
/// and non-PATH Param.*, Job.Name, Job.EnvNames, and its own
/// Env.RawParam.* of any type and non-PATH Env.Param.*); a Step
/// Environment's reads the Step's template scope (constraint 2:
/// RawParam.*, non-PATH Param.*, Job.Name, Job.EnvNames, Step.Name and
/// the Step's let); an Environment Template's reads its own parameters;
/// none reads anything else (constraint 3). Each name is on its own: the
/// static check of `a and b` does not look at `b` when `a` is unresolved,
/// so a conjunction would test only `a`.
#[test]
fn an_enable_if_reads_exactly_its_scope() {
    const SCOPES: &[Scope] = &[
        Scope {
            name: "Job Environment",
            doc: job_env_enable_if,
            path: "jobEnvironments[1] -> enableIf",
            ok: &[
                "Param.N == 1",
                "RawParam.Dir != ''",
                "Job.Name != ''",
                "'E' in Job.EnvNames",
                "Env.Param.S == 's'",
                "Env.RawParam.S == 's'",
                "Env.RawParam.P != ''",
            ],
            err: &[
                (
                    "Param.Dir != ''",
                    "Undefined variable: 'Param.Dir'. Did you mean one of: Param.N, RawParam.Dir",
                ),
                (
                    "Env.Param.P != ''",
                    "Undefined variable: 'Env.Param.P'. Did you mean: Env.Param.S",
                ),
                (
                    "Env.Param.O != ''",
                    "Undefined variable: 'Env.Param.O'. Did you mean: Env.Param.S",
                ),
                ("Env.File.F != ''", "Undefined variable: 'Env.File.F'."),
                (
                    "Step.Name != ''",
                    "Undefined variable: 'Step.Name'. Did you mean: Job.Name",
                ),
                ("l == 1", "Undefined variable: 'l'."),
                (
                    "Task.Param.T == 1",
                    "Undefined variable: 'Task.Param.T'. Did you mean one of: Env.Param.S, \
                     RawParam.N",
                ),
                (
                    "Session.WorkingDirectory != ''",
                    "Undefined variable: 'Session.WorkingDirectory'.",
                ),
            ],
        },
        Scope {
            name: "Step Environment",
            doc: step_env_enable_if,
            path: "steps[0] -> stepEnvironments[0] -> enableIf",
            ok: &[
                "Param.N == 1",
                "RawParam.Dir != ''",
                "Job.Name != ''",
                "'Job' in Job.EnvNames",
                "Step.Name == 'S'",
                "l == 2",
            ],
            err: &[
                (
                    "Param.Dir != ''",
                    "Undefined variable: 'Param.Dir'. Did you mean one of: Param.N, RawParam.Dir",
                ),
                (
                    "Task.Param.T == 1",
                    "Undefined variable: 'Task.Param.T'. Did you mean: RawParam.N",
                ),
                (
                    "Session.WorkingDirectory != ''",
                    "Undefined variable: 'Session.WorkingDirectory'.",
                ),
                ("Env.File.F != ''", "Undefined variable: 'Env.File.F'."),
                (
                    "Env.Param.S != ''",
                    "Undefined variable: 'Env.Param.S'. Did you mean one of: Param.N, RawParam.N",
                ),
            ],
        },
        Scope {
            name: "Environment Template",
            doc: et_enable_if,
            path: "environment -> enableIf",
            ok: &[
                "Param.Q == 'q'",
                "RawParam.Q == 'q'",
                "Env.Param.S == 's'",
                "Env.RawParam.S == 's'",
                "Job.Name != ''",
                "'E' in Job.EnvNames",
            ],
            err: &[
                (
                    "Step.Name != ''",
                    "Undefined variable: 'Step.Name'. Did you mean: Job.Name",
                ),
                (
                    "Session.WorkingDirectory != ''",
                    "Undefined variable: 'Session.WorkingDirectory'.",
                ),
                (
                    "Session.HasPathMappingRules",
                    "Undefined variable: 'Session.HasPathMappingRules'.",
                ),
            ],
        },
    ];
    let mut rows: Vec<(String, (String, Vec<String>))> = Vec::new();
    for s in SCOPES {
        for expr in s.ok {
            rows.push((format!("{}: {expr}", s.name), ((s.doc)(expr), vec![])));
        }
        for (expr, message) in s.err {
            let expected = at(s.path, &format!("Invalid expression: {message}"));
            rows.push((
                format!("{}: {expr}", s.name),
                ((s.doc)(expr), vec![expected]),
            ));
        }
    }
    let rows: Vec<(&str, &(String, Vec<String>))> =
        rows.iter().map(|(n, c)| (n.as_str(), c)).collect();
    table(&rows, |(doc, expected)| doc_expect(doc, expected));
}

/// §7.3.2: an Environment's `enableIf` and `hostRequirements` read its
/// scope, at job creation with the Step's values.
/// Env.RawParam.<PATH> is the unmapped string, as RawParam.<PATH> of a Job
/// Parameter is, so both fields may read it, in a Job Environment and in
/// an attachment; it is bound as a `string` (and LIST[PATH] as
/// `list[string]`) at template validation and at job creation, so a
/// string-only method such as upper() works on it (`==` would not show the
/// difference, since it accepts a path too). A Job Environment's
/// `enableIf` reads `Job.EnvNames`, and resolves as its `hostRequirements`
/// do, with POSIX paths (§7.6).
#[test]
fn an_enable_if_reads_its_scope() {
    // A disables E by supplying /none; B takes /data.
    let raw_job_env = jt(
        "jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  \
         envParameterDefinitions: [{name: D, type: PATH, default: /data}]\n  \
         enableIf: \"Env.RawParam.D != '/none'\"\n  hostRequirements:\n    \
         attributes: [{name: attr.custom.dir, anyOf: [\"{{Env.RawParam.D.replace('/', '')}}\"]}]\n  \
         variables: {V: x}\n\
         steps:\n\
         - name: A\n  dependencies: [{environment: E, parameters: {D: /none}}]\n  \
         script: {actions: {onRun: {command: x}}}\n\
         - name: B\n  dependencies: [{environment: E}]\n  \
         script: {actions: {onRun: {command: x}}}\n",
    );
    let upper = |d: &str, entry: &str| {
        jt(&format!(
            "jobEnvironments:\n- name: E\n  envParameterDefinitions: [{{name: D, type: PATH{d}}}, \
             {{name: L, type: 'LIST[PATH]', default: [/a, /b]}}, {{name: Q, type: INT}}]\n  \
             enableIf: \"Env.RawParam.D.upper() != '/NONE' and Env.RawParam.L[1].upper() == '/B'\"\n  \
             variables: {{V: x}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: E{entry}}}]\n  {RUN}\n"
        ))
    };
    // A default of /none disables the attachment; /data enables it.
    let att = |d: &str| {
        format!(
            "{ENV_HEAD}environment:\n  name: A\n  envParameterDefinitions: [{{name: D, type: PATH, \
             default: {d}}}, {{name: L, type: 'LIST[PATH]', default: [/a, /b]}}]\n  \
             enableIf: \"Env.RawParam.D.upper() != '/NONE'\"\n  hostRequirements:\n    \
             attributes: [{{name: attr.custom.dir, anyOf: [\"{{{{Env.RawParam.D.upper().replace('/', \
             '')}}}}\", \"{{{{Env.RawParam.L[1].upper().replace('/', '')}}}}\"]}}]\n  \
             variables: {{V: x}}\n"
        )
    };
    table(
        &[
            (
                "Env.RawParam of a PATH in a Job Environment",
                Stages::of(raw_job_env).creates(
                    &[],
                    vec![
                        Expect::EnteredOwn(0, &[]),
                        Expect::EnteredOwn(1, &["E"]),
                        Expect::NoHostRequirements(0),
                        Expect::AnyOf(1, &["data"]),
                    ],
                ),
            ),
            // A known value: `/none` disables E. E applies to S, so S still
            // supplies Q (§3.2 constraint 7).
            (
                "a string: known value",
                Stages::of(upper(", default: /none", ", parameters: {Q: 1}"))
                    .creates(&[], vec![Expect::EnteredOwn(0, &[])]),
            ),
            // A value that does not convert is unknown, typed as a string:
            // only the value's own error, no enableIf type error. The
            // enableIf reads D, so a value that never converts is reported
            // at template validation.
            (
                "a string: a value that never converts",
                Stages::of(upper(
                    ", default: /none",
                    ", parameters: {D: \"{{ [1] }}\", Q: 1}",
                ))
                .rejects(&[
                    "steps[0] -> dependencies[0] -> parameters -> D:\n\tFailed to parse \
                     interpolation expression at [0, 9]. Cannot coerce list[int] to path",
                ]),
            ),
            (
                "a string: a value that does not convert at job creation",
                Stages::of(upper(
                    ", default: /none",
                    ", parameters: {D: \"{{ [1] if Job.Name != '' else '/x' }}\", Q: 1}",
                ))
                .fails(
                    &[],
                    &["steps[0] -> dependencies[0] -> parameters -> D:\n\tcould not be \
                       resolved as a value of type PATH: Cannot coerce list[int] to path"],
                ),
            ),
            // Missing values, at template validation: constraint 7 is
            // reported, whatever E's enableIf is.
            (
                "a string: missing values",
                Stages::of(upper("", ""))
                    .rejects(&[&at("steps[0]", &missing_parameters_message("S", "'D', 'Q' of Environment 'E'"))]),
            ),
            (
                "Env.RawParam of a PATH in an enabled attachment",
                Stages::of(jt(STEP))
                    .attach(&[&att("/data")])
                    .creates(&[], vec![Expect::AnyOf(0, &["DATA", "B"])]),
            ),
            (
                "Env.RawParam of a PATH in a disabled attachment",
                Stages::of(jt(STEP))
                    .attach(&[&att("/none")])
                    .creates(&[], vec![Expect::NoHostRequirements(0)]),
            ),
            (
                "Job.EnvNames",
                Stages::of(jt(&format!(
                    "jobEnvironments:\n- {{name: E, enableIf: \"'E' in Job.EnvNames\", variables: {{V: x}}}}\n\
                     - {{name: F, enableIf: \"'G' in Job.EnvNames\", variables: {{V: x}}}}\n{STEP}"
                )))
                .creates(
                    &[],
                    vec![
                        Expect::Environments(0, Some(vec![job_env_ref("E")])),
                        Expect::LeftOut(0, vec![job_env_ref("F")]),
                    ],
                ),
            ),
            (
                "POSIX paths",
                Stages::of(jt(&format!(
                    "jobEnvironments:\n- {{name: E, enableIf: \"string(path('C:\\\\a') / 'b') == \
                     'C:\\\\a/b'\", variables: {{V: x}}}}\n{STEP}"
                )))
                .creates(
                    &[],
                    vec![Expect::Environments(0, None), Expect::NothingLeftOut(0)],
                ),
            ),
        ],
        Stages::run,
    );
}

// ── A disabled Environment is still validated as written ─────────────

#[test]
fn a_disabled_environments_wrap_hooks_still_need_the_extension() {
    // The WRAP_ACTIONS gate applies whatever the Environment's enableIf.
    let src = jt(&format!(
        "jobEnvironments:\n- name: W\n  enableIf: false\n  {WRAP}\n\
         steps:\n- name: S\n  stepEnvironments:\n  - name: L\n    enableIf: false\n    {WRAP}\n  \
         {RUN}\n"
    ));
    let mut expected = Vec::new();
    for path in ["jobEnvironments[0]", "steps[0] -> stepEnvironments[0]"] {
        for hook in ["onWrapEnvEnter", "onWrapTaskRun", "onWrapEnvExit"] {
            expected.push(at(
                &format!("{path} -> script -> actions -> {hook}"),
                &format!("{hook} requires the WRAP_ACTIONS extension."),
            ));
        }
    }
    job_err(
        &src,
        &expected.iter().map(String::as_str).collect::<Vec<_>>(),
    );
}

// ── §3.2 constraint 7 holds whatever the enableIf ────────────────────

/// §3.2 constraint 7: a Step must supply every parameter without a
/// default of each Environment that applies to it, whatever that
/// Environment's own `enableIf` is. A BY_DEFAULT Job Environment no Step
/// declines applies to S, so template validation reports the missing value
/// whether its `enableIf` is `false`, `true`, an expression over a Job
/// Parameter, or one that reads only the missing value (§3.2.2 item 2: the
/// Step's entries that bear on it are known). An attachment that S does
/// not decline applies to it too, and check_environment_templates and job
/// creation report its missing value. A Step that declines a BY_DEFAULT
/// Environment through a disabled entry (§3.2 item 3.2) is exempt: the
/// Environment's `enableIf` is not evaluated for it, and constraint 7 does
/// not apply.
#[test]
fn constraint_7_holds_whatever_the_enable_if() {
    let src = |enable_if: &str, deps: &str| {
        jt(&format!(
            "parameterDefinitions: [{{name: Use, type: STRING, default: 'no'}}]\n\
             jobEnvironments:\n- name: Lic\n  envParameterDefinitions: [{{name: Product, type: \
             STRING}}]\n  enableIf: {enable_if}\n  variables: {{V: x}}\n\
             steps:\n- name: S\n{deps}  {RUN}\n"
        ))
    };
    let missing = at(
        "steps[0]",
        &missing_parameters_message("S", "'Product' of Environment 'Lic'"),
    );
    let rejected = |enable_if: &str| Stages::of(src(enable_if, "")).rejects(&[&missing]);
    let attached_missing = at(
        "JobTemplate -> steps[0]",
        &missing_attached_parameters_message(
            "S",
            "'P' of Environment 'Att' (EnvironmentTemplate[0])",
        ),
    );
    let attached = |enable_if: &str| {
        Stages::of(jt(STEP))
            .attach(&[&format!(
                "{ENV_HEAD}environment:\n  name: Att\n  envParameterDefinitions: [{{name: P, type: \
                 STRING}}]\n  enableIf: {enable_if}\n  variables: {{V: x}}\n"
            )])
            .check_rejects(&[&attached_missing])
            .fails(&[], &[&attached_missing])
    };
    // The Step's entry for Lic has an expression enableIf, so constraint 7
    // is decided at job creation.
    let declined = jt(&format!(
        "jobEnvironments:\n- name: Lic\n  envParameterDefinitions: [{{name: Product, type: STRING}}]\n  \
         enableIf: \"Env.Param.Product != ''\"\n  variables: {{V: x}}\n\
         steps:\n- name: S\n  dependencies: [{{environment: Lic, enableIf: \"Job.Name == 'K'\", \
         parameters: {{Product: p}}}}]\n  {RUN}\n"
    ));
    table(
        &[
            ("false", rejected("false")),
            ("true", rejected("true")),
            ("over a Job Parameter", rejected("\"Param.Use == 'yes'\"")),
            (
                "reading only the missing value",
                rejected("\"Env.Param.Product != ''\""),
            ),
            // Through an entry whose own enableIf is unknown at template
            // validation (so Lic is decided for S then) and `true` when the
            // Job is created: the entry supplies nothing, and Lic's
            // enableIf, `false` for S with Use 'no', does not lift
            // constraint 7 (§7.4.1 step 5).
            (
                "at job creation",
                Stages::of(src(
                    "\"Param.Use == 'yes'\"",
                    "  dependencies: [{environment: Lic, enableIf: \"Param.Use != 'maybe'\"}]\n",
                ))
                .valid()
                .fails(&[], &[&missing])
                .fails(&[("Use", "yes")], &[&missing]),
            ),
            // With Product supplied, Lic's enableIf decides whether S
            // enters it: `false` for S with Use 'no', so Lic is disabled.
            (
                "supplied",
                Stages::of(src(
                    "\"Param.Use == 'yes'\"",
                    "  dependencies: [{environment: Lic, parameters: {Product: p}}]\n",
                ))
                .creates(
                    &[],
                    vec![
                        Expect::EnteredOwn(0, &[]),
                        Expect::LeftOut(0, vec![job_env_ref("Lic")]),
                    ],
                )
                .creates(&[("Use", "yes")], vec![Expect::EnteredOwn(0, &["Lic"])]),
            ),
            ("attached true", attached("true")),
            ("attached false", attached("false")),
            ("attached true for S", attached("\"Job.Name == 'J'\"")),
            ("attached false for S", attached("\"Job.Name == 'K'\"")),
            (
                "attached, reading only the missing value",
                attached("\"Env.Param.P != ''\""),
            ),
            // The entry is disabled, so the Step declines Lic, and the
            // Step has no values for it. Declined is not disabled by the
            // Environment's own enableIf.
            (
                "declined",
                Stages::of(declined.clone()).creates(
                    &[],
                    vec![
                        Expect::EnteredOwn(0, &[]),
                        Expect::NoValues(0),
                        Expect::LeftOut(0, vec![]),
                    ],
                ),
            ),
            // Enabled, the entry supplies the value and Lic is entered.
            (
                "declining entry enabled",
                Stages::of(declined.replace("name: J\n", "name: K\n"))
                    .creates(&[], vec![Expect::EnteredOwn(0, &["Lic"])]),
            ),
        ],
        Stages::run,
    );
}

// ── RFC 0008: the single-layer rule counts the Environments certainly entered ───

/// RFC 0008: the single-layer rule counts only the Environments certainly
/// entered. Both certainly entered are rejected at template validation; a
/// constant expression is a concrete bool with every value unknown, so
/// `"true"` is known at template validation too (§7.6 rule 5). A scalar
/// false counts as not entered, for a Job and a Step Environment. An
/// expression that reads a Job Parameter or the Step defers the rule to
/// job creation: accepted at template validation, and rejected or not by
/// its value. Whatever an expression resolves to, two other wrappers
/// certainly entered break the rule at template validation. A Job
/// Environment whose `enableIf` fails for S is checked as if it is not
/// disabled: §7.4.1 steps 5-8 are taken together, so the single-layer rule
/// (step 7) reports it too, after the `enableIf` error (step 6), with a
/// singular note for one Step.
#[test]
fn single_layer_rule_counts_only_environments_certainly_entered() {
    let at_validation = two_wrap_layers("steps[0]", &["'Outer'", "'Inner'"]);
    let step_env = |enable_if: &str| {
        format!(
            "{WRAP_HEAD}jobEnvironments:\n- name: Outer\n  {WRAP}\n\
             steps:\n- name: S\n  stepEnvironments:\n  - name: Inner\n    enableIf: {enable_if}\n    \
             {WRAP}\n  {RUN}\n"
        )
    };
    let step_layers = two_wrap_layers("steps[0]", &["'Outer'", "'Inner' (stepEnvironments)"]);
    table(
        &[
            (
                "both entered",
                Stages::of(two_wrappers(None, None)).rejects(&[&at_validation]),
            ),
            (
                "both entered, true",
                Stages::of(two_wrappers(Some("true"), None)).rejects(&[&at_validation]),
            ),
            (
                "both entered, \"true\"",
                Stages::of(two_wrappers(None, Some("\"true\""))).rejects(&[&at_validation]),
            ),
            (
                "inner false",
                Stages::of(two_wrappers(Some("true"), Some("false")))
                    .creates(&[], vec![Expect::EnteredOwn(0, &["Outer"])]),
            ),
            (
                "inner over a Job Parameter",
                Stages::of(two_wrappers(None, Some("\"Param.UseInner == 'yes'\"")))
                    .valid()
                    .fails(&[], &[&at_validation])
                    .creates(
                        &[("UseInner", "no")],
                        vec![
                            Expect::EnteredOwn(0, &["Outer"]),
                            Expect::LeftOut(0, vec![job_env_ref("Inner")]),
                        ],
                    ),
            ),
            (
                "Step Environment false",
                Stages::of(step_env("false")).valid(),
            ),
            (
                "Step Environment true",
                Stages::of(step_env("true")).rejects(&[&step_layers]),
            ),
            (
                "Step Environment expression true",
                Stages::of(step_env("\"Step.Name == 'S'\""))
                    .valid()
                    .fails(&[], &[&step_layers]),
            ),
            (
                "Step Environment expression false",
                Stages::of(step_env("\"Step.Name == 'T'\""))
                    .creates(&[], vec![Expect::NoStepEnvironments(0)]),
            ),
            // Outer and Inner are certainly entered; Maybe's enableIf is an
            // expression.
            (
                "two certain beside an expression",
                Stages::of(format!(
                    "{WRAP_HEAD}jobEnvironments:\n- name: Outer\n  {WRAP}\n- name: Inner\n  \
                     enableIf: true\n  {WRAP}\n- name: Maybe\n  enableIf: \"Job.Name == 'K'\"\n  \
                     {WRAP}\n{STEP}"
                ))
                .rejects(&[&at_validation]),
            ),
            (
                "failed enableIf",
                Stages::of(format!(
                    "{WRAP_HEAD}jobEnvironments:\n- name: Outer\n  \
                     enableIf: \"None if Job.Name == 'J' else true\"\n  {WRAP}\nsteps:\n- name: S\n  \
                     stepEnvironments:\n  - name: Inner\n    {WRAP}\n  {RUN}\n"
                ))
                .fails(
                    &[],
                    &[
                        "jobEnvironments[0] -> enableIf:\n\tresolved to null, which does not fit \
                         type bool (Template Schemas §7.6). Evaluated for Step 'S'.",
                        &step_layers,
                    ],
                ),
            ),
        ],
        Stages::run,
    );
}

// ── §7.4.1 step 6: decided per Step at job creation ──────────────────

#[test]
fn a_job_environment_is_decided_per_step_with_its_effective_values() {
    let created = create_ok(
        &jt(r#"jobEnvironments:
- name: First
  variables: {V: x}
- name: Conda
  envParameterDefinitions:
  - {name: Packages, type: STRING, default: none}
  enableIf: "Env.Param.Packages != 'none'"
  hostRequirements:
    amounts: [{name: amount.worker.gpu, min: 1}]
  variables: {CONDA: "{{Env.Param.Packages}}"}
steps:
- name: A
  dependencies:
  - environment: Conda
    parameters: {Packages: colmap}
  script: {actions: {onRun: {command: x}}}
- name: B
  script: {actions: {onRun: {command: x}}}
- name: C
  script: {actions: {onRun: {command: x}}}
"#),
        &[],
        &[],
    );
    let job = &created.job;
    // A supplies Packages and enters Conda, with its values and its host
    // requirements.
    assert_eq!(entered_own(job, 0), ["First", "Conda"]);
    assert_eq!(entered_unless_every(job, &job.steps[0]), None);
    assert_eq!(
        rendered_values(&job.steps[0]),
        ["JobTemplate/Conda: Packages=string:colmap"]
    );
    assert!(job.steps[0].host_requirements.is_some());
    // B and C take the default, for which enableIf is false: they enter
    // only First, have no values for Conda, and get none of its host
    // requirements.
    for s in [1, 2] {
        assert_eq!(entered_own(job, s), ["First"]);
        assert_eq!(
            entered_unless_every(job, &job.steps[s]),
            Some(vec![job_env_ref("First")])
        );
        assert_eq!(job.steps[s].environment_parameters, None);
        assert_eq!(job.steps[s].host_requirements, None);
    }
    assert_eq!(
        (0..3)
            .map(|s| left_out_refs(&created, s))
            .collect::<Vec<_>>(),
        [
            vec![],
            vec![job_env_ref("Conda")],
            vec![job_env_ref("Conda")]
        ]
    );
    // `enters_same_job_environments` compares the final sets: B and C enter the same
    // Job Environments, and A's differ from both.
    assert!(job.steps[1].enters_same_job_environments(&job.steps[2]));
    assert!(!job.steps[0].enters_same_job_environments(&job.steps[1]));
    // Job.EnvNames still lists Conda (§7.3.1).
    let names: Vec<&str> = job
        .job_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, ["First", "Conda"]);
}

#[test]
fn a_disabled_environments_host_requirements_are_not_resolved() {
    // E's amount resolves to a negative min for the default -1, which
    // would be an error; enableIf is false for that value, so the
    // requirements are never resolved for B.
    let src = r#"
specificationVersion: jobtemplate-2023-09
extensions: [ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]
name: J
jobEnvironments:
- name: E
  envParameterDefinitions: [{name: N, type: INT, default: -1}]
  enableIf: "Env.Param.N >= 0"
  hostRequirements:
    amounts: [{name: amount.custom, min: "{{Env.Param.N}}"}]
  variables: {V: x}
steps:
- name: A
  dependencies: [{environment: E, parameters: {N: 2}}]
  script: {actions: {onRun: {command: x}}}
- name: B
  script: {actions: {onRun: {command: x}}}
"#;
    let job = create_ok(src, &[], &[]).job;
    assert_eq!(entered_own(&job, 1), Vec::<String>::new());
    assert_eq!(job.steps[1].host_requirements, None);
    let a = job.steps[0].host_requirements.as_ref().unwrap();
    assert_eq!(a.amounts.as_ref().unwrap()[0].min, Some(2.0));
    // With enableIf true for every value, B's requirements are resolved
    // and fail.
    create_err(
        &src.replace("\"Env.Param.N >= 0\"", "true"),
        &[],
        &[],
        "JobTemplate",
        &[
            "jobEnvironments[0] -> hostRequirements -> amounts[0] -> min:\n\tmust \
           be non-negative. Resolved for Step 'B'.",
        ],
    );
}

#[test]
fn a_step_environment_is_decided_with_the_steps_let() {
    let src = jt(
        r#"parameterDefinitions: [{name: Use, type: STRING, default: 'no'}]
steps:
- name: S
  let: [wanted = Param.Use == 'yes']
  stepEnvironments:
  - {name: Scratch, enableIf: "wanted", variables: {V: x}}
  - {name: Always, variables: {V: x}}
  script: {actions: {onRun: {command: x}}}
"#,
    );
    let created = create_ok(&src, &[], &[]);
    let envs: Vec<&str> = created.job.steps[0]
        .step_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(envs, ["Always"]);
    assert_eq!(
        left_out_step_environments(&created, 0),
        ["Scratch".to_string()]
    );
    let created = create_ok(&src, &[], &[("Use", "yes")]);
    assert_eq!(
        created.job.steps[0]
            .step_environments
            .as_ref()
            .unwrap()
            .len(),
        2
    );
    assert!(left_out_refs(&created, 0).is_empty());
    assert!(left_out_step_environments(&created, 0).is_empty());
    // Every Step Environment disabled: the Step has none.
    let only = src.replace("  - {name: Always, variables: {V: x}}\n", "");
    let created = create_ok(&only, &[], &[]);
    assert_eq!(created.job.steps[0].step_environments, None);
    // A null result is an error for the Job Template, at the field.
    create_err(
        &src.replace("\"wanted\"", "\"None if not wanted else true\""),
        &[],
        &[],
        "JobTemplate",
        &[
            "steps[0] -> stepEnvironments[0] -> enableIf:\n\tresolved to null, which does not fit \
           type bool (Template Schemas §7.6).",
        ],
    );
}

/// A Job Environment's `enableIf` is evaluated under the caller's
/// expression budgets (§7.4.1 step 6), and with the default budgets it
/// evaluates.
#[test]
fn a_job_environments_enable_if_runs_under_the_caller_limits() {
    table(
        &[
            (
                "operations",
                (
                    CallerLimits {
                        max_eval_operations: Some(50),
                        ..Default::default()
                    },
                    "sum([1] * Param.N) > 0",
                    "could not be evaluated: Expression operation count (1004) exceeded limit \
                     (50). Evaluated for Step 'S'.",
                ),
            ),
            (
                "memory",
                (
                    CallerLimits {
                        max_eval_memory_bytes: Some(2000),
                        ..Default::default()
                    },
                    "len([1] * Param.N) > 0",
                    "could not be evaluated: Expression memory usage (64384 bytes) exceeded \
                     limit (2000 bytes). Evaluated for Step 'S'.",
                ),
            ),
        ],
        |(limits, enable_if, message)| {
            let s = submission(
                &jt(&format!(
                    "parameterDefinitions: [{{name: N, type: INT, default: 1000}}]\n\
                     jobEnvironments:\n- {{name: E, enableIf: \"{enable_if}\", variables: \
                     {{V: x}}}}\n{STEP}"
                )),
                &[],
                &[],
            );
            let ctx = template_ctx(&s.jt).with_caller_limits(limits.clone());
            let err = s.create_with(&[], &ctx).unwrap_err();
            assert_errors(
                &err.to_string(),
                "JobTemplate",
                &[&at("jobEnvironments[0] -> enableIf", message)],
            );
            let created = s.create().unwrap();
            assert_eq!(
                entered_unless_every(&created.job, &created.job.steps[0]),
                None
            );
        },
    );
}

#[test]
fn a_failing_let_is_one_error_whatever_reads_it() {
    // The Step's `let` bindings are evaluated once, with POSIX semantics
    // (§7.3.2, Expression Language §1.2.1), for every field of the Step, so
    // a binding that fails is the same one error whether the entry whose
    // value reads it is enabled, disabled by the scalar `false`, or
    // disabled by an expression.
    let mut errors = Vec::new();
    for enable_if in [
        "false",
        "\"Step.Name == 'Q'\"",
        "true",
        "\"Step.Name == 'S'\"",
    ] {
        let err = create(&failing_let_entry(enable_if), &[], &[])
            .expect_err(enable_if)
            .to_string();
        errors.push(err);
    }
    assert_errors(&errors[0], "JobTemplate", &[FAILING_LET_ERROR]);
    assert!(errors.iter().all(|e| *e == errors[0]), "{errors:#?}");
}

#[test]
fn enable_ifs_and_entry_values_read_the_same_let_value() {
    // `p` is read by an entry value and by a Step Environment's and the
    // entry's enableIfs. All are TEMPLATE-scope fields, so each reads the
    // one POSIX value.
    let created = create_ok(
        &jt(&format!(
            "jobEnvironments:\n- {{name: E, activation: ON_REQUEST, \
             envParameterDefinitions: [{{name: N, type: STRING}}], variables: {{V: x}}}}\n\
             steps:\n- name: S\n  let: [\"p = string(path('/a') / 'b')\"]\n  \
             dependencies: [{{environment: E, enableIf: \"p == '/a/b'\", parameters: {{N: \"{{{{ p }}}}\"}}}}]\n  \
             stepEnvironments:\n  - {{name: Posix, enableIf: \"p == '/a/b'\", variables: {{V: x}}}}\n  \
             {RUN}\n"
        )),
        &[],
        &[],
    );
    let job = created.job;
    let names: Vec<&str> = job.steps[0]
        .step_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, ["Posix"]);
    assert_eq!(
        rendered_values(&job.steps[0]),
        ["JobTemplate/E: N=string:/a/b"]
    );
}

#[test]
fn a_step_environments_enable_if_error_is_not_reported_when_the_steps_let_fails() {
    // A Step's `let` binding that fails leaves the Step uninstantiable, so
    // the Step Environment's failing enableIf (§7.4.1 step 6) is not
    // reported; it is once the binding is fixed.
    let src = jt(&format!(
        "parameterDefinitions: [{{name: S, type: STRING, default: x}}, \
         {{name: Root, type: STRING, default: /a/b}}, {{name: Base, type: STRING, default: /c}}]\n\
         jobEnvironments:\n- {{name: R, activation: ON_REQUEST, \
         envParameterDefinitions: [{{name: P, type: STRING}}], variables: {{V: x}}}}\n\
         steps:\n- name: S\n  let: [\"r = string(path(Param.Root).relative_to(Param.Base))\"]\n  \
         dependencies: [{{environment: R, parameters: {{P: \"{{{{r}}}}\"}}}}]\n  \
         stepEnvironments:\n  - {{name: SE, enableIf: \"int(Param.S) > 0\", variables: {{V: x}}}}\n  \
         {RUN}\n"
    ));
    create_err(&src, &[], &[], "JobTemplate", &[FAILING_LET_ERROR]);
    create_err(
        &src,
        &[],
        &[("Root", "/a/b"), ("Base", "/a")],
        "JobTemplate",
        &[
            "steps[0] -> stepEnvironments[0] -> enableIf:\n\tcould not be evaluated: Cannot \
           convert 'x' to int\n  int(Param.S) > 0\n  ^~~~~~~~~~~~",
        ],
    );
}

// ── check_environment_templates: a disabled Environment contributes nothing ───

/// A Job Template, its attachments, and the error `check_environment_templates` reports, if any.
type CheckRow = (String, Vec<String>, Option<String>);

/// `check_environment_templates` counts only the Environments certainly
/// entered, for the single-layer rule (RFC 0008) and for combining literal
/// host requirements (§3.3.3): an attached, Job or Step Environment whose
/// `enableIf` is the scalar false, or an ON_REQUEST one behind a
/// literal-false entry, is not entered; one whose `enableIf` reads a value
/// unknown before job creation (`Job.Name`) is left to job creation; `true`
/// and the constant expression `"true"` are known (§7.6 rule 5). Each row
/// is the Job Template, the attachments, and the error, if any.
#[test]
fn check_environment_templates_counts_only_certainly_entered_environments() {
    let wrap_att = |enable_if: &str| {
        format!("{WRAP_ENV_HEAD}environment:\n  name: Att\n{enable_if}  {WRAP}\n")
    };
    let att = wrap_att("");
    let maybe = format!(
        "{WRAP_ENV_HEAD}environment:\n  name: Maybe\n  enableIf: \"Job.Name == 'K'\"\n  {WRAP}\n"
    );
    let plain = format!("{ENV_HEAD}environment: {{name: Plain, variables: {{V: x}}}}\n");
    let other = format!("{ENV_HEAD}environment: {{name: Other, variables: {{V: x}}}}\n");
    let own = |enable_if: &str| {
        format!("{WRAP_HEAD}jobEnvironments:\n- name: Own\n{enable_if}  {WRAP}\n{STEP}")
    };
    let mine = |enable_if: &str| {
        format!(
            "{WRAP_HEAD}steps:\n- name: S\n  stepEnvironments:\n  - name: Mine\n    \
             enableIf: {enable_if}\n    {WRAP}\n  {RUN}\n"
        )
    };
    let gpu_att = |enable_if: &str| {
        format!(
            "{ENV_HEAD}environment:\n  name: Gpu\n  enableIf: {enable_if}\n  \
             hostRequirements: {{amounts: [{{name: amount.worker.gpu, min: 4}}]}}\n  \
             variables: {{V: x}}\n"
        )
    };
    let gpu_step = jt(
        "steps:\n- name: S\n  hostRequirements: {amounts: [{name: amount.worker.gpu, max: 1}]}\n  \
         script: {actions: {onRun: {command: x}}}\n",
    );
    let gpu_own = |enable_if: &str| {
        jt(&format!(
            "jobEnvironments:\n- name: Gpu\n  enableIf: {enable_if}\n  \
             hostRequirements: {{amounts: [{{name: amount.worker.gpu, min: 4}}]}}\n  variables: {{V: x}}\n\
             steps:\n- name: S\n  hostRequirements: {{amounts: [{{name: amount.worker.gpu, max: 1}}]}}\n  \
             {RUN}\n"
        ))
    };
    let layers = |second: &str| {
        two_wrap_layers(
            "JobTemplate -> steps[0]",
            &["'Att' (EnvironmentTemplate[0])", second],
        )
    };
    let enable_if = |e: &str| format!("  enableIf: {e}\n");
    let on_request_wrap = format!(
        "{WRAP_HEAD}jobEnvironments:\n- name: Own\n  activation: ON_REQUEST\n  {WRAP}\n\
         steps:\n- name: S\n  dependencies: [{{environment: Own, enableIf: false}}]\n  {RUN}\n"
    );
    let on_request_gpu = jt(
        "jobEnvironments:\n- name: Own\n  activation: ON_REQUEST\n  \
         hostRequirements: {amounts: [{name: amount.worker.gpu, min: 4}]}\n  variables: {V: x}\n\
         steps:\n- name: S\n  hostRequirements: {amounts: [{name: amount.worker.gpu, max: 1}]}\n  \
         dependencies: [{environment: Own, enableIf: false}]\n  \
         script: {actions: {onRun: {command: x}}}\n",
    );
    let att_gpu = gpu_conflict("EnvironmentTemplate[0] -> environment", "Gpu");
    let own_gpu = gpu_conflict("JobTemplate -> jobEnvironments[0]", "Gpu");
    let rows: Vec<(&str, CheckRow)> = vec![
        // The wrap layers.
        (
            "attached false",
            (own(""), vec![wrap_att(&enable_if("false"))], None),
        ),
        (
            "attached Job.Name",
            (
                own(""),
                vec![wrap_att(&enable_if("\"Job.Name == 'J'\""))],
                None,
            ),
        ),
        (
            "attached true",
            (
                own(""),
                vec![wrap_att(&enable_if("true"))],
                Some(layers("'Own'")),
            ),
        ),
        (
            "attached \"true\"",
            (
                own(""),
                vec![wrap_att(&enable_if("\"true\""))],
                Some(layers("'Own'")),
            ),
        ),
        (
            "Job Environment false",
            (own(&enable_if("false")), vec![att.clone()], None),
        ),
        (
            "Job Environment Job.Name",
            (
                own(&enable_if("\"Job.Name == 'J'\"")),
                vec![att.clone()],
                None,
            ),
        ),
        (
            "Job Environment true",
            (
                own(&enable_if("true")),
                vec![att.clone()],
                Some(layers("'Own'")),
            ),
        ),
        (
            "Job Environment \"true\"",
            (
                own(&enable_if("\"true\"")),
                vec![att.clone()],
                Some(layers("'Own'")),
            ),
        ),
        (
            "Step Environment false",
            (mine("false"), vec![att.clone()], None),
        ),
        (
            "Step Environment Job.Name",
            (mine("\"Job.Name == 'J'\""), vec![att.clone()], None),
        ),
        (
            "Step Environment true",
            (
                mine("true"),
                vec![att.clone()],
                Some(layers("'Mine' (stepEnvironments)")),
            ),
        ),
        (
            "Step Environment \"true\"",
            (
                mine("\"true\""),
                vec![att.clone()],
                Some(layers("'Mine' (stepEnvironments)")),
            ),
        ),
        (
            "two certain wrappers beside an expression one",
            (
                own(""),
                vec![att.clone(), maybe.clone()],
                Some(layers("'Own'")),
            ),
        ),
        (
            "one certain wrapper beside an expression one",
            (own(""), vec![plain, maybe], None),
        ),
        (
            "ON_REQUEST wrapper behind a false entry",
            (on_request_wrap, vec![att], None),
        ),
        // The literal host requirements.
        (
            "attached gpu false",
            (gpu_step.clone(), vec![gpu_att("false")], None),
        ),
        (
            "attached gpu Job.Name",
            (gpu_step.clone(), vec![gpu_att("\"Job.Name == 'K'\"")], None),
        ),
        (
            "attached gpu true",
            (gpu_step.clone(), vec![gpu_att("true")], Some(att_gpu)),
        ),
        (
            "Job Environment gpu false",
            (gpu_own("false"), vec![other.clone()], None),
        ),
        (
            "Job Environment gpu Job.Name",
            (gpu_own("\"Job.Name == 'J'\""), vec![other.clone()], None),
        ),
        (
            "Job Environment gpu true",
            (gpu_own("true"), vec![other.clone()], Some(own_gpu.clone())),
        ),
        (
            "Job Environment gpu \"true\"",
            (gpu_own("\"true\""), vec![other.clone()], Some(own_gpu)),
        ),
        (
            "ON_REQUEST gpu behind a false entry",
            (on_request_gpu, vec![other], None),
        ),
    ];
    table(&rows, |(job, envs, expected)| {
        let envs: Vec<&str> = envs.iter().map(String::as_str).collect();
        match expected {
            None => assert_eq!(check_ok(job, &envs), Vec::<String>::new()),
            Some(e) => check_err(job, &envs, "Submission", &[e]),
        }
    });
    // Job creation applies the expression: false for this Job's name.
    let created = create_ok(&gpu_step, &[&gpu_att("\"Job.Name == 'K'\"")], &[]);
    assert_eq!(
        entered_unless_every(&created.job, &created.job.steps[0]),
        Some(vec![])
    );
}

/// Steps whose effective values for the parameters an `enableIf` reads are
/// equal (§3.2.2) share one evaluation, however each value was written: a
/// FLOAT literal and a format string that resolves to the same text are
/// one value, and `2.50` is another, so the failure is reported twice.
#[test]
fn equal_values_written_differently_share_one_enable_if_evaluation() {
    let src = format!(
        "{HEAD}parameterDefinitions:\n- {{name: X, type: FLOAT, default: 2.5}}\n\
         jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  \
         enableIf: \"Env.Param.F / (Env.Param.F - Env.Param.F) > 0\"\n  \
         envParameterDefinitions: [{{name: F, type: FLOAT}}]\n  variables: {{V: x}}\nsteps:\n\
         - name: S0\n  dependencies: [{{environment: E, parameters: {{F: 2.5}}}}]\n  {RUN}\n\
         - name: S1\n  dependencies: [{{environment: E, parameters: {{F: \"{{{{Param.X}}}}\"}}}}]\n  {RUN}\n\
         - name: S2\n  dependencies: [{{environment: E, parameters: {{F: \"2.50\"}}}}]\n  {RUN}\n"
    );
    let failed = |steps: &str| {
        format!(
            "jobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Division by zero. \
             Evaluated for {steps}.\n  Env.Param.F / (Env.Param.F - Env.Param.F) > 0\n  \
             ~~~~~~~~~~~~^~~~~~~~~~~~~~~~~~~~~~~~~~~~~"
        )
    };
    create_err(
        &src,
        &[],
        &[],
        "JobTemplate",
        &[&failed("Steps 'S0' and 'S1'"), &failed("Step 'S2'")],
    );
}
