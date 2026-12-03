// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `ENV_PARAMS`: disabled Environments (Template Schemas §3.2.2).
//!
//! An Environment is disabled for a Step when its own `enableIf` is `false` for
//! the Step, evaluated with the Step's concrete values: a Step's effective value
//! that converts to its type is used whether or not it meets its constraints,
//! and an `enableIf` that reads a missing or unconvertible one is not
//! evaluated, so it does not disable the Environment. A disabled Environment
//! is still held to constraint 7 for every Step it applies to, but the Step's
//! values for it are not checked against their type and constraints, though
//! constraint 5 still applies. Template validation and
//! `check_environment_templates` check constraint 6 only for an Environment
//! known not to be disabled: its `enableIf` is absent or known `true`, or it
//! reads a literal value that does not convert (§3.2.2 item 2, §7.6 rule 5).

use crate::env_params_common::{
    ambiguous, amount_conflict, at, below_minimum, check_err_and_create_err,
    check_err_same_as_create, create_err, env, job_environment_without_default_and_plain_step,
    missing_attached_parameters_message, missing_parameters_message, not_allowed, table,
    undeclared, unreachable_ambiguous, unreachable_by_name, wrap_layers_for_steps, Created, Expect,
    Stages, ValidationThenCreation, ENV_HEAD, EVERY_SESSION, HEAD, RUN, STEP, UNDECLINED,
    UNDECLINED_PLAIN, WHATEVER,
};

/// A Job Environment `E` with the given `enableIf` line (empty for none)
/// and parameters `Mode` (STRING, `allowedValues: [a, b]`), `N` (INT), and
/// `L` (LIST[STRING]), and a Step supplying `values`.
fn job_env_with(enable_if: &str, values: &str) -> String {
    format!(
        "{HEAD}parameterDefinitions: [{{name: Use, type: STRING, default: 'no'}}]\n\
         jobEnvironments:\n- name: E\n{enable_if}  envParameterDefinitions:\n  \
         - {{name: Mode, type: STRING, allowedValues: [a, b], default: a}}\n  \
         - {{name: N, type: INT, default: 1}}\n  - {{name: L, type: 'LIST[STRING]', default: []}}\n  \
         variables: {{V: x}}\n\
         steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {values}}}]\n  {RUN}\n"
    )
}

/// A Job Environment `Lic` with the given `enableIf`, a STRING `Mode`
/// (default `off`), a required STRING `Product`, and an INT `Seats`
/// (default 1); its only Step supplies `values`.
fn lic(enable_if: &str, values: &str) -> String {
    format!(
        "{HEAD}jobEnvironments:\n- name: Lic\n  enableIf: \"{enable_if}\"\n  envParameterDefinitions:\n  \
         - {{name: Mode, type: STRING, default: 'off'}}\n  - {{name: Product, type: STRING}}\n  \
         - {{name: Seats, type: INT, default: 1}}\n  variables: {{V: x}}\n\
         steps:\n- name: S\n  dependencies: [{{environment: Lic, parameters: {values}}}]\n  {RUN}\n"
    )
}

/// A Job Environment `E` (activation `activation`) with INT parameters
/// `X` and `Y` without defaults and `enableIf: "Env.Param.X == 1"`; its
/// only Step requests it with `values`.
fn x_and_y(activation: &str, values: &str) -> String {
    format!(
        "{HEAD}jobEnvironments:\n- name: E\n  activation: {activation}\n  enableIf: \"Env.Param.X == \
         1\"\n  envParameterDefinitions: [{{name: X, type: INT}}, {{name: Y, type: INT}}]\n  \
         variables: {{V: x}}\n\
         steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {values}}}]\n  {RUN}\n"
    )
}

/// A Job Environment `Lic` whose `enableIf` is `enable_if`, with an INT
/// parameter `Seats` that Step A supplies as `{{Param.N}}`.
fn seats(enable_if: &str) -> String {
    format!(
        "{HEAD}parameterDefinitions:\n- {{name: N, type: STRING, default: many}}\n\
         - {{name: Use, type: STRING, default: 'no'}}\n\
         jobEnvironments:\n- name: Lic\n  activation: ON_REQUEST\n  enableIf: \"{enable_if}\"\n  \
         envParameterDefinitions: [{{name: Seats, type: INT}}]\n  variables: {{V: x}}\n\
         steps:\n- name: A\n  dependencies: [{{environment: Lic, parameters: {{Seats: \
         \"{{{{Param.N}}}}\"}}}}]\n  {RUN}\n"
    )
}

const SEATS_NOT_INT: &str = "steps[0] -> dependencies[0] -> parameters -> Seats:\n\tcould not \
                             be resolved as a value of type INT: Cannot convert 'many' to int: \
                             invalid digit found in string\n  Param.N\n  ~~~~~~^";

/// Template validation's error for the literal `many` supplied to the INT `Seats`.
const SEATS_MANY: &str = "steps[0] -> dependencies[0] -> parameters -> Seats:\n\tis not a valid \
                          INT value: Cannot parse 'many' as integer";

/// Pass 8's error for `"{{ 'x' }}"` supplied to Step 0's INT parameter `name`.
fn x_not_int(name: &str) -> String {
    format!(
        "steps[0] -> dependencies[0] -> parameters -> {name}:\n\tFailed to parse interpolation \
         expression at [0, 9]. Cannot convert 'x' to int: invalid digit found in string\n  'x'\n  \
         ^~~"
    )
}

/// The error of attachment 0's `enableIf`, which resolved to null for `steps`.
fn resolves_to_null(steps: &str) -> String {
    format!(
        "EnvironmentTemplate[0] -> environment -> enableIf:\n\tresolved to null, which does not \
         fit type bool (Template Schemas §7.6). Evaluated for {steps}."
    )
}

