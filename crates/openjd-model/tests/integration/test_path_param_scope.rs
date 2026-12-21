// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Tests ported from Python test/openjd/model/v2023_09/test_path_param_scope.py
//!
//! PATH and LIST[PATH] parameters define two variables:
//! - Param.<name>: Only accessible in host contexts (SESSION and TASK scopes)
//! - RawParam.<name>: Accessible in all contexts (TEMPLATE, SESSION, and TASK scopes)

use openjd_model::decode_job_template;
use openjd_model::CallerLimits;

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn check_ok(s: &str) {
    let v = yaml_val(s);
    decode_job_template(v, None, &CallerLimits::default()).unwrap();
}

fn check_ok_ext(s: &str, ext: &[&str]) {
    let v = yaml_val(s);
    decode_job_template(v, Some(ext), &CallerLimits::default()).unwrap();
}

fn check_err(s: &str, expected: &[&str]) {
    let v = yaml_val(s);
    let err = decode_job_template(v, None, &CallerLimits::default())
        .expect_err(&format!("Expected error for: {s}"));
    let msg = err.to_string();
    for line in expected {
        assert!(
            msg.contains(line),
            "Missing in error output: {line:?}\nGot:\n{msg}"
        );
    }
}

fn check_err_ext(s: &str, ext: &[&str], expected: &[&str]) {
    let v = yaml_val(s);
    let err = decode_job_template(v, Some(ext), &CallerLimits::default())
        .expect_err(&format!("Expected error for: {s}"));
    let msg = err.to_string();
    for line in expected {
        assert!(
            msg.contains(line),
            "Missing in error output: {line:?}\nGot:\n{msg}"
        );
    }
}

// ══════════════════════════════════════════════════════════════
// TestPathParameterScope — TEMPLATE scope: Param.* NOT accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn path_param_not_in_job_name() {
    check_err(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo {{Param.Foo}}",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}}}]
    }"#,
        &["name:", "Param.Foo"],
    );
}

#[test]
fn path_param_not_in_parameter_space_range() {
    check_err(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}},
            "parameterSpace": {"taskParameterDefinitions": [
                {"name": "Bar", "type": "STRING", "range": ["{{Param.Foo}}"]}
            ]}
        }]
    }"#,
        &["Param.Foo"],
    );
}

#[test]
fn path_param_not_in_int_range_start() {
    check_err(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}},
            "parameterSpace": {"taskParameterDefinitions": [
                {"name": "Bar", "type": "INT", "range": "{{Param.Foo}}"}
            ]}
        }]
    }"#,
        &["Param.Foo"],
    );
}

// ══════════════════════════════════════════════════════════════
// TestPathParameterScope — TEMPLATE scope: RawParam.* SHOULD be accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn path_rawparam_in_job_name() {
    check_ok(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo {{RawParam.Foo}}",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}}}]
    }"#,
    );
}

#[test]
fn path_rawparam_in_parameter_space_range() {
    check_ok(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}},
            "parameterSpace": {"taskParameterDefinitions": [
                {"name": "Bar", "type": "STRING", "range": ["{{RawParam.Foo}}"]}
            ]}
        }]
    }"#,
    );
}

// ══════════════════════════════════════════════════════════════
// TestPathParameterScope — SESSION scope: Param.* SHOULD be accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn path_param_in_environment_script() {
    check_ok(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}}}],
        "jobEnvironments": [{"name": "Env", "script": {"actions": {"onEnter": {"command": "echo {{Param.Foo}}"}}}}]
    }"#,
    );
}

#[test]
fn path_param_in_step_environment_script() {
    check_ok(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}},
            "stepEnvironments": [{"name": "StepEnv", "script": {"actions": {"onEnter": {"command": "echo {{Param.Foo}}"}}}}]
        }]
    }"#,
    );
}

// ══════════════════════════════════════════════════════════════
// TestPathParameterScope — TASK scope: Param.* SHOULD be accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn path_param_in_step_script() {
    check_ok(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo {{Param.Foo}}"}}}}]
    }"#,
    );
}

#[test]
fn path_param_in_step_script_args() {
    check_ok(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "PATH"}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo", "args": ["{{Param.Foo}}"]}}}}]
    }"#,
    );
}

// ══════════════════════════════════════════════════════════════
// TestListPathParameterScope — TEMPLATE scope: Param.* NOT accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn list_path_param_not_in_job_name() {
    check_err_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo {{Param.Foo}}",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}}}]
    }"#,
        &["EXPR"],
        &["name:", "Param.Foo"],
    );
}

