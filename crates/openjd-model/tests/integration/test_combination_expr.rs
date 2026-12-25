// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Combination expression parser edge case tests.
//! Ported from Python test_combination_expr.py and test_param_space_dim_validation.py.

use openjd_model::step_param_space::StepParameterSpaceIterator;
use openjd_model::JobParameterInputValues;
use openjd_model::{create_job, decode_job_template, preprocess_job_parameters, CallerLimits};

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn all_exts() -> Vec<&'static str> {
    vec!["EXPR", "FEATURE_BUNDLE_1", "TASK_CHUNKING"]
}

/// Build a job template JSON string with the given parameter definitions and combination.
/// Each param is (name, type, range_json).
fn make_template(params: &[(&str, &str, &str)], combination: &str) -> String {
    let defs: Vec<String> = params
        .iter()
        .map(|(name, typ, range)| {
            format!(r#"{{"name": "{name}", "type": "{typ}", "range": {range}}}"#)
        })
        .collect();
    let combo = if combination.is_empty() {
        String::new()
    } else {
        format!(r#", "combination": "{combination}""#)
    };
    format!(
        r#"{{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "Job",
        "steps": [{{"name": "step", "script": {{"actions": {{"onRun": {{"command": "echo"}}}}}},
            "parameterSpace": {{
                "taskParameterDefinitions": [{defs}]{combo}
            }}
        }}]
    }}"#,
        defs = defs.join(", ")
    )
}

fn iterate(template: &str) -> Result<Vec<openjd_model::types::TaskParameterSet>, String> {
    let v = yaml_val(template);
    let exts = all_exts();
    let jt =
        decode_job_template(v, Some(&exts), &CallerLimits::default()).map_err(|e| e.to_string())?;
    let processed = preprocess_job_parameters(
        &jt,
        &JobParameterInputValues::new(),
        &[],
        &openjd_model::PathParameterOptions {
            job_template_dir: "/tmp",
            current_working_dir: "/tmp",
            allow_template_dir_walk_up: true,
            path_format: openjd_expr::path_mapping::PathFormat::Posix,
            allow_uri_path_values: true,
        },
    )
    .map_err(|e| e.to_string())?;
    let job = create_job(&jt, &[], &processed, &jt.default_validation_context())
        .map_err(|e| e.to_string())?;
    let step = &job.steps[0];
    match &step.parameter_space {
        Some(ps) => {
            let iter = StepParameterSpaceIterator::new(ps).map_err(|e| e.to_string())?;
            Ok(iter.collect())
        }
        None => Ok(Vec::new()),
    }
}

fn task_val(tasks: &[openjd_model::types::TaskParameterSet], idx: usize, name: &str) -> String {
    let tv = &tasks[idx][name];
    match &tv.value {
        openjd_expr::ExprValue::Int(i) => i.to_string(),
        openjd_expr::ExprValue::Float(f) => f.to_string(),
        openjd_expr::ExprValue::String(s) => s.clone(),
        other => format!("{:?}", other),
    }
}

// ── Successful parse cases (from Python test_combination_expr.py) ──

#[test]
fn single_identifier() {
    let t = make_template(&[("A", "INT", "[1,2,3]")], "");
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 3);
}

#[test]
fn product_two_params() {
    let t = make_template(
        &[("A", "INT", "[1,2]"), ("B", "INT", "[10,20,30]")],
        "A * B",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 6); // 2 * 3
                                // Rightmost moves fastest
    assert_eq!(task_val(&tasks, 0, "A"), "1");
    assert_eq!(task_val(&tasks, 0, "B"), "10");
    assert_eq!(task_val(&tasks, 1, "A"), "1");
    assert_eq!(task_val(&tasks, 1, "B"), "20");
    assert_eq!(task_val(&tasks, 3, "A"), "2");
    assert_eq!(task_val(&tasks, 3, "B"), "10");
}

#[test]
fn product_five_params() {
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[1,2]"),
            ("C", "INT", "[1,2]"),
            ("D", "INT", "[1,2]"),
            ("E", "INT", "[1,2]"),
        ],
        "A * B * C * D * E",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 32); // 2^5
}

