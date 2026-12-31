// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The rules of Template Schemas §9.1 (Service scope) and §3.2 constraint
//! 12 (the dependency graph) are implemented three times, once for each
//! stage that applies them: at template validation
//! (`template::service_scope::compute_service_scopes_with`), at job
//! creation (`job::create_job::composition::analyze`), and before the Job
//! is created over the combined Job (`job::create_job::services::certain_graph`,
//! for `check_environment_templates`). These tests pin the three to the
//! same answers on generated templates with no `exclusiveGroup`, whose
//! every `enableIf` is a literal or an attached Environment's
//! `Env.Param.p == 'on'` over literal values, where each stage that compares
//! knows every edge:
//!
//! - a Job Template alone: template validation's scope of every Service
//!   equals job creation's, and job creation and
//!   `check_environment_templates` accept every Job Template that template
//!   validation accepts;
//! - a Job Template with two attached Environment Templates of Services:
//!   `check_environment_templates` and job creation give the same result,
//!   cycles included, so neither counts an edge the other does not, and
//!   neither rejects an attached Service's own `hostRequirements` while its
//!   scope is empty (Template Schemas §1.2.2): some attached Services have
//!   an `anyOf` that resolves to no values, which both resolve, and which
//!   rejects the submission only when the Service is used.

use openjd_model::job::{self, ServiceScope};
use openjd_model::template::{compute_service_scopes, EnvironmentTemplate, JobTemplate};
use openjd_model::{
    check_environment_templates, create_job, decode_environment_template, decode_job_template,
    preprocess_job_parameters, AttachedEnvironmentTemplate, CallerLimits, JobParameterInputValues,
    PathParameterOptions,
};

const EXTS: &[&str] = &["SERVICE", "ENV_PARAMS", "EXPR"];

/// A small deterministic generator (xorshift64*), so a failure names the
/// seed that reproduces it.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

const ACTIVATIONS: [&str; 3] = ["ALWAYS", "BY_DEFAULT", "ON_REQUEST"];

/// The `environment:` entry an entity writes for Environment `name` of
/// `activation`, if any: it declines a `BY_DEFAULT` one or requests an
/// `ON_REQUEST` one, at random, and for one with the parameter `p`
/// (`with_p`) it may supply `p: on` or `p: off` in an enabled entry.
/// `optional` adds `required: false`.
fn environment_entry(
    rng: &mut Rng,
    name: &str,
    activation: &str,
    with_p: bool,
    optional: bool,
) -> Option<String> {
    let required = if optional { ", required: false" } else { "" };
    let p = |rng: &mut Rng| {
        if with_p && rng.chance(60) {
            format!(", parameters: {{p: \"{}\"}}", ["on", "off"][rng.below(2)])
        } else {
            String::new()
        }
    };
    match activation {
        "BY_DEFAULT" if rng.chance(40) => Some(format!(
            "{{environment: {name}, enableIf: false{required}}}"
        )),
        "ON_REQUEST" if rng.chance(50) => {
            let p = p(rng);
            Some(format!("{{environment: {name}{p}{required}}}"))
        }
        "ON_REQUEST" => None,
        _ => {
            let p = p(rng);
            (!p.is_empty()).then(|| format!("{{environment: {name}{p}{required}}}"))
        }
    }
}

fn dependencies(entries: &[String], indent: &str) -> String {
    if entries.is_empty() {
        String::new()
    } else {
        format!("{indent}dependencies: [{}]\n", entries.join(", "))
    }
}

const SCRIPT: &str = "script: {actions: {onRun: {command: run}}}";

