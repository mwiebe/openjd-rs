// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW` Step Environments through `openjd run`: a Step
//! Environment's `variables`, `onEnter` and `onExit` see the `Steps.*` and
//! `Loop.*` values its Step is bound with after Job creation. Job creation
//! writes a Step Environment's own `resolved_symtab` with the values known
//! then, and binding writes the later ones into the Step's, so `run` enters a
//! `CONTROL_FLOW` Step Environment with the Step's symbol table. See
//! `specs/cli/run.md` § Environments.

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

/// `P` reports an `INT` output, and a `PATH` one when `path` is given (its
/// value, printed on the worker); `C`'s Step Environment reads them in its
/// `variables` and its `onEnter`/`onExit`, and `L`'s body Step `B`'s Step
/// Environment reads `Loop.Iteration` and `Steps.P.Output.N`. None of these
/// values is known at Job creation.
fn template(path: Option<&str>) -> String {
    let (output, print, var, enter, task) = match path {
        Some(p) => (
            "\n  - {name: D, type: PATH}",
            format!("; print('openjd_output_var: D=\\\"{p}\\\"')"),
            "\n      CF_D: \"{{Steps.P.Output.D}}\"",
            " ENTER_D={{Steps.P.Output.D}}",
            " + ' TASK_D=' + os.environ['CF_D']",
        ),
        None => ("", String::new(), "", "", ""),
    };
    format!(
        r#"specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: StepEnvInputs
steps:
- name: P
  outputVariables:
  - {{name: N, type: INT}}{output}
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "print('openjd_output_var: N=21'){print}"]
- name: C
  dependencies: [{{dependsOn: P}}]
  stepEnvironments:
  - name: CEnv
    variables:
      CF_N: "{{{{Steps.P.Output.N}}}}"{var}
    script:
      actions:
        onEnter:
          command: python
          args: ["-c", "print('ENTER_N={{{{Steps.P.Output.N * 2}}}}{enter}')"]
        onExit:
          command: python
          args: ["-c", "print('EXIT_N={{{{Steps.P.Output.N + 1}}}}')"]
  script:
    actions:
      onRun:
        command: python
        args: ["-c", "import os; print('TASK_N=' + os.environ['CF_N']{task})"]
- name: L
  dependencies: [{{dependsOn: P}}]
  loop:
    while: "Loop.Iteration < 2"
    maxIterations: 3
    steps:
    - name: B
      stepEnvironments:
      - name: BEnv
        variables:
          CF_I: "i{{{{Loop.Iteration}}}}n{{{{Steps.P.Output.N}}}}"
      script:
        actions:
          onRun:
            command: python
            args: ["-c", "import os; print('BODY=' + os.environ['CF_I'])"]
"#
    )
}

/// Run `template` with `args`, and assert that it succeeds and prints each
/// of `expected` as a log line.
#[track_caller]
fn assert_runs_and_prints(template: &str, args: &[&str], expected: &[&str]) {
    let file = write(template);
    let mut all = vec!["run", file.path().to_str().unwrap()];
    all.extend_from_slice(args);
    let (code, stdout, stderr) = run_cli(&all);
    assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    let lines = lines(&stdout);
    for line in expected {
        assert!(
            lines.contains(line),
            "expected line {line:?} in:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

#[test]
fn a_step_environment_reads_the_steps_and_loop_values_its_step_is_bound_with() {
    assert_runs_and_prints(
        &template(None),
        &[],
        &[
            "ENTER_N=42",
            "TASK_N=21",
            "EXIT_N=22",
            "BODY=i0n21",
            "BODY=i1n21",
        ],
    );
}

/// A path-typed `Steps.*` value is mapped forward in a Step Environment as
/// for the Step's Tasks: the Step's `path_inputs` go with its symbol table.
/// `P` reports a worker path, which maps back to `/src/data`, and `C` maps it
/// forward again. The rules are POSIX, so this runs on a POSIX host.
#[cfg(unix)]
#[test]
fn a_step_environment_maps_a_path_typed_steps_value_forward() {
    let rules = write(
        r#"{"version": "pathmapping-1.0", "path_mapping_rules": [
            {"source_path_format": "POSIX", "source_path": "/src", "destination_path": "/mnt/dst"}
        ]}"#,
    );
    let rules_arg = format!("file://{}", rules.path().display());
    assert_runs_and_prints(
        &template(Some("/mnt/dst/data")),
        &["--path-mapping-rules", &rules_arg],
        &[
            "ENTER_N=42 ENTER_D=/mnt/dst/data",
            "TASK_N=21 TASK_D=/mnt/dst/data",
            "EXIT_N=22",
        ],
    );
}
