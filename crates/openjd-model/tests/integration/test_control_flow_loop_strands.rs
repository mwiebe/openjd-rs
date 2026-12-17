// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Loop strands (`CONTROL_FLOW`, RFC 0013 §Strands): a `<StepLoop>` with a
//! `parameterSpace` runs one strand of iterations per combination.
//!
//! The validation tests assert the full error output (count, path, and
//! message), as `AGENTS.md` § Test Quality Standard requires, one rule each,
//! grouped by the stage at which the rule is checked (the design note's
//! §1.7). The running tests drive the loop functions as a scheduler would:
//! `create_job` and `advance_loop_binding` for the strand enumeration and
//! start groups, then each strand with `start_iteration` and
//! `evaluate_iteration_boundary` (or `end_without_iterations`), each strand's
//! result recorded with `end_strand` and the loop's outputs collected with
//! `collect_loop_outputs`.

use indexmap::IndexMap;
use openjd_expr::path_mapping::PathFormat;
use openjd_expr::{ExprType, ExprValue};
use openjd_model::job::{
    BoundaryOutcome, Job, KnownBeforeFailure, LoopBinding, LoopEnd, LoopErrorField,
    LoopProducerState, LoopProgress, LoopResult, LoopStrandResults, MaterializationGroup,
    ProducerState, StepBinding, StepInputs,
};
use openjd_model::outputs::TaskOutputs;
use openjd_model::{
    advance_loop_binding, attach_step_inputs, collect_loop_outputs, end_strand,
    end_without_iterations, evaluate_iteration_boundary, evaluate_job_output, loop_strand_results,
    start_iteration, CallerLimits,
};

use super::control_flow_binding_support::{decode_err, expected, header, outputs, step, Fixture};

const SCRIPT: &str = "script: {actions: {onRun: {command: echo}}}";

/// A template with `EXPR`, `ENV_PARAMS`, `CONTROL_FLOW` and `TASK_CHUNKING`,
/// these `steps`, and `extra` top-level text before them.
fn template(extra: &str, steps: &str) -> String {
    format!(
        "{}{extra}steps:\n{steps}",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, TASK_CHUNKING]")
    )
}

/// Loop `L` with `space` (the `parameterSpace` mapping, in flow YAML),
/// `loop_fields` (indented four spaces under `loop:`), a body of one Step `W`
/// that reports output `X: INT` and has `body` more lines, and `fields`
/// (other `<StepLoop>` lines, indented two spaces).
fn strand_loop(space: &str, loop_fields: &str, body: &str, fields: &str) -> String {
    format!(
        "- name: L
  parameterSpace: {space}
{fields}  loop:
{loop_fields}    steps:
      - name: W
        outputVariables: [{{name: X, type: INT}}]
        {SCRIPT}
{body}"
    )
}

/// `parameterSpace` with one `INT` parameter `T` over `range`.
fn t_space(range: &str) -> String {
    format!("{{taskParameterDefinitions: [{{name: T, type: INT, range: {range}}}]}}")
}

const UNTIL: &str = "    until: \"Loop.Iteration + 1 >= Loop.Param.T\"\n    maxIterations: 5\n";

fn ints(v: &[i64]) -> ExprValue {
    ExprValue::make_list(
        v.iter().map(|i| ExprValue::Int(*i)).collect(),
        ExprType::INT,
    )
    .unwrap()
}

fn list_of_ints(v: &[&[i64]]) -> ExprValue {
    ExprValue::make_list(
        v.iter().map(|l| ints(l)).collect(),
        ExprType::list(ExprType::INT).unwrap(),
    )
    .unwrap()
}

#[track_caller]
fn assert_errs(template: &str, errors: &[(&str, &str)]) {
    assert_eq!(decode_err(template), expected(errors), "\n{template}");
}

// ── At template validation ───────────────────────────────────────

/// Rule 1: a loop may have a `parameterSpace`, with a Step's schema, and the
/// body reads each parameter as `Loop.Param.*` and `RawLoop.Param.*`.
#[test]
fn a_loop_may_have_a_parameter_space() {
    let jt = super::control_flow_binding_support::decode(&template(
        "",
        &strand_loop(
            "{taskParameterDefinitions: [{name: T, type: INT, range: [1, 2]}, {name: S, type: STRING, range: [a, b]}], combination: \"(T, S)\"}",
            UNTIL,
            "        let: [\"s = RawLoop.Param.S\"]\n",
            "",
        ),
    ));
    let l = jt.loops().next().unwrap();
    let ps = l.parameter_space.as_ref().unwrap();
    assert_eq!(ps.task_parameter_definitions.len(), 2);
    assert_eq!(ps.combination.as_deref(), Some("(T, S)"));
}

/// Rule 1: no `CHUNK[INT]` Task parameter, even with `TASK_CHUNKING`.
#[test]
fn a_loop_parameter_space_has_no_chunk_parameter() {
    assert_errs(
        &template(
            "",
            &strand_loop(
                "{taskParameterDefinitions: [{name: T, type: \"CHUNK[INT]\", range: \"1-4\", chunks: {defaultTaskCount: 2, rangeConstraint: CONTIGUOUS}}]}",
                "    until: \"true\"\n    maxIterations: 5\n",
                "",
                "",
            ),
        ),
        &[(
            "steps[0] -> parameterSpace -> taskParameterDefinitions[0]",
            "a loop's parameterSpace may not have a CHUNK[INT] Task parameter: a strand runs no Action, so there is nothing to group into chunks (RFC 0013).",
        )],
    );
}

/// Rule 1: the space's structure is checked as a Step's is.
#[test]
fn a_loop_parameter_space_has_a_step_parameter_space_structure() {
    assert_errs(
        &template(
            "",
            &strand_loop(
                "{taskParameterDefinitions: [{name: T, type: INT, range: [1]}, {name: T, type: INT, range: [2]}]}",
                UNTIL,
                "",
                "",
            ),
        ),
        &[(
            "steps[0] -> parameterSpace -> taskParameterDefinitions[1]",
            "duplicate task parameter name 'T'.",
        )],
    );
}

/// Pass 5: a loop parameter's name is at most the identifier limit.
#[test]
fn a_loop_parameter_name_length_is_limited() {
    let long = "T".repeat(65);
    assert_errs(
        &template(
            "",
            &strand_loop(
                &format!("{{taskParameterDefinitions: [{{name: {long}, type: INT, range: [1]}}]}}"),
                "    until: \"true\"\n    maxIterations: 5\n",
                "",
                "",
            ),
        ),
        &[(
            "steps[0] -> parameterSpace -> taskParameterDefinitions[0]",
            "name exceeds 64 characters.",
        )],
    );
}

/// Rule 2: the space reads only the loop's dependencies, never `Loop.*`, a
/// body Step, or another Step.
#[test]
fn a_loop_parameter_space_reads_only_its_dependencies() {
    let steps = |range: &str| {
        format!(
            "- name: A
  outputVariables: [{{name: Num, type: INT}}]
  {SCRIPT}
- name: B
  outputVariables: [{{name: Num, type: INT}}]
  {SCRIPT}
{}",
            strand_loop(
                &t_space(range),
                &format!(
                    "    variables: [{{name: V, type: INT, initial: \"1\", next: \"1\"}}]\n{UNTIL}"
                ),
                "",
                "  dependencies: [{dependsOn: A}]\n",
            )
        )
    };
    // A dependency is readable.
    super::control_flow_binding_support::decode(&template(
        "",
        &steps("\"{{range(Steps.A.Output.Num)}}\""),
    ));
    let path = "steps[2] -> parameterSpace -> taskParameterDefinitions[0] -> range";
    for (range, message) in [
        (
            "\"{{range(Steps.B.Output.Num)}}\"",
            "'Steps.B.Output.Num': Step 'B' is not a direct dependency of loop 'L'. Add 'dependsOn: B' to its dependencies to read Steps.B.*.",
        ),
        (
            "\"{{range(Steps.W.Output.X)}}\"",
            "'Steps.W.Output.X': Step 'W' is a body Step of loop 'L', which the loop's parameterSpace cannot read: it is evaluated before an iteration runs. The loop's until, next, and output values may read its body Steps.",
        ),
        (
            "\"{{range(Loop.V)}}\"",
            "'Loop.V': Loop.* and RawLoop.* symbols are not available in a loop's parameterSpace, which is evaluated before the loop's strands exist.",
        ),
        (
            "\"{{[Loop.Param.T]}}\"",
            "'Loop.Param.T': Loop.* and RawLoop.* symbols are not available in a loop's parameterSpace, which is evaluated before the loop's strands exist.",
        ),
    ] {
        assert_errs(&template("", &steps(range)), &[(path, message)]);
    }
}

