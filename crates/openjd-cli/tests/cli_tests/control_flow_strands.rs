// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW` loop strands (RFC 0013 §Strands) through `openjd run` and
//! `openjd summary`: the order the simulator runs strands in (every strand
//! with zero iterations first, then the others in parameter-space iteration
//! order, each to its end), how it names their body Step instances, what it
//! reports, and what a failed or blocked strand does to the rest. See
//! `specs/cli/run.md` § Loops, Strands.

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
#[track_caller]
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

fn has(stdout: &str, line: &str) -> bool {
    lines(stdout).contains(&line)
}

/// The JSON result after the log.
fn json(stdout: &str) -> serde_json::Value {
    let start = stdout.find("{\n").expect("JSON result");
    serde_json::from_str(&stdout[start..]).unwrap()
}

/// A loop `L` over `T` in `range` (a `while` loop whose strands each run
/// `T` iterations), whose body Step `W` prints `W_<T>_<N>` and reports
/// `X = 10 * T + N`, with an `APPEND` output of `X`; then `C`, which reads
/// the loop's lists, and a job output over them. `body` is more lines of
/// `W`.
fn strands(range: &str, body: &str) -> String {
    format!(
        r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Strands
jobOutputDefinitions:
- name: Total
  type: INT
  value: "{{{{sum([len(h) for h in Steps.L.Output.H])}}}}"
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {{name: T, type: INT, range: {range}}}
  loop:
    while: "Loop.Iteration < Loop.Param.T"
    maxIterations: 5
    steps:
    - name: W
      outputVariables: [{{name: X, type: INT}}]
{body}      script:
        actions:
          onRun:
            command: printf
            args: ["%s\\n%s\\n", "W_{{{{Loop.Param.T}}}}_{{{{Loop.Iteration}}}}", "openjd_output_var: X={{{{10 * Loop.Param.T + Loop.Iteration}}}}"]
  outputVariables:
  - {{name: H, type: "LIST[INT]", collect: APPEND, value: "{{{{Steps.W.Output.X}}}}"}}
- name: C
  dependencies: [{{dependsOn: L}}]
  script:
    actions:
      onRun:
        command: echo
        args: ["C_{{{{Steps.L.TaskParam.T}}}}_{{{{Steps.L.Output.H}}}}"]
"#
    )
}

/// Every strand with zero iterations ends first, whatever its place in the
/// space, then the other strands run one after another in parameter-space
/// order, each to its end; the instances are named by their strand, and the
/// loop's outputs are lists over the strands in parameter-space order.
#[test]
fn zero_iteration_strands_end_first_then_strands_run_in_order() {
    let job = write(&strands("[2, 0, 1]", ""));
    let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "Loop 'L' strand [T=0] ended after 0 iterations (the first while is false)",
            "Running loop 'L'",
            "Loop 'L' strand [T=2] iteration 0",
            "Running step 'L[T=2][0].W'",
            "W_2_0",
            "Loop 'L' strand [T=2] iteration 0 outputs: H = 20",
            "Loop 'L' strand [T=2] iteration 1",
            "Running step 'L[T=2][1].W'",
            "Loop 'L' strand [T=2] ended after 2 iterations (while is false)",
            "Loop 'L' strand [T=1] iteration 0",
            "Running step 'L[T=1][0].W'",
            "Loop 'L' strand [T=1] ended after 1 iteration (while is false)",
            "Loop 'L' succeeded after 3 iterations (3 strands)",
            "Loop 'L' outputs: H = [[20, 21], [], [10]]",
            "Job output Total = 3",
            "Running step 'C'",
            "C_[2, 0, 1]_[[20, 21], [], [10]]",
        ],
    );
}