#[test]
fn association_two_params() {
    let t = make_template(
        &[("A", "INT", "[1,2,3]"), ("B", "STRING", r#"["x","y","z"]"#)],
        "(A, B)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 3);
    assert_eq!(task_val(&tasks, 0, "A"), "1");
    assert_eq!(task_val(&tasks, 0, "B"), "x");
    assert_eq!(task_val(&tasks, 2, "A"), "3");
    assert_eq!(task_val(&tasks, 2, "B"), "z");
}

#[test]
fn association_five_params() {
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[3,4]"),
            ("C", "INT", "[5,6]"),
            ("D", "INT", "[7,8]"),
            ("E", "INT", "[9,10]"),
        ],
        "(A, B, C, D, E)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 2);
}

// ── Nested combinations ──

#[test]
fn product_then_association() {
    // A * (B, C) — product of A with association of B,C
    let t = make_template(
        &[
            ("A", "INT", "[1,2,3]"),
            ("B", "INT", "[10,20]"),
            ("C", "INT", "[100,200]"),
        ],
        "A * (B, C)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 6); // 3 * 2
    assert_eq!(task_val(&tasks, 0, "A"), "1");
    assert_eq!(task_val(&tasks, 0, "B"), "10");
    assert_eq!(task_val(&tasks, 0, "C"), "100");
    assert_eq!(task_val(&tasks, 1, "A"), "1");
    assert_eq!(task_val(&tasks, 1, "B"), "20");
    assert_eq!(task_val(&tasks, 1, "C"), "200");
}

#[test]
fn association_then_product() {
    // (B, C) * A
    let t = make_template(
        &[
            ("A", "INT", "[1,2,3]"),
            ("B", "INT", "[10,20]"),
            ("C", "INT", "[100,200]"),
        ],
        "(B, C) * A",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 6); // 2 * 3
                                // Rightmost (A) moves fastest
    assert_eq!(task_val(&tasks, 0, "B"), "10");
    assert_eq!(task_val(&tasks, 0, "C"), "100");
    assert_eq!(task_val(&tasks, 0, "A"), "1");
    assert_eq!(task_val(&tasks, 1, "B"), "10");
    assert_eq!(task_val(&tasks, 1, "C"), "100");
    assert_eq!(task_val(&tasks, 1, "A"), "2");
}

#[test]
fn nested_product_in_association() {
    // (A * B, C * D)
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[10,20]"),
            ("C", "INT", "[100,200]"),
            ("D", "INT", "[1000,2000]"),
        ],
        "(A * B, C * D)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 4); // assoc of two products each of size 4
}

#[test]
fn nested_association_in_association() {
    // ((A, B), (C, D))
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[3,4]"),
            ("C", "INT", "[5,6]"),
            ("D", "INT", "[7,8]"),
        ],
        "((A, B), (C, D))",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(task_val(&tasks, 0, "A"), "1");
    assert_eq!(task_val(&tasks, 0, "B"), "3");
    assert_eq!(task_val(&tasks, 0, "C"), "5");
    assert_eq!(task_val(&tasks, 0, "D"), "7");
}

#[test]
fn nested_association_left() {
    // ((A, C), B) — from Python test_param_space_dim_validation
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[3,4]"),
            ("C", "INT", "[5,6]"),
        ],
        "((A, C), B)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 2);
}

#[test]
fn nested_association_right() {
    // (A, (B, C)) — from Python test_param_space_dim_validation
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[3,4]"),
            ("C", "INT", "[5,6]"),
        ],
        "(A, (B, C))",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 2);
}

