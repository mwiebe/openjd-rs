// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! RFC 0009: no message of template validation, `check_environment_templates`
//! or job creation for a `SERVICE` template echoes a Step's or an
//! Environment's name whole (`specs/model/validation.md` "Echoed names"),
//! except in the three forms [`allowed`] names. A standing test over every
//! `SERVICE` template in the repository, so that a message site no hand test
//! reaches is still checked:
//!
//! - the `SERVICE` templates of `crates/openjd-cli/tests/templates` and
//!   `tests/fixtures/rfc0009`, each Job Template alone and with each
//!   Environment Template attached, and each Environment Template attached
//!   to a one-Step Job Template;
//! - every Step's and Environment's name, and every `dependsOn`, `step` and
//!   `environment` entry naming one, made at least [`LONG`] characters long
//!   ([`lengthen`]): as written, with `FEATURE_BUNDLE_1` added so that the
//!   names are valid, for template validation; and after decoding, for the
//!   check and job creation;
//! - [`case_table`]: one row for each case of "Echoed names" 2 and 3 that no
//!   corpus template reaches, and for the RFC 0014 messages that case 2
//!   lists (ENV_DAEMON's wrapped daemons, COLOCATED_SERVICE's placement
//!   messages), whose templates are not in the repository.

use std::path::Path;

use openjd_model::error::{PathElement, ValidationError};
use openjd_model::template::{Environment, EnvironmentTemplate, JobTemplate, StepDependency};
use openjd_model::{
    check_environment_templates, create_job, decode_environment_template, decode_job_template,
    preprocess_job_parameters, AttachedEnvironmentTemplate, CallerLimits, JobParameterInputValues,
    ModelError, PathParameterOptions,
};

const EXTS: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "SERVICE",
    "WRAP_ACTIONS",
    "ENV_DAEMON",
    "COLOCATED_SERVICE",
    "FEATURE_BUNDLE_1",
    "TASK_CHUNKING",
    "REDACTED_ENV_VARS",
];

/// The least length of every Step and Environment name [`lengthen`] gives: more
/// than the 64 characters a message shows of a name, within the 512
/// `FEATURE_BUNDLE_1` allows.
const LONG: usize = 100;

/// `name` made at least [`LONG`] characters: it ends in a run of at least
/// 70 `Q`s, longer than a shortened name can hold, so [`whole_name_in`]
/// finds it whatever the name's own length.
fn long(name: &str) -> String {
    format!(
        "{name}{}",
        "Q".repeat(LONG.saturating_sub(name.len()).max(70))
    )
}

/// Whether `text` holds a whole name [`long`] made: a run of more `Q`s than
/// a shortened name (64 characters, the first at least one other) can hold.
fn whole_name_in(text: &str) -> bool {
    text.contains(&"Q".repeat(64))
}

// ── Renaming ──────────────────────────────────────────────────────────

/// Lengthen the names in JSON `v`, a Job or Environment Template as
/// written.
fn lengthen_json(v: &mut serde_json::Value) {
    fn name(o: &mut serde_json::Value) {
        if let Some(serde_json::Value::String(n)) = o.get_mut("name") {
            *n = long(n);
        }
    }
    fn deps(o: &mut serde_json::Value) {
        for dep in o
            .get_mut("dependencies")
            .and_then(|d| d.as_array_mut())
            .into_iter()
            .flatten()
        {
            for key in ["dependsOn", "step", "environment"] {
                if let Some(serde_json::Value::String(n)) = dep.get_mut(key) {
                    *n = long(n);
                }
            }
        }
    }
    let list = |v: &mut serde_json::Value, key: &str, f: &mut dyn FnMut(&mut serde_json::Value)| {
        for item in v
            .get_mut(key)
            .and_then(|l| l.as_array_mut())
            .into_iter()
            .flatten()
        {
            f(item);
        }
    };
    list(v, "steps", &mut |step| {
        name(step);
        deps(step);
        list(step, "stepEnvironments", &mut |env| {
            name(env);
            deps(env);
        });
    });
    list(v, "jobEnvironments", &mut |env| {
        name(env);
        deps(env);
    });
    list(v, "services", &mut deps);
    if let Some(env) = v.get_mut("environment") {
        name(env);
        deps(env);
    }
    if let Some(serde_json::Value::Array(exts)) = v.get_mut("extensions") {
        if !exts.iter().any(|e| e == "FEATURE_BUNDLE_1") {
            exts.push("FEATURE_BUNDLE_1".into());
        }
    }
}