// ── §3.2.2 and §7.6 rule 5: values are checked only where the Environment is not disabled ───

/// §3.2.2 and §7.6 rule 5: template validation and
/// check_environment_templates check a value only for an Environment known
/// not to be disabled (its `enableIf` absent, known `true`, or reading a
/// literal that does not convert), and job creation only where the
/// `enableIf` does not disable it, a resolved `default` only for a Step it
/// is not disabled for; constraint 5, the value forms and constraint 7
/// apply whatever the `enableIf`. A PATH value is checked only against its
/// constraints (§4.5 items 2-3), so a relative value is no error in either
/// case and one outside `allowedValues` is one only where the Environment
/// is enabled.
#[test]
fn value_checks_follow_what_is_known() {
    let mode_c = not_allowed(
        "steps[0] -> dependencies[0] -> parameters -> Mode",
        "Mode",
        "c",
    );
    let lic_missing = at(
        "steps[0]",
        &missing_parameters_message("S", "'Product' of Environment 'Lic'"),
    );
    let typed = "{N: \"{{ 'x' }}\", L: \"a{{Param.Use}}\"}";
    let use_expr = "  enableIf: \"Param.Use == 'yes'\"\n";
    // A literal 0 for an INT with minValue 1 converts, so the enableIf
    // reads it.
    let count = |enable_if: &str| {
        format!(
            "{HEAD}jobEnvironments:\n- name: E\n  envParameterDefinitions: [{{name: Count, type: \
             INT, minValue: 1, default: 1}}]\n  enableIf: \"{enable_if}\"\n  variables: {{V: x}}\n\
             steps:\n- name: S\n  dependencies: [{{environment: E, parameters: {{Count: 0}}}}]\n  \
             {RUN}\n"
        )
    };
    // Lic reads R as its range_expr: `len(R)` counts its 5 integers, not
    // the characters of a string.
    let ranged = |enable_if: &str, deps: &str| {
        format!(
            "{HEAD}jobEnvironments:\n- name: Lic\n  enableIf: \"{enable_if}\"\n  \
             envParameterDefinitions:\n  - {{name: R, type: RANGE_EXPR, default: '1,3,5,7,9'}}\n  \
             - {{name: Seats, type: INT}}\n  variables: {{V: x}}\n\
             steps:\n- name: S\n{deps}  {RUN}\n"
        )
    };
    let many = "  dependencies: [{environment: Lic, parameters: {Seats: many}}]\n";
    let lic_many = "{Seats: many, Product: p}";
    let path_jt = [
        HEAD,
        "parameterDefinitions: [{name: U, type: STRING, default: 'no'}]\n\
         jobEnvironments:\n- name: E\n  envParameterDefinitions: [{name: D, type: PATH, \
         allowedValues: [/ok, relative/dir]}, {name: L, type: 'LIST[PATH]', default: []}]\n  \
         enableIf: \"Param.U == 'yes'\"\n  \
         variables: {V: x}\nsteps:\n- name: S\n  dependencies: [{environment: E, parameters: \
         {D: DVALUE, L: [rel]}}]\n  ",
        RUN,
        "\n",
    ]
    .concat();
    // An attachment's literal outside allowedValues, beside an undeclared
    // key and a missing value, for `check_environment_templates`.
    let lic_att = |enable_if: &str| {
        format!(
            "{ENV_HEAD}environment:\n  name: Lic\n  enableIf: {enable_if}\n  envParameterDefinitions:\n  \
             - {{name: Mode, type: STRING, allowedValues: [a, b], default: a}}\n  \
             - {{name: P, type: STRING}}\n  variables: {{V: x}}\n"
        )
    };
    let att_jt = [
        HEAD,
        "steps:\n- name: S\n  dependencies: [{environment: Lic, parameters: {Mode: c, X: 1}}]\n  ",
        RUN,
        "\n",
    ]
    .concat();
    let att_undeclared = undeclared(
        "JobTemplate -> steps[0] -> dependencies[0]",
        "S",
        "X",
        "'Lic' (EnvironmentTemplate[0])",
        "Mode, P",
    );
    let att_not_allowed = not_allowed(
        "JobTemplate -> steps[0] -> dependencies[0] -> parameters -> Mode",
        "Mode",
        "c",
    );
    let att_missing = at(
        "JobTemplate -> steps[0]",
        &missing_attached_parameters_message(
            "S",
            "'P' of Environment 'Lic' (EnvironmentTemplate[0])",
        ),
    );
    let all_checks = [
        att_undeclared.as_str(),
        att_missing.as_str(),
        att_not_allowed.as_str(),
    ];
    // Seats's default resolves to `many`, which does not convert to INT.
    // Lic's enableIf reads Env.Param.Mode, which B supplies `on` and A
    // takes as `off`.
    let default_att = [
        ENV_HEAD,
        "parameterDefinitions: [{name: S, type: STRING, default: many}]\n\
         environment:\n  name: Lic\n  enableIf: \"Env.Param.Mode == 'on'\"\n  \
         envParameterDefinitions:\n  - {name: Mode, type: STRING, default: 'off'}\n  \
         - {name: Seats, type: INT, default: \"{{Param.S}}\"}\n  variables: {V: x}\n",
    ]
    .concat();
    let default_jt = [
        HEAD,
        "steps:\n- name: A\n  ",
        RUN,
        "\n- name: B\n  dependencies: [{environment: Lic, parameters: {Mode: 'on'}}]\n  ",
        RUN,
        "\n",
    ]
    .concat();
    table(
        &[
            // A literal outside allowedValues: checked at template
            // validation for an absent or `true` enableIf, not at all for
            // `false`, and only at job creation, where enabled, for an
            // expression.
            (
                "literal: absent",
                Stages::of(job_env_with("", "{Mode: c}")).rejects(&[&mode_c]),
            ),
            (
                "literal: true",
                Stages::of(job_env_with("  enableIf: true\n", "{Mode: c}")).rejects(&[&mode_c]),
            ),
            (
                "literal: false",
                Stages::of(job_env_with("  enableIf: false\n", "{Mode: c}"))
                    .creates(&[], vec![]),
            ),
            (
                "literal: expression",
                Stages::of(job_env_with(use_expr, "{Mode: c}"))
                    .valid()
                    .creates(&[], vec![])
                    .fails(&[("Use", "yes")], &[&mode_c]),
            ),
            // A single expression's static type (pass 8) and a LIST
            // value's single-expression form are checks of the value's
            // type, so neither applies to a disabled or undetermined
            // Environment.
            (
                "format string type: absent",
                Stages::of(job_env_with("", typed)).rejects(&[
                    &x_not_int("N"),
                    "steps[0] -> dependencies[0] -> parameters -> L:\n\ta LIST[STRING] parameter \
                     has no string form, so a format-string value for it must be a single '{{ }}' \
                     expression.",
                ]),
            ),
            (
                "format string type: false",
                Stages::of(job_env_with("  enableIf: false\n", typed)).valid(),
            ),
            (
                "format string type: expression",
                Stages::of(job_env_with(use_expr, typed))
                    .valid()
                    .creates(&[], vec![]),
            ),
            // An undeclared key and a value no type has are errors
            // whatever the enableIf (§3.2.2 exempts only the checks of a
            // value against its parameter's type and constraints).
            (
                "constraint 5 and value forms: false",
                Stages::of(job_env_with(
                    "  enableIf: false\n",
                    "{Other: 1, Mode: null}",
                ))
                .rejects(&[
                    "steps[0] -> dependencies[0] -> parameters -> Mode:\n\tmust not be null: \
                         no parameter type has a null value.",
                    &undeclared("steps[0] -> dependencies[0]", "S", "Other", "'E'", "Mode, N, L"),
                ]),
            ),
            // 0 > 0 is false, so E is disabled and the value not checked;
            // 0 == 0 is true, so it is.
            (
                "literal breaking a constraint: read false",
                Stages::of(count("Env.Param.Count > 0"))
                    .valid()
                    .creates(&[], vec![Expect::Environments(0, Some(vec![]))]),
            ),
            (
                "literal breaking a constraint: read true",
                Stages::of(count("Env.Param.Count == 0")).fails(&[], &[&below_minimum(
                        "steps[0] -> dependencies[0] -> parameters -> Count",
                        "Count",
                        0,
                        1,
                    )]),
            ),
            // §7.6 rule 5's preference: a missing value is reported at
            // template validation whatever the enableIf (conformance
            // JT-162), and a value is checked there when the Environment
            // is certainly not disabled.
            (
                "certain: missing value",
                Stages::of(lic("Env.Param.Product != 'none'", "{Mode: on}"))
                    .rejects(&[&lic_missing]),
            ),
            (
                "certain: unconvertible literal read",
                Stages::of(lic("Env.Param.Seats > 0", lic_many)).rejects(&[SEATS_MANY]),
            ),
            // The value the enableIf reads may be the `default`.
            (
                "certain: unconvertible default read",
                Stages::of(
                    job_env_with(
                        "  enableIf: \"Env.Param.N > 0 and Param.Use == 'yes'\"\n",
                        "{Mode: c}",
                    )
                    .replace("N, type: INT, default: 1", "N, type: INT, default: many"),
                )
                .rejects(&[
                    "jobEnvironments[0] -> envParameterDefinitions[1] -> default:\n\tis not a \
                     valid INT value: Cannot parse 'many' as integer",
                    &mode_c,
                ]),
            ),
            // That also types the entry's format-string values: Count's
            // `'x'` does not fit INT.
            (
                "certain: unconvertible literal types the entry",
                Stages::of(
                    lic(
                        "Env.Param.Seats > 0",
                        "{Seats: many, Product: p, Count: \"{{ 'x' }}\"}",
                    )
                    .replace(
                        "  - {name: Seats,",
                        "  - {name: Count, type: INT, default: 1}\n  - {name: Seats,",
                    ),
                )
                .rejects(&[&x_not_int("Count"), SEATS_MANY]),
            ),
            (
                "certain: known true types a format string",
                Stages::of(lic("true", "{Seats: \"{{ 'x' }}\"}"))
                    .rejects(&[&x_not_int("Seats"), &lic_missing]),
            ),
            // Reading only the missing Product, it may still be decided at
            // job creation, so the value is not checked.
            (
                "certain: reads only the missing value",
                Stages::of(lic("Env.Param.Product != ''", "{Seats: \"{{ 'x' }}\"}"))
                    .rejects(&[&lic_missing]),
            ),
            // Template validation evaluates an enableIf with every value
            // unknown, Env.Param included: the constant `true` is known, an
            // expression over a literal Mode waits for job creation.
            (
                "constant: true",
                Stages::of(lic("true", lic_many)).rejects(&[SEATS_MANY]),
            ),
            (
                "constant: over Env.Param, true at creation",
                Stages::of(lic("Env.Param.Mode == 'off'", lic_many))
                    .valid()
                    .fails(&[], &[SEATS_MANY]),
            ),
            (
                "constant: over Env.Param, false at creation",
                Stages::of(lic("Env.Param.Mode == 'on'", lic_many))
                    .valid()
                    .creates(&[], vec![]),
            ),
            (
                "constant: over a format string",
                Stages::of(lic(
                    "Env.Param.Product != ''",
                    "{Product: \"{{ Job.Name }}\"}",
                ))
                .valid()
                .creates(&[], vec![]),
            ),
            // An enableIf that reads Seats, as Env.RawParam too, and
            // whether or not evaluation reaches it, is never evaluated for
            // a literal that does not convert, so Lic is certainly not
            // disabled (§3.2.2 item 2).
            (
                "raw param: missing value",
                Stages::of(ranged("Env.RawParam.Seats > 1", ""))
                    .rejects(&[&at("steps[0]", &missing_parameters_message("S", "'Seats' of Environment 'Lic'"))]),
            ),
            (
                "raw param: unconvertible literal read",
                Stages::of(ranged("Env.RawParam.Seats > 1", many)).rejects(&[SEATS_MANY]),
            ),
            (
                "raw param: read where evaluation stops first",
                Stages::of(ranged(
                    "len(Env.Param.R) == 9 and Env.Param.Seats > 1",
                    many,
                ))
                .rejects(&[SEATS_MANY]),
            ),
            (
                "range expr: len 5, entered",
                Stages::of(ranged("len(Env.Param.R) == 5", many))
                    .valid()
                    .fails(&[], &[SEATS_MANY]),
            ),
            (
                "range expr: len 9, disabled",
                Stages::of(ranged("len(Env.Param.R) == 9", many))
                    .valid()
                    .creates(&[], vec![Expect::Environments(0, Some(vec![]))]),
            ),
            (
                "PATH outside allowedValues",
                Stages::of(path_jt.replace("DVALUE", "/other"))
                    .creates(&[], vec![])
                    .fails(
                        &[("U", "yes")],
                        &[&not_allowed(
                            "steps[0] -> dependencies[0] -> parameters -> D",
                            "D",
                            "/other",
                        )],
                    ),
            ),
            (
                "PATH relative, enabled",
                Stages::of(path_jt.replace("DVALUE", "relative/dir")).creates(
                    &[("U", "yes")],
                    vec![Expect::Rendered(
                        0,
                        vec![r#"JobTemplate/E: D=path:relative/dir, L=list[path]:["rel"]"#.into()],
                    )],
                ),
            ),
            // `true`, or the constant expression `"true"`, which is known
            // before job creation (§7.6 rule 5): every check, in §7.4.1
            // order, as job creation reports them.
            (
                "attachment: true",
                Stages::of(att_jt.clone())
                    .attach(&[&lic_att("true")])
                    .check_rejects(&all_checks),
            ),
            (
                "attachment: \"true\"",
                Stages::of(att_jt.clone())
                    .attach(&[&lic_att("\"true\"")])
                    .check_rejects(&all_checks),
            ),
            // `false`, or an expression over `Job.Name`, unknown before job
            // creation: constraint 5, and constraint 7, which holds
            // whatever Lic's enableIf is (§3.2 constraint 7), but not the
            // value checks. Job creation: `false` disables Lic, so
            // constraints 5 and 7 only; the expression is `true`, so every
            // check.
            (
                "attachment: false",
                Stages::of(att_jt.clone())
                    .attach(&[&lic_att("false")])
                    .check_rejects(&all_checks[..2])
                    .fails(&[], &all_checks[..2]),
            ),
            (
                "attachment: expression",
                Stages::of(att_jt)
                    .attach(&[&lic_att("\"Job.Name == 'J'\"")])
                    .check_rejects(&all_checks[..2])
                    .fails(&[], &all_checks),
            ),
            // A is disabled, so its default is not checked; B is not, and
            // the error names B. With a default that converts, A is
            // disabled and B enters Lic.
            (
                "a resolved default",
                Stages::of(default_jt)
                    .attach(&[&default_att])
                    .fails(
                        &[],
                        &["EnvironmentTemplate[0] -> environment -> envParameterDefinitions[1] -> \
                           default:\n\tfor Step 'B', which does not supply this parameter: could \
                           not be resolved as a value of type INT: Cannot convert 'many' to int: \
                           invalid digit found in string\n  Param.S\n  ~~~~~~^"],
                    )
                    .creates(
                        &[("S", "3")],
                        vec![
                            Expect::Environments(0, Some(vec![])),
                            Expect::Environments(1, None),
                        ],
                    ),
            ),
        ],
        Stages::run,
    );
}

// ── §3.2.2 item 2 and §7.4.1 step 6: the enableIf reads the Step's concrete values ───

/// §3.2.2 item 2 and §7.4.1 step 6: each row's `enableIf` is evaluated
/// with the Step's concrete values, and one that reads a value that does
/// not convert is not evaluated, so the Environment is not disabled and the
/// value is the error. A reference counts whether or not evaluation reaches
/// it, and the errors an evaluation would give are not reported.
#[test]
fn the_enable_if_reads_the_steps_concrete_values() {
    // JB-184: A supplies X, and the enableIf is evaluated with it.
    let supplied = job_environment_without_default_and_plain_step("Env.Param.X == 'b'").replace(
        "  - name: A\n",
        "  - name: A\n    dependencies: [{environment: E, parameters: {X: a}}]\n",
    );
    let unconvertible = |enable_if: &str| {
        ValidationThenCreation::of(seats(enable_if))
            .valid()
            .creates(&[], Created::Err(&[SEATS_NOT_INT]))
    };
    table(
        &[
            (
                "supplied: false",
                ValidationThenCreation::of(supplied.clone()).creates(&[], Created::Disabled),
            ),
            (
                "supplied: true",
                ValidationThenCreation::of(supplied.replace("X: a", "X: b"))
                    .creates(&[], Created::Entered),
            ),
            ("unconvertible: read", unconvertible("Env.Param.Seats > 0")),
            (
                "unconvertible: read beside a Job Parameter",
                unconvertible("Param.Use == 'yes' and Env.Param.Seats > 0"),
            ),
            (
                "unconvertible: read where evaluation stops first",
                unconvertible("true or Env.Param.Seats > 0"),
            ),
            (
                "unconvertible: read as Env.RawParam",
                unconvertible("Env.RawParam.Seats > 0"),
            ),
            // With a value that converts, it is evaluated.
            (
                "convertible: true or",
                ValidationThenCreation::of(seats("true or Env.Param.Seats > 0"))
                    .creates(&[("N", "2")], Created::Entered),
            ),
            (
                "convertible: false and",
                ValidationThenCreation::of(seats("false and Env.Param.Seats > 0"))
                    .creates(&[("N", "2")], Created::Disabled),
            ),
            // JB-110: the enableIf reads only a Job Parameter, so it is
            // evaluated: false disables Lic and Seats is not checked; true
            // does not, and it is.
            (
                "unconvertible: not read",
                ValidationThenCreation::of(seats("Param.Use == 'yes'"))
                    .creates(&[], Created::Disabled)
                    .creates(&[("Use", "yes")], Created::Err(&[SEATS_NOT_INT])),
            ),
        ],
        ValidationThenCreation::run,
    );
}

/// §3.2 constraint 7, §7.6 rule 5 and §7.4.1 step 6: with a value missing,
/// template validation reports it whatever the `enableIf`, where a value
/// not yet known keeps its parameter's type, and whether the entry's other
/// values make the `enableIf` `false` or `true`, for a BY_DEFAULT
/// Environment and an ON_REQUEST one the entry requests; job creation
/// does not evaluate an `enableIf` that reads it, so the missing value is
/// the only error, for a Job Environment and for an attachment alike. An
/// `enableIf` may read a PATH parameter's Env.RawParam, its unmapped string
/// (§7.3.2), and one that reads a missing one is reported at template
/// validation. With every value supplied, job creation decides the
/// `enableIf` from them.
#[test]
fn an_enable_if_that_reads_a_missing_value_is_not_evaluated() {
    // `None if Env.Param.N > 0 else true` has static type `bool?`; the
    // attachment is how job creation is reached.
    let body = |enable_if: &str| {
        format!(
            "  envParameterDefinitions: [{{name: N, type: INT}}]\n  \
             enableIf: \"{enable_if}\"\n  variables: {{V: x}}\n"
        )
    };
    let job_env = |enable_if: &str| {
        format!(
            "{HEAD}jobEnvironments:\n- name: E\n{}steps:\n- name: A\n  {RUN}\n",
            body(enable_if)
        )
    };
    let attached = |name: &str, enable_if: &str| {
        format!(
            "{ENV_HEAD}environment:\n  name: {name}\n{}",
            body(enable_if)
        )
    };
    let plain_a = [HEAD, "steps:\n- name: A\n  ", RUN, "\n"].concat();
    let plain_s = [HEAD, STEP].concat();
    let missing = |step: &str| {
        at(
            "steps[0]",
            &missing_parameters_message(step, "'N' of Environment 'E'"),
        )
    };
    let attached_missing = |step: &str, name: &str| {
        at(
            "JobTemplate -> steps[0]",
            &missing_attached_parameters_message(
                step,
                &format!("'N' of Environment '{name}' (EnvironmentTemplate[0])"),
            ),
        )
    };
    let optional = "None if Env.Param.N > 0 else true";
    let optional_job = "None if Env.Param.N > 0 and Job.Name != '' else true";
    let unresolved = "Env.Param.N + 1 > 3";
    let missing_y = at(
        "steps[0]",
        &missing_parameters_message("S", "'Y' of Environment 'E'"),
    );
    table(
        &[
            (
                "optional type: job environment",
                ValidationThenCreation::of(job_env(optional)).rejects(&[&missing("A")]),
            ),
            (
                "optional type: attachment",
                ValidationThenCreation::of(plain_a.clone())
                    .attach(&[&attached("E", optional)])
                    .creates(&[], Created::Err(&[&attached_missing("A", "E")])),
            ),
            (
                "optional type, reading Job.Name: job environment",
                ValidationThenCreation::of(job_env(optional_job)).rejects(&[&missing("A")]),
            ),
            (
                "optional type, reading Job.Name: attachment",
                ValidationThenCreation::of(plain_a.clone())
                    .attach(&[&attached("E", optional_job)])
                    .creates(&[], Created::Err(&[&attached_missing("A", "E")])),
            ),
            // `Env.Param.N + 1` is an unresolved INT at template
            // validation, not an error.
            (
                "unresolved INT: job environment",
                ValidationThenCreation::of(
                    [
                        HEAD,
                        "jobEnvironments:\n- name: E\n",
                        &body(unresolved),
                        STEP,
                    ]
                    .concat(),
                )
                .rejects(&[&missing("S")]),
            ),
            (
                "unresolved INT: attachment",
                ValidationThenCreation::of(plain_s)
                    .attach(&[&attached("A", unresolved)])
                    .creates(&[], Created::Err(&[&attached_missing("S", "A")])),
            ),
            (
                "a missing PATH parameter read as Env.RawParam",
                ValidationThenCreation::of(
                    [
                        HEAD,
                        "jobEnvironments:\n- name: E\n  enableIf: \"Env.RawParam.P == '/x'\"\n  \
                         envParameterDefinitions: [{name: P, type: PATH}, {name: Q, type: INT}]\n  \
                         variables: {V: x}\n",
                        STEP,
                    ]
                    .concat(),
                )
                .rejects(&[&at(
                    "steps[0]",
                    &missing_parameters_message("S", "'P', 'Q' of Environment 'E'"),
                )]),
            ),
            (
                "BY_DEFAULT: X makes it false, Y missing",
                ValidationThenCreation::of(x_and_y("BY_DEFAULT", "{X: 2}")).rejects(&[&missing_y]),
            ),
            (
                "BY_DEFAULT: X makes it true, Y missing",
                ValidationThenCreation::of(x_and_y("BY_DEFAULT", "{X: 1}")).rejects(&[&missing_y]),
            ),
            (
                "BY_DEFAULT: X makes it false",
                ValidationThenCreation::of(x_and_y("BY_DEFAULT", "{X: 2, Y: 0}"))
                    .creates(&[], Created::Disabled),
            ),
            (
                "BY_DEFAULT: X makes it true",
                ValidationThenCreation::of(x_and_y("BY_DEFAULT", "{X: 1, Y: 0}"))
                    .creates(&[], Created::Entered),
            ),
            (
                "ON_REQUEST: X makes it false, Y missing",
                ValidationThenCreation::of(x_and_y("ON_REQUEST", "{X: 2}")).rejects(&[&missing_y]),
            ),
            (
                "ON_REQUEST: X makes it true, Y missing",
                ValidationThenCreation::of(x_and_y("ON_REQUEST", "{X: 1}")).rejects(&[&missing_y]),
            ),
            (
                "ON_REQUEST: X makes it false",
                ValidationThenCreation::of(x_and_y("ON_REQUEST", "{X: 2, Y: 0}"))
                    .creates(&[], Created::Disabled),
            ),
            (
                "ON_REQUEST: X makes it true",
                ValidationThenCreation::of(x_and_y("ON_REQUEST", "{X: 1, Y: 0}"))
                    .creates(&[], Created::Entered),
            ),
        ],
        ValidationThenCreation::run,
    );
}

/// §7.4.1 step 6: an Environment whose `enableIf` fails is checked as if
/// it is not disabled, so each row's other mistakes (each Step's value
/// below its minimum, an unreachable or missing parameter, a default that
/// does not convert, a second wrapping layer, a host conflict) are
/// reported beside the `enableIf` error, each once; which further errors
/// to report is an implementation choice. The `enableIf` is evaluated once
/// per set of known values, and its error names the Steps with the same
/// known values. A PATH parameter is in an `enableIf`'s scope as its
/// Env.RawParam (§7.3.2), so Steps that differ in a PATH value the
/// `enableIf` reads are decided, and reported, separately; a value the
/// `enableIf` does not read is not bound, so Steps that differ only in it
/// are decided, and reported, once. Without a value, template validation
/// reports constraint 7 for each Step, whatever the `enableIf` (§3.2
/// constraint 7).
#[test]
fn a_failed_enable_if_is_reported_once_and_the_environment_is_still_checked() {
    // Both Steps supply the same P, so the enableIf sees the same values.
    let once_jt = |p: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- name: E\n  enableIf: \"Param.L[5] == 1 or Env.Param.P != ''\"\n  \
             envParameterDefinitions: [{{name: P, type: STRING}}, {{name: Q, type: INT, \
             minValue: 5, default: 5}}]\n  variables: {{V: x}}\n\
             steps:\n- name: A\n  dependencies: [{{environment: E, parameters: {{Q: 1{p}}}}}]\n  \
             {RUN}\n\
             - name: B\n  dependencies: [{{environment: E, parameters: {{Q: 1{p}}}}}]\n  \
             {RUN}\n"
        )
    };
    let once_missing = |step: usize| {
        at(
            &format!("steps[{step}]"),
            &missing_parameters_message(["A", "B"][step], "'P' of Environment 'E'"),
        )
    };
    let q_low = |step: usize| {
        below_minimum(
            &format!("steps[{step}] -> dependencies[0] -> parameters -> Q"),
            "Q",
            1,
            5,
        )
    };
    let out_of_bounds = |steps: &str| {
        format!(
            "jobEnvironments[0] -> enableIf:\n\tcould not be evaluated: Index 5 out of bounds for \
             list of length 1. Evaluated for {steps}."
        )
    };
    let path_jt = |enable_if: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: L, type: 'LIST[INT]', default: [1]}}]\n\
             jobEnvironments:\n- name: E\n  envParameterDefinitions: [{{name: D, type: PATH}}]\n  \
             enableIf: \"{enable_if}\"\n  variables: {{V: x}}\n\
             steps:\n- name: A\n  dependencies: [{{environment: E, parameters: {{D: /a}}}}]\n  \
             {RUN}\n\
             - name: B\n  dependencies: [{{environment: E, parameters: {{D: /b}}}}]\n  \
             {RUN}\n"
        )
    };
    // A has a Job Environment's name, so no entry can supply P; its
    // enableIf reads only N, a value that converts, so it is evaluated.
    let unreachable = [
        ENV_HEAD,
        "environment:\n  name: Gpu\n  envParameterDefinitions: [{name: P, type: STRING}, \
         {name: N, type: INT, default: -1}]\n  enableIf: \"None if Env.Param.N < 0 else \
         true\"\n  variables: {V: x}\n",
    ]
    .concat();
    let wrapping = "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, \
                    WRAP_ACTIONS, EXPR]\nparameterDefinitions: [{name: S, type: STRING, default: \
                    many}]\nenvironment:\n  name: A\n  envParameterDefinitions: [{name: N, type: \
                    INT, default: -1}, {name: M, type: INT, default: \"{{Param.S}}\"}]\n  \
                    enableIf: \"None if Env.Param.N < 0 else true\"\n  script:\n    actions:\n      \
                    onWrapEnvEnter: {command: x}\n      onWrapTaskRun: {command: x}\n      \
                    onWrapEnvExit: {command: x}\n";
    let outer =
        "specificationVersion: jobtemplate-2023-09\nextensions: [ENV_PARAMS, WRAP_ACTIONS, \
                 EXPR]\nname: J\njobEnvironments:\n- name: Outer\n  script:\n    actions:\n      \
                 onWrapEnvEnter: {command: x}\n      onWrapTaskRun: {command: x}\n      \
                 onWrapEnvExit: {command: x}\nsteps:\n- name: B\n  script: {actions: {onRun: \
                 {command: x}}}\n- name: C\n  script: {actions: {onRun: {command: x}}}\n";
    // B and C have the same layers: one error naming both.
    let layers = wrap_layers_for_steps(
        "JobTemplate -> steps[0]",
        "'B' and 'C'",
        &["'A' (EnvironmentTemplate[0])", "'Outer'"],
    );
    // A's host requirements, and a parameter `P` without a default when
    // `p` declares it.
    let host = |p: &str| {
        format!(
            "{ENV_HEAD}environment:\n  name: A\n  envParameterDefinitions: [{p}{{name: N, type: INT, \
             default: -1}}]\n  enableIf: \"None if Env.Param.N < 0 else true\"\n  \
             hostRequirements:\n    amounts: [{{name: amount.worker.vcpu, min: 8}}]\n  \
             variables: {{V: x}}\n"
        )
    };
    let vcpu = [
        HEAD,
        "steps:\n- name: S\n  hostRequirements:\n    amounts: [{name: amount.worker.vcpu, \
         max: 4}]\n  ",
        RUN,
        "\n",
    ]
    .concat();
    let at_s = resolves_to_null("Step 'S'");
    let shadowing = [
        HEAD,
        "jobEnvironments:\n- {name: Gpu, variables: {V: x}}\n",
        STEP,
    ]
    .concat();
    table(
        &[
            (
                "Job Environment without a value",
                ValidationThenCreation::of(once_jt(""))
                    .rejects(&[&once_missing(0), &once_missing(1)]),
            ),
            // With P, template validation reports nothing: the enableIf
            // reads a Job Parameter, so it is undetermined, and the value
            // checks are left to job creation.
            (
                "Job Environment, the Steps' own mistakes",
                ValidationThenCreation::of(once_jt(", P: p"))
                    .valid()
                    .creates(
                        &[],
                        Created::Err(&[
                            &format!(
                                "{}\n  Param.L[5] == 1 or Env.Param.P != ''\n  ~~~~~~~^~~",
                                out_of_bounds("Steps 'A' and 'B'")
                            ),
                            &q_low(0),
                            &q_low(1),
                        ]),
                    ),
            ),
            (
                "Steps that differ in a PATH value it reads",
                ValidationThenCreation::of(path_jt("Param.L[5] == 1 or Env.RawParam.D == '/a'"))
                    .creates(
                        &[],
                        Created::Err(&[&out_of_bounds("Step 'A'"), &out_of_bounds("Step 'B'")]),
                    ),
            ),
            (
                "Steps that differ in a PATH value it does not read",
                ValidationThenCreation::of(path_jt("Param.L[5] == 1")).creates(
                    &[],
                    Created::Err(&[&format!(
                        "{}\n  Param.L[5] == 1\n  ~~~~~~~^~~",
                        out_of_bounds("Steps 'A' and 'B'")
                    )]),
                ),
            ),
            (
                "attachment, unreachable parameter",
                ValidationThenCreation::of(shadowing)
                    .attach(&[&unreachable])
                    .creates(
                        &[],
                        Created::Err(&[&unreachable_by_name(0, "Gpu", "P", WHATEVER), &at_s]),
                    ),
            ),
            (
                "attachment, default and wrap layers",
                ValidationThenCreation::of(outer)
                    .attach(&[wrapping])
                    .creates(
                    &[],
                    Created::Err(&[
                        &resolves_to_null("Steps 'B' and 'C'"),
                        "EnvironmentTemplate[0] -> environment -> envParameterDefinitions[1] -> \
                         default:\n\tfor Step 'B', which does not supply this parameter: could \
                         not be resolved as a value of type INT: Cannot convert 'many' to int: \
                         invalid digit found in string",
                        &layers,
                    ]),
                ),
            ),
            // With the note; P is missing, so the host requirements are
            // not combined.
            (
                "attachment, missing parameter",
                ValidationThenCreation::of(vcpu.clone())
                    .attach(&[&host("{name: P, type: STRING}, ")])
                    .creates(
                        &[],
                        Created::Err(&[
                            &at(
                                "JobTemplate -> steps[0]",
                                &missing_attached_parameters_message(
                                    "S",
                                    "'P' of Environment 'A' (EnvironmentTemplate[0])",
                                ),
                            ),
                            &at_s,
                        ]),
                    ),
            ),
            (
                "attachment, host conflict",
                ValidationThenCreation::of(vcpu)
                    .attach(&[&host("")])
                    .creates(
                        &[],
                        Created::Err(&[
                            &at_s,
                            &amount_conflict(
                                "JobTemplate -> steps[0]",
                                "S",
                                "amount.worker.vcpu",
                                "EnvironmentTemplate[0] -> environment -> hostRequirements \
                             (Environment 'A') requires min 8, and JobTemplate -> steps[0] -> \
                             hostRequirements requires max 4",
                            ),
                        ]),
                    ),
            ),
        ],
        ValidationThenCreation::run,
    );
}

