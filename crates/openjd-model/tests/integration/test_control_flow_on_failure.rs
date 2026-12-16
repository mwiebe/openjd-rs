// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW` (RFC 0011 §Continuing after Task failures) `onFailure` and
//! `Steps.<S>.TaskFailed`: decoding and validation, the `Steps.*` types a
//! `CONTINUE` Step gives, its `StepInputs`, and step input binding and job
//! outputs that read them.
//!
//! Failure tests assert the full error output (count, path, and message), as
//! `AGENTS.md` § Test Quality Standard requires.

use openjd_expr::ExprValue;
use openjd_model::job::{ProducerState, StepInputs};
use openjd_model::template::parse::decode_job_template_with_warnings;
use openjd_model::{evaluate_job_output, CallerLimits, ModelError, StepFailurePolicy};

use super::control_flow_binding_support::*;

const CF: &str = "[EXPR, ENV_PARAMS, CONTROL_FLOW, TASK_CHUNKING]";

/// A script that does nothing, indented for a Step's fields.
const SCRIPT: &str = "    script: {actions: {onRun: {command: x}}}\n";

/// The template of `steps`, a block YAML list, with `CF`'s extensions.
fn tpl(steps: &str) -> String {
    format!("{}steps:\n{steps}", header(CF))
}

/// Assert the complete validation error output of `template`.
fn assert_errs(template: &str, errors: &[(&str, &str)]) {
    assert_eq!(decode_err(template), expected(errors), "\n{template}");
}

/// A producer `P` with `onFailure: <policy>` (none when empty), and
/// `p_fields`, and a consumer `C` that depends on it with `c_fields`.
fn producer_consumer(policy: &str, p_fields: &str, c_fields: &str) -> String {
    let on_failure = if policy.is_empty() {
        String::new()
    } else {
        format!("    onFailure: {policy}\n")
    };
    tpl(&format!(
        "  - name: P\n{on_failure}{p_fields}{SCRIPT}  - name: C\n    dependencies: [{{dependsOn: P}}]\n{c_fields}{SCRIPT}"
    ))
}

// ── decoding and validation ───────────────────────────────────────

#[test]
fn on_failure_requires_control_flow() {
    let template = format!(
        "{}steps:\n  - name: P\n    onFailure: CONTINUE\n{SCRIPT}",
        header("[EXPR, ENV_PARAMS]")
    );
    assert_errs(
        &template,
        &[(
            "steps[0] -> onFailure",
            "onFailure requires the CONTROL_FLOW extension.",
        )],
    );
}

#[test]
fn on_failure_without_control_flow_is_reported_in_a_body_step_too() {
    // Without CONTROL_FLOW the loop itself is reported, and its body Step's
    // fields at their own paths.
    let template = format!(
        "{}steps:\n  - name: L\n    loop:\n      until: 'true'\n      maxIterations: 2\n      steps:\n        - name: W\n          onFailure: CONTINUE\n          script: {{actions: {{onRun: {{command: x}}}}}}\n",
        header("[EXPR, ENV_PARAMS]")
    );
    assert_errs(
        &template,
        &[
            (
                "steps[0] -> loop",
                "loop requires the CONTROL_FLOW extension (RFC 0013).",
            ),
            (
                "steps[0] -> loop -> steps[0] -> onFailure",
                "onFailure requires the CONTROL_FLOW extension.",
            ),
        ],
    );
}

#[test]
fn on_failure_values() {
    for (policy, expected) in [
        ("FAIL", Some(StepFailurePolicy::Fail)),
        ("CONTINUE", Some(StepFailurePolicy::Continue)),
    ] {
        let jt = decode(&tpl(&format!(
            "  - name: P\n    onFailure: {policy}\n{SCRIPT}"
        )));
        let step = jt.steps[0].as_step().unwrap();
        assert_eq!(step.on_failure, expected);
        assert_eq!(
            step.continues_on_failure(),
            expected == Some(StepFailurePolicy::Continue)
        );
    }
    let jt = decode(&tpl(&format!("  - name: P\n{SCRIPT}")));
    let step = jt.steps[0].as_step().unwrap();
    assert_eq!(step.on_failure, None);
    assert!(!step.continues_on_failure());
}