/// `--output json` gives the loop its strand count, and each iteration and
/// each body Step instance its strand.
#[test]
fn json_output_names_each_instances_strand() {
    let job = write(&strands("[1, 2]", ""));
    let (code, stdout, stderr) =
        run_cli(&["run", job.path().to_str().unwrap(), "--output", "json"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let result = json(&stdout);
    let steps = result["steps"].as_array().unwrap();
    let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["L", "L[T=1][0].W", "L[T=2][0].W", "L[T=2][1].W", "C"]
    );
    assert_eq!(
        steps[0],
        serde_json::json!({
            "name": "L", "kind": "loop", "state": "SUCCEEDED", "max_iterations": 5,
            "strands": 2, "iterations": 3, "outputs": {"H": [[10], [20, 21]]},
            "iteration_values": [
                {"strand": "T=1", "strand_index": 0, "iteration": 0, "variables": {}, "outputs": {"H": 10}},
                {"strand": "T=2", "strand_index": 1, "iteration": 0, "variables": {}, "outputs": {"H": 20}},
                {"strand": "T=2", "strand_index": 1, "iteration": 1, "variables": {}, "outputs": {"H": 21}},
            ],
        })
    );
    assert_eq!(
        steps[3],
        serde_json::json!({
            "name": "L[T=2][1].W", "loop": "L", "strand": "T=2", "strand_index": 1, "iteration": 1,
            "state": "SUCCEEDED", "task_count": 1, "outputs": [{"X": 21}],
        })
    );
    assert_eq!(result["job_outputs"], serde_json::json!({"Total": 3}));
}

/// A failure in a strand fails the loop finally: the run stops, the later
/// strands do not start, and the loop's dependents never run.
#[test]
fn a_failed_strand_stops_the_run() {
    let template = strands("[1, 2, 1]", "").replace(
        "command: printf\n",
        "command: \"{{'false' if Loop.Param.T == 2 else 'printf'}}\"\n",
    );
    let job = write(&template);
    let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
    assert_ne!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "Running step 'L[T=1][0].W'",
            "Running step 'L[T=2][0].W'",
            "Loop 'L' failed: its body Step instance 'L[T=2][0].W' failed",
        ],
    );
    assert!(!has(&stdout, "Running step 'L[T=1][1].W'"), "{stdout}");
    assert!(!has(&stdout, "Running step 'C'"), "{stdout}");
    assert_eq!(
        lines(&stdout)
            .iter()
            .filter(|l| l.starts_with("Running step 'L[T=1]"))
            .count(),
        1,
        "{stdout}"
    );
}

