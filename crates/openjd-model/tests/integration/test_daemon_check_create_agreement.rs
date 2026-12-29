// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! A standing differential test of `check_environment_templates` against
//! `create_job` over an Environment's daemon's numeric fields (RFC 0014,
//! Template Schemas §4.6.2), the daemon counterpart of
//! `test_service_check_create_agreement`: generated submissions, each run
//! through both functions with the default Job Parameter values. For a
//! submission whose fields read only `Job.EnvNames` and literals, which the
//! check knows, the two results must be the same, byte for byte; for one
//! that reads a Job Parameter, the check must not reject a submission job
//! creation accepts.
//!
//! The daemon is in a `jobEnvironments` entry, a `stepEnvironments` entry,
//! or an attached Environment Template, beside one or two other attached
//! Environments, so `len(Job.EnvNames)` is 2 or 3, 1 or 2, and 2 or 3
//! (a Step Environment is not in it), and a field that reads it takes
//! each place's values. The submissions are a
//! deterministic union of small products of the dimensions below, so that
//! every value of every dimension is taken and so are the pairs whose
//! agreement depends on more than one field: each health check beside each
//! restart policy, and a failing Step `let` beside each numeric field.
//!
//! Some submissions are edited after decoding ([`EDITS`]) to break a
//! health-check rule template validation checks (Template Schemas §4.6
//! constraints 2 and 4), which both functions must then reject, still
//! agreeing.

use openjd_model::template::{Environment, ServiceHealthCheck};
use openjd_model::{
    check_environment_templates, create_job, decode_environment_template, decode_job_template,
    preprocess_job_parameters, AttachedEnvironmentTemplate, CallerLimits, FormatString,
    JobParameterInputValues, PathParameterOptions,
};

const EXTS: &[&str] = &["EXPR", "ENV_PARAMS", "ENV_DAEMON"];

/// `len(Job.EnvNames)`, which the check knows.
const L: &str = "len(Job.EnvNames)";

/// One generated submission: an index into each dimension's values.
#[derive(Clone, Copy, Debug, Default)]
struct Case {
    /// 0: a `jobEnvironments` entry; 1: a `stepEnvironments` entry of
    /// Step `A`; 2: an attached Environment Template's `environment`.
    place: usize,
    /// 0: one other attached Environment; 1: two.
    envs: usize,
    ports: usize,
    hc: usize,
    rp: usize,
    timeout: usize,
    /// 0: none; 1: a Step `let` binding of `A` that fails.
    let_: usize,
    /// An edit after decoding ([`EDITS`]).
    edit: usize,
}

/// The edits of the decoded daemon, each breaking a rule template
/// validation checks: 0 none; 1 its `healthCheck` removed; 2 its
/// `onDaemonHealthCheck` removed, or added beside a check that is not
/// `COMMAND`; 3 its `readinessTimeoutSeconds` set to a literal `0`; 4 a
/// `STDOUT` check's `healthIntervalSeconds` removed beside its
/// `failureThreshold` (no change for any other check).
const EDITS: usize = 5;

const PORTS: [&str; 2] = ["", "ports: [{name: main}]"];

fn health_checks() -> Vec<String> {
    vec![
        "{type: STDOUT}".to_string(),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ null if {L} < 4 else 5 }}}}\", failureThreshold: 3}}"),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ {L} - 1 }}}}\", failureThreshold: 3}}"),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ null if {L} == 2 else 5 }}}}\", failureThreshold: \"{{{{ null if {L} == 3 else 2 }}}}\"}}"),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ null if {L} < 4 else 5 }}}}\", failureThreshold: \"{{{{ 1 // ({L} - 1) }}}}\"}}"),
        "{type: STDOUT, healthIntervalSeconds: \"{{ null if Param.Num > 0 else 5 }}\", failureThreshold: 3}".to_string(),
        format!("{{type: TCP_CONNECT, readinessTimeoutSeconds: \"{{{{ {L} - 1 }}}}\", healthIntervalSeconds: \"{{{{ {L} - 1 }}}}\"}}"),
        format!("{{type: COMMAND, readinessIntervalSeconds: \"{{{{ 1 // ({L} - 1) }}}}\"}}"),
        format!("{{type: STDOUT, readinessTimeoutSeconds: \"a{{{{ {L} }}}}\"}}"),
    ]
}

fn restart_policies() -> Vec<String> {
    vec![
        String::new(),
        format!("restartPolicy: {{maxRestarts: \"{{{{ {L} }}}}\"}}"),
        format!("restartPolicy: {{maxRestarts: \"{{{{ {L} - 3 }}}}\"}}"),
        "restartPolicy: {maxRestarts: \"{{ Param.Num - 9000 }}\"}".to_string(),
        format!("restartPolicy: {{maxRestarts: \"{{{{ 1 // ({L} - 1) }}}}\"}}"),
    ]
}