#[test]
fn step_failure_policy_spelling() {
    assert_eq!(StepFailurePolicy::default(), StepFailurePolicy::Fail);
    for (policy, spelling, is_fail) in [
        (StepFailurePolicy::Fail, "FAIL", true),
        (StepFailurePolicy::Continue, "CONTINUE", false),
    ] {
        assert_eq!(policy.as_spec_str(), spelling);
        assert_eq!(policy.to_string(), spelling);
        assert_eq!(policy.is_fail(), is_fail);
        assert_eq!(serde_json::to_value(policy).unwrap(), spelling);
    }
}

#[test]
fn on_failure_unknown_value() {
    assert_eq!(
        decode_err(&tpl(&format!("  - name: P\n    onFailure: IGNORE\n{SCRIPT}"))),
        "Validation error: 'jobtemplate-2023-09' failed checks: steps[0] -> onFailure: unknown variant `IGNORE`, expected `FAIL` or `CONTINUE`"
    );
    // Matching is case-sensitive.
    assert_eq!(
        decode_err(&tpl(&format!("  - name: P\n    onFailure: continue\n{SCRIPT}"))),
        "Validation error: 'jobtemplate-2023-09' failed checks: steps[0] -> onFailure: unknown variant `continue`, expected `FAIL` or `CONTINUE`"
    );
}

#[test]
fn a_loop_has_no_on_failure() {
    let template = tpl(
        "  - name: L\n    onFailure: CONTINUE\n    loop:\n      until: 'true'\n      maxIterations: 2\n      steps:\n        - name: W\n          script: {actions: {onRun: {command: x}}}\n",
    );
    assert_eq!(
        decode_err(&template),
        "Validation error: 'jobtemplate-2023-09' failed checks: steps[0]: steps entry 'L' has a 'loop' field, so it is a loop (CONTROL_FLOW, RFC 0013), which has no onFailure: give onFailure to the Steps of its body instead."
    );
}

#[test]
fn task_failed_needs_on_failure_continue() {
    for (policy, why) in [("", "has no onFailure"), ("FAIL", "has onFailure: FAIL")] {
        assert_errs(
            &producer_consumer(policy, "", "    enableIf: 'Steps.P.TaskFailed'\n"),
            &[(
                "steps[1] -> enableIf",
                &format!(
                    "'Steps.P.TaskFailed': Step 'P' {why}, so it has no TaskFailed: only a Step whose onFailure is CONTINUE has one. Add 'onFailure: CONTINUE' to Step 'P' to read Steps.P.TaskFailed."
                ),
            )],
        );
    }
}

#[test]
fn task_failed_follows_the_dependency_rule() {
    let template = tpl(&format!(
        "  - name: P\n    onFailure: CONTINUE\n{SCRIPT}  - name: C\n    enableIf: 'Steps.P.TaskFailed'\n{SCRIPT}"
    ));
    assert_errs(
        &template,
        &[(
            "steps[1] -> enableIf",
            "'Steps.P.TaskFailed': Step 'P' is not a direct dependency of Step 'C'. Add 'dependsOn: P' to its dependencies to read Steps.P.*.",
        )],
    );
}

#[test]
fn a_loop_has_no_task_failed() {
    let template = tpl(&format!(
        "  - name: L\n    loop:\n      until: 'true'\n      maxIterations: 2\n      steps:\n        - name: W\n          onFailure: CONTINUE\n          script: {{actions: {{onRun: {{command: x}}}}}}\n  - name: C\n    dependencies: [{{dependsOn: L}}]\n    enableIf: 'Steps.L.TaskFailed'\n{SCRIPT}"
    ));
    assert_errs(
        &template,
        &[(
            "steps[1] -> enableIf",
            "'Steps.L.TaskFailed': 'L' is a loop, which has no onFailure, so it has no TaskFailed. Read a loop output, or the TaskFailed of a Step of its body from within the loop, instead.",
        )],
    );
}

#[test]
fn task_failed_of_a_multi_task_step_is_a_list() {
    assert_errs(
        &producer_consumer(
            "CONTINUE",
            "    parameterSpace: {taskParameterDefinitions: [{name: I, type: INT, range: 0-2}]}\n",
            "    enableIf: 'Steps.P.TaskFailed'\n",
        ),
        &[(
            "steps[1] -> enableIf",
            "has type list[bool], which does not fit type bool; an expression field converts no type except int to float (Template Schemas §7.6).\n  Steps.P.TaskFailed",
        )],
    );
}

