// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Integration tests for RFC 0009 `externalServices` (Template Schemas §1.1
//! item 9, §1.2.2 items 2–4, §9 scope lists, §9.8, §9.2, §1.1 item 9.4, §9.1 rule 4):
//!
//! 1. **Template validation** — schema, list and name constraints, the
//!    `Service.R.*` scope a requirement opens, and the diagnostics for an
//!    undeclared port and for `bindAddress`.
//! 2. **Job creation** — `job::Job::external_services` and its JSON.
//! 3. **Submission** (`create_job`) — matching each
//!    requirement to exactly one attached Service, the bindings recorded,
//!    and every rejection; plus the §1.2.2 item 4 wrapper rule as it
//!    concerns external Services.
//!
//! A required Service's `Service.R.*` values follow the same rule as an
//! inline Service's: a Step or Service sees them only when it lists
//! `service:R` in its `dependencies` (`with_step_deps`), and a Job
//! Environment sees them with no dependency. An inline Service in these
//! fixtures is made used by having Step `S` list it, since an unused inline
//! Service is rejected; an unused requirement is not.
//!
//! Error assertions follow the repo convention of asserting on the full
//! Pydantic-style error path + message.

use crate::service_common::{self, Applied};
use openjd_expr::ExprValue;
use openjd_model::job::RequirementBinding;
use openjd_model::job::{self, ServicePortProtocol, ServiceScope};
use openjd_model::template::{compute_service_scopes, EnvironmentTemplate, JobTemplate};
use openjd_model::{
    create_job, decode_environment_template, decode_job_template, AttachedEnvironmentTemplate,
    CallerLimits, JobParameterInputValues, ModelError,
};

const EXTS: &[&str] = &[
    "EXPR",
    "ENV_PARAMS",
    "SERVICE",
    "FEATURE_BUNDLE_1",
    "WRAP_ACTIONS",
];

const RFC_REQUIRED: &str = include_str!("../fixtures/rfc0009/required-queue-cache.job.yaml");
const RFC_QUEUE_CACHE: &str = include_str!("../fixtures/rfc0009/queue-cache.environment.yaml");

fn yaml_val(s: &str) -> serde_json::Value {
    serde_saphyr::from_str(s).unwrap()
}

fn decode_job(template: &str) -> JobTemplate {
    decode_job_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .expect("job template should validate")
}

fn job_err(template: &str) -> String {
    decode_job_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .expect_err("job template should fail validation")
        .to_string()
}

fn decode_env(template: &str) -> EnvironmentTemplate {
    decode_environment_template(yaml_val(template), Some(EXTS), &CallerLimits::default())
        .expect("environment template should validate")
}

/// Asserts that `err` has exactly `count` errors and contains each of
/// `lines` (each a full `path:\n\tmessage` entry or a distinctive part).
fn assert_errs(err: &str, count: usize, lines: &[&str]) {
    let header = if count == 1 {
        "Model validation error: 1 validation error for JobTemplate\n".to_string()
    } else {
        format!("Model validation error: {count} validation errors for JobTemplate\n")
    };
    assert!(err.starts_with(&header), "expected {header:?} in:\n{err}");
    for line in lines {
        assert!(err.contains(line), "missing {line:?} in:\n{err}");
    }
}