/// With `--maximum-tasks`, a strand whose body Step instance did not run all
/// of its Tasks is blocked; the run goes on to the later strands, then
/// reports the loop blocked by that strand's instance, with its dependents
/// blocked behind it.
#[test]
fn a_blocked_strand_lets_the_later_strands_run() {
    let template = strands(
        "[2, 1, 3]",
        "      parameterSpace:\n        taskParameterDefinitions:\n        - {name: K, type: INT, range: \"{{range(Loop.Param.T)}}\"}\n",
    )
    .replace(
        "outputVariables: [{name: X, type: INT}]",
        "outputVariables: []",
    )
    .replace(
        ", \"openjd_output_var: X={{10 * Loop.Param.T + Loop.Iteration}}\"",
        ", \"\"",
    )
    .replace(
        "value: \"{{Steps.W.Output.X}}\"",
        "value: \"{{Loop.Iteration}}\"",
    )
    .replace("      outputVariables: []\n", "");
    let job = write(&template);
    let (code, stdout, stderr) =
        run_cli(&["run", job.path().to_str().unwrap(), "--maximum-tasks", "1"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    // Strands T=2 and T=3 block; T=1, between them, runs; the loop is
    // blocked for the first blocked strand's reason.
    assert_lines_in_order(
        &stdout,
        &[
            "Running step 'L[T=2][0].W'",
            "Loop 'L' strand [T=2] is blocked: its body Step instance 'L[T=2][0].W' did not run all of its Tasks, so iteration 0 never completes",
            "Running step 'L[T=1][0].W'",
            "Loop 'L' strand [T=1] ended after 1 iteration (while is false)",
            "Running step 'L[T=3][0].W'",
            "Loop 'L' strand [T=3] is blocked: its body Step instance 'L[T=3][0].W' did not run all of its Tasks, so iteration 0 never completes",
            "Loop 'L' is blocked: its body Step instance 'L[T=2][0].W' did not run all of its Tasks, so iteration 0 never completes",
        ],
    );
    assert!(!has(&stdout, "Running step 'C'"), "{stdout}");
}

/// `openjd summary` shows a loop's parameters and, once known, its strand
/// count.
#[test]
fn summary_shows_loop_parameters_and_strands() {
    let job = write(&strands("[1, 2, 3]", ""));
    let (code, stdout, stderr) = run_cli(&["summary", job.path().to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(
            "  Loop parameters (one strand per combination):\n    - T (INT)\n  Strands: 3\n"
        ),
        "{stdout}"
    );
    let (code, stdout, stderr) = run_cli(&[
        "summary",
        job.path().to_str().unwrap(),
        "--step",
        "L",
        "--output",
        "json",
    ]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let result: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        result["loop_parameters"],
        serde_json::json!([{"name": "T", "type": "INT"}])
    );
    assert_eq!(result["strands"], 3);
}

/// A loop whose space reads a dependency reports its strands once they are
/// known, and a consumer that reads its `TaskParam` binds from them.
#[test]
fn strands_from_a_dependency_are_reported_when_known() {
    let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Strands
steps:
- name: P
  outputVariables: [{name: Count, type: INT}]
  script:
    actions:
      onRun:
        command: echo
        args: ["openjd_output_var: Count=2"]
- name: L
  dependencies: [{dependsOn: P}]
  parameterSpace:
    taskParameterDefinitions:
    - {name: I, type: INT, range: "{{range(Steps.P.Output.Count)}}"}
  loop:
    until: "true"
    maxIterations: 5
    steps:
    - name: W
      script:
        actions:
          onRun:
            command: echo
            args: ["W_{{Loop.Param.I}}"]
- name: C
  dependencies: [{dependsOn: L}]
  parameterSpace:
    taskParameterDefinitions:
    - {name: K, type: INT, range: "{{Steps.L.TaskParam.I}}"}
  script:
    actions:
      onRun:
        command: echo
        args: ["C_{{Task.Param.K}}"]
"#;
    let job = write(template);
    let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "Loop 'L' is pending inputs:",
            "  Strands: determined at run time from Steps.P.Output.Count",
            "Running step 'P'",
            "Loop 'L': strands known (2 strands)",
            "Loop 'L' is ready",
            "Step 'C': Tasks known (2 tasks)",
            "Running step 'L[I=0][0].W'",
            "Running step 'L[I=1][0].W'",
            "Running step 'C'",
            "C_0",
            "C_1",
        ],
    );
}

/// `--step-inputs` gives a consumer a loop's outputs as lists over its
/// strands; its `TaskParam` comes from its parameterSpace when its strands
/// are known at Job creation, so a key for it is refused.
#[test]
fn step_inputs_give_a_strand_loops_outputs_as_lists_over_its_strands() {
    let job = write(&strands("[1, 2]", ""));
    let path = job.path().to_str().unwrap();
    let (code, stdout, stderr) = run_cli(&[
        "run",
        path,
        "--step",
        "C",
        "--step-inputs",
        r#"{"Steps.L.Output.H": [[7], [8, 9]]}"#,
    ]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(&stdout, &["Running step 'C'", "C_[1, 2]_[[7], [8, 9]]"]);
    let (code, _, stderr) = run_cli(&[
        "run",
        path,
        "--step",
        "C",
        "--step-inputs",
        r#"{"Steps.L.Output.H": [[7], [8, 9]], "Steps.L.TaskParam.T": [1, 2]}"#,
    ]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("--step-inputs: the strands of Loop 'L' are known at Job creation, so 'Steps.L.TaskParam.T' comes from its parameterSpace; remove it."),
        "{stderr}"
    );
    let (code, _, stderr) = run_cli(&[
        "run",
        path,
        "--step",
        "C",
        "--step-inputs",
        r#"{"Steps.L.Output.H": [7, 8]}"#,
    ]);
    assert_ne!(code, 0);
    assert!(stderr.contains("Steps.L.Output.H"), "{stderr}");
    let (code, _, stderr) = run_cli(&[
        "run",
        path,
        "--step",
        "C",
        "--step-inputs",
        r#"{"Steps.L.Output.H": [[7]]}"#,
    ]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("Steps.L.Output.H: the loop has 2 strands, but 1 value was given"),
        "{stderr}"
    );
}

/// What a loop bound at run time reports: `strands known` once, for a loop
/// with a `parameterSpace` only, and how many of its strands have zero
/// iterations, only when some do; a loop without a `parameterSpace` reports
/// neither, and its own zero-iteration line only when it has zero
/// iterations.
#[test]
fn a_loop_bound_at_run_time_reports_its_strands_once() {
    let template = |space: &str, range: &str| {
        format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Strands
steps:
- name: P
  outputVariables: [{{name: Count, type: INT}}]
  script:
    actions:
      onRun:
        command: echo
        args: ["openjd_output_var: Count=2"]
- name: Q
  dependencies: [{{dependsOn: P}}]
  outputVariables: [{{name: Count, type: INT}}]
  script:
    actions:
      onRun:
        command: echo
        args: ["openjd_output_var: Count=1"]
- name: L
  dependencies: [{{dependsOn: P}}, {{dependsOn: Q}}]
{space}  loop:
    variables:
    - {{name: V, type: INT, initial: "{{{{Steps.Q.Output.Count}}}}", next: "{{{{Loop.V}}}}"}}
    while: "Loop.Iteration < {range}"
    maxIterations: 5
    steps:
    - name: W
      script:
        actions:
          onRun:
            command: echo
            args: ["W"]
"#
        )
    };
    let count = |stdout: &str, line: &str| lines(stdout).iter().filter(|l| **l == line).count();
    let strands =
        "  parameterSpace:\n    taskParameterDefinitions:\n    - {name: I, type: INT, range: \"{{range(Steps.P.Output.Count)}}\"}\n";
    // One of two strands has zero iterations.
    let job = write(&template(strands, "Loop.Param.I"));
    let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        count(&stdout, "Loop 'L': strands known (2 strands)"),
        1,
        "{stdout}"
    );
    assert_lines_in_order(
        &stdout,
        &[
            "Loop 'L': strands known (2 strands)",
            "Loop 'L': the first while is false in 1 of its 2 strands, so it has 0 iterations",
            "Loop 'L' is ready",
        ],
    );
    assert!(
        !has(
            &stdout,
            "Loop 'L': the first while is false, so it has 0 iterations"
        ),
        "{stdout}"
    );
    // No strand has zero iterations.
    let job = write(&template(strands, "Loop.Param.I + 1"));
    let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        count(&stdout, "Loop 'L': strands known (2 strands)"),
        1,
        "{stdout}"
    );
    assert!(
        !lines(&stdout)
            .iter()
            .any(|l| l.starts_with("Loop 'L': the first while is false")),
        "{stdout}"
    );
    // Without a parameterSpace: no strands line, and the zero-iteration
    // line only when its first while is false.
    for (range, zero) in [("1", false), ("0", true)] {
        let job = write(&template("", range));
        let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            !lines(&stdout).iter().any(|l| l.contains("strands known")),
            "{stdout}"
        );
        assert_eq!(
            has(
                &stdout,
                "Loop 'L': the first while is false, so it has 0 iterations"
            ),
            zero,
            "{stdout}"
        );
        assert!(has(&stdout, "Loop 'L' is ready"), "{stdout}");
    }
}

