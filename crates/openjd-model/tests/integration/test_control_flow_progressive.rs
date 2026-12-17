// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW` (RFC 0011) progressive step input binding: each group of a
//! pending Step is evaluated as soon as its inputs are concrete, `enableIf`
//! first, and the first failing group fails the Step. Each test asserts the
//! Step's binding after every `create_job` or `advance_step_binding` call.

use openjd_expr::ExprValue;
use openjd_model::job::{
    BindingReport, GroupReport, GroupState, HostRequirements, KnownBeforeFailure,
    MaterializationGroup, PendingBinding, ProducerState, StepBinding, StepInputs,
};

use super::control_flow_binding_support::*;

/// Producers `P` (output `Count`) and `Q` (depends on `P`, output `Gpu`), and a
/// consumer `C` that depends on both: its range reads `P`, its host
/// requirements read `Q`.
fn p_q_c(c_extra: &str) -> String {
    p_q_c_script(c_extra, "{actions: {onRun: {command: echo}}}")
}

/// [`p_q_c`] with `C`'s `script` given as flow YAML.
fn p_q_c_script(c_extra: &str, c_script: &str) -> String {
    format!(
        "{}parameterDefinitions: [{{name: Ok, type: BOOL, default: true}}]
steps:
  - name: P
    outputVariables: [{{name: Count, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: Q
    dependencies: [{{dependsOn: P}}]
    outputVariables: [{{name: Gpu, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: P}}, {{dependsOn: Q}}]
    parameterSpace:
      taskParameterDefinitions:
        - {{name: X, type: INT, range: '{{{{range(Steps.P.Output.Count)}}}}'}}
    hostRequirements:
      amounts: [{{name: amount.worker.gpu, min: '{{{{Steps.Q.Output.Gpu}}}}'}}]
{c_extra}    script: {c_script}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    )
}

fn waiting<T>(on: &[&str]) -> GroupState<T> {
    GroupState::Waiting {
        on: on.iter().map(|s| s.to_string()).collect(),
    }
}

fn n_is(job: &openjd_model::job::Job, n: i64) -> StepInputs {
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        job,
        "P",
        &[outputs(&[("Count", ExprValue::Int(n))])],
    );
    inputs
}

fn gpu_is(job: &openjd_model::job::Job, gpu: i64) -> StepInputs {
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        job,
        "Q",
        &[outputs(&[("Gpu", ExprValue::Int(gpu))])],
    );
    inputs
}

fn both(job: &openjd_model::job::Job, n: i64, gpu: i64) -> StepInputs {
    let mut inputs = n_is(job, n);
    succeeded(
        &mut inputs,
        job,
        "Q",
        &[outputs(&[("Gpu", ExprValue::Int(gpu))])],
    );
    inputs
}

fn gpu_hr(min: f64) -> HostRequirements {
    serde_json::from_value(serde_json::json!({
        "amounts": [{"name": "amount.worker.gpu", "min": min, "max": null}],
        "attributes": null,
    }))
    .unwrap()
}

#[test]
fn tasks_become_known_before_host_requirements() {
    let f = Fixture::new(&p_q_c(""), &[]);
    let mut job = f.job();
    assert_eq!(step(&job, "P").binding, StepBinding::Bound);
    assert_eq!(step(&job, "Q").binding, StepBinding::Bound);
    assert_eq!(
        step(&job, "C").binding,
        StepBinding::PendingInputs(PendingBinding {
            enablement: GroupState::Known(()),
            tasks: waiting(&["Steps.P.Output.Count"]),
            host_requirements: waiting(&["Steps.Q.Output.Gpu"]),
            remaining: GroupState::Known(()),
            environment_selection: None,
            environment_host_requirements: vec![],
            wrap_layers: vec![],
            producers: vec!["P".into(), "Q".into()],
        })
    );
    assert_eq!(step(&job, "C").tasks_known(), None);

    // After P alone: Tasks known, host requirements still waiting for Q.
    let c = f.advance(&mut job, "C", |j| n_is(j, 3), 0).unwrap();
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("C is still pending: {:?}", c.binding);
    };
    assert!(matches!(p.tasks, GroupState::Known(Some(_))));
    assert_eq!(p.host_requirements, waiting(&["Steps.Q.Output.Gpu"]));
    assert_eq!(c.tasks_known(), Some(3));
    assert_eq!(
        c.parameter_space, None,
        "a pending Step keeps no partial fields"
    );
    assert_eq!(
        c.binding_report(),
        Some(BindingReport {
            enablement: GroupReport::Known,
            tasks: GroupReport::Known,
            host_requirements: GroupReport::Waiting {
                on: vec!["Steps.Q.Output.Gpu".into()],
                for_enablement: false,
            },
            remaining: GroupReport::Known,
        })
    );
    // P's values are needed again on every later call.
    assert_eq!(c.input_producers(), ["P", "Q"]);

    // After Q too: bound, with both moved into the Step's fields.
    let c = f.advance(&mut job, "C", |j| both(j, 3, 1), 0).unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    assert_eq!(c.tasks_known(), Some(3));
    assert_eq!(c.host_requirements, Some(gpu_hr(1.0)));
    assert!(c.parameter_space.is_some());
    assert!(c.resolved_symtab.is_some());
    assert_eq!(c.binding_report(), None);
}

#[test]
fn host_requirements_become_known_before_tasks() {
    let f = Fixture::new(&p_q_c(""), &[]);
    let mut job = f.job();
    let c = f.advance(&mut job, "C", |j| gpu_is(j, 2), 0).unwrap();
    assert_eq!(
        c.binding,
        StepBinding::PendingInputs(PendingBinding {
            enablement: GroupState::Known(()),
            tasks: waiting(&["Steps.P.Output.Count"]),
            host_requirements: GroupState::Known(Some(gpu_hr(2.0))),
            remaining: GroupState::Known(()),
            environment_selection: None,
            environment_host_requirements: vec![],
            wrap_layers: vec![],
            producers: vec!["P".into(), "Q".into()],
        })
    );
    assert_eq!(
        c.host_requirements, None,
        "a pending Step keeps no partial fields"
    );
    let c = f.advance(&mut job, "C", |j| both(j, 2, 2), 0).unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    assert_eq!(c.tasks_known(), Some(2));
    assert_eq!(c.host_requirements, Some(gpu_hr(2.0)));
}

#[test]
fn a_known_group_is_kept_and_not_evaluated_again() {
    // With N=3 known, a later call whose inputs say N=5 keeps the Tasks
    // already known: a known group is never evaluated again.
    let f = Fixture::new(&p_q_c(""), &[]);
    let mut job = f.job();
    f.advance(&mut job, "C", |j| n_is(j, 3), 0).unwrap();
    let c = f.advance(&mut job, "C", |j| both(j, 5, 1), 0).unwrap();
    assert_eq!(c.tasks_known(), Some(3));
}

#[test]
fn a_call_with_no_new_inputs_returns_the_step_unchanged() {
    let f = Fixture::new(&p_q_c(""), &[]);
    let mut job = f.job();
    let before = step(&job, "C").clone();
    let c = f.advance(&mut job, "C", |_| StepInputs::new(), 0).unwrap();
    assert_eq!(c, before);
    let partial = f.advance(&mut job, "C", |j| n_is(j, 3), 0).unwrap();
    let again = f.advance(&mut job, "C", |j| n_is(j, 3), 0).unwrap();
    assert_eq!(again, partial);
}

#[test]
fn a_bound_or_skipped_step_is_returned_unchanged() {
    let f = Fixture::new(&p_q_c(""), &[]);
    let mut job = f.job();
    let p = step(&job, "P").clone();
    assert_eq!(
        f.advance(&mut job, "P", |_| StepInputs::new(), 0).unwrap(),
        p
    );
}

/// `C` with a dynamic `enableIf` that reads `Q`, and a range that would fail
/// unless `Ok` is false.
fn dynamic_enable_if() -> String {
    p_q_c("    enableIf: 'Steps.Q.Output.Gpu > 0'\n").replace(
        "range: '{{range(Steps.P.Output.Count)}}'",
        "range: '{{range(Steps.P.Output.Count) if Param.Ok else fail(\"bad range\")}}'",
    )
}

#[test]
fn a_dynamic_enable_if_keeps_every_group_waiting() {
    let f = Fixture::new(&dynamic_enable_if(), &[("Ok", "false")]);
    let mut job = f.job();
    // Nothing else is evaluated before enableIf is decided, so the failing
    // range is not reported at job creation.
    let expect_all_waiting = |job: &openjd_model::job::Job, tasks_on: &[&str], host_on: &[&str]| {
        assert_eq!(
            step(job, "C").binding,
            StepBinding::PendingInputs(PendingBinding {
                enablement: waiting(&["Steps.Q.Output.Gpu"]),
                tasks: waiting(tasks_on),
                host_requirements: waiting(host_on),
                remaining: waiting(&[]),
                environment_selection: None,
                environment_host_requirements: vec![],
                wrap_layers: vec![],
                producers: vec!["P".into(), "Q".into()],
            })
        );
    };
    expect_all_waiting(&job, &["Steps.P.Output.Count"], &["Steps.Q.Output.Gpu"]);
    assert_eq!(
        step(&job, "C").binding_report().unwrap().tasks,
        GroupReport::Waiting {
            on: vec!["Steps.P.Output.Count".into()],
            for_enablement: true,
        }
    );
    // P's value makes the range's input concrete, but enableIf still waits:
    // each group's `on` is recomputed, and nothing is evaluated.
    f.advance(&mut job, "C", |j| n_is(j, 2), 0).unwrap();
    expect_all_waiting(&job, &[], &["Steps.Q.Output.Gpu"]);
    // enableIf true: the range fails, at once.
    let err = f
        .advance(&mut job, "C", |j| both(j, 2, 1), 0)
        .expect_err("the range fails");
    assert_eq!(err.group, MaterializationGroup::TaskEnumeration);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its Task enumeration group:\n{}",
            expected(&[(
                "steps[2] -> parameterSpace -> taskParameterDefinitions[0] -> range",
                "bad range\n  range(Steps.P.Output.Count) if Param.Ok else fail(\"bad range\")\n                                               ^~~~~~~~~~~~~~~~~",
            )])
        )
    );
}

#[test]
fn a_dynamic_enable_if_that_is_false_skips_the_step() {
    let f = Fixture::new(&dynamic_enable_if(), &[("Ok", "false")]);
    let mut job = f.job();
    let c = f
        .advance(&mut job, "C", |j| both(j, 2, 0), 0)
        .expect("the failing range is never evaluated");
    assert_eq!(c.binding, StepBinding::Skipped);
    assert_eq!(c.tasks_known(), Some(0));
    assert_eq!(c.parameter_space, None);
}