/// A Job Template with `externalServices` body `reqs`, `services` body
/// `services` (omitted when empty), Job Environments `job_envs` (a
/// complete block or empty), and one Step `S` whose `onRun` args are
/// `args` and which lists every entry of `reqs` in its `dependencies`, as
/// §9.1 rule 4 requires of some entity. Use [`job_unlisted`] when the test
/// is about an entry nothing lists.
fn job(reqs: &str, services: &str, job_envs: &str, args: &str) -> String {
    let mut names: Vec<&str> = Vec::new();
    // Top-level entries only (`  - name: X`), not their ports.
    for n in reqs
        .lines()
        .filter_map(|l| l.strip_prefix("  - name: "))
        .map(|n| n.trim().trim_matches('"'))
    {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    let t = job_unlisted(reqs, services, job_envs, args);
    if names.is_empty() {
        t
    } else {
        with_step_deps(&t, &names)
    }
}

/// [`job`] without Step `S` listing the `externalServices` entries.
fn job_unlisted(reqs: &str, services: &str, job_envs: &str, args: &str) -> String {
    let services = if services.is_empty() {
        String::new()
    } else {
        format!("services:\n{services}")
    };
    format!(
        "specificationVersion: \"jobtemplate-2023-09\"\nextensions: [SERVICE, ENV_PARAMS, EXPR]\nname: Req\n\
         {job_envs}externalServices:\n{reqs}{services}steps:\n  - name: S\n    script:\n      \
         actions:\n        onRun:\n          command: run\n          args: {args}\n"
    )
}

/// `template` with Step `S` listing `service:<Name>` for each of `names`,
/// merged into the `dependencies` list `S` already has, if any.
fn with_step_deps(template: &str, names: &[&str]) -> String {
    let marker = "  - name: S\n    dependencies: [";
    if let Some(at) = template.find(marker) {
        let start = at + marker.len();
        let end = start + template[start..].find(']').expect("closing bracket");
        let existing = &template[start..end];
        let mut entries: Vec<String> = if existing.trim().is_empty() {
            Vec::new()
        } else {
            existing.split(", ").map(str::to_string).collect()
        };
        for n in names {
            let e = format!("{{ service: \"{n}\" }}");
            if !entries.contains(&e) {
                entries.push(e);
            }
        }
        return format!(
            "{}{}{}",
            &template[..start],
            entries.join(", "),
            &template[end..]
        );
    }
    let deps = names
        .iter()
        .map(|n| format!("{{ service: \"{n}\" }}"))
        .collect::<Vec<_>>()
        .join(", ");
    template.replacen(
        "  - name: S\n",
        &format!("  - name: S\n    dependencies: [{deps}]\n"),
        1,
    )
}

const CACHE_REQ: &str = "  - name: Cache\n    ports: [{ name: main }]\n";

fn n_reqs(n: usize) -> String {
    (0..n)
        .map(|i| format!("  - name: R{i}\n    ports: [{{ name: main }}]\n"))
        .collect()
}

fn n_ports(n: usize) -> String {
    let ports: Vec<String> = (0..n).map(|i| format!("{{ name: p{i} }}")).collect();
    format!("  - name: Cache\n    ports: [{}]\n", ports.join(", "))
}

// ════════════════════════════════════════════════════════════════════
// 1. Template validation
// ════════════════════════════════════════════════════════════════════

#[test]
fn requirement_opens_port_and_connect_address_where_listed() {
    // In a Step script and Step Environment (the Step lists `service:Cache`),
    // an inline Service that lists it, and a Job Environment that lists it
    // — §9 scope rules 2–4, §9.8 item 2. The
    // inline `Proxy` must likewise be listed by the Step that references it.
    let t = with_step_deps(&job(
        "  - name: Cache\n    ports:\n      - name: main\n      - name: stats\n        protocol: UDP\n",
        "  - name: Proxy\n    dependencies: [{ service: \"Cache\" }]\n    ports: [{ name: main }]\n    variables: { UP: \"{{ Service.Cache.main.connectAddress }}:{{ Service.Cache.main.port }}\" }\n    script: { actions: { onRun: { command: proxy } } }\n",
        "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"Cache\" }]\n    variables:\n      HOST: \"{{ Service.Cache.main.connectAddress }}\"\n      STATS: \"{{ Service.Cache.stats.port }}\"\n",
        r#"["{{ Service.Cache.main.port }}", "{{ join_host_port(Service.Cache.main.connectAddress, Service.Cache.main.port) }}", "{{ Service.Proxy.main.port }}"]"#,
    ), &["Proxy", "Cache"])
    .replace(
        "  - name: S\n",
        "  - name: S\n    stepEnvironments:\n      - name: StepClient\n        variables: { P: \"{{ Service.Cache.stats.connectAddress }}\" }\n",
    );
    let jt = decode_job(&t);
    let reqs = jt.external_services();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].name, "Cache");
    assert_eq!(reqs[0].port_names().collect::<Vec<_>>(), ["main", "stats"]);
    assert_eq!(reqs[0].ports[0].protocol, ServicePortProtocol::Tcp);
    assert_eq!(reqs[0].ports[1].protocol, ServicePortProtocol::Udp);
    // The required Service is not a same-document Service: no scope is
    // computed for it, and listing it is not an edge among the inline
    // Services.
    let scopes = compute_service_scopes(&jt).unwrap();
    assert!(scopes.get("Cache").is_none());
    let proxy = scopes.get("Proxy").unwrap();
    assert!(proxy.depends_on_services.is_empty());
    assert_eq!(proxy.scope, ServiceScope::steps(["S"]));
    // Listing a required Service is not an edge among the inline Services.
    let env = &jt.job_environments.as_ref().unwrap()[0];
    assert_eq!(env.listed_services().collect::<Vec<_>>(), ["Cache"]);
}

