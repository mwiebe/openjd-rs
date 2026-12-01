// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! An integer a template writes where the schema expects `<integer>` or
//! `<intstring>` is stored as an `i64`. A number outside the 64-bit signed
//! range is refused when the template is decoded, in every field and in every
//! form: a YAML integer, a YAML float with no fractional part, and a numeric
//! string. It is never rounded or saturated to a different number.

use openjd_model::{decode_job_template, CallerLimits};

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn decode(yaml: &str) -> Result<(), String> {
    decode_job_template(
        yaml_val(yaml),
        Some(&["EXPR", "TASK_CHUNKING"]),
        &CallerLimits::default(),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// A template with one INT parameter whose definition carries `fields`.
fn int_param(fields: &str) -> String {
    format!(
        "specificationVersion: jobtemplate-2023-09
name: T
parameterDefinitions:
- {{name: P, type: INT, {fields}}}
steps:
- name: S
  script:
    actions:
      onRun: {{command: foo}}
"
    )
}

/// A template with the EXPR extension and one parameter of type `ty`.
fn expr_param(ty: &str, fields: &str) -> String {
    format!(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR]
name: T
parameterDefinitions:
- {{name: P, type: '{ty}', {fields}}}
steps:
- name: S
  script:
    actions:
      onRun: {{command: foo}}
"
    )
}

/// A template whose one step has an INT task parameter with range `range`.
fn int_range(range: &str) -> String {
    format!(
        "specificationVersion: jobtemplate-2023-09
name: T
steps:
- name: S
  parameterSpace:
    taskParameterDefinitions:
    - {{name: Frame, type: INT, range: {range}}}
  script:
    actions:
      onRun: {{command: foo}}
"
    )
}

/// A TASK_CHUNKING template whose CHUNK[INT] parameter has
/// `defaultTaskCount: {count}`.
fn chunk_count(count: &str) -> String {
    format!(
        "specificationVersion: jobtemplate-2023-09
extensions: [TASK_CHUNKING]
name: T
steps:
- name: S
  parameterSpace:
    taskParameterDefinitions:
    - name: Frame
      type: CHUNK[INT]
      range: '1-10'
      chunks: {{defaultTaskCount: {count}, rangeConstraint: CONTIGUOUS}}
  script:
    actions:
      onRun: {{command: foo}}
"
    )
}

const PREFIX: &str = "Validation error: 'jobtemplate-2023-09' failed checks: ";
const TOO_SMALL_FLOAT: &str = "Cannot convert -9.223372036854776e+18 to int: an integer below \
                               -9223372036854775808 is read as this float; write \
                               -9223372036854775808 as an integer";

/// Every spelling of a number just outside the range, and the whole message
/// each gets. The YAML parser reads 2^63 as a `u64`, and an integer past
/// `u64::MAX` or below `i64::MIN` as the nearest `f64`, which names it in the
/// message; an integer just below `i64::MIN` rounds to exactly -2^63.
const OUTSIDE: &[(&str, &str)] = &[
    (
        "9223372036854775808",
        "Cannot convert 9223372036854775808 to int: number too large to fit in target type",
    ),
    ("-9223372036854775809", TOO_SMALL_FLOAT),
    ("-9223372036854775808.0", TOO_SMALL_FLOAT),
    (
        "'9223372036854775808'",
        "Cannot convert '9223372036854775808' to int: number too large to fit in target type",
    ),
    (
        "'-9223372036854775809'",
        "Cannot convert '-9223372036854775809' to int: number too small to fit in target type",
    ),
    (
        "99999999999999999999",
        "Cannot convert 1e+20 to int: number too large to fit in target type",
    ),
    (
        "1.0e19",
        "Cannot convert 1e+19 to int: number too large to fit in target type",
    ),
];

fn assert_refused(template: &str, message: &str) {
    let err = decode(template).expect_err(&format!("expected a refusal for:\n{template}"));
    assert_eq!(err, format!("{PREFIX}{message}"), "for:\n{template}");
}

#[test]
fn int_default_outside_the_range_is_refused() {
    for (v, m) in OUTSIDE {
        assert_refused(&int_param(&format!("default: {v}")), m);
    }
}

#[test]
fn int_min_max_and_allowed_values_outside_the_range_are_refused() {
    for (v, m) in OUTSIDE {
        assert_refused(&int_param(&format!("minValue: {v}")), m);
        assert_refused(&int_param(&format!("maxValue: {v}")), m);
        assert_refused(&int_param(&format!("allowedValues: [1, {v}]")), m);
    }
}

#[test]
fn int_user_interface_step_outside_the_range_is_refused() {
    for (v, m) in OUTSIDE {
        assert_refused(
            &int_param(&format!(
                "userInterface: {{control: SPIN_BOX, singleStepDelta: {v}}}"
            )),
            m,
        );
    }
}

#[test]
fn list_int_values_outside_the_range_are_refused() {
    for (v, m) in OUTSIDE {
        assert_refused(&expr_param("LIST[INT]", &format!("default: [1, {v}]")), m);
        assert_refused(
            &expr_param("LIST[INT]", &format!("item: {{minValue: {v}}}")),
            m,
        );
        assert_refused(
            &expr_param("LIST[LIST[INT]]", &format!("default: [[1, {v}]]")),
            m,
        );
    }
}

#[test]
fn task_range_element_outside_the_range_is_refused() {
    for (v, m) in OUTSIDE {
        assert_refused(&int_range(&format!("[1, {v}]")), m);
    }
}

#[test]
fn chunk_count_outside_the_range_is_refused() {
    for (v, m) in OUTSIDE {
        assert_refused(&chunk_count(v), m);
    }
}

#[test]
fn the_range_ends_and_integral_floats_are_accepted() {
    for v in [
        "9223372036854775807",
        "-9223372036854775808",
        "'9223372036854775807'",
        "' -9223372036854775808 '",
        "4.0",
        // The f64 next above -2^63, an integral float in the range.
        "-9.223372036854774784e18",
    ] {
        decode(&int_param(&format!("default: {v}")))
            .unwrap_or_else(|e| panic!("default {v} should decode: {e}"));
        decode(&int_range(&format!("[{v}]")))
            .unwrap_or_else(|e| panic!("range element {v} should decode: {e}"));
    }
}

#[test]
fn a_fractional_number_keeps_its_own_message() {
    for template in [int_param("default: 2.5"), int_range("[2.5]")] {
        assert_eq!(
            decode(&template).unwrap_err(),
            format!("{PREFIX}Expected integer, got float: 2.5")
        );
    }
}

/// A format string element of an `<IntRangeList>` is an `<intstring>` once it
/// resolves, read by the same rule as a template's numeric string: digits
/// outside the range are out of range, and anything else that is not an
/// integer, including digits that overflow before a letter, is not one.
#[test]
fn a_resolved_range_element_is_read_as_an_intstring() {
    use openjd_model::{create_job, preprocess_job_parameters, JobParameterInputValues};
    let template = "specificationVersion: jobtemplate-2023-09
name: T
parameterDefinitions:
- {name: V, type: STRING}
steps:
- name: S
  parameterSpace:
    taskParameterDefinitions:
    - {name: Frame, type: INT, range: ['{{Param.V}}']}
  script:
    actions:
      onRun: {command: foo}
";
    let jt = decode_job_template(yaml_val(template), None, &CallerLimits::default()).unwrap();
    let options = openjd_model::PathParameterOptions {
        job_template_dir: "/tmp/template",
        current_working_dir: "/tmp/cwd",
        allow_template_dir_walk_up: true,
        path_format: openjd_expr::PathFormat::Posix,
        allow_uri_path_values: true,
    };
    for (value, problem) in [
        (" 9223372036854775807 ", None),
        (
            "9223372036854775808",
            Some("is out of range for a 64-bit integer"),
        ),
        ("99999999999999999999abc", Some("is not an integer")),
    ] {
        let mut input = JobParameterInputValues::new();
        input.insert("V".into(), openjd_expr::ExprValue::String(value.into()));
        let params = preprocess_job_parameters(&jt, &input, &[], &options).unwrap();
        let result = create_job(&jt, &params, &jt.default_validation_context());
        match problem {
            None => {
                result.unwrap_or_else(|e| panic!("{value:?}: {e}"));
            }
            Some(problem) => {
                let err = result.err().unwrap().to_string();
                assert_eq!(
                    err,
                    format!(
                        "Expression error: Task parameter 'Frame' range[0]: value '{value}' {problem}"
                    ),
                    "{value:?}"
                );
            }
        }
    }
}

/// A submitted `LIST[INT]` or `LIST[LIST[INT]]` value given as JSON text reads
/// its numbers by the template's rule, so a number outside the range is
/// refused rather than read as the `f64` serde_json gives for it.
#[test]
fn a_submitted_list_int_number_outside_the_range_is_refused() {
    use openjd_model::{preprocess_job_parameters, JobParameterInputValues};
    let template = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR]
name: T
parameterDefinitions:
- {name: L, type: 'LIST[INT]'}
- {name: LL, type: 'LIST[LIST[INT]]'}
steps:
- name: S
  script:
    actions:
      onRun: {command: foo}
";
    let jt = decode_job_template(
        yaml_val(template),
        Some(&["EXPR"]),
        &CallerLimits::default(),
    )
    .unwrap();
    let options = openjd_model::PathParameterOptions {
        job_template_dir: "/tmp/template",
        current_working_dir: "/tmp/cwd",
        allow_template_dir_walk_up: true,
        path_format: openjd_expr::PathFormat::Posix,
        allow_uri_path_values: true,
    };
    let run = |l: &str, ll: &str| {
        let mut input = JobParameterInputValues::new();
        input.insert("L".into(), openjd_expr::ExprValue::String(l.into()));
        input.insert("LL".into(), openjd_expr::ExprValue::String(ll.into()));
        preprocess_job_parameters(&jt, &input, &[], &options).map_err(|e| e.to_string())
    };
    run("[-9223372036854775808, 4.0]", "[[9223372036854775807]]").unwrap();
    // serde_json reads a number past u64::MAX or below i64::MIN as an f64,
    // which the message names.
    for (l, ll, message) in [
        (
            "[-9223372036854775809]",
            "[[1]]",
            "Parameter 'L': item[0]: Value '-9.223372036854776e+18' is not a valid integer",
        ),
        (
            "[9223372036854775808]",
            "[[1]]",
            "Parameter 'L': item[0]: Value '9223372036854775808' is not a valid integer",
        ),
        (
            "[1]",
            "[[2, 1e20]]",
            "Parameter 'LL': item[0][1]: Value '1e+20' is not a valid integer",
        ),
    ] {
        let err = run(l, ll).unwrap_err();
        assert_eq!(
            err,
            format!("Validation error: {message} or integer string."),
            "{l} {ll}"
        );
    }
}

