// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! RFC 0011's null-discard warning (§Modifications to the Expression
//! Language, §Validation item 7; Template Schemas §7.4): template validation
//! warns for every `{{ }}` expression in a position where the Expression
//! Language discards a `null` silently (interpolated into text, a list item,
//! an optional field) whose static type includes `nulltype` and that reads,
//! directly or through a `let` binding, a `Steps.*` value of a Step with an
//! `enableIf` or a `LAST` output of a loop with `while`.
//!
//! Each test asserts the complete list of warnings, path and message.

use openjd_model::template::parse::decode_job_template_with_warnings;
use openjd_model::CallerLimits;

const SUPPORTED: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "CONTROL_FLOW",
    "TASK_CHUNKING",
    "FEATURE_BUNDLE_1",
];

/// The warnings of a template that must be valid, each as `path: message`.
fn warnings(template: &str) -> Vec<String> {
    warnings_with(template, &CallerLimits::default())
}

/// [`warnings`] with the caller limits `limits`.
fn warnings_with(template: &str, limits: &CallerLimits) -> Vec<String> {
    let value: serde_json::Value = serde_saphyr::from_str(template).unwrap();
    match decode_job_template_with_warnings(value, Some(SUPPORTED), limits) {
        Ok((_, warnings)) => warnings.iter().map(ToString::to_string).collect(),
        Err(e) => panic!("expected the template to be valid, got:\n{e}\n\n{template}"),
    }
}

/// The message for expression `expr`, reading `reads` (`Steps.P.Output.X`,
/// or `Steps.P.Output.X through let binding 'x'`), in a position whose
/// `null` does `consequence`. The BOOL output of these tests is
/// `Steps.P.Output.B`, whose message suggests a comparison instead of an
/// `or` default.
fn msg(expr: &str, reads: &str, consequence: &str) -> String {
    let sym = reads.split(' ').next().unwrap();
    let suggestion = if sym == "Steps.P.Output.B" {
        format!(
            "Handle the null with a comparison, such as '{sym} == true' or '{sym} != false', \
             or a conditional expression whose branches cannot be null."
        )
    } else {
        format!(
            "Handle the null with an 'or' default, such as '{sym} or <default>', or a \
             conditional expression whose branches cannot be null."
        )
    };
    format!(
        "Expression '{expr}' can be null and reads {reads}, which can be null; here a null \
         {consequence}. {suggestion}"
    )
}

const TEXT: &str = "becomes the empty string";
const ITEM: &str = "drops the list item";
const OMIT: &str = "omits the field";

/// A template whose Step `P` has an `enableIf`, with INT output `X`,
/// STRING output `S`, and BOOL output `B`, and whose Step `C` depends on
/// it. `{c}` is the rest of Step `C` after its `dependencies`, indented
/// for a key of the Step.
fn conditional_producer(c: &str) -> String {
    format!(
        r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, FEATURE_BUNDLE_1, TASK_CHUNKING, ENV_PARAMS, CONTROL_FLOW]
name: J
parameterDefinitions:
  - {{name: Run, type: BOOL, default: true}}
steps:
  - name: P
    enableIf: "Param.Run"
    outputVariables:
      - {{name: X, type: INT}}
      - {{name: S, type: STRING}}
      - {{name: B, type: BOOL}}
    script:
      actions:
        onRun: {{command: echo}}
  - name: C
    dependencies: [{{dependsOn: P}}]
{c}
"#
    )
}

/// `conditional_producer` with Step `C` running `echo` with `args`, each
/// written as given (a YAML flow item).
fn args(items: &[&str]) -> String {
    let list = items
        .iter()
        .map(|a| format!("            - {a}"))
        .collect::<Vec<_>>()
        .join("\n");
    conditional_producer(&format!(
        r#"    script:
      actions:
        onRun:
          command: echo
          args:
{list}"#
    ))
}

const ARGS: &str = "steps[1] -> script -> actions -> onRun -> args";

// ── The three positions ────────────────────────────────────────────