#[test]
fn task_failed_types_by_shape() {
    // bool, list[bool], and bool? (an enableIf accepts a bool? value).
    decode(&producer_consumer(
        "CONTINUE",
        "",
        "    enableIf: 'not Steps.P.TaskFailed'\n",
    ));
    decode(&producer_consumer(
        "CONTINUE",
        "    parameterSpace: {taskParameterDefinitions: [{name: I, type: INT, range: 0-2}]}\n",
        "    enableIf: 'any(Steps.P.TaskFailed)'\n    parameterSpace:\n      taskParameterDefinitions:\n        - name: J\n          type: INT\n          range: '{{[Steps.P.TaskParam.I[i] for i in range(len(Steps.P.TaskFailed)) if Steps.P.TaskFailed[i]]}}'\n",
    ));
    decode(&producer_consumer(
        "CONTINUE",
        "    enableIf: 'true'\n",
        "    enableIf: 'Steps.P.TaskFailed'\n",
    ));
    // A list[bool] is not an int.
    assert_errs(
        &producer_consumer(
            "CONTINUE",
            "    parameterSpace: {taskParameterDefinitions: [{name: I, type: INT, range: 0-2}]}\n",
            "    let: ['n = Steps.P.TaskFailed + 1']\n",
        ),
        &[(
            "steps[1] -> let[0]",
            "Invalid expression in let binding 'n': Cannot use '+' operator with list[bool] and int\n  n = Steps.P.TaskFailed + 1\n      ~~~~~~~~~~~~~~~~~~~^~~",
        )],
    );
}

#[test]
fn a_continue_steps_output_is_optional() {
    // The Output of a CONTINUE Step is null after a failure, so the
    // null-discard warning covers it, as it covers a skipped Step's.
    let template = tpl(&format!(
        "  - name: P\n    onFailure: CONTINUE\n    outputVariables: [{{name: Count, type: INT}}]\n{SCRIPT}  - name: C\n    dependencies: [{{dependsOn: P}}]\n    script: {{actions: {{onRun: {{command: x, args: ['{{{{Steps.P.Output.Count}}}}']}}}}}}\n"
    ));
    let value: serde_json::Value = serde_saphyr::from_str(&template).unwrap();
    let (_, warnings) =
        decode_job_template_with_warnings(value, Some(SUPPORTED), &CallerLimits::default())
            .unwrap_or_else(|e| panic!("{e}\n{template}"));
    let warnings: Vec<String> = warnings.iter().map(ToString::to_string).collect();
    assert_eq!(
        warnings,
        ["steps[1] -> script -> actions -> onRun -> args[0]: Expression 'Steps.P.Output.Count' can be null and reads Steps.P.Output.Count, which can be null; here a null drops the list item. Handle the null with an 'or' default, such as 'Steps.P.Output.Count or <default>', or a conditional expression whose branches cannot be null."],
        "\n{template}"
    );
}

// ── StepInputs ────────────────────────────────────────────────────

/// A Job with CONTINUE producers `One` (one Task, output `X`), `Many`
/// (Tasks 0-2, output `X`), and `Zero` (zero Tasks), and `Fail`, whose
/// onFailure is the default.
fn producers() -> Fixture {
    Fixture::new(
        &tpl(&format!(
            "  - name: One\n    onFailure: CONTINUE\n    outputVariables: [{{name: X, type: INT}}]\n{SCRIPT}  - name: Many\n    onFailure: CONTINUE\n    parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-2}}]}}\n    outputVariables: [{{name: X, type: INT}}]\n{SCRIPT}  - name: Zero\n    onFailure: CONTINUE\n    parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: '{{{{[]}}}}'}}]}}\n{SCRIPT}  - name: Fail\n    outputVariables: [{{name: X, type: INT}}]\n{SCRIPT}"
        )),
        &[],
    )
}

#[test]
fn the_job_step_keeps_on_failure() {
    let job = producers().job();
    assert_eq!(step(&job, "Many").on_failure, StepFailurePolicy::Continue);
    assert_eq!(step(&job, "Fail").on_failure, StepFailurePolicy::Fail);
    // Serialized only when CONTINUE.
    let many = serde_json::to_value(step(&job, "Many")).unwrap();
    assert_eq!(many["onFailure"], "CONTINUE");
    let fail = serde_json::to_value(step(&job, "Fail")).unwrap();
    assert!(fail.get("onFailure").is_none(), "{fail}");
    let back: openjd_model::job::Step = serde_json::from_value(many).unwrap();
    assert_eq!(back.on_failure, StepFailurePolicy::Continue);
}