// An action's `timeout` and a cancelation's `notifyPeriodInSeconds` are
// `<posinteger> | <posintstring>` (Template Schemas §5, §5.3.2), read as an
// `i64` like every other template integer. A timeout above `i64::MAX` is
// refused with a message that names the bound, and one below `i64::MIN`
// with the minimum's message. A `notifyPeriodInSeconds` above the range
// gets its maximum's message (600), and one below it its minimum's.

/// A template whose one action is `{command: foo, <fields>}`, with the
/// `extensions` line `extensions` (empty for none).
fn action(extensions: &str, fields: &str) -> String {
    format!(
        "specificationVersion: jobtemplate-2023-09
{extensions}
name: T
steps:
- name: S
  script:
    actions:
      onRun:
        command: foo
        {fields}
"
    )
}

/// The `extensions` lines an action field is checked under: none, and
/// FEATURE_BUNDLE_1, which adds format strings and changes nothing else.
const ACTION_EXTENSIONS: &[&str] = &["", "extensions: [FEATURE_BUNDLE_1]"];

fn decode_action(yaml: &str) -> Result<(), String> {
    decode_job_template(
        yaml_val(yaml),
        Some(&["EXPR", "FEATURE_BUNDLE_1"]),
        &CallerLimits::default(),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn assert_action_refused(template: &str, message: &str) {
    let err = decode_action(template).expect_err(&format!("expected a refusal for:\n{template}"));
    assert_eq!(
        err,
        format!("{VALIDATION_PREFIX}steps[0] -> script -> actions -> onRun:\n\t{message}"),
        "for:\n{template}"
    );
}

/// How a template validation error begins.
const VALIDATION_PREFIX: &str = "Model validation error: 1 validation error for JobTemplate\n";

const TIMEOUT_TOO_LARGE: &str = "timeout must not exceed 9223372036854775807.";

/// Every spelling of a timeout above `i64::MAX`. The YAML parser reads 2^63
/// as a `u64`, and an integer past `u64::MAX` as the nearest `f64`; the
/// `f64` nearest `i64::MAX` is 2^63.
const TIMEOUT_ABOVE: &[&str] = &[
    "9223372036854775808",
    "18446744073709551615",
    "18446744073709551616",
    "99999999999999999999",
    "1.0e19",
    "9223372036854775807.0",
    "'9223372036854775808'",
    "' +99999999999999999999 '",
];

#[test]
fn an_action_timeout_above_the_range_is_refused() {
    for ext in ACTION_EXTENSIONS {
        for v in TIMEOUT_ABOVE {
            assert_action_refused(&action(ext, &format!("timeout: {v}")), TIMEOUT_TOO_LARGE);
        }
        // Below the range is below the minimum.
        assert_action_refused(
            &action(ext, "timeout: '-9223372036854775809'"),
            "timeout must be > 0.",
        );
    }
}

#[test]
fn a_notify_period_outside_the_range_is_refused() {
    for ext in ACTION_EXTENSIONS {
        for (v, m) in [
            (
                "9223372036854775808",
                "notifyPeriodInSeconds must not exceed 600.",
            ),
            (
                "'99999999999999999999'",
                "notifyPeriodInSeconds must not exceed 600.",
            ),
            (
                "'-9223372036854775809'",
                "notifyPeriodInSeconds must be > 0.",
            ),
        ] {
            assert_action_refused(
                &action(
                    ext,
                    &format!(
                        "cancelation: {{mode: NOTIFY_THEN_TERMINATE, notifyPeriodInSeconds: {v}}}"
                    ),
                ),
                m,
            );
        }
    }
}

#[test]
fn an_action_timeout_at_the_range_end_is_accepted() {
    for ext in ACTION_EXTENSIONS {
        for v in ["9223372036854775807", "'9223372036854775807'", "1"] {
            decode_action(&action(ext, &format!("timeout: {v}")))
                .unwrap_or_else(|e| panic!("timeout {v} with {ext:?}: {e}"));
        }
    }
}

/// The literal forms `timeout` and `notifyPeriodInSeconds` take, with or
/// without FEATURE_BUNDLE_1: a number with no fractional part, or a
/// `<posintstring>` (§7.5). YAML `1e1` is the float 10.0 under YAML 1.2.
/// openjd-model-for-python takes the same forms, and also a boolean and a
/// string Python's `int()` reads, such as `'3_0'`.
#[test]
fn the_literal_forms_of_a_timeout_and_a_notify_period() {
    for ext in ACTION_EXTENSIONS {
        for v in ["30", "'30'", "'+30'", "' 30 '", "'030'", "30.0", "1e1"] {
            decode_action(&action(ext, &format!("timeout: {v}")))
                .unwrap_or_else(|e| panic!("timeout {v} with {ext:?}: {e}"));
            decode_action(&action(
                ext,
                &format!(
                    "cancelation: {{mode: NOTIFY_THEN_TERMINATE, notifyPeriodInSeconds: {v}}}"
                ),
            ))
            .unwrap_or_else(|e| panic!("notifyPeriodInSeconds {v} with {ext:?}: {e}"));
        }
        for v in ["true", "'3_0'", "'30.0'", "'1e1'", "30.5", "'3 0'"] {
            assert_action_refused(
                &action(ext, &format!("timeout: {v}")),
                "timeout must be a positive integer.",
            );
            assert_action_refused(
                &action(
                    ext,
                    &format!(
                        "cancelation: {{mode: NOTIFY_THEN_TERMINATE, notifyPeriodInSeconds: {v}}}"
                    ),
                ),
                "notifyPeriodInSeconds must be a positive integer.",
            );
        }
    }
}

/// A format string that resolves to a number when the template is checked
/// is held to the same bound, at the field's own path.
#[test]
fn a_static_format_string_timeout_above_the_range_is_refused() {
    let ext = "extensions: [EXPR, FEATURE_BUNDLE_1]";
    let err = decode_action(&action(ext, "timeout: '922337203685477580{{ 8 }}'")).unwrap_err();
    assert_eq!(
        err,
        format!(
            "{VALIDATION_PREFIX}steps[0] -> script -> actions -> onRun -> timeout:\n\t\
             {TIMEOUT_TOO_LARGE}"
        )
    );
    decode_action(&action(ext, "timeout: '922337203685477580{{ 7 }}'")).unwrap();
    let err = decode_action(&action(
        ext,
        "cancelation: {mode: NOTIFY_THEN_TERMINATE, notifyPeriodInSeconds: '99999999999999999{{ 9 }}'}",
    ))
    .unwrap_err();
    assert_eq!(
        err,
        format!(
            "{VALIDATION_PREFIX}steps[0] -> script -> actions -> onRun -> cancelation:\n\t\
             notifyPeriodInSeconds must not exceed 600."
        )
    );
}

/// A chunk count that resolves to an integer below the range is below its
/// minimum. It has no maximum, so one above the range is not an integer it
/// can hold.
#[test]
fn a_static_format_string_chunk_count_outside_the_range() {
    let template = |count: &str| {
        chunk_count(count).replace(
            "extensions: [TASK_CHUNKING]",
            "extensions: [EXPR, TASK_CHUNKING]",
        )
    };
    for (count, message) in [
        (
            "'-922337203685477580{{ 9 }}'",
            "defaultTaskCount must be >= 1.",
        ),
        (
            "'922337203685477580{{ 8 }}'",
            "defaultTaskCount must be an integer.",
        ),
    ] {
        let err = decode(&template(count)).unwrap_err();
        assert_eq!(
            err,
            format!(
                "{VALIDATION_PREFIX}steps[0] -> parameterSpace -> taskParameterDefinitions[0] \
                 -> chunks -> defaultTaskCount:\n\t{message}"
            ),
            "{count}"
        );
    }
}

/// The bound holds in the action shapes that share the step action's check:
/// an Environment action, a SimpleAction and an environment template's
/// action. A static format string below the range gets the minimum message.
#[test]
fn the_bound_holds_in_every_action_shape() {
    let env = "specificationVersion: jobtemplate-2023-09
name: T
jobEnvironments:
- name: E
  script:
    actions:
      onEnter: {command: foo, timeout: 9223372036854775808}
steps:
- name: S
  script:
    actions:
      onRun: {command: foo}
";
    assert_eq!(
        decode_action(env).unwrap_err(),
        format!(
            "{VALIDATION_PREFIX}jobEnvironments[0] -> script -> actions -> onEnter:\n\t\
             {TIMEOUT_TOO_LARGE}"
        )
    );
    let simple = |fields: &str| {
        format!(
            "specificationVersion: jobtemplate-2023-09
extensions: [FEATURE_BUNDLE_1]
name: T
steps:
- name: S
  bash:
    script: echo
    {fields}
"
        )
    };
    for (fields, message) in [
        ("timeout: 9223372036854775808", TIMEOUT_TOO_LARGE),
        ("timeout: '-9223372036854775809'", "timeout must be > 0."),
        (
            "cancelation: {mode: NOTIFY_THEN_TERMINATE, notifyPeriodInSeconds: '9223372036854775808'}",
            "notifyPeriodInSeconds must not exceed 600.",
        ),
    ] {
        assert_eq!(
            decode_action(&simple(fields)).unwrap_err(),
            format!("{VALIDATION_PREFIX}steps[0] -> bash:\n\t{message}"),
            "{fields}"
        );
    }
    let env_template = "specificationVersion: environment-2023-09
environment:
  name: E
  script:
    actions:
      onEnter: {command: foo, timeout: '9223372036854775808'}
";
    let err = openjd_model::decode_environment_template(
        yaml_val(env_template),
        Some(&["FEATURE_BUNDLE_1"]),
        &CallerLimits::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.ends_with(&format!(
            "environment -> script -> actions -> onEnter:\n\t{TIMEOUT_TOO_LARGE}"
        )),
        "{err}"
    );
    let ext = "extensions: [EXPR, FEATURE_BUNDLE_1]";
    for (fields, path, message) in [
        (
            "timeout: '-922337203685477580{{ 9 }}'",
            "onRun -> timeout",
            "timeout must be > 0.",
        ),
        (
            "cancelation: {mode: NOTIFY_THEN_TERMINATE, notifyPeriodInSeconds: '-9999999999999999999{{ 9 }}'}",
            "onRun -> cancelation",
            "notifyPeriodInSeconds must be > 0.",
        ),
    ] {
        assert_eq!(
            decode_action(&action(ext, fields)).unwrap_err(),
            format!("{VALIDATION_PREFIX}steps[0] -> script -> actions -> {path}:\n\t{message}"),
            "{fields}"
        );
    }
}