#[test]
fn interpolation_with_text_around_it() {
    assert_eq!(
        warnings(&args(&[r#""--size {{Steps.P.Output.X}}""#])),
        [format!(
            "{ARGS}[0]: {}",
            msg("Steps.P.Output.X", "Steps.P.Output.X", TEXT)
        )]
    );
}

#[test]
fn each_expression_of_a_format_string_with_several_is_checked() {
    assert_eq!(
        warnings(&args(&[
            r#""{{Param.Run}}{{Steps.P.Output.X}}{{Steps.P.Output.S}}{{Param.Run}}""#
        ])),
        [
            format!(
                "{ARGS}[0]: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", TEXT)
            ),
            format!(
                "{ARGS}[0]: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", TEXT)
            ),
        ]
    );
}

#[test]
fn an_expression_after_one_that_handles_its_null_is_checked() {
    assert_eq!(
        warnings(&args(&[
            r#""{{Steps.P.Output.X or 0}}-{{Steps.P.Output.S}}""#
        ])),
        [format!(
            "{ARGS}[0]: {}",
            msg("Steps.P.Output.S", "Steps.P.Output.S", TEXT)
        )]
    );
}

#[test]
fn a_property_of_a_let_binding() {
    let t = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
parameterDefinitions:
  - {name: Run, type: BOOL, default: true}
steps:
  - name: P
    enableIf: "Param.Run"
    outputVariables:
      - {name: D, type: PATH}
    script:
      actions:
        onRun: {command: echo}
  - name: C
    dependencies: [{dependsOn: P}]
    script:
      let: ["d = Steps.P.Output.D"]
      actions:
        onRun:
          command: echo
          args: ["{{d.name if Param.Run else null}}"]
"#;
    assert_eq!(
        warnings(t),
        [format!(
            "{ARGS}[0]: {}",
            msg(
                "d.name if Param.Run else null",
                "Steps.P.Output.D through let binding 'd'",
                ITEM
            )
        )]
    );
}

#[test]
fn a_whole_field_list_item() {
    assert_eq!(
        warnings(&args(&[r#""{{Steps.P.Output.S}}""#])),
        [format!(
            "{ARGS}[0]: {}",
            msg("Steps.P.Output.S", "Steps.P.Output.S", ITEM)
        )]
    );
}

#[test]
fn a_whole_field_optional_field() {
    let t = conditional_producer(
        r#"    script:
      actions:
        onRun:
          command: echo
          timeout: "{{Steps.P.Output.X}}"
          cancelation:
            mode: NOTIFY_THEN_TERMINATE
            notifyPeriodInSeconds: "{{Steps.P.Output.X}}""#,
    );
    let action = "steps[1] -> script -> actions -> onRun";
    assert_eq!(
        warnings(&t),
        [
            format!(
                "{action} -> timeout: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", OMIT)
            ),
            format!(
                "{action} -> cancelation: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", OMIT)
            ),
        ]
    );
}

#[test]
fn a_whole_field_cancelation_mode() {
    let t = conditional_producer(
        r#"    script:
      actions:
        onRun:
          command: echo
          cancelation:
            mode: "{{Steps.P.Output.S}}""#,
    );
    assert_eq!(
        warnings(&t),
        [format!(
            "steps[1] -> script -> actions -> onRun -> cancelation: {}",
            msg("Steps.P.Output.S", "Steps.P.Output.S", OMIT)
        )]
    );
}

#[test]
fn host_requirements_amount_bounds_and_attribute_values() {
    let t = conditional_producer(
        r#"    hostRequirements:
      amounts:
        - name: amount.worker.gpu
          min: "{{Steps.P.Output.X}}"
      attributes:
        - name: attr.worker.os.family
          anyOf: ["{{Steps.P.Output.S}}"]
        - name: attr.custom2
          allOf: ["{{Steps.P.Output.S}}"]
        - name: attr.custom
          anyOf: "{{ [Steps.P.Output.S] if Steps.P.Output.B else Steps.P.Output.B }}"
    script:
      actions:
        onRun: {command: echo}"#,
    );
    let hr = "steps[1] -> hostRequirements";
    assert_eq!(
        warnings(&t),
        [
            format!(
                "{hr} -> amounts[0] -> min: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", OMIT)
            ),
            format!(
                "{hr} -> attributes[0] -> anyOf[0]: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", ITEM)
            ),
            format!(
                "{hr} -> attributes[1] -> allOf[0]: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", ITEM)
            ),
            format!(
                "{hr} -> attributes[2] -> anyOf: {}",
                msg(
                    "[Steps.P.Output.S] if Steps.P.Output.B else Steps.P.Output.B",
                    "Steps.P.Output.B",
                    OMIT
                )
            ),
        ]
    );
}

