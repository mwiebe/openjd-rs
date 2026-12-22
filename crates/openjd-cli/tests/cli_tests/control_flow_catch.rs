// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW` `onFailure: CONTINUE` (RFC 0011 §Continuing after Task
//! failures) through `openjd run`: which failures a Step catches, how the
//! Session's Environments are left and entered again after one, what its
//! consumers, loops, and job outputs read, and the run's result. See
//! `specs/cli/run.md` § CONTROL_FLOW: `onFailure: CONTINUE`.

use super::*;
use std::io::Write;
use tempfile::NamedTempFile;

fn write(content: &str) -> NamedTempFile {
    let mut f = NamedTempFile::with_suffix(".yaml").unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f
}

/// The log lines, without their timestamps.
fn lines(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .map(|l| l.split_once('\t').map_or(l, |(_, rest)| rest))
        .collect()
}

/// Assert that `needles` are log lines of `stdout`, in this order.
fn assert_lines_in_order(stdout: &str, needles: &[&str]) {
    let lines = lines(stdout);
    let mut at = 0;
    for needle in needles {
        match lines[at..].iter().position(|l| l == needle) {
            Some(i) => at += i + 1,
            None => panic!("expected line {needle:?} (in order {needles:?}) in:\n{stdout}"),
        }
    }
}

fn run(template: &str, extra: &[&str]) -> (i32, String, String) {
    let job = write(template);
    let mut args = vec!["run", job.path().to_str().unwrap()];
    args.extend_from_slice(extra);
    run_cli(&args)
}

const HEADER: &str = "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW, TASK_CHUNKING]
name: Catch
";

/// A Python `onRun` action running `code`, indented for the fields of a
/// top-level Step.
fn python(code: &str) -> String {
    python_at("  ", code)
}

/// [`python`] for Step fields indented by `indent`.
fn python_at(indent: &str, code: &str) -> String {
    format!(
        "{indent}script: {{actions: {{onRun: {{command: python, args: ['-c', {}]}}}}}}\n",
        serde_json::to_string(code).unwrap()
    )
}

/// A Step `C` that depends on `P` and prints `TF:` with `P`'s TaskFailed as
/// JSON.
fn print_task_failed() -> String {
    format!(
        "- name: C\n  dependencies: [{{dependsOn: P}}]\n{}",
        python("import json; print('TF:' + json.dumps({{repr_py(Steps.P.TaskFailed)}}))")
    )
}

/// `P`, with `onFailure: CONTINUE`, Tasks `I` in 0-2, of which Task 1
/// exits 3, then [`print_task_failed`].
fn caught_fan_out() -> String {
    format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-2}}]}}\n{}{}",
        python("import sys; print('P_{{Task.Param.I}}'); sys.exit(3 if {{Task.Param.I}} == 1 else 0)"),
        print_task_failed()
    )
}

#[test]
fn a_caught_failure_runs_the_other_tasks_and_releases_the_dependent() {
    let (code, stdout, stderr) = run(&caught_fan_out(), &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "P_0",
            "P_1",
            "Task failed; Step 'P' continues with its other Tasks: its onFailure is CONTINUE",
            "P_2",
            "Step 'P' succeeded with 1 of its 3 tasks failed: its onFailure is CONTINUE",
            "Running step 'C'",
            "TF:[false, true, false]",
            "All actions completed successfully!",
        ],
    );
}

#[test]
fn on_failure_fail_still_fails_the_run() {
    // C may not read P's TaskFailed: P has none.
    let template = caught_fan_out()
        .replace("onFailure: CONTINUE", "onFailure: FAIL")
        .replace("{{repr_py(Steps.P.TaskFailed)}}", "1");
    let (code, stdout, _) = run(&template, &[]);
    assert_eq!(code, 1, "stdout: {stdout}");
    assert_lines_in_order(&stdout, &["P_0", "P_1", "Session ended with errors."]);
    assert!(!stdout.contains("P_2"), "{stdout}");
    assert!(!stdout.contains("Running step 'C'"), "{stdout}");
    assert!(
        !stdout.contains("continues with its other Tasks"),
        "{stdout}"
    );
}

