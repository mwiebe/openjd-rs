// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! A standing differential test of `check_environment_templates` against
//! `create_job` over a Service's resolved fields (RFC 0009): generated
//! submissions, each run through both functions with the default Job
//! Parameter values. For a submission whose fields read only
//! `Job.EnvNames` and literals, which the check knows, the two results must
//! be the same, byte for byte; for one that reads a Job Parameter, the check
//! must not reject a submission job creation accepts (it rejects only what
//! job creation rejects for every value).
//!
//! The submissions are a deterministic union of small products of the
//! dimensions below, so that every value of every dimension is taken and so
//! are the pairs whose agreement depends on more than one field: a failing
//! `let` beside each numeric field, a rule beside a later field or Service,
//! a Service with a check failure attached and used or unused, each pair of
//! aborts, an Environment's own `enableIf` evaluated or its
//! `hostRequirements` resolved for the Job or for a Service that requests
//! it, a
//! wrapper the Sessions of a used Service would enter, and a `ports`,
//! `services` or health-check `ports` list edited after decoding to one
//! that job creation must reject ([`EDITS`]). With [`Case::long`], the
//! Step's and every Environment's name are edited to [`LONG_NAME`]
//! characters, and neither function's messages may echo one whole, except
//! where openjd-rs's own messages name the Step ([`echoes_a_long_name`]).

use openjd_model::{
    check_environment_templates, create_job, decode_environment_template, decode_job_template,
    preprocess_job_parameters, AttachedEnvironmentTemplate, CallerLimits, JobParameterInputValues,
    PathParameterOptions,
};

const EXTS: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "SERVICE",
    "WRAP_ACTIONS",
    "FEATURE_BUNDLE_1",
];

/// `len(Job.EnvNames)`, which the check knows.
const L: &str = "len(Job.EnvNames)";

/// Where the Service `R` under test is.
#[derive(Clone, Copy, Debug)]
enum Place {
    /// The Job Template's, listed by Step `A`.
    Job,
    /// An attachment's, required by the Job Template and listed by `A`.
    AttachedUsed,
    /// An attachment's that nothing lists.
    AttachedUnused,
}

/// One generated submission: an index into each dimension's values.
#[derive(Clone, Copy, Debug, Default)]
struct Case {
    place: usize,
    /// 0: one attached Environment; 1: two.
    envs: usize,
    port: usize,
    hc: usize,
    rp: usize,
    let_: usize,
    hr: usize,
    timeout: usize,
    entry: usize,
    /// 0: nothing; 1: a `variables` entry that fails; 2: a second Service
    /// after `R` whose `timeout` fails.
    body: usize,
    /// A failing `hostRequirements` amount of Step `A`.
    step_hr: usize,
    /// An `externalServices` entry no attachment matches.
    unmatched: usize,
    /// An attached `ON_REQUEST` Environment that nothing requests, so it is
    /// evaluated and resolved for the Job: 1, its own `enableIf` fails; 2,
    /// its `hostRequirements` fail, which a note on the Job's Services
    /// follows.
    lone_env: usize,
    /// A first attachment: a wrapping Environment with only the three
    /// Task-Session hooks, which the Sessions of a used Service must not
    /// enter (§4.3 WRAP_ACTIONS constraint 6).
    wrapper: usize,
    /// A list edited after decoding ([`EDITS`]).
    edit: usize,
    /// When `R` is attached: 1, its document's `environment`, which Step
    /// `A` requests, lists `R`, so that `R` is used though nothing else
    /// lists it.
    r_env: usize,
    /// 1: the Step's and every Environment's name, and every entry naming
    /// one, edited after decoding to [`LONG_NAME`] characters
    /// ([`lengthen_names`]).
    long: usize,
}

/// The length of a name [`lengthen_names`] gives, past the 64 characters a
/// `SERVICE` message shows of it.
const LONG_NAME: usize = 100;

