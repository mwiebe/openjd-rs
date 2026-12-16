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
        (&job_fails, &[][..], true),
        (&job_fails, &["--maximum-tasks", "2"][..], true),
        (&job_fails, &["--step", "P", "--tasks", all][..], true),
        (&step_fails, &["--maximum-tasks", "0"][..], true),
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

#[cfg(target_os = "linux")]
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
    let (code, stdout, stderr) = run_bounded(&template, &["--output", "json"]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Step 'P' succeeded with 100000000000 of its 100000000000 tasks failed: its onFailure is CONTINUE"],
    );
    assert!(
        stderr.contains("ERROR: Step 'C': Failed to resolve argument: 'Steps.P.TaskFailed' cannot be read: Step 'P' has 100000000000 Tasks, so its Steps.P.TaskFailed list needs 51200000000064 bytes, more than the expression memory limit of 100000000 bytes; it is not built, and no expression can read it."),
        "{stderr}"
    );
    let p = step_entry(&stdout, "P");
    assert_eq!(p["task_failed_omitted"], true, "{p}");
    assert!(p.get("task_failed").is_none(), "{p}");
}

/// Run `openjd run` on `template` with `extra`, under `timeout 120` (with
/// SIGKILL 10 s after, since `openjd run` treats SIGTERM as an interruption
/// it handles) and `prlimit --as=4 GiB`, so that a run whose memory or time
/// grows with the Task count fails here instead of exhausting the host.
/// Linux only, where both tools are.
#[cfg(target_os = "linux")]
fn run_bounded(template: &str, extra: &[&str]) -> (i32, String, String) {
    run_bounded_by(template, extra, 4 << 30, &[])
}