fn lengthen_deps(deps: &mut Option<Vec<StepDependency>>) {
    for dep in deps.iter_mut().flatten() {
        for n in [&mut dep.depends_on, &mut dep.step, &mut dep.environment]
            .into_iter()
            .flatten()
        {
            *n = long(n);
        }
    }
}

fn lengthen_env(env: &mut Environment) {
    env.name = long(&env.name);
    lengthen_deps(&mut env.dependencies);
}

/// Lengthen the names of decoded templates, as an edit after decoding.
fn lengthen(jt: &mut JobTemplate, ets: &mut [EnvironmentTemplate]) {
    for step in &mut jt.steps {
        step.name = long(&step.name);
        lengthen_deps(&mut step.dependencies);
        step.step_environments
            .iter_mut()
            .flatten()
            .for_each(lengthen_env);
    }
    jt.job_environments
        .iter_mut()
        .flatten()
        .for_each(lengthen_env);
    for svc in jt.services.iter_mut().flatten() {
        lengthen_deps(&mut svc.dependencies);
    }
    for et in ets {
        et.environment.iter_mut().for_each(lengthen_env);
        for svc in et.services.iter_mut().flatten() {
            lengthen_deps(&mut svc.dependencies);
        }
    }
}

// ── The invariant ─────────────────────────────────────────────────────

/// One message of a stage, with its path as text.
struct Message {
    path: String,
    text: String,
}

fn path_text(path: &[PathElement]) -> String {
    path.iter()
        .map(|p| match p {
            PathElement::Field(f) => f.clone(),
            PathElement::Index(i) => format!("[{i}]"),
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn messages(err: &ModelError) -> Vec<Message> {
    match err {
        ModelError::ModelValidation(errors) => errors
            .errors
            .iter()
            .map(|ValidationError { path, message, .. }| Message {
                path: path_text(path),
                text: message.clone(),
            })
            .collect(),
        other => vec![Message {
            path: String::new(),
            text: other.to_string(),
        }],
    }
}

/// The three forms in which a message may echo a Step's or an
/// Environment's name whole ("Echoed names" case 4):
/// 1. a dependency-cycle message, which names each node by its graph
///    label (an open item);
/// 2. openjd-rs's own messages about a Step: one at a Step's path that
///    mentions no Service, and a note naming the Step it was resolved or
///    evaluated for (`for Step '…'`, `for Steps '…'`);
/// 3. openjd-rs's messages reported once per Environment, which repeat no
///    name per entry: an attached Environment whose parameters no entry
///    can supply (`no Step or Service can supply`) and an `ALWAYS` one
///    whose `enableIf` is false for some entity.
fn allowed(m: &Message) -> bool {
    let cycle = m.text.contains("dependencies contain a cycle");
    let step = (m.path.starts_with("steps.") || m.path.contains(".steps."))
        && !m.text.to_ascii_lowercase().contains("service");
    let for_step = {
        // Remove each `for Step(s) '…'` note, then look again.
        let re = regex::Regex::new(r"for Steps? '[^']*'(, '[^']*')*( and '[^']*')?").unwrap();
        !whole_name_in(&re.replace_all(&m.text, ""))
    };
    let per_environment = m.text.contains("no Step or Service can supply")
        || m.text
            .contains("has activation ALWAYS, so it cannot be disabled");
    cycle || step || for_step || per_environment
}

/// One message, with the stage and the case that gave it.
struct Found {
    stage: &'static str,
    case: String,
    message: Message,
}

/// Each of `found` that breaks the invariant, as `stage case: path: text`.
fn breaches(found: &[Found]) -> Vec<String> {
    found
        .iter()
        .filter(|f| whole_name_in(&f.message.text) && !allowed(&f.message))
        .map(|f| {
            format!(
                "{} {}: {}: {}",
                f.stage, f.case, f.message.path, f.message.text
            )
        })
        .collect()
}

fn found(stage: &'static str, case: &str, messages: Vec<Message>) -> Vec<Found> {
    messages
        .into_iter()
        .map(|message| Found {
            stage,
            case: case.to_string(),
            message,
        })
        .collect()
}

// ── The corpus ────────────────────────────────────────────────────────

enum Doc {
    Job(serde_json::Value),
    Env(serde_json::Value),
}

/// Every `SERVICE` template of the corpus, by file name.
fn corpus() -> Vec<(String, Doc)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dirs = [
        root.join("../openjd-cli/tests/templates"),
        root.join("tests/fixtures/rfc0009"),
    ];
    let mut out = Vec::new();
    for dir in dirs {
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "yaml" || x == "yml"))
            .collect();
        paths.sort();
        for path in paths {
            let text = std::fs::read_to_string(&path).unwrap();
            if !text.contains("SERVICE") {
                continue;
            }
            let Ok(v) = serde_saphyr::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            match v.get("specificationVersion").and_then(|s| s.as_str()) {
                Some("jobtemplate-2023-09") => out.push((name, Doc::Job(v))),
                Some("environment-2023-09") => out.push((name, Doc::Env(v))),
                _ => {}
            }
        }
    }
    out
}

