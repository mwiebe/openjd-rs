// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `Job::job_environment_symbol_table` and
//! `Job::job_environments_with_documents`: the symbol table a Step enters a
//! Job Environment with, found by the values' document and name, for a Job
//! Template's Environments and attached Environment Templates' (labelled and
//! not), and the error for values that name no Environment of the Job. The
//! tests compare it with `EnvironmentParameterValues::environment_symbol_table`
//! on the Environment found by index, over hand-written Jobs, the
//! repository's templates, and the specification's conformance cases when
//! `OPENJD_CONFORMANCE_TESTS` names its `conformance-tests` directory.

use std::path::Path;

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::{ExprValue, SerializedSymbolTable, SerializedSymbolTableError};
use openjd_model::job::{
    Document, EnvironmentParameterValues, EnvironmentRef, Job, JobEnvironmentSymbolTableError,
};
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

/// Create the Job of `jt` with `attached`, each with its label if it has one.
fn create(
    jt: &JobTemplate,
    attached: &[(EnvironmentTemplate, Option<&str>)],
    input: &JobParameterInputValues,
) -> Result<Job, ModelError> {
    let attached: Vec<_> = attached
        .iter()
        .map(|(t, label)| match label {
            Some(label) => AttachedEnvironmentTemplate::new(t).with_label(label),
            None => AttachedEnvironmentTemplate::new(t),
        })
        .collect();
    let params = preprocess_job_parameters(jt, input, &attached, &path_options())?;
    create_job(jt, &attached, &params, &jt.default_validation_context())
}

/// The Environment `values` names, found by its index in `job_environments`
/// and the matching entry of `job_environment_documents`, read directly.
fn environment_by_index<'j>(
    job: &'j Job,
    values: &EnvironmentParameterValues,
) -> Option<&'j openjd_model::job::Environment> {
    let envs = job.job_environments.as_deref().unwrap_or_default();
    (0..envs.len())
        .find(|&i| {
            let document = match &job.job_environment_documents {
                Some(documents) => documents[i].clone(),
                None => Document::JobTemplate,
            };
            document == values.document && envs[i].name == values.environment
        })
        .map(|i| &envs[i])
}

/// For every Step of `job` and every entry of its `environment_parameters`,
/// `job_environment_symbol_table` gives what `environment_symbol_table` gives
/// on the Environment found by index. Returns the number of entries.
fn assert_agrees_with_lookup_by_index(label: &str, job: &Job) -> usize {
    let documents: Vec<_> = job
        .job_environments_with_documents()
        .map(|(document, env)| (document.clone(), env.name.clone()))
        .collect();
    let envs = job.job_environments.as_deref().unwrap_or_default();
    assert_eq!(documents.len(), envs.len(), "{label}");
    for (i, (document, name)) in documents.iter().enumerate() {
        let expected = job
            .job_environment_documents
            .as_ref()
            .map_or(Document::JobTemplate, |d| d[i].clone());
        assert_eq!((document, name), (&expected, &envs[i].name), "{label}");
    }
    let mut count = 0;
    for step in &job.steps {
        for values in step.environment_parameters.iter().flatten() {
            let env = environment_by_index(job, values)
                .unwrap_or_else(|| panic!("{label}: no Environment {}", values.environment));
            assert_eq!(
                job.job_environment_symbol_table(values),
                Ok(values
                    .environment_symbol_table(&env.resolved_symtab)
                    .unwrap()),
                "{label}: step {} entering {} {}",
                step.name,
                values.document,
                values.environment
            );
            count += 1;
        }
    }
    count
}

fn names(table: &SerializedSymbolTable) -> Vec<(String, String)> {
    table
        .as_value()
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["name"].as_str().unwrap().to_string(),
                e["value"].to_string(),
            )
        })
        .collect()
}