/// [`run_bounded`] under `prlimit --as=<address_space>`, with `envs` set.
#[cfg(target_os = "linux")]
fn run_bounded_by(
    template: &str,
    extra: &[&str],
    address_space: u64,
    envs: &[(&str, &str)],
) -> (i32, String, String) {
    let job = write(template);
    let mut args = vec!["run", job.path().to_str().unwrap()];
    args.extend_from_slice(extra);
    let inner = cli_command(&args);
    let mut cmd = std::process::Command::new("timeout");
    cmd.args(["-k", "10", "120"])
        .arg("prlimit")
        .arg(format!("--as={address_space}"))
        .arg(inner.get_program())
        .args(inner.get_args());
    for (key, value) in inner.get_envs() {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let output = cmd.output().expect("timeout and prlimit run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

/// What the record of which Tasks failed costs is bounded by the Actions a
/// run ran and the expression memory limit, never by the Task count alone:
/// every path that records it, for a Step and a loop body instance, chunked
/// and not, with an Environment that fails to enter before the first Task
/// or after a caught failure, and the count of the Tasks left after it.
/// Each row would exhaust 4 GiB, or run past 120 s, if its path were sized
/// by the Task count.
#[cfg(target_os = "linux")]
#[test]
fn recording_which_tasks_failed_is_bounded_by_the_work_done() {
    fn space(range: &str, chunk: Option<(&str, &str)>) -> String {
        match chunk {
            None => format!("  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: '{range}'}}]}}\n"),
            Some((count, constraint)) => format!(
                "  parameterSpace:\n    taskParameterDefinitions:\n    - name: F\n      type: CHUNK[INT]\n      range: '{range}'\n      chunks: {{defaultTaskCount: {count}, rangeConstraint: {constraint}}}\n"
            ),
        }
    }
    fn step_env(fails: bool) -> String {
        let code = if fails {
            "import sys; sys.exit(1)"
        } else {
            "print('S')"
        };
        format!(
            "  stepEnvironments:\n  - name: S\n    script:\n      actions:\n        onEnter: {{command: python, args: ['-c', {}]}}\n",
            serde_json::to_string(code).unwrap()
        )
    }
    let continue_step = |name: &str, space: &str, env: &str, code: &str| {
        format!(
            "- name: {name}\n  onFailure: CONTINUE\n{env}{space}{}",
            python(code)
        )
    };
    let job = |steps: &str| format!("{HEADER}steps:\n{steps}");
    // A chunk whose values include 50,000,000 fails.
    let chunk_code = "import sys; sys.exit(3 if '50000000' in '{{Task.Param.F}}' else 0)";
    let big_chunks = space("0-99999999", Some(("10000000", "CONTIGUOUS")));
    let in_loop = |body: &str| {
        format!(
            "- name: L\n  loop:\n    until: 'Loop.Iteration >= 1'\n    maxIterations: 3\n    steps:\n{}",
            body.lines()
                .map(|l| format!("    {l}\n"))
                .collect::<String>()
        )
    };

    struct Row {
        name: &'static str,
        template: String,
        extra: &'static [&'static str],
        code: i32,
        lines: Vec<&'static str>,
    }
    let rows = vec![
        // Path 1: a chunk of 10^7 Tasks is one record entry, top level and in
        // a loop. All succeed, or one chunk fails.
        Row {
            name: "chunks, all succeed",
            template: job(&continue_step("P", &big_chunks, "", "print('ok')")),
            extra: &[],
            code: 0,
            lines: vec!["All actions completed successfully!"],
        },
        Row {
            name: "chunks, one fails",
            template: job(&continue_step("P", &big_chunks, "", chunk_code)),
            extra: &[],
            code: 0,
            lines: vec!["Step 'P' succeeded with 10000000 of its 100000000 tasks failed: its onFailure is CONTINUE"],
        },
        Row {
            name: "chunks in a loop body, one fails",
            template: job(&in_loop(&continue_step("W", &big_chunks, "", chunk_code))),
            extra: &[],
            code: 0,
            lines: vec![
                "Step 'L[0].W' succeeded with 10000000 of its 100000000 tasks failed: its onFailure is CONTINUE",
                "Step 'L[1].W' succeeded with 10000000 of its 100000000 tasks failed: its onFailure is CONTINUE",
            ],
        },
        // Path 2: two Steps of 9 * 10^7 Tasks whose Environment fails to
        // enter, each within the expression memory limit, are over the
        // result's budget together.
        Row {
            name: "two Steps' flags in the result",
            template: job(&format!(
                "{}{}",
                continue_step("P", &space("0-89999999", None), &step_env(true), "print('ok')"),
                continue_step("Q", &space("0-89999999", None), &step_env(true), "print('ok')")
            )),
            extra: &["--output", "json"],
            code: 0,
            lines: vec![
                "Step 'P' succeeded with 90000000 of its 90000000 tasks failed: its onFailure is CONTINUE",
                "Step 'Q' succeeded with 90000000 of its 90000000 tasks failed: its onFailure is CONTINUE",
            ],
        },
        // Path 5: a loop body instance whose Environment fails to enter,
        // in each iteration.
        Row {
            name: "a loop body instance's Environment fails to enter",
            template: job(&in_loop(&continue_step(
                "W",
                &space("0-89999999", None),
                &step_env(true),
                "print('ok')",
            ))),
            extra: &["--output", "json"],
            code: 0,
            lines: vec![
                "Step 'L[0].W' succeeded with 90000000 of its 90000000 tasks failed: its onFailure is CONTINUE",
                "Step 'L[1].W' succeeded with 90000000 of its 90000000 tasks failed: its onFailure is CONTINUE",
            ],
        },
        // Path 6: the Tasks left after an Environment fails to enter are
        // counted, not walked, before the first Task and after a caught
        // failure, unless the space has adaptive chunks.
        Row {
            name: "a maximum below 10^11 Tasks, before the first Task",
            template: job(&continue_step("P", &space("0-99999999999", None), &step_env(true), "print('ok')")),
            extra: &["--maximum-tasks", "99999999999", "--output", "json"],
            code: 0,
            lines: vec!["Step 'P': an Environment failed to enter, so each of its Tasks that has not run fails; its onFailure is CONTINUE"],
        },
        Row {
            name: "a maximum that covers 10^11 Tasks",
            template: job(&continue_step("P", &space("0-99999999999", None), &step_env(true), "print('ok')")),
            extra: &["--maximum-tasks", "100000000000", "--output", "json"],
            code: 0,
            lines: vec!["Step 'P' succeeded with 100000000000 of its 100000000000 tasks failed: its onFailure is CONTINUE"],
        },
        Row {
            name: "a maximum after a caught failure",
            template: job(&continue_step(
                "P",
                &space("0-99999999999", None),
                &step_env(false).replace(
                    "print('S')",
                    "import os, sys; e = os.path.exists('entered'); open('entered', 'w').close(); sys.exit(1 if e else 0)",
                ),
                "import sys; sys.exit(3)",
            )),
            extra: &["--maximum-tasks", "99999999999"],
            code: 0,
            lines: vec!["Task failed; Step 'P' continues with its other Tasks: its onFailure is CONTINUE"],
        },
        Row {
            name: "adaptive chunks past the count limit",
            template: job(&continue_step(
                "P",
                &space("0-99999999999", None).replace(
                    "{name: I, type: INT, range: '0-99999999999'}",
                    "{name: F, type: 'CHUNK[INT]', range: '0-99999999999', chunks: {defaultTaskCount: 1, targetRuntimeSeconds: 10, rangeConstraint: CONTIGUOUS}}",
                ),
                &step_env(true),
                "print('ok')",
            )),
            extra: &["--maximum-tasks", "99999999999"],
            code: 0,
            lines: vec!["Step 'P' is not known to have run all of its Tasks: after its Environment failed to enter, openjd run counted at least 1000001 Actions of its adaptive chunks left, its limit for counting them, and does not decide whether --maximum-tasks 99999999999 covers them"],
        },
    ];
    // Just under, at, and just over the limit on TaskFailed: 64 bytes and
    // TASK_FAILED_FLAG_BYTES (512) a Task, after the Step's own TaskParam
    // lists (64 and 8 a Task per INT parameter), of the expression memory
    // limit, 100,000,000 bytes: at most 192,307 Tasks with one parameter,
    // 189,393 with two. The first or the last chunk of 25,000 fails, with
    // and without another parameter and output variables. Within the limit
    // a job output and a consumer's Action read TaskFailed; over it the
    // job output fails with the refusal.
    let mut rows = rows;
    let refusal = "Step 'P' has 192308 Tasks, so its Steps.P.TaskFailed list needs 98461760 bytes, and with its own TaskParam lists of 1538528 bytes that is more than the expression memory limit of 100000000 bytes";
    // Each row's Task count, whether J is beside F and whether the Step
    // declares an output, and the sizes of its first and last chunks, as
    // CONTIGUOUS chunking balances them.
    for (tasks, other, outputs, first_size, last_size) in [
        (192_000u64, false, false, 24_000, 24_000),
        (192_307, false, false, 24_039, 24_038),
        (189_393, true, false, 23_675, 23_674),
        (192_307, false, true, 24_039, 24_038),
        (192_308, false, false, 24_039, 24_038),
    ] {
        let over = tasks == 192_308;
        let last = tasks - 1;
        let mut space = format!(
            "  parameterSpace:\n    taskParameterDefinitions:\n    - name: F\n      type: CHUNK[INT]\n      range: '0-{last}'\n      chunks: {{defaultTaskCount: 25000, rangeConstraint: CONTIGUOUS}}\n"
        );
        if other {
            // J has one value, so the Task count is the chunk range's.
            space.push_str("    - {name: J, type: INT, range: '0'}\n");
        }
        let outputs_decl = if outputs {
            "  outputVariables: [{name: X, type: INT}]\n"
        } else {
            ""
        };
        for (which, failing, ends, failed) in [
            (
                "first",
                ".startswith('0-')".to_string(),
                "[true, false]",
                first_size,
            ),
            (
                "last",
                format!(".endswith('-{last}')"),
                "[false, true]",
                last_size,
            ),
        ] {
            let line: &'static str = Box::leak(
                format!("Step 'P' succeeded with {failed} of its {tasks} tasks failed: its onFailure is CONTINUE")
                    .into_boxed_str(),
            );
            let report = if outputs {
                "; [print('openjd_output_var: X[%d]=1' % f) for f in range(int(r.split('-')[0]), int(r.split('-')[1]) + 1)]"
            } else {
                ""
            };
            let code = format!(
                "import sys; r = '{{{{Task.Param.F}}}}'{report}; sys.exit(3 if r{failing} else 0)"
            );
            let template = format!(
                "{HEADER}jobOutputDefinitions:\n- {{name: Ends, type: 'LIST[BOOL]', value: '{{{{[Steps.P.TaskFailed[0], Steps.P.TaskFailed[-1]]}}}}'}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n{outputs_decl}{space}{}- name: C\n  dependencies: [{{dependsOn: P}}]\n{}",
                python(&code),
                python("print('N:' + str({{len(Steps.P.TaskFailed)}}))")
            );
            rows.push(Row {
                name: Box::leak(
                    format!("{tasks} Tasks, other {other}, outputs {outputs}, {which} chunk fails")
                        .into_boxed_str(),
                ),
                template,
                extra: &["--output", "json"],
                code: if over { 1 } else { 0 },
                lines: if over {
                    vec![line, refusal]
                } else {
                    vec![
                        line,
                        Box::leak(format!("Job output Ends = {ends}").into_boxed_str()),
                        Box::leak(format!("N:{tasks}").into_boxed_str()),
                    ]
                },
            });
        }
    }
    // A chunked Step with outputs over the limit, whose first chunk of 10^7
    // Tasks fails before a one-Task chunk succeeds: no Task is walked past
    // the failed chunk, and the failed Tasks are counted.
    rows.push(Row {
        name: "outputs over the limit, a large failed chunk before a small success",
        template: job(&continue_step(
            "P",
            &space("1-10000000,20000000", Some(("10000000", "CONTIGUOUS"))),
            "",
            "import sys; r = '{{Task.Param.F}}'; ok = r.startswith('20000000'); print('openjd_output_var: X[20000000]=7') if ok else None; sys.exit(0 if ok else 3)",
        ))
        .replace("  onFailure: CONTINUE\n", "  onFailure: CONTINUE\n  outputVariables: [{name: X, type: INT}]\n"),
        extra: &["--output", "json"],
        code: 0,
        lines: vec!["Step 'P' succeeded with 10000000 of its 10000001 tasks failed: its onFailure is CONTINUE"],
    });
    // A Step of 10^11 Tasks in 10 chunks that all succeed: its TaskFailed,
    // all false, is over the limit, so the result builds no flags.
    rows.push(Row {
        name: "10^11 Tasks in 10 chunks, all succeed",
        template: job(&continue_step(
            "P",
            &space("0-99999999999", Some(("10000000000", "CONTIGUOUS"))),
            "",
            "print('ok')",
        )),
        extra: &["--output", "json"],
        code: 0,
        lines: vec!["All actions completed successfully!"],
    });
    let mut failures = Vec::new();
    for row in &rows {
        let (code, stdout, stderr) = run_bounded(&row.template, row.extra);
        let mut found = lines(&stdout);
        found.extend(stderr.lines());
        let missing: Vec<_> = row
            .lines
            .iter()
            .filter(|l| !found.iter().any(|f| f.contains(**l)))
            .collect();
        if code != row.code || !missing.is_empty() {
            failures.push(format!(
                "row '{}': exit {code} (want {}), missing {missing:?}\nstderr: {}",
                row.name,
                row.code,
                stderr
                    .lines()
                    .chain(stdout.lines().filter(|l| l.contains("Job output")))
                    .take(8)
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            continue;
        }
        // The rows within the TaskFailed limit keep P's flags; the others'
        // Steps are over it, so their flags are omitted.
        let within = row.name.contains("Tasks, other") && !row.name.starts_with("192308");
        if row.extra.contains(&"json") {
            let result = json_result(&stdout);
            for entry in result["steps"].as_array().unwrap() {
                if within && entry["name"] == "P" {
                    if entry["task_failed"].as_array().map(Vec::len).is_none() {
                        failures.push(format!("row '{}': P omitted its flags", row.name));
                    }
                } else if entry["state"] == "SUCCEEDED"
                    && entry.get("incomplete").is_none()
                    && entry["kind"] != "loop"
                    && entry["name"] != "C"
                {
                    // Over the result's budget, or over the limit: omitted.
                    if entry.get("task_failed").is_some() || entry["task_failed_omitted"] != true {
                        failures.push(format!(
                            "row '{}': {} kept its flags",
                            row.name, entry["name"]
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A `NONCONTIGUOUS` `CHUNK[INT]` parameter that is not the space's last,
/// so a chunk's Tasks are not consecutive in per-Task order: `TaskFailed`
/// still names exactly the Tasks of the failed chunk, aligned with
/// `TaskParam`.
#[test]
fn a_failed_noncontiguous_chunk_marks_its_tasks_wherever_they_are() {
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - name: F\n      type: CHUNK[INT]\n      range: [5, 1, 3, 2]\n      chunks: {{defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS}}\n    - name: J\n      type: INT\n      range: 0-1\n{}- name: C\n  dependencies: [{{dependsOn: P}}]\n{}",
        python("import sys; sys.exit(3 if 3 in {{repr_py(list(Task.Param.F))}} else 0)"),
        python("print('FAILED:' + str(sorted({{repr_py([[Steps.P.TaskParam.F[i], Steps.P.TaskParam.J[i]] for i in range(len(Steps.P.TaskFailed)) if Steps.P.TaskFailed[i]])}})))")
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "Step 'P' succeeded with 4 of its 8 tasks failed: its onFailure is CONTINUE",
            "FAILED:[[2, 0], [2, 1], [3, 0], [3, 1]]",
        ],
    );
}

/// The same, with the chunk parameter alone, in an unsorted list: a
/// value's per-Task index is its position in the list.
#[test]
fn a_failed_chunk_of_an_unsorted_list_marks_its_positions() {
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - name: F\n      type: CHUNK[INT]\n      range: [5, 1, 3, 2, 9, 7]\n      chunks: {{defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS}}\n{}- name: C\n  dependencies: [{{dependsOn: P}}]\n{}",
        python("import sys; sys.exit(3 if 3 in {{repr_py(list(Task.Param.F))}} else 0)"),
        python("print('FAILED:' + str({{repr_py([Steps.P.TaskParam.F[i] for i in range(len(Steps.P.TaskFailed)) if Steps.P.TaskFailed[i]])}}))")
    );
    let (code, stdout, stderr) = run(&template, &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "Step 'P' succeeded with 2 of its 6 tasks failed: its onFailure is CONTINUE",
            "FAILED:[3, 2]",
        ],
    );
}

#[test]
fn an_exit_that_fails_while_a_caught_enter_failure_ends_is_the_reason() {
    // J1 enters and fails to exit; J2 fails to enter for P. P's catch of
    // J2 ends the Session's work, where J1 fails to exit: P fails with
    // that reason, and C never runs.
    let template = format!(
        "{HEADER}jobEnvironments:\n- name: J1\n  script:\n    actions:\n      onEnter: {{command: python, args: ['-c', 'print(1)']}}\n      onExit: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\n- name: J2\n  script:\n    actions:\n      onEnter: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-1}}]}}\n{}{}",
        python("print('P_RAN')"),
        print_task_failed()
    );
    let (code, stdout, _) = run(&template, &["--output", "json"]);
    assert_eq!(code, 1, "{stdout}");
    let p = step_entry(&stdout, "P");
    assert_eq!(p["state"], "FAILED", "{p}");
    assert_eq!(p["reason"], "Environment 'J1' failed to exit", "{p}");
    assert_eq!(step_entry(&stdout, "C")["state"], "BLOCKED");
}

#[test]
fn a_single_task_step_whose_environment_fails_to_enter_is_complete() {
    let template = with_environments("import sys; sys.exit(1)", "print('S_EXIT')")
        .replace(
            "  parameterSpace: {taskParameterDefinitions: [{name: I, type: INT, range: 0-1}]}\n",
            "",
        )
        .replace("P_{{Task.Param.I}}", "P_RAN")
        .replace("{{Task.Param.I}} == 0", "True");
    for extra in [
        &[][..],
        &["--maximum-tasks", "1"][..],
        &["--maximum-tasks", "0"][..],
    ] {
        let mut args = extra.to_vec();
        args.extend(["--output", "json"]);
        let (code, stdout, stderr) = run(&template, &args);
        assert_eq!(code, 0, "{extra:?}: {stdout}\nstderr: {stderr}");
        let p = step_entry(&stdout, "P");
        assert_eq!(p["task_failed"], true, "{extra:?}: {p}");
        assert_lines_in_order(&stdout, &["TF:true"]);
    }
}

#[test]
fn a_task_given_twice_counts_once() {
    // Task I=1 fails; I=0 is given twice and succeeds both times.
    let job = write(&caught_fan_out().replace("range: 0-2", "range: 0-1"));
    let (code, stdout, stderr) = run_cli(&[
        "run",
        job.path().to_str().unwrap(),
        "--step",
        "P",
        "--tasks",
        r#"[{"I": "0"}, {"I": "0"}, {"I": "1"}]"#,
        "--output",
        "json",
    ]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Step 'P' succeeded with 1 of its 2 tasks failed: its onFailure is CONTINUE"],
    );
    assert_eq!(
        step_entry(&stdout, "P")["task_failed"],
        serde_json::json!([false, true])
    );
}

#[cfg(target_os = "linux")]
#[test]
fn once_the_result_budget_is_spent_no_later_flags_are_kept() {
    // O's and P's 100,000 flags each are within the expression memory
    // limit, but at 512 bytes a flag (TASK_FAILED_FLAG_BYTES), 102.4 MB
    // together, over the 100,000,000-byte history budget: O's are kept,
    // and P's and Q's two flags, which come later, are omitted.
    let failing = |name: &str| {
        format!(
            "- name: {name}\n  onFailure: CONTINUE\n  stepEnvironments:\n  - name: S\n    script:\n      actions:\n        onEnter: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-99999}}]}}\n{}",
            python("print('P')")
        )
    };
    let template = format!(
        "{HEADER}steps:\n{}{}- name: Q\n  dependencies: [{{dependsOn: P}}]\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: J, type: INT, range: 0-1}}]}}\n{}",
        failing("O"),
        failing("P"),
        python("import sys; sys.exit(3 if {{Task.Param.J}} == 1 else 0)")
    );
    let (code, stdout, stderr) = run_bounded(&template, &["--output", "json"]);
    assert_eq!(
        code,
        0,
        "stdout: {}\nstderr: {stderr}",
        &stdout[..stdout.len().min(2000)]
    );
    let o = step_entry(&stdout, "O");
    assert_eq!(
        o["task_failed"].as_array().map(Vec::len),
        Some(100_000),
        "O"
    );
    for name in ["P", "Q"] {
        let entry = step_entry(&stdout, name);
        assert_eq!(entry["task_failed_omitted"], true, "{name}: {entry}");
        assert!(entry.get("task_failed").is_none(), "{name}: {entry}");
    }
    // Without P, Q keeps its flags.
    let q_alone = template.replace("range: 0-99999", "range: 0-0");
    let (_, stdout, _) = run_bounded(&q_alone, &["--output", "json"]);
    assert_eq!(
        step_entry(&stdout, "Q")["task_failed"],
        serde_json::json!([false, true])
    );
}

#[test]
fn adaptive_chunks_left_exactly_at_the_maximum_are_covered() {
    // Range 0-9 in adaptive chunks of 2 is 5 Actions; the Step Environment
    // fails to enter before the first, so all 5 are left.
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  stepEnvironments:\n  - name: S\n    script:\n      actions:\n        onEnter: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\n  parameterSpace:\n    taskParameterDefinitions:\n    - name: F\n      type: CHUNK[INT]\n      range: 0-9\n      chunks: {{defaultTaskCount: 2, targetRuntimeSeconds: 10, rangeConstraint: CONTIGUOUS}}\n{}",
        python("print('P')")
    );
    for (maximum, complete) in [("5", true), ("6", true), ("4", false)] {
        let (code, stdout, stderr) =
            run(&template, &["--maximum-tasks", maximum, "--output", "json"]);
        assert_eq!(code, 0, "{maximum}: {stdout}\nstderr: {stderr}");
        let p = step_entry(&stdout, "P");
        if complete {
            assert_eq!(
                p["task_failed"],
                serde_json::json!(vec![true; 10]),
                "{maximum}: {p}"
            );
        } else {
            assert_eq!(p["incomplete"], true, "{maximum}: {p}");
        }
    }
}

/// Python that sets `vals` to the values of a chunk, `{{Task.Param.F}}`, a
/// range expression such as `1-5:2,8`.
const CHUNK_VALUES: &str = "import re, sys\nvals = [v for p in '{{Task.Param.F}}'.split(',') for m in [re.fullmatch(r'(-?\\d+)(?:-(-?\\d+)(?::(\\d+))?)?', p)] for v in range(int(m[1]), int(m[2] or m[1]) + 1, int(m[3] or 1))]\n";

#[test]
fn a_chunk_fails_exactly_the_tasks_of_its_values() {
    // RFC 0012 §Chunked Steps: a chunk covers the Tasks of each value of
    // its CHUNK[INT], and a failed chunk fails each of them. Each row is a
    // CHUNK[INT] range, its chunking, whether a parameter J (0-1) is beside
    // it, whether the Step declares an output, the chunks (by their values
    // and J) that fail, and TaskFailed in per-Task order (F's values in
    // range order, then J).
    struct Row {
        name: &'static str,
        range: &'static str,
        chunks: &'static str,
        with_j: bool,
        outputs: bool,
        failing: &'static str,
        task_failed: &'static [bool],
    }
    const T: bool = true;
    const F: bool = false;
    let rows = [
        Row {
            // Interleaved runs: the chunks 1,3,5 and 2,4,6 cover values
            // that alternate in range order.
            name: "interleaved runs beside J",
            range: "[1, 3, 5, 2, 4, 6]",
            chunks: "{defaultTaskCount: 3, rangeConstraint: NONCONTIGUOUS}",
            with_j: true,
            outputs: false,
            failing: "vals == [1, 3, 5] and j == 0",
            task_failed: &[T, F, T, F, T, F, F, F, F, F, F, F],
        },
        Row {
            name: "interleaved runs beside J, with outputs",
            range: "[1, 3, 5, 2, 4, 6]",
            chunks: "{defaultTaskCount: 3, rangeConstraint: NONCONTIGUOUS}",
            with_j: true,
            outputs: true,
            failing: "vals == [2, 4, 6] and j == 1",
            task_failed: &[F, F, F, F, F, F, F, T, F, T, F, T],
        },
        Row {
            // A stepped range of several runs, with outputs: the chunks
            // are 1,5 and 9,11 and 13,15, so 5's chunk fails 1 too.
            name: "a stepped range of several runs, with outputs",
            range: "'1-9:4,11-15:2'",
            chunks: "{defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS}",
            with_j: true,
            outputs: true,
            failing: "5 in vals and j == 0",
            task_failed: &[T, F, T, F, F, F, F, F, F, F, F, F],
        },
        Row {
            // The chunker gives each repeated value once in a chunk, and
            // that chunk covers both of its Tasks.
            name: "repeated values, all succeed",
            range: "[1, 1, 2, 2, 3, 3]",
            chunks: "{defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS}",
            with_j: false,
            outputs: false,
            failing: "False",
            task_failed: &[F, F, F, F, F, F],
        },
        Row {
            name: "repeated values, the chunk of one fails",
            range: "[1, 1, 2, 2, 3, 3]",
            chunks: "{defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS}",
            with_j: false,
            outputs: false,
            failing: "2 in vals",
            task_failed: &[F, F, T, T, F, F],
        },
    ];
    let mut failures = Vec::new();
    for row in &rows {
        let mut code = String::from(CHUNK_VALUES);
        code.push_str(if row.with_j {
            "j = {{Task.Param.J}}\n"
        } else {
            "j = 0\n"
        });
        if row.outputs {
            code.push_str(
                "[print('openjd_output_var: X[%d]=%d' % (v, 10 * v + j)) for v in vals]\n",
            );
        }
        code.push_str(&format!("sys.exit(3 if {} else 0)\n", row.failing));
        let j = if row.with_j {
            "\n    - {name: J, type: INT, range: '0-1'}"
        } else {
            ""
        };
        let outputs = if row.outputs {
            "  outputVariables: [{name: X, type: INT}]\n"
        } else {
            ""
        };
        let template = format!(
            "{HEADER}jobOutputDefinitions:\n- {{name: TF, type: 'LIST[BOOL]', value: '{{{{Steps.P.TaskFailed}}}}'}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n{outputs}  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: {}, chunks: {}}}{j}\n{}",
            row.range,
            row.chunks,
            python(&code)
        );
        let (code, stdout, stderr) = run(&template, &["--output", "json"]);
        if !stdout.contains("\n{") {
            failures.push(format!(
                "row '{}': exit {code}, no result\nstdout: {stdout}\nstderr: {stderr}",
                row.name
            ));
            continue;
        }
        let got = step_entry(&stdout, "P")["task_failed"].clone();
        let want = serde_json::json!(row.task_failed);
        let job_output =
            format!("Job output TF = {}", serde_json::json!(row.task_failed)).replace(',', ", ");
        if code != 0 || got != want || !stdout.contains(&job_output) {
            failures.push(format!(
                "row '{}': exit {code}, task_failed {got} (want {want}), job output line present {}\nstderr: {stderr}",
                row.name,
                stdout.contains(&job_output)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_chunked_step_with_outputs_whose_tasks_all_succeed_gives_every_output() {
    // Under onFailure: CONTINUE with no Task failed, every Task's output is
    // placed in per-Task order, across interleaved chunks and beside J.
    let mut code = String::from(CHUNK_VALUES);
    code.push_str("j = {{Task.Param.J}}\n[print('openjd_output_var: X[%d]=%d' % (v, 10 * v + j)) for v in vals]\n");
    let template = format!(
        "{HEADER}jobOutputDefinitions:\n- {{name: Xs, type: 'LIST[INT]', value: '{{{{Steps.P.Output.X}}}}'}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n  outputVariables: [{{name: X, type: INT}}]\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: [1, 3, 5, 2, 4, 6], chunks: {{defaultTaskCount: 3, rangeConstraint: NONCONTIGUOUS}}}}\n    - {{name: J, type: INT, range: '0-1'}}\n{}",
        python(&code)
    );
    let (code, stdout, stderr) = run(&template, &["--output", "json"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Job output Xs = [10, 11, 30, 31, 50, 51, 20, 21, 40, 41, 60, 61]"],
    );
    assert_eq!(
        step_entry(&stdout, "P")["task_failed"],
        serde_json::json!(vec![false; 12])
    );
}

/// Python that exits 3 the first time it runs with `dir`, and 0 after: so
/// the first Action of a Step fails, whatever its Task parameter values.
fn fail_first(dir: &std::path::Path) -> String {
    let marker = serde_json::to_string(&dir.join("ran").to_string_lossy()).unwrap();
    format!(
        "import os, sys\nm = {marker}\nfirst = not os.path.exists(m)\nopen(m, 'w').close()\nsys.exit(3 if first else 0)\n"
    )
}

/// `task_failed` of Step P in a run of `template`, with the run's exit
/// code and its stdout.
fn task_failed_of(template: &str, extra: &[&str]) -> (i32, serde_json::Value, String) {
    let mut args = vec!["--output", "json"];
    args.extend_from_slice(extra);
    let (code, stdout, stderr) = run(template, &args);
    if !stdout.contains("\n{") {
        return (
            code,
            serde_json::Value::Null,
            format!("{stdout}\nstderr: {stderr}"),
        );
    }
    (
        code,
        step_entry(&stdout, "P")["task_failed"].clone(),
        stdout,
    )
}

#[test]
fn a_failed_task_is_found_by_its_position_not_its_values() {
    // The first Action fails. Tasks with equal values are still distinct
    // Tasks: the one the failed Action ran fails, the others do not (RFC
    // 0011's TaskFailed has one element per Task, aligned with TaskParam;
    // RFC 0012 §Chunked Steps: a failed chunk fails each of its Tasks). A
    // NONCONTIGUOUS chunk is a window of the list's consecutive values,
    // whose value shows a repeated one once.
    const T: bool = true;
    const F: bool = false;
    let chunked = |range: &str, chunks: &str| {
        format!("    - {{name: F, type: 'CHUNK[INT]', range: {range}, chunks: {{{chunks}}}}}\n")
    };
    let rows: Vec<(&str, String, Vec<bool>, &str)> = vec![
        (
            "unchunked [1, 1, 2]",
            "    - {name: I, type: INT, range: [1, 1, 2]}\n".to_string(),
            vec![T, F, F],
            "1 of its 3",
        ),
        (
            "NONCONTIGUOUS [1, 2, 1, 2] in chunks of 2",
            chunked(
                "[1, 2, 1, 2]",
                "defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS",
            ),
            vec![T, T, F, F],
            "2 of its 4",
        ),
        (
            "NONCONTIGUOUS [1, 1, 2, 2] in chunks of 2 (the chunk '1' covers two Tasks)",
            chunked(
                "[1, 1, 2, 2]",
                "defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS",
            ),
            vec![T, T, F, F],
            "2 of its 4",
        ),
        (
            "NONCONTIGUOUS [1, 1, 2, 2] in chunks of 1",
            chunked(
                "[1, 1, 2, 2]",
                "defaultTaskCount: 1, rangeConstraint: NONCONTIGUOUS",
            ),
            vec![T, F, F, F],
            "1 of its 4",
        ),
        (
            "CONTIGUOUS [1, 1, 2, 2] in chunks of 1",
            chunked(
                "[1, 1, 2, 2]",
                "defaultTaskCount: 1, rangeConstraint: CONTIGUOUS",
            ),
            vec![T, F, F, F],
            "1 of its 4",
        ),
        (
            "CONTIGUOUS [1, 2, 1, 2] in chunks of 2",
            chunked(
                "[1, 2, 1, 2]",
                "defaultTaskCount: 2, rangeConstraint: CONTIGUOUS",
            ),
            vec![T, T, F, F],
            "2 of its 4",
        ),
        (
            "adaptive NONCONTIGUOUS [1, 1, 2, 2, 3, 3] from chunks of 2",
            chunked(
                "[1, 1, 2, 2, 3, 3]",
                "defaultTaskCount: 2, targetRuntimeSeconds: 1, rangeConstraint: NONCONTIGUOUS",
            ),
            vec![T, T, F, F, F, F],
            "2 of its 6",
        ),
        (
            // Per-Task order is F's values, then J: the failed chunk ran
            // F's first two Tasks with J = 0.
            "NONCONTIGUOUS [1, 1, 2, 2] in chunks of 2 beside J",
            chunked(
                "[1, 1, 2, 2]",
                "defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS",
            ) + "    - {name: J, type: INT, range: '0-1'}\n",
            vec![T, F, T, F, F, F, F, F],
            "2 of its 8",
        ),
    ];
    let mut failures = Vec::new();
    for (name, defs, want, count) in rows {
        let dir = tempfile::tempdir().unwrap();
        let template = format!(
            "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n{defs}{}",
            python(&fail_first(dir.path()))
        );
        let (code, got, stdout) = task_failed_of(&template, &[]);
        let line =
            format!("Step 'P' succeeded with {count} tasks failed: its onFailure is CONTINUE");
        if code != 0 || got != serde_json::json!(want) || !lines(&stdout).contains(&line.as_str()) {
            failures.push(format!(
                "row '{name}': exit {code}, task_failed {got} (want {want:?}, '{line}')"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn tasks_given_that_are_every_task_flag_only_those_that_failed() {
    // With output variables, and every Task given with --tasks in any
    // order, the Tasks that succeeded are not flagged.
    let unchunked = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  outputVariables: [{{name: X, type: INT}}]\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-2}}]}}\n{}",
        python("import sys; i = {{Task.Param.I}}; print('openjd_output_var: X=%d' % i); sys.exit(3 if i == 1 else 0)")
    );
    let mut chunk_code = String::from(CHUNK_VALUES);
    chunk_code.push_str("[print('openjd_output_var: X[%d]=%d' % (v, v)) for v in vals]\nsys.exit(3 if 3 in vals else 0)\n");
    let chunked = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  outputVariables: [{{name: X, type: INT}}]\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: '1-4', chunks: {{defaultTaskCount: 2, rangeConstraint: CONTIGUOUS}}}}\n{}",
        python(&chunk_code)
    );
    for (template, tasks, want, count) in [
        (
            &unchunked,
            r#"[{"I": "0"}, {"I": "1"}, {"I": "2"}]"#,
            serde_json::json!([false, true, false]),
            "1 of its 3",
        ),
        (
            &unchunked,
            r#"[{"I": "2"}, {"I": "1"}, {"I": "0"}]"#,
            serde_json::json!([false, true, false]),
            "1 of its 3",
        ),
        (
            &chunked,
            r#"[{"F": "3-4"}, {"F": "1-2"}]"#,
            serde_json::json!([false, false, true, true]),
            "2 of its 4",
        ),
    ] {
        let (code, got, stdout) = task_failed_of(template, &["--step", "P", "--tasks", tasks]);
        assert_eq!(code, 0, "{tasks}: {stdout}");
        assert_eq!(got, want, "{tasks}: {stdout}");
        assert_lines_in_order(
            &stdout,
            &[&format!(
                "Step 'P' succeeded with {count} tasks failed: its onFailure is CONTINUE"
            )],
        );
    }
}

/// `[0, 0, 1, 1, ..., 511, 511]`: a `CHUNK[INT]` list of 1,024 values, each
/// twice.
fn doubled_values() -> String {
    (0..1024)
        .map(|v| (v / 2).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(target_os = "linux")]
#[test]
fn over_the_limit_a_repeated_chunk_list_counts_each_task() {
    // 1,024 values in one chunk, beside J with 200 values: 204,800 Tasks,
    // over the TaskFailed limit, so they are counted, not recorded. The
    // chunk covers 1,024 Tasks, though its value shows 512.
    let template = |failing: &str| {
        format!(
            "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: [{}], chunks: {{defaultTaskCount: 1024, rangeConstraint: NONCONTIGUOUS}}}}\n    - {{name: J, type: INT, range: '0-199'}}\n{}",
            doubled_values(),
            python(&format!("import sys; sys.exit(3 if {failing} else 0)"))
        )
    };
    let (code, stdout, stderr) =
        run_bounded(&template("{{Task.Param.J}} == 0"), &["--output", "json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Step 'P' succeeded with 1024 of its 204800 tasks failed: its onFailure is CONTINUE"],
    );
    assert_eq!(step_entry(&stdout, "P")["task_failed_omitted"], true);
    // Every Task succeeded: none is counted failed.
    let (code, stdout, stderr) = run_bounded(&template("False"), &["--output", "json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(!stdout.contains("tasks failed"), "{stdout}");
    let p = step_entry(&stdout, "P");
    assert_eq!(p["state"], "SUCCEEDED", "{p}");
    assert_eq!(p["task_failed_omitted"], true, "{p}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_job_environment_that_fails_to_enter_fails_every_task_over_the_limit() {
    // 10^6 Tasks, over the TaskFailed limit, none of which runs: each is
    // counted failed.
    let template = format!(
        "{HEADER}jobEnvironments:\n- name: J\n  script:\n    actions:\n      onEnter: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-999999}}]}}\n{}",
        python("print('P_RAN')")
    );
    let (code, stdout, stderr) = run_bounded(&template, &["--output", "json"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Step 'P' succeeded with 1000000 of its 1000000 tasks failed: its onFailure is CONTINUE"],
    );
    assert!(!stdout.contains("P_RAN"), "{stdout}");
    assert_eq!(step_entry(&stdout, "P")["task_failed_omitted"], true);
}

#[cfg(target_os = "linux")]
#[test]
fn task_failed_is_given_when_other_steps_lists_refuse_the_steps_own() {
    // A holds a TaskParam list of 5,000,000 INTs (40 MB). B's own TaskParam
    // lists, of 50,000 Tasks of two STRINGs about 750 characters long, are
    // about 77.6 MB, so with A's they are over the 100,000,000-byte limit
    // and not built; B's TaskFailed, 25.6 MB, fits with A's list, so C
    // reads both. Every Task of B fails when its Step Environment fails to
    // enter.
    let strings = |prefix: &str, n: usize| {
        (0..n)
            .map(|i| format!("{prefix}{i:04}{}", "x".repeat(740)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let template = format!(
        "{HEADER}steps:\n- name: A\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: 'CHUNK[INT]', range: '1-5000000', chunks: {{defaultTaskCount: 5000000, rangeConstraint: CONTIGUOUS}}}}]}}\n{}- name: B\n  dependencies: [{{dependsOn: A}}]\n  onFailure: CONTINUE\n  stepEnvironments:\n  - name: E\n    script:\n      actions:\n        onEnter: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\n  parameterSpace: {{taskParameterDefinitions: [{{name: S, type: STRING, range: [{}]}}, {{name: U, type: STRING, range: [{}]}}]}}\n{}- name: C\n  dependencies: [{{dependsOn: A}}, {{dependsOn: B}}]\n{}",
        python("print(1)"),
        strings("s", 50),
        strings("u", 1000),
        python("print(1)"),
        python("print('C {{len(Steps.A.TaskParam.I)}} {{any(Steps.B.TaskFailed)}}')")
    );
    let (code, stdout, stderr) = run_bounded(&template, &[]);
    assert_eq!(
        code,
        0,
        "stdout: {}\nstderr: {stderr}",
        &stdout[stdout.len().saturating_sub(2000)..]
    );
    assert_lines_in_order(
        &stdout,
        &[
            "Step 'B' succeeded with 50000 of its 50000 tasks failed: its onFailure is CONTINUE",
            "C 5000000 true",
        ],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_steps_record_of_its_tasks_is_dropped_when_it_finishes() {
    // 40 Steps of 190,000 Tasks each, within the TaskFailed limit, one
    // Action each: each Step's record of which of its Tasks succeeded is
    // dropped when it finishes, so the run fits 256 MiB of address space
    // (with two worker threads), where keeping them all would need about
    // 400 MB.
    let mut template = format!("{HEADER}steps:\n");
    for i in 0..40 {
        template.push_str(&format!(
            "- name: S{i}\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: F, type: 'CHUNK[INT]', range: '1-190000', chunks: {{defaultTaskCount: 190000, rangeConstraint: CONTIGUOUS}}}}]}}\n  script: {{actions: {{onRun: {{command: python, args: ['-c', 'print(1)']}}}}}}\n"
        ));
    }
    let (code, stdout, stderr) =
        run_bounded_by(&template, &[], 256 << 20, &[("TOKIO_WORKER_THREADS", "2")]);
    assert_eq!(
        code,
        0,
        "stdout: {}\nstderr: {stderr}",
        &stdout[stdout.len().saturating_sub(2000)..]
    );
    assert_lines_in_order(&stdout, &["Session ended successfully"]);
}

#[test]
fn each_copy_of_task_failed_a_step_environment_keeps_is_charged() {
    // P has N Tasks. C's Step Environment keeps its own copy of C's inputs,
    // so C holds two copies of Steps.P.TaskFailed, each charged 64 bytes and
    // TASK_FAILED_FLAG_BYTES (512) a flag: within the 100,000,000-byte limit
    // for 97,656 Tasks, over it for more.
    let template = |n: u64| {
        format!(
            "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: '0-{}', chunks: {{defaultTaskCount: 50000, rangeConstraint: CONTIGUOUS}}}}\n{}- name: C\n  dependencies: [{{dependsOn: P}}]\n  stepEnvironments:\n  - name: E\n    script: {{actions: {{onEnter: {{command: python, args: ['-c', {}]}}}}}}\n{}",
            n - 1,
            python("import sys; sys.exit(3 if '{{Task.Param.F}}'.startswith('0-') else 0)"),
            serde_json::to_string("print('E:' + str({{len(Steps.P.TaskFailed)}}))").unwrap(),
            python("print('N:' + str({{len(Steps.P.TaskFailed)}}))")
        )
    };
    let (code, stdout, stderr) = run(&template(97_656), &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(&stdout, &["E:97656", "N:97656"]);
    let (code, stdout, stderr) = run(&template(97_657), &[]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("'Steps.P.TaskFailed' cannot be read: Step 'C' has 1 Step Environment, which keeps its own copy of the Step's inputs, so its 2 copies of Steps.P.TaskFailed, a list of 97657 flags, need 100000896 bytes, more than the expression memory limit of 100000000 bytes; it is not built, and no expression can read it."),
        "{stderr}"
    );
    assert!(!stdout.contains("N:"), "{stdout}");
}

#[test]
fn a_repeated_value_of_another_parameter_is_its_own_task() {
    // F's chunks of [1, 1, 2] in twos are windows 1,1 and 2; J repeats 8,
    // so each window runs twice with the same values. The chunks holding 2
    // fail: the Tasks of F's third value, whatever J's position. Per-Task
    // order is F's positions then J's, or J's then F's with J * F.
    let code = format!("{CHUNK_VALUES}sys.exit(3 if 2 in vals else 0)\n");
    for (combination, want) in [
        (
            "",
            serde_json::json!([false, false, false, false, true, true]),
        ),
        (
            "    combination: 'J * F'\n",
            serde_json::json!([false, false, true, false, false, true]),
        ),
    ] {
        let template = format!(
            "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: [1, 1, 2], chunks: {{defaultTaskCount: 2, rangeConstraint: NONCONTIGUOUS}}}}\n    - {{name: J, type: INT, range: [8, 8]}}\n{combination}{}",
            python(&code)
        );
        let (code, got, stdout) = task_failed_of(&template, &[]);
        assert_eq!(code, 0, "{combination}: {stdout}");
        assert_eq!(got, want, "{combination}: {stdout}");
        assert_lines_in_order(
            &stdout,
            &["Step 'P' succeeded with 2 of its 6 tasks failed: its onFailure is CONTINUE"],
        );
    }
}

/// `n` chunks of `size` CONTIGUOUS values from 0, as `--tasks` JSON, the
/// first `repeat` given twice.
fn chunks_json(n: u64, size: u64, repeat: u64) -> String {
    let chunk = |i: u64| format!(r#"{{"F": "{}-{}"}}"#, i * size, (i + 1) * size - 1);
    let mut given: Vec<String> = (0..n).map(chunk).collect();
    given.extend((0..repeat).map(chunk));
    format!("[{}]", given.join(", "))
}

#[cfg(target_os = "linux")]
#[test]
fn tasks_given_over_the_limit_are_counted_once_each() {
    // 200,000 Tasks, over the TaskFailed limit, given as their 200 chunks
    // with --tasks: the chunk 0-999 fails, and the others succeed. Given
    // twice, a successful chunk counts once.
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: '0-199999', chunks: {{defaultTaskCount: 1000, rangeConstraint: CONTIGUOUS}}}}\n{}",
        python("import sys; sys.exit(3 if '{{Task.Param.F}}' == '0-999' else 0)")
    );
    for repeat in [0, 5] {
        let tasks = chunks_json(200, 1000, repeat);
        let (code, stdout, stderr) = run_bounded(
            &template,
            &["--step", "P", "--tasks", &tasks, "--output", "json"],
        );
        assert_eq!(code, 0, "repeat {repeat}: stderr: {stderr}");
        assert_lines_in_order(
            &stdout,
            &["Step 'P' succeeded with 1000 of its 200000 tasks failed: its onFailure is CONTINUE"],
        );
        assert_eq!(step_entry(&stdout, "P")["task_failed_omitted"], true);
    }
}

#[test]
fn the_copies_of_every_task_failed_list_are_charged_together() {
    // P and Q have 60,000 Tasks each; C reads both, and its one Step
    // Environment keeps a second copy of each: 61,440,128 bytes a list, so
    // Q's, charged after P's, is refused. With 40,000 Tasks each both fit.
    let template = |n: u64| {
        let producer = |name: &str| {
            format!(
                "- name: {name}\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: '0-{}', chunks: {{defaultTaskCount: 20000, rangeConstraint: CONTIGUOUS}}}}\n{}",
                n - 1,
                python("import sys; sys.exit(3 if '{{Task.Param.F}}'.startswith('0-') else 0)")
            )
        };
        format!(
            "{HEADER}steps:\n{}{}- name: C\n  dependencies: [{{dependsOn: P}}, {{dependsOn: Q}}]\n  stepEnvironments:\n  - name: E\n    script: {{actions: {{onEnter: {{command: python, args: ['-c', {}]}}}}}}\n{}",
            producer("P"),
            producer("Q"),
            serde_json::to_string("print('E')").unwrap(),
            python("print('N:' + str({{len(Steps.P.TaskFailed) + len(Steps.Q.TaskFailed)}}))")
        )
    };
    let (code, stdout, stderr) = run(&template(40_000), &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(&stdout, &["N:80000"]);
    let (code, stdout, stderr) = run(&template(60_000), &[]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("'Steps.Q.TaskFailed' cannot be read: Step 'C' has 1 Step Environment, which keeps its own copy of the Step's inputs, so its 2 copies of Steps.Q.TaskFailed, a list of 60000 flags, need 61440128 bytes, and with the 61440128 bytes of the copies of its other TaskFailed lists that is more than the expression memory limit of 100000000 bytes; it is not built, and no expression can read it."),
        "{stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_chunked_step_with_outputs_over_the_limit_places_them_when_all_succeed() {
    // 200,000 Tasks, over the TaskFailed limit, with an output each.
    let template = |failing: &str| {
        let mut code = String::from(CHUNK_VALUES);
        code.push_str("print('\\n'.join('openjd_output_var: X[%d]=1' % v for v in vals))\n");
        code.push_str(&format!("sys.exit(3 if {failing} else 0)\n"));
        format!(
            "{HEADER}jobOutputDefinitions:\n- {{name: N, type: INT, value: '{{{{len(Steps.P.Output.X)}}}}'}}\n- {{name: S, type: INT, value: '{{{{sum(Steps.P.Output.X)}}}}'}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n  outputVariables: [{{name: X, type: INT}}]\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: F, type: 'CHUNK[INT]', range: '0-199999', chunks: {{defaultTaskCount: 50000, rangeConstraint: CONTIGUOUS}}}}\n{}",
            python(&code)
        )
    };
    let (code, stdout, stderr) = run_bounded(&template("False"), &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_lines_in_order(&stdout, &["Job output N = 200000", "Job output S = 200000"]);
    // A failed chunk: the Step succeeds with its Tasks counted failed, and
    // its outputs are null, so the sum fails the job output.
    let (code, stdout, stderr) = run_bounded(&template("0 in vals"), &[]);
    assert_eq!(code, 1, "stderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &["Step 'P' succeeded with 50000 of its 200000 tasks failed: its onFailure is CONTINUE"],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn recording_which_tasks_succeeded_does_not_grow_with_parameter_values() {
    // 191,488 Tasks within the TaskFailed limit, beside ten STRING
    // parameters of two 1,000-character values each, in 1,024 Actions: the
    // record is one byte a Task, whatever the values, so the run fits 256
    // MiB of address space (with two worker threads).
    let mut defs = String::from(
        "    - {name: F, type: 'CHUNK[INT]', range: '1-187', chunks: {defaultTaskCount: 187, rangeConstraint: CONTIGUOUS}}\n",
    );
    for k in 0..10 {
        let long = "x".repeat(1000);
        defs.push_str(&format!(
            "    - {{name: S{k}, type: STRING, range: [a{long}, b{long}]}}\n"
        ));
    }
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  parameterSpace:\n    taskParameterDefinitions:\n{defs}  script: {{actions: {{onRun: {{command: python, args: ['-c', 'print(1)']}}}}}}\n"
    );
    let (code, stdout, stderr) = run_bounded_by(
        &template,
        &["--output", "json"],
        256 << 20,
        &[("TOKIO_WORKER_THREADS", "2")],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        step_entry(&stdout, "P")["task_failed"]
            .as_array()
            .map(Vec::len),
        Some(191_488)
    );
}

/// Python, after [`CHUNK_VALUES`], that reports `X[f]` for each value `f`
/// of the chunk as `occurrence * 1,000,000 + f`, where `occurrence` counts
/// the Actions that have covered `f` so far (state kept in `state`, a list
/// of `n` counts). Under J `[8, 8]` the Task at J's position `p` is the
/// `(p + 1)`th to cover its value, so a correct placement gives it
/// `(p + 1) * 1,000,000 + f`, however the chunks fall.
fn occurrence_outputs(state: &std::path::Path, n: u64) -> String {
    let state = serde_json::to_string(&state.to_string_lossy()).unwrap();
    format!(
        "import json, os\nst = {state}\ncounts = json.load(open(st)) if os.path.exists(st) else [0] * {n}\nlines = []\nfor v in vals:\n    counts[v] += 1\n    lines.append('openjd_output_var: X[%d]=%d' % (v, counts[v] * 1000000 + v))\njson.dump(counts, open(st, 'w'))\nprint('\\n'.join(lines))\n"
    )
}

#[cfg(target_os = "linux")]
#[test]
fn a_chunked_continue_steps_outputs_are_placed_by_position_over_and_under_the_limit() {
    // F 0-(n-1) beside J [8, 8]: 2n Tasks, whose J values repeat, so two
    // Tasks share each F value. Every Task succeeds. At n = 98,000 the
    // Step's 196,000 Tasks are over the TaskFailed limit (195,312); at
    // n = 500 they are within it. Each Task's X says which of the two
    // Tasks with its F value it is (`occurrence_outputs`), and the job
    // output reads X at the first and last Tasks of each J position.
    struct Row {
        name: &'static str,
        j_first: bool,
        combination: &'static str,
        chunks: &'static str,
    }
    let rows = [
        Row {
            name: "J then F, one chunk",
            j_first: true,
            combination: "",
            chunks: "{defaultTaskCount: 98000, rangeConstraint: CONTIGUOUS}",
        },
        Row {
            name: "J then F, NONCONTIGUOUS halves",
            j_first: true,
            combination: "",
            chunks: "{defaultTaskCount: 49000, rangeConstraint: NONCONTIGUOUS}",
        },
        Row {
            name: "F then J",
            j_first: false,
            combination: "",
            chunks: "{defaultTaskCount: 49000, rangeConstraint: CONTIGUOUS}",
        },
        Row {
            name: "J * F",
            j_first: true,
            combination: "    combination: 'J * F'\n",
            chunks: "{defaultTaskCount: 49000, rangeConstraint: NONCONTIGUOUS}",
        },
        Row {
            name: "adaptive",
            j_first: true,
            combination: "",
            chunks:
                "{defaultTaskCount: 20000, targetRuntimeSeconds: 1, rangeConstraint: CONTIGUOUS}",
        },
    ];
    let mut failures = Vec::new();
    for n in [98_000u64, 500] {
        for row in &rows {
            let dir = tempfile::tempdir().unwrap();
            let mut code = String::from(CHUNK_VALUES);
            code.push_str(&occurrence_outputs(&dir.path().join("counts.json"), n));
            // The per-Task index of the Task with J at position p and F = f.
            let at = |p: u64, f: u64| if row.j_first { p * n + f } else { f * 2 + p };
            let samples = [(0, 0), (0, n - 1), (1, 0), (1, n - 1)];
            let reads: Vec<String> = samples
                .iter()
                .map(|&(p, f)| format!("Steps.P.Output.X[{}]", at(p, f)))
                .collect();
            let want: Vec<String> = samples
                .iter()
                .map(|&(p, f)| ((p + 1) * 1_000_000 + f).to_string())
                .collect();
            let (first, second) = (
                format!(
                    "    - {{name: F, type: 'CHUNK[INT]', range: '0-{}', chunks: {}}}\n",
                    n - 1,
                    row.chunks
                ),
                "    - {name: J, type: INT, range: [8, 8]}\n".to_string(),
            );
            let defs = if row.j_first {
                second.clone() + &first
            } else {
                first + &second
            };
            let template = format!(
                "{HEADER}jobOutputDefinitions:\n- {{name: Ends, type: 'LIST[INT]', value: '{{{{[{}]}}}}'}}\nsteps:\n- name: P\n  onFailure: CONTINUE\n  outputVariables: [{{name: X, type: INT}}]\n  parameterSpace:\n    taskParameterDefinitions:\n{defs}{}{}",
                reads.join(", "),
                row.combination,
                python(&code)
            );
            let (code, stdout, stderr) = run_bounded(&template, &[]);
            let line = format!("Job output Ends = [{}]", want.join(", "));
            if code != 0 || !lines(&stdout).contains(&line.as_str()) {
                let got: Vec<&str> = lines(&stdout)
                    .into_iter()
                    .filter(|l| l.starts_with("Job output"))
                    .collect();
                failures.push(format!(
                    "n {n}, row '{}': exit {code}, want '{line}', got {got:?}\nstderr: {}",
                    row.name,
                    stderr.lines().take(3).collect::<Vec<_>>().join("\n")
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_chunk_beside_a_repeated_value_leaves_only_its_own_tasks_without_outputs() {
    // F 0-(n-1) in three chunks beside J [8, 8, 8]: J repeats, so three
    // Tasks share each F value. Only the middle chunk run with J at
    // position 0 fails. Placed by position, exactly that chunk's Tasks have
    // no outputs in the result; placed by value, a later Task with the
    // same values would take a failed Task's place. n = 66,000 is over the
    // TaskFailed limit (198,000 Tasks), n = 300 within it.
    for n in [66_000u64, 300] {
        let dir = tempfile::tempdir().unwrap();
        let third = n / 3;
        let mut code = String::from(CHUNK_VALUES);
        code.push_str(&occurrence_outputs(&dir.path().join("counts.json"), n));
        // The first Action to run the middle chunk is J's position 0.
        let marker = serde_json::to_string(&dir.path().join("mid").to_string_lossy()).unwrap();
        code.push_str(&format!(
            "import os\nm = {marker}\nmid = vals[0] == {third}\nfirst = mid and not os.path.exists(m)\nif mid: open(m, 'a').close()\nsys.exit(3 if first else 0)\n"
        ));
        let template = format!(
            "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  outputVariables: [{{name: X, type: INT}}]\n  parameterSpace:\n    taskParameterDefinitions:\n    - {{name: J, type: INT, range: [8, 8, 8]}}\n    - {{name: F, type: 'CHUNK[INT]', range: '0-{}', chunks: {{defaultTaskCount: {third}, rangeConstraint: CONTIGUOUS}}}}\n{}",
            n - 1,
            python(&code)
        );
        let (code, stdout, stderr) = run_bounded(&template, &["--output", "json"]);
        assert_eq!(code, 0, "n {n}: stderr: {stderr}");
        assert_lines_in_order(
            &stdout,
            &[&format!(
                "Step 'P' succeeded with {third} of its {} tasks failed: its onFailure is CONTINUE",
                3 * n
            )],
        );
        let outputs = step_entry(&stdout, "P")["outputs"].clone();
        let outputs = outputs
            .as_array()
            .unwrap_or_else(|| panic!("n {n}: {outputs}"));
        // Per-Task order is J's position, then F. A Task's X is its
        // occurrence (J's position + 1, since J's positions run in order)
        // times 1,000,000 plus F.
        let mut mismatches = Vec::new();
        for (i, entry) in outputs.iter().enumerate() {
            let (p, f) = (i as u64 / n, i as u64 % n);
            let failed = p == 0 && (third..2 * third).contains(&f);
            let want = if failed {
                serde_json::Value::Null
            } else {
                serde_json::json!({"X": (p + 1) * 1_000_000 + f})
            };
            if *entry != want && mismatches.len() < 5 {
                mismatches.push(format!("outputs[{i}] = {entry}, want {want}"));
            }
        }
        assert_eq!(outputs.len() as u64, 3 * n, "n {n}");
        assert!(mismatches.is_empty(), "n {n}: {}", mismatches.join("; "));
    }
}