#[test]
fn succeeded_gives_task_failed_false_for_each_task() {
    let job = producers().job();
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        &job,
        "One",
        &[outputs(&[("X", ExprValue::Int(1))])],
    );
    let many: Vec<_> = (0..3)
        .map(|i| outputs(&[("X", ExprValue::Int(i))]))
        .collect();
    succeeded(&mut inputs, &job, "Many", &many);
    succeeded(&mut inputs, &job, "Zero", &[]);
    succeeded(
        &mut inputs,
        &job,
        "Fail",
        &[outputs(&[("X", ExprValue::Int(1))])],
    );
    assert_eq!(
        inputs.get("Steps.One.TaskFailed"),
        Some(&ExprValue::Bool(false))
    );
    assert_eq!(
        inputs.get("Steps.Many.TaskFailed"),
        Some(&ExprValue::ListBool(vec![false, false, false]))
    );
    assert_eq!(
        inputs.get("Steps.Zero.TaskFailed"),
        Some(&ExprValue::ListBool(vec![]))
    );
    assert_eq!(inputs.get("Steps.One.Output.X"), Some(&ExprValue::Int(1)));
    // A Step whose onFailure is FAIL has none.
    assert_eq!(inputs.get("Steps.Fail.TaskFailed"), None);
    assert!(!inputs.is_concrete("Steps.Fail.TaskFailed"));
}

#[test]
fn succeeded_with_failed_tasks_gives_null_outputs() {
    let job = producers().job();
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(
            step(&job, "Many"),
            ProducerState::SucceededWithFailedTasks {
                task_failed: Some(&[false, true, false]),
            },
        )
        .unwrap();
    inputs
        .add_producer(
            step(&job, "One"),
            ProducerState::SucceededWithFailedTasks {
                task_failed: Some(&[true]),
            },
        )
        .unwrap();
    for sym in [
        "Steps.Many.Output.X",
        "Steps.Many.RawOutput.X",
        "Steps.One.Output.X",
        "Steps.One.RawOutput.X",
    ] {
        assert_eq!(inputs.get(sym), Some(&ExprValue::Null), "{sym}");
    }
    assert_eq!(
        inputs.get("Steps.Many.TaskFailed"),
        Some(&ExprValue::ListBool(vec![false, true, false]))
    );
    assert_eq!(
        inputs.get("Steps.One.TaskFailed"),
        Some(&ExprValue::Bool(true))
    );
    // Its TaskParam lists are given too, aligned with TaskFailed.
    assert_eq!(
        inputs.get("Steps.Many.TaskParam.I"),
        Some(&ExprValue::ListInt(vec![0, 1, 2]))
    );
}

#[test]
fn succeeded_with_failed_tasks_refuses_a_mismatched_state() {
    let f = Fixture::new(
        &tpl(&format!(
            "  - name: A\n    outputVariables: [{{name: Count, type: INT}}]\n{SCRIPT}  - name: Pending\n    dependencies: [{{dependsOn: A}}]\n    onFailure: CONTINUE\n    parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: '{{{{range(Steps.A.Output.Count)}}}}'}}]}}\n{SCRIPT}"
        )),
        &[],
    );
    let pending = f.job();
    let mut job = producers().job();
    job.steps.extend(pending.steps);
    let add = |name: &str, task_failed: Option<&[bool]>| {
        StepInputs::new()
            .add_producer(
                step(&job, name),
                ProducerState::SucceededWithFailedTasks { task_failed },
            )
            .unwrap_err()
            .to_string()
    };
    let compatibility = |m: &str| ModelError::Compatibility(m.to_string()).to_string();
    assert_eq!(
        add("Fail", Some(&[true])),
        compatibility(
            "Step 'Fail' does not have onFailure: CONTINUE, so it cannot succeed with failed Tasks."
        )
    );
    assert_eq!(
        add("Pending", Some(&[true])),
        compatibility("Step 'Pending' is not bound, so it cannot have succeeded.")
    );
    assert_eq!(
        add("Many", Some(&[true])),
        compatibility("Step 'Many' has 3 Tasks, but failure flags were given for 1.")
    );
    assert_eq!(
        add("Many", Some(&[false, false, false])),
        compatibility(
            "Step 'Many': no Task is flagged as failed; give a Step whose Tasks all succeeded as succeeded, with their outputs."
        )
    );
    assert_eq!(
        add("Zero", Some(&[])),
        compatibility(
            "Step 'Zero': no Task is flagged as failed; give a Step whose Tasks all succeeded as succeeded, with their outputs."
        )
    );
    // add_producer builds the list whatever its size, so it needs the flags.
    assert_eq!(
        add("Many", None),
        compatibility(
            "Step 'Many': its failure flags were not given, but add_producer builds its TaskFailed whatever its size, so they must be; add_producer_within accepts them missing when its TaskFailed is over the expression memory limit."
        )
    );
    // So does add_producer_within when the list fits.
    let err = StepInputs::new()
        .add_producer_within(
            step(&job, "Many"),
            ProducerState::SucceededWithFailedTasks { task_failed: None },
            Some(2000),
        )
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        compatibility(
            "Step 'Many': its failure flags were not given, but its TaskFailed fits the expression memory limit, so they must be."
        )
    );
}