#[test]
fn task_parameter_range_elements_and_chunks() {
    let t = conditional_producer(
        r#"    parameterSpace:
      taskParameterDefinitions:
        - name: S
          type: STRING
          range: ["{{Steps.P.Output.S}}", "a{{Steps.P.Output.S}}"]
        - name: I
          type: INT
          range: ["{{Steps.P.Output.X}}"]
        - name: F
          type: CHUNK[INT]
          range: "1-10"
          chunks:
            defaultTaskCount: 2
            targetRuntimeSeconds: "{{Steps.P.Output.X}}"
            rangeConstraint: CONTIGUOUS
        - {name: G, type: FLOAT, range: ["{{Steps.P.Output.X}}"]}
        - {name: H, type: PATH, range: ["{{Steps.P.Output.S}}"]}
    script:
      actions:
        onRun: {command: echo}"#,
    );
    let tpd = "steps[1] -> parameterSpace -> taskParameterDefinitions";
    assert_eq!(
        warnings(&t),
        [
            format!(
                "{tpd}[0] -> range[0]: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", ITEM)
            ),
            format!(
                "{tpd}[0] -> range[1]: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", TEXT)
            ),
            format!(
                "{tpd}[1] -> range[0]: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", ITEM)
            ),
            format!(
                "{tpd}[2] -> chunks -> targetRuntimeSeconds: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", OMIT)
            ),
            format!(
                "{tpd}[3] -> range[0]: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", ITEM)
            ),
            format!(
                "{tpd}[4] -> range[0]: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", ITEM)
            ),
        ]
    );
}

#[test]
fn a_whole_field_range_expression_with_text_around_it() {
    let t = conditional_producer(
        r#"    parameterSpace:
      taskParameterDefinitions:
        - name: S
          type: STRING
          range: "{{ [Steps.P.Output.S] if Steps.P.Output.B else null }}"
        - name: T
          type: STRING
          range: "a{{Steps.P.Output.S}}"
        - name: I
          type: INT
          range: "{{ [Steps.P.Output.X] if Steps.P.Output.B else null }}"
    script:
      actions:
        onRun: {command: echo}"#,
    );
    // The first is a whole-field expression whose type includes
    // `nulltype`, but its `null` is an error, not discarded.
    assert_eq!(
        warnings(&t),
        [format!(
            "steps[1] -> parameterSpace -> taskParameterDefinitions[1] -> range: {}",
            msg("Steps.P.Output.S", "Steps.P.Output.S", TEXT)
        )]
    );
}

/// `command` and embedded-file `data` are required, but they resolve with
/// no target type as one string, so a whole-field `null` becomes the empty
/// string there, with or without the caller's length caps.
#[test]
fn whole_field_command_and_embedded_file_data() {
    let t = conditional_producer(
        r#"    stepEnvironments:
      - name: E
        script:
          embeddedFiles:
            - {name: G, type: TEXT, data: "{{Steps.P.Output.S}}"}
          actions:
            onEnter:
              command: "{{Steps.P.Output.S}}"
    script:
      embeddedFiles:
        - {name: F, type: TEXT, data: "{{Steps.P.Output.S}}"}
      actions:
        onRun:
          command: "{{Steps.P.Output.S}}""#,
    );
    let w = msg("Steps.P.Output.S", "Steps.P.Output.S", TEXT);
    let expected = [
        format!("steps[1] -> script -> actions -> onRun -> command: {w}"),
        format!("steps[1] -> script -> embeddedFiles[0] -> data: {w}"),
        format!("steps[1] -> stepEnvironments[0] -> script -> actions -> onEnter -> command: {w}"),
        format!("steps[1] -> stepEnvironments[0] -> script -> embeddedFiles[0] -> data: {w}"),
    ];
    assert_eq!(warnings(&t), expected);
    let capped = CallerLimits {
        max_resolved_arg_len: Some(1000),
        max_resolved_data_len: Some(1000),
        ..CallerLimits::default()
    };
    assert_eq!(warnings_with(&t, &capped), expected);
}