/// No `timeout`; one that fails with one Environment of the Job; one that
/// fails with fewer than ten.
const TIMEOUTS: [&str; 3] = [
    "",
    ", timeout: \"{{ len(Job.EnvNames) - 1 }}\"",
    ", timeout: \"{{ len(Job.EnvNames) - 9 }}\"",
];

/// The number of values of each dimension, in [`Case`] field order.
fn sizes() -> [usize; 8] {
    [
        3,
        2,
        PORTS.len(),
        health_checks().len(),
        restart_policies().len(),
        TIMEOUTS.len(),
        2,
        EDITS,
    ]
}

fn set(case: &mut Case, dim: usize, v: usize) {
    match dim {
        0 => case.place = v,
        1 => case.envs = v,
        2 => case.ports = v,
        3 => case.hc = v,
        4 => case.rp = v,
        5 => case.timeout = v,
        6 => case.let_ = v,
        _ => case.edit = v,
    }
}

/// Every combination of the dimensions `dims`, the others at 0.
fn product(dims: &[usize]) -> Vec<Case> {
    let sizes = sizes();
    let mut out = vec![Case::default()];
    for &d in dims {
        out = out
            .into_iter()
            .flat_map(|c| {
                (0..sizes[d]).map(move |v| {
                    let mut c = c;
                    set(&mut c, d, v);
                    c
                })
            })
            .collect();
    }
    out
}

/// The generated submissions.
fn cases() -> Vec<Case> {
    const PLACE: usize = 0;
    const ENVS: usize = 1;
    const PORTS_: usize = 2;
    const HC: usize = 3;
    const RP: usize = 4;
    const TIMEOUT: usize = 5;
    const LET: usize = 6;
    const EDIT: usize = 7;
    [
        // Each numeric field's values, where the daemon is.
        &[PLACE, ENVS, PORTS_, HC, RP][..],
        // The action's own timeout beside each rule.
        &[PLACE, ENVS, HC, TIMEOUT],
        &[PLACE, RP, TIMEOUT],
        // A failing Step `let` beside each numeric field.
        &[PLACE, LET, HC, RP],
        // Each edit beside each health check.
        &[PLACE, ENVS, HC, EDIT],
    ]
    .iter()
    .flat_map(|dims| product(dims))
    .collect()
}

/// Whether a field of `case` reads a Job Parameter.
fn reads_param(case: &Case) -> bool {
    case.hc == 5 || case.rp == 3
}

/// The daemon's Environment `D` of `case`, as a mapping whose first line
/// follows a list entry's `- ` and whose later lines start with `indent`.
fn daemon(case: &Case, indent: &str) -> String {
    let hc = &health_checks()[case.hc];
    let mut lines = vec!["name: D".to_string()];
    lines.extend([
        PORTS[case.ports].to_string(),
        restart_policies()[case.rp].clone(),
    ]);
    lines.push(format!("healthCheck: {hc}"));
    lines.push("script:".to_string());
    lines.push("  actions:".to_string());
    lines.push(format!(
        "    onDaemonRun: {{command: d{}}}",
        TIMEOUTS[case.timeout]
    ));
    if hc.starts_with("{type: COMMAND") {
        lines.push("    onDaemonHealthCheck: {command: probe}".to_string());
    }
    let lines: Vec<String> = lines.into_iter().filter(|l| !l.is_empty()).collect();
    format!("{}\n", lines.join(&format!("\n{indent}")))
}

/// The Job Template and the attachments of `case`.
fn submission(case: &Case) -> (String, Vec<String>) {
    let params = "parameterDefinitions: [{name: Num, type: INT, default: 8001}]\n";
    let mut atts: Vec<String> = (0..=case.envs)
        .map(|i| {
            format!(
                "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_PARAMS]\n\
                 environment: {{name: E{i}, variables: {{K: v}}}}\n"
            )
        })
        .collect();
    let mut job_envs = String::new();
    let mut step_envs = String::new();
    match case.place {
        0 => job_envs = format!("jobEnvironments:\n- {}", daemon(case, "  ")),
        1 => step_envs = format!("  stepEnvironments:\n  - {}", daemon(case, "    ")),
        _ => atts.push(format!(
            "specificationVersion: environment-2023-09\nextensions: [EXPR, ENV_PARAMS, ENV_DAEMON]\n\
             environment:\n  {}",
            daemon(case, "  ")
        )),
    }
    let step_let = if case.let_ == 1 {
        format!("  let: [\"x = 1 // ({L} - 1)\"]\n")
    } else {
        String::new()
    };
    let jt = format!(
        "specificationVersion: jobtemplate-2023-09\nextensions: [EXPR, ENV_PARAMS, ENV_DAEMON]\n\
         name: J\n{params}{job_envs}steps:\n- name: A\n{step_let}{step_envs}  \
         script: {{actions: {{onRun: {{command: run}}}}}}\n"
    );
    (jt, atts)
}