#[test]
fn a_task_failed_list_over_the_memory_limit_is_refused() {
    // Many has 3 Tasks: its TaskParam list needs 64 + 3 * 8 = 88 bytes, and
    // its TaskFailed list is charged 64 + 3 * 512 = 1600, at
    // TASK_FAILED_FLAG_BYTES a flag, though EXPR counts the list[bool] at
    // 67.
    let job = producers().job();
    let many = step(&job, "Many");
    let within = |limit: usize, state: ProducerState<'_>| {
        let mut inputs = StepInputs::new();
        inputs
            .add_producer_within(many, state, Some(limit))
            .unwrap();
        inputs
    };
    let caught = ProducerState::SucceededWithFailedTasks {
        task_failed: Some(&[true, false, true]),
    };
    assert_eq!(
        ExprValue::ListBool(vec![true, false, true]).memory_size(),
        67
    );
    assert_eq!(openjd_model::job::TASK_FAILED_FLAG_BYTES, 512);
    // Both fit, at exactly the limit.
    let inputs = within(1688, caught);
    assert_eq!(
        inputs.get("Steps.Many.TaskFailed"),
        Some(&ExprValue::ListBool(vec![true, false, true]))
    );
    assert_eq!(inputs.refusal("Steps.Many.TaskFailed"), None);
    // TaskParam fits, TaskFailed does not after it.
    let inputs = within(1687, caught);
    assert!(inputs.get("Steps.Many.TaskParam.I").is_some());
    assert_eq!(inputs.get("Steps.Many.TaskFailed"), None);
    assert!(inputs.is_concrete("Steps.Many.TaskFailed"));
    assert_eq!(
        inputs.refusal("Steps.Many.TaskFailed"),
        Some(
            "Step 'Many' has 3 Tasks, so its Steps.Many.TaskFailed list needs 1600 bytes, and with its own TaskParam lists of 88 bytes that is more than the expression memory limit of 1687 bytes; it is not built, and no expression can read it."
        )
    );
    // The outputs are null either way.
    assert_eq!(inputs.get("Steps.Many.Output.X"), Some(&ExprValue::Null));
    // Over the limit, the caller need not build the flags.
    let inputs = within(
        1687,
        ProducerState::SucceededWithFailedTasks { task_failed: None },
    );
    assert_eq!(inputs.get("Steps.Many.Output.X"), Some(&ExprValue::Null));
    assert!(inputs.refusal("Steps.Many.TaskFailed").is_some());
    // A Succeeded producer's all-false list is bounded too.
    let all: Vec<_> = (0..3)
        .map(|i| outputs(&[("X", ExprValue::Int(i))]))
        .collect();
    let inputs = within(100, ProducerState::Succeeded { task_outputs: &all });
    assert!(inputs.get("Steps.Many.Output.X").is_some());
    assert_eq!(inputs.get("Steps.Many.TaskFailed"), None);
    assert_eq!(
        inputs.refusal("Steps.Many.TaskFailed"),
        Some(
            "Step 'Many' has 3 Tasks, so its Steps.Many.TaskFailed list needs 1600 bytes, and with its own TaskParam lists of 88 bytes that is more than the expression memory limit of 100 bytes; it is not built, and no expression can read it."
        )
    );
    // A Step without a parameterSpace has a bool, charged one flag, 512
    // bytes, though EXPR counts it at 64.
    assert_eq!(ExprValue::Bool(true).memory_size(), 64);
    let one = step(&job, "One");
    let mut inputs = StepInputs::new();
    inputs
        .add_producer_within(
            one,
            ProducerState::SucceededWithFailedTasks {
                task_failed: Some(&[true]),
            },
            Some(512),
        )
        .unwrap();
    assert_eq!(
        inputs.get("Steps.One.TaskFailed"),
        Some(&ExprValue::Bool(true))
    );
    let mut inputs = StepInputs::new();
    inputs
        .add_producer_within(
            one,
            ProducerState::SucceededWithFailedTasks { task_failed: None },
            Some(511),
        )
        .unwrap();
    assert_eq!(
        inputs.refusal("Steps.One.TaskFailed"),
        Some(
            "Step 'One' has one Task, so its Steps.One.TaskFailed value needs 512 bytes, more than the expression memory limit of 511 bytes; it is not built, and no expression can read it."
        )
    );
    // task_failed_fits is the same charge for the flags alone, with
    // nothing held: at the limit it fits. task_failed_fits_within adds the
    // producer's own TaskParam lists, as add_producer_within does.
    assert!(openjd_model::job::task_failed_fits(many, Some(1600)));
    assert!(!openjd_model::job::task_failed_fits(many, Some(1599)));
    assert!(StepInputs::new().task_failed_fits_within(many, Some(1688)));
    assert!(!StepInputs::new().task_failed_fits_within(many, Some(1687)));
    assert!(openjd_model::job::task_failed_fits(one, Some(512)));
    assert!(!openjd_model::job::task_failed_fits(one, Some(511)));
    // Lists held from another producer count toward the total: One's
    // TaskFailed is 512 bytes, with Many's own TaskParam of 88.
    let mut inputs = StepInputs::new();
    inputs
        .add_producer_within(
            one,
            ProducerState::Succeeded {
                task_outputs: &[outputs(&[("X", ExprValue::Int(1))])],
            },
            Some(2000),
        )
        .unwrap();
    assert_eq!(
        inputs.get("Steps.One.TaskFailed"),
        Some(&ExprValue::Bool(false))
    );
    inputs
        .add_producer_within(many, caught, Some(2000))
        .unwrap();
    assert_eq!(
        inputs.refusal("Steps.Many.TaskFailed"),
        Some(
            "Step 'Many' has 3 Tasks, so its Steps.Many.TaskFailed list needs 1600 bytes, and with its own TaskParam lists of 88 bytes and the 512 bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of 2000 bytes; it is not built, and no expression can read it."
        )
    );
    // And a TaskParam list after them names both kinds.
    let mut inputs = StepInputs::new();
    inputs
        .add_producer_within(
            one,
            ProducerState::Succeeded {
                task_outputs: &[outputs(&[("X", ExprValue::Int(1))])],
            },
            Some(550),
        )
        .unwrap();
    inputs
        .add_producer_within(many, ProducerState::TasksKnown, Some(550))
        .unwrap();
    assert_eq!(
        inputs.refusal("Steps.Many.TaskParam.I"),
        Some(
            "Step 'Many' has 3 Tasks, so its Steps.Many.TaskParam lists need 88 bytes together, and with the 512 bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of 550 bytes; they are not built, and no expression can read them."
        )
    );
}