#[test]
fn command_embedded_file_data_and_environment_variables_with_text() {
    let t = conditional_producer(
        r#"    stepEnvironments:
      - name: E
        variables:
          V: "v{{Steps.P.Output.X}}"
    script:
      embeddedFiles:
        - name: F
          type: TEXT
          data: "d{{Steps.P.Output.X}}"
      actions:
        onRun:
          command: "echo{{Steps.P.Output.S}}""#,
    );
    assert_eq!(
        warnings(&t),
        [
            format!(
                "steps[1] -> script -> actions -> onRun -> command: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", TEXT)
            ),
            format!(
                "steps[1] -> script -> embeddedFiles[0] -> data: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", TEXT)
            ),
            format!(
                "steps[1] -> stepEnvironments[0] -> variables -> V: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", TEXT)
            ),
        ]
    );
}

/// A SimpleAction's warnings are re-rooted onto the field written, and
/// keep the order in which they were found, after those found before.
#[test]
fn simple_action_sugar_reports_at_the_field_written() {
    let t = conditional_producer(
        r#"    hostRequirements:
      amounts:
        - {name: amount.worker.gpu, min: "{{Steps.P.Output.X}}"}
    bash:
      script: "echo {{Steps.P.Output.X}} {{Steps.P.Output.S}}"
      args: ["{{Steps.P.Output.S}}"]"#,
    );
    assert_eq!(
        warnings(&t),
        [
            format!(
                "steps[1] -> hostRequirements -> amounts[0] -> min: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", OMIT)
            ),
            format!(
                "steps[1] -> bash -> args[0]: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", ITEM)
            ),
            format!(
                "steps[1] -> bash -> script: {}",
                msg("Steps.P.Output.X", "Steps.P.Output.X", TEXT)
            ),
            format!(
                "steps[1] -> bash -> script: {}",
                msg("Steps.P.Output.S", "Steps.P.Output.S", TEXT)
            ),
        ]
    );
}

// ── Through `let` bindings ─────────────────────────────────────────

#[test]
fn through_step_script_and_chained_let_bindings() {
    let t = conditional_producer(
        r#"    let: ["size = Steps.P.Output.X", "label = 'n' if Param.Run else 'y'"]
    script:
      let: ["s2 = size", "name = Steps.P.Output.S", "name2 = name"]
      actions:
        onRun:
          command: echo
          args: ["{{size}}", "x{{s2}}", "{{name}}", "{{label}}", "{{name2}}"]"#,
    );
    assert_eq!(
        warnings(&t),
        [
            format!(
                "{ARGS}[0]: {}",
                msg("size", "Steps.P.Output.X through let binding 'size'", ITEM)
            ),
            format!(
                "{ARGS}[1]: {}",
                msg("s2", "Steps.P.Output.X through let binding 's2'", TEXT)
            ),
            format!(
                "{ARGS}[2]: {}",
                msg("name", "Steps.P.Output.S through let binding 'name'", ITEM)
            ),
            format!(
                "{ARGS}[4]: {}",
                msg(
                    "name2",
                    "Steps.P.Output.S through let binding 'name2'",
                    ITEM
                )
            ),
        ]
    );
}

#[test]
fn through_a_step_let_binding_in_host_requirements_and_ranges() {
    let t = conditional_producer(
        r#"    let: ["gpus = Steps.P.Output.X"]
    hostRequirements:
      amounts:
        - {name: amount.worker.gpu, min: "{{gpus}}"}
    parameterSpace:
      taskParameterDefinitions:
        - {name: I, type: INT, range: ["{{gpus}}"]}
    script:
      actions:
        onRun: {command: echo}"#,
    );
    let via = "Steps.P.Output.X through let binding 'gpus'";
    assert_eq!(
        warnings(&t),
        [
            format!(
                "steps[1] -> hostRequirements -> amounts[0] -> min: {}",
                msg("gpus", via, OMIT)
            ),
            format!(
                "steps[1] -> parameterSpace -> taskParameterDefinitions[0] -> range[0]: {}",
                msg("gpus", via, ITEM)
            ),
        ]
    );
}

