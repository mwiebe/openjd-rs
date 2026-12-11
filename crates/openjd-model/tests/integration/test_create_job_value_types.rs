// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `create_job` checks each Job Parameter value's type against the
//! parameter's definition before its constraints (`specs/model/job-creation.md`,
//! "Round trip"): both the value's `param_type` and the `ExprValue` it holds.

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::ExprValue;
use openjd_model::template::JobTemplate;
use openjd_model::{
    create_job, decode_job_template, preprocess_job_parameters, CallerLimits,
    JobParameterInputValues, JobParameterType, JobParameterValue, JobParameterValues,
    PathParameterOptions,
};

/// Every Job Parameter type, with the name of the parameter of that type in
/// [`all_types_template`], and a submitted value for it as a string.
const TYPES: [(JobParameterType, &str, &str); 12] = [
    (JobParameterType::String, "S", "abc"),
    (JobParameterType::Int, "I", "7"),
    (JobParameterType::Float, "F", "1.5"),
    (JobParameterType::Path, "P", "/abs/p"),
    (JobParameterType::Bool, "B", "true"),
    (JobParameterType::RangeExpr, "R", "1-3"),
    (JobParameterType::ListString, "LS", r#"["a"]"#),
    (JobParameterType::ListInt, "LI", "[1]"),
    (JobParameterType::ListFloat, "LF", "[1.5]"),
    (JobParameterType::ListPath, "LP", r#"["/abs/q"]"#),
    (JobParameterType::ListBool, "LB", "[true]"),
    (JobParameterType::ListListInt, "LLI", "[[1]]"),
];

/// The expression type each type's value has once `preprocess_job_parameters`
/// has coerced it: a path is held as a string.
fn coerced_expr_type(t: JobParameterType) -> &'static str {
    match t {
        JobParameterType::String | JobParameterType::Path => "string",
        JobParameterType::Int => "int",
        JobParameterType::Float => "float",
        JobParameterType::Bool => "bool",
        JobParameterType::RangeExpr => "range_expr",
        JobParameterType::ListString | JobParameterType::ListPath => "list[string]",
        JobParameterType::ListInt => "list[int]",
        JobParameterType::ListFloat => "list[float]",
        JobParameterType::ListBool => "list[bool]",
        JobParameterType::ListListInt => "list[list[int]]",
        other => panic!("no coerced expression type for {other}"),
    }
}

fn all_types_template() -> JobTemplate {
    let params: Vec<serde_json::Value> = TYPES
        .iter()
        .map(|(t, name, _)| serde_json::json!({"name": name, "type": t.as_spec_str()}))
        .collect();
    let v = serde_json::json!({
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "Probe",
        "parameterDefinitions": params,
        "steps": [{"name": "S", "script": {"actions": {"onRun": {"command": "echo"}}}}],
    });
    decode_job_template(v, Some(&["EXPR"]), &CallerLimits::default()).unwrap()
}

/// The values `preprocess_job_parameters` returns for the submitted values in [`TYPES`].
fn preprocessed(jt: &JobTemplate) -> JobParameterValues {
    let mut input = JobParameterInputValues::new();
    for (_, name, value) in TYPES {
        input.insert(name.into(), ExprValue::String(value.into()));
    }
    preprocess_job_parameters(
        jt,
        &input,
        &[],
        &PathParameterOptions {
            job_template_dir: "",
            current_working_dir: "",
            path_format: PathFormat::Posix,
            allow_template_dir_walk_up: true,
            allow_uri_path_values: false,
        },
    )
    .unwrap()
}

fn create_job_err(jt: &JobTemplate, values: &JobParameterValues) -> String {
    create_job(jt, values, &jt.default_validation_context())
        .expect_err("create_job accepted a value of the wrong type")
        .to_string()
}

/// The repro from the issue: a STRING value for an INT parameter with a
/// `minValue` skipped every constraint, and the Job recorded the string.
#[test]
fn string_value_for_int_parameter_is_rejected() {
    let v = serde_json::json!({"specificationVersion": "jobtemplate-2023-09", "name": "Probe",
      "parameterDefinitions": [{"name": "N", "type": "INT", "minValue": 5}],
      "steps": [{"name": "S", "script": {"actions": {"onRun": {"command": "echo"}}}}]});
    let jt = decode_job_template(v, None, &CallerLimits::default()).unwrap();
    let mut values = JobParameterValues::new();
    values.insert(
        "N".into(),
        JobParameterValue {
            param_type: JobParameterType::String,
            value: ExprValue::String("abc".into()),
        },
    );
    assert_eq!(
        create_job_err(&jt, &values),
        "Validation error: Parameter 'N': a value of type STRING \
         was given for a parameter of type INT"
    );
    // With the right `param_type`, the value itself is still a string.
    values.get_mut("N").unwrap().param_type = JobParameterType::Int;
    assert_eq!(
        create_job_err(&jt, &values),
        "Validation error: Parameter 'N': a value of expression type string \
         was given for a parameter of type INT"
    );
}

/// What `preprocess_job_parameters` returns, `create_job` accepts, for every type.
#[test]
fn preprocessed_values_of_every_type_are_accepted() {
    let jt = all_types_template();
    let values = preprocessed(&jt);
    let job = create_job(&jt, &values, &jt.default_validation_context()).unwrap();
    assert_eq!(job.parameters.len(), TYPES.len());
}

/// A `param_type` that is not the definition's type is rejected for every
/// pair of types, before the value is looked at, even when the value is of
/// the type `param_type` names.
#[test]
fn param_type_other_than_the_definitions_is_rejected_for_every_type() {
    let jt = all_types_template();
    let base = preprocessed(&jt);
    for (def_type, def_name, _) in TYPES {
        for (given_type, given_name, _) in TYPES {
            if given_type == def_type {
                continue;
            }
            let mut values = base.clone();
            values.insert(def_name.into(), base[given_name].clone());
            assert_eq!(
                create_job_err(&jt, &values),
                format!(
                    "Validation error: Parameter '{def_name}': a value of type {} \
                     was given for a parameter of type {}",
                    given_type.as_spec_str(),
                    def_type.as_spec_str()
                ),
                "{given_type} value for {def_type} parameter"
            );
        }
    }
}

/// A value whose `ExprValue` is not of the definition's type is rejected,
/// for every pair of types whose coerced values differ in expression type.
/// A PATH value and a STRING value are both held as a string, and a
/// LIST[PATH] and a LIST[STRING] value both as a list of strings, so those
/// pairs pass this check.
#[test]
fn value_of_another_type_is_rejected_for_every_type() {
    let jt = all_types_template();
    let base = preprocessed(&jt);
    for (def_type, def_name, _) in TYPES {
        for (given_type, given_name, _) in TYPES {
            let mut values = base.clone();
            values.insert(
                def_name.into(),
                JobParameterValue {
                    param_type: def_type,
                    value: base[given_name].value.clone(),
                },
            );
            let result = create_job(&jt, &values, &jt.default_validation_context());
            if coerced_expr_type(given_type) == coerced_expr_type(def_type) {
                assert!(
                    result.is_ok(),
                    "{given_type} value for {def_type}: {result:?}"
                );
            } else {
                assert_eq!(
                    result.expect_err("accepted").to_string(),
                    format!(
                        "Validation error: Parameter '{def_name}': a value of expression type {} \
                         was given for a parameter of type {}",
                        coerced_expr_type(given_type),
                        def_type.as_spec_str()
                    ),
                    "{given_type} value for {def_type} parameter"
                );
            }
        }
    }
}

/// The second forms a path value can take, which `build_symbol_table` reads,
/// are accepted: a `Path` for PATH and a `ListPath` for LIST[PATH]. They are
/// not accepted for STRING and LIST[STRING].
#[test]
fn path_and_list_path_values_are_accepted_for_path_types_only() {
    let jt = all_types_template();
    let base = preprocessed(&jt);
    let path = ExprValue::new_path("/abs/p", PathFormat::Posix);
    let list_path = ExprValue::make_list(
        vec![ExprValue::new_path("/abs/q", PathFormat::Posix)],
        openjd_expr::ExprType::PATH,
    )
    .unwrap();
    assert!(
        matches!(list_path, ExprValue::ListPath(..)),
        "{list_path:?}"
    );
    for (param_type, name, value, accepted) in [
        (JobParameterType::Path, "P", &path, true),
        (JobParameterType::ListPath, "LP", &list_path, true),
        (JobParameterType::String, "S", &path, false),
        (JobParameterType::ListString, "LS", &list_path, false),
    ] {
        let mut values = base.clone();
        values.insert(
            name.into(),
            JobParameterValue {
                param_type,
                value: value.clone(),
            },
        );
        let result = create_job(&jt, &values, &jt.default_validation_context());
        if accepted {
            assert!(result.is_ok(), "{param_type}: {result:?}");
        } else {
            assert_eq!(
                result.expect_err("accepted").to_string(),
                format!(
                    "Validation error: Parameter '{name}': a value of expression type {} \
                     was given for a parameter of type {}",
                    value.expr_type(),
                    param_type.as_spec_str()
                )
            );
        }
    }
}

/// How a hand-built `ListList` refused under a flat list type is held, as the
/// message gives it.
const HELD_AS_LIST_LIST_NOT_LIST_INT: &str =
    ", held as an ExprValue::ListList rather than an ExprValue::ListInt";
const HELD_AS_LIST_LIST_NOT_LIST_STRING: &str =
    ", held as an ExprValue::ListList rather than an ExprValue::ListString";
const HELD_AS_LIST_LIST_NOT_LIST_FLOAT: &str =
    ", held as an ExprValue::ListList rather than an ExprValue::ListFloat";
const HELD_AS_LIST_LIST_NOT_LIST_BOOL: &str =
    ", held as an ExprValue::ListList rather than an ExprValue::ListBool";
const HELD_AS_LIST_LIST_NOT_LIST_PATH: &str = concat!(
    ", held as an ExprValue::ListList rather than an ExprValue::ListString",
    " or an ExprValue::ListPath"
);
const ITEM_1_NOT_LIST_INT: &str = ", but its item[1] is not an ExprValue::ListInt";

/// Values a caller can build by hand that no coercion produces: a number of
/// the other numeric type, an empty list of another element type, a list of
/// lists of strings, a list holding an untyped empty list, a list of lists
/// whose element type hint does not describe its elements, `null`, and an
/// unresolved value.
///
/// A `ListList`'s expression type is read from its hint, so a hand-built one
/// can have the expression type of one of the parameter's held forms: the
/// message then says how it is held, for every list type.
#[test]
fn hand_built_values_of_other_shapes_are_rejected() {
    use openjd_expr::ExprType;
    let jt = all_types_template();
    let base = preprocessed(&jt);
    let float = |f: f64| ExprValue::Float(openjd_expr::value::Float64::new(f).unwrap());
    let list = |elements, hint| ExprValue::make_list(elements, hint).unwrap();
    let list_list = |elements, hint| ExprValue::ListList(elements, hint, 0);
    let string_list = list(vec![ExprValue::String("a".into())], ExprType::STRING);
    let cases: Vec<(JobParameterType, &str, ExprValue, &str, &str)> = vec![
        (JobParameterType::Int, "I", float(7.0), "float", ""),
        (JobParameterType::Float, "F", ExprValue::Int(1), "int", ""),
        (
            JobParameterType::ListInt,
            "LI",
            list(vec![], ExprType::STRING),
            "list[string]",
            "",
        ),
        (
            JobParameterType::ListInt,
            "LI",
            list(vec![], ExprType::NULLTYPE),
            "list[nulltype]",
            "",
        ),
        (
            JobParameterType::ListListInt,
            "LLI",
            list(vec![], ExprType::STRING),
            "list[string]",
            "",
        ),
        (
            JobParameterType::ListListInt,
            "LLI",
            list(vec![string_list], ExprType::NULLTYPE),
            "list[list[string]]",
            "",
        ),
        // `[[]]` as `make_list` builds it: the inner empty list is untyped.
        (
            JobParameterType::ListListInt,
            "LLI",
            list(vec![list(vec![], ExprType::NULLTYPE)], ExprType::NULLTYPE),
            "list[list[nulltype]]",
            "",
        ),
        (
            JobParameterType::String,
            "S",
            ExprValue::Null,
            "nulltype",
            "",
        ),
        (
            JobParameterType::Int,
            "I",
            ExprValue::Unresolved(ExprType::INT),
            "unresolved[int]",
            "",
        ),
        // Hand-built `ListList`s with the expression type of a held form.
        (
            JobParameterType::ListListInt,
            "LLI",
            list_list(
                vec![ExprValue::ListInt(vec![1]), ExprValue::String("a".into())],
                JobParameterType::ListInt.expr_type(),
            ),
            "list[list[int]]",
            ITEM_1_NOT_LIST_INT,
        ),
        (
            JobParameterType::ListInt,
            "LI",
            list_list(vec![ExprValue::Int(1)], ExprType::INT),
            "list[int]",
            HELD_AS_LIST_LIST_NOT_LIST_INT,
        ),
        (
            JobParameterType::ListString,
            "LS",
            list_list(vec![], ExprType::STRING),
            "list[string]",
            HELD_AS_LIST_LIST_NOT_LIST_STRING,
        ),
        (
            JobParameterType::ListFloat,
            "LF",
            list_list(vec![], ExprType::FLOAT),
            "list[float]",
            HELD_AS_LIST_LIST_NOT_LIST_FLOAT,
        ),
        (
            JobParameterType::ListBool,
            "LB",
            list_list(vec![], ExprType::BOOL),
            "list[bool]",
            HELD_AS_LIST_LIST_NOT_LIST_BOOL,
        ),
        (
            JobParameterType::ListPath,
            "LP",
            list_list(vec![], ExprType::PATH),
            "list[path]",
            HELD_AS_LIST_LIST_NOT_LIST_PATH,
        ),
        // LIST[PATH] is also held as a list of strings.
        (
            JobParameterType::ListPath,
            "LP",
            list_list(vec![ExprValue::String("/a".into())], ExprType::STRING),
            "list[string]",
            HELD_AS_LIST_LIST_NOT_LIST_PATH,
        ),
    ];
    for (param_type, name, value, value_type, held_as) in cases {
        let mut values = base.clone();
        values.insert(name.into(), JobParameterValue { param_type, value });
        assert_eq!(
            create_job_err(&jt, &values),
            format!(
                "Validation error: Parameter '{name}': a value of expression type {value_type} \
                 was given for a parameter of type {}{held_as}",
                param_type.as_spec_str()
            )
        );
    }
}

/// An empty LIST[LIST[INT]] value, as coercion builds it, is accepted.
#[test]
fn empty_list_of_int_lists_is_accepted() {
    let jt = all_types_template();
    let mut input = JobParameterInputValues::new();
    for (_, name, value) in TYPES {
        let value = if name == "LLI" { "[]" } else { value };
        input.insert(name.into(), ExprValue::String(value.into()));
    }
    let values = preprocess_job_parameters(
        &jt,
        &input,
        &[],
        &PathParameterOptions {
            job_template_dir: "",
            current_working_dir: "",
            path_format: PathFormat::Posix,
            allow_template_dir_walk_up: true,
            allow_uri_path_values: false,
        },
    )
    .unwrap();
    assert!(matches!(&values["LLI"].value, ExprValue::ListList(v, _, _) if v.is_empty()));
    create_job(&jt, &values, &jt.default_validation_context()).unwrap();
}

/// `MergedParameterDefinition::check_constraints`, which is public, checks
/// the value's type too.
#[test]
fn check_constraints_rejects_a_value_of_another_type() {
    let jt = all_types_template();
    let merged = openjd_model::merge_job_parameter_definitions(&jt, &[]).unwrap();
    let int_param = merged.iter().find(|p| p.name == "I").unwrap();
    assert_eq!(
        int_param
            .check_constraints(&ExprValue::String("abc".into()))
            .unwrap_err()
            .to_string(),
        "Validation error: Parameter 'I': a value of expression type string \
         was given for a parameter of type INT"
    );
    int_param.check_constraints(&ExprValue::Int(3)).unwrap();
}

/// A `Path` and a `ListPath`, the second held forms of PATH and LIST[PATH],
/// give the Job the same `RawParam` values as the `String` and `ListString`
/// forms coercion produces: `build_symbol_table` reads both as strings, so a
/// string-only method works on either.
#[test]
fn path_forms_give_the_same_raw_param_values_as_string_forms() {
    let v = serde_json::json!({
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": ["EXPR"],
        "name": "{{ RawParam.P.upper() }} {{ RawParam.LP[0].upper() }}",
        "parameterDefinitions": [
            {"name": "P", "type": "PATH"},
            {"name": "LP", "type": "LIST[PATH]"},
        ],
        "steps": [{"name": "S", "script": {"actions": {"onRun": {"command": "echo"}}}}],
    });
    let jt = decode_job_template(v, Some(&["EXPR"]), &CallerLimits::default()).unwrap();
    let job_name = |p: ExprValue, lp: ExprValue| {
        let mut values = JobParameterValues::new();
        values.insert(
            "P".into(),
            JobParameterValue {
                param_type: JobParameterType::Path,
                value: p,
            },
        );
        values.insert(
            "LP".into(),
            JobParameterValue {
                param_type: JobParameterType::ListPath,
                value: lp,
            },
        );
        create_job(&jt, &values, &jt.default_validation_context())
            .unwrap()
            .name
    };
    let strings = job_name(
        ExprValue::String("/a".into()),
        ExprValue::make_list(
            vec![ExprValue::String("/b".into())],
            openjd_expr::ExprType::STRING,
        )
        .unwrap(),
    );
    let paths = job_name(
        ExprValue::new_path("/a", PathFormat::Posix),
        ExprValue::make_list(
            vec![ExprValue::new_path("/b", PathFormat::Posix)],
            openjd_expr::ExprType::PATH,
        )
        .unwrap(),
    );
    assert_eq!(strings, "/A /B");
    assert_eq!(paths, strings);
}