/// A Job Template Environment and two attached Environment Templates, one
/// labelled, one not, the labelled one named like the Job Template's, each
/// with a parameter and a variable that reads a Job Parameter of its own
/// (`Param.A`, `Param.B` and `Param.C`), so each has its own
/// `resolved_symtab`.
fn three_environments() -> Job {
    let jt = job_ok(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS]
name: J
parameterDefinitions:
- {name: A, type: STRING, default: a}
- {name: B, type: STRING, default: b}
- {name: C, type: STRING, default: c}
jobEnvironments:
- name: E
  envParameterDefinitions:
  - {name: N, type: INT, default: 1}
  variables: {V: 'job {{Param.A}} {{Env.Param.N}}'}
steps:
- name: S1
  dependencies:
  - {environment: E, parameters: {N: 2}}
  script: {actions: {onRun: {command: x}}}
- name: S2
  script: {actions: {onRun: {command: x}}}
",
    );
    let attached = |name: &str, var: &str, param: &str| {
        env_ok(&format!(
            "specificationVersion: environment-2023-09
extensions: [EXPR, ENV_PARAMS]
parameterDefinitions:
- {{name: {param}, type: STRING}}
environment:
  name: {name}
  envParameterDefinitions:
  - {{name: N, type: INT, default: 5}}
  variables: {{{var}: '{{{{Param.{param}}}}} {{{{Env.Param.N}}}}'}}
"
        ))
    };
    create(
        &jt,
        &[
            (attached("E", "Q1", "B"), Some("queue/one")),
            (attached("U", "Q2", "C"), None),
        ],
        &JobParameterInputValues::new(),
    )
    .unwrap()
}

#[test]
fn job_template_and_attached_environments() {
    let job = three_environments();
    assert_eq!(
        job.job_environments_with_documents()
            .map(|(d, e)| (d.to_string(), e.name.as_str()))
            .collect::<Vec<_>>(),
        [
            ("queue/one".to_string(), "E"),
            ("EnvironmentTemplate[1]".to_string(), "U"),
            ("JobTemplate".to_string(), "E"),
        ]
    );
    assert_eq!(assert_agrees_with_lookup_by_index("three", &job), 6);
    // Each Environment is entered with its own `resolved_symtab`: the one
    // Job Parameter its variable reads, and no other Environment's.
    for step in &job.steps {
        for values in step.environment_parameters.iter().flatten() {
            let param = match (&values.document, values.environment.as_str()) {
                (Document::JobTemplate, "E") => "Param.A",
                (Document::EnvironmentTemplate { index: 0, .. }, "E") => "Param.B",
                (Document::EnvironmentTemplate { index: 1, .. }, "U") => "Param.C",
                other => panic!("{other:?}"),
            };
            let table = job.job_environment_symbol_table(values).unwrap();
            let params: Vec<_> = names(&table)
                .into_iter()
                .map(|(name, _)| name)
                .filter(|name| name.starts_with("Param."))
                .collect();
            assert_eq!(
                params,
                [param],
                "step {} entering {} {}",
                step.name,
                values.document,
                values.environment
            );
        }
    }
    // S1 gives the Job Template's E the value 2 and leaves the attached E,
    // of the same name, its default 5.
    let s1 = &job.steps[0];
    let job_template_e = s1
        .environment_parameters_for(&Document::JobTemplate, "E")
        .unwrap();
    let table = job.job_environment_symbol_table(job_template_e).unwrap();
    assert_eq!(
        names(&table),
        [
            ("Env.Param.N".to_string(), "\"2\"".to_string()),
            ("Env.RawParam.N".to_string(), "\"2\"".to_string()),
            ("Param.A".to_string(), "\"a\"".to_string()),
        ]
    );
    let queue_e = s1
        .environment_parameters
        .iter()
        .flatten()
        .find(|v| v.environment == "E" && v.document != Document::JobTemplate)
        .unwrap();
    let table = job.job_environment_symbol_table(queue_e).unwrap();
    assert_eq!(
        names(&table),
        [
            ("Env.Param.N".to_string(), "\"5\"".to_string()),
            ("Env.RawParam.N".to_string(), "\"5\"".to_string()),
            ("Param.B".to_string(), "\"b\"".to_string()),
        ]
    );
}

