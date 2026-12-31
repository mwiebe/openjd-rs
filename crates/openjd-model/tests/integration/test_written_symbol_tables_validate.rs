// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The symbol tables job creation writes pass
//! `SerializedSymbolTable::validate`, and are already in the canonical form a
//! loaded symbol table serializes back to: each Step's and each
//! Environment's `resolved_symtab`, and the symbol table each Step enters an
//! Environment with parameters with
//! (`EnvironmentParameterValues::environment_symbol_table`). So a service
//! that stores a created job's symbol tables for workers can check them with
//! `validate` and store them as they are, with no value to rewrite. The
//! tests run over a template with every Job Parameter type and value
//! spellings `create_job` normalizes, over the model crate's
//! `tests/fixtures/env_params` templates and the CLI's `tests/templates` and
//! `tests/templates/env_params`, and over the specification's conformance cases when
//! `OPENJD_CONFORMANCE_TESTS` names its `conformance-tests` directory.

use std::path::Path;

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::{ExprValue, SerializedSymbolTable};
use openjd_model::job::Job;
use openjd_model::template::{EnvironmentTemplate, JobTemplate};
use openjd_model::{
    create_job, decode_environment_template, decode_job_template, preprocess_job_parameters,
    AttachedEnvironmentTemplate, CallerLimits, JobParameterInputValues, ModelError,
    PathParameterOptions,
};

use crate::env_params_common::{env_ok, job_ok, ALLOW};

fn path_options() -> PathParameterOptions<'static> {
    let mut opts = PathParameterOptions::new("/templates", "/work");
    opts.path_format = PathFormat::Posix;
    opts
}

fn create(
    jt: &JobTemplate,
    attached: &[EnvironmentTemplate],
    input: &JobParameterInputValues,
) -> Result<Job, ModelError> {
    let attached: Vec<_> = attached
        .iter()
        .map(AttachedEnvironmentTemplate::new)
        .collect();
    let params = preprocess_job_parameters(jt, input, &attached, &path_options())?;
    create_job(jt, &attached, &params, &jt.default_validation_context())
}

/// `symtab` validates, loads in both path formats, and is the text a
/// loaded copy of it serializes to. Returns its number of entries.
fn assert_canonical(label: &str, symtab: &SerializedSymbolTable) -> usize {
    assert_eq!(symtab.validate(), Ok(()), "{label}: {}", symtab.as_value());
    for format in [PathFormat::Posix, PathFormat::Windows] {
        symtab
            .to_symtab(format)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
    }
    // A PATH value is written as a string, so reading it back in POSIX form
    // keeps its text.
    let loaded = symtab.to_symtab(PathFormat::Posix).unwrap();
    assert_eq!(
        &SerializedSymbolTable::from_symtab(&loaded),
        symtab,
        "{label}: not in canonical form"
    );
    symtab.as_value().as_array().map_or(0, Vec::len)
}

/// Every symbol table of `job`, checked with [`assert_canonical`]. Returns
/// the number of symbol tables.
fn assert_job_canonical(label: &str, job: &Job) -> usize {
    let mut count = 0;
    let mut check = |what: String, symtab: &SerializedSymbolTable| {
        assert_canonical(&format!("{label}: {what}"), symtab);
        count += 1;
    };
    let job_environments = job.job_environments.as_deref().unwrap_or_default();
    let documents = job.job_environment_documents.as_deref();
    for env in job_environments {
        check(
            format!("job environment {}", env.name),
            &env.resolved_symtab,
        );
    }
    for step in &job.steps {
        check(format!("step {}", step.name), &step.resolved_symtab);
        for env in step.step_environments.iter().flatten() {
            check(
                format!("step {} environment {}", step.name, env.name),
                &env.resolved_symtab,
            );
        }
        for values in step.environment_parameters.iter().flatten() {
            let env = job_environments
                .iter()
                .enumerate()
                .find(|(i, env)| {
                    env.name == values.environment
                        && documents
                            .and_then(|d| d.get(*i))
                            .cloned()
                            .unwrap_or_default()
                            == values.document
                })
                .map(|(_, env)| env)
                .unwrap_or_else(|| panic!("{label}: no Environment {}", values.environment));
            let entered = values
                .environment_symbol_table(&env.resolved_symtab)
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            check(
                format!(
                    "step {} entering {} {}",
                    step.name, values.document, values.environment
                ),
                &entered,
            );
        }
    }
    count
}