#[test]
fn list_path_param_not_in_parameter_space_range() {
    check_err_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}},
            "parameterSpace": {"taskParameterDefinitions": [
                {"name": "Bar", "type": "STRING", "range": ["{{Param.Foo}}"]}
            ]}
        }]
    }"#,
        &["EXPR"],
        &["Param.Foo"],
    );
}

// ══════════════════════════════════════════════════════════════
// TestListPathParameterScope — TEMPLATE scope: RawParam.* SHOULD be accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn list_path_rawparam_in_job_name() {
    check_ok_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo {{RawParam.Foo}}",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}}}]
    }"#,
        &["EXPR"],
    );
}

#[test]
fn list_path_rawparam_in_parameter_space_range() {
    // A range element is a list item, so its whole-field expression
    // targets `string? | list[string]` (Expression Language §1.3.2, the
    // same rule as `args` items): a LIST[*] parameter reference flattens
    // into one range element per list element at job creation. Validation
    // accepts it; see test_create_job for the flatten behavior.
    check_ok_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}},
            "parameterSpace": {"taskParameterDefinitions": [
                {"name": "Bar", "type": "STRING", "range": ["{{RawParam.Foo}}"]}
            ]}
        }]
    }"#,
        &["EXPR"],
    );
}

// ══════════════════════════════════════════════════════════════
// TestListPathParameterScope — SESSION scope: Param.* SHOULD be accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn list_path_param_in_environment_script() {
    check_ok_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}}}],
        "jobEnvironments": [{"name": "Env", "script": {"actions": {"onEnter": {"command": "echo {{Param.Foo}}"}}}}]
    }"#,
        &["EXPR"],
    );
}

#[test]
fn list_path_param_in_step_environment_script() {
    check_ok_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo"}}},
            "stepEnvironments": [{"name": "StepEnv", "script": {"actions": {"onEnter": {"command": "echo {{Param.Foo}}"}}}}]
        }]
    }"#,
        &["EXPR"],
    );
}

// ══════════════════════════════════════════════════════════════
// TestListPathParameterScope — TEMPLATE scope: RawParam.* type correctness
// ══════════════════════════════════════════════════════════════

#[test]
fn list_path_rawparam_has_list_type_in_template_scope() {
    // RawParam.Foo for LIST[PATH] should be list[string], not string.
    // len() on list[string] returns int; len() on string also returns int,
    // but sorted() only accepts lists — so this validates the type is list.
    check_ok_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Job {{sorted(RawParam.Foo)}}",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step",
            "script": {"actions": {"onRun": {"command": "echo"}}}
        }]
    }"#,
        &["EXPR"],
    );
}

// ══════════════════════════════════════════════════════════════
// TestListPathParameterScope — TASK scope: Param.* SHOULD be accessible
// ══════════════════════════════════════════════════════════════

#[test]
fn list_path_param_in_step_script() {
    check_ok_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo {{Param.Foo}}"}}}}]
    }"#,
        &["EXPR"],
    );
}

#[test]
fn list_path_param_in_step_script_args() {
    check_ok_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Foo",
        "parameterDefinitions": [{"name": "Foo", "type": "LIST[PATH]", "default": ["/tmp"]}],
        "steps": [{"name": "Step", "script": {"actions": {"onRun": {"command": "echo", "args": ["{{Param.Foo}}"]}}}}]
    }"#,
        &["EXPR"],
    );
}

// ══════════════════════════════════════════════════════════════
// Env.File.* must NOT be available in step scripts (§7.3)
// ══════════════════════════════════════════════════════════════

#[test]
fn env_file_not_available_in_step_script_with_expr() {
    // Env.File.* is only available within environment scripts, not step scripts.
    check_err_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Test",
        "steps": [{
            "name": "S",
            "stepEnvironments": [{
                "name": "E",
                "script": {
                    "embeddedFiles": [{"name": "cfg", "type": "TEXT", "data": "hello"}],
                    "actions": {"onEnter": {"command": "echo"}}
                }
            }],
            "script": {"actions": {"onRun": {"command": "echo", "args": ["{{Env.File.cfg}}"]}}}
        }]
    }"#,
        &["EXPR"],
        &["Env.File.cfg"],
    );
}

// ══════════════════════════════════════════════════════════════
// Task parameters: Task.RawParam.* of a PATH is a string (§7.3.1)
// ══════════════════════════════════════════════════════════════