#[test]
fn values_naming_no_environment_of_the_job() {
    let job = three_environments();
    let values = job.steps[0].environment_parameters.as_deref().unwrap()[0].clone();
    let elsewhere = |document: Document, environment: &str| EnvironmentParameterValues {
        document,
        environment: environment.to_string(),
        ..values.clone()
    };
    for (entry, message) in [
        (
            elsewhere(Document::JobTemplate, "U"),
            "the Job has no Environment 'U' declared by JobTemplate",
        ),
        (
            elsewhere(Document::JobTemplate, "Missing"),
            "the Job has no Environment 'Missing' declared by JobTemplate",
        ),
        (
            // The label of attachment 0 with another index is another
            // document.
            elsewhere(
                Document::EnvironmentTemplate {
                    index: 1,
                    label: Some("queue/one".to_string()),
                },
                "E",
            ),
            "the Job has no Environment 'E' declared by EnvironmentTemplate[1] labelled 'queue/one'",
        ),
        (
            // The right index with another label is another document.
            elsewhere(
                Document::EnvironmentTemplate {
                    index: 0,
                    label: Some("queue/two".to_string()),
                },
                "E",
            ),
            "the Job has no Environment 'E' declared by EnvironmentTemplate[0] labelled 'queue/two'",
        ),
        (
            elsewhere(
                Document::EnvironmentTemplate {
                    index: 1,
                    label: Some("x".to_string()),
                },
                "U",
            ),
            "the Job has no Environment 'U' declared by EnvironmentTemplate[1] labelled 'x'",
        ),
        (
            elsewhere(
                Document::EnvironmentTemplate {
                    index: 2,
                    label: None,
                },
                "E",
            ),
            "the Job has no Environment 'E' declared by EnvironmentTemplate[2]",
        ),
        (
            // The right document, labelled, with a name it does not declare.
            elsewhere(
                Document::EnvironmentTemplate {
                    index: 0,
                    label: Some("queue/one".to_string()),
                },
                "U",
            ),
            "the Job has no Environment 'U' declared by EnvironmentTemplate[0] labelled 'queue/one'",
        ),
        (
            // The right document, unlabelled, with a name it does not declare.
            elsewhere(
                Document::EnvironmentTemplate {
                    index: 1,
                    label: None,
                },
                "E",
            ),
            "the Job has no Environment 'E' declared by EnvironmentTemplate[1]",
        ),
    ] {
        let err = job.job_environment_symbol_table(&entry).unwrap_err();
        assert_eq!(
            err,
            JobEnvironmentSymbolTableError::NotAJobEnvironment(EnvironmentRef {
                document: entry.document.clone(),
                environment: entry.environment.clone(),
            })
        );
        assert_eq!(err.to_string(), message);
        assert!(std::error::Error::source(&err).is_none());
    }
    // A Job without Environments has none to find.
    let mut bare = job.clone();
    bare.job_environments = None;
    bare.job_environment_documents = None;
    assert!(matches!(
        bare.job_environment_symbol_table(&values),
        Err(JobEnvironmentSymbolTableError::NotAJobEnvironment(_))
    ));
}

#[test]
fn values_that_do_not_read() {
    let job = three_environments();
    let mut values = job.steps[0].environment_parameters.as_deref().unwrap()[0].clone();
    values.values = SerializedSymbolTable::from_value(serde_json::json!({"N": "2"}));
    let err = job.job_environment_symbol_table(&values).unwrap_err();
    assert_eq!(
        err,
        JobEnvironmentSymbolTableError::SymbolTable(SerializedSymbolTableError::NotAnArray)
    );
    assert_eq!(
        err.to_string(),
        "SerializedSymbolTable: expected JSON array"
    );
    assert!(std::error::Error::source(&err).is_some());
}

