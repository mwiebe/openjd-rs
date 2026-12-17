// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Running loops (`CONTROL_FLOW`, RFC 0013 §Running a loop): loop binding in
//! `create_job` and `advance_loop_binding`, iterations, and the iteration
//! boundary.
//!
//! The `conformance_*` tests mirror the `jobs/3.8.5--*` conformance tests of
//! openjd-specifications, with a [`run_loop`] driver in place of the CLI:
//! Task outputs come from a closure instead of a script.

use indexmap::IndexMap;
use openjd_expr::path_mapping::PathFormat;
use openjd_expr::{ExprType, ExprValue};
use openjd_model::job::PathInput;
use openjd_model::job::{
    BindingError, BindingSubject, BoundaryOutcome, Job, LoopBinding, LoopCondition, LoopEnd,
    LoopExpression, LoopProducerState, LoopProgress, LoopResult, MaterializationGroup,
    ProducerState, StepBinding, StepInputs,
};
use openjd_model::outputs::TaskOutputs;
use openjd_model::step_dependency_graph::{StepDependencyGraph, StepNodeKind};
use openjd_model::{
    advance_body_step_binding, advance_loop_binding, advance_step_binding, attach_step_inputs,
    end_without_iterations, evaluate_iteration_boundary, evaluate_job_output, start_iteration,
    CallerLimits, StepParameterSpaceIterator,
};

use super::control_flow_binding_support::{
    decode_err, expected, header, index, outputs, step, Fixture,
};

const SCRIPT: &str = "script:\n        actions:\n          onRun:\n            command: echo";

/// A template with `EXPR` and `CONTROL_FLOW` and these `steps` (and any
/// other top-level text before them in `extra`).
fn template(extra: &str, steps: &str) -> String {
    format!(
        "{}{extra}steps:\n{steps}",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
    )
}

/// A body Step `name` (indented for a loop body) with `rest` after its
/// script: `rest` is more `<StepTemplate>` lines at the same indentation.
fn body_step(name: &str, rest: &str) -> String {
    format!("    - name: {name}\n      {SCRIPT}\n{rest}")
}

fn ints(v: &[i64]) -> ExprValue {
    ExprValue::make_list(
        v.iter().map(|i| ExprValue::Int(*i)).collect(),
        ExprType::INT,
    )
    .unwrap()
}

// ── A loop driver ─────────────────────────────────────────────────

/// One Task of a body Step instance, given to the driver's closure.
struct TaskCall<'a> {
    /// `<Loop>[<N>].<Step>`.
    instance: String,
    /// The body Step's name.
    step: &'a str,
    iteration: u32,
    /// `Loop.*` for the iteration.
    values: &'a IndexMap<String, ExprValue>,
    /// The Task's parameter values, by name.
    params: IndexMap<String, ExprValue>,
    /// The instance's `resolved_symtab` after `attach_step_inputs`.
    symtab: openjd_expr::symbol_table::SymbolTable,
}

/// How a driven loop ended.
#[derive(Debug)]
enum Outcome {
    Succeeded(LoopResult),
    /// `start_iteration` or `advance_body_step_binding` failed.
    InstanceFailed(String),
    /// A body Task failed (the closure returned `Err`).
    TaskFailed(String),
    /// The iteration boundary or `end_without_iterations` failed.
    LoopFailed(String),
}

/// One iteration a driven loop started: its index, its `Loop.*` values, and
/// each instance's name with what happened to it (`ran N` Tasks, `skipped`).
type IterationRecord = (u32, IndexMap<String, ExprValue>, Vec<(String, String)>);

/// What a driven loop did.
#[derive(Debug)]
struct LoopRun {
    iterations: Vec<IterationRecord>,
    outcome: Outcome,
}

impl LoopRun {
    fn result(&self) -> &LoopResult {
        match &self.outcome {
            Outcome::Succeeded(r) => r,
            other => panic!("expected the loop to succeed, got {other:?}"),
        }
    }

    fn failure(&self) -> &str {
        match &self.outcome {
            Outcome::Succeeded(r) => panic!("expected the loop to fail, got {r:?}"),
            Outcome::InstanceFailed(m) | Outcome::TaskFailed(m) | Outcome::LoopFailed(m) => m,
        }
    }

    /// `<instance>: <what happened>` for every instance, in run order.
    fn trace(&self) -> Vec<String> {
        self.iterations
            .iter()
            .flat_map(|(_, _, instances)| instances.iter().map(|(n, s)| format!("{n}: {s}")))
            .collect()
    }
}

/// Run bound loop `loop_name` of `job` to its end as a scheduler would, with
/// `deps` holding its dependencies. Each Task of a body Step instance is
/// `task`, whose `Err` fails the Task (and so the loop).
fn run_loop(
    fx: &Fixture,
    job: &Job,
    loop_name: &str,
    deps: &StepInputs,
    mut task: impl FnMut(&TaskCall<'_>) -> Result<TaskOutputs, String>,
) -> LoopRun {
    let li = job.loops.iter().position(|l| l.name == loop_name).unwrap();
    let job_loop = &job.loops[li];
    let mut run = LoopRun {
        iterations: Vec::new(),
        outcome: Outcome::LoopFailed("not run".into()),
    };
    match &job_loop.binding {
        LoopBinding::Bound(b) if !b.strands()[0].has_iterations() => {
            run.outcome = match end_without_iterations(&fx.jt, job, li, 0) {
                Ok(r) => Outcome::Succeeded(r),
                Err(e) => Outcome::LoopFailed(e.to_string()),
            };
            return run;
        }
        LoopBinding::Bound(_) => {}
        other => panic!("loop {loop_name} is not bound: {other:?}"),
    }
    let mut progress = LoopProgress::new(job_loop).unwrap();
    loop {
        let mut it = match start_iteration(&fx.jt, &fx.params, &fx.ctx, job, li, &progress, deps, 0)
        {
            Ok(it) => it,
            Err(e) => {
                run.outcome = Outcome::InstanceFailed(e.to_string());
                return run;
            }
        };
        let n = it.steps.len();
        let mut done = vec![false; n];
        let mut trace = Vec::new();
        let mut inputs = deps.clone();
        while done.iter().any(|d| !d) {
            let mut moved = false;
            for j in 0..n {
                if done[j] {
                    continue;
                }
                let name = it.instance_name(j).unwrap();
                let st = it.steps[j].clone();
                match &st.binding {
                    StepBinding::PendingInputs(_) => {
                        match advance_body_step_binding(
                            &fx.jt, &fx.params, &fx.ctx, job, li, &progress, &it, j, &inputs, 0,
                        ) {
                            Ok(s) => {
                                if s != st {
                                    moved = true;
                                }
                                it.steps[j] = s;
                            }
                            Err(e) => {
                                run.iterations
                                    .push((it.index, progress.values.clone(), trace));
                                run.outcome = Outcome::InstanceFailed(e.to_string());
                                return run;
                            }
                        }
                    }
                    StepBinding::Skipped => {
                        inputs.add_producer(&st, ProducerState::Skipped).unwrap();
                        trace.push((name, "skipped".to_string()));
                        done[j] = true;
                        moved = true;
                    }
                    StepBinding::Bound => {
                        let ready = st.dependencies.iter().flatten().all(|d| {
                            it.steps
                                .iter()
                                .position(|s| s.name == d.depends_on)
                                .is_some_and(|k| done[k])
                        });
                        if !ready {
                            continue;
                        }
                        let attached = attach_step_inputs(&st, &inputs).unwrap();
                        let symtab = attached
                            .resolved_symtab
                            .as_ref()
                            .map(|s| s.to_symtab(PathFormat::Posix).unwrap())
                            .unwrap_or_default();
                        let sets: Vec<IndexMap<String, ExprValue>> = match &st.parameter_space {
                            None => vec![IndexMap::new()],
                            Some(ps) => {
                                StepParameterSpaceIterator::new_with_chunk_override(ps, Some(1))
                                    .unwrap()
                                    .map(|set| {
                                        set.iter()
                                            .map(|(k, v)| (k.clone(), v.value.clone()))
                                            .collect()
                                    })
                                    .collect()
                            }
                        };
                        let mut task_outputs = Vec::new();
                        for params in sets {
                            let call = TaskCall {
                                instance: name.clone(),
                                step: &st.name,
                                iteration: it.index,
                                values: &progress.values,
                                params,
                                symtab: symtab.clone(),
                            };
                            match task(&call) {
                                Ok(o) => task_outputs.push(o),
                                Err(m) => {
                                    trace.push((name.clone(), format!("failed: {m}")));
                                    run.iterations
                                        .push((it.index, progress.values.clone(), trace));
                                    run.outcome = Outcome::TaskFailed(name);
                                    return run;
                                }
                            }
                        }
                        trace.push((name, format!("ran {}", task_outputs.len())));
                        inputs
                            .add_producer(
                                &st,
                                ProducerState::Succeeded {
                                    task_outputs: &task_outputs,
                                },
                            )
                            .unwrap();
                        done[j] = true;
                        moved = true;
                    }
                }
            }
            assert!(moved, "the iteration is stuck: {:?}", it.steps);
        }
        run.iterations
            .push((it.index, progress.values.clone(), trace));
        match evaluate_iteration_boundary(&fx.jt, &fx.params, &fx.ctx, job, li, &progress, &inputs)
        {
            Ok(BoundaryOutcome::Continue(next)) => {
                assert_eq!(next.iteration, progress.iteration + 1);
                progress = next;
            }
            Ok(BoundaryOutcome::Succeeded(r)) => {
                run.outcome = Outcome::Succeeded(r);
                return run;
            }
            Err(e) => {
                run.outcome = Outcome::LoopFailed(e.to_string());
                return run;
            }
        }
    }
}

/// A Task that outputs nothing.
fn nothing(_: &TaskCall<'_>) -> Result<TaskOutputs, String> {
    Ok(TaskOutputs::new())
}

/// The value of `name` in a loop result.
fn out<'a>(r: &'a LoopResult, name: &str) -> &'a ExprValue {
    &r.outputs[name]
}

/// `inputs` with loop `name` of `job` added as succeeded with `r`.
fn with_loop(job: &Job, name: &str, r: &LoopResult) -> StepInputs {
    let mut inputs = StepInputs::new();
    let l = job.loops.iter().find(|l| l.name == name).unwrap();
    inputs
        .add_loop_producer(
            l,
            LoopProducerState::Succeeded {
                outputs: &r.outputs,
            },
        )
        .unwrap();
    inputs
}

/// The iteration indices that ran, one per iteration.
fn iterations(run: &LoopRun) -> Vec<u32> {
    run.iterations.iter().map(|(n, _, _)| *n).collect()
}

/// A loop `L` with `definition` (the lines under `loop:`, before `steps:`),
/// one body Step `W`, and `after` (more `<StepLoop>` lines, such as
/// `outputVariables`), followed by `rest` (more top-level entries).
fn single_loop(definition: &str, after: &str, rest: &str) -> String {
    format!(
        "- name: L\n  loop:\n{definition}    steps:\n{}{after}{rest}",
        body_step("W", "")
    )
}

// ── Conformance: jobs/3.8.5--* ────────────────────────────────────

#[test]
fn conformance_until_runs_until_true() {
    let fx = Fixture::new(
        &template(
            "",
            "- name: L
  loop:
    until: 'Steps.Count.Output.V >= 20'
    maxIterations: 10
    steps:
    - name: Count
      outputVariables:
      - {name: V, type: INT}
      script:
        actions:
          onRun:
            command: echo
  outputVariables:
  - {name: History, type: 'LIST[INT]', collect: APPEND, value: '{{Steps.Count.Output.V}}'}
  - {name: Final, type: INT, collect: LAST, value: '{{Steps.Count.Output.V}}'}
  - {name: Index, type: INT, collect: LAST, value: '{{Loop.Iteration}}'}
",
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| {
        Ok(outputs(&[(
            "V",
            ExprValue::Int(i64::from(t.iteration) * 10),
        )]))
    });
    assert_eq!(iterations(&run), [0, 1, 2]);
    let r = run.result();
    assert_eq!(r.iterations, 3);
    assert_eq!(r.ended_by, LoopEnd::Until);
    assert_eq!(out(r, "History"), &ints(&[0, 10, 20]));
    assert_eq!(out(r, "Final"), &ExprValue::Int(20));
    assert_eq!(out(r, "Index"), &ExprValue::Int(2));
}

#[test]
fn conformance_while_checked_before_each_iteration() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:
    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N + 1}}'}
    while: 'Loop.N < 3'
    maxIterations: 5
",
                "  outputVariables:
  - {name: Ns, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.N}}'}
  - {name: Last, type: INT, collect: LAST, value: '{{Loop.Iteration}}'}
",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1, 2]);
    let values: Vec<&ExprValue> = run.iterations.iter().map(|(_, v, _)| &v["N"]).collect();
    assert_eq!(
        values,
        [&ExprValue::Int(0), &ExprValue::Int(1), &ExprValue::Int(2)]
    );
    let r = run.result();
    assert_eq!(r.ended_by, LoopEnd::While);
    assert_eq!(out(r, "Ns"), &ints(&[0, 1, 2]));
    assert_eq!(out(r, "Last"), &ExprValue::Int(2));
}

#[test]
fn conformance_while_zero_iterations() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:
    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N - 1}}'}
    while: 'Loop.N > 0'
    maxIterations: 5
",
                "  outputVariables:
  - {name: Last, type: INT, collect: LAST, value: '{{Loop.N}}'}
  - {name: Hist, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.N}}'}
",
                "- name: C
  dependencies:
  - dependsOn: L
  script:
    actions:
      onRun:
        command: echo
        args: ['{{Steps.L.Output.Last}}', '{{repr_json(Steps.L.Output.Hist)}}']
",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let LoopBinding::Bound(bound) = &job.loops[0].binding else {
        panic!("{:?}", job.loops[0].binding)
    };
    assert!(!bound.strands()[0].has_iterations());
    assert_eq!(bound.strands()[0].first_while, Some(false));
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert!(run.iterations.is_empty());
    let r = run.result();
    assert_eq!(r.iterations, 0);
    assert_eq!(r.ended_by, LoopEnd::ZeroIterations);
    assert_eq!(out(r, "Last"), &ExprValue::Null);
    assert_eq!(out(r, "Hist"), &ints(&[]));
    // C reads `null` and `[]`.
    let inputs = with_loop(&job, "L", r);
    let c = attach_step_inputs(step(&job, "C"), &inputs).unwrap();
    let st = c
        .resolved_symtab
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(st.get_value("Steps.L.Output.Last"), Some(&ExprValue::Null));
    assert_eq!(st.get_value("Steps.L.Output.Hist"), Some(&ints(&[])));
}

#[test]
fn conformance_while_zero_iterations_append_min_length_fails() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:
    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N - 1}}'}
    while: 'Loop.N > 0'
    maxIterations: 5
",
                "  outputVariables:
  - {name: Hist, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.N}}', minLength: 1}
",
                "",
            ),
        ),
        &[],
    );
    // minLength is never part of Job creation.
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed after zero iterations, in the minLength of loop output 'Hist':\n{}",
            expected(&[(
                "steps[0] -> outputVariables[0] -> minLength",
                "Loop output 'Hist': list length 0 is less than minimum 1"
            )])
        )
    );
}

#[test]
fn conformance_skipped_loop_outputs_null() {
    let fx = Fixture::new(
        &template(
            "jobOutputDefinitions:\n- {name: J, type: INT, value: '{{Steps.L.Output.Last}}'}\n",
            "- name: L
  enableIf: false
  loop:
    until: 'true'
    maxIterations: 5
    steps:
    - name: B
      script:
        actions:
          onRun:
            command: echo
  outputVariables:
  - {name: Last, type: INT, collect: LAST, value: '{{1}}'}
  - {name: Hist, type: 'LIST[INT]', collect: APPEND, value: '{{1}}'}
- name: C
  dependencies:
  - dependsOn: L
  script:
    actions:
      onRun:
        command: echo
        args: ['{{Steps.L.Output.Last}}', '{{Steps.L.Output.Hist}}']
",
        ),
        &[],
    );
    let job = fx.job();
    assert!(matches!(job.loops[0].binding, LoopBinding::Skipped));
    assert_eq!(job.loops[0].tasks_known(), Some(0));
    // The job output reads the skipped loop's null at creation.
    let jo = job.outputs.as_ref().unwrap();
    assert_eq!(
        jo[0].evaluated,
        Some(openjd_model::job::JobOutputValue::Null)
    );
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer(&job.loops[0], LoopProducerState::Skipped)
        .unwrap();
    let c = attach_step_inputs(step(&job, "C"), &inputs).unwrap();
    let st = c
        .resolved_symtab
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(st.get_value("Steps.L.Output.Last"), Some(&ExprValue::Null));
    assert_eq!(st.get_value("Steps.L.Output.Hist"), Some(&ExprValue::Null));
}

#[test]
fn conformance_multi_step_body_check_drives_next() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables:
    - {{name: Value, type: INT, initial: '{{{{1}}}}', next: '{{{{Steps.Check.Output.Score}}}}'}}
    until: 'Steps.Check.Output.Score > 10'
    maxIterations: 10
    steps:
{}{}  outputVariables:
  - {{name: Values, type: 'LIST[INT]', collect: APPEND, value: '{{{{Loop.Value}}}}'}}
  - {{name: FinalScore, type: INT, collect: LAST, value: '{{{{Steps.Check.Output.Score}}}}'}}
",
                body_step("Render", ""),
                body_step(
                    "Check",
                    "      dependencies:\n      - dependsOn: Render\n      outputVariables:\n      - {name: Score, type: INT}\n"
                )
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| match t.step {
        "Check" => {
            let ExprValue::Int(v) = t.values["Value"] else {
                panic!()
            };
            Ok(outputs(&[("Score", ExprValue::Int(v * 2))]))
        }
        _ => Ok(TaskOutputs::new()),
    });
    assert_eq!(
        run.trace(),
        [
            "L[0].Render: ran 1",
            "L[0].Check: ran 1",
            "L[1].Render: ran 1",
            "L[1].Check: ran 1",
            "L[2].Render: ran 1",
            "L[2].Check: ran 1",
            "L[3].Render: ran 1",
            "L[3].Check: ran 1",
        ]
    );
    let r = run.result();
    assert_eq!(out(r, "Values"), &ints(&[1, 2, 4, 8]));
    assert_eq!(out(r, "FinalScore"), &ExprValue::Int(16));
}

#[test]
fn conformance_next_reads_previous_values() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:
    - {name: A, type: INT, initial: '{{1}}', next: '{{Loop.B}}'}
    - {name: B, type: INT, initial: '{{2}}', next: '{{Loop.A}}'}
    until: 'Loop.Iteration >= 2'
    maxIterations: 5
",
                "  outputVariables:
  - {name: Pairs, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.A * 10 + Loop.B}}'}
",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(out(run.result(), "Pairs"), &ints(&[12, 21, 12]));
}

#[test]
fn conformance_until_true_skips_next() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables:
    - {{name: 'N', type: INT, initial: '{{{{0}}}}', next: \"{{{{fail('next evaluated') if Steps.W.Output.Done else Loop.N + 1}}}}\"}}
    until: 'Steps.W.Output.Done'
    maxIterations: 5
    steps:
{}  outputVariables:
  - {{name: 'N', type: INT, collect: LAST, value: '{{{{Loop.N}}}}'}}
",
                body_step("W", "      outputVariables:\n      - {name: Done, type: BOOL}\n")
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| {
        Ok(outputs(&[("Done", ExprValue::Bool(t.iteration == 1))]))
    });
    assert_eq!(iterations(&run), [0, 1]);
    assert_eq!(out(run.result(), "N"), &ExprValue::Int(1));
}

#[test]
fn conformance_body_step_skipped_in_iteration() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    until: 'Loop.Iteration >= 2'
    maxIterations: 10
    steps:
{}  outputVariables:
  - {{name: Xs, type: 'LIST[INT]', collect: APPEND, value: '{{{{Steps.S.Output.X or -1}}}}'}}
",
                body_step(
                    "S",
                    "      enableIf: 'Loop.Iteration == 1'\n      outputVariables:\n      - {name: X, type: INT}\n"
                )
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |_| {
        Ok(outputs(&[("X", ExprValue::Int(7))]))
    });
    assert_eq!(
        run.trace(),
        ["L[0].S: skipped", "L[1].S: ran 1", "L[2].S: skipped"]
    );
    assert_eq!(out(run.result(), "Xs"), &ints(&[-1, 7, -1]));
}

#[test]
fn conformance_body_fan_out_from_loop_variable() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables:
    - {{name: Frames, type: 'LIST[INT]', initial: '{{{{[1, 2, 3]}}}}', next: '{{{{Steps.K.Output.Rest}}}}', minLength: 1}}
    until: 'len(Steps.K.Output.Rest) == 0'
    maxIterations: 10
    steps:
{}{}  outputVariables:
  - {{name: Counts, type: 'LIST[INT]', collect: APPEND, value: '{{{{len(Loop.Frames)}}}}'}}
",
                body_step(
                    "R",
                    "      parameterSpace:\n        taskParameterDefinitions:\n        - {name: F, type: INT, range: '{{Loop.Frames}}'}\n"
                ),
                body_step(
                    "K",
                    "      dependencies:\n      - dependsOn: R\n      outputVariables:\n      - {name: Rest, type: 'LIST[INT]'}\n"
                )
            ),
        ),
        &[],
    );
    let job = fx.job();
    let mut frames = Vec::new();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| match t.step {
        "R" => {
            frames.push(format!(
                "F{}_{}",
                t.iteration,
                t.params["F"].to_display_string()
            ));
            Ok(TaskOutputs::new())
        }
        _ => {
            let rest = t.values["Frames"].list_elements().unwrap()[1..].to_vec();
            Ok(outputs(&[(
                "Rest",
                ExprValue::make_list(rest, ExprType::INT).unwrap(),
            )]))
        }
    });
    assert_eq!(frames, ["F0_1", "F0_2", "F0_3", "F1_2", "F1_3", "F2_3"]);
    assert_eq!(out(run.result(), "Counts"), &ints(&[3, 2, 1]));
}

#[test]
fn conformance_body_reads_loop_dependency() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: Setup
  outputVariables:
  - {{name: Base, type: INT}}
  {SCRIPT}
- name: L
  dependencies:
  - dependsOn: Setup
  loop:
    until: 'Loop.Iteration >= 1'
    maxIterations: 5
    steps:
    - name: W
      script:
        actions:
          onRun:
            command: echo
            args: ['{{{{Steps.Setup.Output.Base + Loop.Iteration}}}}']