/// A name of [`LONG_NAME`] characters starting with `name`. Every one
/// ends in a run of `L`s longer than a message may show.
fn long_name(name: &str) -> String {
    format!("{name}{}", "L".repeat(LONG_NAME - name.len()))
}

/// The edits of a decoded template, which template validation would
/// reject (Template Schemas §9 item 6, §9.8, §1.1 item 8 constraint 3):
/// none; `R`'s `ports` emptied; a port with no number appended to `R`'s,
/// named like its first; the requirement's (when `R` is attached and used)
/// emptied; a copy of its first port appended to it; a copy of `R`
/// appended to its `services`; `R`'s health check made a `TCP_CONNECT`
/// check that probes its first port twice (§9.4 item 2); and 30 ports the
/// provider does not declare appended to the requirement's (§1.2.2 item 2;
/// job creation rejects it, which template validation cannot know); and a
/// copy of the requirement appended to `externalServices` (§1.1 item 9);
/// and two copies of `R` appended to its `services`, named with a common
/// 70-character prefix and listing each other, a cycle whose labels shorten
/// alike (§3.2 constraint 12); twelve copies of `R` that nothing lists
/// appended to the Job Template's `services`, unused Services (§9.1 rule
/// 4); `R`'s `ports` grown to eleven; the requirement's grown to eleven
/// (§9 item 6, §9.8); and `R`'s `onHealthCheck` added or removed, so that
/// it is defined exactly when its health check is not `COMMAND` (§9.7
/// item 3).
const EDITS: usize = 14;

fn ports() -> Vec<String> {
    vec![
        "[{name: main}]".to_string(),
        format!("[{{name: a, port: \"{{{{ {L} + 8000 }}}}\"}}, {{name: b, port: \"{{{{ {L} + 8000 }}}}\"}}]"),
        format!("[{{name: a, port: \"{{{{ {L} + 8000 }}}}\"}}, {{name: b, port: 8001}}]"),
        format!("[{{name: a, port: \"{{{{ 1 // ({L} - 1) }}}}\"}}]"),
        "[{name: a, port: \"{{ Param.Num }}\"}, {name: b, port: 8001}]".to_string(),
        "[{name: a, port: \"{{ null }}\"}, {name: b, port: \"{{ null }}\"}]".to_string(),
        format!("[{{name: a, port: \"{{{{ {L} * 70000 }}}}\"}}, {{name: b, port: \"{{{{ {L} * 70000 }}}}\"}}]"),
        format!("[{{name: a, port: \"{{{{ {L} + 8000 }}}}\", protocol: UDP}}, {{name: b, port: 8001}}]"),
        format!("[{{name: a, port: \"{{{{ 8001 if {L} == 1 else Param.Num }}}}\"}}, {{name: b, port: 8001}}]"),
    ]
}

fn health_checks() -> Vec<String> {
    vec![
        "{type: STDOUT}".to_string(),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ null if {L} == 1 else 5 }}}}\", failureThreshold: 3}}"),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ {L} - 1 }}}}\", failureThreshold: 3}}"),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ null if {L} == 1 else 5 }}}}\", failureThreshold: \"{{{{ null if {L} == 2 else 2 }}}}\"}}"),
        format!("{{type: STDOUT, healthIntervalSeconds: \"{{{{ null if {L} == 1 else 5 }}}}\", failureThreshold: \"{{{{ 1 // ({L} - 1) }}}}\"}}"),
        "{type: STDOUT, healthIntervalSeconds: \"{{ null if Param.Num > 0 else 5 }}\", failureThreshold: 3}".to_string(),
        format!("{{type: TCP_CONNECT, readinessTimeoutSeconds: \"{{{{ {L} - 1 }}}}\", healthIntervalSeconds: \"{{{{ {L} - 1 }}}}\"}}"),
        format!("{{type: COMMAND, readinessIntervalSeconds: \"{{{{ 1 // ({L} - 1) }}}}\"}}"),
    ]
}