#[test]
fn json_output_reports_task_failed_and_per_task_outputs() {
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-2}}]}}\n  outputVariables: [{{name: X, type: INT}}]\n{}- name: One\n  onFailure: CONTINUE\n{}",
        python("import sys; print('openjd_output_var: X={{Task.Param.I}}'); sys.exit(3 if {{Task.Param.I}} == 1 else 0)"),
        python("print('ok')")
    );
    let (code, stdout, stderr) = run(&template, &["--output", "json"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let json_start = stdout.find("\n{").expect("a JSON result") + 1;
    let result: serde_json::Value = serde_json::from_str(&stdout[json_start..]).unwrap();
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps[0]["name"], "P");
    assert_eq!(steps[0]["state"], "SUCCEEDED");
    assert_eq!(
        steps[0]["task_failed"],
        serde_json::json!([false, true, false])
    );
    assert_eq!(
        steps[0]["outputs"],
        serde_json::json!([{"X": 0}, null, {"X": 2}])
    );
    assert!(steps[0].get("incomplete").is_none(), "{}", steps[0]);
    // A Step without a parameterSpace has one flag.
    assert_eq!(steps[1]["task_failed"], false);
}

#[test]
fn a_chunk_that_fails_fails_each_of_its_tasks() {
    // No output variables: the Tasks that succeeded are still placed.
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - name: F\n      type: CHUNK[INT]\n      range: 1-6\n      chunks: {{defaultTaskCount: 2, rangeConstraint: CONTIGUOUS}}\n{}{}",
        python("import sys; sys.exit(3 if '3' in '{{Task.Param.F}}' else 0)"),
        print_task_failed()
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "Step 'P' succeeded with 2 of its 6 tasks failed: its onFailure is CONTINUE",
            "TF:[false, false, true, true, false, false]",
        ],
    );
}

/// Job Environment `J` and Step Environment `S` print as they are entered
/// and exited, around `P`, whose `onFailure` is CONTINUE and whose Task 0
/// exits 3. `s_enter` is `S`'s `onEnter` code and `s_exit` its `onExit`.
fn with_environments(s_enter: &str, s_exit: &str) -> String {
    let env = |name: &str, enter: &str, exit: &str| {
        format!(
            "  - name: {name}\n    script:\n      actions:\n        onEnter: {{command: python, args: ['-c', {}]}}\n        onExit: {{command: python, args: ['-c', {}]}}\n",
            serde_json::to_string(enter).unwrap(),
            serde_json::to_string(exit).unwrap()
        )
    };
    format!(
        "{HEADER}jobEnvironments:\n{}steps:\n- name: P\n  onFailure: CONTINUE\n  stepEnvironments:\n{}  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-1}}]}}\n{}{}",
        env("J", "print('J_ENTER')", "print('J_EXIT')"),
        env("S", s_enter, s_exit),
        python("import sys; print('P_{{Task.Param.I}}'); sys.exit(3 if {{Task.Param.I}} == 0 else 0)"),
        print_task_failed()
    )
}

#[test]
fn a_caught_failure_ends_the_sessions_work_and_enters_the_environments_again() {
    let (code, stdout, stderr) = run(
        &with_environments("print('S_ENTER')", "print('S_EXIT')"),
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "J_ENTER",
            "S_ENTER",
            "P_0",
            "Task failed; Step 'P' continues with its other Tasks: its onFailure is CONTINUE",
            "S_EXIT",
            "J_EXIT",
            "J_ENTER",
            "S_ENTER",
            "P_1",
            "S_EXIT",
            "Step 'P' succeeded with 1 of its 2 tasks failed: its onFailure is CONTINUE",
            "TF:[true, false]",
            "J_EXIT",
        ],
    );
    let lines = lines(&stdout);
    assert_eq!(
        lines.iter().filter(|l| **l == "J_ENTER").count(),
        2,
        "{stdout}"
    );
    assert_eq!(
        lines.iter().filter(|l| **l == "S_ENTER").count(),
        2,
        "{stdout}"
    );
}

#[test]
fn an_environment_that_fails_to_enter_fails_every_task_and_is_caught() {
    let template = with_environments(
        "import sys; print('S_ENTER'); sys.exit(1)",
        "print('S_EXIT')",
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "J_ENTER",
            "S_ENTER",
            "Step 'P': an Environment failed to enter, so each of its Tasks that has not run fails; its onFailure is CONTINUE",
            "S_EXIT",
            "J_EXIT",
            "Step 'P' succeeded with 2 of its 2 tasks failed: its onFailure is CONTINUE",
            "J_ENTER",
            "Running step 'C'",
            "TF:[true, true]",
        ],
    );
    assert!(!stdout.contains("P_0"), "{stdout}");
}

#[test]
fn an_environment_that_fails_to_exit_is_not_caught() {
    let template = with_environments(
        "print('S_ENTER')",
        "import sys; print('S_EXIT'); sys.exit(1)",
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "P_0",
            "Task failed; Step 'P' continues with its other Tasks: its onFailure is CONTINUE",
            "S_EXIT",
        ],
    );
    assert!(!stdout.contains("P_1"), "{stdout}");
    assert!(!stdout.contains("Running step 'C'"), "{stdout}");
    assert!(
        stderr.contains("ERROR: Environment teardown failed"),
        "{stderr}"
    );
}