/// Rule 3: `Param` is a reserved loop variable name in any loop, with or
/// without a `parameterSpace`.
#[test]
fn a_loop_variable_is_not_named_param() {
    let message =
        "'Param' is reserved, in any loop: Loop.Param.<Name> is a strand's loop parameter.";
    assert_errs(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables: [{{name: Param, type: INT, initial: \"1\", next: \"1\"}}]
    until: \"true\"
    maxIterations: 2
    steps:
      - name: W
        {SCRIPT}
"
            ),
        ),
        &[("steps[0] -> loop -> variables[0] -> name", message)],
    );
    assert_errs(
        &template(
            "",
            &strand_loop(
                &t_space("[1]"),
                &format!("    variables: [{{name: Param, type: INT, initial: \"1\", next: \"1\"}}]\n{UNTIL}"),
                "",
                "",
            ),
        ),
        &[("steps[0] -> loop -> variables[0] -> name", message)],
    );
}

/// Rule 4: where `Loop.Param.*` and `RawLoop.Param.*` may appear, that they
/// name a parameter of the loop's space, and that a `PATH` one is read as
/// `Loop.Param.*` only in a field resolved on the worker host.
#[test]
fn loop_parameters_appear_only_where_the_loop_scope_allows() {
    let space = "{taskParameterDefinitions: [{name: T, type: INT, range: [1]}, {name: F, type: PATH, range: [/a]}]}";
    let with = |loop_fields: &str, body: &str, fields: &str, after: &str| {
        template(
            "",
            &format!("{}{after}", strand_loop(space, loop_fields, body, fields)),
        )
    };
    // Readable: the body's script (`Loop.Param.F` too, on the host), a
    // body `let` through `RawLoop.Param.F`, `initial`, `while`, `next`, and
    // output values.
    super::control_flow_binding_support::decode(&with(
        "    variables: [{name: V, type: STRING, initial: \"{{RawLoop.Param.F}}\", next: \"{{Loop.V + string(Loop.Param.T)}}\"}]\n    while: \"Loop.Param.T > Loop.Iteration\"\n    maxIterations: 5\n",
        "        let: [\"f = RawLoop.Param.F\"]\n        hostRequirements: {attributes: [{name: attr.worker.os.family, anyOf: [\"{{['linux'][Loop.Param.T - 1]}}\"]}]}\n",
        "",
        "",
    ));
    let cases = [
        (
            with(
                UNTIL,
                "        let: [\"t = Steps.L.TaskParam.T\"]\n",
                "",
                "",
            ),
            "steps[0] -> loop -> steps[0] -> let[0]",
            "Invalid expression in let binding 't': 'Steps.L.TaskParam.T': Step 'W' is in the body of loop 'L', which cannot read the loop's own Steps.* symbols: a body Step reads its strand's loop parameters as Loop.Param.* and RawLoop.Param.*.",
        ),
        (
            with(UNTIL, "", "  enableIf: \"Loop.Param.T > 0\"\n", ""),
            "steps[0] -> enableIf",
            "'Loop.Param.T': Loop.* and RawLoop.* symbols are not available in a loop's enableIf, which is evaluated before the loop's first iteration.",
        ),
        (
            with(
                "    until: \"true\"\n    maxIterations: \"{{Loop.Param.T}}\"\n",
                "",
                "",
                "",
            ),
            "steps[0] -> loop -> maxIterations",
            "'Loop.Param.T': Loop.* and RawLoop.* symbols are not available in a loop's maxIterations, which is known at Job creation: it may read only Param.*, RawParam.*, Job.Name, and Job.EnvNames.",
        ),
        (
            with(
                UNTIL,
                "",
                "",
                "- name: C\n  dependencies: [{dependsOn: L}]\n  script: {actions: {onRun: {command: echo, args: [\"{{Loop.Param.T}}\"]}}}\n",
            ),
            "steps[1] -> script -> actions -> onRun -> args[0]",
            "'Loop.Param.T': Loop.* and RawLoop.* symbols are available only in the body Steps of a loop and in the loop's while, until, next, and output values, and Loop.Param.* and RawLoop.Param.* also in the initials of a loop with a parameterSpace.",
        ),
        (
            with(
                "    until: \"Loop.Param.Nope > 0\"\n    maxIterations: 5\n",
                "",
                "",
                "",
            ),
            "steps[0] -> loop -> until",
            "'Loop.Param.Nope': loop 'L' has no loop parameter 'Nope' in its parameterSpace.",
        ),
        (
            with(
                "    until: \"Loop.Param.F.name == 'a'\"\n    maxIterations: 5\n",
                "",
                "",
                "",
            ),
            "steps[0] -> loop -> until",
            "'Loop.Param.F' has a path type, so it is available only in fields resolved on the worker host. Use RawLoop.Param.F here.",
        ),
        (
            with(UNTIL, "        let: [\"f = Loop.Param.F\"]\n", "", ""),
            "steps[0] -> loop -> steps[0] -> let[0]",
            "Invalid expression in let binding 'f': 'Loop.Param.F' has a path type, so it is available only in fields resolved on the worker host. Use RawLoop.Param.F here.",
        ),
        (
            with(
                &format!("    variables: [{{name: V, type: PATH, initial: \"{{{{Loop.Param.F}}}}\", next: \"{{{{RawLoop.V}}}}\"}}]\n{UNTIL}"),
                "",
                "",
                "",
            ),
            "steps[0] -> loop -> variables[0] -> initial",
            "'Loop.Param.F' has a path type, so it is available only in fields resolved on the worker host. Use RawLoop.Param.F here.",
        ),
        (
            with(UNTIL, "", "", ""),
            "",
            "",
        ),
    ];
    for (t, path, message) in cases.into_iter().filter(|c| !c.1.is_empty()) {
        assert_errs(&t, &[(path, message)]);
    }
    // An incomplete reference.
    assert_errs(
        &with(
            "    until: \"Loop.Param == 1\"\n    maxIterations: 5\n",
            "",
            "",
            "",
        ),
        &[(
            "steps[0] -> loop -> until",
            "'Loop.Param' is not a complete reference; expected Loop.Param.<ParamName>.",
        )],
    );
}

/// Rule 4: `Loop.Param.*` and `RawLoop.Param.*` are errors in a loop
/// without a `parameterSpace`.
#[test]
fn loop_parameters_need_a_parameter_space() {
    for root in ["Loop", "RawLoop"] {
        assert_errs(
            &template(
                "",
                &format!(
                    "- name: L
  loop:
    until: \"{root}.Param.T > 0\"
    maxIterations: 2
    steps:
      - name: W
        {SCRIPT}
"
                ),
            ),
            &[(
                "steps[0] -> loop -> until",
                &format!("'{root}.Param.T': loop 'L' has no parameterSpace, so it has no loop parameters to read as Loop.Param.* or RawLoop.Param.*."),
            )],
        );
    }
}

/// Rule 4: in a loop with a `parameterSpace` an `initial` reads the
/// strand's parameters, and still no `Loop.Iteration` or loop variable.
#[test]
fn an_initial_reads_only_the_loop_parameters() {
    let message = |sym: &str| {
        format!("'{sym}': in a loop with a parameterSpace, an initial may read only the strand's Loop.Param.* and RawLoop.Param.* of the Loop.* and RawLoop.* symbols: it is evaluated before the loop's first iteration.")
    };
    for (initial, sym) in [("Loop.Iteration", "Loop.Iteration"), ("Loop.A", "Loop.A")] {
        assert_errs(
            &template(
                "",
                &strand_loop(
                    &t_space("[1]"),
                    &format!("    variables: [{{name: A, type: INT, initial: \"1\", next: \"1\"}}, {{name: B, type: INT, initial: \"{{{{{initial}}}}}\", next: \"1\"}}]\n{UNTIL}"),
                    "",
                    "",
                ),
            ),
            &[("steps[0] -> loop -> variables[1] -> initial", &message(sym))],
        );
    }
}

/// Rule 4: a body Step's `environment:` entry reads no `Loop.Param.*`, so
/// its Environments are the same in every strand.
#[test]
fn an_environment_entry_reads_no_loop_parameter() {
    assert_errs(
        &template(
            "jobEnvironments:\n  - name: E\n    variables: {A: a}\n",
            &strand_loop(
                &t_space("[1]"),
                UNTIL,
                "        dependencies: [{environment: E, enableIf: \"Loop.Param.T > 0\"}]\n",
                "",
            ),
        ),
        &[(
            "steps[0] -> loop -> steps[0] -> dependencies[0] -> enableIf",
            "'Loop.Param.T': an environment entry may not read Steps.*, Loop.*, or RawLoop.* (RFC 0011 <Environment> item 2): which Environments a Step's Sessions enter, and its Environment parameter values, depend only on values known when the Job is created.",
        )],
    );
}

/// Rule 5: with a `parameterSpace`, no `LIST[LIST[INT]]` output, under
/// either `collect`, and no `LAST` output with `while`; a loop variable may
/// still be `LIST[LIST[INT]]`, and a `LAST` output with `until` is allowed.
#[test]
fn the_two_typing_bans() {
    let with = |loop_fields: &str, outputs: &str| {
        template(
            "",
            &strand_loop(
                &t_space("[1]"),
                loop_fields,
                "",
                &format!("  outputVariables: [{outputs}]\n"),
            ),
        )
    };
    let lli = "LIST[LIST[INT]] is not allowed for an output of a loop with a parameterSpace: each loop output is collected into a list over the strands, and EXPR allows two levels of list nesting (RFC 0013).";
    assert_errs(
        &with(
            UNTIL,
            "{name: O, type: \"LIST[LIST[INT]]\", collect: LAST, value: \"{{[[1]]}}\"}",
        ),
        &[("steps[0] -> outputVariables[0] -> type", lli)],
    );
    assert_errs(
        &with(
            UNTIL,
            "{name: O, type: \"LIST[LIST[INT]]\", collect: APPEND, value: \"{{[1]}}\"}",
        ),
        &[("steps[0] -> outputVariables[0] -> type", lli)],
    );
    assert_errs(
        &with(
            "    while: \"Loop.Iteration < 1\"\n    maxIterations: 5\n",
            "{name: O, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}",
        ),
        &[(
            "steps[0] -> outputVariables[0] -> collect",
            "LAST is not allowed for an output of a while loop with a parameterSpace: a strand whose first while is false has no LAST value, and a list over the strands cannot hold null. Use APPEND, or write the loop with until (RFC 0013).",
        )],
    );
    super::control_flow_binding_support::decode(&with(
        &format!("    variables: [{{name: V, type: \"LIST[LIST[INT]]\", initial: \"{{{{[[1]]}}}}\", next: \"{{{{Loop.V}}}}\"}}]\n{UNTIL}"),
        "{name: O, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}",
    ));
    // Without a parameterSpace both are allowed.
    super::control_flow_binding_support::decode(&template(
        "",
        &format!(
            "- name: L
  outputVariables:
    - {{name: O, type: \"LIST[LIST[INT]]\", collect: LAST, value: \"{{{{[[1]]}}}}\"}}
    - {{name: P, type: INT, collect: LAST, value: \"{{{{Loop.Iteration}}}}\"}}
  loop:
    while: \"Loop.Iteration < 1\"
    maxIterations: 2
    steps:
      - name: W
        {SCRIPT}
"
        ),
    ));
}

/// Rules 6 and 7: a consumer reads a loop's outputs as lists over the
/// strands, and its `TaskParam` and `TaskRawParam`; `TaskFailed` and an
/// undeclared parameter are errors, and the types are checked.
#[test]
fn a_consumer_reads_lists_over_the_strands() {
    let loop_entry = strand_loop(
        "{taskParameterDefinitions: [{name: T, type: INT, range: [1, 2]}, {name: F, type: PATH, range: [/a, /b]}], combination: \"(T, F)\"}",
        UNTIL,
        "",
        "  outputVariables:\n    - {name: Last, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}\n    - {name: H, type: \"LIST[INT]\", collect: APPEND, value: \"{{Loop.Iteration}}\"}\n",
    );
    let consumer = |range: &str, args: &str| {
        template(
            "jobOutputDefinitions:\n  - {name: S, type: INT, value: \"{{sum(Steps.L.Output.Last) + len(Steps.L.TaskParam.T)}}\"}\n",
            &format!(
                "{loop_entry}- name: C
  dependencies: [{{dependsOn: L}}]
  parameterSpace: {{taskParameterDefinitions: [{{name: K, type: INT, range: \"{range}\"}}]}}
  script: {{actions: {{onRun: {{command: echo, args: [\"{args}\"]}}}}}}
"
            ),
        )
    };
    super::control_flow_binding_support::decode(&consumer(
        "{{Steps.L.TaskParam.T}}",
        "{{Steps.L.Output.H[0][0] + len(Steps.L.TaskParam.F) + len(Steps.L.TaskRawParam.F)}}",
    ));
    assert_errs(
        &consumer("{{range(Steps.L.Output.Last)}}", "x"),
        &[(
            "steps[1] -> parameterSpace -> taskParameterDefinitions[0] -> range",
            "Failed to parse interpolation expression at [0, 30]. No matching signature for range(list[int])\n  range(Steps.L.Output.Last)\n  ^~~~~~~~~~~~~~~~~~~~~~~~~~",
        )],
    );
    for (args, message) in [
        (
            "{{Steps.L.TaskParam.Nope}}",
            "'Steps.L.TaskParam.Nope': loop 'L' has no loop parameter 'Nope' in its parameterSpace.",
        ),
        (
            "{{Steps.L.TaskFailed}}",
            "'Steps.L.TaskFailed': 'L' is a loop, which has no onFailure, so it has no TaskFailed. Read a loop output, or the TaskFailed of a Step of its body from within the loop, instead.",
        ),
    ] {
        assert_errs(
            &consumer("{{[1]}}", args),
            &[("steps[1] -> script -> actions -> onRun -> args[0]", message)],
        );
    }
}

// ── At Job creation and loop binding ─────────────────────────────

/// A loop whose space is concrete at Job creation is bound then, with one
/// start group per strand in parameter-space iteration order.
#[test]
fn strands_are_enumerated_and_started_at_job_creation() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                "{taskParameterDefinitions: [{name: A, type: INT, range: [3, 1]}, {name: B, type: STRING, range: [p, q]}], combination: \"A * B\"}",
                "    variables: [{name: V, type: STRING, initial: \"{{string(Loop.Param.A) + RawLoop.Param.B}}\", next: \"{{Loop.V}}\"}]\n    until: \"true\"\n    maxIterations: 5\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let LoopBinding::Bound(b) = &job.loops[0].binding else {
        panic!("{:?}", job.loops[0].binding);
    };
    assert_eq!(b.strand_count(), 4);
    let initials: Vec<String> = b
        .strands()
        .iter()
        .map(|s| s.initial["V"].to_display_string())
        .collect();
    assert_eq!(initials, ["3p", "3q", "1p", "1q"]);
    let labels: Vec<String> = (0..4)
        .map(|s| openjd_model::job::strand_label(&b.strand_parameters(s).unwrap()))
        .collect();
    assert_eq!(labels, ["A=3, B=p", "A=3, B=q", "A=1, B=p", "A=1, B=q"]);
    assert!(b.strand_parameters(4).is_none());
    assert!(job.loops[0].has_parameter_space);
}

/// A loop whose space reads a dependency waits for it, and its start group
/// waits on that too, since its inputs include the strands; once its strands
/// are known, its `TaskParam` lists are concrete, before its start group.
#[test]
fn strand_enumeration_waits_for_its_inputs() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: P
  outputVariables: [{{name: Num, type: INT}}, {{name: More, type: INT}}]
  {SCRIPT}
{}",
                strand_loop(
                    "{taskParameterDefinitions: [{name: T, type: INT, range: \"{{range(Steps.P.Output.Num)}}\"}]}",
                    "    variables: [{name: V, type: INT, initial: \"{{Loop.Param.T + Steps.P.Output.More}}\", next: \"{{Loop.V}}\"}]\n    until: \"true\"\n    maxIterations: 5\n",
                    "",
                    "  dependencies: [{dependsOn: P}]\n",
                )
            ),
        ),
        &[],
    );
    let job = fx.job();
    let report = job.loops[0].binding_report().unwrap();
    assert_eq!(
        format!("{report:?}"),
        "LoopBindingReport { enablement: Known, bound: Known, strand_enumeration: Waiting { on: [\"Steps.P.Output.Num\"], for_enablement: false }, start: Waiting { on: [\"Steps.P.Output.More\", \"Steps.P.Output.Num\"], for_enablement: false } }"
    );
    assert_eq!(job.loops[0].strands_known(), None);
    // The producer reports N only: strands known, start still waiting.
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(
            step(&job, "P"),
            ProducerState::Given {
                task_outputs: &[outputs(&[("Num", ExprValue::Int(3))])],
            },
        )
        .unwrap();
    let l = advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &inputs).unwrap();
    let LoopBinding::PendingInputs(p) = &l.binding else {
        panic!("{:?}", l.binding);
    };
    assert!(p.strand_enumeration.is_known());
    assert!(!p.start.is_known());
    let mut consumer_inputs = StepInputs::new();
    consumer_inputs
        .add_loop_producer(&l, LoopProducerState::StrandsKnown)
        .unwrap();
    assert_eq!(
        consumer_inputs.get("Steps.L.TaskParam.T"),
        Some(&ints(&[0, 1, 2]))
    );
    assert_eq!(consumer_inputs.get("Steps.L.Output.X"), None);
    // Then M: the loop is bound, each strand's initial from its parameter.
    let mut job = job;
    job.loops[0] = l;
    inputs
        .add_producer(
            step(&job, "P"),
            ProducerState::Succeeded {
                task_outputs: &[outputs(&[
                    ("Num", ExprValue::Int(3)),
                    ("More", ExprValue::Int(10)),
                ])],
            },
        )
        .unwrap();
    let l = advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &inputs).unwrap();
    let LoopBinding::Bound(b) = &l.binding else {
        panic!("{:?}", l.binding);
    };
    let initials: Vec<&ExprValue> = b.strands().iter().map(|s| &s.initial["V"]).collect();
    assert_eq!(
        initials,
        [
            &ExprValue::Int(10),
            &ExprValue::Int(11),
            &ExprValue::Int(12)
        ]
    );
}

/// An error in the strand enumeration group fails the loop, located at the
/// range, in that group; at Job creation it fails Job creation.
#[test]
fn a_strand_enumeration_error_fails_the_loop() {
    let loop_with = |deps: &str, range: &str| {
        template(
            "parameterDefinitions:\n  - {name: A, type: \"LIST[INT]\", default: [1, 2]}\n  - {name: B, type: \"LIST[INT]\", default: [1]}\n",
            &format!(
                "- name: P
  outputVariables: [{{name: Num, type: INT}}]
  {SCRIPT}
{}",
                strand_loop(
                    &format!("{{taskParameterDefinitions: [{{name: T, type: INT, range: \"{range}\"}}, {{name: U, type: INT, range: \"{{{{Param.B}}}}\"}}], combination: \"(T, U)\"}}"),
                    "    until: \"true\"\n    maxIterations: 5\n",
                    "",
                    deps,
                )
            ),
        )
    };
    let fx = Fixture::new(&loop_with("", "{{Param.A}}"), &[]);
    assert_eq!(
        fx.create().unwrap_err().to_string(),
        expected(&[(
            "steps[1] -> parameterSpace",
            "Associative combination: all members must have the same number of values, got 2 and 1",
        )])
    );
    let fx = Fixture::new(
        &loop_with(
            "  dependencies: [{dependsOn: P}]\n",
            "{{range(Steps.P.Output.Num)}}",
        ),
        &[],
    );
    let job = fx.job();
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(
            step(&job, "P"),
            ProducerState::Succeeded {
                task_outputs: &[outputs(&[("Num", ExprValue::Int(3))])],
            },
        )
        .unwrap();
    let e = advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &inputs).unwrap_err();
    assert_eq!(e.group, MaterializationGroup::StrandEnumeration, "{e}");
    assert_eq!(e.step, "L");
    // A failure of the strand enumeration group leaves the strands unknown.
    assert!(e.known_before_failure.is_none(), "{e:?}");
    assert_eq!(
        e.to_string(),
        format!(
            "Loop 'L' failed in its strand enumeration group:\n{}",
            expected(&[(
                "steps[1] -> parameterSpace",
                "Associative combination: all members must have the same number of values, got 3 and 1",
            )])
        )
    );
}

/// RFC 0013 §Loop binding: a start group that fails, for any strand, after
/// strand enumeration has evaluated in the same call keeps the strands
/// known. The error carries the loop with its start group waiting, and a job
/// output that reads only its `TaskParam` is evaluated from it (RFC 0011
/// §Job outputs, item 4).
#[test]
fn a_start_group_failure_keeps_the_strands_known() {
    let fx = Fixture::new(
        &template(
            "jobOutputDefinitions:\n  - {name: Strands, type: \"LIST[INT]\", value: \"{{Steps.L.TaskParam.T}}\"}\n",
            &format!(
                "- name: P
  outputVariables: [{{name: Num, type: INT}}]
  {SCRIPT}
{}",
                strand_loop(
                    "{taskParameterDefinitions: [{name: T, type: INT, range: \"{{range(Steps.P.Output.Num)}}\"}]}",
                    "    variables: [{name: V, type: INT, initial: \"{{fail('bad T') if Loop.Param.T == 1 else Loop.Param.T}}\", next: \"{{Loop.V}}\"}]\n    until: \"true\"\n    maxIterations: 5\n",
                    "",
                    "  dependencies: [{dependsOn: P}]\n",
                )
            ),
        ),
        &[],
    );
    let mut job = fx.job();
    assert_eq!(job.outputs.as_ref().unwrap()[0].evaluated, None);
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(
            step(&job, "P"),
            ProducerState::Succeeded {
                task_outputs: &[outputs(&[("Num", ExprValue::Int(3))])],
            },
        )
        .unwrap();
    let e = advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &inputs).unwrap_err();
    assert_eq!(e.group, MaterializationGroup::LoopStart, "{e}");
    assert_eq!(
        e.to_string(),
        format!(
            "Loop 'L' failed in its start group:\n{}",
            expected(&[(
                "steps[1] -> loop -> variables[0] -> initial",
                "Loop variable 'V', in strand [T=1]: bad T\n  fail('bad T') if Loop.Param.T == 1 else Loop.Param.T\n  ^~~~~~~~~~~~~",
            )])
        )
    );
    let Some(KnownBeforeFailure::Loop(l)) = e.known_before_failure else {
        panic!("no loop with known strands: {:?}", e.known_before_failure);
    };
    let LoopBinding::PendingInputs(p) = &l.binding else {
        panic!("{:?}", l.binding);
    };
    assert!(p.strand_enumeration.is_known());
    assert_eq!(format!("{:?}", p.start), "Waiting { on: [] }");
    assert!(matches!(l.strands_known(), Some(Some(_))));
    // Swapped in, the loop's TaskParam lists give the job output its value.
    job.loops[0] = *l;
    let mut output_inputs = StepInputs::new();
    output_inputs
        .add_loop_producer(&job.loops[0], LoopProducerState::StrandsKnown)
        .unwrap();
    assert_eq!(
        evaluate_job_output(&fx.jt, &fx.params, &fx.ctx, &job, 0, &output_inputs).unwrap(),
        Some(ints(&[0, 1, 2]))
    );
}

/// RFC 0013 §Limits item 6: the strands, charged `strand_charge` with the
/// loop's parameters and outputs as the values of each, fit the expression
/// memory limit; one more strand does not.
#[test]
fn the_strand_limit_is_the_strand_charge_within_the_memory_limit() {
    use openjd_model::job::{
        strand_charge, STRAND_BYTES, STRAND_ELEMENT_BYTES, STRAND_VALUE_COPIES,
    };
    assert_eq!(
        strand_charge(3, 2, 100),
        3 * (STRAND_BYTES + 2 * STRAND_ELEMENT_BYTES) + 100 * STRAND_VALUE_COPIES
    );
    assert_eq!(strand_charge(u64::MAX, u64::MAX, 0), u128::MAX);
    assert_eq!(strand_charge(1, 0, u128::MAX), u128::MAX);
    // One parameter and one output: 2 elements a strand, and the `INT`
    // value's size.
    let int = ExprValue::Int(0).memory_size() as u128;
    let per = u64::try_from(strand_charge(1, 2, int)).unwrap();
    assert!(strand_charge(11, 2, 0) > u128::from(10 * per));
    let fixture = |range: &str, ty: &str, limit: u64| {
        Fixture::with_limits(
            &template(
                "",
                &strand_loop(
                    &format!(
                        "{{taskParameterDefinitions: [{{name: T, type: {ty}, range: {range}}}]}}"
                    ),
                    "    until: \"true\"\n    maxIterations: 5\n",
                    "",
                    "  outputVariables: [{name: O, type: INT, collect: LAST, value: \"1\"}]\n",
                ),
            ),
            &[],
            CallerLimits {
                max_eval_memory_bytes: Some(usize::try_from(limit).unwrap()),
                ..Default::default()
            },
        )
    };
    assert!(matches!(
        fixture("\"1-10\"", "INT", 10 * per).job().loops[0].binding,
        LoopBinding::Bound(_)
    ));
    assert_eq!(
        fixture("\"1-11\"", "INT", 10 * per).create().unwrap_err().to_string(),
        expected(&[(
            "steps[0] -> parameterSpace",
            &format!(
                // The count alone is over the limit, so the space is not
                // walked for the values' size.
                "Loop 'L' has 11 strands, over this implementation's limit on strands: at {} bytes a strand ({STRAND_BYTES} for the strand and {STRAND_ELEMENT_BYTES} for each of its 2 loop parameters and outputs), they are charged {} bytes, more than the expression memory limit of {} bytes (RFC 0013 §Limits item 6).",
                strand_charge(1, 2, 0),
                strand_charge(11, 2, 0),
                10 * per
            ),
        )])
    );
    // Strands whose values are long are charged their size: two strands
    // that fit as `INT`s do not as strings of 1,000 characters.
    let long = |c: char| format!("\"{}\"", c.to_string().repeat(1000));
    let range = format!("[{}, {}]", long('a'), long('b'));
    let string = ExprValue::String("a".repeat(1000)).memory_size() as u128;
    let charge = strand_charge(2, 2, 2 * string);
    let limit = u64::try_from(charge).unwrap() - 1;
    assert!(u128::from(2 * per) <= u128::from(limit));
    assert_eq!(
        fixture(&range, "STRING", limit).create().unwrap_err().to_string(),
        expected(&[(
            "steps[0] -> parameterSpace",
            &format!(
                "Loop 'L' has 2 strands, over this implementation's limit on strands: at {} bytes a strand ({STRAND_BYTES} for the strand and {STRAND_ELEMENT_BYTES} for each of its 2 loop parameters and outputs), and {STRAND_VALUE_COPIES} for each byte of their loop parameter values, {} bytes together, they are charged {charge} bytes, more than the expression memory limit of {limit} bytes (RFC 0013 §Limits item 6).",
                strand_charge(1, 2, 0),
                2 * string,
            ),
        )])
    );
    assert!(matches!(
        fixture(&range, "STRING", limit + 1).job().loops[0].binding,
        LoopBinding::Bound(_)
    ));
}

/// So that every strand may hold RFC 0013 §Limits item 4's 1 MiB floor
/// within `max_loop_memory_bytes`, strand enumeration refuses more strands
/// than fit it at the floor: 12 copies of 1 MiB and 88 bytes for each of the
/// loop's values (one output here, 1,048,664 bytes) held for the running
/// strand, and 3 for each strand's start values and 6 for its outputs once
/// it ends.
#[test]
fn the_strand_limit_keeps_the_loop_memory_floor_for_every_strand() {
    const FLOOR: usize = 1_048_576 + 88;
    const OUTPUT: &str = "  outputVariables: [{name: O, type: INT, collect: LAST, value: \"1\"}]\n";
    let at_floor = |strands: usize| 12 * FLOOR + strands * 9 * FLOOR;
    let fixture = |strands: u32| {
        Fixture::with_limits(
            &template(
                "",
                &strand_loop(&t_space(&format!("\"1-{strands}\"")), UNTIL, "", OUTPUT),
            ),
            &[],
            CallerLimits {
                max_loop_memory_bytes: Some(at_floor(3)),
                ..Default::default()
            },
        )
    };
    assert!(matches!(
        fixture(3).job().loops[0].binding,
        LoopBinding::Bound(_)
    ));
    assert_eq!(
        fixture(4).create().unwrap_err().to_string(),
        expected(&[(
            "steps[0] -> parameterSpace",
            &format!(
                "Loop 'L' has 4 strands, over this implementation's limit on strands: for every strand to hold RFC 0013 §Limits item 4's 1 MiB of loop values, at most 3 fit its loop memory limit of {} bytes, which the caller's max_loop_memory_bytes sets (RFC 0013 §Limits item 6).",
                at_floor(3)
            ),
        )])
    );
    // One byte less fits one strand fewer.
    let fx = Fixture::with_limits(
        &template("", &strand_loop(&t_space("\"1-3\""), UNTIL, "", OUTPUT)),
        &[],
        CallerLimits {
            max_loop_memory_bytes: Some(at_floor(3) - 1),
            ..Default::default()
        },
    );
    assert!(fx
        .create()
        .unwrap_err()
        .to_string()
        .contains("Loop 'L' has 3 strands, over this implementation's limit on strands: for every strand to hold RFC 0013 §Limits item 4's 1 MiB of loop values, at most 2 fit"));
    // A loop with no loop variables or outputs holds no loop values, so the
    // floor caps nothing.
    let fx = Fixture::with_limits(
        &template("", &strand_loop(&t_space("\"1-4\""), UNTIL, "", "")),
        &[],
        CallerLimits {
            max_loop_memory_bytes: Some(at_floor(3)),
            ..Default::default()
        },
    );
    assert!(matches!(fx.job().loops[0].binding, LoopBinding::Bound(_)));
}

/// At binding each strand's `initial` values are counted with the start
/// values of the strands before it, so a third strand that would fit alone
/// is refused once two strands' start values are held.
#[test]
fn binding_counts_the_earlier_strands_start_values() {
    let fixture = |strands: u32, limit: usize| {
        Fixture::with_limits(
            &template(
                "",
                &strand_loop(
                    &t_space(&format!("\"1-{strands}\"")),
                    &format!("    variables: [{{name: V, type: INT, initial: \"{{{{Loop.Param.T}}}}\", next: \"{{{{Loop.V}}}}\"}}]\n{UNTIL}"),
                    "",
                    "",
                ),
            ),
            &[],
            CallerLimits {
                max_loop_memory_bytes: Some(limit),
                ..Default::default()
            },
        )
    };
    // The smallest limit the loop is created within.
    let needs = |strands: u32| {
        let (mut lo, mut hi) = (0usize, 1 << 20);
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if fixture(strands, mid).create().is_ok() {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    };
    let (two, three) = (needs(2), needs(3));
    // Each earlier strand's `INT` start value is 3 copies of a 64-byte slot.
    assert_eq!(three - two, 3 * 64);
    assert_eq!(
        fixture(3, three - 1).create().unwrap_err().to_string(),
        expected(&[(
            "steps[0]",
            &format!(
                "Loop 'L': its loop variable and loop output values take {three} bytes of memory, counting each copy this implementation holds, over its limit of {} bytes.",
                three - 1
            ),
        )])
    );
}

/// Every strand's loop parameter values are counted at their size, once
/// for each strand that has them.
#[test]
fn strand_parameter_value_bytes_count_each_strands_values() {
    let fx = Fixture::new(&template(
        "",
        &strand_loop(
            "{taskParameterDefinitions: [{name: A, type: INT, range: [1, 2, 3]}, {name: S, type: STRING, range: [xyz]}]}",
            "    until: \"true\"\n    maxIterations: 5\n",
            "",
            "",
        ),
    ), &[]);
    let job = fx.job();
    let space = job.loops[0].strands_known().flatten().unwrap();
    let each = ExprValue::Int(1).memory_size() + ExprValue::String("xyz".into()).memory_size();
    assert_eq!(
        openjd_model::job::strand_parameter_value_bytes(space).unwrap(),
        3 * each as u128
    );
}

/// Each strand's start group is evaluated at binding; an error in one
/// strand's `initial` names the strand and fails Job creation.
#[test]
fn an_initial_error_names_the_strand() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 0]"),
                "    variables: [{name: V, type: INT, minValue: 1, initial: \"{{Loop.Param.T}}\", next: \"{{Loop.V}}\"}]\n    until: \"true\"\n    maxIterations: 5\n",
                "",
                "",
            ),
        ),
        &[],
    );
    assert_eq!(
        fx.create().unwrap_err().to_string(),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'V': value 0 is less than minimum 1 (strand [T=0])\n  {{Loop.Param.T}}",
        )])
    );
}

