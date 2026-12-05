// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `Job.EnvNames` (Template Schemas §7.3.1) where `CONTROL_FLOW` evaluates
//! at Job creation and at step input binding: a Step's `enableIf`, its
//! `let` bindings and parameter space once its inputs are known, also with
//! attached Environment Templates, and Job outputs. A `CONTROL_FLOW`
//! template lists `ENV_PARAMS` (RFC 0011), so the name is bound in each,
//! with the names of the Job's Environments. Loops are in
//! `test_control_flow_loops_running.rs` and the evaluation once for the Job
//! in `test_control_flow_evaluated_for_the_job.rs`.
//!
//! The cost tests check that job creation with `CONTROL_FLOW` stays linear
//! in the Job Environments, as the cost tests in
//! `test_env_params_job_creation.rs` do without it.

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::ExprValue;
use openjd_model::job::{JobOutputValue, StepBinding, StepInputs};
use openjd_model::{
    advance_step_binding, attach_step_inputs, create_job, create_job_with_environment_templates,
    decode_job_template, evaluate_job_output, AttachedEnvironmentTemplate, CallerLimits,
    StepParameterSpaceIterator,
};

use super::control_flow_binding_support::{
    decode, header, index, outputs, step, succeeded, Fixture,
};
use super::env_params_common::{env_ok, job_params_with, ENV_HEAD};