#[test]
fn task_raw_param_is_the_task_param_type_except_for_a_path() {
    // INT, FLOAT, STRING and CHUNK[INT] (range_expr) `Task.RawParam.*` have
    // their `Task.Param.*` type: the first four expressions type-check with
    // it (`'a' * x` repeats a string only for an int, and a range_expr can
    // be indexed), the fifth shows a STRING's is not a path, and the sixth
    // that a FLOAT's is not an int.
    check_err_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR", "TASK_CHUNKING"],
        "name": "Test",
        "steps": [{
            "name": "S",
            "parameterSpace": {"taskParameterDefinitions": [
                {"name": "I", "type": "INT", "range": "1-3"},
                {"name": "F", "type": "FLOAT", "range": [1.5]},
                {"name": "T", "type": "STRING", "range": ["a"]},
                {"name": "C", "type": "CHUNK[INT]", "range": "1-9",
                 "chunks": {"defaultTaskCount": 2, "rangeConstraint": "CONTIGUOUS"}}
            ]},
            "script": {"actions": {"onRun": {"command": "x", "args": [
                "{{ 'a' * Task.RawParam.I }}", "{{ Task.RawParam.F + 0.5 }}",
                "{{ Task.RawParam.T + 'b' }}", "{{ Task.RawParam.C[0] + 1 }}",
                "{{ Task.RawParam.T.name }}", "{{ 'a' * Task.RawParam.F }}"
            ]}}}
        }]
    }"#,
        &["EXPR", "TASK_CHUNKING"],
        &[
            "Model validation error: 2 validation errors for JobTemplate\n\
           steps[0] -> script -> actions -> onRun -> args[4]:\n\t\
           Failed to parse interpolation expression at [0, 26]. 'name' property is not available \
           for string. Available for: path",
            "steps[0] -> script -> actions -> onRun -> args[5]:\n\t\
           Failed to parse interpolation expression at [0, 27]. Cannot use '*' operator with \
           string and float",
        ],
    );
}

#[test]
fn task_raw_param_of_a_path_is_a_string() {
    // `Task.Param.P` is a path, which has `name`; `Task.RawParam.P` is the
    // unmapped string, which does not.
    check_err_ext(
        r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Test",
        "steps": [{
            "name": "S",
            "parameterSpace": {"taskParameterDefinitions": [{"name": "P", "type": "PATH", "range": ["/a/b"]}]},
            "script": {"actions": {"onRun": {"command": "{{ Task.Param.P.name }}", "args": ["{{ Task.RawParam.P.name }}"]}}}
        }]
    }"#,
        &["EXPR"],
        &[
            "Model validation error: 1 validation error for JobTemplate\n\
           steps[0] -> script -> actions -> onRun -> args[0]:\n\t\
           Failed to parse interpolation expression at [0, 26]. 'name' property is not available \
           for string. Available for: path",
        ],
    );
}

// ══════════════════════════════════════════════════════════════
// Whole-field range expressions (`range: "{{ ... }}"`, EXPR)
// ══════════════════════════════════════════════════════════════

/// The head of a template with `extensions` and a PATH Job Parameter `P`
/// and a LIST[PATH] Job Parameter `Ps`.
fn whole_field_head(extensions: &str) -> String {
    format!(
        "specificationVersion: jobtemplate-2023-09\nextensions: [{extensions}]\nname: J\n\
         parameterDefinitions:\n- {{name: P, type: PATH}}\n- {{name: Ps, type: \"LIST[PATH]\"}}\n"
    )
}

const CF: &str = "EXPR, ENV_PARAMS, CONTROL_FLOW";
const RUN: &str = "script: {actions: {onRun: {command: x}}}";