#[test]
fn nested_product_left_in_association() {
    // (A*C, B) where A=5, B=5, C=1 — from Python test
    let t = make_template(
        &[
            ("A", "INT", "[1,2,3,4,5]"),
            ("B", "INT", "[6,7,8,9,10]"),
            ("C", "INT", "[100]"),
        ],
        "(A * C, B)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 5); // assoc: both sides have 5 elements
}

#[test]
fn nested_product_right_in_association() {
    // (A, B*C) where A=5, B=5, C=1
    let t = make_template(
        &[
            ("A", "INT", "[1,2,3,4,5]"),
            ("B", "INT", "[6,7,8,9,10]"),
            ("C", "INT", "[100]"),
        ],
        "(A, B * C)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 5);
}

#[test]
fn complex_nested_product_association() {
    // Param1 * (Param2, Param3 * Param4) — from Python test_step_param_space_iter.py
    let t = make_template(
        &[
            ("Param1", "INT", "[1,2]"),
            ("Param2", "STRING", r#"["a","b","c","d"]"#),
            ("Param3", "INT", "[10,11]"),
            ("Param4", "INT", "[20,21]"),
        ],
        "Param1 * (Param2, Param3 * Param4)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 8); // 2 * 4
                                // First element: Param1=1, Param2=a, Param3=10, Param4=20
    assert_eq!(task_val(&tasks, 0, "Param1"), "1");
    assert_eq!(task_val(&tasks, 0, "Param2"), "a");
    assert_eq!(task_val(&tasks, 0, "Param3"), "10");
    assert_eq!(task_val(&tasks, 0, "Param4"), "20");
}

// ── Whitespace variations ──

#[test]
fn no_spaces() {
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[3,4]"),
            ("C", "INT", "[5,6]"),
        ],
        "(A,B)*C",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 4);
}

#[test]
fn extra_spaces() {
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[3,4]"),
            ("C", "INT", "[5,6]"),
        ],
        "  A  *  ( B , C )  ",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 4);
}

#[test]
fn compact_association_product() {
    let t = make_template(
        &[
            ("A", "INT", "[1,2]"),
            ("B", "INT", "[3,4]"),
            ("C", "INT", "[5,6]"),
        ],
        "C*(A,B)",
    );
    let tasks = iterate(&t).unwrap();
    assert_eq!(tasks.len(), 4);
}

// ── Error cases ──

#[test]
fn error_mismatched_association_lengths() {
    let t = make_template(
        &[("A", "INT", "[1,2,3]"), ("B", "INT", "[10,20]")],
        "(A, B)",
    );
    let err = iterate(&t).unwrap_err();
    assert!(
        err.contains("same number of values") || err.contains("same length"),
        "Expected association length mismatch error, got: {err}"
    );
}

#[test]
fn error_nested_mismatched_association() {
    // (A, (B, C)) where A has different length than (B,C)
    let t = make_template(
        &[
            ("A", "INT", "[1,2,3]"),
            ("B", "INT", "[10,20]"),
            ("C", "INT", "[100,200]"),
        ],
        "(A, (B, C))",
    );
    let err = iterate(&t).unwrap_err();
    assert!(
        err.contains("same number of values") || err.contains("same length"),
        "Expected association length mismatch error, got: {err}"
    );
}

#[test]
fn error_single_element_association() {
    // (A) should be rejected — association must have more than one term
    let t = make_template(&[("A", "INT", "[1,2,3]")], "(A)");
    assert_eq!(iterate(&t).unwrap_err(), single_term_message("A"));
}

#[test]
fn error_unknown_parameter_in_combination() {
    let t = make_template(&[("A", "INT", "[1,2,3]")], "A * B");
    let err = iterate(&t).unwrap_err();
    assert!(
        err.contains("B"),
        "Expected unknown parameter error mentioning B, got: {err}"
    );
}

#[test]
fn whitespace_only_combination_rejected() {
    let t = make_template(&[("A", "INT", "[1,2]")], "   ");
    assert!(
        iterate(&t).is_err(),
        "Whitespace-only combination should be rejected"
    );
}

// ══════════════════════════════════════════════════════════════
// BUG-1: Combination expression parser must reject malformed input
// ══════════════════════════════════════════════════════════════

#[test]
fn error_double_comma_rejected() {
    let t = make_template(&[("A", "INT", "[1,2]"), ("B", "INT", "[3,4]")], "(A,,B)");
    let v = yaml_val(&t);
    let err = decode_job_template(v, None, &CallerLimits::default())
        .expect_err("(A,,B) should be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("empty element in combination expression."),
        "Expected empty element error, got: {msg}"
    );
}

#[test]
fn error_leading_comma_rejected() {
    let t = make_template(&[("A", "INT", "[1,2]"), ("B", "INT", "[3,4]")], "(,A,B)");
    let v = yaml_val(&t);
    let err = decode_job_template(v, None, &CallerLimits::default())
        .expect_err("(,A,B) should be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("empty element in combination expression."),
        "Expected empty element error, got: {msg}"
    );
}