#[test]
fn through_a_step_environment_script_let_binding() {
    let t = conditional_producer(
        r#"    let: ["size = Steps.P.Output.X"]
    stepEnvironments:
      - name: E
        script:
          let: ["twice = size"]
          actions:
            onEnter:
              command: echo
              args: ["{{twice}}", "{{size}}"]
    script:
      actions:
        onRun: {command: echo}"#,
    );
    let on_enter = "steps[1] -> stepEnvironments[0] -> script -> actions -> onEnter -> args";
    assert_eq!(
        warnings(&t),
        [
            format!(
                "{on_enter}[0]: {}",
                msg(
                    "twice",
                    "Steps.P.Output.X through let binding 'twice'",
                    ITEM
                )
            ),
            format!(
                "{on_enter}[1]: {}",
                msg("size", "Steps.P.Output.X through let binding 'size'", ITEM)
            ),
        ]
    );
}

#[test]
fn a_let_binding_whose_expression_contains_an_equals_sign() {
    // The name ends at the first `=`.
    let t = conditional_producer(
        r#"    let: ["y = Steps.P.Output.X if Steps.P.Output.X == 1 else null"]
    script:
      actions:
        onRun:
          command: echo
          args: ["{{y}}"]"#,
    );
    assert_eq!(
        warnings(&t),
        [format!(
            "{ARGS}[0]: {}",
            msg("y", "Steps.P.Output.X through let binding 'y'", ITEM)
        )]
    );
}

#[test]
fn a_let_binding_that_handles_the_null_draws_no_warning() {
    let t = conditional_producer(
        r#"    let: ["size = Steps.P.Output.X or 0"]
    script:
      actions:
        onRun:
          command: echo
          args: ["{{size}}", "x{{size}}"]"#,
    );
    assert_eq!(warnings(&t), Vec::<String>::new());
}

// ── Which `Steps.*` values ─────────────────────────────────────────

#[test]
fn task_param_and_raw_output_of_a_conditional_step() {
    let t = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
parameterDefinitions:
  - {name: Run, type: BOOL, default: true}
steps:
  - name: P
    enableIf: "Param.Run"
    parameterSpace:
      taskParameterDefinitions:
        - {name: F, type: INT, range: "1-3"}
    outputVariables:
      - {name: D, type: PATH}
    script:
      actions:
        onRun: {command: echo}
  - name: C
    dependencies: [{dependsOn: P}]
    script:
      actions:
        onRun:
          command: echo
          args: ["f={{Steps.P.TaskParam.F}}", "d={{Steps.P.RawOutput.D}}"]
"#;
    assert_eq!(
        warnings(t),
        [
            format!(
                "{ARGS}[0]: {}",
                msg("Steps.P.TaskParam.F", "Steps.P.TaskParam.F", TEXT)
            ),
            format!(
                "{ARGS}[1]: {}",
                msg("Steps.P.RawOutput.D", "Steps.P.RawOutput.D", TEXT)
            ),
        ]
    );
}

/// A template with loop `L` (`{cond}` is its `while` or `until`, and
/// `{enable}` an optional `enableIf` line) with outputs `Last` (`LAST`) and
/// `All` (`APPEND`), and Step `C` depending on it, whose `args` are
/// `{args}`.
fn loop_template(enable: &str, cond: &str, args: &str) -> String {
    format!(
        r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
parameterDefinitions:
  - {{name: Run, type: BOOL, default: true}}
steps:
  - name: L
{enable}
    loop:
      {cond}
      maxIterations: 3
      steps:
        - name: W
          outputVariables:
            - {{name: V, type: INT}}
          script:
            actions:
              onRun: {{command: echo}}
    outputVariables:
      - {{name: Last, type: INT, collect: LAST, value: "{{{{Steps.W.Output.V}}}}"}}
      - {{name: All, type: "LIST[INT]", collect: APPEND, value: "{{{{Steps.W.Output.V}}}}"}}
  - name: C
    dependencies: [{{dependsOn: L}}]
    script:
      actions:
        onRun:
          command: echo
          args: {args}
"#
    )
}

#[test]
fn a_last_output_of_a_while_loop() {
    let t = loop_template(
        "",
        r#"while: "Loop.Iteration < 2""#,
        r#"["n={{Steps.L.Output.Last}}", "a={{Steps.L.Output.All}}"]"#,
    );
    assert_eq!(
        warnings(&t),
        [format!(
            "{ARGS}[0]: {}",
            msg("Steps.L.Output.Last", "Steps.L.Output.Last", TEXT)
        )]
    );
}