// ── §7.3.2: the enableIf's scope, decided per Step ───────────────────

/// §7.3.2: an Environment's `enableIf` and `hostRequirements` read
/// `RawParam.*` of any type, PATH included, with the unmapped value, and
/// an attachment that lists ENV_PARAMS lists EXPR (§1.2 item 3), so its
/// `enableIf` and `hostRequirements` read `Job.Name` and `Job.EnvNames`
/// even under a Job Template that lists neither extension (RFC Backward
/// compatibility). Disabled, the Environment is not entered, and adds no
/// requirements.
#[test]
fn an_enable_if_and_host_requirements_read_their_scope_per_step() {
    let raw = |document: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: Dir, type: PATH}}]\n\
             jobEnvironments:\n- name: E\n  enableIf: \"RawParam.Dir == '{document}'\"\n  \
             hostRequirements:\n    attributes: [{{name: attr.custom.dir, anyOf: \
             [\"{{{{ 'd' + string(len(RawParam.Dir)) }}}}\"]}}]\n  variables: {{V: x}}\n{STEP}"
        )
    };
    let dir = [("Dir", "/data")];
    let lic = |cond: &str| {
        format!(
            "{ENV_HEAD}environment:\n  name: Lic\n  enableIf: \"{cond}\"\n  hostRequirements:\n    \
             attributes: [{{name: attr.custom, anyOf: [\"{{{{Job.Name}}}}-{{{{len(Job.EnvNames)}}}}\"]}}]\n  \
             variables: {{V: x}}\n"
        )
    };
    let plain = "specificationVersion: jobtemplate-2023-09\nname: TheJob\nsteps:\n- name: A\n  \
                 script: {actions: {onRun: {command: x}}}\n";
    let disabled = || {
        vec![
            Expect::Environments(0, Some(vec![])),
            Expect::NoHostRequirements(0),
        ]
    };
    table(
        &[
            (
                "RawParam of a PATH, enabled",
                Stages::of(raw("/data")).creates(
                    &dir,
                    vec![Expect::Environments(0, None), Expect::AnyOf(0, &["d5"])],
                ),
            ),
            (
                "RawParam of a PATH, disabled",
                Stages::of(raw("/other")).creates(&dir, disabled()),
            ),
            (
                "an attachment's Job names, enabled",
                Stages::of(plain)
                    .attach(&[&lic("Job.Name == 'TheJob' and Job.EnvNames == ['Lic']")])
                    .creates(
                        &[],
                        vec![
                            Expect::Environments(0, None),
                            Expect::AttributeCount(0, 1),
                            Expect::AttributeName(0, "attr.custom"),
                            Expect::AnyOf(0, &["TheJob-1"]),
                        ],
                    ),
            ),
            (
                "an attachment's Job names, disabled",
                Stages::of(plain)
                    .attach(&[&lic("Job.Name == 'Other'")])
                    .creates(&[], disabled()),
            ),
        ],
        Stages::run,
    );
}