"
            ),
        ),
        &[],
    );
    let job = fx.job();
    // The loop's own groups read nothing of Setup, so it is bound already.
    assert!(matches!(job.loops[0].binding, LoopBinding::Bound(_)));
    let mut deps = StepInputs::new();
    super::control_flow_binding_support::succeeded(
        &mut deps,
        &job,
        "Setup",
        &[outputs(&[("Base", ExprValue::Int(5))])],
    );
    let mut seen = Vec::new();
    let run = run_loop(&fx, &job, "L", &deps, |t| {
        seen.push((
            t.instance.clone(),
            t.symtab.get_value("Steps.Setup.Output.Base").cloned(),
            t.symtab.get_value("Loop.Iteration").cloned(),
        ));
        Ok(TaskOutputs::new())
    });
    run.result();
    assert_eq!(
        seen,
        [
            (
                "L[0].W".to_string(),
                Some(ExprValue::Int(5)),
                Some(ExprValue::Int(0))
            ),
            (
                "L[1].W".to_string(),
                Some(ExprValue::Int(5)),
                Some(ExprValue::Int(1))
            ),
        ]
    );
}

#[test]
fn conformance_consumer_fans_out_over_append_output() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    until: 'Loop.Iteration >= 2'
    maxIterations: 10
    steps:
{}  outputVariables:
  - {{name: H, type: 'LIST[INT]', collect: APPEND, value: '{{{{Steps.Count.Output.V}}}}'}}
- name: C
  dependencies:
  - dependsOn: L
  parameterSpace:
    taskParameterDefinitions:
    - {{name: X, type: INT, range: '{{{{Steps.L.Output.H}}}}'}}
  {SCRIPT}
",
                body_step(
                    "Count",
                    "      outputVariables:\n      - {name: V, type: INT}\n"
                )
            ),
        ),
        &[],
    );
    let mut job = fx.job();
    assert!(matches!(
        step(&job, "C").binding,
        StepBinding::PendingInputs(_)
    ));
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| {
        Ok(outputs(&[(
            "V",
            ExprValue::Int(i64::from(t.iteration) * 10),
        )]))
    });
    let r = run.result().clone();
    let c = fx
        .advance(&mut job, "C", |job| with_loop(job, "L", &r), 0)
        .unwrap();
    assert_eq!(c.tasks_known(), Some(3));
    let space = c.parameter_space.as_ref().unwrap();
    let xs: Vec<String> = StepParameterSpaceIterator::new(space)
        .unwrap()
        .map(|set| set["X"].value.to_display_string())
        .collect();
    assert_eq!(xs, ["0", "10", "20"]);
}

#[test]
fn conformance_error_in_next_fails_loop() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables:
    - {{name: 'N', type: INT, initial: '{{{{0}}}}', next: \"{{{{fail('stop') if Steps.W.Output.V == 1 else Loop.N + 1}}}}\"}}
    until: 'Loop.Iteration >= 4'
    maxIterations: 10
    steps:
{}",
                body_step("W", "      outputVariables:\n      - {name: V, type: INT}\n")
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| {
        Ok(outputs(&[("V", ExprValue::Int(i64::from(t.iteration)))]))
    });
    assert_eq!(iterations(&run), [0, 1]);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 1, in the next of loop variable 'N':\n{}",
            expected(&[(
                "steps[0] -> loop -> variables[0] -> next",
                "Loop variable 'N': stop\n  fail('stop') if Steps.W.Output.V == 1 else Loop.N + 1\n  ^~~~~~~~~~~~"
            )])
        )
    );
}

#[test]
fn conformance_error_in_output_value_fails_loop() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    until: 'Loop.Iteration >= 4'\n    maxIterations: 10\n",
                "  outputVariables:
  - {name: X, type: 'LIST[INT]', collect: APPEND, value: \"{{fail('bad value') if Loop.Iteration == 1 else Loop.Iteration}}\"}
",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1]);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 1, in the value of loop output 'X':\n{}",
            expected(&[(
                "steps[0] -> outputVariables[0] -> value",
                "Loop output 'X': bad value\n  fail('bad value') if Loop.Iteration == 1 else Loop.Iteration\n  ^~~~~~~~~~~~~~~~~"
            )])
        )
    );
}

#[test]
fn conformance_loop_variable_constraint_fails() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:
    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N + 1}}', maxValue: 2}
    until: 'Loop.Iteration >= 4'
    maxIterations: 10
",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1, 2]);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 2, in the next of loop variable 'N':\n{}",
            expected(&[(
                "steps[0] -> loop -> variables[0] -> next",
                "Loop variable 'N': value 3 exceeds maximum 2\n  {{Loop.N + 1}}"
            )])
        )
    );
}

#[test]
fn conformance_next_constraint_at_final_while_boundary_fails() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:
    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N + 1}}', maxValue: 2}
    while: 'Loop.Iteration < 3'
    maxIterations: 10
",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1, 2]);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 2, in the next of loop variable 'N':\n{}",
            expected(&[(
                "steps[0] -> loop -> variables[0] -> next",
                "Loop variable 'N': value 3 exceeds maximum 2\n  {{Loop.N + 1}}"
            )])
        )
    );
}

#[test]
fn conformance_max_iterations_exceeded_fails() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    until: 'Loop.Iteration >= 4'\n    maxIterations: 3\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1, 2]);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 2, in maxIterations:\n{}",
            expected(&[(
                "steps[0] -> loop -> maxIterations",
                "Loop 'L' has run maxIterations (3) iterations without ending, so it fails."
            )])
        )
    );
}

#[test]
fn conformance_max_iterations_from_param() {
    let tpl = template(
        "parameterDefinitions:\n- {name: Max, type: INT}\n",
        &single_loop(
            "    until: 'Loop.Iteration >= 4'\n    maxIterations: '{{Param.Max}}'\n",
            "",
            "",
        ),
    );
    let fx = Fixture::new(&tpl, &[("Max", "2")]);
    let job = fx.job();
    let LoopBinding::Bound(b) = &job.loops[0].binding else {
        panic!()
    };
    assert_eq!(b.max_iterations(), 2);
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1]);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 1, in maxIterations:\n{}",
            expected(&[(
                "steps[0] -> loop -> maxIterations",
                "Loop 'L' has run maxIterations (2) iterations without ending, so it fails.\n  {{Param.Max}}"
            )])
        )
    );
    // A computed bound outside 1 to 1,000 fails Job creation.
    for (max, value) in [("0", 0), ("1001", 1001)] {
        let err = Fixture::new(&tpl, &[("Max", max)]).create().unwrap_err();
        assert_eq!(
            err.to_string(),
            expected(&[(
                "steps[0] -> loop -> maxIterations",
                &format!(
                    "maxIterations must be from 1 to 1000; it is {value}.\n  {{{{Param.Max}}}}"
                )
            )])
        );
    }
}

/// A loop's `maxIterations`, its variables' `initial` and `next`, its
/// `until`, and a body Step's parameter space read `Job.EnvNames`, with the
/// names of the Job's two Environments.
#[test]
fn a_loop_reads_job_env_names() {
    let tpl = template(
        "jobEnvironments:\n- {name: A, variables: {V: a}}\n- {name: B, variables: {V: b}}\n",
        &format!(
            "- name: L
  loop:
    variables:
    - {{name: Num, type: INT, initial: '{{{{len(Job.EnvNames)}}}}', next: '{{{{Loop.Num + len(Job.EnvNames)}}}}'}}
    until: 'Loop.Num >= 3 * len(Job.EnvNames)'
    maxIterations: '{{{{len(Job.EnvNames) + 3}}}}'
    steps:
{}  outputVariables:
  - {{name: Ns, type: 'LIST[INT]', collect: APPEND, value: '{{{{Loop.Num}}}}'}}
",
            body_step(
                "W",
                "      parameterSpace:\n        taskParameterDefinitions:\n        - {name: E, type: STRING, range: '{{Job.EnvNames}}'}\n",
            )
        ),
    );
    let fx = Fixture::new(&tpl, &[]);
    let job = fx.job();
    let LoopBinding::Bound(b) = &job.loops[0].binding else {
        panic!("expected L to be bound at Job creation")
    };
    assert_eq!(b.max_iterations(), 5);
    let mut seen = Vec::new();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |call| {
        seen.push(format!(
            "{}: {}",
            call.instance,
            call.params["E"].to_display_string()
        ));
        Ok(TaskOutputs::new())
    });
    assert_eq!(out(run.result(), "Ns"), &ints(&[2, 4, 6]));
    assert_eq!(
        seen,
        [
            "L[0].W: A",
            "L[0].W: B",
            "L[1].W: A",
            "L[1].W: B",
            "L[2].W: A",
            "L[2].W: B"
        ]
    );
}

/// A loop that waits for step input binding reads `Job.EnvNames` beside a
/// `Steps.*` value in its variable's `initial` (`advance_loop_binding`),
/// and a body Step that waits for a body producer reads it in its
/// `enableIf`, `let` and parameter space (`advance_body_step_binding`),
/// with the names of the Job's two Environments.
#[test]
fn a_pending_loop_and_body_step_read_job_env_names() {
    let tpl = template(
        "jobEnvironments:\n- {name: A, variables: {V: a}}\n- {name: B, variables: {V: b}}\n",
        &format!(
            "- name: P
  outputVariables: [{{name: Count, type: INT}}]
  {SCRIPT}
- name: L
  dependencies: [{{dependsOn: P}}]
  loop:
    variables:
    - {{name: Num, type: INT, initial: '{{{{Steps.P.Output.Count + len(Job.EnvNames)}}}}', next: '{{{{Loop.Num + 1}}}}'}}
    while: 'Loop.Iteration < len(Job.EnvNames)'
    maxIterations: 5
    steps:
{}{}",
            body_step("W1", "      outputVariables: [{name: K, type: INT}]\n"),
            "    - name: W2
      dependencies: [{dependsOn: W1}]
      enableIf: Steps.W1.Output.K < len(Job.EnvNames)
      let:
      - n = Steps.W1.Output.K + len(Job.EnvNames)
      parameterSpace:
        taskParameterDefinitions:
        - name: E
          type: STRING
          range: \"{{[e + string(Steps.W1.Output.K) for e in Job.EnvNames]}}\"
      script: {actions: {onRun: {command: echo, args: ['{{n}}']}}}
",
        ),
    );
    let fx = Fixture::new(&tpl, &[]);
    let mut job = fx.job();
    let li = job.loops.iter().position(|l| l.name == "L").unwrap();
    assert!(matches!(
        job.loops[li].binding,
        LoopBinding::PendingInputs(_)
    ));
    let mut deps = StepInputs::new();
    super::control_flow_binding_support::succeeded(
        &mut deps,
        &job,
        "P",
        &[outputs(&[("Count", ExprValue::Int(1))])],
    );
    let bound = advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, li, &deps).unwrap();
    let LoopBinding::Bound(b) = &bound.binding else {
        panic!("expected L to be bound, got {:?}", bound.binding)
    };
    assert_eq!(b.strands()[0].initial["Num"], ExprValue::Int(3));
    job.loops[li] = bound;
    let mut seen = Vec::new();
    let run = run_loop(&fx, &job, "L", &deps, |call| {
        if call.step == "W1" {
            return Ok(outputs(&[("K", ExprValue::Int(0))]));
        }
        seen.push(format!(
            "{}: {} n={}",
            call.instance,
            call.params["E"].to_display_string(),
            call.symtab.get_value("n").unwrap().to_display_string()
        ));
        Ok(TaskOutputs::new())
    });
    run.result();
    assert_eq!(
        seen,
        [
            "L[0].W2: A0 n=2",
            "L[0].W2: B0 n=2",
            "L[1].W2: A0 n=2",
            "L[1].W2: B0 n=2"
        ]
    );
}

#[test]
fn conformance_max_iterations_reached_by_condition_succeeds() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    until: 'Loop.Iteration >= 2'\n    maxIterations: 3\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1, 2]);
    assert_eq!(run.result().iterations, 3);
}

#[test]
fn conformance_while_ends_at_max_iterations_succeeds() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    while: 'Loop.Iteration < 3'\n    maxIterations: 3\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1, 2]);
    assert_eq!(run.result().ended_by, LoopEnd::While);
}

#[test]
fn conformance_body_step_failure_stops_loop() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    until: 'Loop.Iteration >= 4'
    maxIterations: 10
    steps:
{}{}",
                body_step("Work", ""),
                body_step("Check", "      dependencies:\n      - dependsOn: Work\n")
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| {
        if t.step == "Work" && t.iteration == 1 {
            Err("exit 1".into())
        } else {
            Ok(TaskOutputs::new())
        }
    });
    assert_eq!(
        run.trace(),
        [
            "L[0].Work: ran 1",
            "L[0].Check: ran 1",
            "L[1].Work: failed: exit 1"
        ]
    );
    assert_eq!(run.failure(), "L[1].Work");
}

#[test]
fn conformance_job_output_from_loop_output() {
    let tpl = |fail_on: i64| {
        template(
            &format!(
                "jobOutputDefinitions:
- name: Final
  type: INT
  value: \"{{{{fail('final is ' + string(Steps.L.Output.Final)) if Steps.L.Output.Final == {fail_on} else Steps.L.Output.Final}}}}\"
"
            ),
            &single_loop(
                "    until: 'Loop.Iteration >= 2'\n    maxIterations: 5\n",
                "  outputVariables:\n  - {name: Final, type: INT, collect: LAST, value: '{{Loop.Iteration}}'}\n",
                "",
            ),
        )
    };
    let failure = expected(&[(
        "jobOutputDefinitions[0] -> value",
        "Job output 'Final': final is 2\n  fail('final is ' + string(Steps.L.Output.Final)) if Steps.L.Output.Final == 2 else Steps.L.Output.Final\n  ^~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~",
    )]);
    for (fail_on, result) in [(7, Ok(Some(ExprValue::Int(2)))), (2, Err(failure.as_str()))] {
        let fx = Fixture::new(&tpl(fail_on), &[]);
        let job = fx.job();
        assert_eq!(
            openjd_model::job_output_inputs(&job, 0),
            ["Steps.L.Output.Final"]
        );
        assert_eq!(job.outputs.as_ref().unwrap()[0].evaluated, None);
        let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
        let inputs = with_loop(&job, "L", run.result());
        let got = evaluate_job_output(&fx.jt, &fx.params, &fx.ctx, &job, 0, &inputs);
        match result {
            Ok(v) => assert_eq!(got.unwrap(), v),
            Err(m) => assert_eq!(got.unwrap_err().to_string(), m),
        }
    }
}

// ── Loop binding ──────────────────────────────────────────────────

#[test]
fn create_job_records_loops_beside_steps_in_template_order() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: A
  {SCRIPT}
- name: L
  description: the loop
  dependencies:
  - dependsOn: A
  loop:
    variables:
    - {{name: 'N', type: INT, initial: '{{{{2}}}}', next: '{{{{Loop.N + 1}}}}'}}
    until: 'Loop.Iteration >= 1'
    maxIterations: 4
    steps:
{}{}  outputVariables:
  - {{name: O, type: INT, collect: LAST, value: '{{{{Loop.N}}}}', unit: s}}
- name: C
  dependencies:
  - dependsOn: L
  {SCRIPT}
",
                body_step("W1", ""),
                body_step("W2", "")
            ),
        ),
        &[],
    );
    let job = fx.job();
    let names: Vec<&str> = job.steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["A", "C"]);
    assert_eq!(job.loops.len(), 1);
    let l = &job.loops[0];
    assert_eq!(l.name, "L");
    assert_eq!(l.description.as_deref(), Some("the loop"));
    assert_eq!(l.entry_index, 1);
    assert_eq!(l.condition, LoopCondition::Until);
    assert_eq!(l.body, ["W1", "W2"]);
    assert_eq!(l.variables[0].name, "N");
    assert_eq!(l.output_variables[0].unit.as_deref(), Some("s"));
    let LoopBinding::Bound(b) = &l.binding else {
        panic!("{:?}", l.binding)
    };
    assert_eq!(b.max_iterations(), 4);
    assert_eq!(b.strands()[0].initial["N"], ExprValue::Int(2));
    assert_eq!(b.strands()[0].first_while, None);
    assert!(b.strands()[0].has_iterations());
    assert_eq!(l.tasks_known(), None);
    assert_eq!(l.binding_report(), None);
    // The graph has the loop as a node, in template order.
    let g = StepDependencyGraph::new(&job).unwrap();
    assert_eq!(g.topo_sorted_names().unwrap(), ["A", "L", "C"]);
    let node = g.step_node("L").unwrap();
    assert_eq!((node.kind, node.step_index), (StepNodeKind::Loop, 0));
    let node = g.step_node("C").unwrap();
    assert_eq!((node.kind, node.step_index), (StepNodeKind::Step, 1));
    // Serialized with its loops; a Job without loops has no `loops` key.
    let json = serde_json::to_value(&job).unwrap();
    assert_eq!(json["loops"][0]["name"], "L");
    assert_eq!(json["loops"][0]["binding"]["state"], "BOUND");
    assert_eq!(json["loops"][0]["binding"]["maxIterations"], 4);
    assert_eq!(
        json["loops"][0]["binding"]["strands"],
        serde_json::json!([{"initial": {"N": {"Int": 2}}}])
    );
    assert_eq!(json["loops"][0]["entryIndex"], 1);
    assert_eq!(json["loops"][0]["condition"], "UNTIL");
    let plain = Fixture::new(&template("", &format!("- name: A\n  {SCRIPT}\n")), &[]).job();
    assert!(serde_json::to_value(&plain).unwrap().get("loops").is_none());
}

/// A loop `L` after a Step `P` with output `V`, whose `enableIf`, `initial`,
/// and first `while` are given.
fn after_producer(enable_if: &str, initial: &str, while_: &str) -> String {
    template(
        "",
        &format!(
            "- name: P
  outputVariables:
  - {{name: V, type: INT}}
  {SCRIPT}
- name: L
  dependencies:
  - dependsOn: P
{enable_if}  loop:
    variables:
    - {{name: 'N', type: INT, initial: \"{initial}\", next: '{{{{Loop.N + 1}}}}', maxValue: 5}}
    while: \"{while_}\"
    maxIterations: 3
    steps:
{}",
            body_step("W", "")
        ),
    )
}

fn p_succeeded(job: &Job, v: i64) -> StepInputs {
    let mut inputs = StepInputs::new();
    super::control_flow_binding_support::succeeded(
        &mut inputs,
        job,
        "P",
        &[outputs(&[("V", ExprValue::Int(v))])],
    );
    inputs
}

#[test]
fn loop_binding_waits_for_its_inputs_and_advances() {
    // enableIf reads P: nothing else is evaluated until it is decided.
    let fx = Fixture::new(
        &after_producer(
            "  enableIf: 'Steps.P.Output.V > 0'\n",
            "{{Steps.P.Output.V}}",
            "Loop.N < 2",
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    assert_eq!(l.input_producers(), ["P"]);
    let report = l.binding_report().unwrap();
    assert_eq!(
        format!("{report:?}"),
        "LoopBindingReport { enablement: Waiting { on: [\"Steps.P.Output.V\"], for_enablement: false }, \
         bound: Waiting { on: [], for_enablement: true }, \
         strand_enumeration: Known, \
         start: Waiting { on: [\"Steps.P.Output.V\"], for_enablement: true } }"
    );
    // With no new inputs it is unchanged.
    let same =
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &StepInputs::new()).unwrap();
    assert_eq!(&same, l);
    let bound =
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, 1)).unwrap();
    let LoopBinding::Bound(b) = &bound.binding else {
        panic!("{:?}", bound.binding)
    };
    assert_eq!(b.strands()[0].initial["N"], ExprValue::Int(1));
    assert_eq!(b.strands()[0].first_while, Some(true));
    // Decided false: skipped.
    let skipped =
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, 0)).unwrap();
    assert!(matches!(skipped.binding, LoopBinding::Skipped));
    assert_eq!(skipped.tasks_known(), Some(0));
    // Advancing a bound loop returns it unchanged.
    let mut job2 = job.clone();
    job2.loops[0] = bound.clone();
    assert_eq!(
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job2, 0, &StepInputs::new()).unwrap(),
        bound
    );
}

#[test]
fn loop_bound_and_start_groups_progress_separately() {
    // Only the start group reads P: maxIterations is known at creation.
    let fx = Fixture::new(
        &after_producer("", "{{Steps.P.Output.V}}", "Loop.N < 2"),
        &[],
    );
    let job = fx.job();
    let LoopBinding::PendingInputs(p) = &job.loops[0].binding else {
        panic!()
    };
    assert!(p.enablement.is_known());
    assert_eq!(format!("{:?}", p.bound), "Known(3)");
    assert_eq!(
        format!("{:?}", p.start),
        "Waiting { on: [\"Steps.P.Output.V\"] }"
    );
    // The first while false: zero iterations, not a failure.
    let bound =
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, 4)).unwrap();
    let LoopBinding::Bound(b) = &bound.binding else {
        panic!()
    };
    assert!(!b.strands()[0].has_iterations());
}

fn binding_error(e: BindingError) -> (String, MaterializationGroup, String) {
    let text = e.errors[0].to_string();
    (e.step, e.group, text)
}

#[test]
fn loop_start_group_errors_fail_the_loop_finally() {
    let fx = Fixture::new(
        &after_producer(
            "",
            "{{fail('no N') if Steps.P.Output.V < 0 else Steps.P.Output.V}}",
            "Loop.N < 2",
        ),
        &[],
    );
    let job = fx.job();
    let err = |v: i64| {
        binding_error(
            advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, v))
                .unwrap_err(),
        )
    };
    assert_eq!(
        err(-1),
        (
            "L".to_string(),
            MaterializationGroup::LoopStart,
            expected(&[(
                "steps[1] -> loop -> variables[0] -> initial",
                "Loop variable 'N': no N\n  fail('no N') if Steps.P.Output.V < 0 else Steps.P.Output.V\n  ^~~~~~~~~~~~"
            )])
        )
    );
    // A violated constraint, with the expression.
    assert_eq!(
        err(9).2,
        expected(&[(
            "steps[1] -> loop -> variables[0] -> initial",
            "Loop variable 'N': value 9 exceeds maximum 5\n  {{fail('no N') if Steps.P.Output.V < 0 else Steps.P.Output.V}}"
        )])
    );
    assert_eq!(
        format!(
            "{}",
            advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, -1))
                .unwrap_err()
        )
        .lines()
        .next()
        .unwrap(),
        "Loop 'L' failed in its start group:"
    );
    // A loop without a parameterSpace has no strands to keep known.
    assert!(
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, -1))
            .unwrap_err()
            .known_before_failure
            .is_none()
    );
}