#[test]
fn an_until_loops_outputs_draw_no_warning() {
    let t = loop_template(
        "",
        r#"until: "Loop.Iteration >= 2""#,
        r#"["n={{Steps.L.Output.Last}}", "a={{Steps.L.Output.All}}"]"#,
    );
    assert_eq!(warnings(&t), Vec::<String>::new());
}

#[test]
fn both_outputs_of_a_loop_with_enable_if() {
    let t = loop_template(
        r#"    enableIf: "Param.Run""#,
        r#"until: "Loop.Iteration >= 2""#,
        r#"["n={{Steps.L.Output.Last}}", "a={{Steps.L.Output.All}}"]"#,
    );
    assert_eq!(
        warnings(&t),
        [
            format!(
                "{ARGS}[0]: {}",
                msg("Steps.L.Output.Last", "Steps.L.Output.Last", TEXT)
            ),
            format!(
                "{ARGS}[1]: {}",
                msg("Steps.L.Output.All", "Steps.L.Output.All", TEXT)
            ),
        ]
    );
}

#[test]
fn inside_a_loop_a_conditional_body_step_and_the_loop_fields() {
    let t = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
parameterDefinitions:
  - {name: Run, type: BOOL, default: true}
steps:
  - name: L
    loop:
      variables:
        - {name: Tag, type: STRING, initial: "a", next: "n{{Steps.A.Output.S}}"}
      until: "Loop.Iteration >= 2"
      maxIterations: 3
      steps:
        - name: A
          enableIf: "Param.Run"
          outputVariables:
            - {name: S, type: STRING}
          script:
            actions:
              onRun: {command: echo}
        - name: B
          dependencies: [{dependsOn: A}]
          script:
            actions:
              onRun:
                command: echo
                args: ["{{Steps.A.Output.S}}"]
    outputVariables:
      - {name: Out, type: STRING, collect: LAST, value: "o{{Steps.A.Output.S}}"}
"#;
    assert_eq!(
        warnings(t),
        [
            format!(
                "steps[0] -> loop -> steps[1] -> script -> actions -> onRun -> args[0]: {}",
                msg("Steps.A.Output.S", "Steps.A.Output.S", ITEM)
            ),
            format!(
                "steps[0] -> loop -> variables[0] -> next: {}",
                msg("Steps.A.Output.S", "Steps.A.Output.S", TEXT)
            ),
            format!(
                "steps[0] -> outputVariables[0] -> value: {}",
                msg("Steps.A.Output.S", "Steps.A.Output.S", TEXT)
            ),
        ]
    );
}

#[test]
fn a_job_output_with_text_around_the_expression() {
    let t = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
parameterDefinitions:
  - {name: Run, type: BOOL, default: true}
steps:
  - name: P
    enableIf: "Param.Run"
    outputVariables:
      - {name: X, type: INT}
    script:
      actions:
        onRun: {command: echo}
jobOutputDefinitions:
  - {name: Text, type: STRING, value: "x={{Steps.P.Output.X}}"}
  - {name: Whole, type: INT, value: "{{Steps.P.Output.X}}"}
"#;
    // A whole-field job output's `null` is the output's value: no warning.
    assert_eq!(
        warnings(t),
        [format!(
            "jobOutputDefinitions[0] -> value: {}",
            msg("Steps.P.Output.X", "Steps.P.Output.X", TEXT)
        )]
    );
}