/// Job Environments `A` and `B`, a producer `P` with an INT output
/// `Count`, and `steps` after it.
fn template(job_outputs: &str, steps: &str) -> String {
    format!(
        "{}jobEnvironments:
- {{name: A, variables: {{V: a}}}}
- {{name: B, variables: {{V: b}}}}
{job_outputs}steps:
- name: P
  outputVariables: [{{name: Count, type: INT}}]
  script: {{actions: {{onRun: {{command: x}}}}}}
{steps}",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    )
}

/// The display values of the first Task parameter of `step`, with chunking off.
fn task_values(step: &openjd_model::job::Step) -> Vec<String> {
    let space = step.parameter_space.as_ref().unwrap();
    StepParameterSpaceIterator::new_with_chunk_override(space, Some(1))
        .unwrap()
        .map(|set| set.values().next().unwrap().value.to_display_string())
        .collect()
}

/// A Step `enableIf` that reads only `Job.EnvNames` is decided at Job
/// creation, with the names of the Job's Environments.
#[test]
fn a_step_enable_if_reads_job_env_names_at_job_creation() {
    let f = Fixture::new(
        &template(
            "",
            "- name: Kept
  enableIf: \"Job.EnvNames == ['A', 'B']\"
  script: {actions: {onRun: {command: x}}}
- name: Dropped
  enableIf: \"'Z' in Job.EnvNames\"
  script: {actions: {onRun: {command: x}}}
",
        ),
        &[],
    );
    let job = f.job();
    assert_eq!(step(&job, "Kept").binding, StepBinding::Bound);
    assert_eq!(step(&job, "Dropped").binding, StepBinding::Skipped);
}

/// A pending Step's `enableIf`, `let` binding, parameter space, host
/// requirements and Step Environments' `enableIf` that read `Job.EnvNames`
/// beside a `Steps.*` value are evaluated at step input binding with the
/// names of the Job's Environments, and the bound Step keeps the value for
/// its script.
#[test]
fn a_pending_steps_fields_read_job_env_names_at_step_input_binding() {
    let f = Fixture::new(
        &template(
            "",
            "- name: C
  dependencies: [{dependsOn: P}]
  enableIf: Steps.P.Output.Count < len(Job.EnvNames)
  let:
  - n = Steps.P.Output.Count + len(Job.EnvNames)
  parameterSpace:
    taskParameterDefinitions:
    - name: E
      type: STRING
      range: \"{{[e + string(Steps.P.Output.Count) for e in Job.EnvNames]}}\"
  hostRequirements:
    amounts: [{name: amount.worker.gpu, min: '{{Steps.P.Output.Count + len(Job.EnvNames)}}'}]
  stepEnvironments:
  - name: SE1
    enableIf: \"Steps.P.Output.Count == 1 and 'A' in Job.EnvNames\"
    variables: {V: v}
  - name: SE2
    enableIf: \"'Z' in Job.EnvNames\"
    variables: {V: v}
  script: {actions: {onRun: {command: x, args: ['{{n}}', '{{Job.EnvNames[1]}}']}}}
",
        ),
        &[],
    );
    let mut job = f.job();
    assert!(matches!(
        step(&job, "C").binding,
        StepBinding::PendingInputs(_)
    ));
    let advanced = f
        .advance(
            &mut job,
            "C",
            |job| {
                let mut inputs = StepInputs::new();
                succeeded(
                    &mut inputs,
                    job,
                    "P",
                    &[outputs(&[("Count", ExprValue::Int(1))])],
                );
                inputs
            },
            0,
        )
        .unwrap();
    assert_eq!(advanced.binding, StepBinding::Bound);
    assert_eq!(task_values(&advanced), ["A1", "B1"]);
    let amounts = advanced
        .host_requirements
        .as_ref()
        .unwrap()
        .amounts
        .as_ref()
        .unwrap();
    assert_eq!(amounts[0].min, Some(3.0));
    let entered: Vec<&str> = advanced
        .step_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(entered, ["SE1"]);
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        &job,
        "P",
        &[outputs(&[("Count", ExprValue::Int(1))])],
    );
    let symtab = attach_step_inputs(&advanced, &inputs)
        .unwrap()
        .resolved_symtab
        .unwrap()
        .to_symtab(PathFormat::Posix)
        .unwrap();
    assert_eq!(symtab.get_value("n"), Some(&ExprValue::Int(3)));
    // The bound Step keeps the value for its script, which reads it on the worker.
    assert_eq!(
        symtab
            .get_value("Job.EnvNames")
            .map(|v| v.to_display_string()),
        Some(r#"["A", "B"]"#.to_string())
    );

    // With a Count of 2, `enableIf` is false: the Step is skipped.
    let mut job = f.job();
    let skipped = f
        .advance(
            &mut job,
            "C",
            |job| {
                let mut inputs = StepInputs::new();
                succeeded(
                    &mut inputs,
                    job,
                    "P",
                    &[outputs(&[("Count", ExprValue::Int(2))])],
                );
                inputs
            },
            0,
        )
        .unwrap();
    assert_eq!(skipped.binding, StepBinding::Skipped);
}

/// A Job output that reads `Job.EnvNames` is evaluated with the names of
/// the Job's Environments, at Job creation when that is all it reads, and
/// later beside a `Steps.*` value.
#[test]
fn a_job_output_reads_job_env_names() {
    let f = Fixture::new(
        &template(
            "jobOutputDefinitions:
- {name: Names, type: 'LIST[STRING]', value: '{{Job.EnvNames}}'}
- {name: Total, type: INT, value: '{{len(Job.EnvNames) + Steps.P.Output.Count}}'}
",
            "",
        ),
        &[],
    );
    let job = f.job();
    let evaluated: Vec<_> = job
        .outputs
        .iter()
        .flatten()
        .map(|o| o.evaluated.clone())
        .collect();
    let names = ExprValue::make_list(
        vec![ExprValue::String("A".into()), ExprValue::String("B".into())],
        openjd_expr::ExprType::STRING,
    )
    .unwrap();
    assert_eq!(evaluated, [Some(JobOutputValue::Value(names)), None]);
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        &job,
        "P",
        &[outputs(&[("Count", ExprValue::Int(5))])],
    );
    assert_eq!(
        evaluate_job_output(&f.jt, &f.params, &f.ctx, &job, 1, &inputs).unwrap(),
        Some(ExprValue::Int(7))
    );
}

/// With an attached Environment Template, `Job.EnvNames` at step input
/// binding lists the attached Environment first, as at Job creation:
/// binding takes the names from the created Job's Environments, and Job
/// creation from the submission's.
#[test]
fn job_env_names_at_step_input_binding_lists_the_attached_environments() {
    let jt = decode(&template(
        "jobOutputDefinitions:
- {name: Names, type: 'LIST[STRING]', value: '{{Job.EnvNames}}'}
",
        "- name: C
  dependencies: [{dependsOn: P}]
  parameterSpace:
    taskParameterDefinitions:
    - name: E
      type: STRING
      range: \"{{[e + string(Steps.P.Output.Count) for e in Job.EnvNames]}}\"
  script: {actions: {onRun: {command: x}}}
",
    ));
    let envs = [env_ok(&format!(
        "{ENV_HEAD}environment: {{name: Att, variables: {{V: att}}}}\n"
    ))];
    let params = job_params_with(&jt, &[], &envs);
    let ctx = jt.default_validation_context();
    let attached: Vec<_> = envs.iter().map(AttachedEnvironmentTemplate::new).collect();
    let job = create_job_with_environment_templates(&jt, &attached, &params, &ctx)
        .unwrap()
        .job;
    let names = ExprValue::make_list(
        ["Att", "A", "B"]
            .iter()
            .map(|n| ExprValue::String(n.to_string()))
            .collect(),
        openjd_expr::ExprType::STRING,
    )
    .unwrap();
    assert_eq!(
        job.outputs.as_ref().unwrap()[0].evaluated,
        Some(JobOutputValue::Value(names))
    );
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        &job,
        "P",
        &[outputs(&[("Count", ExprValue::Int(1))])],
    );
    let advanced =
        advance_step_binding(&jt, &params, &ctx, &job, index(&job, "C"), &inputs, 0).unwrap();
    assert_eq!(task_values(&advanced), ["Att1", "A1", "B1"]);
}