/// A loop `L` with a job parameter `X` (an `INT`, 0 by default), whose
/// `enableIf`, `initial`, and first `while` are given.
fn with_param(enable_if: &str, initial: &str, while_: &str) -> String {
    template(
        "parameterDefinitions:\n- {name: X, type: INT, default: 0}\n",
        &format!(
            "- name: L
{enable_if}  loop:
    variables:
    - {{name: 'N', type: INT, initial: \"{initial}\", next: '{{{{Loop.N + 1}}}}'}}
    while: \"{while_}\"
    maxIterations: 3
    steps:
{}",
            body_step("W", "")
        ),
    )
}

#[test]
fn loop_group_errors_at_creation_fail_create_job() {
    let cases = [
        (
            with_param("", "{{null if Param.X == 0 else 1}}", "Loop.N < 2"),
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'N': Cannot coerce nulltype to int\n  null if Param.X == 0 else 1\n  ^~~~",
        ),
        (
            with_param("", "{{'x' if Param.X == 0 else 1}}", "Loop.N < 2"),
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'N': Cannot convert 'x' to int: invalid digit found in string\n  'x' if Param.X == 0 else 1\n  ^~~",
        ),
        (
            with_param("", "{{1}}", "Loop.N / Param.X > 1"),
            "steps[0] -> loop -> while",
            "could not be evaluated: Division by zero\n  Loop.N / Param.X > 1\n  ~~~~~~~^~~~~~~~~",
        ),
        (
            with_param(
                "  enableIf: \"fail('nope') if Param.X == 0 else true\"\n",
                "{{1}}",
                "true",
            ),
            "steps[0] -> enableIf",
            "could not be evaluated: nope\n  fail('nope') if Param.X == 0 else true\n  ^~~~~~~~~~~~",
        ),
    ];
    for (tpl, path, message) in cases {
        let err = Fixture::new(&tpl, &[]).create().unwrap_err();
        assert_eq!(err.to_string(), expected(&[(path, message)]), "{tpl}");
    }
}

#[test]
fn a_range_expr_loop_variable_is_measured_as_written_and_in_canonical_form() {
    // `1,2,3` is 5 characters as written; its canonical form `1-3` is 3.
    let loop_with = |constraint: &str| {
        template(
            "",
            &format!(
                "- name: L
  loop:
    maxIterations: 1
    until: \"true\"
    variables: [{{name: R, type: RANGE_EXPR, {constraint}, initial: \"1,2,3\", next: \"{{{{Loop.R}}}}\"}}]
    steps:
{}",
                body_step("B", "")
            ),
        )
    };
    // A literal is known at template validation, which reports it
    // (Template Schemas §3.8.5).
    assert_eq!(
        decode_err(&loop_with("maxLength: 3")),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'R': value length 5 exceeds maximum 3\n  1,2,3"
        )])
    );
    assert_eq!(
        decode_err(&loop_with("minLength: 4")),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'R': value length 3 is less than minimum 4\n  1,2,3"
        )])
    );
    // The same value from a parameter is checked at Job creation.
    let from_param = |constraint: &str| {
        loop_with(constraint)
            .replace("initial: \"1,2,3\"", "initial: \"{{Param.S}}\"")
            .replace("steps:\n- name: L", "parameterDefinitions:\n- {name: S, type: STRING, default: '1,2,3'}\nsteps:\n- name: L")
    };
    let err = Fixture::new(&from_param("maxLength: 3"), &[])
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'R': value length 5 exceeds maximum 3\n  {{Param.S}}"
        )])
    );
}

/// Only a RANGE_EXPR written as text is also checked in its spelling; any
/// other type written as text is checked as the value it converts to.
#[test]
fn a_variable_written_as_text_is_checked_as_its_converted_value() {
    // From a STRING parameter, so Job creation converts and checks it.
    let tpl = template(
        "parameterDefinitions:\n- {name: S, type: STRING}\n",
        &format!(
            "- name: L\n  loop:\n    variables:\n    - {{name: V, type: INT, initial: '{{{{Param.S}}}}', next: '{{{{Loop.V}}}}', minValue: 10}}\n    until: 'true'\n    maxIterations: 2\n    steps:\n{}",
            body_step("B", "")
        ),
    );
    Fixture::new(&tpl, &[("S", "12")]).create().unwrap();
    let err = Fixture::new(&tpl, &[("S", "5")]).create().unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'V': value 5 is less than minimum 10\n  {{Param.S}}"
        )])
    );
}

// ── Iterations ────────────────────────────────────────────────────

#[test]
fn instance_group_errors_name_the_instance_and_fail_the_loop() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables:
    - {{name: Frames, type: 'LIST[INT]', initial: '{{{{[1]}}}}', next: '{{{{[]}}}}'}}
    until: 'false'
    maxIterations: 3
    steps:
{}",
                body_step(
                    "R",
                    "      parameterSpace:\n        taskParameterDefinitions:\n        - {name: F, type: INT, range: \"{{fail('no frames') if len(Loop.Frames) == 0 else Loop.Frames}}\"}\n"
                )
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0]);
    assert_eq!(
        run.failure(),
        format!(
            "Step 'L[1].R' failed in its Task enumeration group:\n{}",
            expected(&[(
                "steps[0] -> loop -> steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
                "no frames\n  fail('no frames') if len(Loop.Frames) == 0 else Loop.Frames\n  ^~~~~~~~~~~~~~~~~"
            )])
        )
    );
}

#[test]
fn path_loop_variables_are_stored_raw_and_recorded_as_path_inputs() {
    let fx = Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: Out, type: PATH}\n",
            "- name: L
  loop:
    variables:
    - {name: Dir, type: PATH, initial: '{{RawParam.Out}}', next: \"{{RawLoop.Dir / 'x'}}\"}
    - {name: Files, type: 'LIST[PATH]', initial: '{{[RawParam.Out]}}', next: '{{RawLoop.Files}}'}
    until: 'Loop.Iteration >= 1'
    maxIterations: 3
    steps:
    - name: W
      script:
        actions:
          onRun:
            command: echo
            args: ['{{Loop.Dir}}', '{{Loop.Files[0].name}}', '{{Loop.Iteration}}']
",
        ),
        &[("Out", "/src/out")],
    );
    let job = fx.job();
    let mut seen = Vec::new();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |t| {
        seen.push(t.symtab.clone());
        Ok(TaskOutputs::new())
    });
    run.result();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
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
    let w = &it.steps[0];
    assert_eq!(
        w.path_inputs,
        [
            PathInput {
                symbol: "RawLoop.Dir".into(),
                ty: ExprType::PATH
            },
            PathInput {
                symbol: "RawLoop.Files".into(),
                ty: ExprType::list(ExprType::PATH).unwrap()
            },
        ]
    );
    // attach_step_inputs keeps them.
    let attached = attach_step_inputs(w, &StepInputs::new()).unwrap();
    assert_eq!(attached.path_inputs, w.path_inputs);
    assert_eq!(
        seen[0].get_value("RawLoop.Dir"),
        Some(&ExprValue::String("/src/out".into()))
    );
    assert_eq!(
        seen[1].get_value("RawLoop.Dir"),
        Some(&ExprValue::String("/src/out/x".into()))
    );
    assert!(seen[0].get_value("Loop.Dir").is_none());
    assert_eq!(
        seen[1].get_value("Loop.Iteration"),
        Some(&ExprValue::Int(1))
    );
}

#[test]
fn max_task_count_counts_instances_as_their_tasks_become_known() {
    let fx = Fixture::with_limits(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    until: 'false'
    maxIterations: 3
    steps:
{}",
                body_step(
                    "R",
                    "      parameterSpace:\n        taskParameterDefinitions:\n        - {name: F, type: INT, range: '1-3'}\n"
                )
            ),
        ),
        &[],
        CallerLimits {
            max_task_count: Some(5),
            ..Default::default()
        },
    );
    let job = fx.job();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let start = |committed| {
        start_iteration(
            &fx.jt,
            &fx.params,
            &fx.ctx,
            &job,
            0,
            &progress,
            &StepInputs::new(),
            committed,
        )
    };
    assert_eq!(start(2).unwrap().steps[0].tasks_known(), Some(3));
    assert_eq!(
        binding_error(start(3).unwrap_err()),
        (
            "L[0].R".to_string(),
            MaterializationGroup::TaskEnumeration,
            expected(&[(
                "steps[0] -> loop -> steps[0]",
                "Total task count (6) exceeds caller limit of 5: Step 'L[0].R' has 3 Tasks, and the Steps whose Tasks are known before it have 3."
            )])
        )
    );
}

// ── The iteration boundary ────────────────────────────────────────

#[test]
fn boundary_checks_output_constraints() {
    let tpl = |outputs: &str| {
        template(
            "",
            &single_loop(
                "    until: 'Loop.Iteration >= 3'\n    maxIterations: 5\n",
                &format!("  outputVariables:\n{outputs}"),
                "",
            ),
        )
    };
    let cases = [
        (
            "  - {name: X, type: INT, collect: LAST, value: '{{Loop.Iteration}}', maxValue: 0}\n",
            1,
            "Loop 'L' failed at the boundary of iteration 1, in the value of loop output 'X':",
            "steps[0] -> outputVariables[0] -> value",
            "Loop output 'X': value 1 exceeds maximum 0\n  {{Loop.Iteration}}",
        ),
        (
            "  - {name: X, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.Iteration}}', maxLength: 2}\n",
            2,
            "Loop 'L' failed at the boundary of iteration 2, in the value of loop output 'X':",
            "steps[0] -> outputVariables[0] -> value",
            "Loop output 'X': list length 3 exceeds maximum 2\n  {{Loop.Iteration}}",
        ),
        (
            "  - {name: X, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.Iteration}}', item: {maxValue: 1}}\n",
            2,
            "Loop 'L' failed at the boundary of iteration 2, in the value of loop output 'X':",
            "steps[0] -> outputVariables[0] -> value",
            "Loop output 'X': element 2 exceeds maximum 1\n  {{Loop.Iteration}}",
        ),
        (
            "  - {name: X, type: 'LIST[INT]', collect: APPEND, value: \"{{'x' if Loop.Iteration == 0 else 1}}\"}\n",
            0,
            "Loop 'L' failed at the boundary of iteration 0, in the value of loop output 'X':",
            "steps[0] -> outputVariables[0] -> value",
            "Loop output 'X': Cannot convert 'x' to int: invalid digit found in string\n  'x' if Loop.Iteration == 0 else 1\n  ^~~",
        ),
        (
            "  - {name: X, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.Iteration}}', minLength: 5}\n",
            3,
            "Loop 'L' failed at the boundary of iteration 3, in the minLength of loop output 'X':",
            "steps[0] -> outputVariables[0] -> minLength",
            "Loop output 'X': list length 4 is less than minimum 5",
        ),
    ];
    for (outputs, last, head, path, message) in cases {
        let fx = Fixture::new(&tpl(outputs), &[]);
        let job = fx.job();
        let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
        assert_eq!(*iterations(&run).last().unwrap(), last, "{outputs}");
        assert_eq!(
            run.failure(),
            format!("{head}\n{}", expected(&[(path, message)])),
            "{outputs}"
        );
    }
}

#[test]
fn boundary_condition_errors_name_the_field() {
    let tpl = |definition: &str| template("", &single_loop(definition, "", ""));
    let cases = [
        (
            "    until: 'null if Loop.Iteration == 0 else true'\n    maxIterations: 5\n",
            "Loop 'L' failed at the boundary of iteration 0, in until:",
            "steps[0] -> loop -> until",
            "resolved to null, which does not fit type bool (Template Schemas §7.6).\n  null if \
             Loop.Iteration == 0 else true",
        ),
        (
            "    variables:\n    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N + 1}}'}\n    while: \"Loop.N < 2 if Loop.Iteration < 1 else fail('stop at ' + string(Loop.N))\"\n    maxIterations: 5\n",
            "Loop 'L' failed at the boundary of iteration 0, in while:",
            // `while` reads the new values with `Loop.Iteration` 1.
            "steps[0] -> loop -> while",
            "could not be evaluated: stop at 1\n  Loop.N < 2 if Loop.Iteration < 1 else fail('stop at ' + string(Loop.N))\n                                        ^~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~",
        ),
        (
            "    variables:\n    - {name: 'N', type: INT, initial: '{{0}}', next: '{{null if Loop.Iteration == 0 else 1}}'}\n    until: 'false'\n    maxIterations: 5\n",
            "Loop 'L' failed at the boundary of iteration 0, in the next of loop variable 'N':",
            "steps[0] -> loop -> variables[0] -> next",
            "Loop variable 'N': Cannot coerce nulltype to int\n  null if Loop.Iteration == 0 else 1\n  ^~~~",
        ),
    ];
    for (definition, head, path, message) in cases {
        let fx = Fixture::new(&tpl(definition), &[]);
        let job = fx.job();
        let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
        assert_eq!(
            run.failure(),
            format!("{head}\n{}", expected(&[(path, message)])),
            "{definition}"
        );
    }
}

#[test]
fn loop_value_size_limit_is_checked_at_three_points() {
    let tpl = template(
        "parameterDefinitions:\n- {name: S, type: STRING, default: ''}\n",
        &single_loop(
            "    variables:
    - {name: V, type: STRING, initial: '{{Param.S}}', next: \"{{Loop.V + 'abcdefghij'}}\"}
    until: 'Loop.Iteration >= 3'
    maxIterations: 5
",
            "  outputVariables:\n  - {name: H, type: 'LIST[STRING]', collect: APPEND, value: '{{Loop.V}}'}\n",
            "",
        ),
    );
    let limits = |n| CallerLimits {
        max_loop_value_bytes: Some(n),
        ..Default::default()
    };
    // After `initial`: "1234567890" is 12 bytes as JSON, and H, with no
    // elements, counts nothing: over 11, so Job creation fails.
    let err = Fixture::with_limits(&tpl, &[("S", "1234567890")], limits(11))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[(
            "steps[0]",
            "Loop 'L': its loop variable and loop output values total 12 bytes, over the limit of 11 bytes."
        )])
    );
    // After the outputs: V "" (2) and H's one element "" (2) are 4, over 3.
    let fx = Fixture::with_limits(&tpl, &[], limits(3));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the size of its values:\n{}",
            expected(&[(
                "steps[0]",
                "Loop 'L': its loop variable and loop output values total 4 bytes, over the limit of 3 bytes."
            )])
        )
    );
    // After `next`: "abcdefghij" (12) and H's "" (2) are 14, over 13; after
    // the outputs it was 4.
    let fx = Fixture::with_limits(&tpl, &[], limits(13));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the size of its values:\n{}",
            expected(&[(
                "steps[0]",
                "Loop 'L': its loop variable and loop output values total 14 bytes, over the limit of 13 bytes."
            )])
        )
    );
}

// ── openjd-rs's loop memory limit ─────────────────────────────────

fn memory_limit(n: usize) -> CallerLimits {
    CallerLimits {
        max_loop_memory_bytes: Some(n),
        ..Default::default()
    }
}

/// A loop over `memory_limit`'s limit fails with this message at `steps[0]`.
fn memory_message(total: usize, limit: usize) -> String {
    format!(
        "Loop 'L': its loop variable and loop output values take {total} bytes of memory, counting each copy this implementation holds, over its limit of {limit} byte{}.",
        if limit == 1 { "" } else { "s" }
    )
}

/// One copy of an `int` list of `n` elements takes a 64-byte slot and a
/// buffer of 64 bytes per element, as glibc lays out a block (`n * 64 + 8`
/// rounded up to 16); each value is held in 12 copies.
fn int_list_memory(n: usize) -> usize {
    12 * (64
        + if n == 0 {
            0
        } else {
            (n * 64 + 8).div_ceil(16) * 16
        })
}

#[test]
fn loop_memory_limit_is_checked_as_each_initial_is_evaluated() {
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: A, type: 'LIST[INT]', initial: '{{[1, 2]}}', next: '{{Loop.A}}'}
    - {name: B, type: 'LIST[INT]', initial: '{{[1, 2, 3]}}', next: '{{Loop.B}}'}
    until: 'true'
    maxIterations: 1
",
            "",
            "",
        ),
    );
    let (a, b) = (int_list_memory(2), int_list_memory(3));
    assert_eq!((a, b), (2496, 3264));
    // Over the limit with A alone: B is not evaluated.
    let err = Fixture::with_limits(&tpl, &[], memory_limit(a - 1))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[("steps[0]", &memory_message(a, a - 1))])
    );
    let err = Fixture::with_limits(&tpl, &[], memory_limit(a + b - 1))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[("steps[0]", &memory_message(a + b, a + b - 1))])
    );
    // At the limit, Job creation succeeds; the loop runs with room for W's
    // table, `[]`, a slot held 8 times.
    Fixture::with_limits(&tpl, &[], memory_limit(a + b)).job();
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(a + b + 8 * 64));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(run.result().iterations, 1);
}

#[test]
fn loop_memory_limit_counts_the_body_step_instances_symbol_tables() {
    // V is an int and O a null LAST output (a 64-byte slot each, 12
    // copies). W's table holds its `let` binding y, built from V; X's holds
    // nothing of the loop.
    let tpl = template(
        "",
        "- name: L
  loop:
    variables:
    - {name: V, type: INT, initial: '{{3}}', next: '{{Loop.V}}'}
    until: 'true'
    maxIterations: 1
    steps:
    - name: X
      script:
        actions:
          onRun:
            command: echo
    - name: W
      let: ['y = [1] * Loop.V']
      script:
        actions:
          onRun:
            command: echo
            args: ['{{y}}']
  outputVariables:
  - {name: O, type: INT, collect: LAST, value: '{{1}}'}
",
    );
    let values = 2 * 12 * 64;
    // X's table, `[]`, is a slot. W's holds `Loop.V`, which y reads, and y:
    // `[{"name":"Loop.V","type":"int","value":"3"},
    //   {"name":"y","type":"list[int]","value":["1","1","1"]}]`, a slot and
    // a two-slot buffer (144); each entry a B-tree node (736) and its three
    // keys' blocks (32 each); the first's three strings' blocks (96); the
    // second's name and type (64) and its list, a three-slot buffer (208)
    // and three blocks (96).
    let entry = 736 + 3 * 32;
    let w = 64 + 144 + (entry + 96) + (entry + 64 + 208 + 96);
    assert_eq!(w, 2336);
    // Each table is held once, and the largest 7 more times while its
    // instance's Task runs.
    let total = values + 64 + w + 7 * w;
    assert_eq!(total, 20288);
    // At Job creation only the values count.
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total - 1));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Step 'L[0].W' failed in its remaining group:\n{}",
            expected(&[(
                "steps[0] -> loop -> steps[1]",
                &format!(
                    "Loop 'L': the loop variable and loop output values of iteration 0, with the symbol tables of its body Step instances so far, take {total} bytes of memory, counting each copy this implementation holds, over its limit of {} bytes.",
                    total - 1
                )
            )])
        )
    );
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(run.result().iterations, 1);
}

#[test]
fn loop_memory_limit_counts_a_pending_instance_once_it_is_bound() {
    // Q is pending until P reports Count; then its `let` binding y is built.
    let tpl = template(
        "",
        "- name: L
  loop:
    variables:
    - {name: V, type: INT, initial: '{{0}}', next: '{{Loop.V}}'}
    until: 'Loop.Iteration >= 1'
    maxIterations: 2
    steps:
    - name: P
      outputVariables:
      - {name: Count, type: INT}
      script:
        actions:
          onRun:
            command: echo
    - name: Q
      dependencies:
      - dependsOn: P
      let: ['y = [1] * Steps.P.Output.Count']
      script:
        actions:
          onRun:
            command: echo
            args: ['{{y}}']
  outputVariables:
  - {name: O, type: INT, collect: LAST, value: '{{1}}'}
",
    );
    let report = |t: &TaskCall<'_>| match t.step {
        "P" => Ok(outputs(&[(
            "Count",
            ExprValue::Int(3 + i64::from(t.iteration)),
        )])),
        _ => Ok(TaskOutputs::new()),
    };
    // V's slot and O's null, each in 12 copies; P's table, `[]`, a slot; and Q's,
    // `[{"name":"y","type":"list[int]","value":["1","1","1"]}]`: a slot, a
    // one-slot buffer (80), the entry's B-tree node (736) with three keys'
    // blocks (3 * 32), the name's and type's blocks (64) and the list's
    // three-slot buffer and blocks (208 + 96), held once and 7 more times
    // while its Task runs. Before Q is bound, P's table is the largest, and
    // the total is well under this.
    let q = 64 + 80 + (736 + 3 * 32) + 64 + (208 + 96);
    assert_eq!(q, 1344);
    let total = 2 * 12 * 64 + 64 + 8 * q;
    assert_eq!(total, 12352);
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total - 1));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), report);
    assert_eq!(
        run.failure(),
        format!(
            "Step 'L[0].Q' failed in its remaining group:\n{}",
            expected(&[(
                "steps[0] -> loop -> steps[1]",
                &format!(
                    "Loop 'L': the loop variable and loop output values of iteration 0, with the symbol tables of its body Step instances so far, take {total} bytes of memory, counting each copy this implementation holds, over its limit of {} bytes.",
                    total - 1
                )
            )])
        )
    );
    // In iteration 1 P reports 4, and Q's list is one element longer: a
    // four-slot buffer (272) and four blocks.
    let q1 = q - (208 + 96) + (272 + 128);
    let total1 = 2 * 12 * 64 + 64 + 8 * q1;
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), report);
    assert_eq!(
        run.failure(),
        format!(
            "Step 'L[1].Q' failed in its remaining group:\n{}",
            expected(&[(
                "steps[0] -> loop -> steps[1]",
                &format!(
                    "Loop 'L': the loop variable and loop output values of iteration 1, with the symbol tables of its body Step instances so far, take {total1} bytes of memory, counting each copy this implementation holds, over its limit of {total} bytes."
                )
            )])
        )
    );
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total1));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), report);
    assert_eq!(run.result().iterations, 2);
}

#[test]
fn loop_memory_limit_counts_a_null_last_output_at_job_creation() {
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: V, type: 'LIST[INT]', initial: '{{[1, 2]}}', next: '{{Loop.V}}'}
    until: 'true'
    maxIterations: 1
",
            "  outputVariables:\n  - {name: O, type: INT, collect: LAST, value: '{{1}}'}\n",
            "",
        ),
    );
    // V's [1, 2], and O's null, a slot in 12 copies.
    let total = int_list_memory(2) + 12 * 64;
    let err = Fixture::with_limits(&tpl, &[], memory_limit(total - 1))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[("steps[0]", &memory_message(total, total - 1))])
    );
    Fixture::with_limits(&tpl, &[], memory_limit(total)).job();
}

#[test]
fn loop_memory_limit_counts_each_boundary_value_in_place_of_the_one_it_replaces() {
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: V, type: 'LIST[INT]', initial: '{{[]}}', next: '{{[1, 2]}}'}
    until: 'Loop.Iteration >= 1'
    maxIterations: 3