/// A Job built by hand with fewer documents than Environments: the
/// Environments without one are the Job Template's, as
/// `entered_job_environments` reads them.
#[test]
fn environments_without_a_document_are_the_job_templates() {
    let mut job = three_environments();
    job.job_environment_documents = Some(vec![job.job_environment_documents.unwrap()[0].clone()]);
    let documents: Vec<_> = job
        .job_environments_with_documents()
        .map(|(d, e)| (d.to_string(), e.name.clone()))
        .collect();
    assert_eq!(
        documents,
        [
            ("queue/one".to_string(), "E".to_string()),
            ("JobTemplate".to_string(), "U".to_string()),
            ("JobTemplate".to_string(), "E".to_string()),
        ]
    );
    // A Step without statuses enters these, as listed.
    let mut step = job.steps[1].clone();
    step.environment_statuses = None;
    assert_eq!(
        job.entered_job_environments(&step)
            .into_iter()
            .map(|r| (r.document.to_string(), r.environment))
            .collect::<Vec<_>>(),
        documents
    );
    // The Environment without a document is found as the Job Template's.
    let values = EnvironmentParameterValues {
        document: Document::JobTemplate,
        environment: "U".to_string(),
        values: SerializedSymbolTable::from_value(serde_json::json!([])),
    };
    let u = &job.job_environments.as_ref().unwrap()[1];
    assert_eq!(
        job.job_environment_symbol_table(&values),
        Ok(values.environment_symbol_table(&u.resolved_symtab).unwrap())
    );
}

/// A Job with no attached Environment Templates, so no
/// `job_environment_documents`, and two Job Template Environments with
/// parameters, each reading its own Job Parameter: each values entry is
/// entered with its own Environment's `resolved_symtab`, found by name
/// within the one document.
#[test]
fn job_template_environments_without_attachments() {
    let jt = job_ok(
        "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS]
name: J
parameterDefinitions:
- {name: A, type: STRING, default: a}
- {name: B, type: STRING, default: b}
jobEnvironments:
- name: E1
  envParameterDefinitions:
  - {name: N, type: INT, default: 1}
  variables: {V: '{{Param.A}} {{Env.Param.N}}'}
- name: E2
  envParameterDefinitions:
  - {name: N, type: INT, default: 2}
  variables: {V: '{{Param.B}} {{Env.Param.N}}'}
steps:
- name: S
  dependencies:
  - {environment: E2, parameters: {N: 3}}
  script: {actions: {onRun: {command: x}}}
",
    );
    let job = create(&jt, &[], &JobParameterInputValues::new()).unwrap();
    assert_eq!(job.job_environment_documents, None);
    assert_eq!(
        assert_agrees_with_lookup_by_index("no attachments", &job),
        2
    );
    let tables: Vec<_> = job.steps[0]
        .environment_parameters
        .iter()
        .flatten()
        .map(|values| {
            assert_eq!(values.document, Document::JobTemplate);
            (
                values.environment.clone(),
                names(&job.job_environment_symbol_table(values).unwrap()),
            )
        })
        .collect();
    let entry = |n: &str, param: &str, value: &str| {
        vec![
            ("Env.Param.N".to_string(), format!("\"{n}\"")),
            ("Env.RawParam.N".to_string(), format!("\"{n}\"")),
            (format!("Param.{param}"), format!("\"{value}\"")),
        ]
    };
    assert_eq!(
        tables,
        [
            ("E1".to_string(), entry("1", "A", "a")),
            ("E2".to_string(), entry("3", "B", "b")),
        ]
    );
}

/// With an Environment repeated by (document, name), the first is used. Only
/// a Job built by hand has one: a Job Template's Environment names are
/// unique, and each Environment Template declares one Environment.
#[test]
fn a_repeated_environment_uses_the_first() {
    let mut job = three_environments();
    let envs = job.job_environments.as_mut().unwrap();
    let mut second = envs[2].clone();
    second.resolved_symtab = SerializedSymbolTable::from_value(serde_json::json!([
        {"name": "Param.A", "type": "string", "value": "second"}
    ]));
    envs.push(second);
    job.job_environment_documents
        .as_mut()
        .unwrap()
        .push(Document::JobTemplate);
    let values = job.steps[0]
        .environment_parameters_for(&Document::JobTemplate, "E")
        .unwrap()
        .clone();
    let first = &job.job_environments.as_ref().unwrap()[2];
    assert_eq!(
        job.job_environment_symbol_table(&values),
        Ok(values
            .environment_symbol_table(&first.resolved_symtab)
            .unwrap())
    );
    assert!(!names(&job.job_environment_symbol_table(&values).unwrap())
        .iter()
        .any(|(_, v)| v.contains("second")));
}