// ── Running strands ──────────────────────────────────────────────

/// Run every strand of bound loop `L` (entry 0 of `fx`'s Job) to its end, the
/// zero-iteration strands first and then the others in parameter-space
/// order, with `task` giving body Step `W`'s one Task's outputs for the
/// strand's `Loop.Param.T` and iteration; returns the loop's outputs and the
/// instance names in run order, or the first error.
fn run_strands(
    fx: &Fixture,
    job: &Job,
    task: impl Fn(i64, u32) -> TaskOutputs,
) -> Result<(IndexMap<String, ExprValue>, Vec<String>), String> {
    let LoopBinding::Bound(b) = &job.loops[0].binding else {
        panic!("{:?}", job.loops[0].binding);
    };
    let mut results = loop_strand_results(job, 0).unwrap();
    let mut names = Vec::new();
    let (zero, other): (Vec<usize>, Vec<usize>) =
        (0..b.strand_count()).partition(|&s| !b.strands()[s].has_iterations());
    for s in zero {
        let r = end_without_iterations(&fx.jt, job, 0, s).map_err(|e| e.to_string())?;
        end_strand(&fx.ctx, job, 0, &mut results, s, r).map_err(|e| e.to_string())?;
    }
    for s in other {
        let t = match b.strand_parameters(s).unwrap()["T"].value {
            ExprValue::Int(t) => t,
            ref v => panic!("{v:?}"),
        };
        let mut progress = LoopProgress::for_strand(&job.loops[0], s, Some(&results)).unwrap();
        let result = loop {
            let it = start_iteration(
                &fx.jt,
                &fx.params,
                &fx.ctx,
                job,
                0,
                &progress,
                &StepInputs::new(),
                0,
            )
            .map_err(|e| e.to_string())?;
            names.push(it.instance_name(0).unwrap());
            assert!(it.steps[0].binding.is_bound());
            let mut inputs = StepInputs::new();
            inputs
                .add_producer(
                    &it.steps[0],
                    ProducerState::Succeeded {
                        task_outputs: &[task(t, it.index)],
                    },
                )
                .unwrap();
            match evaluate_iteration_boundary(
                &fx.jt, &fx.params, &fx.ctx, job, 0, &progress, &inputs,
            )
            .map_err(|e| e.to_string())?
            {
                BoundaryOutcome::Continue(next) => progress = next,
                BoundaryOutcome::Succeeded(r) => break r,
            }
        };
        end_strand(&fx.ctx, job, 0, &mut results, s, result).map_err(|e| e.to_string())?;
    }
    let outputs = collect_loop_outputs(job, 0, results).map_err(|e| e.to_string())?;
    Ok((outputs, names))
}