",
            "  outputVariables:\n  - {name: O, type: 'LIST[INT]', collect: LAST, value: '{{[1, 2, 3]}}'}\n",
            "",
        ),
    );
    // Before the boundary: V's `[]` and O's `null` each take a slot.
    let (empty, null) = (int_list_memory(0), 12 * 64);
    assert_eq!(empty + null, 1536);
    // After the outputs, O's [1, 2, 3] replaces its null.
    let outputs = empty + int_list_memory(3);
    // After `next`, V's [1, 2] replaces its [].
    let next = int_list_memory(2) + int_list_memory(3);
    assert_eq!((outputs, next), (4032, 5760));
    let failure = |limit: usize, total: usize| {
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the size of its values:\n{}",
            expected(&[("steps[0]", &memory_message(total, limit))])
        )
    };
    for (limit, total) in [(outputs - 1, outputs), (next - 1, next)] {
        let fx = Fixture::with_limits(&tpl, &[], memory_limit(limit));
        let job = fx.job();
        let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
        assert_eq!(run.failure(), failure(limit, total));
    }
    // With room for W's table, `[]` (a slot held 8 times), at iteration 1's
    // start, both iterations run: the second boundary replaces each value
    // with one of the same size.
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(next + 8 * 64));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(run.result().iterations, 2);
}

/// Concatenating gives the element a 48-byte buffer for its 25 bytes; the
/// loop shrinks it to its text before storing it, so it is counted as a
/// 48-byte block (the 25 bytes, a header and rounding), not the 64 its
/// spare capacity took.
#[test]
fn loop_memory_limit_counts_a_list_strings_buffer() {
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: A, type: 'LIST[STRING]', initial: \"{{['xxxxxxxxxxxxxxxxxxxxxxxx' + 'y']}}\", next: '{{Loop.A}}'}
    until: 'true'
    maxIterations: 1
",
            "",
            "",
        ),
    );
    let total = 12 * (64 + 80 + 48);
    let err = Fixture::with_limits(&tpl, &[], memory_limit(total - 1))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[("steps[0]", &memory_message(total, total - 1))])
    );
    Fixture::with_limits(&tpl, &[], memory_limit(total)).job();
}

#[test]
fn loop_memory_limits_error_comes_first_when_both_limits_are_exceeded() {
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: A, type: 'LIST[INT]', initial: '{{[1, 2]}}', next: '{{Loop.A}}'}
    until: 'true'
    maxIterations: 1
",
            "",
            "",
        ),
    );
    // `[1,2]` is 5 bytes as JSON, over 4; and 2,496 in memory, over 2,495.
    let limits = CallerLimits {
        max_loop_value_bytes: Some(4),
        max_loop_memory_bytes: Some(2495),
        ..Default::default()
    };
    let err = Fixture::with_limits(&tpl, &[], limits)
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[("steps[0]", &memory_message(2496, 2495))])
    );
}

#[test]
fn loop_memory_limits_error_comes_first_at_a_boundary() {
    // As in `..._in_place_of_the_one_it_replaces`: after the outputs the
    // values are 4,032 bytes in memory and V `[]` and O `[1,2,3]` 9 as JSON;
    // after `next`, 5,760 and V `[1,2]` and O 12. Over 11 as JSON and 5,759
    // in memory, `next` is over both, and the memory error comes first.
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: V, type: 'LIST[INT]', initial: '{{[]}}', next: '{{[1, 2]}}'}
    until: 'Loop.Iteration >= 1'
    maxIterations: 3
",
            "  outputVariables:\n  - {name: O, type: 'LIST[INT]', collect: LAST, value: '{{[1, 2, 3]}}'}\n",
            "",
        ),
    );
    let failure = |message: String| {
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the size of its values:\n{}",
            expected(&[("steps[0]", &message)])
        )
    };
    let limits = |json: usize, memory: usize| CallerLimits {
        max_loop_value_bytes: Some(json),
        max_loop_memory_bytes: Some(memory),
        ..Default::default()
    };
    let run = |limits: CallerLimits| {
        let fx = Fixture::with_limits(&tpl, &[], limits);
        let job = fx.job();
        run_loop(&fx, &job, "L", &StepInputs::new(), nothing)
            .failure()
            .to_string()
    };
    assert_eq!(run(limits(11, 5759)), failure(memory_message(5760, 5759)));
    // After the outputs, both over: 4,032 over 4,031 and 9 over 8.
    assert_eq!(run(limits(8, 4031)), failure(memory_message(4032, 4031)));
}

#[test]
fn loop_memory_errors_name_the_loops_entry_and_iteration() {
    // L is entry 1. V is `[]` until iteration 1 makes it `[1, 2]`, and
    // iteration 2 `[1, 2, 3]`; B's table, `[]`, is a slot held 8 times.
    let tpl = template(
        "",
        &format!(
            "- name: S
  {SCRIPT}
- name: L
  loop:
    variables:
    - {{name: V, type: 'LIST[INT]', initial: '{{{{[]}}}}', next: \"{{{{[1, 2] if Loop.Iteration == 0 else [1, 2, 3]}}}}\"}}
    until: 'Loop.Iteration >= 2'
    maxIterations: 3
    steps:
{}",
            body_step("B", "")
        ),
    );
    let table = 8 * 64;
    let message = |what: String, total: usize, limit: usize| {
        format!(
            "Loop 'L': {what} take {total} bytes of memory, counting each copy this implementation holds, over its limit of {limit} bytes."
        )
    };
    // After `initial`, at steps[1].
    let err = Fixture::with_limits(&tpl, &[], memory_limit(767))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[("steps[1]", &memory_message(768, 767))])
    );
    let run = |limit: usize| {
        let fx = Fixture::with_limits(&tpl, &[], memory_limit(limit));
        let job = fx.job();
        run_loop(&fx, &job, "L", &StepInputs::new(), nothing)
            .failure()
            .to_string()
    };
    // As iteration 1's instance is bound: [1, 2] and B's table.
    let start = int_list_memory(2) + table;
    assert_eq!(
        run(start - 1),
        format!(
            "Step 'L[1].B' failed in its remaining group:\n{}",
            expected(&[(
                "steps[1] -> loop -> steps[0]",
                &message(
                    "the loop variable and loop output values of iteration 1, with the symbol tables of its body Step instances so far,".to_string(),
                    start,
                    start - 1
                )
            )])
        )
    );
    // At iteration 1's boundary: [1, 2, 3].
    let next = int_list_memory(3);
    assert_eq!(
        run(next - 1),
        format!(
            "Loop 'L' failed at the boundary of iteration 1, in the size of its values:\n{}",
            expected(&[("steps[1]", &memory_message(next, next - 1))])
        )
    );
}

#[test]
fn loop_memory_limit_is_checked_after_each_output_and_each_next() {
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: A, type: 'LIST[INT]', initial: '{{[]}}', next: '{{[1, 2]}}'}
    - {name: B, type: 'LIST[INT]', initial: '{{[]}}', next: '{{[1]}}'}
    until: 'Loop.Iteration >= 1'
    maxIterations: 3
",
            "  outputVariables:
  - {name: O, type: 'LIST[INT]', collect: LAST, value: '{{[1, 2, 3]}}'}
  - {name: P, type: 'LIST[INT]', collect: LAST, value: '{{[1]}}'}
",
            "",
        ),
    );
    // Before the boundary: A's and B's `[]` and O's and P's null, a slot
    // each in 12 copies. Each new value replaces one of them in turn.
    let start = 4 * 12 * 64;
    let after_o = start - 12 * 64 + int_list_memory(3);
    let after_p = after_o - 12 * 64 + int_list_memory(1);
    let after_a = after_p - int_list_memory(0) + int_list_memory(2);
    assert_eq!((after_o, after_a), (5568, 8256));
    let failure = |limit: usize, total: usize| {
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the size of its values:\n{}",
            expected(&[("steps[0]", &memory_message(total, limit))])
        )
    };
    // O takes it over before P is evaluated, and A before B.
    for total in [after_o, after_a] {
        let fx = Fixture::with_limits(&tpl, &[], memory_limit(total - 1));
        let job = fx.job();
        let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
        assert_eq!(run.failure(), failure(total - 1, total));
    }
}

#[test]
fn loop_memory_limit_counts_an_append_output_as_it_grows() {
    let tpl = template(
        "",
        &single_loop(
            "    until: 'Loop.Iteration >= 2'
    maxIterations: 3
",
            "  outputVariables:\n  - {name: H, type: 'LIST[INT]', collect: APPEND, value: '{{1}}'}\n",
            "",
        ),
    );
    // H grows from `[]` to `[1, 1, 1]`, each list in place of the last; W's
    // table, `[]`, is a slot held 8 times as each iteration starts.
    let total = int_list_memory(3);
    assert!(int_list_memory(2) + 8 * 64 < total);
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total - 1));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 2, in the size of its values:\n{}",
            expected(&[("steps[0]", &memory_message(total, total - 1))])
        )
    );
}

#[test]
fn a_loop_variables_constraints_are_checked_before_the_memory_limit() {
    let tpl = template(
        "parameterDefinitions:\n- {name: Start, type: INT}\n- {name: Count, type: INT}\n",
        &single_loop(
            "    variables:
    - {name: V, type: INT, initial: '{{Param.Start}}', next: '{{Loop.V}}', maxValue: 2}
    - {name: W, type: 'LIST[INT]', initial: '{{[1]}}', next: '{{[1] * Param.Count}}', maxLength: 2}
    until: 'Loop.Iteration >= 1'
    maxIterations: 3
",
            "",
            "",
        ),
    );
    // V's 5 is over its maximum, and over a memory limit of 767.
    let err = Fixture::with_limits(&tpl, &[("Start", "5"), ("Count", "1")], memory_limit(767))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'V': value 5 exceeds maximum 2\n  {{Param.Start}}"
        )])
    );
    // W's next `[1, 1, 1]` is over its maxLength, and V's 1 and it (4,032
    // bytes) over a memory limit that fits V and W's `[1]` with W's table.
    let limit = 12 * 64 + int_list_memory(3) - 1;
    assert!(12 * 64 + int_list_memory(1) + 8 * 64 <= limit);
    let fx = Fixture::with_limits(&tpl, &[("Start", "1"), ("Count", "3")], memory_limit(limit));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the next of loop variable 'W':\n{}",
            expected(&[(
                "steps[0] -> loop -> variables[1] -> next",
                "Loop variable 'W': list length 3 exceeds maximum 2\n  {{[1] * Param.Count}}"
            )])
        )
    );
}

#[test]
fn a_loop_outputs_constraints_are_checked_before_the_memory_limit() {
    // O's `[1, 2, 3]` is over its maxLength and over the memory limit, which
    // fits the values before the boundary and W's table. O fails first, so H
    // is never reached here; the next test checks an APPEND output.
    let tpl = template(
        "",
        &single_loop(
            "    until: 'Loop.Iteration >= 1'
    maxIterations: 3
",
            "  outputVariables:
  - {name: O, type: 'LIST[INT]', collect: LAST, value: \"{{[1, 2, 3] if Loop.Iteration == 1 else []}}\", maxLength: 2}
  - {name: H, type: 'LIST[INT]', collect: APPEND, value: '{{1}}', maxLength: 1}
",
            "",
        ),
    );
    let run = |limit: usize| {
        let fx = Fixture::with_limits(&tpl, &[], memory_limit(limit));
        let job = fx.job();
        run_loop(&fx, &job, "L", &StepInputs::new(), nothing)
            .failure()
            .to_string()
    };
    // Iteration 1 starts with O `[]` and H `[1]`; then O's `[1, 2, 3]`
    // would take 4,992 bytes, over a limit of 4,991.
    let limit = int_list_memory(0) + int_list_memory(1) + 8 * 64;
    assert!(int_list_memory(3) + int_list_memory(1) > limit);
    assert_eq!(
        run(limit),
        format!(
            "Loop 'L' failed at the boundary of iteration 1, in the value of loop output 'O':\n{}",
            expected(&[(
                "steps[0] -> outputVariables[0] -> value",
                "Loop output 'O': list length 3 exceeds maximum 2\n  {{[1, 2, 3] if Loop.Iteration == 1 else []}}"
            )])
        )
    );
}

#[test]
fn an_append_outputs_max_length_is_checked_before_the_memory_limit() {
    let tpl = template(
        "",
        &single_loop(
            "    until: 'Loop.Iteration >= 1'
    maxIterations: 3
",
            "  outputVariables:\n  - {name: H, type: 'LIST[INT]', collect: APPEND, value: '{{1}}', maxLength: 1}\n",
            "",
        ),
    );
    // Iteration 1 starts with H `[1]` and W's table; H's `[1, 1]` is over
    // its maxLength and over this limit.
    let limit = int_list_memory(1) + 8 * 64;
    assert!(int_list_memory(2) > limit);
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(limit));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 1, in the value of loop output 'H':\n{}",
            expected(&[(
                "steps[0] -> outputVariables[0] -> value",
                "Loop output 'H': list length 2 exceeds maximum 1\n  {{1}}"
            )])
        )
    );
}

#[test]
fn the_first_body_step_instance_over_the_memory_limit_fails() {
    // W1's table holds `Loop.V` and y, 2,336 bytes (as in
    // `..._counts_the_body_step_instances_symbol_tables`); W2's, `[]`, a
    // slot. W1, bound first, takes the loop over the limit.
    let tpl = template(
        "",
        "- name: L
  loop:
    variables:
    - {name: V, type: INT, initial: '{{3}}', next: '{{Loop.V}}'}
    until: 'true'
    maxIterations: 1
    steps:
    - name: W1
      let: ['y = [1] * Loop.V']
      script:
        actions:
          onRun:
            command: echo
            args: ['{{y}}']
    - name: W2
      script:
        actions:
          onRun:
            command: echo
",
    );
    let total = 12 * 64 + 8 * 2336;
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total - 1));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Step 'L[0].W1' failed in its remaining group:\n{}",
            expected(&[(
                "steps[0] -> loop -> steps[0]",
                &format!(
                    "Loop 'L': the loop variable and loop output values of iteration 0, with the symbol tables of its body Step instances so far, take {total} bytes of memory, counting each copy this implementation holds, over its limit of {} bytes.",
                    total - 1
                )
            )])
        )
    );
}

#[test]
fn a_loop_memory_error_is_one_byte_over_a_one_byte_limit() {
    let tpl = template(
        "",
        &single_loop(
            "    variables:
    - {name: V, type: INT, initial: '{{1}}', next: '{{Loop.V}}'}
    until: 'true'
    maxIterations: 1
",
            "",
            "",
        ),
    );
    let err = Fixture::with_limits(&tpl, &[], memory_limit(1))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[(
            "steps[0]",
            "Loop 'L': its loop variable and loop output values take 768 bytes of memory, counting each copy this implementation holds, over its limit of 1 byte."
        )])
    );
}

#[test]
fn a_loop_memory_error_at_an_output_names_the_loops_entry() {
    let tpl = template(
        "",
        &format!(
            "- name: S
  {SCRIPT}
- name: L
  loop:
    until: 'true'
    maxIterations: 1
    steps:
{}  outputVariables:
  - {{name: O, type: 'LIST[INT]', collect: LAST, value: '{{{{[1, 2, 3]}}}}'}}
",
            body_step("B", "")
        ),
    );
    let total = int_list_memory(3);
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(total - 1));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the size of its values:\n{}",
            expected(&[("steps[1]", &memory_message(total, total - 1))])
        )
    );
}

#[test]
fn loop_memory_limit_counts_a_floats_kept_spelling() {
    // F keeps its 33-character spelling, a 48-byte block; the sum keeps
    // none.
    let tpl = template(
        "parameterDefinitions:\n- {name: F, type: FLOAT, default: '1.5000000000000000000000000000000'}\n",
        &single_loop(
            "    variables:
    - {name: A, type: 'LIST[FLOAT]', initial: '{{[Param.F, 1.0 + 1.5]}}', next: '{{Loop.A}}'}
    until: 'true'
    maxIterations: 1
",
            "",
            "",
        ),
    );
    let total = 12 * (64 + 144 + 48);
    let err = Fixture::with_limits(&tpl, &[], memory_limit(total - 1))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        expected(&[("steps[0]", &memory_message(total, total - 1))])
    );
    Fixture::with_limits(&tpl, &[], memory_limit(total)).job();
}

// ── Inputs, consumption, and caller errors ────────────────────────

#[test]
fn add_loop_producer_types_outputs_and_checks_state() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    while: 'Loop.Iteration < 1'\n    maxIterations: 3\n",
                "  outputVariables:
  - {name: P, type: PATH, collect: LAST, value: \"{{'/a/b'}}\"}
  - {name: 'N', type: INT, collect: LAST, value: '{{1}}'}
  - {name: H, type: 'LIST[INT]', collect: APPEND, value: '{{1}}'}
",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    let mut values = IndexMap::new();
    values.insert(
        "P".to_string(),
        ExprValue::new_path("/a/b", PathFormat::Posix),
    );
    values.insert("N".to_string(), ExprValue::Null);
    values.insert("H".to_string(), ints(&[1]));
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer(l, LoopProducerState::Succeeded { outputs: &values })
        .unwrap();
    // A path-typed output is held only in its Raw form, and derived on the
    // worker host.
    assert_eq!(inputs.get("Steps.L.Output.P"), None);
    assert!(inputs.is_concrete("Steps.L.Output.P"));
    assert_eq!(
        inputs.get("Steps.L.RawOutput.P"),
        Some(&ExprValue::new_path("/a/b", PathFormat::Posix))
    );
    assert_eq!(inputs.get("Steps.L.Output.N"), Some(&ExprValue::Null));
    assert_eq!(inputs.get("Steps.L.Output.H"), Some(&ints(&[1])));
    let err = |state: LoopProducerState<'_>,
               values_override: Option<IndexMap<String, ExprValue>>| {
        let mut inputs = StepInputs::new();
        let v = values_override.unwrap_or_else(|| values.clone());
        let state = match state {
            LoopProducerState::Succeeded { .. } => LoopProducerState::Succeeded { outputs: &v },
            s => s,
        };
        inputs.add_loop_producer(l, state).unwrap_err().to_string()
    };
    assert_eq!(
        err(LoopProducerState::Skipped, None),
        "Compatibility error: loop 'L' is not skipped, so it cannot be added as a skipped producer."
    );
    let mut missing = values.clone();
    missing.shift_remove("H");
    assert_eq!(
        err(
            LoopProducerState::Succeeded { outputs: &values },
            Some(missing)
        ),
        "Compatibility error: loop 'L' has no value for output 'H'."
    );
    let mut bad = values.clone();
    bad.insert("N".into(), ExprValue::String("x".into()));
    assert_eq!(
        err(LoopProducerState::Succeeded { outputs: &values }, Some(bad)),
        "Compatibility error: loop 'L': output 'N' does not convert to INT: Cannot convert 'x' to int: invalid digit found in string"
    );
    let mut null_append = values.clone();
    null_append.insert("H".into(), ExprValue::Null);
    assert_eq!(
        err(LoopProducerState::Succeeded { outputs: &values }, Some(null_append)),
        "Compatibility error: loop 'L': APPEND output 'H' is null; a loop that succeeded has a list."
    );
    let mut extra = values.clone();
    extra.insert("Typo".into(), ExprValue::Int(1));
    assert_eq!(
        err(
            LoopProducerState::Succeeded { outputs: &values },
            Some(extra)
        ),
        "Compatibility error: loop 'L' has a value for 'Typo', which is not an output of the loop."
    );
    let mut unresolved = values.clone();
    unresolved.insert("N".into(), ExprValue::unresolved(ExprType::INT));
    assert_eq!(
        err(LoopProducerState::Succeeded { outputs: &values }, Some(unresolved)),
        "Compatibility error: loop 'L': output 'N' is unresolved; an output value must be concrete."
    );
}

#[test]
fn a_given_loop_leaves_outputs_it_lacks_unknown() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    while: 'Loop.Iteration < 1'\n    maxIterations: 3\n",
                "  outputVariables:
  - {name: 'N', type: INT, collect: LAST, value: '{{1}}'}
  - {name: H, type: 'LIST[INT]', collect: APPEND, value: '{{1}}'}
",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    let mut values = IndexMap::new();
    values.insert("N".to_string(), ExprValue::Int(4));
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer(l, LoopProducerState::Given { outputs: &values })
        .unwrap();
    assert_eq!(inputs.get("Steps.L.Output.N"), Some(&ExprValue::Int(4)));
    assert!(!inputs.is_concrete("Steps.L.Output.H"));
    assert!(!inputs.is_concrete("Steps.L.RawOutput.H"));
    // The values given are checked as under Succeeded.
    values.insert("H".to_string(), ExprValue::Null);
    assert_eq!(
        inputs
            .add_loop_producer(l, LoopProducerState::Given { outputs: &values })
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L': APPEND output 'H' is null; an APPEND output is a list."
    );
}

#[test]
fn expression_inputs_list_the_steps_symbols_each_expression_reads() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: P
  outputVariables:
  - {{name: V, type: INT}}
  {SCRIPT}
- name: L
  dependencies:
  - dependsOn: P
  enableIf: 'Steps.P.Output.V > 0'
  loop:
    variables:
    - {{name: 'N', type: INT, initial: '{{{{Steps.P.Output.V}}}}', next: '{{{{Steps.W.Output.X + Steps.P.Output.V}}}}'}}
    until: 'Steps.W.Output.X > 1 or Steps.W.Output.X < 0'
    maxIterations: 3
    steps:
{}  outputVariables:
  - {{name: O, type: INT, collect: LAST, value: '{{{{Loop.N}}}}'}}
",
                body_step("W", "      outputVariables:\n      - {name: X, type: INT}\n")
            ),
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    let inputs = |e: LoopExpression| l.expression_inputs(&fx.jt, &e).unwrap();
    assert_eq!(inputs(LoopExpression::EnableIf), ["Steps.P.Output.V"]);
    assert_eq!(
        inputs(LoopExpression::Initial("N".into())),
        ["Steps.P.Output.V"]
    );
    assert_eq!(
        inputs(LoopExpression::Next("N".into())),
        ["Steps.P.Output.V", "Steps.W.Output.X"]
    );
    assert_eq!(inputs(LoopExpression::Until), ["Steps.W.Output.X"]);
    assert!(inputs(LoopExpression::While).is_empty());
    assert!(inputs(LoopExpression::OutputValue("O".into())).is_empty());
    assert_eq!(
        l.expression_inputs(&fx.jt, &LoopExpression::Next("Q".into()))
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L' has no variable 'Q'."
    );
}