/// `R` (output `Go: BOOL`) runs when `P`'s `Count` is positive; `C`'s
/// `enableIf` is `R`'s `Go`, which is `null` when `R` is skipped.
fn null_enable_if() -> String {
    format!(
        "{}steps:
  - name: P
    outputVariables: [{{name: Count, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: R
    dependencies: [{{dependsOn: P}}]
    enableIf: 'Steps.P.Output.Count > 0'
    outputVariables: [{{name: Go, type: BOOL}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: R}}]
    enableIf: 'Steps.R.Output.Go'
    script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
    )
}

#[test]
fn an_enable_if_that_resolves_to_null_fails_the_step() {
    let f = Fixture::new(&null_enable_if(), &[]);
    let mut job = f.job();
    let r = f.advance(&mut job, "R", |j| n_is(j, 0), 0).unwrap();
    assert_eq!(r.binding, StepBinding::Skipped);
    let err = f
        .advance(
            &mut job,
            "C",
            |j| {
                let mut inputs = StepInputs::new();
                inputs
                    .add_producer(step(j, "R"), ProducerState::Skipped)
                    .unwrap();
                inputs
            },
            0,
        )
        .expect_err("null is not a bool");
    assert_eq!(err.group, MaterializationGroup::Enablement);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its enablement group:\n{}",
            expected(&[(
                "steps[2] -> enableIf",
                "resolved to null, which does not fit type bool (Template Schemas §7.6).\n  Steps.R.Output.Go",
            )])
        )
    );
    // Its Tasks were never known.
    assert!(err.known_before_failure.is_none(), "{err:?}");
}

#[test]
fn a_failing_range_fails_the_step_while_the_remaining_group_waits() {
    let f = Fixture::new(
        &p_q_c(
            "    stepEnvironments: [{name: E, script: {actions: {onEnter: {command: echo, timeout: '{{Steps.Q.Output.Gpu + 1}}'}}}}]\n",
        )
        .replace(
            "range: '{{range(Steps.P.Output.Count)}}'",
            "range: '{{range(Steps.P.Output.Count) if Steps.P.Output.Count > 0 else fail(\"no frames\")}}'",
        ),
        &[],
    );
    let mut job = f.job();
    let err = f
        .advance(&mut job, "C", |j| n_is(j, 0), 0)
        .expect_err("the range fails as soon as P's value is known");
    assert_eq!(err.group, MaterializationGroup::TaskEnumeration);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its Task enumeration group:\n{}",
            expected(&[(
                "steps[2] -> parameterSpace -> taskParameterDefinitions[0] -> range",
                "no frames\n  range(Steps.P.Output.Count) if Steps.P.Output.Count > 0 else fail(\"no frames\")\n                                                               ^~~~~~~~~~~~~~~~~",
            )])
        )
    );
}

#[test]
fn a_failing_range_that_reads_no_steps_aborts_create_job() {
    // C waits for P's output in its host requirements, but its range reads
    // only a job parameter: it is evaluated at job creation and fails it.
    let template = p_q_c("").replace(
        "range: '{{range(Steps.P.Output.Count)}}'",
        "range: '{{fail(\"no\") if Param.Ok else [1]}}'",
    );
    let err = Fixture::new(&template, &[])
        .create()
        .expect_err("the range fails");
    assert_eq!(
        err.to_string(),
        expected(&[(
            "steps[2] -> parameterSpace -> taskParameterDefinitions[0] -> range",
            "no\n  fail(\"no\") if Param.Ok else [1]\n  ^~~~~~~~~~",
        )])
    );
}

#[test]
fn the_tasks_of_a_pending_producer_make_a_consumers_tasks_known() {
    // M's Tasks are known at creation though it is pending (its host
    // requirements wait for P); D's range reads M's TaskParam, so D's Tasks
    // become known from M's while M is still pending.
    let template = format!(
        "{}steps:
  - name: P
    outputVariables: [{{name: G, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: M
    dependencies: [{{dependsOn: P}}]
    parameterSpace:
      taskParameterDefinitions: [{{name: F, type: INT, range: '1-4'}}]
    hostRequirements:
      amounts: [{{name: amount.worker.gpu, min: '{{{{Steps.P.Output.G}}}}'}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: D
    dependencies: [{{dependsOn: M}}]
    parameterSpace:
      taskParameterDefinitions: [{{name: G, type: INT, range: '{{{{Steps.M.TaskParam.F[1:]}}}}'}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    );
    let f = Fixture::new(&template, &[]);
    let job = f.job();
    assert_eq!(step(&job, "M").tasks_known(), Some(4));
    assert!(matches!(
        step(&job, "M").binding,
        StepBinding::PendingInputs(_)
    ));
    // D is bound at creation from M's TaskParam alone.
    assert_eq!(step(&job, "D").binding, StepBinding::Bound);
    assert_eq!(step(&job, "D").tasks_known(), Some(3));
}

#[test]
fn a_task_count_limit_fails_the_step_when_its_tasks_become_known() {
    let f = Fixture::with_limits(
        &p_q_c(""),
        &[],
        openjd_model::CallerLimits {
            max_task_count: Some(10),
            ..Default::default()
        },
    );
    let mut job = f.job();
    // P and Q have one Task each; the caller counts them as committed.
    let err = f
        .advance(&mut job, "C", |j| n_is(j, 9), 2)
        .expect_err("2 + 9 > 10");
    assert_eq!(err.group, MaterializationGroup::TaskEnumeration);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its Task enumeration group:\n{}",
            expected(&[(
                "steps[2]",
                "Total task count (11) exceeds caller limit of 10: Step 'C' has 9 Tasks, and the Steps whose Tasks are known before it have 2.",
            )])
        )
    );
    // A failure of the Task enumeration group itself leaves the Tasks
    // unknown.
    assert!(err.known_before_failure.is_none(), "{err:?}");
    // 2 + 8 is within the limit.
    let mut job = f.job();
    let c = f.advance(&mut job, "C", |j| n_is(j, 8), 2).unwrap();
    assert_eq!(c.tasks_known(), Some(8));
}

#[test]
fn a_per_step_task_count_limit_fails_the_step() {
    let f = Fixture::with_limits(
        &p_q_c(""),
        &[],
        openjd_model::CallerLimits {
            max_step_task_count: Some(4),
            ..Default::default()
        },
    );
    let mut job = f.job();
    let err = f
        .advance(&mut job, "C", |j| n_is(j, 5), 0)
        .expect_err("5 > 4");
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its Task enumeration group:\n{}",
            expected(&[(
                "steps[2]",
                "Step 'C' has 5 Tasks, which exceeds the caller limit of 4 Tasks per Step.",
            )])
        )
    );
}

#[test]
fn a_let_used_only_by_the_remaining_group_is_not_evaluated_with_the_tasks() {
    // `bad` is read only by the script, so it belongs to the remaining
    // group, which waits for Q (its timeout). The Task enumeration group
    // reads P; evaluating it must not evaluate `bad`.
    let template = p_q_c_script(
        "    let: ['bad = fail(\"boom\") if Param.Ok else 1']\n",
        "{actions: {onRun: {command: echo, args: ['{{bad}}'], timeout: '{{Steps.Q.Output.Gpu + 1}}'}}}",
    )
    .replace(
        "    hostRequirements:\n      amounts: [{name: amount.worker.gpu, min: '{{Steps.Q.Output.Gpu}}'}]\n",
        "",
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    let c = f.advance(&mut job, "C", |j| n_is(j, 2), 0).unwrap();
    assert_eq!(c.tasks_known(), Some(2));
    let err = f
        .advance(&mut job, "C", |j| both(j, 2, 1), 0)
        .expect_err("the remaining group evaluates `bad`");
    assert_eq!(err.group, MaterializationGroup::Remaining);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its remaining group:\n{}",
            expected(&[(
                "steps[2] -> let[0]",
                "Invalid expression in let binding 'bad': boom\n  bad = fail(\"boom\") if Param.Ok else 1\n        ^~~~~~~~~~~~",
            )])
        )
    );
}

#[test]
fn a_step_with_a_let_read_only_by_its_script_has_its_tasks_known_at_creation() {
    // The A11 case: only the remaining group waits for P.
    let template = format!(
        "{}steps:
  - name: P
    outputVariables: [{{name: X, type: STRING}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: P}}]
    let: ['x = Steps.P.Output.X']
    parameterSpace:
      taskParameterDefinitions: [{{name: F, type: INT, range: '1-240'}}]
    script: {{actions: {{onRun: {{command: echo, args: ['{{{{x}}}}']}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    let c = step(&job, "C");
    assert_eq!(c.tasks_known(), Some(240));
    assert_eq!(
        c.binding_report().unwrap().remaining,
        GroupReport::Waiting {
            on: vec!["Steps.P.Output.X".into()],
            for_enablement: false,
        }
    );
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        &job,
        "P",
        &[outputs(&[("X", ExprValue::String("v".into()))])],
    );
    let c = f.advance(&mut job, "C", |_| inputs, 0).unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    // The `let` value the script reads is in its resolved table.
    let symtab = c
        .resolved_symtab
        .as_ref()
        .unwrap()
        .to_symtab(openjd_expr::path_mapping::PathFormat::Posix)
        .unwrap();
    assert_eq!(symtab.get_value("x"), Some(&ExprValue::String("v".into())));
    assert_eq!(symtab.get_value("Steps.P.Output.X"), None);
}

#[test]
fn an_enable_if_that_reads_a_producer_skipped_at_creation_is_decided_then() {
    // P is skipped at creation; C comes first in the template, yet its
    // enableIf, which reads only P, is decided at creation.
    let template = format!(
        "{}parameterDefinitions: [{{name: Run, type: BOOL, default: false}}]
steps:
  - name: C
    dependencies: [{{dependsOn: P}}]
    enableIf: 'Steps.P.Output.Count == null'
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: P
    enableIf: 'Param.Run'
    outputVariables: [{{name: Count, type: INT}}, {{name: Go, type: BOOL}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: D
    dependencies: [{{dependsOn: P}}]
    enableIf: 'Steps.P.Output.Count != null'
    script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
    );
    let job = Fixture::new(&template, &[]).job();
    assert_eq!(step(&job, "P").binding, StepBinding::Skipped);
    assert_eq!(step(&job, "C").binding, StepBinding::Bound);
    assert_eq!(step(&job, "D").binding, StepBinding::Skipped);
    // An enableIf that is null at creation fails job creation.
    let null = template.replace(
        "    enableIf: 'Steps.P.Output.Count != null'\n",
        "    enableIf: 'Steps.P.Output.Go'\n",
    );
    let err = Fixture::new(&null, &[])
        .create()
        .expect_err("D's enableIf is null");
    assert_eq!(
        err.to_string(),
        expected(&[(
            "steps[2] -> enableIf",
            "resolved to null, which does not fit type bool (Template Schemas §7.6).\n  Steps.P.Output.Go",
        )])
    );
}

#[test]
fn a_skipped_producer_gives_its_consumers_null_and_an_empty_task_list() {
    let template = format!(
        "{}steps:
  - name: P
    enableIf: false
    parameterSpace:
      taskParameterDefinitions: [{{name: F, type: INT, range: '1-3'}}]
    outputVariables: [{{name: Count, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: P}}]
    parameterSpace:
      taskParameterDefinitions:
        - {{name: X, type: INT, range: '{{{{Steps.P.TaskParam.F or [7, 8]}}}}'}}
    hostRequirements:
      amounts: [{{name: amount.worker.gpu, min: '{{{{len(Steps.P.Output.Count or [])}}}}'}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    );
    let job = Fixture::new(&template, &[]).job();
    assert_eq!(step(&job, "P").binding, StepBinding::Skipped);
    assert_eq!(step(&job, "C").binding, StepBinding::Bound);
    assert_eq!(step(&job, "C").tasks_known(), Some(2));
    let mut inputs = StepInputs::new();
    inputs
        .add_producer(step(&job, "P"), ProducerState::Skipped)
        .unwrap();
    assert_eq!(inputs.get("Steps.P.Output.Count"), Some(&ExprValue::Null));
    assert_eq!(inputs.get("Steps.P.TaskParam.F"), Some(&ExprValue::Null));
    assert!(inputs.is_concrete("Steps.P.RawOutput.N"));
}

// ══════════════════════════════════════════════════════════════
// Known groups are kept across calls
// ══════════════════════════════════════════════════════════════

/// `P` (outputs `Go: BOOL`, `Gpu: INT`) and `Q` (output `Count: INT`), and
/// a consumer `C` of both whose range reads `Q`, with `c_extra` fields.
fn go_gpu_count(c_extra: &str) -> String {
    format!(
        "{}steps:
  - name: P
    outputVariables: [{{name: Go, type: BOOL}}, {{name: Gpu, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: Q
    outputVariables: [{{name: Count, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: P}}, {{dependsOn: Q}}]
    parameterSpace:
      taskParameterDefinitions: [{{name: X, type: INT, range: '{{{{range(Steps.Q.Output.Count)}}}}'}}]
{c_extra}    script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    )
}

/// `P`'s outputs, and `Q`'s when `count` is given.
fn p_and_q(job: &openjd_model::job::Job, go: bool, gpu: i64, count: Option<i64>) -> StepInputs {
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        job,
        "P",
        &[outputs(&[
            ("Go", ExprValue::Bool(go)),
            ("Gpu", ExprValue::Int(gpu)),
        ])],
    );
    if let Some(n) = count {
        succeeded(
            &mut inputs,
            job,
            "Q",
            &[outputs(&[("Count", ExprValue::Int(n))])],
        );
    }
    inputs
}

#[test]
fn a_known_enablement_is_kept() {
    // enableIf is decided true with Go=true; a later call whose inputs say
    // Go=false does not decide it again.
    let f = Fixture::new(&go_gpu_count("    enableIf: 'Steps.P.Output.Go'\n"), &[]);
    let mut job = f.job();
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 0, None), 0)
        .unwrap();
    assert!(matches!(c.binding, StepBinding::PendingInputs(_)));
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, false, 0, Some(2)), 0)
        .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    assert_eq!(c.tasks_known(), Some(2));
}

#[test]
fn known_host_requirements_are_kept() {
    let f = Fixture::new(
        &go_gpu_count("    hostRequirements:\n      amounts: [{name: amount.worker.gpu, min: '{{Steps.P.Output.Gpu}}'}]\n"),
        &[],
    );
    let mut job = f.job();
    f.advance(&mut job, "C", |j| p_and_q(j, true, 2, None), 0)
        .unwrap();
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 5, Some(1)), 0)
        .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    assert_eq!(c.host_requirements, Some(gpu_hr(2.0)));
}

#[test]
fn a_known_remaining_group_keeps_its_environments_enabled() {
    let f = Fixture::new(
        &go_gpu_count("    stepEnvironments: [{name: E, enableIf: 'Steps.P.Output.Gpu > 0', variables: {V: v}}]\n"),
        &[],
    );
    let mut job = f.job();
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 0, None), 0)
        .unwrap();
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("C is pending");
    };
    assert_eq!(p.remaining, GroupState::Known(()));
    assert_eq!(c.step_environments, None);
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 1, Some(1)), 0)
        .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    assert_eq!(c.step_environments, None);
}

#[test]
fn a_bound_step_has_every_let_in_its_resolved_table() {
    // The remaining group is known at creation; the Step binds later, when
    // its range's input arrives, and its script still gets `y` and
    // `Step.Name`.
    let template = go_gpu_count("    let: ['y = len(Job.Name) * 4']\n").replace(
        "    let: ['y = len(Job.Name) * 4']\n    script: {actions: {onRun: {command: echo}}}\n",
        "    let: ['y = len(Job.Name) * 4']\n    script: {actions: {onRun: {command: echo, args: ['{{y}}', '{{Step.Name}}']}}}\n",
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    let StepBinding::PendingInputs(p) = &step(&job, "C").binding else {
        panic!("C is pending");
    };
    assert_eq!(p.remaining, GroupState::Known(()));
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 0, Some(2)), 0)
        .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    let symtab = c
        .resolved_symtab
        .as_ref()
        .unwrap()
        .to_symtab(openjd_expr::path_mapping::PathFormat::Posix)
        .unwrap();
    assert_eq!(symtab.get_value("y"), Some(&ExprValue::Int(4)));
    assert_eq!(
        symtab.get_value("Step.Name"),
        Some(&ExprValue::String("C".into()))
    );
}