fn x(value: i64) -> TaskOutputs {
    outputs(&[("X", ExprValue::Int(value))])
}

/// Each strand has its own iterations and `until`; the outputs are lists
/// over the strands in parameter-space order, an `APPEND` one ragged; and
/// instances are named by their strand.
#[test]
fn strands_run_independently_and_outputs_are_lists_over_them() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 3, 2]"),
                UNTIL,
                "",
                "  outputVariables:\n    - {name: Last, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}\n    - {name: H, type: \"LIST[INT]\", collect: APPEND, value: \"{{Steps.W.Output.X}}\"}\n",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let (outs, names) = run_strands(&fx, &job, |t, n| x(t * 10 + i64::from(n))).unwrap();
    assert_eq!(outs["Last"], ints(&[0, 2, 1]));
    assert_eq!(outs["H"], list_of_ints(&[&[10], &[30, 31, 32], &[20, 21]]));
    assert_eq!(
        names,
        [
            "L[T=1][0].W",
            "L[T=3][0].W",
            "L[T=3][1].W",
            "L[T=3][2].W",
            "L[T=2][0].W",
            "L[T=2][1].W"
        ]
    );
    // The loop's consumers read them, with its TaskParam.
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer(
            &job.loops[0],
            LoopProducerState::Succeeded { outputs: &outs },
        )
        .unwrap();
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), Some(&ints(&[1, 3, 2])));
    assert_eq!(inputs.get("Steps.L.Output.Last"), Some(&ints(&[0, 2, 1])));
}