#[test]
fn loop_functions_refuse_caller_errors() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:\n    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N}}'}\n    until: 'false'\n    maxIterations: 2\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let start = |job: &Job, index: usize, progress: &LoopProgress| {
        let e = start_iteration(
            &fx.jt,
            &fx.params,
            &fx.ctx,
            job,
            index,
            progress,
            &StepInputs::new(),
            0,
        )
        .unwrap_err();
        assert!(e.is_caller_error());
        e.errors[0].to_string()
    };
    assert_eq!(
        start(&job, 1, &progress),
        "Compatibility error: the Job has 1 loop, so it has no loop 1."
    );
    let past = LoopProgress {
        iteration: 2,
        ..progress.clone()
    };
    assert_eq!(
        start(&job, 0, &past),
        "Compatibility error: loop 'L' has maxIterations 2, so it has no iteration 2."
    );
    let no_values = LoopProgress {
        values: IndexMap::new(),
        ..progress.clone()
    };
    assert_eq!(
        start(&job, 0, &no_values),
        "Compatibility error: the progress of loop 'L' has no value for variable 'N'; pass the progress the loop functions returned."
    );
    let e = end_without_iterations(&fx.jt, &job, 0, 0).unwrap_err();
    assert!(e.is_caller_error());
    assert_eq!(
        e.to_string(),
        "Ending loop 'L' without iterations was refused, in its arguments:\n\
         Compatibility error: loop 'L' is not a bound loop whose first while is false."
    );
    // A boundary that reads a body Step not in the inputs.
    let fx2 = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    until: 'Steps.W.Output.X > 0'
    maxIterations: 2
    steps:
{}",
                body_step(
                    "W",
                    "      outputVariables:\n      - {name: X, type: INT}\n"
                )
            ),
        ),
        &[],
    );
    let job2 = fx2.job();
    let p2 = LoopProgress::new(&job2.loops[0]).unwrap();
    let e = evaluate_iteration_boundary(
        &fx2.jt,
        &fx2.params,
        &fx2.ctx,
        &job2,
        0,
        &p2,
        &StepInputs::new(),
    )
    .unwrap_err();
    assert!(e.is_caller_error());
    assert_eq!(
        e.errors[0].to_string(),
        "Compatibility error: loop 'L' reads 'Steps.W.Output.X' at its iteration boundary, which is not concrete in the given inputs."
    );
    // advance_body_step_binding with the wrong iteration.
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
    let next = LoopProgress {
        iteration: 1,
        ..progress.clone()
    };
    let e = advance_body_step_binding(
        &fx.jt,
        &fx.params,
        &fx.ctx,
        &job,
        0,
        &next,
        &it,
        0,
        &StepInputs::new(),
        0,
    )
    .unwrap_err();
    assert!(e.is_caller_error());
    // A caller error about the iteration is the loop's, not the instance's.
    assert_eq!(e.subject, BindingSubject::Loop);
    assert_eq!(e.step, "L");
    assert_eq!(
        e.errors[0].to_string(),
        "Compatibility error: the iteration is L[0], but the progress is of loop 'L' at iteration 1."
    );
    // A progress past maxIterations, and a body index past the body, are
    // caller errors about the loop too.
    let body_err = |progress: &LoopProgress, body_index| {
        let e = advance_body_step_binding(
            &fx.jt,
            &fx.params,
            &fx.ctx,
            &job,
            0,
            progress,
            &it,
            body_index,
            &StepInputs::new(),
            0,
        )
        .unwrap_err();
        assert_eq!((e.subject, e.step.as_str()), (BindingSubject::Loop, "L"));
        e.to_string()
    };
    let past = LoopProgress {
        iteration: 2,
        ..progress.clone()
    };
    assert_eq!(
        body_err(&past, 0),
        "Binding loop 'L' was refused in its enablement group:\nCompatibility error: loop 'L' has maxIterations 2, so it has no iteration 2."
    );
    assert_eq!(
        body_err(&progress, 7),
        "Binding loop 'L' was refused in its enablement group:\nCompatibility error: loop 'L' has 1 body Steps, so it has no body Step 7."
    );
    // advance_step_binding maps a Job Step index past a loop.
    let fx3 = Fixture::new(
        &template(
            "",
            &format!(
                "{}- name: C
  dependencies:
  - dependsOn: L
  parameterSpace:
    taskParameterDefinitions:
    - {{name: X, type: INT, range: '{{{{Steps.L.Output.O}}}}'}}
  {SCRIPT}
",
                single_loop(
                    "    until: 'true'\n    maxIterations: 2\n",
                    "  outputVariables:\n  - {name: O, type: 'LIST[INT]', collect: APPEND, value: '{{5}}'}\n",
                    ""
                )
            ),
        ),
        &[],
    );
    let job3 = fx3.job();
    assert_eq!(index(&job3, "C"), 0);
    let run = run_loop(&fx3, &job3, "L", &StepInputs::new(), nothing);
    let c = advance_step_binding(
        &fx3.jt,
        &fx3.params,
        &fx3.ctx,
        &job3,
        0,
        &with_loop(&job3, "L", run.result()),
        0,
    )
    .unwrap();
    assert_eq!(c.tasks_known(), Some(1));
}

// ── Iteration start, without the driver ───────────────────────────
//
// `run_loop` advances every pending instance with full inputs, so it would
// hide an instance that `start_iteration` leaves pending; these inspect
// `start_iteration`'s own result.

/// The body Step `W` with a script, at body indentation.
const W: &str = "    - name: W
      script:
        actions:
          onRun:
            command: echo
";

/// A loop `L` that runs once, with this body, and nothing else.
fn body_loop(body: &str) -> String {
    template(
        "",
        &format!("- name: L\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n{body}"),
    )
}

/// `start_iteration` of iteration 0 of loop 0, with no inputs.
fn start0(fx: &Fixture) -> Result<openjd_model::job::LoopIteration, BindingError> {
    let job = fx.job();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    start_iteration(
        &fx.jt,
        &fx.params,
        &fx.ctx,
        &job,
        0,
        &progress,
        &StepInputs::new(),
        0,
    )
}

/// A body Step instance whose remaining group fails in `start_iteration`,
/// right after its Task enumeration group, fails the loop with no instance
/// kept: the iteration is not created, so `known_before_failure` is `None`.
#[test]
fn start_iteration_keeps_no_instance_whose_tasks_were_known() {
    let fx = Fixture::new(
        &body_loop(
            "    - name: W
      parameterSpace:
        taskParameterDefinitions:
        - {name: I, type: INT, range: [7, 8]}
      stepEnvironments:
      - name: E
        enableIf: \"fail('no env') if Loop.Iteration == 0 else true\"
        script: {actions: {onEnter: {command: echo}}}
      script:
        actions:
          onRun:
            command: echo
",
        ),
        &[],
    );
    let e = start0(&fx).unwrap_err();
    assert!(e.known_before_failure.is_none(), "{e:?}");
    assert_eq!(
        binding_error(e),
        (
            "L[0].W".to_string(),
            MaterializationGroup::Remaining,
            expected(&[(
                "steps[0] -> loop -> steps[0] -> stepEnvironments[0] -> enableIf",
                "could not be evaluated: no env\n  fail('no env') if Loop.Iteration == 0 else true\n  ^~~~~~~~~~~~~~"
            )])
        )
    );
}

const SKIPPED_A: &str = "    - name: A
      enableIf: 'Loop.Iteration < 0'
      outputVariables:
      - {name: X, type: INT}
      script:
        actions:
          onRun:
            command: echo
";

const B_READS_A: &str = "    - name: B
      dependencies:
      - dependsOn: A
      enableIf: 'Steps.A.Output.X == null'
      script:
        actions:
          onRun:
            command: echo
";

#[test]
fn start_iteration_makes_a_skipped_instance_concrete_for_its_dependents() {
    let it = start0(&Fixture::new(
        &body_loop(&format!("{SKIPPED_A}{B_READS_A}")),
        &[],
    ))
    .unwrap();
    assert!(matches!(it.steps[0].binding, StepBinding::Skipped));
    assert!(matches!(it.steps[1].binding, StepBinding::Bound));
}

#[test]
fn start_iteration_binds_in_body_dependency_order_and_returns_body_order() {
    // B comes first in the body but depends on A.
    let it = start0(&Fixture::new(
        &body_loop(&format!("{B_READS_A}{SKIPPED_A}")),
        &[],
    ))
    .unwrap();
    let names: Vec<&str> = it.steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["B", "A"]);
    assert!(matches!(it.steps[0].binding, StepBinding::Bound));
    assert_eq!(it.instance_name(0).as_deref(), Some("L[0].B"));
    assert_eq!(it.instance_name(2), None);
}

#[test]
fn start_iteration_makes_known_tasks_concrete_down_a_chain() {
    let body = |name: &str, range: &str, dep: Option<&str>| {
        let deps = dep.map_or(String::new(), |d| {
            format!("      dependencies:\n      - dependsOn: {d}\n")
        });
        format!(
            "    - name: {name}\n{deps}      parameterSpace:\n        taskParameterDefinitions:\n        - {{name: F, type: INT, range: '{range}'}}\n      script:\n        actions:\n          onRun:\n            command: echo\n"
        )
    };
    let it = start0(&Fixture::new(
        &body_loop(&format!(
            "{}{}{}",
            body("A", "1-3", None),
            body("B", "{{Steps.A.TaskParam.F}}", Some("A")),
            body("C", "{{Steps.B.TaskParam.F[1:]}}", Some("B")),
        )),
        &[],
    ))
    .unwrap();
    let tasks: Vec<Option<u64>> = it.steps.iter().map(|s| s.tasks_known()).collect();
    assert_eq!(tasks, [Some(3), Some(3), Some(2)]);
}

/// A body Step that reads the `TaskParam` of a body producer whose Tasks are
/// not known yet stays pending on it, rather than the producer being added
/// as one whose Tasks are known.
#[test]
fn start_iteration_leaves_a_consumer_of_a_pending_producers_task_params_pending() {
    let it = start0(&Fixture::new(
        &body_loop(
            "    - name: S0
      outputVariables:
      - {name: Num, type: INT}
      script:
        actions:
          onRun:
            command: echo
    - name: A
      dependencies:
      - dependsOn: S0
      parameterSpace:
        taskParameterDefinitions:
        - {name: F, type: INT, range: '1-{{Steps.S0.Output.Num}}'}
      script:
        actions:
          onRun:
            command: echo
    - name: B
      dependencies:
      - dependsOn: A
      parameterSpace:
        taskParameterDefinitions:
        - {name: F, type: INT, range: '{{Steps.A.TaskParam.F}}'}
      script:
        actions:
          onRun:
            command: echo
",
        ),
        &[],
    ))
    .unwrap();
    let tasks: Vec<Option<u64>> = it.steps.iter().map(|s| s.tasks_known()).collect();
    assert_eq!(tasks, [Some(1), None, None]);
}

#[test]
fn start_iteration_counts_each_instance_toward_max_task_count() {
    let r = |n: &str| {
        format!("    - name: {n}\n      parameterSpace:\n        taskParameterDefinitions:\n        - {{name: F, type: INT, range: '1-3'}}\n      script:\n        actions:\n          onRun:\n            command: echo\n")
    };
    let fx = Fixture::with_limits(
        &body_loop(&format!("{}{}", r("R1"), r("R2"))),
        &[],
        CallerLimits {
            max_task_count: Some(5),
            ..Default::default()
        },
    );
    assert_eq!(
        binding_error(start0(&fx).unwrap_err()),
        (
            "L[0].R2".to_string(),
            MaterializationGroup::TaskEnumeration,
            expected(&[(
                "steps[0] -> loop -> steps[1]",
                "Total task count (6) exceeds caller limit of 5: Step 'L[0].R2' has 3 Tasks, and the Steps whose Tasks are known before it have 3."
            )])
        )
    );
}

#[test]
fn start_iteration_total_is_exact_beyond_u64() {
    // R1 and R2 have (2^63 - 1) * 2 Tasks each, so their total, 2^65 - 4,
    // is past u64::MAX; a saturating u64 total would pass a u64::MAX limit.
    let r = |n: &str| {
        format!("    - name: {n}\n      parameterSpace:\n        taskParameterDefinitions:\n        - {{name: A, type: INT, range: '1-9223372036854775807'}}\n        - {{name: B, type: INT, range: [1, 2]}}\n      script:\n        actions:\n          onRun:\n            command: echo\n")
    };
    let fx = Fixture::with_limits(
        &body_loop(&format!("{}{}", r("R1"), r("R2"))),
        &[],
        CallerLimits {
            max_task_count: Some(u64::MAX),
            ..Default::default()
        },
    );
    assert_eq!(
        binding_error(start0(&fx).unwrap_err()),
        (
            "L[0].R2".to_string(),
            MaterializationGroup::TaskEnumeration,
            expected(&[(
                "steps[0] -> loop -> steps[1]",
                "Total task count (36893488147419103228) exceeds caller limit of 18446744073709551615: Step 'L[0].R2' has 18446744073709551614 Tasks, and the Steps whose Tasks are known before it have 18446744073709551614."
            )])
        )
    );
}

#[test]
fn body_step_host_requirement_errors_name_the_body_path() {
    let fx = Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: A, type: STRING, default: 'bad name'}\n",
            &format!(
                "- name: L\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n{W}{}",
                "    - name: C
      hostRequirements:
        attributes:
        - {name: 'attr.{{Param.A}}', anyOf: [x]}
      script:
        actions:
          onRun:
            command: echo
"
            ),
        ),
        &[],
    );
    assert_eq!(
        binding_error(start0(&fx).unwrap_err()),
        (
            "L[0].C".to_string(),
            MaterializationGroup::HostSelection,
            expected(&[(
                "steps[0] -> loop -> steps[1] -> hostRequirements -> attributes[0]",
                "name 'attr.bad name' does not match capability name pattern."
            )])
        )
    );
}

#[test]
fn top_level_step_after_a_loop_reports_its_template_path() {
    let fx = Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: A, type: STRING, default: 'bad name'}\n",
            &format!(
                "- name: L\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n{W}- name: C
  hostRequirements:
    attributes:
    - {{name: 'attr.{{{{Param.A}}}}', anyOf: [x]}}
  {SCRIPT}
"
            ),
        ),
        &[],
    );
    assert_eq!(
        fx.create().unwrap_err().to_string(),
        expected(&[(
            "steps[1] -> hostRequirements -> attributes[0]",
            "name 'attr.bad name' does not match capability name pattern."
        )])
    );
}

#[test]
fn raw_loop_of_a_non_path_variable_is_its_value() {
    let fx = Fixture::new(
        &template(
            "",
            "- name: L
  loop:
    variables:
    - {name: 'N', type: INT, initial: '{{7}}', next: '{{Loop.N}}'}
    until: 'true'
    maxIterations: 2
    steps:
    - name: W
      parameterSpace:
        taskParameterDefinitions:
        - {name: F, type: INT, range: '{{[RawLoop.N, Loop.N]}}'}
      script:
        actions:
          onRun:
            command: echo
",
        ),
        &[],
    );
    let it = start0(&fx).unwrap();
    let space = it.steps[0].parameter_space.as_ref().unwrap();
    let fs: Vec<String> = StepParameterSpaceIterator::new(space)
        .unwrap()
        .map(|set| set["F"].value.to_display_string())
        .collect();
    assert_eq!(fs, ["7", "7"]);
}

/// A loop with path variables `Dir` and `Other`, whose body Step `W` has
/// these `args`; the first iteration's `W`.
fn path_instance(args: &str) -> openjd_model::job::Step {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables:
    - {{name: Dir, type: PATH, initial: /src/out, next: '{{{{RawLoop.Dir}}}}'}}
    - {{name: Other, type: PATH, initial: /src/other, next: '{{{{RawLoop.Other}}}}'}}
    until: 'true'
    maxIterations: 2
    steps:
    - name: W
      script:
        actions:
          onRun:
            command: echo
            args: [{args}]
"
            ),
        ),
        &[],
    );
    start0(&fx).unwrap().steps.remove(0)
}

#[test]
fn only_the_path_variables_an_instance_reads_are_stored() {
    for args in ["'{{Loop.Dir}}'", "'{{Loop.Dir.name}}'", "'{{RawLoop.Dir}}'"] {
        let w = path_instance(args);
        let symbols: Vec<&str> = w.path_inputs.iter().map(|p| p.symbol.as_str()).collect();
        assert_eq!(symbols, ["RawLoop.Dir"], "{args}");
        // Stored as a string in the submission form, as the Session expects.
        let json = serde_json::to_value(w.resolved_symtab.as_ref().unwrap()).unwrap();
        let entry = json
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "RawLoop.Dir")
            .unwrap();
        assert_eq!(
            entry,
            &serde_json::json!({"name": "RawLoop.Dir", "type": "string", "value": "/src/out"}),
            "{args}"
        );
    }
    // A literal PATH `initial` is converted to a path.
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    variables:
    - {{name: F, type: FLOAT, initial: '{{{{1}}}}', next: '{{{{Loop.F}}}}'}}
    - {{name: P, type: PATH, initial: /a, next: '{{{{RawLoop.P}}}}'}}
    - {{name: LP, type: 'LIST[PATH]', initial: \"{{{{['/a']}}}}\", next: '{{{{RawLoop.LP}}}}'}}
    until: 'true'
    maxIterations: 2
    steps:
{W}"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let LoopBinding::Bound(b) = &job.loops[0].binding else {
        panic!()
    };
    let types: Vec<String> = b.strands()[0]
        .initial
        .values()
        .map(|v| v.expr_type().to_string())
        .collect();
    assert_eq!(types, ["float", "path", "list[path]"]);
}

#[test]
fn attach_step_inputs_keeps_raw_loop_records_beside_steps_inputs() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: P
  outputVariables:
  - {{name: V, type: INT}}
  {SCRIPT}
- name: L
  dependencies:
  - dependsOn: P
  loop:
    variables:
    - {{name: Dir, type: PATH, initial: /src/out, next: '{{{{RawLoop.Dir}}}}'}}
    until: 'true'
    maxIterations: 2
    steps:
    - name: W
      script:
        actions:
          onRun:
            command: echo
            args: ['{{{{Loop.Dir}}}}', '{{{{Steps.P.Output.V}}}}']
"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let deps = p_succeeded(&job, 3);
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let it = start_iteration(&fx.jt, &fx.params, &fx.ctx, &job, 0, &progress, &deps, 0).unwrap();
    let attached = attach_step_inputs(&it.steps[0], &deps).unwrap();
    assert_eq!(
        attached.path_inputs,
        [PathInput {
            symbol: "RawLoop.Dir".into(),
            ty: ExprType::PATH
        }]
    );
    let st = attached
        .resolved_symtab
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(st.get_value("Steps.P.Output.V"), Some(&ExprValue::Int(3)));
}

// ── Loop binding edges ────────────────────────────────────────────

#[test]
fn a_false_enable_if_evaluates_nothing_else() {
    // maxIterations 0 would fail the bound group.
    let fx = Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: M, type: INT, default: 0}\n",
            &format!("- name: L\n  enableIf: 'Param.M > 0'\n  loop:\n    until: 'true'\n    maxIterations: '{{{{Param.M}}}}'\n    steps:\n{W}"),
        ),
        &[],
    );
    assert!(matches!(fx.job().loops[0].binding, LoopBinding::Skipped));
}

#[test]
fn a_waiting_start_group_names_its_producers() {
    let fx = Fixture::new(
        &after_producer("", "{{Steps.P.Output.V}}", "Loop.N < 2"),
        &[],
    );
    assert_eq!(fx.job().loops[0].input_producers(), ["P"]);
}

#[test]
fn step_name_in_a_loop_enable_if_is_the_loop_name() {
    let fx = Fixture::new(
        &template(
            "",
            &format!("- name: L\n  enableIf: \"Step.Name == 'L'\"\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n{W}"),
        ),
        &[],
    );
    assert!(matches!(fx.job().loops[0].binding, LoopBinding::Bound(_)));
}

#[test]
fn max_iterations_accepts_1_and_1000() {
    for m in [1, 1000] {
        let fx = Fixture::new(
            &template(
                "parameterDefinitions:\n- {name: M, type: INT}\n",
                &format!("- name: L\n  loop:\n    until: 'true'\n    maxIterations: '{{{{Param.M}}}}'\n    steps:\n{W}"),
            ),
            &[("M", &m.to_string())],
        );
        let LoopBinding::Bound(b) = &fx.job().loops[0].binding else {
            panic!()
        };
        assert_eq!(b.max_iterations(), m);
    }
}

// ── The size measurement ──────────────────────────────────────────

/// The size error of a loop with this one variable and these outputs, under
/// `limit`, at Job creation; `None` when it creates.
fn size_err(variable: &str, outputs: &str, limit: usize) -> Option<String> {
    let fx = Fixture::with_limits(
        &template(
            "",
            &format!("- name: L\n  loop:\n    variables:\n    - {variable}\n    until: 'true'\n    maxIterations: 2\n    steps:\n{W}{outputs}"),
        ),
        &[],
        CallerLimits {
            max_loop_value_bytes: Some(limit),
            ..Default::default()
        },
    );
    fx.create().err().map(|e| e.to_string())
}

fn bytes(n: usize) -> String {
    format!("{n} byte{}", if n == 1 { "" } else { "s" })
}

fn size_message(total: usize, limit: usize) -> String {
    expected(&[(
        "steps[0]",
        &format!(
            "Loop 'L': its loop variable and loop output values total {}, over the limit of {}.",
            bytes(total),
            bytes(limit)
        ),
    )])
}

#[test]
fn loop_value_size_is_json_bytes() {
    // "abc" is 5 bytes: at the limit is accepted.
    let v = "{name: V, type: STRING, initial: abc, next: '{{Loop.V}}'}";
    assert_eq!(size_err(v, "", 5), None);
    assert_eq!(size_err(v, "", 4), Some(size_message(5, 4)));
    // A LAST output with no value yet, and an APPEND output with no
    // elements, count nothing.
    let o = "  outputVariables:\n  - {name: O, type: INT, collect: LAST, value: '{{1}}'}\n  - {name: H, type: 'LIST[INT]', collect: APPEND, value: '{{1}}'}\n";
    assert_eq!(size_err(v, o, 5), None);
    // A path counts its text; a float its spelling; an int its digits.
    let p = "{name: V, type: PATH, initial: /abcdefghij, next: '{{RawLoop.V}}'}";
    assert_eq!(size_err(p, "", 12), Some(size_message(13, 12)));
    let f = "{name: V, type: FLOAT, initial: '{{1.5}}', next: '{{Loop.V}}'}";
    assert_eq!(size_err(f, "", 3), None);
    assert_eq!(size_err(f, "", 2), Some(size_message(3, 2)));
    let i = "{name: V, type: INT, initial: '{{12345}}', next: '{{Loop.V}}'}";
    assert_eq!(size_err(i, "", 4), Some(size_message(5, 4)));
    let l = "{name: V, type: 'LIST[INT]', initial: '{{[1, 22]}}', next: '{{Loop.V}}'}";
    assert_eq!(size_err(l, "", 5), Some(size_message(6, 5)));
}