// ── §3.2.1: attached Environments ────────────────────────────────────

#[test]
fn an_unreachable_attachment_needs_its_values_whatever_its_enable_if() {
    // §3.2.1 items 3 and 4: no entry can reach an attachment named like a
    // Job Environment or like another attachment. With `activation:
    // BY_DEFAULT` (here, by omission) and a parameter without a default it
    // rejects the submission whenever it applies to a Step that is not
    // stopped, whatever its own `enableIf` (§3.2 constraint 7). An `ALWAYS`
    // one is covered in test_env_params_activation.
    let att = |enable_if: &str| {
        format!(
            "{ENV_HEAD}environment:\n  name: Gpu\n{enable_if}  envParameterDefinitions: [{{name: X, type: \
             STRING}}]\n  variables: {{V: x}}\n"
        )
    };
    let shadowed = [
        HEAD,
        "jobEnvironments: [{name: Gpu, variables: {V: x}}]\n",
        STEP,
    ]
    .concat();
    let plain = [HEAD, STEP].concat();
    let item_3 = |doc: usize, how: &str| {
        unreachable_ambiguous(
            doc,
            "Gpu",
            &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
            "X",
            how,
        )
    };
    // Without an enableIf, and with `false`, an expression that is `false`
    // or `true` for S, or one that reads X, which no Step can supply:
    // rejected, by check and by job creation. A disabled entry could
    // decline an ambiguous one (§3.2.1 item 3), so its message says that
    // some Step does not.
    for (enable_if, entered) in [
        ("", EVERY_SESSION),
        ("  enableIf: false\n", WHATEVER),
        ("  enableIf: \"Job.Name == 'K'\"\n", WHATEVER),
        ("  enableIf: \"Job.Name == 'J'\"\n", WHATEVER),
        ("  enableIf: \"Env.Param.X != ''\"\n", WHATEVER),
    ] {
        let env = att(enable_if);
        let undeclined = if entered == EVERY_SESSION {
            UNDECLINED_PLAIN
        } else {
            UNDECLINED
        };
        let item_4 = unreachable_by_name(0, "Gpu", "X", entered);
        check_err_and_create_err(&shadowed, &[&env], &[&item_4], &[&item_4]);
        create_err(
            &plain,
            &[&env, &env],
            &[],
            "Submission",
            &[&item_3(0, undeclined), &item_3(1, undeclined)],
        );
    }
}

#[test]
fn an_ambiguous_attachment_with_an_enable_if_expression() {
    // Every Step names Amb, so no entry reaches either copy, and both apply
    // to S whatever their enableIf (§3.2 constraint 7). The ambiguous entry
    // stops S, the only Step, after §7.4.1 step 3, at job creation and in
    // check alike, so no Step that is not stopped applies them, and only the
    // ambiguity is reported, for an enableIf that reads P and for one that
    // reads Job.Name.
    let jt = format!(
        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Amb}}]\n  script: \
         {{actions: {{onRun: {{command: x}}}}}}\n"
    );
    let amb = |enable_if: &str| {
        env(&format!(
            "name: Amb, envParameterDefinitions: [{{name: P, type: STRING}}], enableIf: \
             {enable_if}"
        ))
    };
    for enable_if in ["\"Env.Param.P != ''\"", "\"Job.Name == 'J'\""] {
        let amb = amb(enable_if);
        check_err_same_as_create(
            &jt,
            &[&amb, &amb],
            &[&ambiguous(
                "JobTemplate -> steps[0] -> dependencies[0] -> environment",
                "Amb",
                &["EnvironmentTemplate[0]", "EnvironmentTemplate[1]"],
            )],
        );
    }
}