#[test]
fn a_step_bound_by_advancing_is_then_returned_unchanged() {
    let f = Fixture::new(&go_gpu_count(""), &[]);
    let mut job = f.job();
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 0, Some(2)), 0)
        .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    let again = f.advance(&mut job, "C", |_| StepInputs::new(), 0).unwrap();
    assert_eq!(again, c);
}

#[test]
fn a_step_skipped_by_advancing_is_then_returned_unchanged() {
    let f = Fixture::new(&go_gpu_count("    enableIf: 'Steps.P.Output.Go'\n"), &[]);
    let mut job = f.job();
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, false, 0, None), 0)
        .unwrap();
    assert_eq!(c.binding, StepBinding::Skipped);
    assert_eq!(c.input_producers(), Vec::<String>::new());
    let again = f.advance(&mut job, "C", |_| StepInputs::new(), 0).unwrap();
    assert_eq!(again, c);
}

// ══════════════════════════════════════════════════════════════
// Caller errors
// ══════════════════════════════════════════════════════════════

#[test]
fn inputs_must_be_cumulative() {
    // The remaining group used `p`, which reads P; a later call that gives
    // only Q's values is refused as a caller error, not a failed Step.
    let f = Fixture::new(&go_gpu_count("    let: ['p = Steps.P.Output.Gpu']\n"), &[]);
    let mut job = f.job();
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 1, None), 0)
        .unwrap();
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("C is pending");
    };
    assert_eq!(p.remaining, GroupState::Known(()));
    let err = f
        .advance(
            &mut job,
            "C",
            |j| {
                let mut inputs = StepInputs::new();
                succeeded(
                    &mut inputs,
                    j,
                    "Q",
                    &[outputs(&[("Count", ExprValue::Int(1))])],
                );
                inputs
            },
            0,
        )
        .expect_err("P's values are missing");
    assert_eq!(err.group, MaterializationGroup::Remaining);
    assert!(matches!(
        err.errors[..],
        [openjd_model::ModelError::Compatibility(_)]
    ));
    assert_eq!(
        err.to_string(),
        "Binding Step 'C' was refused in its remaining group:\n\
         Compatibility error: the remaining group of Step 'C' was evaluated with 'Steps.P.Output.Gpu', which the given inputs do not hold; on each call, pass every producer in the Step's input_producers() whose Tasks are known or that has succeeded or been skipped."
    );
}

#[test]
fn a_step_index_past_the_job_is_a_caller_error() {
    let f = Fixture::new(&go_gpu_count(""), &[]);
    let job = f.job();
    let err = openjd_model::advance_step_binding(
        &f.jt,
        &f.params,
        &f.ctx,
        &job,
        9,
        &StepInputs::new(),
        0,
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Binding Step '#9' was refused in its enablement group:\n\
         Compatibility error: the Job has 3 Steps, so it has no Step 9."
    );
}

#[test]
fn a_template_that_is_not_the_jobs_is_a_caller_error() {
    let f = Fixture::new(&go_gpu_count(""), &[]);
    let job = f.job();
    let other = Fixture::new(&go_gpu_count("").replace("- name: C\n", "- name: D\n"), &[]);
    let err = openjd_model::advance_step_binding(
        &other.jt,
        &other.params,
        &other.ctx,
        &job,
        2,
        &StepInputs::new(),
        0,
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Binding Step 'C' was refused in its enablement group:\n\
         Compatibility error: Step 2 of the Job is 'C', but the template's is not; pass the template the Job was created from."
    );
}

// ══════════════════════════════════════════════════════════════
// Reports
// ══════════════════════════════════════════════════════════════