// ── Cost ─────────────────────────────────────────────────────────────

/// Run `f` on its own thread and fail if it does not finish within `limit`.
fn within_deadline<F: FnOnce() + Send + 'static>(limit: std::time::Duration, f: F) {
    let (done, finished) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        f();
        let _ = done.send(());
    });
    match finished.recv_timeout(limit) {
        Ok(()) => worker.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().unwrap_err())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("did not finish within {limit:?}: is job creation quadratic in the Job Environments?")
        }
    }
}

/// A `CONTROL_FLOW` Job Template with `extensions`, `count` Job
/// Environments `E0`, `E1`, ... each written as `env` with `NAME` for its
/// name, and `steps` Steps that each depend on the producer `P`, so their
/// Environment selections wait for step input binding.
fn many_job_environments(extensions: &str, env: &str, count: usize, steps: usize) -> String {
    let mut src = format!("{}jobEnvironments:\n", header(extensions));
    for i in 0..count {
        src.push_str(&env.replace("NAME", &format!("E{i}")));
    }
    src.push_str(
        "steps:\n- name: P\n  outputVariables: [{name: Go, type: BOOL}]\n  script: {actions: {onRun: {command: x}}}\n",
    );
    for k in 0..steps {
        src.push_str(&format!(
            "- name: S{k}\n  enableIf: Steps.P.Output.Go\n  dependencies: [{{dependsOn: P}}]\n  script: {{actions: {{onRun: {{command: x}}}}}}\n"
        ));
    }
    src
}

/// Create the Job from `src` within `limit`; decoding is not timed.
fn creates_within(src: &str, limit: std::time::Duration) {
    let value: serde_json::Value = serde_saphyr::from_str(src).unwrap();
    let jt = decode_job_template(
        value,
        Some(&["EXPR", "ENV_PARAMS", "CONTROL_FLOW", "WRAP_ACTIONS"]),
        &CallerLimits::default(),
    )
    .unwrap();
    let params = super::control_flow_binding_support::params(&jt, &[]);
    let ctx = jt.default_validation_context();
    within_deadline(limit, move || {
        create_job(&jt, &params, &ctx).unwrap();
    });
}

/// As `test_env_params_job_creation.rs`'s
/// `job_creation_is_linear_in_job_environments_that_do_not_read_job_env_names`,
/// with `CONTROL_FLOW` and Steps whose selections wait for step input
/// binding: the Job Environments' carried-forward checks do not copy
/// `Job.EnvNames` when they do not read it. In a debug build, job creation
/// takes about 0.6 s, and about 12 s with the copy.
#[test]
fn job_creation_with_control_flow_is_linear_in_job_environments_that_do_not_read_job_env_names() {
    creates_within(
        &many_job_environments(
            "[EXPR, ENV_PARAMS, CONTROL_FLOW]",
            "- {name: NAME, variables: {V: v}}\n",
            12_000,
            1,
        ),
        std::time::Duration::from_secs(4),
    );
}

/// As `test_env_params_job_creation.rs`'s
/// `the_single_layer_check_is_linear_in_job_environments_per_step`, with
/// `CONTROL_FLOW`, where each pending Step's Environment selection also
/// lists its wrap layers. In a debug build, job creation takes about 0.8 s,
/// and about 13 s with a scan of every Job Environment per wrapping one.
#[test]
fn the_wrap_layers_of_a_pending_selection_are_linear_in_job_environments_per_step() {
    creates_within(
        &many_job_environments(
            "[EXPR, ENV_PARAMS, CONTROL_FLOW, WRAP_ACTIONS]",
            "- {name: NAME, activation: ON_REQUEST, script: {actions: {onWrapEnvEnter: {command: x}, \
               onWrapTaskRun: {command: x}, onWrapEnvExit: {command: x}}}}\n",
            3_000,
            50,
        ),
        std::time::Duration::from_secs(5),
    );
}
