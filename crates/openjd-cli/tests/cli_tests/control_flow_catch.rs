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
        stderr.contains("ERROR: Step 'C': Failed to resolve argument: 'Steps.P.TaskFailed' cannot be read: Step 'P' has 100000000000 Tasks, so its Steps.P.TaskFailed list needs 100000000064 bytes, more than the expression memory limit of 100000000 bytes; it is not built, and no expression can read it."),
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
    let job = write(template);
    let mut args = vec!["run", job.path().to_str().unwrap()];
    args.extend_from_slice(extra);
    let inner = cli_command(&args);
    let mut cmd = std::process::Command::new("timeout");
    cmd.args(["-k", "10", "120"])
        .arg("prlimit")
        .arg(format!("--as={}", 4u64 << 30))
        .arg(inner.get_program())
        .args(inner.get_args());
    for (key, value) in inner.get_envs() {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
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
    // Just under and at the limit on TaskFailed (64 + one byte per Task of
    // the expression memory limit, 100,000,000 bytes, so at most 99,999,936
    // Tasks), with the first or the last chunk of 10^7 Tasks failing: the
    // flags are built, from the successful chunks alone, and a job output
    // reads them. (Chunks of a CONTIGUOUS range are balanced, so the first
    // and last are found by their bounds.)
    let mut rows = rows;
    for (name, range, failing, ends, line) in [
        (
            "9*10^7 Tasks, first chunk fails",
            "0-89999999",
            "'.startswith('0-')",
            "[true, false]",
            "of its 90000000 tasks failed: its onFailure is CONTINUE",
        ),
        (
            "9*10^7 Tasks, last chunk fails",
            "0-89999999",
            "'.endswith('-89999999')",
            "[false, true]",
            "of its 90000000 tasks failed: its onFailure is CONTINUE",
        ),
        (
            "99,999,936 Tasks, first chunk fails",
            "0-99999935",
            "'.startswith('0-')",
            "[true, false]",
            "of its 99999936 tasks failed: its onFailure is CONTINUE",
        ),
        (
            "99,999,936 Tasks, last chunk fails",
            "0-99999935",
            "'.endswith('-99999935')",
            "[false, true]",
            "of its 99999936 tasks failed: its onFailure is CONTINUE",
        ),
    ] {
        let code = format!("import sys; sys.exit(3 if '{{{{Task.Param.F}}}}{failing} else 0)");
        let at_limit = range == "0-99999935";
        rows.push(Row {
            name: Box::leak(name.to_string().into_boxed_str()),
            template: job(&continue_step(
                "P",
                &space(range, Some(("10000000", "CONTIGUOUS"))),
                "",
                &code,
            ))
            .replace(
                "steps:\n",
                "jobOutputDefinitions:\n- {name: Ends, type: 'LIST[BOOL]', value: '{{[Steps.P.TaskFailed[0], Steps.P.TaskFailed[-1]]}}'}\nsteps:\n",
            ),
            extra: &["--output", "json"],
            // At the limit the list is built, and so fits nothing more: an
            // expression that reads it is over EXPR's memory limit, which
            // is not the refusal a list over the limit gets.
            code: if at_limit { 1 } else { 0 },
            lines: if at_limit {
                vec![
                    line,
                    "Expression memory usage (100000064 bytes) exceeded limit (100000000 bytes)",
                ]
            } else {
                vec![line, Box::leak(format!("Job output Ends = {ends}").into_boxed_str())]
            },
        });
    }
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
                stderr.lines().take(5).collect::<Vec<_>>().join("\n")
            ));
            continue;
        }
        if row.extra.contains(&"json") {
            let result = json_result(&stdout);
            for entry in result["steps"].as_array().unwrap() {
                if entry["state"] == "SUCCEEDED"
                    && entry.get("incomplete").is_none()
                    && entry["kind"] != "loop"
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
    // P's 4,000,000 flags are within the expression memory limit, but at a
    // JSON value each, 128 MB, over the 100,000,000-byte history budget; Q's
    // two flags come later and are omitted too.
    let template = format!(
        "{HEADER}steps:\n- name: P\n  onFailure: CONTINUE\n  stepEnvironments:\n  - name: S\n    script:\n      actions:\n        onEnter: {{command: python, args: ['-c', 'import sys; sys.exit(1)']}}\n  parameterSpace: {{taskParameterDefinitions: [{{name: I, type: INT, range: 0-3999999}}]}}\n{}- name: Q\n  dependencies: [{{dependsOn: P}}]\n  onFailure: CONTINUE\n  parameterSpace: {{taskParameterDefinitions: [{{name: J, type: INT, range: 0-1}}]}}\n{}",
        python("print('P')"),
        python("import sys; sys.exit(3 if {{Task.Param.J}} == 1 else 0)")
    );
    let (code, stdout, stderr) = run_bounded(&template, &["--output", "json"]);
    assert_eq!(
        code,
        0,
        "stdout: {}\nstderr: {stderr}",
        &stdout[..stdout.len().min(2000)]
    );
    for name in ["P", "Q"] {
        let entry = step_entry(&stdout, name);
        assert_eq!(entry["task_failed_omitted"], true, "{name}: {entry}");
        assert!(entry.get("task_failed").is_none(), "{name}: {entry}");
    }
    // Without P, Q keeps its flags.
    let q_alone = template.replacen("range: 0-3999999", "range: 0-0", 1);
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