#[test]
fn every_group_reports_that_it_waits_for_enablement() {
    let f = Fixture::new(&go_gpu_count("    enableIf: 'Steps.P.Output.Go'\n"), &[]);
    let job = f.job();
    let c = step(&job, "C");
    assert_eq!(
        c.binding_report(),
        Some(BindingReport {
            enablement: GroupReport::Waiting {
                on: vec!["Steps.P.Output.Go".into()],
                for_enablement: false,
            },
            tasks: GroupReport::Waiting {
                on: vec!["Steps.Q.Output.Count".into()],
                for_enablement: true,
            },
            host_requirements: GroupReport::Waiting {
                on: vec![],
                for_enablement: true,
            },
            remaining: GroupReport::Waiting {
                on: vec![],
                for_enablement: true,
            },
        })
    );
    assert_eq!(c.input_producers(), ["P", "Q"]);
    // A Step that reads P only in its enableIf still needs P.
    let f = Fixture::new(
        &format!(
            "{}steps:
  - name: P
    outputVariables: [{{name: Go, type: BOOL}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: P}}]
    enableIf: 'Steps.P.Output.Go'
    script: {{actions: {{onRun: {{command: echo}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        ),
        &[],
    );
    assert_eq!(step(&f.job(), "C").input_producers(), ["P"]);
}

// ══════════════════════════════════════════════════════════════
// The remaining group
// ══════════════════════════════════════════════════════════════

#[test]
fn the_remaining_group_checks_a_concrete_steps_value() {
    // A timeout and a format-string cancelation mode are TEMPLATE-scope
    // fields, so each puts the remaining group behind P and is checked with
    // P's value.
    let template = format!(
        "{}steps:
  - name: P
    outputVariables: [{{name: Secs, type: INT}}, {{name: Mode, type: STRING}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: T
    dependencies: [{{dependsOn: P}}]
    script: {{actions: {{onRun: {{command: echo, timeout: '{{{{Steps.P.Output.Secs}}}}'}}}}}}
  - name: M
    dependencies: [{{dependsOn: P}}]
    script: {{actions: {{onRun: {{command: echo, cancelation: {{mode: '{{{{Steps.P.Output.Mode}}}}'}}}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    for name in ["T", "M"] {
        let StepBinding::PendingInputs(p) = &step(&job, name).binding else {
            panic!("{name} is pending");
        };
        assert!(!p.remaining.is_known(), "{name}");
    }
    let p = |j: &openjd_model::job::Job| {
        let mut inputs = StepInputs::new();
        succeeded(
            &mut inputs,
            j,
            "P",
            &[outputs(&[
                ("Secs", ExprValue::Int(0)),
                ("Mode", ExprValue::String("BOGUS".into())),
            ])],
        );
        inputs
    };
    let err = f.advance(&mut job, "T", p, 0).expect_err("timeout 0");
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'T' failed in its remaining group:\n{}",
            expected(&[(
                "steps[1] -> script -> actions -> onRun -> timeout",
                "timeout must be > 0."
            )])
        )
    );
    let err = f.advance(&mut job, "M", p, 0).expect_err("mode BOGUS");
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'M' failed in its remaining group:\n{}",
            expected(&[(
                "steps[2] -> script -> actions -> onRun -> cancelation",
                "mode must resolve to TERMINATE or NOTIFY_THEN_TERMINATE, got 'BOGUS'.",
            )])
        )
    );
}

#[test]
fn every_known_groups_inputs_must_be_given_again() {
    let refused = |group: &str, sym: &str| {
        format!(
            "Binding Step 'C' was refused in its {group} group:\n\
             Compatibility error: the {group} group of Step 'C' was evaluated with '{sym}', which the given inputs do not hold; on each call, pass every producer in the Step's input_producers() whose Tasks are known or that has succeeded or been skipped."
        )
    };
    // Task enumeration known from P, then only Q.
    let f = Fixture::new(&p_q_c(""), &[]);
    let mut job = f.job();
    f.advance(&mut job, "C", |j| n_is(j, 2), 0).unwrap();
    let err = f.advance(&mut job, "C", |j| gpu_is(j, 1), 0).unwrap_err();
    assert_eq!(
        err.to_string(),
        refused("Task enumeration", "Steps.P.Output.Count")
    );
    // Host selection known from Q, then only P.
    let mut job = f.job();
    f.advance(&mut job, "C", |j| gpu_is(j, 1), 0).unwrap();
    let err = f.advance(&mut job, "C", |j| n_is(j, 2), 0).unwrap_err();
    assert_eq!(
        err.to_string(),
        refused("host selection", "Steps.Q.Output.Gpu")
    );
    // Enablement known from P, then only Q.
    let f = Fixture::new(&go_gpu_count("    enableIf: 'Steps.P.Output.Go'\n"), &[]);
    let mut job = f.job();
    f.advance(&mut job, "C", |j| p_and_q(j, true, 0, None), 0)
        .unwrap();
    let only_q = |j: &openjd_model::job::Job| {
        let mut inputs = StepInputs::new();
        succeeded(
            &mut inputs,
            j,
            "Q",
            &[outputs(&[("Count", ExprValue::Int(1))])],
        );
        inputs
    };
    let err = f.advance(&mut job, "C", only_q, 0).unwrap_err();
    assert_eq!(err.to_string(), refused("enablement", "Steps.P.Output.Go"));
    // With two inputs missing, the first in sorted order is named.
    let f = Fixture::new(
        &go_gpu_count("    let: ['a = Steps.P.Output.Gpu', 'b = Steps.P.Output.Go']\n"),
        &[],
    );
    let mut job = f.job();
    f.advance(&mut job, "C", |j| p_and_q(j, true, 0, None), 0)
        .unwrap();
    let err = f.advance(&mut job, "C", only_q, 0).unwrap_err();
    assert_eq!(err.to_string(), refused("remaining", "Steps.P.Output.Go"));
}

#[test]
fn a_skipped_step_needs_no_producer() {
    let f = Fixture::new(
        &go_gpu_count("    enableIf: false\n").replace(
            "    enableIf: false\n    script: {actions: {onRun: {command: echo}}}\n",
            "    enableIf: false\n    script: {actions: {onRun: {command: echo, args: ['{{Steps.P.Output.Gpu}}']}}}\n",
        ),
        &[],
    );
    let job = f.job();
    assert_eq!(step(&job, "C").binding, StepBinding::Skipped);
    assert_eq!(step(&job, "C").input_producers(), Vec::<String>::new());
}

#[test]
fn a_deferred_cancelation_periods_inputs_are_remaining_inputs() {
    let f = Fixture::new(
        &go_gpu_count("").replace(
            "  - name: C\n",
            "  - name: D\n    dependencies: [{dependsOn: P}]\n    script: {actions: {onRun: {command: echo, cancelation: {mode: '{{\"NOTIFY_THEN_TERMINATE\"}}', notifyPeriodInSeconds: '{{Steps.P.Output.Gpu}}'}}}}\n  - name: C\n",
        ),
        &[],
    );
    let job = f.job();
    let StepBinding::PendingInputs(p) = &step(&job, "D").binding else {
        panic!("D is pending");
    };
    assert_eq!(p.remaining, waiting(&["Steps.P.Output.Gpu"]));
}

#[test]
fn a_host_requirement_may_read_steps_through_a_let() {
    let f = Fixture::new(
        &go_gpu_count(
            "    let: ['g = Steps.P.Output.Gpu']\n    hostRequirements:\n      amounts: [{name: amount.worker.gpu, min: '{{g}}'}]\n",
        ),
        &[],
    );
    let mut job = f.job();
    let StepBinding::PendingInputs(p) = &step(&job, "C").binding else {
        panic!("C is pending");
    };
    assert_eq!(p.host_requirements, waiting(&["Steps.P.Output.Gpu"]));
    let c = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 3, None), 0)
        .unwrap();
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("C is pending");
    };
    assert_eq!(p.host_requirements, GroupState::Known(Some(gpu_hr(3.0))));
}

#[test]
fn a_host_requirement_check_error_keeps_its_own_path() {
    let f = Fixture::new(
        &go_gpu_count(
            "    hostRequirements:\n      amounts: [{name: amount.worker.gpu, min: '{{Steps.P.Output.Gpu}}', max: 1}]\n",
        ),
        &[],
    );
    let mut job = f.job();
    let err = f
        .advance(&mut job, "C", |j| p_and_q(j, true, 5, None), 0)
        .unwrap_err();
    assert!(!err.is_caller_error());
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its host selection group:\n{}",
            expected(&[(
                "steps[2] -> hostRequirements -> amounts[0]",
                "min (5) > max (1)."
            )])
        )
    );
}

#[test]
fn a_caller_that_passes_every_input_producer_is_never_refused() {
    // The scheduler loop the docs describe: on each call, pass every
    // producer in input_producers() whose state is known. M's Tasks are
    // known at creation; C's range reads them, and its host requirements
    // read Q.
    let template = format!(
        "{}steps:
  - name: M
    parameterSpace:
      taskParameterDefinitions: [{{name: F, type: INT, range: '1-3'}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: Q
    outputVariables: [{{name: Gpu, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: M}}, {{dependsOn: Q}}]
    parameterSpace:
      taskParameterDefinitions: [{{name: X, type: INT, range: '{{{{Steps.M.TaskParam.F}}}}'}}]
    hostRequirements:
      amounts: [{{name: amount.worker.gpu, min: '{{{{Steps.Q.Output.Gpu}}}}'}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    let c = step(&job, "C");
    assert_eq!(c.tasks_known(), Some(3));
    assert_eq!(c.input_producers(), ["M", "Q"]);
    let c = f
        .advance(
            &mut job,
            "C",
            |j| {
                let mut inputs = StepInputs::new();
                tasks_known(&mut inputs, j, "M");
                succeeded(
                    &mut inputs,
                    j,
                    "Q",
                    &[outputs(&[("Gpu", ExprValue::Int(1))])],
                );
                inputs
            },
            0,
        )
        .unwrap();
    assert_eq!(c.binding, StepBinding::Bound);
    // Q alone is refused: M's TaskParam is an input of the known Task
    // enumeration group.
    let mut job = f.job();
    let err = f.advance(&mut job, "C", gpu_is_q, 0).unwrap_err();
    assert!(err.is_caller_error());
    assert_eq!(
        err.to_string(),
        "Binding Step 'C' was refused in its Task enumeration group:\n\
         Compatibility error: the Task enumeration group of Step 'C' was evaluated with 'Steps.M.TaskParam.F', which the given inputs do not hold; on each call, pass every producer in the Step's input_producers() whose Tasks are known or that has succeeded or been skipped."
    );
}

fn gpu_is_q(job: &openjd_model::job::Job) -> StepInputs {
    let mut inputs = StepInputs::new();
    succeeded(
        &mut inputs,
        job,
        "Q",
        &[outputs(&[("Gpu", ExprValue::Int(1))])],
    );
    inputs
}

/// A reported URI `PATH` output carries `PathFormat::Uri`. A group and a job
/// output read it in the model's evaluation format, keeping its text, so
/// neither fails with "Path format mismatch". A Windows-format stored path
/// (a reverse rule's source format) is not relabelled, since that would make
/// path operations wrong, and reading it in the model is refused.
#[test]
fn uri_path_outputs_are_readable_by_groups_and_job_outputs() {
    let f = Fixture::new(
        &format!(
            "{}jobOutputDefinitions:
- {{name: J, type: PATH, value: '{{{{Steps.P.RawOutput.U}}}}'}}
- {{name: W, type: STRING, value: '{{{{Steps.P.RawOutput.W[0].name}}}}'}}
- {{name: Wd, type: STRING, value: '{{{{Steps.P.RawOutput.Wd.name}}}}'}}
- {{name: Ln, type: STRING, value: '{{{{Steps.P.RawOutput.L[1].name}}}}'}}
steps:
- name: P
  outputVariables: [{{name: U, type: PATH}}, {{name: W, type: 'LIST[PATH]'}}, {{name: Wd, type: PATH}}, {{name: L, type: 'LIST[PATH]'}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}]
  parameterSpace:
    taskParameterDefinitions:
    - {{name: X, type: STRING, range: '{{{{[string(Steps.P.RawOutput.U), Steps.P.RawOutput.U.name]}}}}'}}
  script: {{actions: {{onRun: {{command: echo}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        ),
        &[],
    );
    let mut job = f.job();
    let uri = ExprValue::new_path("s3://b/k.exr", openjd_expr::PathFormat::Uri);
    let windows = ExprValue::make_list(
        vec![ExprValue::new_path(
            r"C:\out\a.exr",
            openjd_expr::PathFormat::Windows,
        )],
        openjd_expr::ExprType::PATH,
    )
    .unwrap();
    let windows_scalar = ExprValue::new_path(r"C:\\out\\b.exr", openjd_expr::PathFormat::Windows);
    // A list of URIs, as a collector stores a reported `LIST[PATH]` of them.
    let uris = ExprValue::ListPath(
        vec!["s3://b/a.exr".into(), "s3://b/l.exr".into()],
        openjd_expr::PathFormat::Uri,
        0,
    );
    let produced = [outputs(&[
        ("U", uri),
        ("W", windows),
        ("Wd", windows_scalar),
        ("L", uris),
    ])];
    let c = f
        .advance(
            &mut job,
            "C",
            |job| {
                let mut inputs = StepInputs::new();
                succeeded(&mut inputs, job, "P", &produced);
                inputs
            },
            0,
        )
        .unwrap();
    assert!(c.binding.is_bound());
    let openjd_model::job::TaskParameter::String { range } = &c
        .parameter_space
        .as_ref()
        .unwrap()
        .task_parameter_definitions["X"]
    else {
        panic!("X is a STRING parameter")
    };
    assert_eq!(range, &["s3://b/k.exr".to_string(), "k.exr".to_string()]);

    let mut inputs = StepInputs::new();
    succeeded(&mut inputs, &job, "P", &produced);
    let evaluate =
        |i| openjd_model::evaluate_job_output(&f.jt, &f.params, &f.ctx, &job, i, &inputs);
    assert_eq!(
        evaluate(0).unwrap().unwrap().to_display_string(),
        "s3://b/k.exr"
    );
    // A URI in a list is readable too.
    assert_eq!(evaluate(3).unwrap().unwrap().to_display_string(), "l.exr");
    // A Windows-format stored path (a Windows submitter's) is read in the
    // Posix format the model evaluates in, as a Windows submitter's PATH
    // parameter is in RawParam: its text is exact, and a path operation
    // parses it as a POSIX path, so `.name` is the whole text.
    assert_eq!(
        evaluate(1).unwrap().unwrap().to_display_string(),
        r"C:\out\a.exr"
    );
    assert_eq!(
        evaluate(2).unwrap().unwrap().to_display_string(),
        r"C:\\out\\b.exr"
    );
}

/// `Step::input_symbols` lists what a bound Step's script and Step
/// Environments read and, while it is pending, what its groups wait on;
/// nothing for a skipped Step.
#[test]
fn input_symbols_cover_scripts_and_waiting_groups() {
    let f = Fixture::new(
        &format!(
            "{}steps:
- name: P
  outputVariables: [{{name: Num, type: INT}}, {{name: Mx, type: INT}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}]
  parameterSpace:
    taskParameterDefinitions:
    - {{name: F, type: INT, range: '{{{{range(Steps.P.Output.Num)}}}}'}}
  stepEnvironments:
  - {{name: E, variables: {{V: '{{{{Steps.P.Output.Mx}}}}'}}}}
  script: {{actions: {{onRun: {{command: 'echo {{{{Steps.P.RawOutput.Mx}}}}'}}}}}}
- name: S
  enableIf: '1 > 2'
  dependencies: [{{dependsOn: P}}]
  script: {{actions: {{onRun: {{command: 'echo {{{{Steps.P.Output.Mx}}}}'}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        ),
        &[],
    );
    let mut job = f.job();
    assert_eq!(
        step(&job, "C").input_symbols(),
        [
            "Steps.P.Output.Mx",
            "Steps.P.Output.Num",
            "Steps.P.RawOutput.Mx"
        ]
    );
    assert!(step(&job, "S").input_symbols().is_empty());
    f.advance(
        &mut job,
        "C",
        |job| {
            let mut inputs = StepInputs::new();
            succeeded(
                &mut inputs,
                job,
                "P",
                &[outputs(&[
                    ("Num", ExprValue::Int(2)),
                    ("Mx", ExprValue::Int(3)),
                ])],
            );
            inputs
        },
        0,
    )
    .unwrap();
    // Bound: only what the script and Step Environments read.
    assert_eq!(
        step(&job, "C").input_symbols(),
        ["Steps.P.Output.Mx", "Steps.P.RawOutput.Mx"]
    );
}

#[test]
fn an_unresolved_producer_output_is_a_caller_error() {
    // A caller that adds an `Unresolved` output value is refused at
    // `add_producer`, so a later `advance_step_binding` never evaluates a
    // binding expression with a non-concrete input.
    let f = Fixture::new(&go_gpu_count("    enableIf: 'Steps.P.Output.Go'\n"), &[]);
    let job = f.job();
    let mut inputs = StepInputs::new();
    let unresolved = outputs(&[
        ("Go", ExprValue::unresolved(openjd_expr::ExprType::BOOL)),
        ("Gpu", ExprValue::Int(1)),
    ]);
    let err = inputs
        .add_producer(
            step(&job, "P"),
            ProducerState::Succeeded {
                task_outputs: &[unresolved],
            },
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Compatibility error: Task 0 of Step 'P': output 'Go' is unresolved; an output value must be concrete."
    );
    assert_eq!(inputs.producers().count(), 0);
    let binding = openjd_model::advance_step_binding(
        &f.jt,
        &f.params,
        &f.ctx,
        &job,
        index(&job, "C"),
        &inputs,
        0,
    )
    .expect("C still waits on P");
    assert!(matches!(binding.binding, StepBinding::PendingInputs(_)));
}

/// A consumer that reads the `TaskParam` of a producer whose own Tasks are
/// not known at creation waits on it: Job creation does not add the producer
/// as one whose Tasks are known.
#[test]
fn task_params_of_a_producer_with_unknown_tasks_wait() {
    let template = format!(
        "{}steps:
  - name: P
    outputVariables: [{{name: Num, type: INT}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: Q
    dependencies: [{{dependsOn: P}}]
    parameterSpace:
      taskParameterDefinitions: [{{name: F, type: INT, range: '{{{{range(Steps.P.Output.Num)}}}}'}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
  - name: C
    dependencies: [{{dependsOn: Q}}]
    parameterSpace:
      taskParameterDefinitions: [{{name: X, type: INT, range: '{{{{Steps.Q.TaskParam.F}}}}'}}]
    script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
    );
    let job = Fixture::new(&template, &[]).job();
    assert_eq!(step(&job, "Q").tasks_known(), None);
    let StepBinding::PendingInputs(c) = &step(&job, "C").binding else {
        panic!("C waits on Q's Tasks");
    };
    assert_eq!(c.tasks, waiting(&["Steps.Q.TaskParam.F"]));
}

/// RFC 0012 §Path values, with a Windows submitter: a PATH output stored
/// through a reverse rule whose source format is WINDOWS is readable in a
/// group, a `null` check, and a PATH job output, with its text exact, as
/// a Windows submitter's PATH parameter is used. A path operation
/// parses it as a POSIX path, the format the model evaluates in, so its
/// `.name` is the whole text.
#[test]
fn a_windows_format_stored_path_is_readable_like_raw_param() {
    let f = Fixture::new(
        &format!(
            "{}jobOutputDefinitions:
- {{name: Out, type: PATH, value: '{{{{Steps.P.RawOutput.F}}}}'}}
- {{name: Name, type: STRING, value: '{{{{Steps.P.RawOutput.F.name}}}}'}}
steps:
- name: P
  outputVariables: [{{name: F, type: PATH}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}]
  enableIf: 'Steps.P.RawOutput.F != null'
  parameterSpace:
    taskParameterDefinitions:
    - {{name: X, type: PATH, range: '{{{{[Steps.P.RawOutput.F]}}}}'}}
  script: {{actions: {{onRun: {{command: echo}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        ),
        &[],
    );
    let mut job = f.job();
    let stored = ExprValue::new_path(r"P:\shot01\out", openjd_expr::PathFormat::Windows);
    let produced = [outputs(&[("F", stored)])];
    let c = f
        .advance(
            &mut job,
            "C",
            |job| {
                let mut inputs = StepInputs::new();
                succeeded(&mut inputs, job, "P", &produced);
                inputs
            },
            0,
        )
        .unwrap();
    assert!(c.binding.is_bound());
    let openjd_model::job::TaskParameter::Path { range } = &c
        .parameter_space
        .as_ref()
        .unwrap()
        .task_parameter_definitions["X"]
    else {
        panic!("X is a PATH parameter")
    };
    assert_eq!(range, &[r"P:\shot01\out".to_string()]);
    let mut inputs = StepInputs::new();
    succeeded(&mut inputs, &job, "P", &produced);
    let evaluate = |i| {
        openjd_model::evaluate_job_output(&f.jt, &f.params, &f.ctx, &job, i, &inputs)
            .unwrap()
            .unwrap()
            .to_display_string()
    };
    assert_eq!(evaluate(0), r"P:\shot01\out");
    assert_eq!(evaluate(1), r"P:\shot01\out");
}

/// A condition that reads a value a library caller gave that is not
/// concrete fails with a located error rather than a panic: an
/// `unresolved[bool]` job parameter value read by a Step's `enableIf` and
/// by a loop's `while`.
#[test]
fn a_condition_reading_a_non_concrete_job_parameter_is_an_error() {
    for (field, steps) in [
        (
            "steps[0] -> enableIf",
            "- name: S\n  enableIf: 'Param.B'\n  script: {actions: {onRun: {command: echo}}}\n",
        ),
        (
            "steps[0] -> loop -> while",
            "- name: L\n  loop:\n    while: 'Param.B'\n    maxIterations: 2\n    steps:\n    - name: W\n      script: {actions: {onRun: {command: echo}}}\n",
        ),
    ] {
        let mut f = Fixture::new(
            &format!(
                "{}parameterDefinitions:\n- {{name: B, type: BOOL, default: true}}\nsteps:\n{steps}",
                header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
            ),
            &[],
        );
        f.params.get_mut("B").unwrap().value = ExprValue::unresolved(openjd_expr::ExprType::BOOL);
        assert_eq!(
            f.create().unwrap_err().to_string(),
            expected(&[(
                field,
                "could not be evaluated: it resolved to <unresolved[bool]>, which is not concrete; every value it reads must be concrete\n  Param.B"
            )])
        );
    }
}

/// An `Unresolved` nested in a list output is refused as one at the top
/// level is.
#[test]
fn a_nested_unresolved_producer_output_is_a_caller_error() {
    let f = Fixture::new(
        &format!(
            "{}steps:
- name: P
  outputVariables: [{{name: L, type: 'LIST[LIST[INT]]'}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}]
  enableIf: 'len(Steps.P.Output.L[0]) > 0'
  script: {{actions: {{onRun: {{command: echo}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        ),
        &[],
    );
    let job = f.job();
    let int_list = openjd_expr::ExprType::list(openjd_expr::ExprType::INT).unwrap();
    let nested = ExprValue::ListList(vec![ExprValue::unresolved(int_list.clone())], int_list, 0);
    let mut inputs = StepInputs::new();
    let err = inputs
        .add_producer(
            step(&job, "P"),
            ProducerState::Succeeded {
                task_outputs: &[outputs(&[("L", nested)])],
            },
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Compatibility error: Task 0 of Step 'P': output 'L' is unresolved; an output value must be concrete."
    );
}

/// `step_group_inputs` lists every `Steps.*` symbol a top-level Step's groups
/// read, through `let` bindings too, whether or not the group is known;
/// not its script's.
#[test]
fn step_group_inputs_lists_every_groups_symbols() {
    let f = Fixture::new(
        &format!(
            "{}steps:
- name: P
  parameterSpace:
    taskParameterDefinitions: [{{name: F, type: INT, range: '1-3'}}]
  outputVariables: [{{name: Go, type: BOOL}}, {{name: Gpu, type: INT}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}]
  let: ['n = len(Steps.P.TaskParam.F)']
  enableIf: 'Steps.P.Output.Go[0]'
  parameterSpace:
    taskParameterDefinitions: [{{name: X, type: INT, range: '{{{{range(n)}}}}'}}]
  hostRequirements:
    amounts: [{{name: amount.worker.gpu, min: '{{{{Steps.P.Output.Gpu[0]}}}}'}}]
  script: {{actions: {{onRun: {{command: echo, args: ['{{{{Steps.P.TaskRawParam.F}}}}']}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW, FEATURE_BUNDLE_1]")
        ),
        &[],
    );
    assert_eq!(
        openjd_model::step_group_inputs(&f.jt, 1),
        [
            "Steps.P.Output.Go",
            "Steps.P.Output.Gpu",
            "Steps.P.TaskParam.F"
        ]
    );
    assert!(openjd_model::step_group_inputs(&f.jt, 0).is_empty());
    assert!(openjd_model::step_group_inputs(&f.jt, 9).is_empty());
}

/// A producer whose `TaskParam` lists cannot fit the expression memory limit
/// (a list of `n` values counts at least `8 × n + 64` bytes when read) gets
/// no lists built. Whatever reads them fails when it is evaluated, at the
/// stage that evaluates it (Template Schemas §3): a consumer that runs from
/// the start fails Job creation, a skipped one never fails, a pending one
/// fails at binding once its enableIf is true, and so does a job output.
/// A Step whose group reads a refused `TaskParam` list (so the symbol is in
/// the Step's table) and whose script or Step Environment also mentions it:
/// those fields are resolved on the worker, so binding does not fail on the
/// mention, whatever branch it is in. `attach_step_inputs` carries the
/// refusal to the worker.
#[test]
fn a_refused_task_param_in_a_script_or_step_environment_does_not_fail_binding() {
    let template = |enable: &str, arg: &str, var: &str| {
        format!(
            "{}parameterDefinitions:\n- {{name: Use, type: BOOL, default: false}}\nsteps:
- name: P
  parameterSpace:
    taskParameterDefinitions: [{{name: F, type: INT, range: '1-100'}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: Q
  outputVariables: [{{name: Go, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}, {{dependsOn: Q}}]
{enable}  parameterSpace:
    taskParameterDefinitions:
    - {{name: X, type: INT, range: '{{{{Steps.P.TaskParam.F[0:3] if Param.Use else [1, 2, 3]}}}}'}}
  stepEnvironments:
  - name: E
    variables: {{V: '{var}'}}
  script:
    let: ['y = Steps.P.TaskParam.F[0] if Task.Param.X > 5 else 0']
    actions: {{onRun: {{command: echo, args: ['{arg}']}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        )
    };
    let limits = openjd_model::CallerLimits {
        max_eval_memory_bytes: Some(863),
        ..Default::default()
    };
    let conditional = "{{ Steps.P.TaskParam.F[0] if Task.Param.X > 5 else 0 }}";
    let unconditional = "{{ Steps.P.TaskParam.F[0] }}";
    let var = "{{ Steps.P.TaskParam.F[0] if Session.HasPathMappingRules else 0 }}";
    let why = "Step 'P' has 100 Tasks, so its Steps.P.TaskParam lists need more than the expression memory limit of 863 bytes together; they are not built, and no expression can read them.";
    for arg in [conditional, unconditional] {
        // Bound at Job creation.
        let f = Fixture::with_limits(&template("", arg, var), &[], limits.clone());
        let job = f.job();
        let c = step(&job, "C");
        assert!(c.binding.is_bound(), "{arg}");
        let mut inputs = StepInputs::new();
        inputs
            .add_tasks_known_within(step(&job, "P"), Some(863))
            .unwrap();
        let attached = openjd_model::attach_step_inputs(c, &inputs).unwrap();
        let symtab = attached
            .resolved_symtab
            .unwrap()
            .to_symtab(openjd_expr::PathFormat::Posix)
            .unwrap();
        assert_eq!(symtab.refusal("Steps.P.TaskParam.F"), Some(why));
        // Bound later, by advance_step_binding.
        let f = Fixture::with_limits(
            &template("  enableIf: 'Steps.Q.Output.Go'\n", arg, var),
            &[],
            limits.clone(),
        );
        let mut job = f.job();
        let bound = f
            .advance(
                &mut job,
                "C",
                |j| {
                    let mut inputs = StepInputs::new();
                    inputs
                        .add_tasks_known_within(step(j, "P"), Some(863))
                        .unwrap();
                    succeeded(
                        &mut inputs,
                        j,
                        "Q",
                        &[outputs(&[("Go", ExprValue::Bool(true))])],
                    );
                    inputs
                },
                0,
            )
            .unwrap_or_else(|e| panic!("{arg}: {e}"));
        assert!(bound.binding.is_bound(), "{arg}");
    }
}

#[test]
fn task_param_lists_over_the_memory_limit_fail_only_what_reads_them() {
    let range = "Steps.P.TaskParam.F[0:2] if Param.Use else [1, 2]";
    let template = |c_enable: &str, outputs: &str| {
        format!(
            "{}parameterDefinitions:\n- {{name: Use, type: BOOL}}\n{outputs}steps:
- name: P
  parameterSpace:
    taskParameterDefinitions: [{{name: F, type: INT, range: '1-100'}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: Q
  outputVariables: [{{name: Go, type: BOOL}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: C
  dependencies: [{{dependsOn: P}}, {{dependsOn: Q}}]
{c_enable}  parameterSpace:
    taskParameterDefinitions: [{{name: X, type: INT, range: '{{{{{range}}}}}'}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        )
    };
    let limits = |bytes: usize| openjd_model::CallerLimits {
        max_eval_memory_bytes: Some(bytes),
        ..Default::default()
    };
    let used = [("Use", "true")];
    let why = "Step 'P' has 100 Tasks, so its Steps.P.TaskParam lists need more than the expression memory limit of 863 bytes together; they are not built, and no expression can read them.";
    let refused =
        format!("'Steps.P.TaskParam.F' cannot be read: {why}\n  {range}\n  ~~~~~~~~~~~~~~~~~~^");
    let range_path = "steps[2] -> parameterSpace -> taskParameterDefinitions[0] -> range";
    // Runs from the start: fails Job creation, at the field that reads it.
    let f = Fixture::with_limits(&template("", ""), &used, limits(863));
    assert_eq!(
        f.create().unwrap_err().to_string(),
        expected(&[(range_path, &refused)])
    );
    // A branch that is not taken does not read it.
    let f = Fixture::with_limits(&template("", ""), &[("Use", "false")], limits(863));
    assert!(step(&f.job(), "C").binding.is_bound());
    // Well within the limit, it binds. (At 864 bytes the lists are built,
    // and the range's own evaluation then exceeds the limit.)
    let f = Fixture::with_limits(&template("", ""), &used, limits(100_000));
    assert!(step(&f.job(), "C").binding.is_bound());
    // Skipped: never fails.
    let f = Fixture::with_limits(&template("  enableIf: 'false'\n", ""), &used, limits(863));
    assert!(matches!(step(&f.job(), "C").binding, StepBinding::Skipped));
    // Pending on its enableIf: Job creation succeeds; binding fails the Step
    // when the enableIf is true, and skips it when false.
    let f = Fixture::with_limits(
        &template("  enableIf: 'Steps.Q.Output.Go'\n", ""),
        &used,
        limits(863),
    );
    let job = f.job();
    let go = |go: bool| {
        let mut job = job.clone();
        f.advance(
            &mut job,
            "C",
            |j| {
                let mut inputs = StepInputs::new();
                inputs
                    .add_tasks_known_within(step(j, "P"), Some(863))
                    .unwrap();
                succeeded(
                    &mut inputs,
                    j,
                    "Q",
                    &[outputs(&[("Go", ExprValue::Bool(go))])],
                );
                inputs
            },
            0,
        )
    };
    assert!(matches!(go(false).unwrap().binding, StepBinding::Skipped));
    assert_eq!(
        go(true).unwrap_err().to_string(),
        format!(
            "Step 'C' failed in its Task enumeration group:\n{}",
            expected(&[(range_path, &refused)])
        )
    );
    // A job output that reads it fails where it is evaluated; one that does
    // not take the branch that reads it does not.
    let output = "len(Steps.P.TaskParam.F) if Param.Use else 0";
    let f = |use_it: &str| {
        Fixture::with_limits(
            &template(
                "  enableIf: 'false'\n",
                &format!("jobOutputDefinitions:\n- {{name: Cnt, type: INT, value: '{{{{{output}}}}}'}}\n"),
            ),
            &[("Use", use_it)],
            limits(863),
        )
    };
    assert_eq!(
        f("true").create().unwrap_err().to_string(),
        expected(&[(
            "jobOutputDefinitions[0] -> value",
            &format!(
                "Job output 'Cnt': 'Steps.P.TaskParam.F' cannot be read: {why}\n  {output}\n      ~~~~~~~~~~~~~~~~~~^"
            )
        )])
    );
    let outputs_of = f("false").job().outputs.unwrap();
    assert_eq!(
        outputs_of[0].evaluated.as_ref().and_then(|v| v.value()),
        Some(&ExprValue::Int(0))
    );
    // add_tasks_known_within makes the symbols concrete, with no value and
    // the refusal; plain add_producer builds the lists.
    let f = Fixture::with_limits(&template("  enableIf: 'false'\n", ""), &used, limits(863));
    let job = f.job();
    let mut inputs = StepInputs::new();
    inputs
        .add_tasks_known_within(step(&job, "P"), Some(863))
        .unwrap();
    assert!(inputs.is_concrete("Steps.P.TaskParam.F"));
    assert!(inputs.is_concrete("Steps.P.TaskRawParam.F"));
    assert_eq!(inputs.get("Steps.P.TaskParam.F"), None);
    assert_eq!(inputs.refusal("Steps.P.TaskParam.F"), Some(why));
    assert_eq!(inputs.refusal("Steps.P.Output.F"), None);
    inputs
        .add_tasks_known_within(step(&job, "P"), Some(864))
        .unwrap();
    assert_eq!(inputs.refusal("Steps.P.TaskParam.F"), None);
    assert!(inputs.get("Steps.P.TaskParam.F").is_some());
}

/// The memory bound on a producer's `TaskParam` lists counts every Task
/// parameter's list, and each `STRING` value's length, not only an `INT`
/// list's 8 bytes per Task, so many or long values cannot make
/// `add_tasks_known_within` build lists far larger than the limit. Here
/// `A`'s list alone counts 864 bytes and fits a limit of 900, but `B`'s
/// 100-character values take the lists over it.
#[test]
fn the_task_param_bound_counts_every_list_and_string_lengths() {
    let template = |b: &str| {
        format!(
            "{}steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {{name: A, type: INT, range: '1-100'}}
{b}  script: {{actions: {{onRun: {{command: echo}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        )
    };
    let limits = openjd_model::CallerLimits {
        max_eval_memory_bytes: Some(900),
        ..Default::default()
    };
    let refusal = |b: &str| {
        let f = Fixture::with_limits(&template(b), &[], limits.clone());
        let job = f.job();
        let mut inputs = StepInputs::new();
        inputs
            .add_tasks_known_within(step(&job, "P"), Some(900))
            .unwrap();
        // A refused list is concrete, and only a TaskParam one.
        assert!(inputs.is_concrete("Steps.P.TaskParam.A"));
        assert!(inputs.is_concrete("Steps.P.TaskRawParam.A"));
        assert!(!inputs.is_concrete("Steps.P.Output.A"));
        (
            inputs.refusal("Steps.P.TaskParam.A").map(str::to_string),
            inputs.get("Steps.P.TaskParam.A").is_some(),
        )
    };
    // INT A alone: 64 + 8 × 100 = 864 bytes, within 900, so it is built.
    assert_eq!(refusal(""), (None, true));
    // A one-value STRING B of 100 characters: 64 + 100 × (24 + 100) more.
    let long = format!(
        "    - {{name: B, type: STRING, range: ['{}']}}\n",
        "x".repeat(100)
    );
    assert_eq!(
        refusal(&long),
        (
            Some(
                "Step 'P' has 100 Tasks, so its Steps.P.TaskParam lists need more than the expression memory limit of 900 bytes together; they are not built, and no expression can read them."
                    .to_string()
            ),
            false
        )
    );
    // A second INT list: 2 × 864 bytes.
    assert_eq!(
        refusal("    - {name: C, type: INT, range: [1]}\n").0.as_deref(),
        Some(
            "Step 'P' has 100 Tasks, so its Steps.P.TaskParam lists need more than the expression memory limit of 900 bytes together; they are not built, and no expression can read them."
        )
    );
}

/// One `StepInputs` holds `TaskParam` lists of at most the expression
/// memory limit in all: a producer whose lists fit alone but would take the
/// total over it is refused, naming what is already held, and adding the
/// same producer again does not count it twice.
#[test]
fn the_task_param_bound_is_a_total_over_producers() {
    let template = format!(
        "{}steps:
- name: P
  parameterSpace:
    taskParameterDefinitions: [{{name: A, type: INT, range: '1-100'}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: Q
  parameterSpace:
    taskParameterDefinitions: [{{name: B, type: INT, range: '1-5'}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
    );
    let limits = openjd_model::CallerLimits {
        max_eval_memory_bytes: Some(900),
        ..Default::default()
    };
    let f = Fixture::with_limits(&template, &[], limits);
    let job = f.job();
    let mut inputs = StepInputs::new();
    inputs
        .add_tasks_known_within(step(&job, "P"), Some(900))
        .unwrap();
    // P again: its own 864 bytes are not counted twice.
    inputs
        .add_tasks_known_within(step(&job, "P"), Some(900))
        .unwrap();
    assert!(inputs.get("Steps.P.TaskParam.A").is_some());
    // Q's 104 bytes fit alone, but not with P's 864.
    inputs
        .add_tasks_known_within(step(&job, "Q"), Some(900))
        .unwrap();
    assert!(inputs.get("Steps.Q.TaskParam.B").is_none());
    assert_eq!(
        inputs.refusal("Steps.Q.TaskParam.B"),
        Some(
            "Step 'Q' has 5 Tasks, so its Steps.Q.TaskParam lists need 104 bytes together, and with the 864 bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of 900 bytes; they are not built, and no expression can read them."
        )
    );
    // In a fresh StepInputs Q fits.
    let mut alone = StepInputs::new();
    alone
        .add_tasks_known_within(step(&job, "Q"), Some(900))
        .unwrap();
    assert!(alone.get("Steps.Q.TaskParam.B").is_some());
    // Two producers that fit together are both built: 864 + 104 is within
    // 1000.
    let mut both = StepInputs::new();
    for name in ["P", "Q"] {
        both.add_tasks_known_within(step(&job, name), Some(1000))
            .unwrap();
    }
    assert_eq!(both.refusal("Steps.Q.TaskParam.B"), None);
    assert!(both.get("Steps.P.TaskParam.A").is_some());
    assert!(both.get("Steps.Q.TaskParam.B").is_some());
}

/// The bound applies to a producer added as `Succeeded` or `Given` with
/// `add_producer_within` too: its outputs are added, its `TaskParam` lists
/// only when they fit with those already held, and they count toward the
/// total for later producers.
#[test]
fn the_task_param_bound_holds_for_succeeded_and_given_producers() {
    let template = format!(
        "{}steps:
- name: P
  parameterSpace:
    taskParameterDefinitions: [{{name: A, type: INT, range: '1-100'}}]
  outputVariables: [{{name: V, type: INT}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
- name: Q
  parameterSpace:
    taskParameterDefinitions: [{{name: B, type: INT, range: '1-5'}}]
  outputVariables: [{{name: W, type: INT}}]
  script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
    );
    let f = Fixture::with_limits(
        &template,
        &[],
        openjd_model::CallerLimits {
            max_eval_memory_bytes: Some(900),
            ..Default::default()
        },
    );
    let job = f.job();
    let per_task = |n: usize, name: &str| -> Vec<openjd_model::outputs::TaskOutputs> {
        (0..n)
            .map(|i| outputs(&[(name, ExprValue::Int(i as i64))]))
            .collect()
    };
    let (p_out, q_out) = (per_task(100, "V"), per_task(5, "W"));
    let mut inputs = StepInputs::new();
    inputs
        .add_producer_within(
            step(&job, "P"),
            ProducerState::Succeeded {
                task_outputs: &p_out,
            },
            Some(900),
        )
        .unwrap();
    assert!(inputs.get("Steps.P.TaskParam.A").is_some());
    inputs
        .add_producer_within(
            step(&job, "Q"),
            ProducerState::Given {
                task_outputs: &q_out,
            },
            Some(900),
        )
        .unwrap();
    // Q's outputs are added; its lists are not, since P's 864 bytes count.
    assert!(inputs.get("Steps.Q.Output.W").is_some());
    assert!(inputs.get("Steps.Q.TaskParam.B").is_none());
    assert!(inputs.is_concrete("Steps.Q.TaskParam.B"));
    assert_eq!(
        inputs.refusal("Steps.Q.TaskParam.B"),
        Some(
            "Step 'Q' has 5 Tasks, so its Steps.Q.TaskParam lists need 104 bytes together, and with the 864 bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of 900 bytes; they are not built, and no expression can read them."
        )
    );
    assert_eq!(inputs.refusal("Steps.Q.Output.W"), None);
    // Unbounded, add_producer builds them.
    let mut unbounded = inputs.clone();
    unbounded
        .add_producer(
            step(&job, "Q"),
            ProducerState::Given {
                task_outputs: &q_out,
            },
        )
        .unwrap();
    assert!(unbounded.get("Steps.Q.TaskParam.B").is_some());
}

/// A FLOAT `TaskParam` list keeps each value's spelling, as EXPR passes a
/// copied float through, and the bound counts it: a value written with
/// 1,022 trailing zeros reads as written, and with 3 Tasks its list counts
/// 64 + 3 × (24 + 1,024) bytes.
#[test]
fn a_float_task_param_list_keeps_and_counts_spellings() {
    let spelling = format!("1.{}", "0".repeat(1022));
    let template = format!(
        "{}steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {{name: F, type: FLOAT, range: [\"{spelling}\"]}}
    - {{name: I, type: INT, range: '1-3'}}
  script: {{actions: {{onRun: {{command: echo}}}}}}
",
        header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
    );
    let job = Fixture::new(&template, &[]).job();
    let fits = |limit: usize| {
        let mut inputs = StepInputs::new();
        inputs
            .add_tasks_known_within(step(&job, "P"), Some(limit))
            .unwrap();
        inputs
    };
    let bytes = 64 + 3 * (24 + 1024) + 64 + 3 * 8;
    let inputs = fits(bytes);
    for symbol in ["Steps.P.TaskParam.F", "Steps.P.TaskRawParam.F"] {
        assert_eq!(
            inputs.get(symbol).unwrap().to_display_string(),
            format!("[{spelling}, {spelling}, {spelling}]"),
            "{symbol}"
        );
    }
    assert!(fits(bytes - 1).refusal("Steps.P.TaskParam.F").is_some());
}

/// The bound counts what each value takes, not the longest value times
/// the Tasks: one long STRING value among many short ones is within the
/// limit, and so is a small INT list beside a STRING list of long and short
/// values. Every type takes part: a FLOAT counts its size and spelling, a
/// PATH its length. Each case is at the limit and one byte under it, and
/// the count matches what the lists hold.
#[test]
fn the_task_param_bound_counts_each_values_size() {
    let refused = |params: &str, limit: usize| -> Option<String> {
        let template = format!(
            "{}steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
{params}  script: {{actions: {{onRun: {{command: echo}}}}}}
",
            header("[EXPR, ENV_PARAMS, CONTROL_FLOW]")
        );
        // The range is evaluated under the default limit; only the bound
        // gets `limit`.
        let job = Fixture::new(&template, &[]).job();
        let mut inputs = StepInputs::new();
        inputs
            .add_tasks_known_within(step(&job, "P"), Some(limit))
            .unwrap();
        let refusal = inputs.refusal("Steps.P.TaskParam.A").map(str::to_string);
        assert_eq!(
            refusal.is_none(),
            inputs.get("Steps.P.TaskRawParam.A").is_some()
        );
        // The count is what EXPR charges for the lists built, and, for a
        // FLOAT list, the spellings they hold.
        if refusal.is_none() {
            let charged: usize = ["A", "B"]
                .iter()
                .filter_map(|n| inputs.get(&format!("Steps.P.TaskRawParam.{n}")))
                .map(|v| {
                    v.memory_size()
                        + v.list_iter().map_or(0, |items| {
                            items
                                .map(|e| match e {
                                    ExprValue::Float(_) => e.memory_size() - 64,
                                    _ => 0,
                                })
                                .sum()
                        })
                })
                .sum();
            assert_eq!(charged, limit, "{params}");
        }
        refusal
    };
    let at = |params: &str, bytes: usize| {
        assert_eq!(refused(params, bytes), None, "{params}");
        assert_eq!(
            refused(params, bytes - 1),
            Some(format!(
                "Step 'P' has 100 Tasks, so its Steps.P.TaskParam lists need more than the \
                 expression memory limit of {} bytes together; they are not built, and no \
                 expression can read them.",
                bytes - 1
            )),
            "{params}"
        );
    };
    // One 100-character value and 99 one-character ones: 64 + 100 × 24 +
    // 100 + 99, where the longest value times the Tasks is 64 + 100 × 124.
    at(
        "    - {name: A, type: STRING, range: \"{{['x' * 100] + ['y'] * 99}}\"}\n",
        64 + 2400 + 199,
    );
    // An INT list of 100 (64 + 800) beside a STRING list of 100 and
    // 1-character values, 50 Tasks each: 64 + 100 × 24 + 50 × 101.
    at(
        "    - {name: A, type: INT, range: '1-50'}\n    - {name: B, type: STRING, range: [\"{{'x' * 100}}\", 'z']}\n",
        864 + 64 + 2400 + 5050,
    );
    // FLOAT values count a Float64 and their spelling: 64 + 100 × (24 + 4)
    // for "1.50", and 64 + 100 × (24 + 41) for a 41-character one.
    let long = format!("1.{}", "0".repeat(39));
    for (spelling, bytes) in [("1.50", 64 + 2800 + 864), (long.as_str(), 64 + 6500 + 864)] {
        at(
            &format!("    - {{name: A, type: FLOAT, range: [\"{spelling}\"]}}\n    - {{name: B, type: INT, range: '1-100'}}\n"),
            bytes,
        );
    }
    // Mixed spelling lengths are walked: 50 Tasks of each.
    at(
        &format!("    - {{name: A, type: FLOAT, range: [\"1.50\", \"{long}\"]}}\n    - {{name: B, type: INT, range: '1-50'}}\n"),
        64 + 50 * 28 + 50 * 65 + 864,
    );
    // PATH values count like STRING ones: 64 + 100 × (24 + 4) for "/a/b".
    at(
        "    - {name: A, type: PATH, range: [/a/b]}\n    - {name: B, type: INT, range: '1-100'}\n",
        64 + 2800 + 864,
    );
}

/// RFC 0011 §How a Step is bound, item 3: a group that fails after the
/// Step's Tasks are known keeps them known. Here P and Q arrive together, so
/// the Task enumeration group evaluates and then the host selection group
/// fails, in one call: the error carries the Step with its Tasks known and
/// its host selection and remaining groups waiting.
#[test]
fn a_host_selection_failure_in_the_same_call_keeps_the_tasks_known() {
    let template = p_q_c("").replace(
        "min: '{{Steps.Q.Output.Gpu}}'",
        "min: \"{{fail('no gpu') if Steps.Q.Output.Gpu < 0 else Steps.Q.Output.Gpu}}\"",
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    let err = f
        .advance(&mut job, "C", |j| both(j, 3, -1), 0)
        .expect_err("the host requirement fails");
    assert_eq!(err.group, MaterializationGroup::HostSelection);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its host selection group:\n{}",
            expected(&[(
                "steps[2] -> hostRequirements -> amounts[0] -> min",
                "hostRequirements amount min: no gpu\n  fail('no gpu') if Steps.Q.Output.Gpu < 0 else Steps.Q.Output.Gpu\n  ^~~~~~~~~~~~~~",
            )])
        )
    );
    let Some(KnownBeforeFailure::Step(c)) = err.known_before_failure else {
        panic!("no Step with known Tasks: {:?}", err.known_before_failure);
    };
    assert_eq!(c.name, "C");
    assert_eq!(c.tasks_known(), Some(3));
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("{:?}", c.binding);
    };
    assert!(p.enablement.is_known());
    assert!(matches!(p.tasks, GroupState::Known(Some(_))));
    assert_eq!(p.host_requirements, waiting(&[]));
    assert_eq!(p.remaining, GroupState::Known(()));
    // Swapped in, its Task parameters are concrete to a consumer.
    let mut inputs = StepInputs::new();
    inputs.add_producer(&c, ProducerState::TasksKnown).unwrap();
    assert!(inputs.is_concrete("Steps.C.TaskParam.X"));
}

/// A remaining group that fails after an earlier call made the Tasks known
/// keeps them, and the host requirements evaluated before it.
#[test]
fn a_remaining_group_failure_keeps_the_tasks_and_host_requirements() {
    let template = p_q_c_script(
        "    let: ['bad = fail(\"boom\") if Param.Ok else 1']\n",
        "{actions: {onRun: {command: echo, args: ['{{bad}}'], timeout: '{{Steps.Q.Output.Gpu + 1}}'}}}",
    )
    .replace(
        "    hostRequirements:\n      amounts: [{name: amount.worker.gpu, min: '{{Steps.Q.Output.Gpu}}'}]\n",
        "    hostRequirements:\n      amounts: [{name: amount.worker.gpu, min: 1}]\n",
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    f.advance(&mut job, "C", |j| n_is(j, 2), 0).unwrap();
    let err = f
        .advance(&mut job, "C", |j| both(j, 2, 1), 0)
        .expect_err("the remaining group evaluates `bad`");
    assert_eq!(err.group, MaterializationGroup::Remaining);
    let Some(KnownBeforeFailure::Step(c)) = err.known_before_failure else {
        panic!("no Step with known Tasks: {:?}", err.known_before_failure);
    };
    assert_eq!(c.tasks_known(), Some(2));
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("{:?}", c.binding);
    };
    assert_eq!(p.host_requirements, GroupState::Known(Some(gpu_hr(1.0))));
    assert_eq!(p.remaining, waiting(&[]));
}

/// A `let` binding read only by the host requirements belongs to the host
/// selection group; one that fails in the same call as the Task
/// enumeration group keeps the Tasks known.
#[test]
fn a_host_selection_let_failure_keeps_the_tasks_known() {
    let template = p_q_c(
        "    let: ['g = fail(\"no gpu\") if Steps.Q.Output.Gpu < 0 else Steps.Q.Output.Gpu']\n",
    )
    .replace("min: '{{Steps.Q.Output.Gpu}}'", "min: '{{g}}'");
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    let err = f
        .advance(&mut job, "C", |j| both(j, 2, -1), 0)
        .expect_err("the host selection `let` fails");
    assert_eq!(err.group, MaterializationGroup::HostSelection);
    assert_eq!(
        err.to_string(),
        format!(
            "Step 'C' failed in its host selection group:\n{}",
            expected(&[(
                "steps[2] -> let[0]",
                "Invalid expression in let binding 'g': no gpu\n  g = fail(\"no gpu\") if Steps.Q.Output.Gpu < 0 else Steps.Q.Output.Gpu\n      ^~~~~~~~~~~~~~",
            )])
        )
    );
    let Some(KnownBeforeFailure::Step(c)) = err.known_before_failure else {
        panic!("no Step with known Tasks: {:?}", err.known_before_failure);
    };
    assert_eq!(c.tasks_known(), Some(2));
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("{:?}", c.binding);
    };
    assert_eq!(p.host_requirements, waiting(&[]));
}

/// The `let` pass after every group is known fails only when the inputs
/// changed between calls, which the caller must not do; the Step it keeps
/// still has its failed remaining group waiting.
#[test]
fn a_final_let_pass_failure_keeps_the_failed_group_waiting() {
    let template = p_q_c_script(
        "    let: ['r = fail(\"neg\") if Steps.Q.Output.Gpu < 0 else 1']\n",
        "{actions: {onRun: {command: echo, args: ['{{r}}']}}}",
    );
    let f = Fixture::new(&template, &[]);
    let mut job = f.job();
    f.advance(&mut job, "C", |j| gpu_is(j, 1), 0).unwrap();
    let err = f
        .advance(&mut job, "C", |j| both(j, 2, -1), 0)
        .expect_err("`r` fails with the changed Gpu");
    assert_eq!(err.group, MaterializationGroup::Remaining);
    let Some(KnownBeforeFailure::Step(c)) = err.known_before_failure else {
        panic!("no Step with known Tasks: {:?}", err.known_before_failure);
    };
    assert_eq!(c.tasks_known(), Some(2));
    let StepBinding::PendingInputs(p) = &c.binding else {
        panic!("{:?}", c.binding);
    };
    assert!(p.host_requirements.is_known());
    assert_eq!(p.remaining, waiting(&[]));
}