/// A strand of a `while` loop whose first `while` is false has zero
/// iterations and contributes `[]`; its `minLength` is checked then, and a
/// violation names the strand.
#[test]
fn a_zero_iteration_strand_checks_its_min_length() {
    let loop_with = |min: &str| {
        Fixture::new(
            &template(
                "",
                &strand_loop(
                    &t_space("[2, 0]"),
                    "    while: \"Loop.Iteration < Loop.Param.T\"\n    maxIterations: 5\n",
                    "",
                    &format!("  outputVariables:\n    - {{name: H, type: \"LIST[INT]\", collect: APPEND,{min} value: \"{{{{Loop.Iteration}}}}\"}}\n"),
                ),
            ),
            &[],
        )
    };
    let fx = loop_with("");
    let job = fx.job();
    let (outs, names) = run_strands(&fx, &job, |t, _| x(t)).unwrap();
    assert_eq!(outs["H"], list_of_ints(&[&[0, 1], &[]]));
    assert_eq!(names, ["L[T=2][0].W", "L[T=2][1].W"]);
    let fx = loop_with(" minLength: 1,");
    let job = fx.job();
    assert_eq!(
        run_strands(&fx, &job, |t, _| x(t)).unwrap_err(),
        format!(
            "Loop 'L' strand [T=0] failed after zero iterations, in the minLength of loop output 'H':\n{}",
            expected(&[(
                "steps[0] -> outputVariables[0] -> minLength",
                "Loop output 'H': list length 0 is less than minimum 1 (strand [T=0])",
            )])
        )
    );
}