#[test]
fn a_step_whose_on_failure_is_fail_has_no_task_failed_to_charge() {
    // Fail's three Tasks would be charged 1600 bytes as a TaskFailed list:
    // it has none, so nothing is refused or charged.
    let job = producers().job();
    let mut inputs = StepInputs::new();
    let all: Vec<_> = (0..1)
        .map(|i| outputs(&[("X", ExprValue::Int(i))]))
        .collect();
    inputs
        .add_producer_within(
            step(&job, "Fail"),
            ProducerState::Succeeded { task_outputs: &all },
            Some(10),
        )
        .unwrap();
    assert_eq!(inputs.refusal("Steps.Fail.TaskFailed"), None);
    assert!(!inputs.is_concrete("Steps.Fail.TaskFailed"));
    // Many's TaskParam (88) and TaskFailed (1600) then fit 1688 exactly.
    inputs
        .add_producer_within(
            step(&job, "Many"),
            ProducerState::SucceededWithFailedTasks {
                task_failed: Some(&[true, true, true]),
            },
            Some(1688),
        )
        .unwrap();
    assert_eq!(inputs.refusal("Steps.Many.TaskFailed"), None);
    assert_eq!(inputs.refusal("Steps.Many.TaskParam.I"), None);
}

#[test]
fn a_succeeded_step_without_output_variables_needs_no_maps() {
    let f = Fixture::new(
        &tpl(&format!(
            "  - name: P\n    onFailure: CONTINUE\n    parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-2}}]}}\n{SCRIPT}"
        )),
        &[],
    );
    let job = f.job();
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(
            step(&job, "P"),
            ProducerState::Succeeded { task_outputs: &[] },
        )
        .unwrap();
    assert_eq!(
        inputs.get("Steps.P.TaskFailed"),
        Some(&ExprValue::ListBool(vec![false, false, false]))
    );
    // A Step that declares outputs still needs one map per Task.
    let job = producers().job();
    let err = StepInputs::new()
        .add_producer(
            step(&job, "Many"),
            ProducerState::Succeeded { task_outputs: &[] },
        )
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        ModelError::Compatibility(
            "Step 'Many' has 3 Tasks, but outputs were given for 0.".to_string()
        )
        .to_string()
    );
}