/// Every Job Parameter type, with values `create_job` reads from other
/// spellings (white space around a number, a sign, a FLOAT with trailing
/// zeros, a BOOL word), read from a Job Environment, a Step, a Step
/// Environment, and an attached Environment Template with parameters that a
/// Step supplies values to.
#[test]
fn every_parameter_type_writes_canonical_symbol_tables() {
    let jt = job_ok(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS]
name: 'J {{Param.S}}'
parameterDefinitions:
- {name: S, type: STRING}
- {name: I, type: INT}
- {name: F, type: FLOAT}
- {name: P, type: PATH}
- {name: B, type: BOOL}
- {name: R, type: RANGE_EXPR}
- {name: LI, type: 'LIST[INT]'}
- {name: LF, type: 'LIST[FLOAT]'}
- {name: LP, type: 'LIST[PATH]'}
- {name: LB, type: 'LIST[BOOL]'}
- {name: LLI, type: 'LIST[LIST[INT]]'}
jobEnvironments:
- name: JE
  variables:
    V: '{{Param.I}} {{Param.F}} {{Param.P}} {{Param.B}} {{Param.R}} {{Job.EnvNames}}'
steps:
- name: St
  dependencies:
  - {environment: QE, parameters: {N: '{{Param.I}}', X: '{{Param.F}}', Q: '{{RawParam.P}}', L: '{{RawParam.LP}}'}}
  stepEnvironments:
  - name: SE
    variables:
      V: '{{Param.LI}} {{Param.LF}} {{Param.LB}} {{Param.LLI}} {{Step.Name}}'
  script:
    actions:
      onRun:
        command: '{{Param.S}} {{Param.LP}} {{RawParam.P}}'
",
    );
    let attached = env_ok(
        "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
environment:
  name: QE
  activation: ON_REQUEST
  envParameterDefinitions:
  - {name: N, type: INT, default: 1}
  - {name: X, type: FLOAT, default: 1.0}
  - {name: Q, type: PATH, default: /q}
  - {name: L, type: 'LIST[PATH]', default: [/l]}
  variables:
    V: '{{Env.Param.N}} {{Env.RawParam.X}} {{Env.RawParam.Q}} {{Env.RawParam.L}} {{Job.Name}}'
",
    );
    let input: JobParameterInputValues = [
        ("S", " text \u{1F600} "),
        ("I", " +007 "),
        ("F", " 1.500 "),
        ("P", "a/b"),
        ("B", "Yes"),
        ("R", "1-3, 5"),
        ("LI", "[1, -2]"),
        ("LF", "[1.50, 2e3]"),
        ("LP", "[\"x\", \"/y\"]"),
        ("LB", "[true, false]"),
        ("LLI", "[[1], []]"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), ExprValue::String(v.to_string())))
    .collect();
    let job = create(&jt, &[attached], &input).unwrap();
    let count = assert_job_canonical("every type", &job);
    // Job Environment, Step, Step Environment, and the Step entering QE;
    // QE's own symbol table is the attached Job Environment's.
    assert_eq!(count, 5);
    // The INT is written as its canonical digits, whatever its spelling.
    let step = &job.steps[0];
    let entered = step.environment_parameters.as_deref().unwrap()[0]
        .values
        .as_value();
    let n = entered
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "N")
        .unwrap();
    assert_eq!(n["value"], "7");
}

/// Job Parameter input values from a conformance case's `parameters`, as
/// text, the way `openjd run` reads a parameter file's strings and
/// integers.
fn case_inputs(case: &serde_json::Value) -> JobParameterInputValues {
    case.get("parameters")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            let text = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (k.clone(), ExprValue::String(text))
        })
        .collect()
}

/// Create the Job of every case under `dir` that template validation and
/// job creation accept, and check its symbol tables. Returns the number of
/// Jobs and of symbol tables checked.
fn check_every_case(dir: &Path) -> (usize, usize) {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml" || x == "json"))
        .collect();
    paths.sort();
    let (mut jobs, mut tables) = (0, 0);
    for path in &paths {
        let src = std::fs::read_to_string(path).unwrap();
        let Ok(doc) = openjd_model::template::parse::document_string_to_object(
            &src,
            openjd_model::template::parse::DocumentType::Yaml,
            &CallerLimits::default(),
        ) else {
            continue;
        };
        let (template, environments, input) = match doc.get("template") {
            Some(t) => (
                t.clone(),
                doc.get("environments")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                case_inputs(&doc),
            ),
            None => (doc.clone(), Vec::new(), JobParameterInputValues::new()),
        };
        let Ok(jt) = decode_job_template(template, Some(ALLOW), &CallerLimits::default()) else {
            continue;
        };
        let Ok(attached) = environments
            .into_iter()
            .map(|e| decode_environment_template(e, Some(ALLOW), &CallerLimits::default()))
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        let Ok(job) = create(&jt, &attached, &input) else {
            continue;
        };
        jobs += 1;
        tables += assert_job_canonical(&path.display().to_string(), &job);
    }
    (jobs, tables)
}

/// The model crate's `tests/fixtures/env_params` templates and the CLI's
/// `tests/templates` and `tests/templates/env_params`.
#[test]
fn the_fixture_templates_write_canonical_symbol_tables() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for dir in [
        root.join("tests/fixtures/env_params"),
        root.join("../openjd-cli/tests/templates"),
        root.join("../openjd-cli/tests/templates/env_params"),
    ] {
        let (jobs, tables) = check_every_case(&dir);
        assert!(jobs > 0 && tables > 0, "{}: {jobs} Jobs", dir.display());
    }
}

/// Every conformance case of every 2023-09 folder, when
/// `OPENJD_CONFORMANCE_TESTS` names the specification's `conformance-tests`
/// directory; skipped otherwise.
#[test]
fn the_conformance_cases_write_canonical_symbol_tables() {
    let Some(dir) = std::env::var_os("OPENJD_CONFORMANCE_TESTS") else {
        eprintln!("OPENJD_CONFORMANCE_TESTS is not set; skipped");
        return;
    };
    let root = Path::new(&dir).join("2023-09");
    let mut folders: Vec<_> = std::fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("{}: {e}", root.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    folders.sort();
    let (mut jobs, mut tables) = (0, 0);
    for folder in &folders {
        for sub in ["jobs", "job_templates"] {
            let dir = folder.join(sub);
            if dir.is_dir() {
                let (j, t) = check_every_case(&dir);
                eprintln!("{}: {j} Jobs, {t} symbol tables", dir.display());
                jobs += j;
                tables += t;
            }
        }
    }
    assert!(
        jobs > 0 && tables > 0,
        "{jobs} Jobs, {tables} symbol tables"
    );
}