/// A one-Step Job Template that Environment Templates are attached to.
fn host_job() -> serde_json::Value {
    serde_saphyr::from_str(
        "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, ENV_PARAMS, SERVICE]\n\
         name: J\nsteps:\n- name: A\n  script: {actions: {onRun: {command: run}}}\n",
    )
    .unwrap()
}

/// The messages of the check and of job creation for Job Template `jt`
/// with `ets` attached, after [`lengthen`].
fn check_and_create(
    file: &str,
    jt: &serde_json::Value,
    ets: &[serde_json::Value],
    dir: &str,
) -> Vec<Found> {
    let Ok(mut jt) = decode_job_template(jt.clone(), Some(EXTS), &CallerLimits::default()) else {
        return Vec::new();
    };
    let Ok(mut ets) = ets
        .iter()
        .map(|et| decode_environment_template(et.clone(), Some(EXTS), &CallerLimits::default()))
        .collect::<Result<Vec<_>, _>>()
    else {
        return Vec::new();
    };
    lengthen(&mut jt, &mut ets);
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets.iter().map(Into::into).collect();
    let ctx = jt.default_validation_context();
    let mut out = Vec::new();
    match check_environment_templates(&jt, &attached, &ctx) {
        Ok(warnings) => {
            let warnings: Vec<Message> = warnings
                .iter()
                .map(|w| Message {
                    path: path_text(&w.path),
                    text: w.message.clone(),
                })
                .collect();
            out.extend(found("check warning", file, warnings));
        }
        Err(e) => out.extend(found("check", file, messages(&e))),
    }
    if let Ok(values) = preprocess_job_parameters(
        &jt,
        &JobParameterInputValues::default(),
        &attached,
        &PathParameterOptions::new(dir, dir),
    ) {
        if let Err(e) = create_job(&jt, &attached, &values, &ctx) {
            out.extend(found("create", file, messages(&e)));
        }
    }
    out
}

/// The messages of template validation of `v`, lengthened as written.
fn validate(file: &str, v: &serde_json::Value, job: bool) -> Vec<Found> {
    let mut v = v.clone();
    lengthen_json(&mut v);
    let result = if job {
        decode_job_template(v, Some(EXTS), &CallerLimits::default()).map(|_| ())
    } else {
        decode_environment_template(v, Some(EXTS), &CallerLimits::default()).map(|_| ())
    };
    match result {
        Ok(()) => Vec::new(),
        Err(e) => found("validate", file, messages(&e)),
    }
}