#[test]
fn error_trailing_comma_rejected() {
    let t = make_template(&[("A", "INT", "[1,2]"), ("B", "INT", "[3,4]")], "(A,B,)");
    let v = yaml_val(&t);
    let err = decode_job_template(v, None, &CallerLimits::default())
        .expect_err("(A,B,) should be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("empty group in combination expression.")
            || msg.contains("empty element in combination expression."),
        "Expected empty group/element error, got: {msg}"
    );
}

// ── Single-term associations and the nesting depth (§3.4.3 constraint 7) ──

/// The template error for `combination` in the first step, as
/// `decode_job_template` reports it.
fn combination_error(params: &[(&str, &str, &str)], combination: &str) -> String {
    let t = make_template(params, combination);
    decode_job_template(yaml_val(&t), None, &CallerLimits::default())
        .expect_err("the combination should be rejected")
        .to_string()
}

fn single_term_message(group: &str) -> String {
    format!(
        "Model validation error: 1 validation error for JobTemplate\nsteps[0] -> parameterSpace -> combination:\n\t\
         Association expression '( {group} )' must have more than one term."
    )
}

#[test]
fn single_term_association_rejected_by_validation() {
    let a = ("A", "INT", "[1,2]");
    let b = ("B", "INT", "[3,4]");
    let c = ("C", "INT", "[5,6]");
    assert_eq!(combination_error(&[a], "(A)"), single_term_message("A"));
    assert_eq!(
        combination_error(&[a, b, c], "(A, B) * (C)"),
        single_term_message("C")
    );
    assert_eq!(
        combination_error(&[a, b], "((A, B))"),
        single_term_message("(A, B)")
    );
    assert_eq!(
        combination_error(&[a, b, c], "((A * B), C)"),
        single_term_message("A * B")
    );
    // The innermost group closes first and is the one reported, as in the
    // Python reference.
    assert_eq!(
        combination_error(&[a, b], "(((A) * B))"),
        single_term_message("A")
    );
}

/// `(` repeated `depth` times, then `inner`, then as many `)`.
fn nested(depth: usize, inner: &str) -> String {
    format!("{}{inner}{}", "(".repeat(depth), ")".repeat(depth))
}

/// `(P0, (P1, ... (P{n-2}, P{n-1})))`: `n` parameters nested `n - 1` deep,
/// with every association of two terms.
fn deepest_association(n: usize) -> String {
    let mut expr = format!("P{}", n - 1);
    for i in (0..n - 1).rev() {
        expr = format!("(P{i}, {expr})");
    }
    expr
}

/// Runs `f` on a thread with a 2 MiB stack, the default for a spawned
/// thread, so that a test that deep nesting is refused rather than
/// overflowing the stack does not depend on the test harness's stack size.
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .expect("spawn the test thread")
        .join()
        .expect("the test thread must not panic")
}

/// The deepest nesting the 1,280-character limit admits: 639 levels
/// around one name.
const DEEPEST_UNDER_LENGTH_LIMIT: usize = 639;

#[test]
fn deeply_nested_single_term_rejected_by_validation_and_create_job() {
    let combination = nested(DEEPEST_UNDER_LENGTH_LIMIT, "A");
    assert_eq!(combination.chars().count(), 1279);
    let err = on_small_stack(move || {
        iterate(&make_template(&[("A", "INT", "[1,2]")], &combination)).unwrap_err()
    });
    assert_eq!(err, single_term_message("A"));
}

fn int_space(names: &[String], combination: &str) -> openjd_model::job::StepParameterSpace {
    let mut task_parameter_definitions = indexmap::IndexMap::new();
    for name in names {
        task_parameter_definitions.insert(
            name.clone(),
            openjd_model::job::TaskParameter::Int {
                range: openjd_model::job::TaskParamRange::List(vec![1, 2]),
            },
        );
    }
    openjd_model::job::StepParameterSpace {
        task_parameter_definitions,
        combination: Some(combination.to_string()),
    }
}

fn depth_message(depth: usize) -> String {
    format!(
        "Validation error: Combination expression nests parentheses {depth} deep, more than \
         the 15 that a combination of at most 16 task parameters can nest."
    )
}