#[test]
fn task_failed_is_not_concrete_before_the_step_completes() {
    let job = producers().job();
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(step(&job, "Many"), ProducerState::TasksKnown)
        .unwrap();
    assert!(!inputs.is_concrete("Steps.Many.TaskFailed"));
    // Given outputs say nothing of which Tasks failed.
    let given: Vec<_> = (0..3)
        .map(|i| outputs(&[("X", ExprValue::Int(i))]))
        .collect();
    inputs
        .add_producer(
            step(&job, "Many"),
            ProducerState::Given {
                task_outputs: &given,
            },
        )
        .unwrap();
    assert!(inputs.is_concrete("Steps.Many.Output.X"));
    assert!(!inputs.is_concrete("Steps.Many.TaskFailed"));
}

#[test]
fn a_skipped_steps_task_failed_is_null() {
    let f = Fixture::new(
        &tpl(&format!(
            "  - name: P\n    enableIf: 'false'\n    onFailure: CONTINUE\n{SCRIPT}"
        )),
        &[],
    );
    let job = f.job();
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(step(&job, "P"), ProducerState::Skipped)
        .unwrap();
    assert_eq!(inputs.get("Steps.P.TaskFailed"), Some(&ExprValue::Null));
}

// ── binding and job outputs ───────────────────────────────────────

#[test]
fn a_consumer_binds_its_tasks_from_task_failed() {
    let f = Fixture::new(
        &producer_consumer(
            "CONTINUE",
            "    parameterSpace: {taskParameterDefinitions: [{name: I, type: INT, range: 0-3}]}\n",
            "    parameterSpace:\n      taskParameterDefinitions:\n        - name: J\n          type: INT\n          range: '{{[Steps.P.TaskParam.I[i] for i in range(len(Steps.P.TaskFailed)) if Steps.P.TaskFailed[i]]}}'\n",
        ),
        &[],
    );
    let mut job = f.job();
    assert_eq!(
        step(&job, "C").input_symbols(),
        // P's TaskParam is concrete at creation; its TaskFailed is not.
        ["Steps.P.TaskFailed"]
    );
    // Not bound while TaskFailed is unknown.
    let pending = f
        .advance(
            &mut job,
            "C",
            |job| {
                let mut inputs = StepInputs::new();
                tasks_known(&mut inputs, job, "P");
                inputs
            },
            0,
        )
        .unwrap();
    assert_eq!(pending.tasks_known(), None);
    let bound = f
        .advance(
            &mut job,
            "C",
            |job| {
                let mut inputs = StepInputs::new();
                inputs
                    .add_producer(
                        step(job, "P"),
                        ProducerState::SucceededWithFailedTasks {
                            task_failed: Some(&[false, true, false, true]),
                        },
                    )
                    .unwrap();
                inputs
            },
            0,
        )
        .unwrap();
    assert!(bound.binding.is_bound());
    let values: Vec<String> =
        openjd_model::StepParameterSpaceIterator::new(bound.parameter_space.as_ref().unwrap())
            .unwrap()
            .map(|set| set["J"].value.to_display_string())
            .collect();
    assert_eq!(values, ["1", "3"]);
}