/// A Job Template with up to 3 Steps, 3 Services and 2 Job Environments,
/// connected at random; `external` names `externalServices` entries the
/// Steps and Services may list.
fn job_template(rng: &mut Rng, external: &[&str], attached_envs: &[(&str, &str, bool)]) -> String {
    let n_steps = 1 + rng.below(3);
    let n_services = rng.below(4);
    let n_envs = rng.below(3);
    let envs: Vec<(String, &str)> = (0..n_envs)
        .map(|e| (format!("J{e}"), ACTIVATIONS[rng.below(3)]))
        .collect();
    let services: Vec<String> = (0..n_services).map(|k| format!("V{k}")).collect();
    let mut listable: Vec<String> = services.clone();
    listable.extend(external.iter().map(|s| s.to_string()));
    let entity_entries = |rng: &mut Rng, own: Option<&str>| {
        let mut out = Vec::new();
        for name in &listable {
            if Some(name.as_str()) != own && rng.chance(25) {
                out.push(format!("{{service: {name}}}"));
            }
        }
        for (name, activation) in &envs {
            out.extend(environment_entry(rng, name, activation, false, false));
        }
        for (name, activation, with_p) in attached_envs {
            out.extend(environment_entry(rng, name, activation, *with_p, true));
        }
        out
    };
    let mut s = String::from(
        "specificationVersion: jobtemplate-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR]\nname: G\n",
    );
    if !external.is_empty() {
        s.push_str("externalServices:\n");
        for name in external {
            s.push_str(&format!("  - {{name: {name}, ports: [{{name: main}}]}}\n"));
        }
    }
    if !envs.is_empty() {
        s.push_str("jobEnvironments:\n");
        for (name, activation) in &envs {
            let listed: Vec<String> = listable
                .iter()
                .filter(|_| rng.chance(30))
                .map(|n| format!("{{service: {n}}}"))
                .collect();
            s.push_str(&format!("  - name: {name}\n    activation: {activation}\n"));
            s.push_str(&dependencies(&listed, "    "));
            s.push_str("    variables: {K: v}\n");
        }
    }
    if !services.is_empty() {
        s.push_str("services:\n");
        for name in &services {
            let entries = entity_entries(rng, Some(name));
            s.push_str(&format!("  - name: {name}\n"));
            s.push_str(&dependencies(&entries, "    "));
            s.push_str(&format!("    ports: [{{name: main}}]\n    {SCRIPT}\n"));
        }
    }
    s.push_str("steps:\n");
    for i in 0..n_steps {
        let mut entries = entity_entries(rng, None);
        if i > 0 && rng.chance(30) {
            entries.push(format!("{{dependsOn: S{}}}", rng.below(i)));
        }
        s.push_str(&format!("  - name: S{i}\n"));
        s.push_str(&dependencies(&entries, "    "));
        s.push_str(&format!("    {SCRIPT}\n"));
    }
    s
}

/// An Environment Template `doc` whose Environment `E<doc>` of a random
/// `ALWAYS` or `BY_DEFAULT` activation lists some of its up to 3 Services,
/// which list each other and decline it, or the earlier Environments
/// `earlier`, at random. The Environment may have the parameter `p`, with
/// a default of `on` or `off`, and `enableIf: "Env.Param.p == 'on'"`, which
/// template validation cannot decide, so a cycle through it is found only
/// over the combined Job. Returns the template, its activation and whether
/// it has `p`.
fn environment_template(
    rng: &mut Rng,
    doc: usize,
    earlier: &[(&str, &str, bool)],
) -> (String, &'static str, bool) {
    let n = 1 + rng.below(3);
    let activation = ["ALWAYS", "BY_DEFAULT"][rng.below(2)];
    let with_p = rng.chance(60);
    let env = format!("E{doc}");
    let names: Vec<String> = (0..n).map(|k| format!("U{doc}x{k}")).collect();
    let listed: Vec<String> = names
        .iter()
        .filter(|_| rng.chance(50))
        .map(|n| format!("{{service: {n}}}"))
        .collect();
    let mut s = format!(
        "specificationVersion: environment-2023-09\nextensions: [SERVICE, ENV_PARAMS, EXPR]\n\
         environment:\n  name: {env}\n  activation: {activation}\n"
    );
    if with_p {
        s.push_str(&format!(
            "  envParameterDefinitions: [{{name: p, type: STRING, default: \"{}\"}}]\n  \
             enableIf: \"Env.Param.p == 'on'\"\n",
            ["on", "off"][rng.below(2)]
        ));
    }
    s.push_str(&dependencies(&listed, "  "));
    s.push_str("  variables: {K: v}\nservices:\n");
    for name in &names {
        let mut entries: Vec<String> = names
            .iter()
            .filter(|other| *other != name && rng.chance(30))
            .map(|n| format!("{{service: {n}}}"))
            .collect();
        entries.extend(environment_entry(rng, &env, activation, with_p, false));
        for (e, a, p) in earlier {
            entries.extend(environment_entry(rng, e, a, *p, true));
        }
        s.push_str(&format!("  - name: {name}\n"));
        s.push_str(&dependencies(&entries, "    "));
        if rng.chance(40) {
            s.push_str(NO_FLAVOR);
        }
        s.push_str(&format!("    ports: [{{name: main}}]\n    {SCRIPT}\n"));
    }
    (s, activation, with_p)
}