#[test]
fn iterator_refuses_deep_nesting_before_recursing() {
    // A space built by hand skips template validation.
    let space = int_space(&["A".into()], &nested(DEEPEST_UNDER_LENGTH_LIMIT, "A"));
    let err = on_small_stack(move || {
        StepParameterSpaceIterator::new(&space)
            .map(|_| ())
            .unwrap_err()
            .to_string()
    });
    assert_eq!(err, depth_message(DEEPEST_UNDER_LENGTH_LIMIT));

    // No length limit applies to a hand-built space either.
    let space = int_space(&["A".into()], &nested(100_000, "A"));
    let err = on_small_stack(move || {
        StepParameterSpaceIterator::new(&space)
            .map(|_| ())
            .unwrap_err()
            .to_string()
    });
    assert_eq!(err, depth_message(100_000));
}

#[test]
fn iterator_refuses_deep_nesting_in_a_deserialized_step() {
    // The worker's path: a `job::Step` read from JSON, then iterated.
    let space = int_space(&["A".into()], &nested(DEEPEST_UNDER_LENGTH_LIMIT, "A"));
    let step_json = serde_json::json!({
        "name": "S",
        "resolvedSymTab": [],
        "parameterSpace": serde_json::to_value(&space).expect("the space serializes"),
        "script": {"actions": {"onRun": {"command": "echo"}}},
    });
    let err = on_small_stack(move || {
        let step: openjd_model::job::Step =
            serde_json::from_value(step_json).expect("the step deserializes");
        let space = step
            .parameter_space
            .expect("the step has a parameter space");
        StepParameterSpaceIterator::new(&space)
            .map(|_| ())
            .unwrap_err()
            .to_string()
    });
    assert_eq!(err, depth_message(DEEPEST_UNDER_LENGTH_LIMIT));
}

#[test]
fn deepest_valid_nesting_accepted_and_one_deeper_refused() {
    // 16 parameters, the template limit, nest 15 deep: validation, job
    // creation and the iterator all accept it.
    let names: Vec<String> = (0..16).map(|i| format!("P{i}")).collect();
    let params: Vec<(&str, &str, &str)> =
        names.iter().map(|n| (n.as_str(), "INT", "[1,2]")).collect();
    let combination = deepest_association(16);
    let template = make_template(&params, &combination);
    let tasks = on_small_stack(move || iterate(&template));
    let tasks = tasks.expect("a 15-deep combination of 16 parameters is valid");
    assert_eq!(tasks.len(), 2);
    assert_eq!(task_val(&tasks, 1, "P0"), "2");
    assert_eq!(task_val(&tasks, 1, "P15"), "2");

    // The iterator accepts the same space built by hand, and refuses one
    // level more, which needs 17 parameters.
    let space = int_space(&names, &deepest_association(16));
    assert_eq!(StepParameterSpaceIterator::new(&space).unwrap().len(), 2);
    let names: Vec<String> = (0..17).map(|i| format!("P{i}")).collect();
    let space = int_space(&names, &deepest_association(17));
    let err = StepParameterSpaceIterator::new(&space)
        .map(|_| ())
        .unwrap_err()
        .to_string();
    assert_eq!(err, depth_message(16));
}

#[test]
fn iterator_counts_nesting_depth_not_groups() {
    // A hand-built space has no 16-parameter limit: 17 side-by-side
    // associations of 34 parameters nest one deep and are accepted.
    let names: Vec<String> = (0..34).map(|i| format!("P{i}")).collect();
    let combination = (0..17)
        .map(|i| format!("(P{}, P{})", 2 * i, 2 * i + 1))
        .collect::<Vec<_>>()
        .join(" * ");
    let space = int_space(&names, &combination);
    assert_eq!(
        StepParameterSpaceIterator::new(&space).unwrap().len(),
        1 << 17
    );
}

#[test]
fn empty_group_keeps_its_own_message() {
    // A group that closes with no operand is empty, not a single term.
    let a = ("A", "INT", "[1,2]");
    let b = ("B", "INT", "[3,4]");
    let empty_group = "Model validation error: 1 validation error for JobTemplate\n\
         steps[0] -> parameterSpace -> combination:\n\tempty group in combination expression.";
    assert_eq!(combination_error(&[a], "()"), empty_group);
    assert_eq!(combination_error(&[a, b], "(A *) * B"), empty_group);
}