#[test]
fn loop_value_size_uses_rfc_8785_forms() {
    // (variable type, initial, its size): a float in its ECMAScript number
    // form, a string with JSON escapes, a negative int, and a range
    // expression as a JSON string of its canonical form.
    let cases = [
        ("FLOAT", "'{{2.0}}'", 1),
        ("FLOAT", "'{{-2.0}}'", 2),
        ("FLOAT", "'{{0.0}}'", 1),
        ("FLOAT", "'{{0.0000015}}'", 9),
        ("FLOAT", "'{{0.00000015}}'", 6),
        ("FLOAT", "'{{1e300}}'", 6),
        ("FLOAT", "'{{1e21}}'", 5),
        ("FLOAT", "'{{1e20}}'", 21),
        ("FLOAT", "'{{123.25}}'", 6),
        ("FLOAT", "'{{-1.25e-7}}'", 8),
        ("'LIST[FLOAT]'", "'{{[2.0, 3.0]}}'", 5),
        ("INT", "'{{-120}}'", 4),
        ("INT", "'{{0}}'", 1),
        ("INT", "'{{9}}'", 1),
        ("INT", "'{{10}}'", 2),
        ("FLOAT", "'{{0.5}}'", 3),
        ("FLOAT", "'{{0.000001}}'", 8),
        ("FLOAT", "'{{1e-7}}'", 4),
        ("FLOAT", "'{{1e-10}}'", 5),
        ("FLOAT", "'{{1.5e-10}}'", 7),
        ("STRING", r#"'{{"\\"}}'"#, 4),
        ("STRING", r#"'{{"\""}}'"#, 4),
        ("STRING", r#"'{{"\n"}}'"#, 4),
        ("STRING", r#"'{{"\x02"}}'"#, 8),
        ("STRING", "'{{\"a\\\\b\\\"c\\nd\"}}'", 12),
        ("STRING", "'{{\"\\x01é\"}}'", 10),
        ("RANGE_EXPR", "'1-5'", 5),
        ("RANGE_EXPR", "'1,2,3,4,5'", 5),
    ];
    for (ty, initial, size) in cases {
        let v = format!("{{name: V, type: {ty}, initial: {initial}, next: '{{{{Loop.V}}}}'}}");
        assert_eq!(
            size_err(&v, "", size),
            None,
            "{ty} {initial} fits in {size}"
        );
        assert_eq!(
            size_err(&v, "", size - 1),
            Some(size_message(size, size - 1)),
            "{ty} {initial} is {size} bytes"
        );
    }
}

// ── Loops downstream ──────────────────────────────────────────────

#[test]
fn a_loop_skipped_at_creation_is_null_for_steps_that_read_it() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  enableIf: false
  loop:
    until: 'true'
    maxIterations: 2
    steps:
{W}  outputVariables:
  - {{name: O, type: INT, collect: LAST, value: '{{{{1}}}}'}}
- name: C
  dependencies:
  - dependsOn: L
  enableIf: 'Steps.L.Output.O == null'
  {SCRIPT}
"
            ),
        ),
        &[],
    );
    assert!(matches!(step(&fx.job(), "C").binding, StepBinding::Bound));
}

#[test]
fn two_loops_keep_template_order_in_the_job_and_the_graph() {
    let lp = |n: &str| {
        format!("- name: {n}\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n    - name: W{n}\n      {SCRIPT}\n")
    };
    let job = Fixture::new(
        &template(
            "",
            &format!(
                "{}- name: S\n  {SCRIPT}\n{}",
                lp("L1"),
                lp("L2").replace(
                    "  loop:\n",
                    "  dependencies: [{dependsOn: S}, {dependsOn: L1}]\n  loop:\n"
                )
            ),
        ),
        &[],
    )
    .job();
    let names: Vec<&str> = job.loops.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["L1", "L2"]);
    // A loop's dependencies are its own; a loop without any has none.
    let deps = |i: usize| -> Option<Vec<String>> {
        job.loops[i]
            .dependencies
            .as_ref()
            .map(|d| d.iter().map(|d| d.depends_on.clone()).collect())
    };
    assert_eq!(deps(0), None);
    assert_eq!(deps(1), Some(vec!["S".to_string(), "L1".to_string()]));
    let entries: Vec<usize> = job.loops.iter().map(|l| l.entry_index).collect();
    assert_eq!(entries, [0, 2]);
    let g = StepDependencyGraph::new(&job).unwrap();
    assert_eq!(g.topo_sorted_names().unwrap(), ["L1", "S", "L2"]);
    let n = g.step_node("S").unwrap();
    assert_eq!((n.kind, n.step_index), (StepNodeKind::Step, 0));
    let n = g.step_node("L2").unwrap();
    assert_eq!((n.kind, n.step_index), (StepNodeKind::Loop, 1));
    // A Job whose loops do not fit the template order is refused.
    let mut bad = job.clone();
    bad.loops[1].entry_index = 0;
    assert_eq!(
        StepDependencyGraph::new(&bad).unwrap_err().to_string(),
        "Validation error: Loop 'L2' has entry index 0, which does not fit the Job's 3 Steps and loops"
    );
    let mut bad = job.clone();
    bad.loops[1].dependencies = Some(vec![openjd_model::job::StepDependency {
        depends_on: "Nope".into(),
    }]);
    assert_eq!(
        StepDependencyGraph::new(&bad).unwrap_err().to_string(),
        "Validation error: Loop 'L2' depends on unknown step 'Nope'"
    );
}

#[test]
fn add_loop_producer_holds_list_path_outputs_raw_and_needs_a_bound_loop() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n{W}  outputVariables:\n  - {{name: P, type: 'LIST[PATH]', collect: APPEND, value: \"{{{{'/a'}}}}\"}}\n"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let mut values = IndexMap::new();
    values.insert(
        "P".to_string(),
        ExprValue::make_list(
            vec![ExprValue::new_path("/a", PathFormat::Posix)],
            ExprType::PATH,
        )
        .unwrap(),
    );
    let mut inputs = StepInputs::new();
    inputs
        .add_loop_producer(
            &job.loops[0],
            LoopProducerState::Succeeded { outputs: &values },
        )
        .unwrap();
    assert_eq!(inputs.get("Steps.L.Output.P"), None);
    assert!(inputs.is_concrete("Steps.L.Output.P"));
    assert_eq!(
        inputs
            .get("Steps.L.RawOutput.P")
            .map(ExprValue::to_display_string),
        Some(r#"["/a"]"#.to_string())
    );
    let mut skipped = job.clone();
    skipped.loops[0].binding = LoopBinding::Skipped;
    assert_eq!(
        StepInputs::new()
            .add_loop_producer(
                &skipped.loops[0],
                LoopProducerState::Succeeded { outputs: &values }
            )
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L' is not bound, so it cannot have succeeded."
    );
    assert_eq!(
        StepInputs::new()
            .add_loop_producer(
                &skipped.loops[0],
                LoopProducerState::Given { outputs: &values }
            )
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L' is not bound, so it cannot be given outputs."
    );
}

#[test]
fn loop_progress_new_and_output_lookup() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n{W}  outputVariables:\n  - {{name: A, type: 'LIST[INT]', collect: APPEND, value: '{{{{1}}}}'}}\n  - {{name: B, type: INT, collect: LAST, value: '{{{{1}}}}'}}\n"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let p = LoopProgress::new(&job.loops[0]).unwrap();
    assert_eq!(p.iteration, 0);
    assert_eq!(p.outputs["A"], ints(&[]));
    assert_eq!(
        p.outputs["A"].expr_type(),
        ExprType::list(ExprType::INT).unwrap()
    );
    assert_eq!(p.outputs["B"], ExprValue::Null);
    assert_eq!(job.loops[0].output_variable("B").unwrap().name, "B");
    assert!(job.loops[0].output_variable("Z").is_none());
    let mut skipped = job.clone();
    skipped.loops[0].binding = LoopBinding::Skipped;
    assert_eq!(LoopProgress::new(&skipped.loops[0]), None);
}

// ── More caller errors ────────────────────────────────────────────

/// The caller error text of a `BindingError`.
fn caller_error(e: BindingError) -> String {
    assert!(e.is_caller_error(), "{e}");
    e.errors[0].to_string()
}

#[test]
fn loop_functions_refuse_a_mismatched_template_or_zero_iteration_loop() {
    let tpl = |name: &str| {
        template(
            "",
            &format!("- name: {name}\n  loop:\n    while: 'false'\n    maxIterations: 2\n    steps:\n{W}"),
        )
    };
    let fx = Fixture::new(&tpl("L"), &[]);
    let job = fx.job();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let start = |jt: &openjd_model::template::JobTemplate| {
        caller_error(
            start_iteration(
                jt,
                &fx.params,
                &fx.ctx,
                &job,
                0,
                &progress,
                &StepInputs::new(),
                0,
            )
            .unwrap_err(),
        )
    };
    assert_eq!(
        start(&fx.jt),
        "Compatibility error: loop 'L' has zero iterations: its first while is false; end it with end_without_iterations."
    );
    // A loop's own caller error names it as a loop.
    let e = start_iteration(
        &fx.jt,
        &fx.params,
        &fx.ctx,
        &job,
        0,
        &progress,
        &StepInputs::new(),
        0,
    )
    .unwrap_err();
    assert_eq!(e.subject, BindingSubject::Loop);
    assert_eq!(
        e.to_string().lines().next(),
        Some("Binding loop 'L' was refused in its enablement group:")
    );
    let other = Fixture::new(&tpl("Z"), &[]);
    assert_eq!(
        start(&other.jt),
        "Compatibility error: loop 0 of the Job is 'L', at entry 0 of the template's steps, but the template has no such loop there; pass the template the Job was created from."
    );
    assert_eq!(
        job.loops[0]
            .expression_inputs(&other.jt, &LoopExpression::While)
            .unwrap_err()
            .to_string(),
        "Compatibility error: the template has no loop 'L' at entry 0 of its steps; pass the template the Job was created from."
    );
    let e = end_without_iterations(&fx.jt, &job, 2, 0).unwrap_err();
    assert_eq!(
        e.errors[0].to_string(),
        "Compatibility error: the Job has 1 loop, so it has no loop 2."
    );
    // advance_loop_binding's caller errors are the loop's.
    let e =
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 1, &StepInputs::new()).unwrap_err();
    assert_eq!(e.subject, BindingSubject::Loop);
    assert_eq!(
        e.to_string(),
        "Binding loop '#1' was refused in its enablement group:\nCompatibility error: the Job has 1 loop, so it has no loop 1."
    );
}

#[test]
fn advance_body_step_binding_checks_the_instance_and_leaves_a_bound_one() {
    let fx = Fixture::with_limits(
        &body_loop(
            "    - name: R
      parameterSpace:
        taskParameterDefinitions:
        - {name: F, type: INT, range: '1-3'}
      script:
        actions:
          onRun:
            command: echo
",
        ),
        &[],
        CallerLimits {
            max_task_count: Some(5),
            ..Default::default()
        },
    );
    let job = fx.job();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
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
    let advance = |it: &openjd_model::job::LoopIteration, committed| {
        advance_body_step_binding(
            &fx.jt,
            &fx.params,
            &fx.ctx,
            &job,
            0,
            &progress,
            it,
            0,
            &StepInputs::new(),
            committed,
        )
    };
    // A bound instance is returned as it is, whatever the committed count.
    assert_eq!(advance(&it, 100).unwrap(), it.steps[0]);
    let mut renamed = it.clone();
    renamed.steps[0].name = "X".into();
    let e = advance(&renamed, 0).unwrap_err();
    // A body Step instance's error names it as a Step.
    assert_eq!(e.subject, BindingSubject::Step);
    assert_eq!(
        e.to_string().lines().next(),
        Some("Binding Step 'L[0].R' was refused in its enablement group:")
    );
    assert_eq!(
        caller_error(e),
        "Compatibility error: instance 0 of the iteration is 'X', but the template's body Step is 'R'."
    );
}

#[test]
fn loop_functions_refuse_a_progress_of_the_wrong_shape() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:\n    - {name: 'N', type: INT, initial: '{{0}}', next: '{{Loop.N + 1}}'}\n    until: 'Loop.Iteration >= 2'\n    maxIterations: 5\n",
                "  outputVariables:\n  - {name: Ns, type: 'LIST[INT]', collect: APPEND, value: '{{Loop.N}}'}\n  - {name: Last, type: INT, collect: LAST, value: '{{Loop.N}}'}\n",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let good = LoopProgress::new(&job.loops[0]).unwrap();
    let refused = |edit: &dyn Fn(&mut LoopProgress)| {
        let mut p = good.clone();
        edit(&mut p);
        let start = caller_error(
            start_iteration(
                &fx.jt,
                &fx.params,
                &fx.ctx,
                &job,
                0,
                &p,
                &StepInputs::new(),
                0,
            )
            .unwrap_err(),
        );
        let e = evaluate_iteration_boundary(
            &fx.jt,
            &fx.params,
            &fx.ctx,
            &job,
            0,
            &p,
            &StepInputs::new(),
        )
        .unwrap_err();
        assert!(e.is_caller_error(), "{e}");
        assert_eq!(e.errors[0].to_string(), start);
        start
    };
    let msg = |m: &str| {
        format!("Compatibility error: the progress of loop 'L' {m}; pass the progress the loop functions returned.")
    };
    assert_eq!(
        refused(&|p| {
            p.values.insert("N".into(), ExprValue::String("x".into()));
        }),
        msg("has a value of type string for variable 'N', which is INT")
    );
    assert_eq!(
        refused(&|p| {
            p.values.insert("Q".into(), ExprValue::Int(1));
        }),
        msg("has a value for 'Q', which is not a variable of the loop")
    );
    assert_eq!(
        refused(&|p| {
            p.outputs.shift_remove("Ns");
        }),
        msg("has no value for output 'Ns'")
    );
    assert_eq!(
        refused(&|p| {
            p.outputs.insert("Ns".into(), ExprValue::Int(3));
        }),
        msg("has a value of type int for APPEND output 'Ns', which is LIST[INT]")
    );
    assert_eq!(
        refused(&|p| {
            p.outputs.insert("Ns".into(), ExprValue::Null);
        }),
        msg("has a value of type nulltype for APPEND output 'Ns', which is LIST[INT]")
    );
    assert_eq!(
        refused(&|p| {
            p.outputs.insert("Z".into(), ExprValue::Null);
        }),
        msg("has a value for 'Z', which is not an output of the loop")
    );
    // A LAST output may be null or of its type.
    let mut p = good.clone();
    p.outputs.insert("Last".into(), ExprValue::Int(4));
    start_iteration(
        &fx.jt,
        &fx.params,
        &fx.ctx,
        &job,
        0,
        &p,
        &StepInputs::new(),
        0,
    )
    .unwrap();
}

// ── Round-trips and the remaining messages ────────────────────────

#[test]
fn a_continue_progress_of_every_type_is_accepted_again() {
    let vars = [
        ("A", "INT", "'{{1}}'"),
        ("B", "FLOAT", "'{{1}}'"),
        ("C", "STRING", "x"),
        ("D", "PATH", "/a"),
        ("E", "BOOL", "'{{true}}'"),
        ("F", "RANGE_EXPR", "1-3"),
        ("G", "'LIST[INT]'", "'{{[]}}'"),
        ("H", "'LIST[FLOAT]'", "'{{[1, 2]}}'"),
        ("I", "'LIST[STRING]'", "'{{[]}}'"),
        ("J", "'LIST[PATH]'", "'{{[]}}'"),
        ("K", "'LIST[BOOL]'", "'{{[true]}}'"),
        ("M", "'LIST[LIST[INT]]'", "'{{[]}}'"),
    ];
    let mut definition = String::from("    variables:\n");
    for (name, ty, initial) in vars {
        let next = if ty.contains("PATH") {
            format!("RawLoop.{name}")
        } else {
            format!("Loop.{name}")
        };
        definition.push_str(&format!(
            "    - {{name: {name}, type: {ty}, initial: {initial}, next: '{{{{{next}}}}}'}}\n"
        ));
    }
    definition.push_str("    until: 'Loop.Iteration >= 2'\n    maxIterations: 5\n");
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                &definition,
                "  outputVariables:\n  - {name: P, type: 'LIST[PATH]', collect: APPEND, value: '{{RawLoop.D}}'}\n  - {name: Q, type: 'LIST[LIST[INT]]', collect: APPEND, value: '{{RawLoop.G}}'}\n  - {name: R, type: PATH, collect: LAST, value: '{{RawLoop.D}}'}\n",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    // run_loop feeds each Continue progress back into start_iteration and
    // the next boundary.
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(iterations(&run), [0, 1, 2]);
    let r = run.result();
    assert_eq!(out(r, "P").to_display_string(), r#"["/a", "/a", "/a"]"#);
    assert_eq!(out(r, "Q").to_display_string(), "[[], [], []]");
}

#[test]
fn a_progress_list_of_the_wrong_element_type_is_refused() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:\n    - {name: V, type: 'LIST[INT]', initial: '{{[1]}}', next: '{{Loop.V}}'}\n    until: 'true'\n    maxIterations: 2\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let refused = |value: ExprValue| {
        let mut p = LoopProgress::new(&job.loops[0]).unwrap();
        p.values.insert("V".into(), value);
        caller_error(
            start_iteration(
                &fx.jt,
                &fx.params,
                &fx.ctx,
                &job,
                0,
                &p,
                &StepInputs::new(),
                0,
            )
            .unwrap_err(),
        )
    };
    let strings = |v: &[&str]| {
        ExprValue::make_list(
            v.iter().map(|s| ExprValue::String(s.to_string())).collect(),
            ExprType::STRING,
        )
        .unwrap()
    };
    let msg = |ty: &str| {
        format!("Compatibility error: the progress of loop 'L' has a value of type {ty} for variable 'V', which is LIST[INT]; pass the progress the loop functions returned.")
    };
    assert_eq!(refused(strings(&["x"])), msg("list[string]"));
    assert_eq!(refused(strings(&[])), msg("list[string]"));
    assert_eq!(refused(ExprValue::Int(1)), msg("int"));
    assert_eq!(
        refused(ExprValue::unresolved(ExprType::list(ExprType::INT).unwrap())),
        "Compatibility error: the progress of loop 'L' has a value for variable 'V' that is not concrete; pass the progress the loop functions returned."
    );
}

/// An `Unresolved` nested in a list in a caller-built `LoopProgress` is
/// refused as a caller error, as `StepInputs` refuses one, rather than
/// failing the loop.
#[test]
fn a_nested_unresolved_in_loop_progress_is_a_caller_error() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:\n    - {name: V, type: 'LIST[LIST[INT]]', initial: '{{[[1]]}}', next: '{{Loop.V}}'}\n    until: 'true'\n    maxIterations: 2\n",
                "",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let int_list = ExprType::list(ExprType::INT).unwrap();
    let mut p = LoopProgress::new(&job.loops[0]).unwrap();
    p.values.insert(
        "V".into(),
        ExprValue::ListList(vec![ExprValue::unresolved(int_list.clone())], int_list, 0),
    );
    let err = start_iteration(
        &fx.jt,
        &fx.params,
        &fx.ctx,
        &job,
        0,
        &p,
        &StepInputs::new(),
        0,
    )
    .unwrap_err();
    assert!(err.is_caller_error());
    assert_eq!(
        caller_error(err),
        "Compatibility error: the progress of loop 'L' has a value for variable 'V' that is not concrete; pass the progress the loop functions returned."
    );
}

#[test]
fn loop_value_size_sums_variables_in_utf8_bytes_and_counts_bools() {
    let two = "{name: V, type: STRING, initial: abc, next: '{{Loop.V}}'}\n    - {name: U, type: STRING, initial: de, next: '{{Loop.U}}'}";
    assert_eq!(size_err(two, "", 9), None);
    assert_eq!(size_err(two, "", 8), Some(size_message(9, 8)));
    let e = "{name: V, type: STRING, initial: é, next: '{{Loop.V}}'}";
    assert_eq!(size_err(e, "", 3), Some(size_message(4, 3)));
    let b = "{name: V, type: BOOL, initial: '{{true}}', next: '{{Loop.V}}'}";
    assert_eq!(size_err(b, "", 4), None);
    assert_eq!(size_err(b, "", 3), Some(size_message(4, 3)));
    // The error is at the loop's own path.
    let fx = Fixture::with_limits(
        &template(
            "",
            &format!("- name: S\n  {SCRIPT}\n- name: L\n  loop:\n    variables:\n    - {{name: V, type: STRING, initial: abc, next: '{{{{Loop.V}}}}'}}\n    until: 'true'\n    maxIterations: 2\n    steps:\n{W}"),
        ),
        &[],
        CallerLimits {
            max_loop_value_bytes: Some(4),
            ..Default::default()
        },
    );
    assert_eq!(
        fx.create().unwrap_err().to_string(),
        expected(&[(
            "steps[1]",
            "Loop 'L': its loop variable and loop output values total 5 bytes, over the limit of 4 bytes."
        )])
    );
}

#[test]
fn conversion_failures_name_the_value_and_the_expression() {
    let tpl = |definition: &str| {
        template(
            "parameterDefinitions:\n- {name: S, type: STRING, default: abc}\n",
            &single_loop(definition, "", ""),
        )
    };
    let err = |definition: &str| {
        Fixture::new(&tpl(definition), &[])
            .create()
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        err("    variables:\n    - {name: V, type: INT, initial: 'n{{Param.S}}', next: '{{Loop.V}}'}\n    until: 'true'\n    maxIterations: 2\n"),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'V': value 'nabc' does not convert to INT: Cannot convert 'nabc' to int: invalid digit found in string\n  n{{Param.S}}"
        )])
    );
    assert_eq!(
        err("    until: 'true'\n    maxIterations: 'n{{Param.S}}'\n"),
        expected(&[(
            "steps[0] -> loop -> maxIterations",
            "maxIterations must be an integer; it is 'nabc'.\n  n{{Param.S}}"
        )])
    );
}

#[test]
fn a_reported_value_in_a_loop_error_is_escaped() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: L
  loop:
    until: 'true'
    maxIterations: 2
    steps:
{}  outputVariables:
  - {{name: O, type: STRING, collect: LAST, value: \"{{{{fail(Steps.W.Output.S) if Loop.Iteration == 0 else 'x'}}}}\"}}
",
                body_step("W", "      outputVariables:\n      - {name: S, type: STRING}\n")
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |_| {
        Ok(outputs(&[("S", ExprValue::String("a\nb\u{1b}c".into()))]))
    });
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the value of loop output 'O':\n{}",
            expected(&[(
                "steps[0] -> outputVariables[0] -> value",
                "Loop output 'O': a\\nb\\u{1b}c\n  fail(Steps.W.Output.S) if Loop.Iteration == 0 else 'x'\n  ^~~~~~~~~~~~~~~~~~~~~~"
            )])
        )
    );
}