#[test]
fn no_service_message_echoes_a_long_step_or_environment_name_whole() {
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap().to_string();
    let corpus = corpus();
    let jobs: Vec<_> = corpus
        .iter()
        .filter_map(|(f, d)| match d {
            Doc::Job(v) => Some((f.as_str(), v)),
            Doc::Env(_) => None,
        })
        .collect();
    let envs: Vec<_> = corpus
        .iter()
        .filter_map(|(f, d)| match d {
            Doc::Env(v) => Some((f.as_str(), v)),
            Doc::Job(_) => None,
        })
        .collect();
    // The corpus is what the test checks, so it must not shrink unseen.
    assert!(
        jobs.len() >= 150 && envs.len() >= 10,
        "{} {}",
        jobs.len(),
        envs.len()
    );
    let host = host_job();
    let mut out: Vec<Found> = Vec::new();
    for (file, jt) in &jobs {
        out.extend(validate(file, jt, true));
        out.extend(check_and_create(file, jt, &[], &dir));
        for (env_file, et) in &envs {
            let name = format!("{file} + {env_file}");
            out.extend(check_and_create(&name, jt, &[(*et).clone()], &dir));
        }
    }
    for (file, et) in &envs {
        out.extend(validate(file, et, false));
        out.extend(check_and_create(file, &host, &[(*et).clone()], &dir));
    }
    let mut out = breaches(&out);
    out.extend(case_table(&dir));
    out.sort();
    out.dedup();
    assert!(
        out.is_empty(),
        "{} breaches:\n{}",
        out.len(),
        out.join("\n")
    );
}

// ── The case table ────────────────────────────────────────────────────

/// A Service with the `extra` lines (each starting `  `). The rows' names
/// are never `N` or `Y`, which YAML reads as booleans.
fn svc(name: &str, extra: &str) -> String {
    format!(
        "- name: {name}\n  ports: [{{name: main}}]\n{extra}  healthCheck: {{type: STDOUT}}\n  \
         script: {{actions: {{onRun: {{command: run}}}}}}\n"
    )
}

fn job(body: &str) -> serde_json::Value {
    serde_saphyr::from_str(&format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS]\nname: J\n{body}"
    ))
    .unwrap()
}

fn env(body: &str) -> serde_json::Value {
    serde_saphyr::from_str(&format!(
        "specificationVersion: environment-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS]\n{body}"
    ))
    .unwrap()
}

/// A Job Template that also lists ENV_DAEMON and COLOCATED_SERVICE (RFC 0014).
fn job_rfc0014(body: &str) -> serde_json::Value {
    serde_saphyr::from_str(&format!(
        "specificationVersion: jobtemplate-2023-09\n\
         extensions: [EXPR, ENV_PARAMS, SERVICE, WRAP_ACTIONS, ENV_DAEMON, COLOCATED_SERVICE]\n\
         name: J\n{body}"
    ))
    .unwrap()
}