/// `maxIterations` bounds each strand, and a boundary error names the
/// strand.
#[test]
fn max_iterations_bounds_each_strand() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 9]"),
                "    until: \"Loop.Iteration + 1 >= Loop.Param.T\"\n    maxIterations: 3\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    assert_eq!(
        run_strands(&fx, &job, |t, _| x(t)).unwrap_err(),
        format!(
            "Loop 'L' strand [T=9] failed at the boundary of iteration 2, in maxIterations:\n{}",
            expected(&[(
                "steps[0] -> loop -> maxIterations",
                "Loop 'L' strand [T=9] has run maxIterations (3) iterations without ending, so it fails.",
            )])
        )
    );
}

/// A loop with zero strands has `[]` for every output and for `TaskParam`,
/// and checks no `minLength`.
#[test]
fn zero_strands_give_empty_lists() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                "{taskParameterDefinitions: [{name: T, type: INT, range: \"{{[i for i in range(0)]}}\"}]}",
                UNTIL,
                "",
                "  outputVariables:\n    - {name: H, type: \"LIST[INT]\", collect: APPEND, minLength: 1, value: \"{{Loop.Iteration}}\"}\n    - {name: Last, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}\n",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let (outs, names) = run_strands(&fx, &job, |t, _| x(t)).unwrap();
    assert!(names.is_empty());
    assert_eq!(
        outs["H"],
        ExprValue::make_list(Vec::new(), ExprType::list(ExprType::INT).unwrap()).unwrap()
    );
    assert_eq!(outs["Last"], ints(&[]));
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer(
            &job.loops[0],
            LoopProducerState::Succeeded { outputs: &outs },
        )
        .unwrap();
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), Some(&ints(&[])));
}

/// A body Step instance reads its strand's `Loop.Param.*`, in its fields
/// evaluated at iteration start and in its `resolved_symtab`; a `PATH`
/// parameter is stored as `RawLoop.Param.<N>` and recorded as a path input.
#[test]
fn a_body_step_reads_its_strands_parameters() {
    let fx = Fixture::new(
        &template(
            "",
            "- name: L
  parameterSpace: {taskParameterDefinitions: [{name: T, type: INT, range: [2, 5]}, {name: F, type: PATH, range: [/s/a, /s/b]}], combination: \"(T, F)\"}
  loop:
    until: \"true\"
    maxIterations: 5
    steps:
      - name: W
        parameterSpace: {taskParameterDefinitions: [{name: K, type: INT, range: \"{{range(Loop.Param.T)}}\"}]}
        script: {actions: {onRun: {command: echo, args: [\"{{Loop.Param.T}}\", \"{{Loop.Param.F}}\"]}}}
",
        ),
        &[],
    );
    let job = fx.job();
    let results = loop_strand_results(&job, 0).unwrap();
    let progress = LoopProgress::for_strand(&job.loops[0], 1, Some(&results)).unwrap();
    assert_eq!(progress.other_strands_bytes, results.held_bytes());
    let it = start_iteration(
        &fx.jt,
        &fx.params,
        &fx.ctx,
        &job,
        0,
        &progress,
        &StepInputs::new(),
        0,
    )
    .unwrap();
    assert_eq!(it.strand, 1);
    assert_eq!(it.strand_label.as_deref(), Some("T=5, F=/s/b"));
    assert_eq!(it.instance_name(0).as_deref(), Some("L[T=5, F=/s/b][0].W"));
    let w = &it.steps[0];
    assert_eq!(w.tasks_known(), Some(5));
    let attached = attach_step_inputs(w, &StepInputs::new()).unwrap();
    let symtab = attached
        .resolved_symtab
        .as_ref()
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(symtab.get_value("Loop.Param.T"), Some(&ExprValue::Int(5)));
    assert_eq!(
        symtab.get_value("RawLoop.Param.F"),
        Some(&ExprValue::String("/s/b".to_string()))
    );
    assert_eq!(
        w.path_inputs
            .iter()
            .map(|p| (p.symbol.as_str(), p.ty.to_string()))
            .collect::<Vec<_>>(),
        [("RawLoop.Param.F", "path".to_string())]
    );
}

/// The per-strand value limit (RFC 0013 §Limits item 4) counts each
/// strand's own values: two strands each at the limit fit, and a message
/// over it names the strand.
#[test]
fn the_value_limit_is_per_strand() {
    let limits = |max: usize| CallerLimits {
        max_loop_value_bytes: Some(max),
        ..Default::default()
    };
    let fixture = |max: usize| {
        Fixture::with_limits(
            &template(
                "",
                &strand_loop(
                    &t_space("[1, 22]"),
                    "    variables: [{name: V, type: STRING, initial: \"{{'x' * Loop.Param.T}}\", next: \"{{Loop.V}}\"}]\n    until: \"true\"\n    maxIterations: 5\n",
                    "",
                    "",
                ),
            ),
            &[],
            limits(max),
        )
    };
    // The longer strand's value is `"xx...x"`, 24 bytes as JSON.
    assert!(matches!(
        fixture(24).job().loops[0].binding,
        LoopBinding::Bound(_)
    ));
    assert_eq!(
        fixture(23).create().unwrap_err().to_string(),
        expected(&[(
            "steps[0]",
            "Loop 'L' strand [T=22]: the strand's loop variable and loop output values total 24 bytes, over the limit of 23 bytes.",
        )])
    );
}

/// `end_strand` and `collect_loop_outputs` refuse a caller's mistakes, and
/// `end_strand` counts what the ended strands hold against
/// `max_loop_memory_bytes`.
#[test]
fn strand_results_refuse_caller_errors_and_count_memory() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 2]"),
                UNTIL,
                "",
                "  outputVariables: [{name: Last, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let result = |last: i64| LoopResult {
        iterations: 1,
        ended_by: LoopEnd::Until,
        outputs: [("Last".to_string(), ExprValue::Int(last))]
            .into_iter()
            .collect(),
    };
    let mut results: LoopStrandResults = loop_strand_results(&job, 0).unwrap();
    assert_eq!((results.strand_count(), results.ended()), (2, 0));
    let refused = |e: openjd_model::job::LoopError| {
        assert!(e.is_caller_error(), "{e}");
        e.errors[0].to_string()
    };
    assert_eq!(
        refused(end_strand(&fx.ctx, &job, 0, &mut results, 2, result(0)).unwrap_err()),
        "Compatibility error: loop 'L' has no strand 2."
    );
    end_strand(&fx.ctx, &job, 0, &mut results, 1, result(5)).unwrap();
    assert!(results.is_ended(1) && !results.is_ended(0));
    assert_eq!(
        refused(end_strand(&fx.ctx, &job, 0, &mut results, 1, result(5)).unwrap_err()),
        "Compatibility error: strand 1 of loop 'L' has already ended."
    );
    let mut wrong = result(1);
    wrong.outputs.clear();
    assert_eq!(
        refused(end_strand(&fx.ctx, &job, 0, &mut results, 0, wrong).unwrap_err()),
        "Compatibility error: the result of strand 0 of loop 'L' does not have exactly the loop's outputs."
    );
    assert_eq!(
        refused(collect_loop_outputs(&job, 0, results.clone()).unwrap_err()),
        "Compatibility error: strand 0 of loop 'L' has not ended."
    );
    end_strand(&fx.ctx, &job, 0, &mut results, 0, result(4)).unwrap();
    assert_eq!(
        collect_loop_outputs(&job, 0, results).unwrap()["Last"],
        ints(&[4, 5])
    );
    // With a memory limit only the start values fit, the first ended
    // strand's outputs fail the loop.
    let empty = loop_strand_results(&job, 0).unwrap();
    let fx = Fixture::with_limits(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 2]"),
                UNTIL,
                "",
                "  outputVariables: [{name: Last, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
            ),
        ),
        &[],
        CallerLimits {
            max_loop_memory_bytes: Some(empty.held_bytes() + 10),
            ..Default::default()
        },
    );
    let job = fx.job();
    let mut results = loop_strand_results(&job, 0).unwrap();
    let e = end_strand(&fx.ctx, &job, 0, &mut results, 1, result(5)).unwrap_err();
    assert!(!e.is_caller_error());
    assert_eq!(e.field, LoopErrorField::ValueSize);
    assert_eq!(e.strand.as_deref(), Some("T=2"));
    assert_eq!(results.ended(), 0);
}

/// A job output reads a loop's `TaskParam` once its strands are known,
/// before the loop runs.
#[test]
fn a_job_output_reads_the_loop_task_param_at_job_creation() {
    let fx = Fixture::new(
        &template(
            "jobOutputDefinitions:\n  - {name: Count, type: INT, value: \"{{len(Steps.L.TaskParam.T)}}\"}\n",
            &strand_loop(&t_space("[4, 5, 6]"), UNTIL, "", ""),
        ),
        &[],
    );
    let job = fx.job();
    let output = &job.outputs.as_ref().unwrap()[0];
    assert_eq!(
        output.evaluated,
        Some(openjd_model::job::JobOutputValue::Value(ExprValue::Int(3)))
    );
    let _ = evaluate_job_output;
}

/// A consumer whose range reads the loop's `TaskParam` has its Tasks known
/// at Job creation.
#[test]
fn a_consumer_binds_from_the_loop_task_param_at_job_creation() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "{}- name: C
  dependencies: [{{dependsOn: L}}]
  parameterSpace: {{taskParameterDefinitions: [{{name: K, type: INT, range: \"{{{{Steps.L.TaskParam.T}}}}\"}}]}}
  {SCRIPT}
",
                strand_loop(&t_space("[4, 5, 6]"), UNTIL, "", "")
            ),
        ),
        &[],
    );
    let job = fx.job();
    assert_eq!(step(&job, "C").tasks_known(), Some(3));
    assert!(!matches!(step(&job, "C").binding, StepBinding::Skipped));
}

/// `add_loop_producer_within` refuses a loop's `TaskParam` lists that would
/// take a `StepInputs` over the expression memory limit, counting the lists
/// other producers hold but not the loop's own earlier entry: the symbols
/// are then concrete, with no value, and reading one fails.
#[test]
fn a_loops_task_param_lists_are_bounded_by_the_memory_limit() {
    let fx = Fixture::new(
        &template("", &strand_loop(&t_space("[1, 2, 3]"), UNTIL, "", "")),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    // 64 bytes for the list and 8 for each of 3 INT values.
    let needed = 64 + 3 * 8;
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer_within(l, LoopProducerState::StrandsKnown, Some(needed))
        .unwrap();
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), Some(&ints(&[1, 2, 3])));
    // Added again within the same limit: its own entry is not counted.
    inputs
        .add_loop_producer_within(l, LoopProducerState::StrandsKnown, Some(needed))
        .unwrap();
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), Some(&ints(&[1, 2, 3])));
    // One byte less: refused.
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer_within(l, LoopProducerState::StrandsKnown, Some(needed - 1))
        .unwrap();
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), None);
    assert!(inputs.is_concrete("Steps.L.TaskParam.T"));
    assert_eq!(
        inputs.refusal("Steps.L.TaskParam.T"),
        Some(
            "loop 'L' has 3 strands, so its Steps.L.TaskParam lists need more than the expression memory limit of 87 bytes together; they are not built, and no expression can read them."
        )
    );
    // With another producer's lists held, refused for the total.
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: A\n  parameterSpace: {{taskParameterDefinitions: [{{name: K, type: INT, range: [1]}}]}}\n  {SCRIPT}\n{}",
                strand_loop(&t_space("[1, 2, 3]"), UNTIL, "", "")
            ),
        ),
        &[],
    );
    let job = fx.job();
    let mut inputs = StepInputs::new();
    inputs
        .add_tasks_known_within(step(&job, "A"), Some(needed))
        .unwrap();
    inputs
        .add_loop_producer_within(&job.loops[0], LoopProducerState::StrandsKnown, Some(needed))
        .unwrap();
    assert_eq!(
        inputs.refusal("Steps.L.TaskParam.T"),
        Some(
            "loop 'L' has 3 strands, so its Steps.L.TaskParam lists need 88 bytes together, and with the 72 bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of 88 bytes; they are not built, and no expression can read them."
        )
    );
}