#[test]
fn advance_loop_binding_keeps_the_known_bound_and_names_failing_groups() {
    let fx = Fixture::new(
        &after_producer("", "{{Steps.P.Output.V}}", "Loop.N < 2"),
        &[],
    );
    let job = fx.job();
    let bound =
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, 1)).unwrap();
    let LoopBinding::Bound(b) = &bound.binding else {
        panic!("{:?}", bound.binding)
    };
    assert_eq!(b.max_iterations(), 3);
    // A bound group failure later: maxIterations from a parameter read only
    // once enableIf is decided.
    let fx = Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: M, type: INT, default: 0}\n",
            &format!(
                "- name: P\n  outputVariables:\n  - {{name: V, type: INT}}\n  {SCRIPT}\n- name: L\n  dependencies:\n  - dependsOn: P\n  enableIf: 'Steps.P.Output.V > 0'\n  loop:\n    until: 'true'\n    maxIterations: '{{{{Param.M}}}}'\n    steps:\n{W}"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let e = advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, 1))
        .unwrap_err();
    assert!(!e.is_caller_error());
    assert_eq!(
        e.to_string(),
        format!(
            "Loop 'L' failed in its bound group:\n{}",
            expected(&[(
                "steps[1] -> loop -> maxIterations",
                "maxIterations must be from 1 to 1000; it is 0.\n  {{Param.M}}"
            )])
        )
    );
    // start_iteration on a loop that is not bound yet.
    let pending = Fixture::new(
        &after_producer("", "{{Steps.P.Output.V}}", "Loop.N < 2"),
        &[],
    );
    let pjob = pending.job();
    let mut fake = pjob.clone();
    fake.loops[0] = bound.clone();
    let progress = LoopProgress::new(&fake.loops[0]).unwrap();
    assert_eq!(
        caller_error(
            start_iteration(
                &pending.jt,
                &pending.params,
                &pending.ctx,
                &pjob,
                0,
                &progress,
                &StepInputs::new(),
                0
            )
            .unwrap_err()
        ),
        "Compatibility error: loop 'L' is not bound, so it has no iterations."
    );
}

#[test]
fn advance_body_step_binding_failures_name_the_instance() {
    let fx = Fixture::new(
        &body_loop(&format!(
            "{}    - name: B
      dependencies:
      - dependsOn: A
      parameterSpace:
        taskParameterDefinitions:
        - {{name: F, type: INT, range: \"{{{{fail('no B') if Steps.A.Output.X == 0 else [1]}}}}\"}}
      script:
        actions:
          onRun:
            command: echo
",
            body_step(
                "A",
                "      outputVariables:\n      - {name: X, type: INT}\n"
            )
        )),
        &[],
    );
    let job = fx.job();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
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
    assert!(matches!(it.steps[1].binding, StepBinding::PendingInputs(_)));
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(
            &it.steps[0],
            ProducerState::Succeeded {
                task_outputs: &[outputs(&[("X", ExprValue::Int(0))])],
            },
        )
        .unwrap();
    let advance = |it: &openjd_model::job::LoopIteration| {
        advance_body_step_binding(
            &fx.jt, &fx.params, &fx.ctx, &job, 0, &progress, it, 1, &inputs, 0,
        )
    };
    let e = advance(&it).unwrap_err();
    assert_eq!(e.step, "L[0].B");
    assert_eq!(
        e.to_string(),
        format!(
            "Step 'L[0].B' failed in its Task enumeration group:\n{}",
            expected(&[(
                "steps[0] -> loop -> steps[1] -> parameterSpace -> taskParameterDefinitions[0] -> range",
                "no B\n  fail('no B') if Steps.A.Output.X == 0 else [1]\n  ^~~~~~~~~~~~"
            )])
        )
    );
    let mut other = it.clone();
    other.loop_name = "M".into();
    assert_eq!(
        caller_error(advance(&other).unwrap_err()),
        "Compatibility error: the iteration is M[0], but the progress is of loop 'L' at iteration 0."
    );
}

#[test]
fn loop_error_is_caller_error_needs_an_error() {
    let e = openjd_model::job::LoopError {
        strand: None,
        loop_name: "L".into(),
        iteration: Some(0),
        field: openjd_model::job::LoopErrorField::Until,
        errors: Vec::new(),
    };
    assert!(!e.is_caller_error());
    assert_eq!(
        e.to_string(),
        "Loop 'L' failed at the boundary of iteration 0, in until:"
    );
}

// ── Carried-forward checks of body Steps ──────────────────────────

/// A loop whose body Step `W` fails its carried-forward checks when the job
/// parameter `Q` is 1: in its script's `args`, or in a Step Environment's
/// `onEnter` command.
fn bad_body(field: &str) -> Fixture {
    let (args, env) = match field {
        "script" => (
            "\n            args: [\"{{fail('bad arg') if Param.Q == 1 else 'a'}}\"]",
            "",
        ),
        _ => (
            "",
            "\n      stepEnvironments:
      - name: E
        script:
          actions:
            onEnter:
              command: \"{{fail('bad env') if Param.Q == 1 else 'a'}}\"",
        ),
    };
    Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: Q, type: INT, default: 1}\n",
            &format!(
                "- name: L\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n    - name: W{env}\n      script:\n        actions:\n          onRun:\n            command: echo{args}\n"
            ),
        ),
        &[],
    )
}

#[test]
fn body_step_carried_forward_checks_run_when_the_iteration_starts() {
    for (field, path, message) in [
        (
            "script",
            "steps[0] -> loop -> steps[0] -> script -> actions -> onRun -> args[0]",
            // The carried-forward checks report as template validation does.
            "Failed to parse interpolation expression at [0, 44]. bad arg\n  fail('bad arg') if Param.Q == 1 else 'a'\n  ^~~~~~~~~~~~~~~",
        ),
        (
            "environment",
            "steps[0] -> loop -> steps[0] -> stepEnvironments[0] -> script -> actions -> onEnter -> command",
            "Failed to parse interpolation expression at [0, 44]. bad env\n  fail('bad env') if Param.Q == 1 else 'a'\n  ^~~~~~~~~~~~~~~",
        ),
    ] {
        let fx = bad_body(field);
        // Nothing of a body Step is evaluated at Job creation.
        let job = fx.job();
        let progress = LoopProgress::new(&job.loops[0]).unwrap();
        let e = start_iteration(
            &fx.jt,
            &fx.params,
            &fx.ctx,
            &job,
            0,
            &progress,
            &StepInputs::new(),
            0,
        )
        .unwrap_err();
        assert!(!e.is_caller_error());
        assert_eq!(
            e.to_string(),
            format!(
                "Step 'L[0].W' failed in its remaining group:\n{}",
                expected(&[(path, message)])
            ),
            "{field}"
        );
    }
}

#[test]
fn a_missing_known_input_names_the_body_instance() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: P\n  outputVariables:\n  - {{name: G, type: BOOL}}\n  {SCRIPT}\n- name: L\n  dependencies:\n  - dependsOn: P\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n{}{}",
                body_step("A", "      outputVariables:\n      - {name: X, type: INT}\n"),
                "    - name: B
      dependencies:
      - dependsOn: A
      enableIf: 'Steps.P.Output.G'
      parameterSpace:
        taskParameterDefinitions:
        - {name: F, type: INT, range: '{{[Steps.A.Output.X]}}'}
      script:
        actions:
          onRun:
            command: echo
"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let mut deps = StepInputs::new();
    super::control_flow_binding_support::succeeded(
        &mut deps,
        &job,
        "P",
        &[outputs(&[("G", ExprValue::Bool(true))])],
    );
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let it = start_iteration(&fx.jt, &fx.params, &fx.ctx, &job, 0, &progress, &deps, 0).unwrap();
    // B's enablement was decided with P; advancing without P is refused.
    let e = advance_body_step_binding(
        &fx.jt,
        &fx.params,
        &fx.ctx,
        &job,
        0,
        &progress,
        &it,
        1,
        &StepInputs::new(),
        0,
    )
    .unwrap_err();
    assert_eq!(
        caller_error(e),
        "Compatibility error: the enablement group of Step 'L[0].B' was evaluated with 'Steps.P.Output.G', which the given inputs do not hold; on each call, pass every producer in the Step's input_producers() whose Tasks are known or that has succeeded or been skipped."
    );
}

// ── Body Step Environments, host requirements, and Step.Name ──────

/// A loop whose body Step `W` has two Step Environments: `E0`, enabled only
/// in iteration 1, whose `onEnter` fails its check in iteration 0, and `E1`
/// with `enableIf` `e1`.
fn body_environments(e1: &str) -> Fixture {
    Fixture::new(
        &body_loop(&format!(
            "    - name: W
      stepEnvironments:
      - name: E0
        enableIf: 'Loop.Iteration == 1'
        script:
          actions:
            onEnter:
              command: \"{{{{fail('disabled env checked') if Loop.Iteration == 0 else 'a'}}}}\"
      - name: E1
        enableIf: \"{e1}\"
        script:
          actions:
            onEnter:
              command: echo
      script:
        actions:
          onRun:
            command: echo
"
        )),
        &[],
    )
}

#[test]
fn body_step_environment_enable_if_reads_loop_and_skips_the_disabled_one() {
    let it = start0(&body_environments("Loop.Iteration == 0")).unwrap();
    let entered: Vec<&str> = it.steps[0]
        .step_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    // E0 is disabled, so it is left out and its failing check is not run.
    assert_eq!(entered, ["E1"]);
}

#[test]
fn body_step_environment_enable_if_errors_name_the_body_path() {
    let e = start0(&body_environments(
        "fail('bad enable') if Loop.Iteration == 0 else true",
    ))
    .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!(
            "Step 'L[0].W' failed in its remaining group:\n{}",
            expected(&[(
                "steps[0] -> loop -> steps[0] -> stepEnvironments[1] -> enableIf",
                "could not be evaluated: bad enable\n  fail('bad enable') if Loop.Iteration == 0 else true\n  ^~~~~~~~~~~~~~~~~~"
            )])
        )
    );
}

#[test]
fn body_step_environment_reads_the_loops_dependencies() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: Setup
  outputVariables:
  - {{name: Base, type: INT}}
  {SCRIPT}
- name: L
  dependencies:
  - dependsOn: Setup
  loop:
    until: 'true'
    maxIterations: 2
    steps:
    - name: W
      stepEnvironments:
      - name: E
        script:
          actions:
            onEnter:
              command: echo
              args: ['{{{{Steps.Setup.Output.Base + Loop.Iteration}}}}']
      script:
        actions:
          onRun:
            command: echo
"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let mut deps = StepInputs::new();
    super::control_flow_binding_support::succeeded(
        &mut deps,
        &job,
        "Setup",
        &[outputs(&[("Base", ExprValue::Int(5))])],
    );
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let it = start_iteration(&fx.jt, &fx.params, &fx.ctx, &job, 0, &progress, &deps, 0).unwrap();
    assert!(matches!(it.steps[0].binding, StepBinding::Bound));
}

/// `start_iteration`'s error for a body Step `W` with these
/// `hostRequirements` lines, each failing only in iteration 0.
fn body_host_requirements_error(hr: &str) -> String {
    let fx = Fixture::new(
        &format!(
            "{}parameterDefinitions:
- {{name: Arches, type: 'LIST[STRING]', default: [x86_64, arm64]}}
steps:
- name: L
  loop:
    until: 'true'
    maxIterations: 2
    steps:
    - name: W
      hostRequirements:
{hr}
      script:
        actions:
          onRun:
            command: echo
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
        ),
        &[],
    );
    let e = start0(&fx).unwrap_err();
    assert_eq!(e.group, MaterializationGroup::HostSelection);
    e.errors[0].to_string()
}

#[test]
fn body_step_host_requirement_resolution_errors_name_the_body_path() {
    let at = "steps[0] -> loop -> steps[0] -> hostRequirements";
    for (hr, path, message) in [
        (
            "        attributes:\n        - {name: attr.custom.tag, anyOf: ['{{ null if Loop.Iteration == 0 else 1 }}']}",
            format!("{at} -> attributes[0] -> anyOf"),
            "attribute 'attr.custom.tag' of Step 'W' has no anyOf values after resolution. An empty list is not allowed (Template Schemas §3.3.2); to have no requirement, write the field as one expression that resolves to null".to_string(),
        ),
        (
            "        attributes:\n        - {name: attr.worker.cpu.arch, allOf: ['{{ RawParam.Arches if Loop.Iteration == 0 else [] }}']}",
            format!("{at} -> attributes[0] -> allOf"),
            "single-valued attribute cannot have more than 1 element after resolution".to_string(),
        ),
        (
            "        attributes:\n        - {name: 'attr.custom.{{\"x\" if Loop.Iteration == 0 else \"y\"}}', anyOf: [a]}\n        - {name: attr.custom.x, anyOf: [b]}",
            format!("{at} -> attributes[1]"),
            "duplicate attribute name 'attr.custom.x'.".to_string(),
        ),
        (
            "        amounts:\n        - {name: amount.worker.gpu, min: '{{5 if Loop.Iteration == 0 else 0}}', max: 1}",
            format!("{at} -> amounts[0]"),
            "min (5) > max (1).".to_string(),
        ),
        (
            "        attributes:\n        - {name: attr.worker.os.family, anyOf: ['{{\"bogus\" if Loop.Iteration == 0 else \"linux\"}}']}",
            format!("{at} -> attributes[0] -> anyOf[0]"),
            "value 'bogus' is not valid for attr.worker.os.family.".to_string(),
        ),
    ] {
        assert_eq!(
            body_host_requirements_error(hr),
            expected(&[(path.as_str(), message.as_str())]),
            "{hr}"
        );
    }
}

#[test]
fn a_loop_binds_at_creation_from_producers_known_then() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: M
  parameterSpace:
    taskParameterDefinitions:
    - {{name: F, type: INT, range: '1-3'}}
  {SCRIPT}
- name: S
  enableIf: false
  outputVariables:
  - {{name: G, type: BOOL}}
  {SCRIPT}
- name: L
  dependencies:
  - dependsOn: M
  - dependsOn: S
  enableIf: 'Steps.S.Output.G == null'
  loop:
    variables:
    - {{name: Count, type: INT, initial: '{{{{len(Steps.M.TaskParam.F)}}}}', next: '{{{{Loop.Count}}}}'}}
    until: 'true'
    maxIterations: 2
    steps:
{W}"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let LoopBinding::Bound(b) = &job.loops[0].binding else {
        panic!("{:?}", job.loops[0].binding)
    };
    assert_eq!(b.strands()[0].initial["Count"], ExprValue::Int(3));
}

#[test]
fn step_name_in_a_body_instance_is_the_body_step_name() {
    let it = start0(&Fixture::new(
        &body_loop(
            "    - name: W
      enableIf: \"Step.Name == 'W'\"
      script:
        actions:
          onRun:
            command: echo
            args: ['{{Step.Name}}']
",
        ),
        &[],
    ))
    .unwrap();
    assert!(matches!(it.steps[0].binding, StepBinding::Bound));
    let st = it.steps[0]
        .resolved_symtab
        .as_ref()
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(
        st.get_value("Step.Name"),
        Some(&ExprValue::String("W".into()))
    );
}

#[test]
fn a_body_step_environment_let_carries_its_loop_values() {
    let fx = Fixture::new(
        &body_loop(
            "    - name: W
      stepEnvironments:
      - name: E
        script:
          let: ['d = Loop.D', 'r = RawLoop.D', 'k = Loop.K + Loop.Iteration']
          actions:
            onEnter:
              command: echo
              args: ['{{d}}', '{{r}}', '{{k}}']
      script:
        actions:
          onRun:
            command: echo
",
        )
        .replace(
            "  loop:\n",
            "  loop:\n    variables:\n    - {name: D, type: PATH, initial: /src/base, next: '{{RawLoop.D}}'}\n    - {name: K, type: INT, initial: '{{7}}', next: '{{Loop.K}}'}\n",
        ),
        &[],
    );
    let w = start0(&fx).unwrap().steps.remove(0);
    let st = w
        .resolved_symtab
        .as_ref()
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(
        st.get_value("RawLoop.D"),
        Some(&ExprValue::String("/src/base".into()))
    );
    assert_eq!(st.get_value("Loop.K"), Some(&ExprValue::Int(7)));
    assert_eq!(st.get_value("Loop.Iteration"), Some(&ExprValue::Int(0)));
    assert_eq!(
        w.path_inputs,
        [PathInput {
            symbol: "RawLoop.D".into(),
            ty: ExprType::PATH
        }]
    );
}

#[test]
fn a_step_environment_let_carries_its_steps_inputs() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: P
  outputVariables:
  - {{name: V, type: INT}}
  {SCRIPT}
- name: C
  dependencies:
  - dependsOn: P
  stepEnvironments:
  - name: E
    script:
      let: ['v = Steps.P.Output.V']
      actions:
        onEnter:
          command: echo
          args: ['{{{{v}}}}']
  {SCRIPT}
"
            ),
        ),
        &[],
    );
    let job = fx.job();
    let c = step(&job, "C");
    assert_eq!(c.input_producers(), ["P"]);
    let mut inputs = StepInputs::new();
    super::control_flow_binding_support::succeeded(
        &mut inputs,
        &job,
        "P",
        &[outputs(&[("V", ExprValue::Int(4))])],
    );
    let attached = attach_step_inputs(c, &inputs).unwrap();
    let st = attached
        .resolved_symtab
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(st.get_value("Steps.P.Output.V"), Some(&ExprValue::Int(4)));
}

#[test]
fn loop_errors_name_one_byte_and_a_refused_boundary_call() {
    let b = "{name: V, type: INT, initial: '{{1}}', next: '{{Loop.V}}'}";
    assert_eq!(
        size_err(b, "", 0),
        Some(expected(&[(
            "steps[0]",
            "Loop 'L': its loop variable and loop output values total 1 byte, over the limit of 0 bytes."
        )]))
    );
    let fx = Fixture::new(&body_loop(W), &[]);
    let job = fx.job();
    let mut p = LoopProgress::new(&job.loops[0]).unwrap();
    p.iteration = 2;
    let e =
        evaluate_iteration_boundary(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p, &StepInputs::new())
            .unwrap_err();
    assert_eq!(
        e.to_string(),
        "Evaluating the boundary of iteration 2 of loop 'L' was refused, in its arguments:\nCompatibility error: loop 'L' has maxIterations 2, so it has no iteration 2."
    );
}

// ── Script and Step Environment lets reading path values ──────────

#[test]
fn a_body_script_let_reading_a_path_variable_records_it() {
    let fx = Fixture::new(
        &body_loop(
            "    - name: W
      script:
        let: ['d = Loop.D']
        actions:
          onRun:
            command: echo
            args: ['{{d}}']
",
        )
        .replace(
            "  loop:\n",
            "  loop:\n    variables:\n    - {name: D, type: PATH, initial: /src/base, next: '{{RawLoop.D}}'}\n",
        ),
        &[],
    );
    let w = start0(&fx).unwrap().steps.remove(0);
    assert_eq!(
        w.path_inputs,
        [PathInput {
            symbol: "RawLoop.D".into(),
            ty: ExprType::PATH
        }]
    );
}

/// The `RawParam.X` value in the `resolved_symtab` of top-level Step `S`,
/// whose `field` (`script` or `env`) has `let: ['p = Param.X']` for a PATH
/// parameter `X`.
fn path_param_fallback(field: &str) -> Option<ExprValue> {
    let body = match field {
        "script" => "  script:\n    let: ['p = Param.X']\n    actions:\n      onRun:\n        command: echo\n        args: ['{{p}}']\n".to_string(),
        _ => format!("  stepEnvironments:\n  - name: E\n    script:\n      let: ['p = Param.X']\n      actions:\n        onEnter:\n          command: echo\n          args: ['{{{{p}}}}']\n  {SCRIPT}\n"),
    };
    let fx = Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: X, type: PATH}\n",
            &format!("- name: S\n{body}"),
        ),
        &[("X", "/src/x")],
    );
    let job = fx.job();
    step(&job, "S")
        .resolved_symtab
        .as_ref()
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap()
        .get_value("RawParam.X")
        .cloned()
}

#[test]
fn a_let_reading_a_path_param_carries_its_raw_param() {
    for field in ["script", "env"] {
        assert!(path_param_fallback(field).is_some(), "{field}");
    }
}

#[test]
fn a_first_while_reading_steps_waits_in_the_start_group() {
    let fx = Fixture::new(&after_producer("", "{{1}}", "Steps.P.Output.V > 0"), &[]);
    let job = fx.job();
    let LoopBinding::PendingInputs(p) = &job.loops[0].binding else {
        panic!("{:?}", job.loops[0].binding)
    };
    assert_eq!(
        format!("{:?}", p.start),
        "Waiting { on: [\"Steps.P.Output.V\"] }"
    );
    let bound =
        advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &p_succeeded(&job, 0)).unwrap();
    let LoopBinding::Bound(b) = &bound.binding else {
        panic!()
    };
    assert_eq!(b.strands()[0].first_while, Some(false));
}

#[test]
fn a_while_reading_steps_is_evaluated_at_each_boundary() {
    // `while` reads a dependency's output before the first iteration and at
    // every boundary, so the boundary's symbol table holds it too.
    let fx = Fixture::new(
        &after_producer("", "{{1}}", "Loop.N <= Steps.P.Output.V"),
        &[],
    );
    let job = fx.job();
    let deps = p_succeeded(&job, 2);
    let job = Job {
        loops: vec![advance_loop_binding(&fx.jt, &fx.params, &fx.ctx, &job, 0, &deps).unwrap()],
        ..job
    };
    let run = run_loop(&fx, &job, "L", &deps, nothing);
    assert_eq!(iterations(&run), [0, 1]);
    assert_eq!(run.result().ended_by, LoopEnd::While);
}

#[test]
fn the_initial_size_check_runs_after_every_initial() {
    // B's initial fails; the size limit, which A alone exceeds, is checked
    // only after both.
    let fx = Fixture::with_limits(
        &template(
            "parameterDefinitions:\n- {name: S, type: STRING, default: abc}\n",
            &single_loop(
                "    variables:\n    - {name: A, type: INT, initial: '{{10}}', next: '{{Loop.A}}'}\n    - {name: B, type: INT, initial: '{{int(Param.S)}}', next: '{{Loop.B}}'}\n    until: 'true'\n    maxIterations: 2\n",
                "",
                "",
            ),
        ),
        &[],
        CallerLimits {
            max_loop_value_bytes: Some(1),
            ..Default::default()
        },
    );
    assert_eq!(
        fx.create().unwrap_err().to_string(),
        expected(&[(
            "steps[0] -> loop -> variables[1] -> initial",
            "Loop variable 'B': Cannot convert 'abc' to int\n  int(Param.S)\n  ^~~~~~~~~~~~"
        )])
    );
}

#[test]
fn without_control_flow_a_step_environment_let_carries_its_param() {
    let fx = Fixture::new(
        &format!(
            "{}parameterDefinitions:\n- {{name: Q, type: INT, default: 3}}\nsteps:\n- name: S\n  stepEnvironments:\n  - name: E\n    script:\n      let: ['q = Param.Q']\n      actions:\n        onEnter:\n          command: echo\n          args: ['{{{{q}}}}']\n  {SCRIPT}\n",
            header("[EXPR]")
        ),
        &[],
    );
    let job = fx.job();
    let st = step(&job, "S")
        .resolved_symtab
        .as_ref()
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(st.get_value("Param.Q"), Some(&ExprValue::Int(3)));
}

/// Loop outputs that read a body Step's URI `PATH` and `LIST[PATH]` outputs
/// can use path operations on them: a reported URI is
/// held in the format the model evaluates in.
#[test]
fn a_loop_reads_a_body_steps_uri_paths() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    until: 'true'
    maxIterations: 2