/// One row for each case of "Echoed names" 2 and 3 that no corpus template
/// reaches, run as the corpus is: each Job Template validated as written,
/// and checked and created with its attachments after [`lengthen`]. A row
/// names its case, and fails unless one of its messages shows a name
/// shortened, so that a row that reaches no message is not vacuous.
fn case_table(dir: &str) -> Vec<String> {
    let step = |deps: &str| {
        format!("steps:\n- name: S\n{deps}  script: {{actions: {{onRun: {{command: run}}}}}}\n")
    };
    let needs_p = env(
        "environment: {name: NE, envParameterDefinitions: [{name: P, type: INT}], variables: {V: v}}\n",
    );
    let on_request = env("environment: {name: NE, activation: ON_REQUEST, variables: {V: v}}\n");
    let rows: Vec<(&str, serde_json::Value, Vec<serde_json::Value>)> = vec![
        (
            "2: an Environment's dependency naming a Step or an Environment",
            job(&format!(
                "jobEnvironments:\n- name: E\n  dependencies: [{{dependsOn: S}}, \
                 {{environment: E}}]\n  variables: {{V: v}}\n{}",
                step("")
            )),
            vec![],
        ),
        (
            "2: a Service's unknown or repeated dependsOn, and the hint",
            job(&format!(
                "services:\n{}{}",
                svc("C", "  dependencies: [{dependsOn: X}, {dependsOn: X}]\n"),
                step("  dependencies: [{service: C}, {dependsOn: C}]\n")
            )),
            vec![],
        ),
        (
            "2: a Service.* reference that is not listed, from a Step, a Step Environment \
             and a Job Environment",
            job(&format!(
                "jobEnvironments:\n- name: E\n  variables: {{V: \"{{{{ Service.C.main.port }}}}\"}}\n\
                 services:\n{}steps:\n- name: S\n  stepEnvironments:\n  - name: T\n    \
                 variables: {{V: \"{{{{ Service.C.main.port }}}}\"}}\n  script: {{actions: \
                 {{onRun: {{command: run, args: [\"{{{{ Service.C.main.port }}}}\"]}}}}}}\n",
                svc("C", "")
            )),
            vec![],
        ),
        (
            "2: an unused Service's listing Environments",
            job(&format!(
                "jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  dependencies: \
                 [{{service: C}}]\n  variables: {{V: v}}\nservices:\n{}{}",
                svc("C", ""),
                step("")
            )),
            vec![],
        ),
        (
            "2: §4.3 WRAP_ACTIONS constraint 6 at template validation and at job creation",
            job(&format!(
                "jobEnvironments:\n- name: W\n  script: {{actions: {{onWrapEnvEnter: {{command: \
                 c}}}}}}\n{}",
                step("")
            )),
            vec![env("environment:\n  name: NE\n  script: {actions: {onWrapEnvEnter: {command: c}}}\n")],
        ),
        (
            "2: an attached Service's entries (§3.2.1 items 2 and 3)",
            job(&format!(
                "externalServices:\n- name: C\n  ports: [{{name: main}}]\n{}",
                step("  dependencies: [{service: C}]\n")
            )),
            vec![
                on_request.clone(),
                on_request.clone(),
                env(&format!(
                    "services:\n{}",
                    svc(
                        "C",
                        "  dependencies: [{environment: NE, required: false}, {environment: ME, \
                         required: false}]\n"
                    )
                )),
            ],
        ),
        (
            "2: an attached Service's required entry (§1.2 item 6 constraint 5) at job creation",
            job(&format!(
                "externalServices:\n- name: C\n  ports: [{{name: main}}]\n{}",
                step("  dependencies: [{service: C}]\n")
            )),
            vec![
                on_request.clone(),
                env(&format!(
                    "parameterDefinitions: [{{name: U, type: BOOL, default: true}}]\nservices:\n{}",
                    svc("C", "  dependencies: [{environment: NE, enableIf: Param.U}]\n")
                )),
            ],
        ),
        (
            "2: an attached Service's hidden and unreachable Environments (§3.2.1 items 3 \
             and 4)",
            job(&format!(
                "externalServices:\n- name: C\n  ports: [{{name: main}}]\n{}",
                step("  dependencies: [{service: C}, {environment: NE, enableIf: false}]\n")
            )),
            vec![
                needs_p.clone(),
                needs_p.clone(),
                env(&format!("services:\n{}", svc("C", ""))),
            ],
        ),
        (
            "2: a Service's wrap layers",
            job(&format!(
                "jobEnvironments:\n- name: W1\n  activation: ON_REQUEST\n  script: {{actions: \
                 {{onWrapEnvEnter: {{command: c}}, onWrapEnvExit: {{command: c}}, onWrapTaskRun: \
                 {{command: c}}, onWrapServiceRun: {{command: c}}, onWrapServiceHealthCheck: \
                 {{command: c}}, onWrapServiceEnter: {{command: c}}, onWrapServiceExit: \
                 {{command: c}}}}}}\n- name: W2\n  activation: ON_REQUEST\n  script: {{actions: \
                 {{onWrapEnvEnter: {{command: c}}, onWrapEnvExit: {{command: c}}, onWrapTaskRun: \
                 {{command: c}}, onWrapServiceRun: {{command: c}}, onWrapServiceHealthCheck: \
                 {{command: c}}, onWrapServiceEnter: {{command: c}}, onWrapServiceExit: \
                 {{command: c}}}}}}\nservices:\n{}{}",
                svc("C", "  dependencies: [{environment: W1}, {environment: W2}]\n"),
                step("  dependencies: [{service: C}]\n")
            )),
            vec![],
        ),
        (
            "3: a Service's environment: entries (§3.2 constraints 3, 5, 7 and 8)",
            job(&format!(
                "jobEnvironments:\n- name: E\n  envParameterDefinitions: [{{name: P, type: \
                 INT}}]\n  variables: {{V: v}}\n- name: F\n  variables: {{V: v}}\nservices:\n{}{}",
                svc(
                    "C",
                    "  dependencies: [{environment: E}, {environment: E, required: false}, \
                     {environment: F, parameters: {Q: 1}}, {environment: F, enableIf: false}]\n"
                ),
                step("  dependencies: [{service: C}, {environment: E, parameters: {P: 1}}]\n")
            )),
            vec![],
        ),
        (
            "3: an attached Service's environment: entries and enableIf (§3.2 constraint 7, \
             item 3.2) at job creation",
            job(&format!(
                "parameterDefinitions: [{{name: B, type: BOOL, default: false}}]\n\
                 externalServices:\n- name: C\n  ports: [{{name: main}}]\n{}",
                step("  dependencies: [{service: C}, {environment: NE, parameters: {P: 1}}]\n")
            )),
            vec![
                env(
                    "environment: {name: NE, activation: ALWAYS, envParameterDefinitions: \
                     [{name: P, type: INT}], variables: {V: v}}\n",
                ),
                env(&format!(
                    "parameterDefinitions: [{{name: B, type: BOOL, default: false}}]\nservices:\n{}",
                    svc(
                        "C",
                        "  dependencies: [{environment: NE, required: false, enableIf: Param.B}]\n"
                    )
                )),
            ],
        ),
        (
            "2: an attached Service's own environment hides an earlier one (§3.2.1 item 4)",
            job(&step("")),
            vec![
                env("environment: {name: NE, variables: {V: v}}\n"),
                env(&format!(
                    "services:\n{}environment:\n  name: NE\n  activation: ON_REQUEST\n  \
                     dependencies: [{{service: C}}]\n  variables: {{V: v}}\n",
                    svc("C", "  dependencies: [{environment: NE, enableIf: false}]\n")
                )),
            ],
        ),
        (
            "3: a Service's missing parameter of an attached Environment (§3.2 constraint 7) \
             at the check and job creation",
            job(&format!(
                "services:\n{}{}",
                svc("C", ""),
                step("  dependencies: [{service: C}, {environment: NE, parameters: {P: 1}}]\n")
            )),
            vec![needs_p.clone()],
        ),
        (
            "3: a Service's disabled entry for an ALWAYS Environment (§3.2 item 3.2) at \
             template validation",
            job(&format!(
                "jobEnvironments:\n- name: E\n  activation: ALWAYS\n  variables: {{V: v}}\n\
                 services:\n{}{}",
                svc("C", "  dependencies: [{environment: E, enableIf: false}]\n"),
                step("  dependencies: [{service: C}]\n")
            )),
            vec![],
        ),
        (
            "2: a Service's wrap layers from attached documents",
            job(&format!(
                "services:\n{}{}",
                svc("C", "  dependencies: [{environment: W1}, {environment: W2}]\n"),
                step("  dependencies: [{service: C}]\n")
            )),
            ["W1", "W2"]
                .map(|w| {
                    env(&format!(
                        "environment:\n  name: {w}\n  activation: ON_REQUEST\n  script: \
                         {{actions: {{onWrapEnvEnter: {{command: c}}, onWrapEnvExit: {{command: \
                         c}}, onWrapTaskRun: {{command: c}}, onWrapServiceRun: {{command: c}}, \
                         onWrapServiceHealthCheck: {{command: c}}, onWrapServiceEnter: \
                         {{command: c}}, onWrapServiceExit: {{command: c}}}}}}\n"
                    ))
                })
                .to_vec(),
        ),
        (
            "3: a Service's combined host requirements (§3.3.3)",
            job(&format!(
                "jobEnvironments:\n- name: E\n  hostRequirements: {{attributes: [{{name: \
                 attr.worker.os.family, anyOf: [linux]}}]}}\n  variables: {{V: v}}\nservices:\n{}{}",
                svc(
                    "C",
                    "  hostRequirements: {attributes: [{name: attr.worker.os.family, anyOf: \
                     [windows]}]}\n"
                ),
                step("  dependencies: [{service: C}]\n")
            )),
            vec![],
        ),
        (
            "2: ENV_DAEMON §4.6.3, a Job Template wrapper before a Job and a Step \
             Environment's daemons, at template validation",
            job_rfc0014(
                "jobEnvironments:\n- name: W\n  script: {actions: {onWrapEnvEnter: {command: c}, \
                 onWrapEnvExit: {command: c}, onWrapTaskRun: {command: c}}}\n- name: D\n  \
                 ports: [{name: main}]\n  healthCheck: {type: TCP_CONNECT, ports: [main]}\n  \
                 script: {actions: {onDaemonRun: {command: d}}}\nsteps:\n- name: S\n  \
                 stepEnvironments:\n  - name: T\n    healthCheck: {type: STDOUT}\n    script: \
                 {actions: {onDaemonRun: {command: d}}}\n  script: {actions: {onRun: {command: \
                 run}}}\n",
            ),
            vec![],
        ),
        (
            "2: ENV_DAEMON §4.6.3, an attached wrapper before a Job and a Step Environment's \
             daemons, at the check and job creation",
            job_rfc0014(
                "jobEnvironments:\n- name: D\n  ports: [{name: main}]\n  healthCheck: {type: \
                 TCP_CONNECT, ports: [main]}\n  script: {actions: {onDaemonRun: {command: d}}}\n\
                 steps:\n- name: S\n  stepEnvironments:\n  - name: T\n    healthCheck: {type: \
                 STDOUT}\n    script: {actions: {onDaemonRun: {command: d}}}\n  script: \
                 {actions: {onRun: {command: run}}}\n",
            ),
            vec![env(
                "environment:\n  name: NW\n  script: {actions: {onWrapEnvEnter: {command: c}, \
                 onWrapEnvExit: {command: c}, onWrapTaskRun: {command: c}}}\n",
            )],
        ),
        (
            "2: COLOCATED_SERVICE §9.10 constraint 1 through a Job Environment, at template \
             validation",
            job_rfc0014(&format!(
                "jobEnvironments:\n- name: E\n  activation: BY_DEFAULT\n  dependencies: \
                 [{{service: L}}]\n  variables: {{V: v}}\nservices:\n{}{}{}",
                svc("A", ""),
                svc("L", "  placement: WITH_CONSUMERS\n  dependencies: [{environment: E, enableIf: false}]\n"),
                step("  dependencies: [{service: A}]\n")
            )),
            vec![],
        ),
        (
            "2: COLOCATED_SERVICE §9.10 constraint 1 through a Job Environment, at job creation",
            job_rfc0014(&format!(
                "parameterDefinitions: [{{name: B, type: BOOL, default: true}}]\n\
                 jobEnvironments:\n- name: E\n  activation: ON_REQUEST\n  dependencies: \
                 [{{service: L}}]\n  variables: {{V: v}}\nservices:\n{}{}{}",
                svc("A", "  dependencies: [{environment: E, enableIf: Param.B}]\n"),
                svc("L", "  placement: WITH_CONSUMERS\n"),
                step("  dependencies: [{service: A}]\n")
            )),
            vec![],
        ),
    ];
    let mut out = Vec::new();
    for (case, jt, ets) in rows {
        let found: Vec<Found> = validate(case, &jt, true)
            .into_iter()
            .chain(check_and_create(case, &jt, &ets, dir))
            .collect();
        if !found.iter().any(|f| f.message.text.contains("Q...")) {
            out.push(format!("{case}: no message shows a shortened name"));
        }
        out.extend(breaches(&found));
    }
    out
}