#[test]
fn a_binding_failure_is_not_caught() {
    let template = format!(
        "{HEADER}steps:\n- name: A\n  outputVariables: [{{name: Count, type: INT}}]\n{}- name: P\n  dependencies: [{{dependsOn: A}}]\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: I, type: INT, range: \"{{{{fail('no items') if Steps.A.Output.Count == 0 else range(Steps.A.Output.Count)}}}}\"}}\n{}{}",
        python("print('openjd_output_var: Count=0')"),
        python("print('P_RAN')"),
        print_task_failed()
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("ERROR: Step 'P' failed in its Task enumeration group:"),
        "{stderr}"
    );
    assert!(!stdout.contains("P_RAN"), "{stdout}");
    assert!(!stdout.contains("Running step 'C'"), "{stdout}");
}

#[test]
fn a_job_output_that_reduces_null_outputs_fails_the_run() {
    let template = format!(
        "{HEADER}jobOutputDefinitions:\n- {{name: Total, type: INT, value: '{{{{sum(Steps.P.Output.X)}}}}'}}\n- {{name: Guarded, type: INT, value: '{{{{sum(Steps.P.Output.X) if not any(Steps.P.TaskFailed) else null}}}}'}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-1}}]}}\n  outputVariables: [{{name: X, type: INT}}]\n{}",
        python("import sys; print('openjd_output_var: X=1'); sys.exit(3 if {{Task.Param.I}} == 1 else 0)")
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("ERROR: Job output 'Total' failed to evaluate:"),
        "{stderr}"
    );
    assert_lines_in_order(&stdout, &["Job output Guarded = null (no value)"]);
    // Guarded alone succeeds.
    let guarded = template.replace(
        "- {name: Total, type: INT, value: '{{sum(Steps.P.Output.X)}}'}\n",
        "",
    );
    let (code, stdout, stderr) = run(&guarded, &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
}

#[test]
fn a_loop_reads_a_caught_failure_of_a_body_step_and_of_a_dependency() {
    let template = format!(
        "{HEADER}steps:\n- name: D\n  onFailure: CONTINUE\n{}- name: L\n  dependencies: [{{dependsOn: D}}]\n  loop:\n    variables:\n    - {{name: Failed, type: BOOL, initial: '{{{{Steps.D.TaskFailed}}}}', next: '{{{{Loop.Failed or Steps.W.TaskFailed}}}}'}}\n    until: 'Loop.Iteration >= 2'\n    maxIterations: 5\n    steps:\n    - name: W\n      onFailure: CONTINUE\n{}  outputVariables:\n  - {{name: Fails, type: 'LIST[BOOL]', collect: APPEND, value: '{{{{Steps.W.TaskFailed}}}}'}}\n  - {{name: Any, type: BOOL, collect: LAST, value: '{{{{Loop.Failed}}}}'}}\n- name: C\n  dependencies: [{{dependsOn: L}}]\n{}",
        python("import sys; sys.exit(3)"),
        python_at(
            "      ",
            "import sys; print('W_{{Loop.Iteration}}_D{{Steps.D.TaskFailed}}'); sys.exit(3 if {{Loop.Iteration}} == 1 else 0)"
        ),
        python("print('FAILS:{{repr_json(Steps.L.Output.Fails)}} ANY:{{Steps.L.Output.Any}}')")
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}\n{template}");
    assert_lines_in_order(
        &stdout,
        &[
            "Step 'D' succeeded with 1 of its 1 task failed: its onFailure is CONTINUE",
            "Loop 'L' iteration 0: Failed = true",
            "W_0_Dtrue",
            "W_1_Dtrue",
            "Step 'L[1].W' succeeded with 1 of its 1 task failed: its onFailure is CONTINUE",
            "W_2_Dtrue",
            "FAILS:[false, true, false] ANY:true",
        ],
    );
}

#[test]
fn step_inputs_cannot_give_task_failed() {
    let job = write(&caught_fan_out());
    let (code, _, stderr) = run_cli(&[
        "run",
        job.path().to_str().unwrap(),
        "--step",
        "C",
        "--step-inputs",
        r#"{"Steps.P.TaskFailed": [false, true, false]}"#,
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("--step-inputs: 'Steps.P.TaskFailed' says which Tasks of Step 'P' failed, which --step-inputs cannot simulate; use --run-dependencies."),
        "{stderr}"
    );
    let (code, _, stderr) = run_cli(&["run", job.path().to_str().unwrap(), "--step", "C"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("  Steps.P.TaskFailed (whether each Task of Step 'P' failed, known only once it runs; --step-inputs cannot give it)"),
        "{stderr}"
    );
}

#[test]
fn explicit_tasks_that_cover_the_step_complete_it() {
    let job = write(&caught_fan_out());
    let (code, stdout, stderr) = run_cli(&[
        "run",
        job.path().to_str().unwrap(),
        "--step",
        "P",
        "--tasks",
        r#"[{"I": "1"}, {"I": "0"}, {"I": "2"}]"#,
        "--output",
        "json",
    ]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let json_start = stdout.find("\n{").expect("a JSON result") + 1;
    let result: serde_json::Value = serde_json::from_str(&stdout[json_start..]).unwrap();
    let p = &result["steps"][0];
    assert_eq!(
        p["task_failed"],
        serde_json::json!([false, true, false]),
        "{p}"
    );
}

/// [`with_environments`], with Tasks 0-2, whose `S` fails to enter the
/// second time, after Task 0's caught failure, so Tasks 1 and 2 fail with
/// it. The Session's working directory holds the marker.
fn second_enter_fails() -> String {
    with_environments(
        "import os, sys; e = os.path.exists('entered'); open('entered', 'w').close(); print('S_ENTER'); sys.exit(1 if e else 0)",
        "print('S_EXIT')",
    )
    .replace("range: 0-1", "range: 0-2")
}

#[test]
fn an_environment_that_fails_to_enter_after_a_caught_failure_fails_the_rest() {
    let (code, stdout, stderr) = run(&second_enter_fails(), &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "P_0",
            "Task failed; Step 'P' continues with its other Tasks: its onFailure is CONTINUE",
            "S_ENTER",
            "Step 'P': an Environment failed to enter, so each of its Tasks that has not run fails; its onFailure is CONTINUE",
            "Step 'P' succeeded with 3 of its 3 tasks failed: its onFailure is CONTINUE",
            "TF:[true, true, true]",
        ],
    );
    assert!(!stdout.contains("P_1"), "{stdout}");
    // With --maximum-tasks, the Tasks it would not have run leave the Step
    // incomplete; with a maximum that covers them, it is complete.
    let (code, stdout, stderr) = run(&second_enter_fails(), &["--maximum-tasks", "2"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Step 'C' is blocked: inputs from Step 'P' are incomplete because not all of its Tasks ran"],
    );
    let (code, stdout, stderr) = run(&second_enter_fails(), &["--maximum-tasks", "3"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(&stdout, &["TF:[true, true, true]"]);
}

/// The `--output json` result of a run.
fn json_result(stdout: &str) -> serde_json::Value {
    let json_start = stdout.find("\n{").expect("a JSON result") + 1;
    serde_json::from_str(&stdout[json_start..]).unwrap()
}

/// `P`'s entry in a run's `--output json` result.
fn step_entry(stdout: &str, name: &str) -> serde_json::Value {
    json_result(stdout)["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no Step {name} in:\n{stdout}"))
        .clone()
}

#[test]
fn a_job_environment_that_fails_to_enter_is_caught() {
    // J fails to enter for P, so both of P's Tasks fail and are caught; C,
    // whose onFailure is the default, then fails on J too.
    let template = with_environments("print('S_ENTER')", "print('S_EXIT')").replacen(
        "print('J_ENTER')",
        "import sys; print('J_ENTER'); sys.exit(1)",
        1,
    );
    let (code, stdout, stderr) = run(&template, &["--output", "json"]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "J_ENTER",
            "Running step 'P'",
            "Step 'P': an Environment failed to enter, so each of its Tasks that has not run fails; its onFailure is CONTINUE",
            "J_EXIT",
            "Step 'P' succeeded with 2 of its 2 tasks failed: its onFailure is CONTINUE",
            "J_ENTER",
        ],
    );
    assert!(!stdout.contains("S_ENTER"), "{stdout}");
    let p = step_entry(&stdout, "P");
    assert_eq!(p["state"], "SUCCEEDED", "{p}");
    assert_eq!(p["task_failed"], serde_json::json!([true, true]), "{p}");
    assert!(p.get("reason").is_none(), "{p}");
    let c = step_entry(&stdout, "C");
    assert_eq!(c["state"], "FAILED", "{c}");
    assert_eq!(c["reason"], "its Environment 'J' failed to enter", "{c}");
}

#[test]
fn an_environment_that_fails_to_enter_first_leaves_a_partial_run_incomplete() {
    // Each row: which Environment fails to enter, before P's first Task, and
    // the options that choose P's Tasks. P is complete only when those are
    // all of its Tasks.
    let job_fails = with_environments("print('S_ENTER')", "print('S_EXIT')").replacen(
        "print('J_ENTER')",
        "import sys; sys.exit(1)",
        1,
    );
    let step_fails = with_environments("import sys; sys.exit(1)", "print('S_EXIT')");
    let all = r#"[{"I": "1"}, {"I": "0"}]"#;
    let some = r#"[{"I": "1"}]"#;
    for (template, extra, complete) in [
        (&job_fails, &["--maximum-tasks", "1"][..], false),
        (&step_fails, &["--maximum-tasks", "1"][..], false),
        (&step_fails, &["--maximum-tasks", "2"][..], true),
        (&job_fails, &["--step", "P", "--tasks", some][..], false),
        (&step_fails, &["--step", "P", "--tasks", some][..], false),
        (&step_fails, &["--step", "P", "--tasks", all][..], true),
        (&step_fails, &[][..], true),
    ] {
        let mut args = extra.to_vec();
        args.extend(["--output", "json"]);
        let (_, stdout, stderr) = run(template, &args);
        let p = step_entry(&stdout, "P");
        assert_eq!(p["state"], "SUCCEEDED", "{extra:?}: {p}\nstderr: {stderr}");
        if complete {
            assert_eq!(
                p["task_failed"],
                serde_json::json!([true, true]),
                "{extra:?}: {p}"
            );
            assert!(p.get("incomplete").is_none(), "{extra:?}: {p}");
        } else {
            assert_eq!(p["incomplete"], true, "{extra:?}: {p}");
            assert!(p.get("task_failed").is_none(), "{extra:?}: {p}");
        }
    }
}

#[test]
fn given_tasks_that_fail_with_an_environment_complete_the_step() {
    let job = write(&second_enter_fails());
    let (code, stdout, stderr) = run_cli(&[
        "run",
        job.path().to_str().unwrap(),
        "--step",
        "P",
        "--tasks",
        r#"[{"I": "0"}, {"I": "1"}, {"I": "2"}]"#,
        "--output",
        "json",
    ]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let p = step_entry(&stdout, "P");
    assert_eq!(
        p["task_failed"],
        serde_json::json!([true, true, true]),
        "{p}"
    );
    assert!(p.get("reason").is_none(), "{p}");
    // Two of them do not cover the Step.
    let (code, stdout, stderr) = run_cli(&[
        "run",
        job.path().to_str().unwrap(),
        "--step",
        "P",
        "--tasks",
        r#"[{"I": "0"}, {"I": "1"}]"#,
        "--output",
        "json",
    ]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(step_entry(&stdout, "P")["incomplete"], true);
}

#[test]
fn an_exit_that_fails_after_a_caught_failure_is_the_reason() {
    let template = with_environments(
        "print('S_ENTER')",
        "import sys; print('S_EXIT'); sys.exit(1)",
    );
    let (code, stdout, _) = run(&template, &["--output", "json"]);
    assert_eq!(code, 1, "{stdout}");
    let p = step_entry(&stdout, "P");
    assert_eq!(p["state"], "FAILED", "{p}");
    assert_eq!(p["reason"], "Environment 'S' failed to exit", "{p}");
}

#[test]
fn a_task_failed_list_too_large_to_read_is_not_built() {
    // P has 10^11 Tasks, every one of which fails when its Step Environment
    // fails to enter: the run builds no list of that size, and C, which
    // reads TaskFailed, fails with why.
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  stepEnvironments:\n  - name: S\n    script:\n      actions:\n        onEnter: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-99999999999}}]}}\n{}{}",
        python("print('P_RAN')"),
        print_task_failed()
    );
    let (code, stdout, stderr) = run(&template, &["--output", "json"]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Step 'P' succeeded with 100000000000 of its 100000000000 tasks failed: its onFailure is CONTINUE"],
    );
    assert!(
        stderr.contains("ERROR: Step 'C': Failed to resolve argument: 'Steps.P.TaskFailed' cannot be read: Step 'P' has 100000000000 Tasks, so its Steps.P.TaskFailed list needs 100000000064 bytes, more than the expression memory limit of 100000000 bytes; it is not built, and no expression can read it."),
        "{stderr}"
    );
    let p = step_entry(&stdout, "P");
    assert_eq!(p["task_failed_omitted"], true, "{p}");
    assert!(p.get("task_failed").is_none(), "{p}");
}