",
                "      outputVariables: [{name: U, type: PATH}, {name: Ls, type: 'LIST[PATH]'}]
  outputVariables:
  - {name: O, type: STRING, collect: LAST, value: '{{Steps.W.RawOutput.U.name}}'}
  - {name: P, type: STRING, collect: LAST, value: '{{Steps.W.RawOutput.Ls[1].name}}'}
",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), |_| {
        let mut o = TaskOutputs::new();
        o.insert(
            "U".into(),
            ExprValue::new_path("s3://b/k.exr", PathFormat::Uri),
        );
        o.insert(
            "Ls".into(),
            ExprValue::ListPath(
                vec!["s3://b/a.exr".into(), "s3://b/l.exr".into()],
                PathFormat::Uri,
                0,
            ),
        );
        Ok(o)
    });
    assert_eq!(out(run.result(), "O"), &ExprValue::String("k.exr".into()));
    assert_eq!(out(run.result(), "P"), &ExprValue::String("l.exr".into()));
}

/// An `until` loop that succeeded ran at least one iteration, so a `null`
/// LAST output is a caller error; a caller simulating it (`Given`) may still
/// give one.
#[test]
fn an_until_loop_that_succeeded_has_no_null_last_output() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    until: 'true'\n    maxIterations: 2\n",
                "  outputVariables:\n  - {name: V, type: INT, collect: LAST, value: '{{1}}'}\n",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let l = &job.loops[0];
    let mut values = IndexMap::new();
    values.insert("V".to_string(), ExprValue::Null);
    let mut inputs = StepInputs::new();
    assert_eq!(
        inputs
            .add_loop_producer(l, LoopProducerState::Succeeded { outputs: &values })
            .unwrap_err()
            .to_string(),
        "Compatibility error: loop 'L': LAST output 'V' is null; an until loop that succeeded ran at least one iteration, so it has a value."
    );
    inputs
        .add_loop_producer(l, LoopProducerState::Given { outputs: &values })
        .unwrap();
    assert_eq!(inputs.get("Steps.L.Output.V"), Some(&ExprValue::Null));
}

/// Template Schemas §4.5 item 4 for loop values: a RANGE_EXPR loop
/// variable or loop output given by one `{{ }}` expression whose result is a
/// string is checked as written, as well as in its canonical form.
#[test]
fn a_range_expr_loop_value_from_a_string_expression_is_checked_as_written() {
    // The string comes from a parameter, so Job creation and the boundary
    // check it; a static one is checked at template validation.
    let param = "parameterDefinitions:\n- {name: S, type: STRING, default: '1,2,3'}\n";
    let variable = Fixture::new(
        &template(
            param,
            &single_loop(
                "    variables:\n    - {name: R, type: RANGE_EXPR, initial: \"{{Param.S}}\", next: '{{Loop.R}}', maxLength: 3}\n    until: 'true'\n    maxIterations: 2\n",
                "",
                "",
            ),
        ),
        &[],
    );
    assert_eq!(
        variable.create().unwrap_err().to_string(),
        expected(&[(
            "steps[0] -> loop -> variables[0] -> initial",
            "Loop variable 'R': value length 5 exceeds maximum 3\n  {{Param.S}}"
        )])
    );
    let output = Fixture::new(
        &template(
            param,
            &single_loop(
                "    until: 'true'\n    maxIterations: 2\n",
                "  outputVariables:\n  - {name: O, type: RANGE_EXPR, collect: LAST, value: \"{{Param.S}}\", maxLength: 3}\n",
                "",
            ),
        ),
        &[],
    );
    let job = output.job();
    let run = run_loop(&output, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the value of loop output 'O':\n{}",
            expected(&[(
                "steps[0] -> outputVariables[0] -> value",
                "Loop output 'O': value length 5 exceeds maximum 3\n  {{Param.S}}"
            )])
        )
    );
    // Static, the same values are reported by template validation.
    assert_eq!(
        decode_err(&template(
            "",
            &single_loop(
                "    variables:\n    - {name: R, type: RANGE_EXPR, initial: \"{{'1,2,3'}}\", next: '{{Loop.R}}', maxLength: 3}\n    until: 'true'\n    maxIterations: 2\n",
                "  outputVariables:\n  - {name: O, type: RANGE_EXPR, collect: LAST, value: \"{{'1,2,3'}}\", maxLength: 3}\n",
                "",
            ),
        )),
        expected(&[
            (
                "steps[0] -> loop -> variables[0] -> initial",
                "Loop variable 'R': value length 5 exceeds maximum 3\n  {{'1,2,3'}}"
            ),
            (
                "steps[0] -> outputVariables[0] -> value",
                "Loop output 'O': value length 5 exceeds maximum 3\n  {{'1,2,3'}}"
            ),
        ])
    );
}

/// Each element of an `APPEND` loop output counts as its own JSON, for
/// every list element type (RFC 0013 §Limits item 4).
#[test]
fn append_elements_are_measured_for_each_element_type() {
    for (ty, value, size) in [
        ("'LIST[BOOL]'", "'{{true}}'", 4),
        ("'LIST[FLOAT]'", "'{{1.5}}'", 3),
        ("'LIST[LIST[INT]]'", "'{{[1, 22]}}'", 6),
        ("'LIST[INT]'", "'{{0}}'", 1),
        ("'LIST[STRING]'", "'{{\"ab\"}}'", 4),
    ] {
        let tpl = template(
            "",
            &single_loop(
                "    until: 'true'\n    maxIterations: 2\n",
                &format!("  outputVariables:\n  - {{name: H, type: {ty}, collect: APPEND, value: {value}}}\n"),
                "",
            ),
        );
        let limits = |n| CallerLimits {
            max_loop_value_bytes: Some(n),
            ..Default::default()
        };
        let fx = Fixture::with_limits(&tpl, &[], limits(size));
        let job = fx.job();
        run_loop(&fx, &job, "L", &StepInputs::new(), nothing).result();
        let fx = Fixture::with_limits(&tpl, &[], limits(size - 1));
        let job = fx.job();
        let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
        assert_eq!(
            run.failure(),
            format!(
                "Loop 'L' failed at the boundary of iteration 0, in the size of its values:\n{}",
                size_message(size, size - 1)
            ),
            "{ty} {value}"
        );
    }
}

/// `CallerLimits::max_step_script_size` and `max_environment_size` apply to
/// a loop's body Steps, which are Steps of the template (RFC 0013 §Limits
/// item 3), at Job creation as for a top-level Step.
#[test]
fn script_and_environment_size_limits_apply_to_body_steps() {
    let long = "x".repeat(120);
    let body = |envs: &str| {
        template(
            "",
            &format!(
                "- name: L\n  loop:\n    until: 'true'\n    maxIterations: 2\n    steps:\n    - name: B\n{envs}      script: {{actions: {{onRun: {{command: {long}}}}}}}\n"
            ),
        )
    };
    let limits = |script: Option<usize>, env: Option<usize>| CallerLimits {
        max_step_script_size: script,
        max_environment_size: env,
        ..Default::default()
    };
    let err = Fixture::with_limits(&body(""), &[], limits(Some(60), None))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Model validation error: 1 validation error for Template\nTemplate: Step 'B' script size (234 bytes) exceeds caller limit of 60 bytes."
    );
    let with_env = body(&format!(
        "      stepEnvironments:\n      - name: SE\n        script: {{actions: {{onEnter: {{command: {long}}}}}}}\n"
    ));
    let err = Fixture::with_limits(&with_env, &[], limits(None, Some(60)))
        .create()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Model validation error: 1 validation error for Template\nTemplate: Environment 'SE' size (309 bytes) exceeds caller limit of 60 bytes."
    );
    // Within the limits, the loop is created.
    Fixture::with_limits(&with_env, &[], limits(Some(1000), Some(1000))).job();
    // A disabled Step Environment counts as written, in a body Step and in a
    // top-level Step alike, so the limit does not depend on when its
    // enableIf is decided.
    let disabled = |at_top: bool| {
        if at_top {
            template(
                "",
                &format!(
                    "- name: T\n  stepEnvironments:\n  - name: SE\n    enableIf: 'false'\n    script: {{actions: {{onEnter: {{command: {long}}}}}}}\n  script: {{actions: {{onRun: {{command: echo}}}}}}\n"
                ),
            )
        } else {
            body(&format!(
                "      stepEnvironments:\n      - name: SE\n        enableIf: 'false'\n        script: {{actions: {{onEnter: {{command: {long}}}}}}}\n"
            ))
        }
    };
    for at_top in [false, true] {
        let err = Fixture::with_limits(&disabled(at_top), &[], limits(None, Some(60)))
            .create()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Template: Environment 'SE' size (")
                && err.ends_with(" bytes) exceeds caller limit of 60 bytes."),
            "at_top={at_top}: {err}"
        );
    }
}

/// `loop_inputs` lists the `Steps.*` symbols from outside a loop that its
/// groups, boundary, and body Steps (groups, scripts, Step Environments)
/// read; not those of its own body Steps.
#[test]
fn loop_inputs_lists_what_a_loop_reads_from_outside() {
    let fx = Fixture::new(
        &template(
            "",
            &format!(
                "- name: P
  parameterSpace:
    taskParameterDefinitions: [{{name: F, type: INT, range: '1-3'}}]
  outputVariables: [{{name: Go, type: BOOL}}, {{name: Num, type: INT}}, {{name: S, type: STRING}}, {{name: T, type: STRING}}]
  {SCRIPT}
- name: L
  dependencies: [{{dependsOn: P}}]
  enableIf: 'Steps.P.Output.Go[0]'
  loop:
    until: 'Loop.Iteration >= Steps.P.Output.Num[0]'
    maxIterations: 3
    steps:
    - name: A
      outputVariables: [{{name: Out, type: INT}}]
      parameterSpace:
        taskParameterDefinitions: [{{name: X, type: INT, range: '{{{{Steps.P.TaskParam.F}}}}'}}]
      stepEnvironments:
      - name: SE
        script: {{actions: {{onEnter: {{command: echo, args: ['{{{{Steps.P.Output.T}}}}']}}}}}}
      script: {{actions: {{onRun: {{command: echo, args: ['{{{{Steps.P.Output.S}}}}']}}}}}}
    - name: B
      dependencies: [{{dependsOn: A}}]
      enableIf: 'Steps.A.Output.Out[0] > 0'
      {SCRIPT}
"
            ),
        ),
        &[],
    );
    assert_eq!(
        openjd_model::loop_inputs(&fx.jt, 0),
        [
            "Steps.P.Output.Go",
            "Steps.P.Output.Num",
            "Steps.P.Output.S",
            "Steps.P.Output.T",
            "Steps.P.TaskParam.F",
        ]
    );
    assert!(openjd_model::loop_inputs(&fx.jt, 1).is_empty());
}

/// A loop that reads a producer's TaskParam lists too large for any
/// expression to read fails where it reads them: its enablement group or
/// start group at Job creation, the boundary field that reads them, and a
/// body Step instance's script in attach_step_inputs.
#[test]
fn a_loop_reading_refused_task_params_fails_where_it_reads_them() {
    let why = "Step 'P' has 100 Tasks, so its Steps.P.TaskParam lists need more than the expression memory limit of 863 bytes together; they are not built, and no expression can read them.";
    let refused = format!("'Steps.P.TaskParam.F' cannot be read: {why}");
    let read = "len(Steps.P.TaskParam.F)";
    // The caret under `read` (and under `Param.Use and {read}`).
    let caret = "    ~~~~~~~~~~~~~~~~~~^";
    let fixture = |enable: &str, initial: &str, value: &str, script: &str, use_it: &str| {
        Fixture::with_limits(
            &template(
                "parameterDefinitions:\n- {name: Use, type: BOOL}\n",
                &format!(
                    "- name: P
  parameterSpace:
    taskParameterDefinitions: [{{name: F, type: INT, range: '1-100'}}]
  {SCRIPT}
- name: L
  dependencies: [{{dependsOn: P}}]
{enable}  loop:
    variables: [{{name: K, type: INT, initial: '{{{{{initial}}}}}', next: '{{{{Loop.K}}}}'}}]
    until: 'true'
    maxIterations: 2
    steps:
    - name: W
      script: {{actions: {{onRun: {{command: echo, args: ['{script}']}}}}}}
  outputVariables:
  - {{name: O, type: INT, collect: LAST, value: '{{{{{value}}}}}'}}
"
                ),
            ),
            &[("Use", use_it)],
            CallerLimits {
                max_eval_memory_bytes: Some(863),
                ..Default::default()
            },
        )
    };
    let guarded = format!("{read} if Param.Use else 1");
    // Enablement and start, at Job creation, at the field that reads it.
    let f = fixture(
        &format!("  enableIf: 'Param.Use and {read} > 0'\n"),
        "1",
        "1",
        "w",
        "true",
    );
    assert_eq!(
        f.create().unwrap_err().to_string(),
        expected(&[(
            "steps[1] -> enableIf",
            &format!(
                "could not be evaluated: {refused}\n  Param.Use and {read} > 0\n                {caret}"
            )
        )])
    );
    let f = fixture("", &guarded, "1", "w", "true");
    assert_eq!(
        f.create().unwrap_err().to_string(),
        expected(&[(
            "steps[1] -> loop -> variables[0] -> initial",
            &format!("Loop variable 'K': {refused}\n  {guarded}\n  {caret}")
        )])
    );
    // A branch that is not taken does not read it.
    let f = fixture(
        &format!("  enableIf: 'Param.Use and {read} > 0'\n"),
        "1",
        "1",
        "w",
        "false",
    );
    assert!(matches!(f.job().loops[0].binding, LoopBinding::Skipped));
    let f = fixture("", &guarded, &guarded, "w", "false");
    let job = f.job();
    assert!(matches!(job.loops[0].binding, LoopBinding::Bound(_)));
    let mut deps = StepInputs::new();
    deps.add_tasks_known_within(step(&job, "P"), Some(863))
        .unwrap();
    let run = run_loop(&f, &job, "L", &deps, nothing);
    assert_eq!(out(run.result(), "O"), &ExprValue::Int(1));
    // The boundary, at the field that reads it.
    let f = fixture("", "1", &guarded, "w", "true");
    let job = f.job();
    let run = run_loop(&f, &job, "L", &deps, nothing);
    assert_eq!(
        run.failure(),
        format!(
            "Loop 'L' failed at the boundary of iteration 0, in the value of loop output 'O':\n{}",
            expected(&[(
                "steps[1] -> outputVariables[0] -> value",
                &format!("Loop output 'O': {refused}\n  {guarded}\n  {caret}")
            )])
        )
    );
    // A body Step's script: attach_step_inputs carries the refusal to the
    // worker, where the expression that reads it fails.
    let f = fixture("", "1", "1", "{{Steps.P.TaskParam.F[0]}}", "true");
    let job = f.job();
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let it = start_iteration(&f.jt, &f.params, &f.ctx, &job, 0, &progress, &deps, 0).unwrap();
    let attached = attach_step_inputs(&it.steps[0], &deps).unwrap();
    let symtab = attached
        .resolved_symtab
        .unwrap()
        .to_symtab(openjd_expr::PathFormat::Posix)
        .unwrap();
    assert_eq!(symtab.refusal("Steps.P.TaskParam.F"), Some(why));
}

/// `start_iteration` holds at most the expression memory limit of
/// `TaskParam` lists in all, counting those of the inputs it is given: with
/// P's 864 bytes held, body producer B1's 864 more would pass a 1700-byte
/// limit, so B1's lists are refused and B2, which reads them, fails its Task
/// enumeration group with the reason.
#[test]
fn start_iteration_counts_the_task_param_lists_it_is_given() {
    let fx = Fixture::with_limits(
        &template(
            "",
            "- name: P
  parameterSpace:
    taskParameterDefinitions: [{name: F, type: INT, range: '1-100'}]
  script: {actions: {onRun: {command: echo}}}
- name: L
  dependencies: [{dependsOn: P}]
  loop:
    until: 'true'
    maxIterations: 2
    steps:
    - name: B1
      parameterSpace:
        taskParameterDefinitions: [{name: G, type: INT, range: '1-100'}]
      script: {actions: {onRun: {command: echo}}}
    - name: B2
      dependencies: [{dependsOn: B1}]
      parameterSpace:
        taskParameterDefinitions: [{name: H, type: INT, range: '{{Steps.B1.TaskParam.G[0:2]}}'}]
      script: {actions: {onRun: {command: echo}}}
",
        ),
        &[],
        CallerLimits {
            max_eval_memory_bytes: Some(1700),
            ..Default::default()
        },
    );
    let job = fx.job();
    let mut deps = StepInputs::new();
    deps.add_tasks_known_within(&job.steps[0], Some(1700))
        .unwrap();
    assert!(deps.get("Steps.P.TaskParam.F").is_some());
    let progress = LoopProgress::new(&job.loops[0]).unwrap();
    let e = start_iteration(&fx.jt, &fx.params, &fx.ctx, &job, 0, &progress, &deps, 0).unwrap_err();
    assert_eq!(e.step, "L[0].B2");
    assert!(
        e.to_string().contains(
            "'Steps.B1.TaskParam.G' cannot be read: Step 'B1' has 100 Tasks, so its Steps.B1.TaskParam lists need 864 bytes together, and with the 864 bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of 1700 bytes; they are not built, and no expression can read them."
        ),
        "{e}"
    );
    // Without P's lists, B2 binds.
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
    assert_eq!(it.steps[1].tasks_known(), Some(2));
}

/// A loop variable or loop output keeps a float's spelling up to 1,024
/// characters, as a stored float does, and only its number past that, so a
/// loop holds no more text than its measured size allows: `1.50` stays
/// `1.50`, and 1,025 characters of `0` before `3.5` read as `3.5`.
#[test]
fn a_loop_keeps_a_float_spelling_of_at_most_1024_characters() {
    let fx = Fixture::new(
        &template(
            "",
            &single_loop(
                "    variables:\n    - {name: V, type: FLOAT, initial: \"{{'0' * 1021}}3.5\", next: \"1.50\"}\n    maxIterations: 3\n    until: 'Loop.Iteration >= 1'\n",
                "  outputVariables:\n  - {name: H, type: 'LIST[FLOAT]', collect: APPEND, value: \"{{'0' * 1022 if Loop.Iteration == 0 else ''}}3.5\"}\n",
                "",
            ),
        ),
        &[],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    let first = format!("{}3.5", "0".repeat(1021));
    assert_eq!(run.iterations[0].1["V"].to_display_string(), first);
    assert_eq!(run.iterations[1].1["V"].to_display_string(), "1.50");
    assert_eq!(out(run.result(), "H").to_display_string(), "[3.5, 3.5]");
    // A value already a float (a FLOAT job parameter, which keeps a spelling
    // of any length) is capped too.
    let fx = Fixture::new(
        &template(
            "parameterDefinitions:\n- {name: F, type: FLOAT}\n",
            &single_loop(
                "    variables:\n    - {name: V, type: FLOAT, initial: \"{{Param.F}}\", next: \"{{Loop.V}}\"}\n    maxIterations: 3\n    until: 'Loop.Iteration >= 0'\n",
                "",
                "",
            ),
        ),
        &[("F", &format!("{}3.5", "0".repeat(1100)))],
    );
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    assert_eq!(run.iterations[0].1["V"].to_display_string(), "3.5");
}

/// A float is measured by its number whatever spelling it keeps, as RFC
/// 0013 §Limits item 4 measures it, so a loop the RFC says a scheduler must
/// accept is not refused for its spellings: a 1,000-character spelling of 0
/// counts 1 byte, and a list of two of them 5.
#[test]
fn a_float_is_measured_by_its_number_whatever_its_spelling() {
    let spelled = format!("0.{}", "0".repeat(998));
    let v = format!(
        "{{name: V, type: FLOAT, initial: '{{{{\"{spelled}\"}}}}', next: '{{{{Loop.V}}}}'}}"
    );
    assert_eq!(size_err(&v, "", 1), None);
    let l = format!(
        "{{name: V, type: 'LIST[FLOAT]', initial: '{{{{[\"{spelled}\", \"{spelled}\"]}}}}', next: '{{{{Loop.V}}}}'}}"
    );
    assert_eq!(size_err(&l, "", 5), None);
    assert_eq!(size_err(&l, "", 4), Some(size_message(5, 4)));
}

/// Whether a list keeps no buffer beyond the 64-byte slot per element its
/// memory is measured by, at any depth.
fn fits_its_measure(v: &ExprValue) -> bool {
    match v {
        ExprValue::ListBool(items) => items.capacity() <= 64 * items.len(),
        ExprValue::ListInt(items) => items.capacity() * 8 <= 64 * items.len(),
        ExprValue::ListFloat(items) => items.capacity() * 24 <= 64 * items.len(),
        ExprValue::ListString(items, _) => items.capacity() * 24 <= 64 * items.len(),
        ExprValue::ListList(items, _, _) => {
            items.capacity() <= items.len() && items.iter().all(fits_its_measure)
        }
        other => panic!("not a list this test builds: {other:?}"),
    }
}

#[test]
fn loop_values_keep_no_list_capacity_beyond_their_measure() {
    // A list EXPR builds by `+` keeps a buffer of about twice its length,
    // and an `APPEND` push would double its buffer too; the loop stores
    // neither.
    let tpl = template(
        "",
        &single_loop(
            "    until: 'Loop.Iteration >= 19'
    maxIterations: 20
",
            "  outputVariables:
  - {name: H, type: 'LIST[INT]', collect: APPEND, value: '{{1}}'}
  - {name: S, type: 'LIST[INT]', collect: LAST, value: '{{[1] * 999 + [2]}}'}
  - {name: Outer, type: 'LIST[LIST[INT]]', collect: LAST, value: '{{[[1]] * 999 + [[2]]}}'}
  - {name: Inner, type: 'LIST[LIST[INT]]', collect: LAST, value: '{{[[1] * 999 + [2]]}}'}
  - {name: B, type: 'LIST[BOOL]', collect: LAST, value: '{{[true] * 999 + [false]}}'}
  - {name: F, type: 'LIST[FLOAT]', collect: LAST, value: '{{[1.5] * 999 + [2.5]}}'}
  - {name: T, type: 'LIST[STRING]', collect: LAST, value: '{{[''a''] * 999 + [''b'']}}'}
",
            "",
        ),
    );
    let fx = Fixture::with_limits(&tpl, &[], memory_limit(usize::MAX));
    let job = fx.job();
    let run = run_loop(&fx, &job, "L", &StepInputs::new(), nothing);
    let r = run.result();
    assert_eq!(r.iterations, 20);
    for name in ["H", "S", "Outer", "Inner", "B", "F", "T"] {
        assert!(fits_its_measure(out(r, name)), "{name}: {:?}", out(r, name));
    }
    assert_eq!(out(r, "H"), &ints(&[1; 20]));
}