/// The `--step-inputs` example for a loop with a parameterSpace is a list
/// over its strands, which the run then accepts.
#[test]
fn the_step_inputs_example_for_a_strand_loop_is_a_list_over_its_strands() {
    let job = write(&strands("[1, 2]", ""));
    let path = job.path().to_str().unwrap();
    let (code, _, stderr) = run_cli(&["run", path, "--step", "C"]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains(
            "Steps.L.Output.H (a list over the loop's strands, the whole LIST[INT] list per strand, 2 strands)"
        ),
        "{stderr}"
    );
    let example = stderr
        .lines()
        .find_map(|l| l.trim().strip_prefix("--step-inputs '"))
        .and_then(|l| l.strip_suffix('\''))
        .unwrap_or_else(|| panic!("no example in:\n{stderr}"));
    assert_eq!(example, r#"{"Steps.L.Output.H": [[], []]}"#);
    let (code, stdout, stderr) = run_cli(&["run", path, "--step", "C", "--step-inputs", example]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(&stdout, &["C_[1, 2]_[[], []]"]);
}

/// A loop whose strands come from `P`, and two consumers: `C` reads its
/// `TaskParam`, and `W`, a body Step, reads `Steps.P.Output.Y` only in
/// strand `X=2` (its `enableIf`).
fn pending_strands() -> String {
    r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Strands
steps:
- name: P
  outputVariables: [{name: N, type: INT}, {name: Y, type: INT}]
  script:
    actions:
      onRun:
        command: echo
        args: ["openjd_output_var: N=2", "openjd_output_var: Y=7"]
- name: Q
  outputVariables: [{name: N, type: INT}]
  script:
    actions:
      onRun:
        command: echo
        args: ["openjd_output_var: N=2"]
- name: L
  dependencies: [{dependsOn: P}, {dependsOn: Q}]
  parameterSpace:
    taskParameterDefinitions:
    - {name: X, type: INT, range: "{{[i + 1 for i in range(Steps.Q.Output.N)]}}"}
  loop:
    until: "true"
    maxIterations: 2
    steps:
    - name: W
      enableIf: "Loop.Param.X == 2"
      script:
        actions:
          onRun:
            command: echo
            args: ["W_{{Steps.P.Output.Y}}"]
- name: C
  dependencies: [{dependsOn: L}]
  parameterSpace:
    taskParameterDefinitions:
    - {name: K, type: INT, range: "{{Steps.L.TaskParam.X}}"}
  script:
    actions:
      onRun:
        command: echo
        args: ["C_{{Task.Param.K}}"]
"#
    .to_string()
}

/// What `--step` reports a strand loop's missing values as: a loop
/// parameter of a loop whose strands are not known, for its consumer; and,
/// for the loop itself, every strand's iteration 0 is probed, so a value
/// only one strand's body reads is listed before the Session starts.
#[test]
fn step_reports_what_a_strand_loop_and_its_consumer_read() {
    let job = write(&pending_strands());
    let path = job.path().to_str().unwrap();
    let (code, _, stderr) = run_cli(&["run", path, "--step", "C"]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("Steps.L.TaskParam.X (a loop parameter of Loop 'L', whose strands are known only once its parameterSpace is evaluated)"),
        "{stderr}"
    );
    // With Q given, L's strands are known; P's Y, read only by strand X=2's
    // W, is reported up front.
    let (code, stdout, stderr) = run_cli(&[
        "run",
        path,
        "--step",
        "L",
        "--step-inputs",
        r#"{"Steps.Q.Output.N": 2}"#,
    ]);
    assert_ne!(code, 0, "stdout: {stdout}");
    assert!(stderr.contains("Steps.P.Output.Y"), "{stderr}");
    assert!(!stdout.contains("Running step 'L["), "{stdout}");
}

/// `--tasks` and `--task-param` are refused for a strand loop, whose
/// combinations are strands, not Tasks; and `--step-inputs` names a
/// parameter the loop does not have, and the strand of a value it refuses.
#[test]
fn strand_loop_flag_and_step_inputs_messages() {
    let job = write(&strands("[1, 2]", ""));
    let path = job.path().to_str().unwrap();
    let (code, _, stderr) = run_cli(&["run", path, "--step", "L", "--task-param", "T=1"]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("Loop 'L' has no Tasks of its own: the combinations of its parameterSpace are strands, not Tasks; --task-param cannot be used."),
        "{stderr}"
    );
    let (code, _, stderr) = run_cli(&[
        "run",
        path,
        "--step",
        "C",
        "--step-inputs",
        r#"{"Steps.L.Output.H": [[1], []], "Steps.L.TaskParam.Nope": [1]}"#,
    ]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("--step-inputs: Loop 'L' has no loop parameter 'Nope'; remove 'Steps.L.TaskParam.Nope'."),
        "{stderr}"
    );
    let (code, _, stderr) = run_cli(&[
        "run",
        path,
        "--step",
        "C",
        "--step-inputs",
        r#"{"Steps.L.Output.H": [[1], 2]}"#,
    ]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("Steps.L.Output.H: an APPEND output must be given as a list (strand 1, the value at index 1)"),
        "{stderr}"
    );
}

/// A body Step instance whose group fails as its strand's iteration starts
/// is reported in `--output json` with its strand.
#[test]
fn json_output_names_the_strand_of_an_instance_that_failed_to_start() {
    let template = r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Strands
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {name: T, type: INT, range: [3, 2]}
  loop:
    until: "true"
    maxIterations: 2
    steps:
    - name: W
      parameterSpace:
        taskParameterDefinitions:
        - {name: K, type: INT, range: "{{[10 // (Loop.Param.T - 2)]}}"}
      script:
        actions:
          onRun:
            command: echo
            args: ["W"]
"#;
    let job = write(template);
    let (code, stdout, _) = run_cli(&["run", job.path().to_str().unwrap(), "--output", "json"]);
    assert_ne!(code, 0);
    let result = json(&stdout);
    let failed = result["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["state"] == "FAILED" && s["loop"] == "L")
        .unwrap_or_else(|| panic!("{stdout}"))
        .clone();
    assert_eq!(failed["name"], "L[T=2][0].W");
    assert_eq!(failed["strand"], "T=2");
    assert_eq!(failed["strand_index"], 1);
    assert_eq!(failed["iteration"], 0);
}

/// A Step `P` with `strands` Tasks and 15 Task parameters of 1,024
/// characters, and a strand loop over its `TaskParam` list, one strand per
/// Task of `P`, each with `iterations` iterations of a skipped body Step
/// (so no process runs in the loop). The loop's inputs hold `P`'s
/// `TaskParam` lists, a value per strand, while every strand runs.
fn long_strands(strands: u32, iterations: u32) -> String {
    let params: String = (0..15)
        .map(|k| {
            format!(
                "    - {{name: S{k}, type: STRING, range: [\"{k:02}{}\"]}}\n",
                "x".repeat(1022)
            )
        })
        .collect();
    format!(
        r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Long
steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {{name: I, type: INT, range: "1-{strands}"}}
{params}  script: {{actions: {{onRun: {{command: "true"}}}}}}
- name: L
  dependencies: [{{dependsOn: P}}]
  parameterSpace:
    taskParameterDefinitions:
    - {{name: I, type: INT, range: "{{{{Steps.P.TaskParam.I}}}}"}}
  loop:
    until: "Loop.Iteration >= {last}"
    maxIterations: {max}
    steps:
    - name: B
      enableIf: "false"
      script: {{actions: {{onRun: {{command: "true"}}}}}}
"#,
        last = iterations - 1,
        max = iterations + 1,
    )
}

/// The time from `Running loop 'L'` to `Loop 'L' succeeded` in a run's log,
/// from the lines' relative timestamps (`H:MM:SS.mmm`).
fn loop_span(stdout: &str) -> std::time::Duration {
    let at = |needle: &str| {
        let line = stdout
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?}:\n{stdout}"));
        let stamp = line.split('\t').next().unwrap();
        let (h, rest) = stamp.split_once(':').unwrap();
        let (m, sec) = rest.split_once(':').unwrap();
        let secs: f64 = sec.parse().unwrap();
        std::time::Duration::from_secs_f64(
            h.parse::<f64>().unwrap() * 3600.0 + m.parse::<f64>().unwrap() * 60.0 + secs,
        )
    };
    at("Loop 'L' succeeded") - at("Running loop 'L'")
}

/// The work of an iteration does not grow with the strand count: with
/// twice the strands the loop takes well under three times as long. It took
/// more when each iteration copied the loop's inputs, which here hold a
/// value per strand. Only the loop's span is timed, from the log, so the
/// Tasks of `P` (one process each) do not decide it, and the best of two
/// runs of each is compared, to keep a slow moment of the host from
/// deciding it.
#[test]
fn an_iterations_work_does_not_grow_with_the_strand_count() {
    let time = |strands: u32| {
        let job = write(&long_strands(strands, 3));
        (0..2)
            .map(|_| {
                let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
                assert_eq!(code, 0, "{stdout}\n{stderr}");
                loop_span(&stdout)
            })
            .min()
            .unwrap()
    };
    let (small, large) = (time(200), time(400));
    assert!(
        large < small * 3,
        "the loop took {small:?} with 200 strands and {large:?} with 400"
    );
}

/// A value only a later iteration of one strand reads, of a dependency
/// `--step-inputs` gave other outputs of, fails the loop there, and the
/// message names the iteration's strand.
#[test]
fn a_mid_run_missing_input_names_the_strand() {
    let job = write(
        r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Strands
steps:
- name: A
  outputVariables: [{name: X, type: INT}, {name: Y, type: INT}]
  script:
    actions:
      onRun:
        command: echo
        args: ["openjd_output_var: X=1", "openjd_output_var: Y=2"]
- name: L
  dependencies: [{dependsOn: A}]
  parameterSpace:
    taskParameterDefinitions:
    - {name: T, type: INT, range: [1, 2]}
  loop:
    until: "Loop.Iteration >= 1"
    maxIterations: 3
    steps:
    - name: B
      script:
        actions:
          onRun:
            command: echo
            args: ["B_{{Steps.A.Output.X}}"]
    - name: C
      enableIf: "Loop.Param.T == 2 and Loop.Iteration == 1"
      script:
        actions:
          onRun:
            command: echo
            args: ["C_{{Steps.A.Output.Y}}"]
"#,
    );
    let (code, stdout, stderr) = run_cli(&[
        "run",
        job.path().to_str().unwrap(),
        "--step",
        "L",
        "--step-inputs",
        r#"{"Steps.A.Output.X": 1}"#,
    ]);
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    let all = format!("{stdout}\n{stderr}");
    assert!(
        all.contains("Loop 'L' reads, in iteration 1 of strand [T=2], Steps.* values that --step-inputs does not give (the first ones it found):"),
        "{all}"
    );
}

/// Zero-iteration strands end before `Running loop 'L'`, which is printed
/// only when a strand has iterations to run.
#[test]
fn zero_iteration_strands_end_before_the_loop_runs() {
    let template = |range: &str| {
        format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Z
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {{name: T, type: INT, range: {range}}}
  loop:
    variables: [{{name: V, type: INT, initial: "{{{{Loop.Param.T}}}}", next: "{{{{Loop.V - 1}}}}"}}]
    while: "Loop.V > 0"
    maxIterations: 3
    steps:
    - name: W
      script: {{actions: {{onRun: {{command: "true"}}}}}}
"#
        )
    };
    let loop_lines = |range: &str| {
        let job = write(&template(range));
        let (code, stdout, stderr) = run_cli(&["run", job.path().to_str().unwrap()]);
        assert_eq!(code, 0, "{stdout}\n{stderr}");
        lines(&stdout)
            .into_iter()
            .filter(|l| l.contains("loop 'L'") || l.starts_with("Loop 'L'"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let ended = "Loop 'L' strand [T=0] ended after 0 iterations (the first while is false)";
    assert_eq!(
        loop_lines("[0, 1]"),
        [
            ended,
            "Running loop 'L'",
            "Loop 'L' strand [T=1] iteration 0: V = 1",
            "Loop 'L' strand [T=1] ended after 1 iteration (while is false)",
            "Loop 'L' succeeded after 1 iteration (2 strands)",
        ]
    );
    assert_eq!(
        loop_lines("[0]"),
        [ended, "Loop 'L' succeeded after 0 iterations (1 strand)"]
    );
}

/// At the CLI's 16 GiB `max_loop_memory_bytes`, 1,818 strands each hold
/// RFC 0013 §Limits item 4's 1 MiB floor, and 1,819 are refused when the
/// Job is created.
#[test]
fn the_cli_caps_strands_at_the_loop_memory_floor() {
    let template = |strands: u32| {
        format!(
            r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Cap
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {{name: T, type: INT, range: "1-{strands}"}}
  loop:
    until: "true"
    maxIterations: 1
    steps:
    - name: W
      script: {{actions: {{onRun: {{command: "true"}}}}}}
  outputVariables: [{{name: O, type: INT, collect: LAST, value: "1"}}]
"#
        )
    };
    let fits = write(&template(1818));
    let (code, stdout, stderr) = run_cli(&["summary", fits.path().to_str().unwrap()]);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    let over = write(&template(1819));
    let (code, stdout, stderr) = run_cli(&["summary", over.path().to_str().unwrap()]);
    assert_ne!(code, 0);
    assert!(
        format!("{stdout}{stderr}").contains("Loop 'L' has 1819 strands, over this implementation's limit on strands: for every strand to hold RFC 0013 §Limits item 4's 1 MiB of loop values, at most 1818 fit its loop memory limit of 17179869184 bytes, which the caller's max_loop_memory_bytes sets (RFC 0013 §Limits item 6)."),
        "{stdout}\n{stderr}"
    );
}

/// A loop `L` after `P`, whose strands come from `P`'s `R`, `[1, 2, 3]`, with
/// `fields` under `loop:` and a body Step `W` that runs `w`; a Step `M` after
/// it whose range is the loop's `TaskParam`; and job outputs `Strands`,
/// which reads only the loop's `TaskParam`, `Last`, which reads its output,
/// and `FromM`, which reads `M`'s `TaskParam`.
fn after_producer(fields: &str, w: &str) -> String {
    format!(
        r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Kept
jobOutputDefinitions:
- {{name: Strands, type: "LIST[INT]", value: "{{{{Steps.L.TaskParam.T}}}}"}}
- {{name: Last, type: "LIST[INT]", value: "{{{{Steps.L.Output.O}}}}"}}
- {{name: FromM, type: "LIST[INT]", value: "{{{{Steps.M.TaskParam.U}}}}"}}
steps:
- name: P
  outputVariables: [{{name: R, type: "LIST[INT]"}}]
  script: {{actions: {{onRun: {{command: echo, args: ["openjd_output_var: R=[1, 2, 3]"]}}}}}}
- name: L
  dependencies: [{{dependsOn: P}}]
  parameterSpace:
    taskParameterDefinitions:
    - {{name: T, type: INT, range: "{{{{Steps.P.Output.R}}}}"}}
  loop:
{fields}    until: "true"
    maxIterations: 1
    steps:
    - name: W
      script: {{actions: {{onRun: {{command: python, args: [-c, "{w}"]}}}}}}
  outputVariables: [{{name: O, type: INT, collect: LAST, value: "{{{{Loop.Iteration}}}}"}}]
- name: M
  dependencies: [{{dependsOn: L}}]
  parameterSpace:
    taskParameterDefinitions:
    - {{name: U, type: INT, range: "{{{{Steps.L.TaskParam.T}}}}"}}
  script: {{actions: {{onRun: {{command: "true"}}}}}}
"#
    )
}

/// RFC 0013 §Loop binding: a start group that fails for one strand, right
/// after strand enumeration once `P` succeeds, keeps the strands known, so
/// the job output that reads only the loop's `TaskParam` is evaluated, and
/// the one that reads its output is not (RFC 0011 §Job outputs, item 4).
#[test]
fn a_start_group_failure_keeps_the_strands_known_for_job_outputs() {
    let job = write(&after_producer(
        "    variables: [{name: V, type: INT, initial: \"{{fail('bad T') if Loop.Param.T == 2 else Loop.Param.T}}\", next: \"{{Loop.V}}\"}]\n",
        "pass",
    ));
    let (code, stdout, stderr) =
        run_cli(&["run", job.path().to_str().unwrap(), "--output", "json"]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stderr.trim_end(),
        "ERROR: Loop 'L' failed in its start group:\n\
         Model validation error: 1 validation error for JobTemplate\n\
         steps[1] -> loop -> variables[0] -> initial:\n\
         \tLoop variable 'V', in strand [T=2]: bad T\n  \
         fail('bad T') if Loop.Param.T == 2 else Loop.Param.T\n  \
         ^~~~~~~~~~~~~"
    );
    assert_lines_in_order(
        &stdout,
        &[
            "Output R = [1, 2, 3]",
            "Loop 'L': strands known (3 strands)",
            "Loop 'L' failed in its start group",
            "Step 'M': Tasks known (3 tasks)",
            "Job output Strands = [1, 2, 3]",
            "Job output FromM = [1, 2, 3]",
            "Step 'M' is blocked: its dependency 'L' failed",
            "Job output Last was not evaluated: it waits on Loop 'L', which failed",
        ],
    );
    // The facts it gained come before the error that failed it.
    let (_, merged) = run_cli_merged(&["run", job.path().to_str().unwrap()]);
    assert_lines_in_order(
        &merged,
        &[
            "Loop 'L': strands known (3 strands)",
            "ERROR: Loop 'L' failed in its start group:",
        ],
    );
    // Only the facts it gained in the failing call are printed: its
    // enablement was known at Job creation.
    assert!(
        !has(&stdout, "Loop 'L': enabled (enableIf is true)"),
        "{stdout}"
    );
    let result = json(&stdout);
    assert_eq!(
        result["job_outputs"],
        serde_json::json!({"Strands": [1, 2, 3], "FromM": [1, 2, 3]})
    );
    assert_eq!(
        result["job_outputs_not_evaluated"],
        serde_json::json!([{"name": "Last", "waits_on": ["Loop 'L', which failed"]}])
    );
    let l = &result["steps"][1];
    assert_eq!(l["name"], "L");
    assert_eq!(l["state"], "FAILED");
    assert_eq!(l["strands"], 3);
}

/// RFC 0013 §Failure, Recovery: a loop failed by a body Task, a failure a
/// scheduler could recover, has known strands, so the job output that reads
/// only its `TaskParam` is evaluated and the one that reads its output is
/// not.
#[test]
fn a_loop_failed_by_a_body_task_keeps_its_task_param_job_output() {
    let job = write(&after_producer(
        "",
        "raise SystemExit({{Loop.Param.T}} == 2)",
    ));
    let (code, stdout, stderr) =
        run_cli(&["run", job.path().to_str().unwrap(), "--output", "json"]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_lines_in_order(
        &stdout,
        &[
            "Loop 'L': strands known (3 strands)",
            "Job output Strands = [1, 2, 3]",
            "Job output FromM = [1, 2, 3]",
            "Loop 'L' failed: its body Step instance 'L[T=2][0].W' failed",
            "Job output Last was not evaluated: it waits on Loop 'L', which failed",
        ],
    );
    let result = json(&stdout);
    assert_eq!(
        result["job_outputs"],
        serde_json::json!({"Strands": [1, 2, 3], "FromM": [1, 2, 3]})
    );
    assert_eq!(
        result["job_outputs_not_evaluated"],
        serde_json::json!([{"name": "Last", "waits_on": ["Loop 'L', which failed"]}])
    );
}