#[test]
fn a_repeated_expression_in_one_field_warns_once() {
    // One warning per distinct path and message (see validation.md).
    assert_eq!(
        warnings(&args(&[r#""{{Steps.P.Output.X}}-{{Steps.P.Output.X}}""#])),
        [format!(
            "{ARGS}[0]: {}",
            msg("Steps.P.Output.X", "Steps.P.Output.X", TEXT)
        )]
    );
}

#[test]
fn of_several_values_the_first_in_name_order_is_named() {
    // `accessed_symbols` is a set, so check that the choice does not
    // depend on its order.
    let t = args(&[r#""{{Steps.P.Output.S if Steps.P.Output.B else null}}""#]);
    for _ in 0..20 {
        assert_eq!(
            warnings(&t),
            [format!(
                "{ARGS}[0]: {}",
                msg(
                    "Steps.P.Output.S if Steps.P.Output.B else null",
                    "Steps.P.Output.B",
                    ITEM
                )
            )]
        );
    }
}

/// An `or` default would turn a real `false` into the default, so for a
/// BOOL value the message suggests a comparison, which keeps it.
#[test]
fn a_bool_value_is_told_to_use_a_comparison() {
    let t = conditional_producer(
        r#"    let: ["b = Steps.P.Output.B"]
    script:
      actions:
        onRun:
          command: echo
          args: ["--flag={{Steps.P.Output.B}}", "{{b}}", "{{Steps.P.Output.B == true}}"]"#,
    );
    let suggestion = "Handle the null with a comparison, such as 'Steps.P.Output.B == true' or \
        'Steps.P.Output.B != false', or a conditional expression whose branches cannot be null.";
    assert_eq!(
        warnings(&t),
        [
            format!(
                "{ARGS}[0]: Expression 'Steps.P.Output.B' can be null and reads \
                 Steps.P.Output.B, which can be null; here a null becomes the empty string. \
                 {suggestion}"
            ),
            format!(
                "{ARGS}[1]: Expression 'b' can be null and reads Steps.P.Output.B through let \
                 binding 'b', which can be null; here a null drops the list item. {suggestion}"
            ),
        ]
    );
}

#[test]
fn a_direct_read_is_named_before_a_let_binding() {
    let t = conditional_producer(
        r#"    let: ["size = Steps.P.Output.S"]
    script:
      actions:
        onRun:
          command: echo
          args: ["{{size if Param.Run else Steps.P.Output.X}}"]"#,
    );
    assert_eq!(
        warnings(&t),
        [format!(
            "{ARGS}[0]: {}",
            msg(
                "size if Param.Run else Steps.P.Output.X",
                "Steps.P.Output.X",
                ITEM
            )
        )]
    );
}

#[test]
fn through_a_let_binding_whose_own_type_has_no_nulltype() {
    // The rule is on what the expression references, directly or through
    // a binding, and the expression's own type: `v` is an `int`, but the
    // expression reads `Steps.P.Output.X` through it and can be null.
    let t = conditional_producer(
        r#"    let: ["v = Steps.P.Output.X or 0"]
    script:
      actions:
        onRun:
          command: echo
          args: ["{{v if Param.Run else null}}", "{{v}}"]"#,
    );
    assert_eq!(
        warnings(&t),
        [format!(
            "{ARGS}[0]: {}",
            msg(
                "v if Param.Run else null",
                "Steps.P.Output.X through let binding 'v'",
                ITEM
            )
        )]
    );
}

#[test]
fn required_whole_fields_draw_no_warning() {
    // A whole-field expression in a required field: its `null` is an
    // error, not discarded.
    let t = conditional_producer(
        r#"    hostRequirements:
      amounts:
        - {name: "{{Steps.P.Output.S}}", min: 1}
    parameterSpace:
      taskParameterDefinitions:
        - name: F
          type: CHUNK[INT]
          range: "1-10"
          chunks:
            defaultTaskCount: "{{Steps.P.Output.X}}"
            rangeConstraint: CONTIGUOUS
    stepEnvironments:
      - name: E
        variables:
          V: "{{Steps.P.Output.S}}"
    script:
      actions:
        onRun: {command: echo}"#,
    );
    assert_eq!(warnings(&t), Vec::<String>::new());
}

// ── No warning ─────────────────────────────────────────────────────

#[test]
fn an_expression_whose_type_has_no_nulltype_draws_no_warning() {
    assert_eq!(
        warnings(&args(&[
            r#""{{Steps.P.Output.X or 0}}""#,
            r#""--size {{Steps.P.Output.X or 0}}""#,
            r#""{{'frames only' if Steps.P.Output.X == null else string(Steps.P.Output.X)}}""#,
            r#""n={{Steps.P.Output.X == null}}""#,
            r#""{{Steps.P.Output.X or fail('no X')}}""#,
        ])),
        Vec::<String>::new()
    );
}

#[test]
fn a_conditional_expression_that_keeps_the_null_branch_type_warns() {
    // EXPR does not narrow a type by a comparison, so the true branch keeps
    // the type `int?`, and so does the whole expression, although its
    // `null` can never reach the field.
    assert_eq!(
        warnings(&args(&[
            r#""{{Steps.P.Output.X if Steps.P.Output.X != null else fail('no X')}}""#
        ])),
        [format!(
            "{ARGS}[0]: {}",
            msg(
                "Steps.P.Output.X if Steps.P.Output.X != null else fail('no X')",
                "Steps.P.Output.X",
                ITEM
            )
        )]
    );
}

#[test]
fn a_producer_without_enable_if_draws_no_warning() {
    let t = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
  - name: P
    outputVariables:
      - {name: X, type: INT}
    script:
      actions:
        onRun: {command: echo}
  - name: C
    dependencies: [{dependsOn: P}]
    script:
      actions:
        onRun:
          command: echo
          args: ["--size {{Steps.P.Output.X}}", "{{Steps.P.Output.X}}"]
"#;
    assert_eq!(warnings(t), Vec::<String>::new());
}

#[test]
fn a_nullable_expression_that_reads_no_steps_value_draws_no_warning() {
    // `null` itself, and a `Param.*` value: not a `Steps.*` value.
    assert_eq!(
        warnings(&args(&[
            r#""a{{null}}""#,
            r#""{{null if Param.Run else 'x'}}""#
        ])),
        Vec::<String>::new()
    );
}

#[test]
fn expression_fields_and_required_whole_fields_draw_no_warning() {
    // `enableIf` and a loop's `while` interpolate nothing, and their `bool`
    // target makes a `null` an error. A whole-field loop `next` is a
    // required value, whose `null` is an error too.
    let t = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
parameterDefinitions:
  - {name: Run, type: BOOL, default: true}
steps:
  - name: P
    enableIf: "Param.Run"
    outputVariables:
      - {name: B, type: BOOL}
      - {name: X, type: INT}
    script:
      actions:
        onRun: {command: echo}
  - name: C
    dependencies: [{dependsOn: P}]
    enableIf: "Steps.P.Output.B"
    script:
      actions:
        onRun: {command: echo}
  - name: L
    dependencies: [{dependsOn: P}]
    loop:
      variables:
        - {name: Count, type: INT, initial: "{{Steps.P.Output.X}}", next: "{{Loop.Count + 1}}"}
      while: "Steps.P.Output.B"
      maxIterations: 3
      steps:
        - name: W
          script:
            actions:
              onRun: {command: echo}
"#;
    assert_eq!(warnings(t), Vec::<String>::new());
}

#[test]
fn a_template_without_control_flow_has_no_warnings() {
    let t = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR]
name: J
steps:
  - name: S
    script:
      actions:
        onRun:
          command: echo
          args: ["a{{null}}"]
"#;
    assert_eq!(warnings(t), Vec::<String>::new());
}

/// The error for `args` that read `Steps.Q.Output.X`, which names no Step.
const INVALID_ERROR: &str = "Model validation error: 1 validation error for JobTemplate\n\
    steps[1] -> script -> actions -> onRun -> args[1]:\n\t\
    'Steps.Q.Output.X': there is no Step named 'Q'.";

#[test]
fn an_invalid_template_reports_its_errors_not_its_warnings() {
    let value: serde_json::Value = serde_saphyr::from_str(&args(&[
        r#""--size {{Steps.P.Output.X}}""#,
        r#""{{Steps.Q.Output.X}}""#,
    ]))
    .unwrap();
    let err = decode_job_template_with_warnings(value, Some(SUPPORTED), &CallerLimits::default())
        .expect_err("expected a validation error");
    assert_eq!(err.to_string(), INVALID_ERROR);
}

#[test]
fn decode_job_template_accepts_a_template_with_warnings() {
    let value: serde_json::Value =
        serde_saphyr::from_str(&args(&[r#""--size {{Steps.P.Output.X}}""#])).unwrap();
    let jt = openjd_model::decode_job_template(value, Some(SUPPORTED), &CallerLimits::default())
        .expect("valid");
    assert_eq!(jt.steps.len(), 2);
}