#[test]
fn step_reference_to_a_required_service_without_dependency_is_rejected() {
    // §9 scope rule 3, §9.8 item 2: the requirement alone does
    // not put the Service in scope for the Step; the message names the fix,
    // exactly as for an inline Service.
    // A Job Environment lists Cache so that the entry itself is used.
    let err = job_err(&job_unlisted(
        CACHE_REQ,
        "",
        LISTER_ENV,
        r#"["{{ Service.Cache.main.connectAddress }}", "{{ Service.Cache.main.port }}"]"#,
    ));
    assert_errs(
        &err,
        2,
        &[
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse interpolation expression at [",
            "Step 'S' references Service.Cache.main.connectAddress but does not list service: Cache in dependencies.",
            "steps[0] -> script -> actions -> onRun -> args[1]:\n\tFailed to parse interpolation expression at [",
            "Step 'S' references Service.Cache.main.port but does not list service: Cache in dependencies.",
        ],
    );
    assert!(!err.contains("Undefined variable"), "{err}");
}

/// A variable named like a job-creation field (`timeout`, `let`) is still a
/// variable: the message names the missing dependency, not a job-creation
/// site.
#[test]
fn step_environment_variable_named_like_a_job_creation_field_gets_the_dependency_message() {
    for var in ["timeout", "let", "maxRestarts"] {
        let t = job_unlisted(CACHE_REQ, "", LISTER_ENV, "[x]").replace(
            "  - name: S\n",
            &format!(
                "  - name: S\n    stepEnvironments:\n      - name: Tools\n        variables: {{ {var}: \"{{{{ Service.Cache.main.port }}}}\" }}\n"
            ),
        );
        let err = job_err(&t);
        assert_errs(
            &err,
            1,
            &[
                &format!("steps[0] -> stepEnvironments[0] -> variables -> {var}:"),
                "Step 'S' references Service.Cache.main.port in stepEnvironments 'Tools' but does not list service: Cache in dependencies.",
            ],
        );
        assert!(!err.contains("is not available in"), "{var}: {err}");
    }
}

#[test]
fn step_environment_reference_to_a_required_service_without_dependency_is_rejected() {
    // A Step Environment follows its Step's dependencies (§9 scope rule 3).
    let t = job_unlisted(CACHE_REQ, "", LISTER_ENV, "[x]").replace(
        "  - name: S\n",
        "  - name: S\n    stepEnvironments:\n      - name: Tools\n        variables: { P: \"{{ Service.Cache.main.port }}\" }\n",
    );
    assert_errs(
        &job_err(&t),
        1,
        &[
            "steps[0] -> stepEnvironments[0] -> variables -> P:\n\tFailed to parse interpolation expression at [",
            "Step 'S' references Service.Cache.main.port in stepEnvironments 'Tools' but does not list service: Cache in dependencies.",
        ],
    );
}

#[test]
fn step_reference_to_a_required_service_with_dependency_is_accepted() {
    // Listing `service:Cache` grants access to its values and changes
    // nothing else: the required Service has no computed scope, and the
    // Step's Task Sessions see `port` and `connectAddress`.
    let t = with_step_deps(
        &job(
            CACHE_REQ,
            "",
            "",
            r#"["{{ Service.Cache.main.connectAddress }}", "{{ Service.Cache.main.port }}"]"#,
        ),
        &["Cache"],
    )
    .replace(
        "  - name: S\n",
        "  - name: S\n    stepEnvironments:\n      - name: Tools\n        variables: { P: \"{{ Service.Cache.main.port }}\" }\n",
    );
    let jt = decode_job(&t);
    assert!(compute_service_scopes(&jt).unwrap().get("Cache").is_none());
    let cache = decode_env(&provider("Cache", "[{ name: main }]"));
    let (job, _) = create(&jt, &[AttachedEnvironmentTemplate::new(&cache)]).unwrap();
    assert_eq!(
        job.services
            .iter()
            .flatten()
            .map(|s| (&s.document, s.name.as_str()))
            .collect::<Vec<_>>(),
        [(
            &job::Document::EnvironmentTemplate {
                index: 0,
                label: None
            },
            "Cache"
        )]
    );
    assert_eq!(job.external_services.as_ref().unwrap()[0].name, "Cache");
}

#[test]
fn service_reference_to_a_required_service_without_dependency_is_rejected() {
    // §9 scope rule 2, §9.8 item 2: an inline Service lists a required one
    // as it would another inline Service. `S` lists `Proxy` so that `Proxy`
    // is used.
    let err = job_err(&with_step_deps(
        &job_unlisted(
            CACHE_REQ,
            "  - name: Proxy\n    ports: [{ name: main }]\n    variables: { UP: \"{{ Service.Cache.main.connectAddress }}\" }\n    script: { actions: { onRun: { command: proxy, args: [\"{{ Service.Cache.main.port }}\"] } } }\n",
            LISTER_ENV,
            "[x]",
        ),
        &["Proxy"],
    ));
    assert_errs(
        &err,
        2,
        &[
            "services[0] -> variables -> UP:\n\tFailed to parse interpolation expression at [",
            "Service 'Proxy' references Service.Cache.main.connectAddress but does not list service: Cache in dependencies.",
            "services[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse interpolation expression at [",
            "Service 'Proxy' references Service.Cache.main.port but does not list service: Cache in dependencies.",
        ],
    );
}

#[test]
fn job_environment_reference_to_a_required_service_needs_the_dependency() {
    // §9 scope rule 4, §9.8 item 2: a Job Environment lists the required
    // Service like any other entity, which makes its values visible and
    // puts every Step in the matched Service's scope. The Step neither
    // lists nor references the Service.
    let jt = decode_job(&job_unlisted(
        CACHE_REQ,
        "",
        "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"Cache\" }]\n    variables:\n      HOST: \"{{ Service.Cache.main.connectAddress }}\"\n      PORT: \"{{ Service.Cache.main.port }}\"\n",
        "[x]",
    ));
    let scopes = compute_service_scopes(&jt).unwrap();
    assert!(scopes.get("Cache").is_none());
    assert_eq!(
        scopes.required_service_scopes().get("Cache"),
        Some(&ServiceScope::AllSteps)
    );
}

#[test]
fn job_environment_reference_to_a_required_service_without_dependency_is_rejected() {
    // The same rule and the same message shape as for a Step or a Service.
    let err = job_err(&job(
        CACHE_REQ,
        "",
        "jobEnvironments:\n  - name: Client\n    variables:\n      HOST: \"{{ Service.Cache.main.connectAddress }}\"\n      PORT: \"{{ Service.Cache.main.port }}\"\n",
        "[x]",
    ));
    assert_errs(
        &err,
        2,
        &[
            "jobEnvironments[0] -> variables -> HOST:\n\tFailed to parse interpolation expression at [",
            "Environment 'Client' references Service.Cache.main.connectAddress but does not list service: Cache in dependencies.",
            "jobEnvironments[0] -> variables -> PORT:\n\tFailed to parse interpolation expression at [",
            "Environment 'Client' references Service.Cache.main.port but does not list service: Cache in dependencies.",
        ],
    );
    assert!(!err.contains("Undefined variable"), "{err}");
}

#[test]
fn job_environment_may_list_a_required_service_without_referencing_it() {
    // An opaque consumer of a required Service: valid, and it alone keeps
    // the entry used (§9.1 rule 4).
    let jt = decode_job(&job_unlisted(
        CACHE_REQ,
        "",
        "jobEnvironments:\n  - name: Client\n    dependencies: [{ service: \"Cache\" }]\n    variables: { K: v }\n",
        "[x]",
    ));
    let env = &jt.job_environments.as_ref().unwrap()[0];
    assert!(env.depends_on_service());
    assert!(!env.references_service());
}

#[test]
fn external_services_entry_nothing_lists_is_rejected() {
    // §9.1 rule 4 applied to an `externalServices` entry (§9.8): one that no
    // Step, Service, or Job Environment lists confers no scope and nothing
    // can reference it, so it is rejected at template validation, naming
    // the entry — exactly as an inline Service nothing lists is.
    assert_eq!(
        job_err(&job_unlisted(CACHE_REQ, "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0]:\n\texternal Service 'Cache' is unused: no Step, Service, or Job Environment lists it."
    );
    // Listed only by an inline Service that nothing lists: both are unused,
    // and the entry's message names the Service so the fix is clear.
    let err = job_err(&job_unlisted(
        CACHE_REQ,
        "  - name: Proxy\n    ports: [{ name: main }]\n    dependencies: [{ service: \"Cache\" }]\n    script: { actions: { onRun: { command: proxy } } }\n",
        "",
        "[x]",
    ));
    assert_errs(
        &err,
        2,
        &[
            "services[0]:\n\tService 'Proxy' is unused: no Step, Service, or Job Environment lists it.",
            "externalServices[0]:\n\texternal Service 'Cache' is unused: no Step is in its scope (Service 'Proxy' lists it, but no Step is in Proxy's scope either).",
        ],
    );
    // Listed by a Step, a Service, or a Job Environment: accepted.
    decode_job(&job(CACHE_REQ, "", "", "[x]"));
    decode_job(&job_unlisted(CACHE_REQ, "", LISTER_ENV, "[x]"));
    decode_job(&with_step_deps(
        &job_unlisted(
            CACHE_REQ,
            "  - name: Proxy\n    ports: [{ name: main }]\n    dependencies: [{ service: \"Cache\" }]\n    script: { actions: { onRun: { command: proxy } } }\n",
            "",
            "[x]",
        ),
        &["Proxy"],
    ));
}

/// A Job Environment that lists `Cache` without referencing it.
const LISTER_ENV: &str = "jobEnvironments:\n  - name: Lister\n    dependencies: [{ service: \"Cache\" }]\n    variables: { K: v }\n";

#[test]
fn rfc_required_queue_cache_example_validates() {
    let jt = decode_job(RFC_REQUIRED);
    assert!(jt.services.is_none());
    assert_eq!(jt.external_services()[0].name, "Cache");
}

#[test]
fn external_services_must_not_be_empty() {
    assert_eq!(
        job_err(&job("  []\n", "", "", "[x]").replace("externalServices:\n  []\n", "externalServices: []\n")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices:\n\tmust not be empty."
    );
}

#[test]
fn external_services_at_most_ten() {
    decode_job(&job(&n_reqs(10), "", "", "[x]"));
    assert_eq!(
        job_err(&job(&n_reqs(11), "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices:\n\tmust not contain more than 10 elements."
    );
}

#[test]
fn requirement_names_must_be_unique() {
    assert_eq!(
        job_err(&job(&format!("{CACHE_REQ}{CACHE_REQ}"), "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[1]:\n\tduplicate service requirement name: 'Cache'"
    );
}

#[test]
fn requirement_name_must_not_also_be_an_inline_service() {
    assert_eq!(
        job_err(&with_step_deps(
            &job(
                CACHE_REQ,
                "  - name: Cache\n    ports: [{ name: main }]\n    script: { actions: { onRun: { command: serve } } }\n",
                "",
                "[x]"
            ),
            &["Cache"]
        )),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> name:\n\t'Cache' is also declared in services; a Service is either declared or required, not both."
    );
}

#[test]
fn requirement_name_must_be_an_identifier_and_not_file() {
    assert_eq!(
        job_err(&job("  - name: File\n    ports: [{ name: main }]\n", "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> name:\n\tmust not be 'File'; it is reserved for Service.File.* references."
    );
    assert_eq!(
        job_err(&job("  - name: \"my-cache\"\n    ports: [{ name: main }]\n", "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> name:\n\t'my-cache' is not a valid identifier."
    );
}

#[test]
fn requirement_ports_must_not_be_empty_or_exceed_ten() {
    assert_eq!(
        job_err(&job("  - name: Cache\n    ports: []\n", "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> ports:\n\tmust not be empty."
    );
    decode_job(&job(&n_ports(10), "", "", "[x]"));
    assert_eq!(
        job_err(&job(&n_ports(11), "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> ports:\n\tmust not contain more than 10 elements."
    );
}

/// Repeated names in a requirement's `ports` are reported ten times, then
/// counted.
#[test]
fn requirement_port_duplicates_are_bounded() {
    let ports: String = (0..26).map(|_| "{ name: main }, ").collect();
    let text = job_err(&job(
        &format!("  - name: Cache\n    ports: [{ports}]\n"),
        "",
        "",
        "[x]",
    ));
    let mut expected = String::from(
        "Model validation error: 12 validation errors for JobTemplate\nexternalServices[0] -> \
         ports:\n\tmust not contain more than 10 elements.",
    );
    for i in 1..=10 {
        expected.push_str(&format!(
            "\nexternalServices[0] -> ports[{i}]:\n\tduplicate port name 'main'."
        ));
    }
    expected.push_str("\nexternalServices[0] -> ports:\n\tand 15 more duplicate port names.");
    assert_eq!(text, expected);
}

/// A repeated requirement port name is echoed shortened to 64 characters.
#[test]
fn requirement_port_duplicate_name_is_shortened() {
    let long = "n".repeat(100);
    let t = job(
        &format!("  - name: Cache\n    ports: [{{ name: {long} }}, {{ name: {long} }}]\n"),
        "",
        "",
        "[x]",
    )
    .replace(
        "[SERVICE, ENV_PARAMS, EXPR]",
        "[SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]",
    );
    assert_eq!(
        job_err(&t),
        format!(
            "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> \
             ports[1]:\n\tduplicate port name '{}...'.",
            "n".repeat(64)
        )
    );
}

#[test]
fn requirement_port_names_must_be_unique_identifiers_and_not_file() {
    assert_eq!(
        job_err(&job("  - name: Cache\n    ports: [{ name: main }, { name: main, protocol: UDP }]\n", "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> ports[1]:\n\tduplicate port name 'main'."
    );
    assert_eq!(
        job_err(&job("  - name: Cache\n    ports: [{ name: File }]\n", "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> ports[0] -> name:\n\tmust not be 'File'; it is reserved for Service.File.* references."
    );
    assert_eq!(
        job_err(&job("  - name: Cache\n    ports: [{ name: \"9main\" }]\n", "", "", "[x]")),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0] -> ports[0] -> name:\n\t'9main' is not a valid identifier."
    );
}

#[test]
fn requirement_rejects_unknown_fields_and_protocols() {
    let err = job_err(&job(
        "  - name: Cache\n    ports: [{ name: main }]\n    optional: true\n",
        "",
        "",
        "[x]",
    ));
    assert!(err.contains("unknown field `optional`"), "{err}");
    let err = job_err(&job(
        "  - name: Cache\n    ports: [{ name: main, protocol: SCTP }]\n",
        "",
        "",
        "[x]",
    ));
    assert!(err.contains("unknown variant `SCTP`"), "{err}");
}

#[test]
fn undeclared_port_of_a_required_service_is_rejected() {
    // The Step lists `service:Cache`, so the port is what is wrong.
    let err = job_err(&with_step_deps(
        &job(CACHE_REQ, "", "", r#"["{{ Service.Cache.stats.port }}"]"#),
        &["Cache"],
    ));
    assert_errs(
        &err,
        1,
        &[
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse interpolation expression at [",
            "required Service 'Cache' has no port 'stats'; declared ports: main.",
        ],
    );
}

#[test]
fn bind_address_of_a_required_service_is_rejected_everywhere() {
    // In a Step script and in an inline Service alike, both of which list
    // `service:Cache`; `S` lists `Proxy` so that `Proxy` is used.
    let err = job_err(&with_step_deps(
        &job(
            CACHE_REQ,
            "  - name: Proxy\n    dependencies: [{ service: \"Cache\" }]\n    ports: [{ name: main }]\n    variables: { B: \"{{ Service.Cache.main.bindAddress }}\" }\n    script: { actions: { onRun: { command: proxy } } }\n",
            "",
            r#"["{{ Service.Cache.main.bindAddress }}"]"#,
        ),
        &["Proxy", "Cache"],
    ));
    assert_errs(
        &err,
        2,
        &[
            "services[0] -> variables -> B:\n\tFailed to parse interpolation expression at [",
            "steps[0] -> script -> actions -> onRun -> args[0]:\n\tFailed to parse interpolation expression at [",
            "bindAddress of required Service 'Cache' is not available; use connectAddress to reach it.",
        ],
    );
}

const LET_MSG: &str = "steps[0] -> let[0]:\n\tInvalid expression in let binding 'p': Service.* is \
    not available in a let binding: it is resolved at job creation, before any Service has an \
    endpoint.";
const HOST_REQ_PATH: &str =
    "steps[0] -> hostRequirements -> attributes[0] -> anyOf[0]:\n\tFailed to parse interpolation expression at [";
const HOST_REQ_MSG: &str = "Service.* is not available in hostRequirements: it is resolved at job \
    creation, before any Service has an endpoint.";
const STEP_LET: &str = "    let: [\"p = Service.Cache.main.port\"]\n";
const STEP_HOST_REQ: &str = "    hostRequirements:\n      attributes:\n        - name: attr.worker.os.family\n          anyOf: [\"{{ Service.Cache.main.connectAddress }}\"]\n";

fn with_step_fields(fields: &str) -> String {
    job(CACHE_REQ, "", "", "[x]").replace("  - name: S\n", &format!("  - name: S\n{fields}"))
}

#[test]
fn required_service_values_are_not_in_a_step_let() {
    // §9 job-creation exclusion: never in a <StepTemplate>.let.
    assert_errs(&job_err(&with_step_fields(STEP_LET)), 1, &[LET_MSG]);
}

#[test]
fn required_service_values_are_not_in_step_host_requirements() {
    // §9 job-creation exclusion: never in hostRequirements.
    assert_errs(
        &job_err(&with_step_fields(STEP_HOST_REQ)),
        1,
        &[HOST_REQ_PATH, HOST_REQ_MSG],
    );
}

#[test]
fn step_let_and_host_requirements_errors_are_each_reported_once() {
    // Both at once: two errors, not three (the let error must not be
    // reported twice). Not specific to Service.*: any failing step `let`
    // is reported a second time when the Step has `hostRequirements`.
    let err = job_err(&with_step_fields(&format!("{STEP_LET}{STEP_HOST_REQ}")));
    assert_errs(&err, 2, &[LET_MSG, HOST_REQ_PATH, HOST_REQ_MSG]);
    assert_eq!(err.matches(LET_MSG).count(), 1, "{err}");
}

#[test]
fn external_services_rejected_in_an_environment_template() {
    let err = decode_environment_template(
        yaml_val(
            "specificationVersion: \"environment-2023-09\"\nextensions: [SERVICE, ENV_PARAMS, EXPR]\nexternalServices:\n  - name: Cache\n    ports: [{ name: main }]\nenvironment:\n  name: E\n  variables: { K: v }\n",
        ),
        Some(EXTS),
        &CallerLimits::default(),
    )
    .expect_err("externalServices is permitted only in a Job Template")
    .to_string();
    assert_eq!(
        err,
        "Validation error: 'environment-2023-09' failed checks: externalServices: unknown field \
         `externalServices`, expected one of `specificationVersion`, `$schema`, \
         `extensions`, `parameterDefinitions`, `environment`, `services`. 'externalServices' is a \
         Job Template property; an Environment Template declares the Services it provides in \
         'services'."
    );
}

#[test]
fn external_services_without_the_service_extension_is_rejected() {
    // Without SERVICE the `service` dependency key is unknown too, so the
    // template is built without it: the gate on the list is the subject.
    let t = job_unlisted(CACHE_REQ, "", "", "[x]").replace(
        "extensions: [SERVICE, ENV_PARAMS, EXPR]\n",
        "extensions: [EXPR]\n",
    );
    assert_eq!(
        job_err(&t),
        "Model validation error: 1 validation error for JobTemplate\nexternalServices:\n\texternalServices requires the SERVICE extension."
    );
}

// ════════════════════════════════════════════════════════════════════
// 2. Job creation
// ════════════════════════════════════════════════════════════════════

/// Create the Job of `jt` with `attached` and default parameter values.
fn create(
    jt: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
) -> Result<(job::Job, openjd_model::JobParameterValues), ModelError> {
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let processed = openjd_model::preprocess_job_parameters(
        jt,
        &JobParameterInputValues::default(),
        attached,
        &openjd_model::PathParameterOptions::new(dir, dir),
    )?;
    let job = create_job(jt, attached, &processed, &jt.default_validation_context())?;
    Ok((job, processed))
}

#[test]
fn job_carries_the_requirements_and_serializes_them() {
    let t = with_step_deps(
        &job(
            "  - name: Cache\n    ports:\n      - name: main\n      - name: stats\n        protocol: UDP\n",
            "",
            "",
            r#"["{{ Service.Cache.main.port }}"]"#,
        ),
        &["Cache"],
    );
    let jt = decode_job(&t);
    let cache = decode_env(&provider(
        "Cache",
        "[{ name: main }, { name: stats, protocol: UDP }]",
    ));
    let (job, _) = create(&jt, &[AttachedEnvironmentTemplate::new(&cache)]).unwrap();
    let reqs = job.external_services.as_ref().expect("external_services");
    assert_eq!(
        reqs,
        &vec![job::ServiceRequirement {
            name: "Cache".into(),
            ports: vec![
                job::ServiceRequirementPort {
                    name: "main".into(),
                    protocol: ServicePortProtocol::Tcp,
                },
                job::ServiceRequirementPort {
                    name: "stats".into(),
                    protocol: ServicePortProtocol::Udp,
                },
            ],
        }]
    );
    // The one Service is the attached provider.
    assert_eq!(job.services.as_ref().map(Vec::len), Some(1));
    let json = serde_json::to_value(&job).unwrap();
    assert_eq!(json["externalServices"][0]["name"], "Cache");
    assert_eq!(json["externalServices"][0]["ports"][0]["name"], "main");
    assert_eq!(json["externalServices"][0]["ports"][1]["protocol"], "UDP");
    let back: Vec<job::ServiceRequirement> =
        serde_json::from_value(json["externalServices"].clone()).unwrap();
    assert_eq!(Some(back), job.external_services);
}

// ════════════════════════════════════════════════════════════════════
// 3. Submission — matching requirements to attached Services
// ════════════════════════════════════════════════════════════════════

/// Submits `jt` with `ets` attached, labelling attachment `i` with
/// `labels[i]` when given.
fn submit(
    jt: &JobTemplate,
    ets: &[EnvironmentTemplate],
    labels: &[&str],
) -> Result<(job::Job, Applied), ModelError> {
    let attached: Vec<AttachedEnvironmentTemplate<'_>> = ets
        .iter()
        .enumerate()
        .map(|(i, et)| match labels.get(i) {
            Some(label) => AttachedEnvironmentTemplate::new(et).with_label(label),
            None => AttachedEnvironmentTemplate::new(et),
        })
        .collect();
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let processed = openjd_model::preprocess_job_parameters(
        jt,
        &JobParameterInputValues::default(),
        &attached,
        &openjd_model::PathParameterOptions::new(dir, dir),
    )?;
    let applied = service_common::apply(jt, &attached, &processed)?;
    Ok((applied.job().clone(), applied))
}

fn submit_err(jt: &str, ets: &[&str], labels: &[&str]) -> String {
    let jt = decode_job(jt);
    let ets: Vec<EnvironmentTemplate> = ets.iter().map(|t| decode_env(t)).collect();
    submit(&jt, &ets, labels)
        .expect_err("submission should be rejected")
        .to_string()
}

/// A services-only attachment defining `name` with `ports` (a flow list).
fn provider(name: &str, ports: &str) -> String {
    format!(
        "specificationVersion: \"environment-2023-09\"\nextensions: [SERVICE, ENV_PARAMS, EXPR]\nservices:\n  - name: {name}\n    ports: {ports}\n    healthCheck: {{ type: STDOUT }}\n    script:\n      actions:\n        onRun: {{ command: serve }}\n"
    )
}

fn submission_err(index: usize, message: &str) -> String {
    format!(
        "Model validation error: 1 validation error for Submission\nJobTemplate -> externalServices[{index}]:\n\t{message}"
    )
}

#[test]
fn requirement_matched_to_the_rfc_queue_cache_is_bound() {
    let jt = decode_job(RFC_REQUIRED);
    let et = decode_env(RFC_QUEUE_CACHE);
    let (job, applied) = submit(&jt, std::slice::from_ref(&et), &["queue/cache.yaml"]).unwrap();
    assert_eq!(
        applied.requirement_bindings,
        vec![RequirementBinding {
            requirement: "Cache".into(),
            document: job::Document::EnvironmentTemplate {
                index: 0,
                label: Some("queue/cache.yaml".to_string())
            },
            service: "Cache".into(),
        }]
    );
    let cache = &applied.external_services[0];
    assert_eq!(cache.scope, ServiceScope::AllSteps);
    assert_eq!(
        cache.document,
        job::Document::EnvironmentTemplate {
            index: 0,
            label: Some("queue/cache.yaml".to_string())
        }
    );
    let combined = applied.into_combined_job(job);
    assert_eq!(combined.services.as_ref().unwrap().len(), 1);
    assert!(combined.external_services.is_some());
    // The bindings are kept on the Job and serialize with it.
    assert_eq!(combined.requirement_bindings.len(), 1);
    let json = serde_json::to_value(&combined).unwrap();
    assert_eq!(
        json["requirementBindings"],
        serde_json::json!([{
            "requirement": "Cache",
            "document": {"kind": "EnvironmentTemplate", "index": 0, "label": "queue/cache.yaml"},
            "service": "Cache",
        }])
    );
    let back: Vec<RequirementBinding> =
        serde_json::from_value(json["requirementBindings"].clone()).unwrap();
    assert_eq!(back, combined.requirement_bindings);
}

/// `create_job` matches every `externalServices` entry against the
/// attached Services, so a submission with none attached is rejected
/// (Template Schemas §1.2.2 item 2).
#[test]
fn create_job_without_attachments_rejects_an_external_service() {
    let jt = decode_job(RFC_REQUIRED);
    let err = create(&jt, &[]).unwrap_err().to_string();
    assert_errs(
        &err,
        1,
        &[
            "externalServices[0]:\n\trequired Service 'Cache' is not provided: no Environment \
           Template is attached (Template Schemas §1.2.2 item 2).",
        ],
    );
}

#[test]
fn requirement_binds_to_the_one_attachment_that_provides_it() {
    // Two attachments, only the second provides `Cache`; extra ports on the
    // provider are fine.
    let jt = decode_job(&with_step_deps(
        &job(CACHE_REQ, "", "", r#"["{{ Service.Cache.main.port }}"]"#),
        &["Cache"],
    ));
    let ets = [
        decode_env(&provider("Other", "[{ name: main }]")),
        decode_env(&provider("Cache", "[{ name: admin }, { name: main }]")),
    ];
    let (_, applied) = submit(&jt, &ets, &[]).unwrap();
    assert_eq!(
        applied.requirement_bindings,
        vec![RequirementBinding {
            requirement: "Cache".into(),
            document: job::Document::EnvironmentTemplate {
                index: 1,
                label: None
            },
            service: "Cache".into(),
        }]
    );
}

#[test]
fn requirement_with_no_attachment_is_rejected() {
    assert_eq!(
        submit_err(RFC_REQUIRED, &[], &[]),
        // With no attachment the error is for the Job Template alone, at its
        // own path.
        "Model validation error: 1 validation error for JobTemplate\nexternalServices[0]:\n\t\
         required Service 'Cache' is not provided: no Environment Template is attached \
         (Template Schemas §1.2.2 item 2)."
    );
}

#[test]
fn requirement_no_attachment_defines_is_rejected() {
    assert_eq!(
        submit_err(
            RFC_REQUIRED,
            &[&provider("Other", "[{ name: main }]"), &provider("Metrics", "[{ name: main }]")],
            &["queue/other.yaml"],
        ),
        submission_err(
            0,
            "required Service 'Cache' is not provided: none of the attached Environment Templates (queue/other.yaml, EnvironmentTemplate[1]) defines a Service named 'Cache' (Template Schemas §1.2.2 item 2)."
        )
    );
}

#[test]
fn requirement_two_attachments_define_is_ambiguous() {
    assert_eq!(
        submit_err(
            RFC_REQUIRED,
            &[RFC_QUEUE_CACHE, &provider("Cache", "[{ name: main }]")],
            &["queue/a.yaml", "queue/b.yaml"],
        ),
        submission_err(
            0,
            "required Service 'Cache' is ambiguous: 2 attached Environment Templates define a Service with that name (queue/a.yaml, queue/b.yaml); a requirement must match exactly one (Template Schemas §1.2.2 item 2)."
        )
    );
}

#[test]
fn requirement_port_missing_on_the_provider_is_rejected() {
    let jt = job(
        "  - name: Cache\n    ports: [{ name: main }, { name: stats }]\n",
        "",
        "",
        "[x]",
    );
    assert_eq!(
        submit_err(&jt, &[&provider("Cache", "[{ name: main }, { name: other }]")], &[]),
        submission_err(
            0,
            "required Service 'Cache' is provided by EnvironmentTemplate[0], which is missing port 'stats'; its ports: main, other (Template Schemas §1.2.2 item 2)."
        )
    );
}

#[test]
fn requirement_port_protocol_mismatch_is_rejected() {
    // The requirement defaults to TCP; the provider's port is UDP.
    assert_eq!(
        submit_err(
            &job(CACHE_REQ, "", "", "[x]"),
            &[&provider("Cache", "[{ name: main, protocol: UDP }]")],
            &["queue/udp.yaml"],
        ),
        submission_err(
            0,
            "required Service 'Cache' is provided by queue/udp.yaml, whose port 'main' has protocol UDP but the requirement declares TCP (Template Schemas §1.2.2 item 2)."
        )
    );
}

#[test]
fn each_requirement_is_reported_at_its_own_index() {
    let jt = job(
        "  - name: Cache\n    ports: [{ name: main }]\n  - name: Metrics\n    ports: [{ name: main }]\n",
        "",
        "",
        "[x]",
    );
    let err = submit_err(&jt, &[&provider("Cache", "[{ name: main }]")], &[]);
    assert_eq!(
        err,
        submission_err(
            1,
            "required Service 'Metrics' is not provided: none of the attached Environment Templates (EnvironmentTemplate[0]) defines a Service named 'Metrics' (Template Schemas §1.2.2 item 2)."
        )
    );
}

#[test]
fn same_named_attachments_are_accepted_when_not_required() {
    // §1.2.2 item 3: two attached Services with the same name are an error
    // only when a requirement names it.
    let plain = "specificationVersion: \"jobtemplate-2023-09\"\nname: Plain\nsteps:\n  - name: S\n    script: { actions: { onRun: { command: run } } }\n";
    let jt = decode_job(plain);
    let ets = [
        decode_env(&provider("Cache", "[{ name: main }]")),
        decode_env(&provider("Cache", "[{ name: main }]")),
    ];
    let (_, applied) = submit(&jt, &ets, &[]).unwrap();
    assert_eq!(applied.external_services.len(), 2);
    assert!(applied.requirement_bindings.is_empty());
}

#[test]
fn inline_service_named_like_an_attached_one_is_accepted() {
    // §1.2.2 item 3: the inline `Cache` is what the Job Template's
    // references resolve to (the Step lists `service: Cache`, which names
    // the inline one); the attached one still runs.
    let fixture = include_str!("../fixtures/rfc0009/valkey-shared-store.job.yaml");
    assert!(fixture.contains("- service: Cache"));
    let jt = decode_job(fixture);
    let et = decode_env(RFC_QUEUE_CACHE);
    let (job, applied) = submit(&jt, std::slice::from_ref(&et), &[]).unwrap();
    assert!(applied.requirement_bindings.is_empty());
    let combined = applied.into_combined_job(job);
    let services = combined.services.as_ref().unwrap();
    assert_eq!(services.len(), 2);
    assert_eq!(
        services[0].document,
        job::Document::EnvironmentTemplate {
            index: 0,
            label: None
        }
    );
    assert_eq!(services[0].scope, ServiceScope::AllSteps);
    assert_eq!(services[1].document, job::Document::JobTemplate);
    assert_eq!(services[1].scope, ServiceScope::steps(["ProcessFrames"]));
}

#[test]
fn service_less_wrapper_attachment_rejected_when_a_required_service_is_attached() {
    // §1.2.2 item 4: the combined Job has a Service (the required, attached
    // `Cache`), and the SERVICE-less wrapper is in the combined
    // jobEnvironments.
    const WRAPPER: &str = "specificationVersion: \"environment-2023-09\"\nextensions: [WRAP_ACTIONS, EXPR]\nenvironment:\n  name: QueueContainer\n  script:\n    actions:\n      onWrapEnvEnter: { command: c }\n      onWrapTaskRun: { command: c }\n      onWrapEnvExit: { command: c }\n";
    let err = submit_err(RFC_REQUIRED, &[WRAPPER, RFC_QUEUE_CACHE], &[]);
    assert_eq!(
        err,
        "Model validation error: 1 validation error for Submission\nEnvironmentTemplate[0] -> \
         environment -> script -> actions:\n\tthe Sessions of Service 'Cache' \
         (EnvironmentTemplate[1]) enter wrapping Environment 'QueueContainer', defined by \
         EnvironmentTemplate[0], which therefore must define onWrapEnvEnter, onWrapEnvExit, \
         onWrapServiceEnter, onWrapServiceRun, onWrapServiceHealthCheck, and onWrapServiceExit; \
         missing: onWrapServiceEnter, onWrapServiceRun, onWrapServiceHealthCheck, \
         onWrapServiceExit (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §1.2.2 item 4). Its \
         document, EnvironmentTemplate[0], does not declare the SERVICE extension, so it cannot \
         define the onWrapService* hooks: declare SERVICE and define them, or declare ENV_PARAMS \
         and EXPR and either make the Environment ON_REQUEST, so that only the Steps that \
         request it enter it, or leave it BY_DEFAULT, so that the Service can decline it with a \
         disabled 'environment:' dependency."
    );
}

#[test]
fn job_template_task_session_values_for_a_bound_requirement() {
    // The parameter-less consumer of the RFC resolves against the bound
    // Service's name: the requirement name equals the attached Service's.
    let jt = decode_job(RFC_REQUIRED);
    let mut input = JobParameterInputValues::default();
    input.insert("CacheMemoryMiB".into(), ExprValue::String("2048".into()));
    // The RFC's queue-cache example has a literal `min`; this variant
    // computes it from the attachment's parameter (a format string there
    // needs FEATURE_BUNDLE_1), so the value shows that the submitted one
    // was used.
    let template = RFC_QUEUE_CACHE
        .replace("min: 8192", "min: \"{{ Param.CacheMemoryMiB }}\"")
        .replace(
            "extensions: [SERVICE, ENV_PARAMS, EXPR]",
            "extensions: [SERVICE, ENV_PARAMS, EXPR, FEATURE_BUNDLE_1]",
        );
    assert_ne!(template, RFC_QUEUE_CACHE);
    let et = decode_env(&template);
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap();
    let processed = openjd_model::preprocess_job_parameters(
        &jt,
        &input,
        &[AttachedEnvironmentTemplate::from(&et)],
        &openjd_model::PathParameterOptions::new(dir, dir),
    )
    .unwrap();
    let applied =
        service_common::apply(&jt, &[AttachedEnvironmentTemplate::new(&et)], &processed).unwrap();
    let binding = &applied.requirement_bindings[0];
    let bound = applied
        .external_services
        .iter()
        .find(|s| s.name == binding.service && s.document == binding.document)
        .expect("the bound Service is among the external Services");
    assert_eq!(bound.port_names().collect::<Vec<_>>(), ["main"]);
    assert_eq!(
        bound
            .host_requirements
            .as_ref()
            .unwrap()
            .amounts
            .as_ref()
            .unwrap()[0]
            .min,
        Some(2048.0)
    );
}