#[test]
fn job_outputs_read_task_failed_and_null_outputs() {
    let f = Fixture::new(
        &format!(
            "{}jobOutputDefinitions:\n  - {{name: Failed, type: 'LIST[BOOL]', value: '{{{{Steps.P.TaskFailed}}}}'}}\n  - {{name: Guarded, type: INT, value: '{{{{sum(Steps.P.Output.X) if not any(Steps.P.TaskFailed) else null}}}}'}}\n  - {{name: Total, type: INT, value: '{{{{sum(Steps.P.Output.X)}}}}'}}\nsteps:\n  - name: P\n    onFailure: CONTINUE\n    parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-1}}]}}\n    outputVariables: [{{name: X, type: INT}}]\n{SCRIPT}",
            header(CF)
        ),
        &[],
    );
    let job = f.job();
    let eval = |inputs: &StepInputs, i: usize| {
        evaluate_job_output(&f.jt, &f.params, &f.ctx, &job, i, inputs)
    };
    let mut caught = StepInputs::new();
    caught
        .add_producer(
            step(&job, "P"),
            ProducerState::SucceededWithFailedTasks {
                task_failed: Some(&[true, false]),
            },
        )
        .unwrap();
    assert_eq!(
        eval(&caught, 0).unwrap(),
        Some(ExprValue::ListBool(vec![true, false]))
    );
    assert_eq!(eval(&caught, 1).unwrap(), None);
    assert_eq!(
        eval(&caught, 2).unwrap_err().to_string(),
        expected(&[(
            "jobOutputDefinitions[2] -> value",
            "Job output 'Total': Cannot coerce nulltype to list[int] | list[nulltype] | range_expr\n  sum(Steps.P.Output.X)\n      ~~~~~~~~~~~~~~~^",
        )])
    );
    let mut all = StepInputs::new();
    succeeded(
        &mut all,
        &job,
        "P",
        &[
            outputs(&[("X", ExprValue::Int(2))]),
            outputs(&[("X", ExprValue::Int(3))]),
        ],
    );
    assert_eq!(eval(&all, 1).unwrap(), Some(ExprValue::Int(5)));
    assert_eq!(eval(&all, 2).unwrap(), Some(ExprValue::Int(5)));
}

#[test]
fn task_failed_fits_within_is_the_charge_add_producer_within_makes() {
    // Long holds a TaskParam list of 125 INTs (64 + 125 * 8 = 1064 bytes).
    // Wide's own TaskParam lists, of three 600-character STRINGs, need more
    // than its TaskFailed list (64 + 3 * 512 = 1600 bytes). At a limit of
    // 2700, Long's list refuses Wide's TaskParam lists, so they are not
    // counted, and Wide's TaskFailed fits with Long's list alone.
    let long_value = "v".repeat(600);
    let f = Fixture::new(
        &tpl(&format!(
            "  - name: Long\n    parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-124}}]}}\n{SCRIPT}  - name: Wide\n    onFailure: CONTINUE\n    parameterSpace: {{taskParameterDefinitions: [{{name: S, type: STRING, range: [a{long_value}, b{long_value}, c{long_value}]}}]}}\n{SCRIPT}"
        )),
        &[],
    );
    let job = f.job();
    let (long, wide) = (step(&job, "Long"), step(&job, "Wide"));
    let limit = Some(2700);
    let mut inputs = StepInputs::new();
    inputs.add_tasks_known_within(long, limit).unwrap();
    // The flags alone fit, so a caller records them...
    assert!(openjd_model::job::task_failed_fits(wide, limit));
    // ...and with Long's list held they still do, so it must give them.
    assert!(inputs.task_failed_fits_within(wide, limit));
    let err = inputs
        .clone()
        .add_producer_within(
            wide,
            ProducerState::SucceededWithFailedTasks { task_failed: None },
            limit,
        )
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        ModelError::Compatibility(
            "Step 'Wide': its failure flags were not given, but its TaskFailed fits the expression memory limit, so they must be.".to_string()
        )
        .to_string()
    );
    inputs
        .add_producer_within(
            wide,
            ProducerState::SucceededWithFailedTasks {
                task_failed: Some(&[true, false, false]),
            },
            limit,
        )
        .unwrap();
    assert_eq!(
        inputs.get("Steps.Wide.TaskFailed"),
        Some(&ExprValue::ListBool(vec![true, false, false]))
    );
    assert!(inputs.refusal("Steps.Wide.TaskParam.S").is_some());
    // With nothing held, Wide's own lists are built and counted, and its
    // TaskFailed does not fit after them: within says so, and None is
    // accepted.
    let empty = StepInputs::new();
    assert!(!empty.task_failed_fits_within(wide, limit));
    let mut alone = StepInputs::new();
    alone
        .add_producer_within(
            wide,
            ProducerState::SucceededWithFailedTasks { task_failed: None },
            limit,
        )
        .unwrap();
    assert!(alone.refusal("Steps.Wide.TaskFailed").is_some());
    assert_eq!(alone.refusal("Steps.Wide.TaskParam.S"), None);
    // Over the flags' own size nothing admits them.
    assert!(!openjd_model::job::task_failed_fits(wide, Some(1599)));
    assert!(!empty.task_failed_fits_within(wide, Some(1599)));
}