/// What one function gives for a submission: `Ok(())` or the error text.
type Outcome = Result<(), String>;

/// Apply `case`'s edit ([`EDITS`]) to the daemon `env`, and whether it
/// made a change.
fn edit_daemon(case: &Case, env: &mut Environment) -> bool {
    match case.edit {
        1 => env.health_check.take().is_some(),
        2 => {
            let is_command = matches!(env.health_check, Some(ServiceHealthCheck::Command { .. }));
            let actions = &mut env.script.as_mut().unwrap().actions;
            if is_command {
                actions.on_daemon_health_check = None;
            } else {
                actions.on_daemon_health_check = actions.on_daemon_run.clone();
            }
            true
        }
        3 => {
            let zero = Some(FormatString::new("0").unwrap());
            match env.health_check.as_mut().unwrap() {
                ServiceHealthCheck::TcpConnect {
                    readiness_timeout_seconds,
                    ..
                }
                | ServiceHealthCheck::Command {
                    readiness_timeout_seconds,
                    ..
                }
                | ServiceHealthCheck::Stdout {
                    readiness_timeout_seconds,
                    ..
                } => *readiness_timeout_seconds = zero,
            }
            true
        }
        4 => match env.health_check.as_mut().unwrap() {
            ServiceHealthCheck::Stdout {
                health_interval_seconds,
                failure_threshold: Some(_),
                ..
            } => health_interval_seconds.take().is_some(),
            _ => false,
        },
        _ => false,
    }
}

/// What each function gives for `case`, and whether its edit made a
/// change, or `None` when a document does not decode (template validation
/// rejects it, so neither function sees it).
fn run(case: &Case, dir: &str) -> Option<(Outcome, Outcome, bool)> {
    let (jt, atts) = submission(case);
    let yaml = |s: &str| -> serde_json::Value { serde_saphyr::from_str(s).unwrap() };
    let mut jt = decode_job_template(yaml(&jt), Some(EXTS), &CallerLimits::default()).ok()?;
    let mut ets = atts
        .iter()
        .map(|a| decode_environment_template(yaml(a), Some(EXTS), &CallerLimits::default()).ok())
        .collect::<Option<Vec<_>>>()?;
    let daemon = match case.place {
        0 => &mut jt.job_environments.as_mut().unwrap()[0],
        1 => &mut jt.steps[0].step_environments.as_mut().unwrap()[0],
        _ => ets.last_mut().unwrap().environment.as_mut().unwrap(),
    };
    let edited = edit_daemon(case, daemon);
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets.iter().map(Into::into).collect();
    let ctx = jt.default_validation_context();
    let checked = check_environment_templates(&jt, &attached, &ctx)
        .map(|_| ())
        .map_err(|e| e.to_string());
    let created = preprocess_job_parameters(
        &jt,
        &JobParameterInputValues::default(),
        &attached,
        &PathParameterOptions::new(dir, dir),
    )
    .map_err(|e| e.to_string())
    .and_then(|values| {
        create_job(&jt, &attached, &values, &ctx)
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    Some((checked, created, edited))
}

#[test]
fn check_and_create_agree_on_generated_daemon_submissions() {
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap().to_string();
    let cases = cases();
    let mut decoded = 0;
    let mut rejected = 0;
    let mut edits = [0; EDITS];
    let mut disagree = Vec::new();
    for case in &cases {
        let Some((checked, created, edited)) = run(case, &dir) else {
            continue;
        };
        decoded += 1;
        rejected += usize::from(created.is_err());
        edits[case.edit] += usize::from(edited);
        // An edited daemon breaks a rule template validation checks, so
        // job creation must reject it.
        let wrong = (edited && created.is_ok())
            || if reads_param(case) {
                checked.is_err() && created.is_ok()
            } else {
                checked != created
            };
        if wrong && disagree.len() < 5 {
            disagree.push(format!(
                "{case:?}\n{}\ncheck:  {checked:?}\ncreate: {created:?}",
                submission(case).0
            ));
        } else if wrong {
            disagree.push(String::new());
        }
    }
    // Most generated submissions decode, both outcomes occur, and every
    // edit is made, so the test is not vacuous.
    assert!(edits[1..].iter().all(|&n| n > 0), "edits made: {edits:?}");
    assert!(
        decoded * 10 >= cases.len() * 7,
        "{decoded} of {}",
        cases.len()
    );
    assert!(
        rejected * 5 >= decoded && rejected * 5 <= decoded * 4,
        "{rejected} of {decoded} rejected"
    );
    assert!(
        disagree.is_empty(),
        "{} of {decoded} disagree; the first:\n{}",
        disagree.len(),
        disagree
            .iter()
            .filter(|d| !d.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n---\n")
    );
}