/// A Service's own `hostRequirements` whose `anyOf` reads only
/// `Job.EnvNames`, which `check_environment_templates` knows, and resolves
/// to no values: an error wherever it is resolved.
const NO_FLAVOR: &str = "    hostRequirements: {attributes: [{name: custom:attr.flavor, anyOf: \
     \"{{ [h for h in Job.EnvNames if h == 'nope'] }}\"}]}\n";

fn yaml(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn decode_job(s: &str) -> Option<JobTemplate> {
    decode_job_template(yaml(s), Some(EXTS), &CallerLimits::default()).ok()
}

fn decode_env(s: &str) -> Option<EnvironmentTemplate> {
    decode_environment_template(yaml(s), Some(EXTS), &CallerLimits::default()).ok()
}

fn create(
    jt: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
) -> Result<job::Job, String> {
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let processed = preprocess_job_parameters(
        jt,
        &JobParameterInputValues::new(),
        attached,
        &PathParameterOptions::new(dir, dir),
    )
    .map_err(|e| e.to_string())?;
    create_job(jt, attached, &processed, &jt.default_validation_context())
        .map_err(|e| e.to_string())
}

fn check(jt: &JobTemplate, attached: &[AttachedEnvironmentTemplate<'_>]) -> Result<(), String> {
    check_environment_templates(jt, attached, &jt.default_validation_context())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Template validation's scopes are job creation's for a Job Template
/// alone, and every Job Template validation accepts is created and
/// checked without error.
#[test]
fn template_validation_and_job_creation_compute_the_same_service_scopes() {
    let mut decoded = 0;
    for seed in 1..=600u64 {
        let mut rng = Rng(seed);
        let src = job_template(&mut rng, &[], &[]);
        let Some(jt) = decode_job(&src) else {
            continue;
        };
        decoded += 1;
        let scopes = compute_service_scopes(&jt).expect("a decoded template has no cycle");
        let created = create(&jt, &[]).unwrap_or_else(|e| panic!("seed {seed}: {e}\n{src}"));
        for svc in created.services.iter().flatten() {
            assert_eq!(
                svc.scope,
                scopes.scope_of(&svc.name),
                "seed {seed}: Service {}\n{src}",
                svc.name
            );
        }
        assert_eq!(check(&jt, &[]), Ok(()), "seed {seed}\n{src}");
    }
    // Enough of them validate for the comparison to mean something.
    assert!(decoded >= 100, "only {decoded} templates decoded");
}

/// `check_environment_templates` and job creation agree on a Job Template
/// with two attached Environment Templates of Services, including on
/// every cycle, and an attached Service whose scope is empty records no
/// Environment its Sessions enter.
#[test]
fn check_and_job_creation_agree_on_attached_services() {
    let mut compared = 0;
    let mut rejected = 0;
    for seed in 1..=3000u64 {
        let mut rng = Rng(seed);
        let (et0, a0, p0) = environment_template(&mut rng, 0, &[]);
        let (et1, a1, p1) = environment_template(&mut rng, 1, &[("E0", a0, p0)]);
        let external: Vec<&str> = ["U0x0", "U1x0"]
            .into_iter()
            .filter(|_| rng.chance(40))
            .collect();
        let src = job_template(&mut rng, &external, &[("E0", a0, p0), ("E1", a1, p1)]);
        let (Some(jt), Some(e0), Some(e1)) = (decode_job(&src), decode_env(&et0), decode_env(&et1))
        else {
            continue;
        };
        let ets = [e0, e1];
        let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets.iter().map(Into::into).collect();
        let created = create(&jt, &attached);
        let checked = check(&jt, &attached);
        assert_eq!(
            checked,
            created.as_ref().map(|_| ()).map_err(Clone::clone),
            "seed {seed}\n{src}\n{et0}\n{et1}"
        );
        compared += 1;
        match created {
            Ok(job) => {
                for svc in job.services.iter().flatten() {
                    if svc.document != job::Document::JobTemplate
                        && svc.scope == ServiceScope::steps::<[&str; 0], &str>([])
                    {
                        assert!(job.service_entered_job_environments(svc).is_empty());
                    }
                }
            }
            Err(_) => rejected += 1,
        }
    }
    assert!(compared >= 150, "only {compared} submissions compared");
    eprintln!("{compared} submissions compared, {rejected} rejected");
    assert!(
        rejected > 0 && rejected < compared,
        "{rejected} of {compared} rejected"
    );
}