/// Values over the entry cap: the error is `environment_symbol_table`'s.
#[test]
fn values_over_the_entry_cap() {
    let job = three_environments();
    let mut values = job.steps[0]
        .environment_parameters_for(&Document::JobTemplate, "E")
        .unwrap()
        .clone();
    let n = openjd_expr::MAX_SYMBOL_TABLE_ENTRIES + 1;
    values.values = SerializedSymbolTable::from_value(serde_json::Value::Array(
        (0..n)
            .map(|i| serde_json::json!({"name": format!("N{i}"), "type": "int", "value": "1"}))
            .collect(),
    ));
    let expected = values
        .environment_symbol_table(&job.job_environments.as_ref().unwrap()[2].resolved_symtab)
        .unwrap_err();
    assert_eq!(expected, SerializedSymbolTableError::TooManyEntries(n));
    let err = job.job_environment_symbol_table(&values).unwrap_err();
    assert_eq!(err, JobEnvironmentSymbolTableError::SymbolTable(expected));
    assert_eq!(
        err.to_string(),
        "SerializedSymbolTable: too many entries (100001); maximum is 100000"
    );
}

/// Without ENV_PARAMS no Step has values and every Environment is the Job
/// Template's.
#[test]
fn a_job_without_env_params() {
    let jt = job_ok(
        "specificationVersion: jobtemplate-2023-09
name: J
jobEnvironments:
- {name: A, variables: {V: v}}
- {name: B, variables: {V: v}}
steps:
- name: S
  script: {actions: {onRun: {command: x}}}
",
    );
    let job = create(&jt, &[], &JobParameterInputValues::new()).unwrap();
    assert_eq!(job.job_environment_documents, None);
    assert_eq!(
        job.job_environments_with_documents()
            .map(|(d, e)| (d.clone(), e.name.as_str()))
            .collect::<Vec<_>>(),
        [(Document::JobTemplate, "A"), (Document::JobTemplate, "B")]
    );
    assert_eq!(assert_agrees_with_lookup_by_index("plain", &job), 0);
}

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
/// job creation accept, with every attachment at an even index `i`
/// labelled `even<i>`, and check it. Returns the number of Jobs and of entries compared.
fn check_every_case(dir: &Path) -> (usize, usize) {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml" || x == "json"))
        .collect();
    paths.sort();
    let (mut jobs, mut compared) = (0, 0);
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
            .enumerate()
            .map(|(i, e)| {
                decode_environment_template(e, Some(ALLOW), &CallerLimits::default())
                    .map(|t| (t, (i % 2 == 0).then(|| format!("even{i}"))))
            })
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        let attached: Vec<_> = attached
            .iter()
            .map(|(t, label)| (t.clone(), label.as_deref()))
            .collect();
        let Ok(job) = create(&jt, &attached, &input) else {
            continue;
        };
        jobs += 1;
        compared += assert_agrees_with_lookup_by_index(&path.display().to_string(), &job);
    }
    (jobs, compared)
}

#[test]
fn the_repository_templates_agree_with_lookup_by_index() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (jobs, compared) = check_every_case(&root.join("tests/fixtures/env_params"));
    assert!(jobs > 0, "{jobs} Jobs, {compared} entries");
    let (jobs, _) = check_every_case(&root.join("../openjd-cli/tests/templates"));
    assert!(jobs > 0);
}

#[test]
fn the_conformance_cases_agree_with_lookup_by_index() {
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
    let (mut jobs, mut compared) = (0, 0);
    for folder in &folders {
        for sub in ["jobs", "job_templates"] {
            let dir = folder.join(sub);
            if dir.is_dir() {
                let (j, c) = check_every_case(&dir);
                eprintln!("{}: {j} Jobs, {c} entries compared", dir.display());
                jobs += j;
                compared += c;
            }
        }
    }
    assert!(jobs > 0 && compared > 0, "{jobs} Jobs, {compared} entries");
}