/// `LoopStrandResults::held_bytes` counts every strand's start values as
/// `max_loop_memory_bytes` counts a strand that is not running (3 copies of
/// a 64-byte slot for an `INT`), and a strand's progress carries it.
#[test]
fn strand_results_count_every_strands_start_values() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 2, 3]"),
                &format!("    variables: [{{name: V, type: INT, initial: \"{{{{Loop.Param.T}}}}\", next: \"{{{{Loop.V}}}}\"}}]\n{UNTIL}"),
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let results = loop_strand_results(&job, 0).unwrap();
    assert_eq!(results.held_bytes(), 3 * 3 * 64);
    let progress = LoopProgress::for_strand(&job.loops[0], 2, Some(&results)).unwrap();
    assert_eq!(progress.other_strands_bytes, 3 * 3 * 64);
    assert_eq!(progress.values["V"], ExprValue::Int(3));
    assert_eq!(
        LoopProgress::new(&job.loops[0])
            .unwrap()
            .other_strands_bytes,
        0
    );
    assert!(LoopProgress::for_strand(&job.loops[0], 3, Some(&results)).is_none());
}

/// A consumer of a loop's `TaskParam` whose strands are not known at Job
/// creation waits for them, and one that reads only its outputs gets no
/// `TaskParam` lists built.
#[test]
fn a_consumer_waits_for_a_loops_strands() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: P
  outputVariables: [{{name: Num, type: INT}}]
  {SCRIPT}
{}- name: C
  dependencies: [{{dependsOn: L}}]
  parameterSpace: {{taskParameterDefinitions: [{{name: K, type: INT, range: \"{{{{Steps.L.TaskParam.T}}}}\"}}]}}
  {SCRIPT}
",
                strand_loop(
                    "{taskParameterDefinitions: [{name: T, type: INT, range: \"{{range(Steps.P.Output.Num)}}\"}]}",
                    UNTIL,
                    "",
                    "  dependencies: [{dependsOn: P}]\n",
                )
            ),
        ),
        &[],
    );
    let job = fx.job();
    assert_eq!(step(&job, "C").tasks_known(), None);
    assert_eq!(step(&job, "C").input_producers(), ["L"]);
}

/// `add_loop_producer` takes a loop with a parameterSpace's outputs only as
/// lists with one value per strand, under `Succeeded` and `Given` alike,
/// and never `null`, as `add_producer` takes a Step's only one per Task.
#[test]
fn a_strand_loops_outputs_are_one_value_per_strand() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 2, 3]"),
                UNTIL,
                "",
                "  outputVariables: [{name: O, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    let given = |v: ExprValue| -> IndexMap<String, ExprValue> {
        [("O".to_string(), v)].into_iter().collect()
    };
    let refused = |state: LoopProducerState<'_>| {
        StepInputs::new()
            .add_loop_producer(l, state)
            .unwrap_err()
            .to_string()
    };
    for o in [given(ints(&[5])), given(ints(&[1, 2, 3, 4]))] {
        let message = match o["O"].list_len().unwrap() {
            1 => "Compatibility error: loop 'L' has 3 strands, but output 'O' was given 1 value."
                .to_string(),
            n => format!(
                "Compatibility error: loop 'L' has 3 strands, but output 'O' was given {n} values."
            ),
        };
        assert_eq!(
            refused(LoopProducerState::Succeeded { outputs: &o }),
            message
        );
        assert_eq!(refused(LoopProducerState::Given { outputs: &o }), message);
    }
    let null = given(ExprValue::Null);
    let message = "Compatibility error: loop 'L': output 'O' is null; a loop with a parameterSpace has a list over its strands for each output.";
    assert_eq!(
        refused(LoopProducerState::Succeeded { outputs: &null }),
        message
    );
    assert_eq!(
        refused(LoopProducerState::Given { outputs: &null }),
        message
    );
    let ok = given(ints(&[7, 8, 9]));
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer(l, LoopProducerState::Given { outputs: &ok })
        .unwrap();
    assert_eq!(inputs.get("Steps.L.Output.O"), Some(&ints(&[7, 8, 9])));
    // One strand, and one value, are singular.
    let one = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1]"),
                UNTIL,
                "",
                "  outputVariables: [{name: O, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
            ),
        ),
        &[],
    );
    let one_job = one.job();
    let two = given(ints(&[1, 2]));
    assert_eq!(
        StepInputs::new()
            .add_loop_producer(
                &one_job.loops[0],
                LoopProducerState::Given { outputs: &two }
            )
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L' has 1 strand, but output 'O' was given 2 values."
    );
}