/// What template validation (`decode_job_template`) and job creation
/// (`create_job` on the same template, deserialized without validation, with
/// `P` and `Ps` given) report for `src`: each error's text, or `Ok`.
fn decode_and_create(src: &str) -> (String, String) {
    let allow = ["EXPR", "ENV_PARAMS", "CONTROL_FLOW"];
    let decoded = match decode_job_template(yaml_val(src), Some(&allow), &CallerLimits::default()) {
        Ok(_) => "Ok".to_string(),
        Err(e) => e.to_string(),
    };
    let jt: openjd_model::template::JobTemplate = serde_json::from_value(yaml_val(src)).unwrap();
    let params = super::env_params_common::job_params_with(
        &jt,
        &[("P", "/work/p"), ("Ps", r#"["/work/a", "/work/b"]"#)],
        &[],
    );
    let created =
        match openjd_model::create_job(&jt, &[], &params, &jt.default_validation_context()) {
            Ok(_) => "Ok".to_string(),
            Err(e) => e.to_string(),
        };
    (decoded, created)
}

/// The one-error report of template validation at `path`.
fn one_error(path: &str, message: &str) -> String {
    format!("Model validation error: 1 validation error for JobTemplate\n{path}:\n\t{message}")
}

/// Template Schemas §7.3.1: a PATH Job Parameter's `Param.<name>` is
/// available only in an Environment or StepScript context, so a Step's
/// whole-field `range` expression that reads it fails every Job creation.
/// Template validation reports it with Job creation's message, at the
/// range's path, with or without CONTROL_FLOW. Job creation reports the
/// path only with CONTROL_FLOW.
#[test]
fn path_param_in_a_whole_field_range_fails_validation_as_it_fails_job_creation() {
    let message = "String range expression: Undefined variable: 'Param.P'. Did you mean: \
                   RawParam.P\n  [Param.P]\n   ~~~~~~^";
    let range = "{name: X, type: STRING, range: \"{{[Param.P]}}\"}";
    let step = format!(
        "steps:\n- name: S\n  parameterSpace:\n    taskParameterDefinitions:\n    - {range}\n  {RUN}\n"
    );
    let at = one_error(
        "steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
        message,
    );
    assert_eq!(
        decode_and_create(&format!("{}{step}", whole_field_head("EXPR"))),
        (at.clone(), format!("Expression error: {message}"))
    );
    assert_eq!(
        decode_and_create(&format!("{}{step}", whole_field_head(CF))),
        (at.clone(), at.clone())
    );
    // RFC 0013: a loop's parameterSpace is bound as a Step's is.
    let looped = format!(
        "steps:\n- name: L\n  parameterSpace:\n    taskParameterDefinitions:\n    - {range}\n  \
         loop:\n    maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    steps:\n    - name: S\n      {RUN}\n"
    );
    assert_eq!(
        decode_and_create(&format!("{}{looped}", whole_field_head(CF))),
        (at.clone(), at)
    );
    // A loop's body Step's ranges are bound in each iteration, after Job
    // creation, so only template validation reports them.
    let body = format!(
        "steps:\n- name: L\n  loop:\n    maxIterations: 1\n    until: \"Loop.Iteration >= 0\"\n    \
         steps:\n    - name: S\n      parameterSpace:\n        taskParameterDefinitions:\n        - \
         {range}\n      {RUN}\n"
    );
    assert_eq!(
        decode_and_create(&format!("{}{body}", whole_field_head(CF))),
        (
            one_error(
                "steps[0] -> loop -> steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
                message
            ),
            "Ok".to_string()
        )
    );
}

/// The sibling shapes: a PATH Task parameter's range, a LIST[PATH] Job
/// Parameter, and a FLOAT Task parameter's range, whose message names it.
#[test]
fn path_and_list_path_params_in_whole_field_ranges_of_each_type() {
    let step = |range: &str| {
        format!(
            "{}steps:\n- name: S\n  parameterSpace:\n    taskParameterDefinitions:\n    - {range}\n  {RUN}\n",
            whole_field_head(CF)
        )
    };
    let at = |message: &str| {
        one_error(
            "steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
            message,
        )
    };
    for (range, message) in [
        (
            "{name: X, type: PATH, range: \"{{Param.Ps}}\"}",
            "String range expression: Undefined variable: 'Param.Ps'. Did you mean: \
             RawParam.Ps\n  Param.Ps\n  ~~~~~~^~",
        ),
        (
            "{name: X, type: FLOAT, range: \"{{[float(len(Param.Ps))]}}\"}",
            "Float range expression: Undefined variable: 'Param.Ps'. Did you mean: \
             RawParam.Ps\n  [float(len(Param.Ps))]\n             ~~~~~~^~",
        ),
    ] {
        let expected = at(message);
        assert_eq!(
            decode_and_create(&step(range)),
            (expected.clone(), expected),
            "{range}"
        );
    }
    // `RawParam.*` is available in template scope.
    for range in [
        "{name: X, type: PATH, range: \"{{RawParam.Ps}}\"}",
        "{name: X, type: STRING, range: \"{{[RawParam.P]}}\"}",
    ] {
        assert_eq!(
            decode_and_create(&step(range)),
            ("Ok".to_string(), "Ok".to_string()),
            "{range}"
        );
    }
}

/// Template validation reports a whole-field range's errors that fail it
/// whatever the values: a name that resolves nowhere, such as an unknown
/// function or member. It leaves every other error to Job creation, as it
/// does not type-check the range.
#[test]
fn a_whole_field_range_reports_only_names_that_resolve_nowhere() {
    let step = |range: &str| {
        format!(
            "{}steps:\n- name: S\n  parameterSpace:\n    taskParameterDefinitions:\n    - \
             {{name: X, type: STRING, range: \"{range}\"}}\n  {RUN}\n",
            whole_field_head(CF)
        )
    };
    let at = |message: &str| {
        one_error(
            "steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
            message,
        )
    };
    for (range, message) in [
        (
            "{{nope(RawParam.Ps)}}",
            "String range expression: Unknown function: 'nope'\n  nope(RawParam.Ps)\n  ^~~~~~~~~~~~~~~~~",
        ),
        (
            "{{[RawParam.P.nope]}}",
            "String range expression: Cannot access attribute 'nope' on string\n  \
             [RawParam.P.nope]\n   ~~~~~~~~~~~^~~~",
        ),
    ] {
        let expected = at(message);
        assert_eq!(decode_and_create(&step(range)), (expected.clone(), expected), "{range}");
    }
    // An unknown name in an arm a run may skip is reported, as in every
    // other field, though this Job creation takes the other arm.
    assert_eq!(
        decode_and_create(&step("{{[RawParam.P] if len(RawParam.Ps) > 1 else [Nope.b]}}")),
        (
            at("String range expression: Undefined variable: 'Nope.b'.\n  \
                [RawParam.P] if len(RawParam.Ps) > 1 else [Nope.b]\n                                             ~~~~~^"),
            "Ok".to_string()
        )
    );
    // A type error, of either error kind, and an exceeded budget: Job
    // creation alone reports them.
    assert_eq!(
        decode_and_create(&step("{{[x for x in len(RawParam.Ps)]}}")),
        (
            "Ok".to_string(),
            at("String range expression: Cannot iterate over int\n  \
                [x for x in len(RawParam.Ps)]\n  ^~~~~~~~~~~~~~~~~~~~~~~~~~~~~")
        )
    );
    let budget = format!(
        "{}steps:\n- name: S\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: X, \
         type: STRING, range: \"{{{{[string(i) for i in range(100000)] + [Nope.x]}}}}\"}}\n  {RUN}\n",
        whole_field_head(CF)
    );
    for limits in [
        CallerLimits {
            max_eval_operations: Some(10_000),
            ..CallerLimits::default()
        },
        CallerLimits {
            max_eval_memory_bytes: Some(100_000),
            ..CallerLimits::default()
        },
    ] {
        assert!(
            decode_job_template(
                yaml_val(&budget),
                Some(&["EXPR", "ENV_PARAMS", "CONTROL_FLOW"]),
                &limits
            )
            .is_ok(),
            "the budget error is left to Job creation: {limits:?}"
        );
    }
    // Value errors that fail every Job creation are left to it too.
    for (range, message) in [
        (
            "{{[string([1][5])]}}",
            "Index 5 out of bounds for list of length 1",
        ),
        ("{{[string(1 // 0)]}}", "Division by zero"),
        ("{{fail('no frames')}}", "no frames"),
        (
            "{{[string(9223372036854775807 + 1)]}}",
            "Integer overflow: result is outside the 64-bit signed range",
        ),
    ] {
        let (decoded, created) = decode_and_create(&step(range));
        assert_eq!(decoded, "Ok", "{range}");
        assert!(
            created.starts_with(&at(&format!("String range expression: {message}\n"))),
            "{range}: {created}"
        );
    }
    let float_step = format!(
        "{}steps:\n- name: S\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: X, \
         type: FLOAT, range: \"{{{{[1.0e308 * 10.0]}}}}\"}}\n  {RUN}\n",
        whole_field_head(CF)
    );
    let (decoded, created) = decode_and_create(&float_step);
    assert_eq!(decoded, "Ok");
    assert!(
        created.starts_with(&at(
            "Float range expression: Float operation produced infinity\n"
        )),
        "{created}"
    );
    assert_eq!(
        decode_and_create(&step("{{[1] + RawParam.P}}")),
        (
            "Ok".to_string(),
            at(
                "String range expression: Cannot use '+' operator with list[int] and string\n  \
                [1] + RawParam.P\n  ~~~~^~~~~~~~~~~~"
            )
        )
    );
}
