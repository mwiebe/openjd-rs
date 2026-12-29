// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Peak heap use of the dependency graph of Template Schemas §3.2
//! constraint 12 (RFC 0009) when many Steps enter one Job Environment with
//! a long name that lists a Service, measured with a counting global
//! allocator at each stage that builds the graph: template validation,
//! `check_environment_templates` and job creation.
//!
//! This is its own test binary so the allocator sees nothing but these
//! calls, and it holds a single test so no other test allocates
//! concurrently.

use openjd_model::{
    check_environment_templates, create_job, decode_job_template, preprocess_job_parameters,
    CallerLimits, JobParameterInputValues, PathParameterOptions,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let now = CURRENT.fetch_add(by, Relaxed) + by;
    PEAK.fetch_max(now, Relaxed);
}

// SAFETY: every method forwards to `System` with the caller's arguments, and
// only updates counters besides.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged; the caller upholds `alloc`'s contract.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged; the caller upholds `dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged; the caller upholds `realloc`'s contract.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            if new_size >= layout.size() {
                grew(new_size - layout.size());
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Relaxed);
            }
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Peak bytes allocated while `f` runs, above what was live when it started.
fn peak_during<T>(f: impl FnOnce() -> T) -> usize {
    let base = CURRENT.load(Relaxed);
    PEAK.store(base, Relaxed);
    drop(f());
    PEAK.load(Relaxed) - base
}

/// The number of Steps, each of which enters the Job Environment.
const STEPS: usize = 1_000;

/// The length of the Job Environment's long name, in characters.
const NAME: usize = 20_000;

const EXTS: &[&str] = &["SERVICE", "ENV_PARAMS", "EXPR"];

/// A Job Template with [`STEPS`] Steps, all of which enter the one Job
/// Environment, named `env_name`, which lists the Service `S`: entering it
/// adds an edge from each Step to `S`. `S` declines it, so there is no
/// cycle.
fn template(env_name: &str) -> serde_json::Value {
    let steps: Vec<_> = (0..STEPS)
        .map(|i| {
            serde_json::json!({
                "name": format!("S{i}"),
                "script": {"actions": {"onRun": {"command": "x"}}}
            })
        })
        .collect();
    serde_json::json!({
        "specificationVersion": "jobtemplate-2023-09",
        "extensions": EXTS,
        "name": "M",
        "services": [{
            "name": "S",
            "dependencies": [{"environment": env_name, "enableIf": false}],
            "ports": [{"name": "main"}],
            "healthCheck": {"type": "STDOUT"},
            "script": {"actions": {"onRun": {"command": "x"}}}
        }],
        "jobEnvironments": [{
            "name": env_name,
            "dependencies": [{"service": "S"}],
            "variables": {"K": "v"}
        }],
        "steps": steps,
    })
}

/// Peak heap use of template validation, `check_environment_templates` and
/// job creation, for the template with its Job Environment named `name`: as
/// written for validation, and for the other two edited after decoding,
/// since a decoded name has at most 64 characters.
fn peaks(name: &str) -> [usize; 3] {
    let decode = peak_during(|| {
        let _ = decode_job_template(template(name), Some(EXTS), &CallerLimits::default());
    });
    let mut jt = decode_job_template(template("E"), Some(EXTS), &CallerLimits::default())
        .expect("the template with a short name is valid");
    jt.job_environments.as_mut().expect("one Job Environment")[0].name = name.to_string();
    jt.services.as_mut().expect("one Service")[0]
        .dependencies
        .as_mut()
        .expect("its entry")[0]
        .environment = Some(name.to_string());
    let ctx = jt.default_validation_context();
    let check = peak_during(|| {
        check_environment_templates(&jt, &[], &ctx).expect("the check accepts the template")
    });
    let td = tempfile::TempDir::new().unwrap();
    let dir = td.path().to_str().unwrap().to_string();
    let values = preprocess_job_parameters(
        &jt,
        &JobParameterInputValues::default(),
        &[],
        &PathParameterOptions::new(&dir, &dir),
    )
    .unwrap();
    let create =
        peak_during(|| create_job(&jt, &[], &values, &ctx).expect("job creation accepts it"));
    [decode, check, create]
}

/// The dependency graph holds each Environment's label once, not once per
/// edge that entering the Environment adds, so the long name costs template
/// validation a fixed multiple of its length (measured: 1 copy), where one
/// copy per edge would cost about two per Step. The check and job creation
/// also keep one copy per Step in its Environment status record
/// (`job::StepEnvironmentStatus::environment`), which the Job returns, and
/// the graph adds none to them (measured: 1,011 and 973 copies); one copy
/// per edge would add about one more per Step at each graph the check
/// builds (measured: 4,007 copies in all).
#[test]
fn entering_edges_do_not_copy_the_environment_label() {
    let short = peaks("E");
    let long = peaks(&"E".repeat(NAME));
    let copies = |stage: usize| (long[stage].saturating_sub(short[stage])) / NAME;
    assert!(copies(0) <= 10, "template validation: {} copies", copies(0));
    for (stage, name) in [(1, "the check"), (2, "job creation")] {
        assert!(
            copies(stage) <= STEPS + STEPS / 2,
            "{name}: {} copies for {STEPS} Steps",
            copies(stage)
        );
    }
}