/// `add_loop_outputs` adds a strand loop's outputs without its `TaskParam`
/// lists, checked as `add_loop_producer` checks them, and keeps the lists
/// already built; lists built later keep the outputs.
#[test]
fn loop_outputs_are_added_without_the_task_param_lists() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 2, 3]"),
                UNTIL,
                "",
                "  outputVariables: [{name: O, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    let o: IndexMap<String, ExprValue> =
        [("O".to_string(), ints(&[7, 8, 9]))].into_iter().collect();
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_outputs(l, LoopProducerState::Succeeded { outputs: &o })
        .unwrap();
    assert_eq!(inputs.get("Steps.L.Output.O"), Some(&ints(&[7, 8, 9])));
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), None);
    assert!(!inputs.is_concrete("Steps.L.TaskParam.T"));
    inputs
        .add_loop_producer(l, LoopProducerState::StrandsKnown)
        .unwrap();
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), Some(&ints(&[1, 2, 3])));
    assert_eq!(inputs.get("Steps.L.Output.O"), Some(&ints(&[7, 8, 9])));
    // Outputs added after the lists keep them.
    let later: IndexMap<String, ExprValue> =
        [("O".to_string(), ints(&[4, 5, 6]))].into_iter().collect();
    inputs
        .add_loop_outputs(l, LoopProducerState::Given { outputs: &later })
        .unwrap();
    assert_eq!(inputs.get("Steps.L.TaskParam.T"), Some(&ints(&[1, 2, 3])));
    assert_eq!(inputs.get("Steps.L.Output.O"), Some(&ints(&[4, 5, 6])));
    // A clone shares the values rather than copying them, and is equal.
    let copy = inputs.clone();
    assert!(std::ptr::eq(
        copy.get("Steps.L.TaskParam.T").unwrap(),
        inputs.get("Steps.L.TaskParam.T").unwrap()
    ));
    // The state and the outputs are checked as for the whole entry.
    let short: IndexMap<String, ExprValue> = [("O".to_string(), ints(&[1]))].into_iter().collect();
    assert_eq!(
        StepInputs::new()
            .add_loop_outputs(l, LoopProducerState::Succeeded { outputs: &short })
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L' has 3 strands, but output 'O' was given 1 value."
    );
    assert_eq!(
        StepInputs::new()
            .add_loop_outputs(l, LoopProducerState::StrandsKnown)
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L': only a loop that succeeded or was given outputs can have its outputs added alone."
    );
}

/// `add_loop_outputs` keeps what `add_loop_producer_within` decided about
/// the `TaskParam` lists: a refusal stays a refusal, and lists it built
/// still count toward the bytes a later producer's lists are checked with.
#[test]
fn loop_outputs_keep_the_task_param_lists_refusal_and_bytes() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "{}- name: P\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: [1, 2]}}]}}\n  {SCRIPT}\n",
                strand_loop(
                    &t_space("[1, 2, 3]"),
                    UNTIL,
                    "",
                    "  outputVariables: [{name: O, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
                )
            ),
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    let p = step(&job, "P");
    let o: IndexMap<String, ExprValue> =
        [("O".to_string(), ints(&[7, 8, 9]))].into_iter().collect();
    // A refusal is kept.
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer_within(l, LoopProducerState::StrandsKnown, Some(1))
        .unwrap();
    let refusal = inputs.refusal("Steps.L.TaskParam.T").map(str::to_string);
    assert!(refusal.is_some());
    inputs
        .add_loop_outputs(l, LoopProducerState::Succeeded { outputs: &o })
        .unwrap();
    assert_eq!(
        inputs.refusal("Steps.L.TaskParam.T").map(str::to_string),
        refusal
    );
    assert!(inputs.is_concrete("Steps.L.TaskParam.T"));
    assert_eq!(inputs.get("Steps.L.Output.O"), Some(&ints(&[7, 8, 9])));
    // The bytes are kept: the smallest limit each producer's lists fit
    // alone, and P's are refused at their sum less one with L's held.
    let fits = |add: &dyn Fn(&mut StepInputs, usize)| {
        (0..100_000)
            .find(|&limit| {
                let mut inputs = StepInputs::new();
                add(&mut inputs, limit);
                inputs.refusal("Steps.L.TaskParam.T").is_none()
                    && inputs.refusal("Steps.P.TaskParam.I").is_none()
            })
            .unwrap()
    };
    let l_needs = fits(&|i, limit| {
        i.add_loop_producer_within(l, LoopProducerState::StrandsKnown, Some(limit))
            .unwrap()
    });
    let p_needs = fits(&|i, limit| i.add_tasks_known_within(p, Some(limit)).unwrap());
    let limit = l_needs + p_needs - 1;
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer_within(l, LoopProducerState::StrandsKnown, Some(limit))
        .unwrap();
    inputs
        .add_loop_outputs(l, LoopProducerState::Succeeded { outputs: &o })
        .unwrap();
    inputs.add_tasks_known_within(p, Some(limit)).unwrap();
    assert_eq!(
        inputs.refusal("Steps.P.TaskParam.I"),
        Some(format!(
            "Step 'P' has 2 Tasks, so its Steps.P.TaskParam lists need {p_needs} bytes together, and with the {l_needs} bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of {limit} bytes; they are not built, and no expression can read them."
        ).as_str())
    );
}

/// A loop's parameterSpace may read `Step.Name`, the loop's name, as its
/// `enableIf` may (RFC 0013 §`<StepLoop>` item 5).
#[test]
fn a_loop_parameter_space_reads_its_step_name() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                "{taskParameterDefinitions: [{name: S, type: STRING, range: \"{{[Step.Name, Step.Name + 'x']}}\"}]}",
                "    until: \"true\"\n    maxIterations: 2\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let LoopBinding::Bound(b) = &job.loops[0].binding else {
        panic!("{:?}", job.loops[0].binding);
    };
    assert_eq!(
        (0..2)
            .map(|s| openjd_model::job::strand_label(&b.strand_parameters(s).unwrap()))
            .collect::<Vec<_>>(),
        ["S=L", "S=Lx"]
    );
}

/// In a loop without a parameterSpace, `Loop.Param.*` in an `initial` says
/// the loop has no parameterSpace (design note §1.3).
#[test]
fn an_initial_of_a_loop_without_a_parameter_space_reads_no_loop_parameter() {
    assert_errs(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables: [{{name: V, type: INT, initial: \"{{{{Loop.Param.T}}}}\", next: \"1\"}}]
    until: \"true\"
    maxIterations: 2
    steps:
      - name: W
        {SCRIPT}
"
            ),
        ),
        &[(
            "steps[0] -> loop -> variables[0] -> initial",
            "'Loop.Param.T': loop 'L' has no parameterSpace, so it has no loop parameters to read as Loop.Param.* or RawLoop.Param.*.",
        )],
    );
}

/// `end_strand` refuses a result whose outputs are not exactly the loop's,
/// by name as well as by number, and counts the strands that ended.
#[test]
fn end_strand_refuses_outputs_that_are_not_the_loops() {
    let fx = Fixture::new(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 2]"),
                UNTIL,
                "",
                "  outputVariables: [{name: Last, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let result = |pairs: &[(&str, i64)]| LoopResult {
        iterations: 1,
        ended_by: LoopEnd::Until,
        outputs: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), ExprValue::Int(*v)))
            .collect(),
    };
    let mut results = loop_strand_results(&job, 0).unwrap();
    let message = "Compatibility error: the result of strand 0 of loop 'L' does not have exactly the loop's outputs.";
    for wrong in [
        result(&[("Other", 1)]),
        result(&[("Last", 1), ("Other", 2)]),
    ] {
        let e = end_strand(&fx.ctx, &job, 0, &mut results, 0, wrong).unwrap_err();
        assert_eq!(e.errors[0].to_string(), message);
    }
    assert_eq!(results.ended(), 0);
    end_strand(&fx.ctx, &job, 0, &mut results, 0, result(&[("Last", 1)])).unwrap();
    assert_eq!(results.ended(), 1);
    end_strand(&fx.ctx, &job, 0, &mut results, 1, result(&[("Last", 2)])).unwrap();
    assert_eq!(results.ended(), 2);
}

/// `end_strand` adds each ended strand's outputs to what
/// `max_loop_memory_bytes` counts, so the outputs of strands that ended
/// earlier count toward a later one's check (an ended strand's `INT`
/// output is 6 copies of a 64-byte slot).
#[test]
fn ended_strands_outputs_count_toward_the_memory_limit() {
    let one_output = 6 * 64;
    let fx = Fixture::with_limits(
        &template(
            "",
            &strand_loop(
                &t_space("[1, 2]"),
                UNTIL,
                "",
                "  outputVariables: [{name: Last, type: INT, collect: LAST, value: \"{{Loop.Iteration}}\"}]\n",
            ),
        ),
        &[],
        CallerLimits {
            max_loop_memory_bytes: Some(one_output + 10),
            ..Default::default()
        },
    );
    let job = fx.job();
    let result = |last: i64| LoopResult {
        iterations: 1,
        ended_by: LoopEnd::Until,
        outputs: [("Last".to_string(), ExprValue::Int(last))]
            .into_iter()
            .collect(),
    };
    let mut results = loop_strand_results(&job, 0).unwrap();
    assert_eq!(results.held_bytes(), 0);
    end_strand(&fx.ctx, &job, 0, &mut results, 0, result(1)).unwrap();
    assert_eq!(results.held_bytes(), one_output);
    let e = end_strand(&fx.ctx, &job, 0, &mut results, 1, result(2)).unwrap_err();
    assert!(!e.is_caller_error());
    assert_eq!(
        e.to_string(),
        format!(
            "Loop 'L' strand [T=2] failed at the boundary of iteration 0, in the size of its values:\n{}",
            expected(&[(
                "steps[0]",
                &format!("Loop 'L': its loop variable and loop output values take {} bytes of memory, counting each copy this implementation holds, over its limit of {} bytes.", 2 * one_output, one_output + 10),
            )])
        )
    );
    assert_eq!((results.ended(), results.held_bytes()), (1, one_output));
}