fn restart_policies() -> Vec<String> {
    vec![
        String::new(),
        format!("    restartPolicy: {{maxRestarts: \"{{{{ {L} }}}}\"}}\n"),
        format!("    restartPolicy: {{maxRestarts: \"{{{{ {L} - 1 }}}}\"}}\n"),
        format!("    restartPolicy: {{maxRestarts: \"{{{{ {L} }}}}\", completedTasks: KEEP}}\n"),
        "    restartPolicy: {maxRestarts: \"{{ Param.Num - 8000 }}\"}\n".to_string(),
        format!("    restartPolicy: {{maxRestarts: \"{{{{ {L} - 3 }}}}\"}}\n"),
    ]
}

fn lets() -> Vec<String> {
    vec![
        String::new(),
        format!("    let: [\"x = 1 // ({L} - 1)\"]\n"),
        format!("    let: [\"x = {L} + 8000\"]\n"),
    ]
}

fn host_requirements() -> Vec<String> {
    vec![
        String::new(),
        format!("    hostRequirements: {{amounts: [{{name: amount.worker.vcpu, min: \"{{{{ 1 // ({L} - 1) }}}}\"}}]}}\n"),
        "    hostRequirements: {amounts: [{name: amount.worker.vcpu, min: 1}]}\n".to_string(),
        format!("    hostRequirements: {{amounts: [{{name: amount.worker.vcpu, min: \"a{{{{ {L} }}}}\"}}]}}\n"),
    ]
}

/// No `timeout`; one that fails with one Environment of the Job; one that
/// fails with fewer than ten.
const TIMEOUTS: [&str; 3] = [
    "",
    ", timeout: \"{{ len(Job.EnvNames) - 1 }}\"",
    ", timeout: \"{{ len(Job.EnvNames) - 9 }}\"",
];

/// No entry; an entry whose `enableIf` fails; and an entry that requests
/// the `ON_REQUEST` Environment `Lone` ([`Case::lone_env`]), so that `Lone`
/// is evaluated for the Service rather than for the Job, unless the
/// Service has a check failure and is not in the Job.
fn entries() -> Vec<String> {
    vec![
        String::new(),
        format!("    dependencies: [{{environment: E0, required: false, enableIf: \"1 // ({L} * 0) == 1\"}}]\n"),
        "    dependencies: [{environment: Lone, required: false}]\n".to_string(),
    ]
}

/// The number of values of each dimension, in [`Case`] field order.
fn sizes() -> [usize; 17] {
    [
        3,
        2,
        ports().len(),
        health_checks().len(),
        restart_policies().len(),
        lets().len(),
        host_requirements().len(),
        TIMEOUTS.len(),
        entries().len(),
        3,
        2,
        2,
        3,
        2,
        EDITS,
        2,
        2,
    ]
}

fn set(case: &mut Case, dim: usize, v: usize) {
    match dim {
        0 => case.place = v,
        1 => case.envs = v,
        2 => case.port = v,
        3 => case.hc = v,
        4 => case.rp = v,
        5 => case.let_ = v,
        6 => case.hr = v,
        7 => case.timeout = v,
        8 => case.entry = v,
        9 => case.body = v,
        10 => case.step_hr = v,
        11 => case.unmatched = v,
        12 => case.lone_env = v,
        13 => case.wrapper = v,
        14 => case.edit = v,
        15 => case.r_env = v,
        _ => case.long = v,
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
    const PORT: usize = 2;
    const HC: usize = 3;
    const RP: usize = 4;
    const LET: usize = 5;
    const HR: usize = 6;
    const TIMEOUT: usize = 7;
    const ENTRY: usize = 8;
    const BODY: usize = 9;
    const STEP_HR: usize = 10;
    const UNMATCHED: usize = 11;
    const LONE_ENV: usize = 12;
    const WRAPPER: usize = 13;
    const EDIT: usize = 14;
    const R_ENV: usize = 15;
    const LONG: usize = 16;
    [
        // Each numeric field's values, where the Service is.
        &[PLACE, ENVS, PORT, HC][..],
        // The other fields of a Service, and its entry.
        &[PLACE, ENVS, RP, LET, HR, TIMEOUT, ENTRY],
        // A failing `let` beside each numeric field.
        &[PLACE, LET, PORT, HC],
        &[PLACE, LET, RP, HR],
        // A rule beside a later field or Service.
        &[PLACE, PORT, HC, BODY],
        &[PLACE, RP, BODY, TIMEOUT],
        // Each pair of aborts, and a failure to match.
        &[PLACE, ENVS, HR, STEP_HR, UNMATCHED, LET],
        // An Environment's own `enableIf` evaluated, or its
        // `hostRequirements` resolved, for the Job or for a Service that
        // requests it, beside a Service that is or is not in the Job.
        &[PLACE, ENVS, LONE_ENV, TIMEOUT, PORT, ENTRY],
        // An attached Service listed only by its document's `environment`.
        &[PLACE, LONE_ENV, ENTRY, R_ENV, TIMEOUT],
        // A used Service with or without a check failure, beside a wrapper
        // its Sessions would enter.
        &[PLACE, WRAPPER, TIMEOUT, PORT, ENVS],
        // An edited `ports` list beside each numeric field, a failing
        // field, a second Service and a failure to match.
        &[PLACE, EDIT, PORT, HC],
        &[PLACE, EDIT, ENVS, LET, BODY, UNMATCHED],
        // Long Step and Environment names in every message the Service's
        // Environments and wrapper reach, beside a failing Step or
        // Environment host requirement, and with each edit.
        &[PLACE, LONG, ENVS, ENTRY, LONE_ENV, R_ENV, WRAPPER],
        &[PLACE, LONG, STEP_HR, UNMATCHED, HR, TIMEOUT],
        &[PLACE, LONG, EDIT],
    ]
    .iter()
    .flat_map(|dims| product(dims))
    .collect()
}

/// Whether a field of `case` reads a Job Parameter.
fn reads_param(case: &Case) -> bool {
    matches!(case.port, 4 | 8) || case.hc == 5 || case.rp == 4
}

/// The Job Template and the attachments of `case`.
fn submission(case: &Case) -> (String, Vec<String>) {
    let place = [Place::Job, Place::AttachedUsed, Place::AttachedUnused][case.place];
    let body = match case.body {
        1 => format!("    variables: {{V: \"{{{{ 1 // ({L} - 1) }}}}\"}}\n"),
        _ => String::new(),
    };
    let svc = format!(
        "  - name: R\n{}{}{}{}{body}    ports: {}\n    healthCheck: {}\n    script: {{actions: {{onRun: {{command: run{}}}}}}}\n",
        lets()[case.let_],
        host_requirements()[case.hr],
        entries()[case.entry],
        restart_policies()[case.rp],
        ports()[case.port],
        health_checks()[case.hc],
        TIMEOUTS[case.timeout],
    );
    let second = if case.body == 2 {
        "  - name: Second\n    ports: [{name: main}]\n    healthCheck: {type: STDOUT}\n    script: {actions: {onRun: {command: run, timeout: \"{{ len(Job.EnvNames) - 1 }}\"}}}\n"
    } else {
        ""
    };
    let params = "parameterDefinitions: [{name: Num, type: INT, default: 8001}]\n";
    let mut atts: Vec<String> = (0..=case.envs)
        .map(|i| {
            format!(
                "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR]\n\
                 environment: {{name: E{i}, variables: {{K: v}}}}\n"
            )
        })
        .collect();
    if case.wrapper == 1 {
        atts.insert(
            0,
            "specificationVersion: environment-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR, \
             WRAP_ACTIONS]\nenvironment:\n  name: QWrap\n  script:\n    actions:\n      \
             onWrapEnvEnter: {command: c}\n      onWrapTaskRun: {command: c}\n      \
             onWrapEnvExit: {command: c}\n"
                .to_string(),
        );
    }
    if case.lone_env == 1 {
        atts.push(
            "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR]\n\
             environment: {name: Lone, activation: ON_REQUEST, enableIf: \"1 // \
             (len(Job.EnvNames) * 0) == 1\", variables: {K: v}}\n"
                .to_string(),
        );
    } else if case.lone_env == 2 {
        atts.push(format!(
            "specificationVersion: environment-2023-09\nextensions: [ENV_PARAMS, EXPR]\n\
             environment: {{name: Lone, activation: ON_REQUEST, hostRequirements: \
             {{attributes: [{{name: custom:attr.f, anyOf: [\"{{{{ ['a'][{L} + 5] }}}}\"]}}]}}, \
             variables: {{K: v}}}}\n"
        ));
    }
    let mut external = String::new();
    let mut listed = Vec::new();
    match place {
        Place::Job => {
            listed.push("{service: R}".to_string());
            if case.body == 2 {
                listed.push("{service: Second}".to_string());
            }
        }
        Place::AttachedUsed => {
            // The requirement lists the first port the Service declares.
            let port = if case.port == 0 { "main" } else { "a" };
            external.push_str(&format!("  - name: R\n    ports: [{{name: {port}}}]\n"));
            listed.push("{service: R}".to_string());
        }
        Place::AttachedUnused => {}
    }
    let attached = !matches!(place, Place::Job);
    if attached && case.r_env == 1 {
        listed.push("{environment: EnvR}".to_string());
    }
    if case.unmatched == 1 {
        external.push_str("  - name: Missing\n    ports: [{name: main}]\n");
        listed.push("{service: Missing}".to_string());
    }
    let external = if external.is_empty() {
        String::new()
    } else {
        format!("externalServices:\n{external}")
    };
    let services = match place {
        Place::Job => format!("services:\n{svc}{second}"),
        _ => {
            let environment = if case.r_env == 1 {
                "environment: {name: EnvR, activation: ON_REQUEST, dependencies: [{service: R}], \
                 variables: {K: v}}\n"
            } else {
                ""
            };
            atts.push(format!(
                "specificationVersion: environment-2023-09\nextensions: [SERVICE, ENV_PARAMS, \
                 EXPR, FEATURE_BUNDLE_1]\n{params}{environment}services:\n{svc}{second}"
            ));
            String::new()
        }
    };
    let deps = if listed.is_empty() {
        String::new()
    } else {
        format!("    dependencies: [{}]\n", listed.join(", "))
    };
    let step_hr = if case.step_hr == 1 {
        format!(
            "    hostRequirements: {{amounts: [{{name: amount.worker.vcpu, min: \"{{{{ 3 // ({L} - \
             1) }}}}\"}}]}}\n"
        )
    } else {
        String::new()
    };
    let jt = format!(
        "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR, \
         FEATURE_BUNDLE_1]\nname: J\n{params}{external}{services}steps:\n  - name: A\n{deps}{step_hr}    \
         script: {{actions: {{onRun: {{command: run}}}}}}\n"
    );
    (jt, atts)
}

/// Apply `case`'s edit ([`EDITS`]) to the decoded `jt` and `ets`, and
/// whether it made a change (a requirement's edit needs a requirement).
fn edit_ports(
    case: &Case,
    jt: &mut openjd_model::template::JobTemplate,
    ets: &mut [openjd_model::template::EnvironmentTemplate],
) -> bool {
    let services = match ets.last_mut().and_then(|et| et.services.as_mut()) {
        Some(services) => services,
        None => jt.services.as_mut().expect("R is the Job Template's"),
    };
    if case.edit == 5 {
        let repeat = services[0].clone();
        services.push(repeat);
        return true;
    }
    if case.edit == 9 {
        let prefix = "r".repeat(70);
        let (x, y) = (format!("{prefix}_x"), format!("{prefix}_y"));
        let mut dep = openjd_model::template::StepDependency::on_service(y.clone());
        let mut first = services[0].clone();
        first.name = x.clone();
        first.dependencies = Some(vec![dep.clone()]);
        dep.service = Some(x);
        let mut second = services[0].clone();
        second.name = y;
        second.dependencies = Some(vec![dep]);
        services.extend([first, second]);
        return true;
    }
    if case.edit == 10 {
        // Only the Job Template's Services are rejected when unused.
        if ets.last().is_some_and(|et| et.services.is_some()) {
            return false;
        }
        let services = jt.services.as_mut().expect("R is the Job Template's");
        let unused = services[0].clone();
        services.extend((0..12).map(|i| {
            let mut s = unused.clone();
            s.name = format!("U{i}");
            s
        }));
        return true;
    }
    if case.edit == 6 {
        let first = services[0].ports[0].name.clone();
        services[0].health_check = Some(openjd_model::template::ServiceHealthCheck::TcpConnect {
            ports: Some(vec![first.clone(), first]),
            readiness_interval_seconds: None,
            readiness_timeout_seconds: None,
            health_interval_seconds: None,
            failure_threshold: None,
        });
        return true;
    }
    let r = &mut services[0];
    match case.edit {
        1 => r.ports.clear(),
        11 => {
            let port = r.ports[0].clone();
            r.ports = (0..11)
                .map(|i| {
                    let mut p = port.clone();
                    p.name = format!("p{i}");
                    p.port = None;
                    p
                })
                .collect();
        }
        13 => {
            let actions = &mut r.script.actions;
            actions.on_health_check = match actions.on_health_check {
                Some(_) => None,
                None => Some(actions.on_run.clone()),
            };
        }
        2 => {
            let mut repeat = r.ports[0].clone();
            repeat.port = None;
            r.ports.push(repeat);
        }
        8 => {
            let Some(reqs) = jt.external_services.as_mut() else {
                return false;
            };
            let Some(req) = reqs.iter().find(|req| req.name == "R").cloned() else {
                return false;
            };
            reqs.push(req);
        }
        3 | 4 | 7 | 12 => {
            let Some(req) = jt
                .external_services
                .as_mut()
                .and_then(|reqs| reqs.iter_mut().find(|req| req.name == "R"))
            else {
                return false;
            };
            if case.edit == 3 {
                req.ports.clear();
            } else if case.edit == 12 {
                let port = req.ports[0].clone();
                req.ports.extend((1..11).map(|i| {
                    let mut p = port.clone();
                    p.name = format!("extra{i}");
                    p
                }));
            } else if case.edit == 7 {
                let port = req.ports[0].clone();
                req.ports.extend((0..30).map(|i| {
                    let mut p = port.clone();
                    p.name = format!("missing{i}");
                    p
                }));
            } else {
                let repeat = req.ports[0].clone();
                req.ports.push(repeat);
            }
        }
        _ => return false,
    }
    true
}

/// Give Step `A` and every Environment of `jt` and `ets` a name of
/// [`LONG_NAME`] characters, and every `environment:` entry the name it
/// named, lengthened alike.
fn lengthen_names(
    jt: &mut openjd_model::template::JobTemplate,
    ets: &mut [openjd_model::template::EnvironmentTemplate],
) {
    let lengthen = |deps: &mut Option<Vec<openjd_model::template::StepDependency>>| {
        for dep in deps.iter_mut().flatten() {
            if let Some(env) = dep.environment.as_mut() {
                *env = long_name(env);
            }
        }
    };
    for step in &mut jt.steps {
        step.name = long_name(&step.name);
        lengthen(&mut step.dependencies);
    }
    for svc in jt.services.iter_mut().flatten() {
        lengthen(&mut svc.dependencies);
    }
    for et in ets {
        if let Some(env) = et.environment.as_mut() {
            env.name = long_name(&env.name);
            lengthen(&mut env.dependencies);
        }
        for svc in et.services.iter_mut().flatten() {
            lengthen(&mut svc.dependencies);
        }
    }
}

/// Whether `text` echoes a name [`lengthen_names`] gave whole, other than
/// where openjd-rs's own messages name the Step (`… for Step '<name>'`, as
/// `Resolved for` and `Evaluated for` notes do) and in a dependency-cycle
/// message, which names each node whole (an open item).
fn echoes_a_long_name(text: &str) -> bool {
    // A shown name has at most 64 characters, so fewer `L`s than a whole
    // one, whose prefix has at most five.
    let run = "L".repeat(65);
    text.lines()
        .filter(|line| !line.contains("dependencies contain a cycle"))
        .any(|line| {
            line.replace(&format!("for Step '{}'", long_name("A")), "")
                .contains(&run)
        })
}

/// The results of `check_environment_templates`, with its warnings, and of
/// job creation, and whether the case's edit made a change.
type Outcome = (Result<String, String>, Result<(), String>, bool);

/// What each function gives for `case`, and whether its `ports` edit made a
/// change; or `None` when a document does not decode (template validation
/// rejects it, so neither function sees it).
fn run(case: &Case, dir: &str) -> Option<Outcome> {
    let (jt, atts) = submission(case);
    let yaml = |s: &str| -> serde_json::Value { serde_saphyr::from_str(s).unwrap() };
    let jt = decode_job_template(yaml(&jt), Some(EXTS), &CallerLimits::default()).ok()?;
    let ets = atts
        .iter()
        .map(|a| decode_environment_template(yaml(a), Some(EXTS), &CallerLimits::default()).ok())
        .collect::<Option<Vec<_>>>()?;
    let (mut jt, mut ets) = (jt, ets);
    let edited = edit_ports(case, &mut jt, &mut ets);
    if case.long == 1 {
        lengthen_names(&mut jt, &mut ets);
    }
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets.iter().map(Into::into).collect();
    let ctx = jt.default_validation_context();
    let checked = check_environment_templates(&jt, &attached, &ctx)
        .map(|warnings| {
            warnings
                .iter()
                .map(|w| format!("{}\n", w.message))
                .collect::<String>()
        })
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
fn check_and_create_agree_on_generated_service_submissions() {
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap().to_string();
    let cases = cases();
    let mut decoded = 0;
    let mut disagree = Vec::new();
    for case in &cases {
        let Some((checked, created, edited)) = run(case, &dir) else {
            continue;
        };
        decoded += 1;
        // An edited `ports` list is one template validation rejects, so job
        // creation must too.
        let checked_text = checked.as_ref().map_or_else(String::as_str, String::as_str);
        let created_text = created.as_ref().err().map_or("", String::as_str);
        let long = case.long == 1
            && (echoes_a_long_name(checked_text) || echoes_a_long_name(created_text));
        let checked_ok = checked.as_ref().map(|_| ()).map_err(Clone::clone);
        let wrong = long
            || (edited && created.is_ok())
            || if reads_param(case) {
                checked.is_err() && created.is_ok()
            } else {
                checked_ok != created
            };
        if wrong && disagree.len() < 5 {
            disagree.push(format!(
                "{case:?}\ncheck:  {checked:?}\ncreate: {created:?}"
            ));
        } else if wrong {
            disagree.push(String::new());
        }
    }
    // Most generated submissions decode, so the test is not vacuous.
    assert!(
        decoded * 10 >= cases.len() * 7,
        "{decoded} of {}",
        cases.len()
    );
    assert!(
        disagree.is_empty(),
        "{} disagree; the first:\n{}",
        disagree.len(),
        disagree
            .iter()
            .filter(|d| !d.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n---\n")
    );
}
