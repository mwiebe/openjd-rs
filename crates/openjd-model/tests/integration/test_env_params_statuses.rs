// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `JobView::environment_statuses`: for each Step, every Environment it
//! considered, in the Job's Environment order (attached Environments, then
//! `jobEnvironments`, then the Step's `stepEnvironments`), with whether its
//! Sessions enter it or which Template Schemas §7.4.1 decision left it out,
//! and the Step's `required: false` entries that named no Environment.
//!
//! - `Declined`: a `BY_DEFAULT` Environment a disabled `environment:` entry
//!   of the Step declines (§3.2 item 3.2, step 4); its `enableIf` is not
//!   evaluated.
//! - `Disabled`: its own `enableIf` is `false` for the Step (§4 item 6,
//!   step 6).
//! - `Superseded`: an earlier Environment of its `exclusiveGroup` remains
//!   in the Step's set (§4 item 7, step 6); its `enableIf` is not
//!   evaluated, so a `false` one still gives `Superseded`.
//!
//! An `ON_REQUEST` Environment the Step does not request is not listed.
//! Each item carries its `exclusiveGroup`, and a `Superseded` one the
//! group member the Step enters (`superseded_by`).
//!
//! `known_environment_statuses` gives the same before any Job Parameter
//! value is known, with `NotKnown` where job creation decides.

use openjd_model::job::{
    Document, EnvironmentScope, EnvironmentStatus, OptionalEntryNotFound, StepEnvironmentStatuses,
    SupersedingEnvironment,
};
use openjd_model::{check_environment_templates, create_job, known_environment_statuses};

use crate::env_params_common::JobView;

use crate::env_params_common::{
    assert_errors, check_ok, entered_unless_every, env, job_ok, job_params_with, jt, submission,
    table, template_ctx, two_wrap_layers, HEAD, PLAIN_HEAD, RUN, STEP, WRAP, WRAP_HEAD,
};

/// The `envParameterDefinitions` and `enableIf` of an Environment that is
/// enabled for a Step unless the Step's entry supplies `On: 0`.
const TOGGLE: &str = "envParameterDefinitions: [{name: On, type: INT, default: 1}], \
                      enableIf: \"Env.Param.On == 1\"";

/// Create the Job from `jt_src` with `env_srcs` attached, in order, each
/// labelled by the matching `labels` entry when there is one, and check
/// [`check_invariants`] and that what was known before agrees.
fn create_labelled(jt_src: &str, env_srcs: &[&str], labels: &[&str]) -> JobView {
    let s = submission(jt_src, env_srcs, &[]);
    let ctx = template_ctx(&s.jt);
    let created = s
        .create_with(labels, &ctx)
        .unwrap_or_else(|e| panic!("job creation failed:\n{e}"));
    check_invariants(&created);
    let known = known_environment_statuses(&s.jt, &s.attached(labels), &ctx);
    check_known_agrees(&known, &created);
    created
}

/// What was known before the Job was created holds: every status job
/// creation gives is known, or `NotKnown`, and so is each winner; and
/// every known Environment that is not `NotKnown` was considered. A Job
/// whose Steps have no statuses (no document lists ENV_PARAMS) has
/// nothing to compare.
fn check_known_agrees(known: &[StepEnvironmentStatuses], created: &JobView) {
    assert_eq!(known.len(), created.environment_statuses.len());
    for ((k, c), step) in known
        .iter()
        .zip(&created.environment_statuses)
        .zip(&created.job.steps)
    {
        if step.environment_statuses.is_none() {
            continue;
        }
        let same = |a: &openjd_model::job::StepEnvironmentStatus,
                    b: &openjd_model::job::StepEnvironmentStatus| {
            (&a.environment, &a.document, a.scope) == (&b.environment, &b.document, b.scope)
        };
        for st in &c.environments {
            let k = k.environments.iter().find(|x| same(x, st));
            let k = k.unwrap_or_else(|| panic!("{st:?} is not known"));
            if k.status != EnvironmentStatus::NotKnown {
                assert_eq!(k.status, st.status, "{st:?}");
                if k.superseded_by.is_some() {
                    assert_eq!(k.superseded_by, st.superseded_by, "{st:?}");
                }
            }
        }
        for st in k
            .environments
            .iter()
            .filter(|x| x.status != EnvironmentStatus::NotKnown)
        {
            assert!(c.environments.iter().any(|x| same(x, st)), "{st:?}");
        }
    }
}

/// Step `step`'s statuses from [`known_environment_statuses`], as
/// [`statuses`] writes them.
fn known(jt_src: &str, env_srcs: &[&str], step: usize) -> Vec<String> {
    let s = submission(jt_src, env_srcs, &[]);
    let known = known_environment_statuses(&s.jt, &s.attached(&[]), &template_ctx(&s.jt));
    lines(&known[step])
}

fn create(jt_src: &str, env_srcs: &[&str]) -> JobView {
    create_labelled(jt_src, env_srcs, &[])
}

fn scope_name(scope: EnvironmentScope) -> &'static str {
    match scope {
        EnvironmentScope::Attached => "attached",
        EnvironmentScope::Job => "job",
        EnvironmentScope::Step => "step",
        other => panic!("unexpected scope {other:?}"),
    }
}

/// Step `step`'s statuses, one `scope name@document: status` string each,
/// with ` [group]` after the document for one with an `exclusiveGroup`
/// and ` by scope name@document` after a superseded one's status.
fn statuses(created: &JobView, step: usize) -> Vec<String> {
    lines(&created.environment_statuses[step])
}

/// [`statuses`] of one Step's `s`.
fn lines(s: &StepEnvironmentStatuses) -> Vec<String> {
    s.environments
        .iter()
        .map(|s| {
            let status = match s.status {
                EnvironmentStatus::Entered => "entered",
                EnvironmentStatus::Declined => "declined",
                EnvironmentStatus::Disabled => "disabled",
                EnvironmentStatus::Superseded => "superseded",
                EnvironmentStatus::NotKnown => "undetermined",
                other => panic!("unexpected status {other:?}"),
            };
            let group = s
                .exclusive_group
                .as_ref()
                .map_or(String::new(), |g| format!(" [{g}]"));
            let by = s.superseded_by.as_ref().map_or(String::new(), |w| {
                format!(
                    " by {} {}@{}",
                    scope_name(w.scope),
                    w.environment,
                    w.document
                )
            });
            format!(
                "{} {}@{}{group}: {status}{by}",
                scope_name(s.scope),
                s.environment,
                s.document
            )
        })
        .collect()
}

fn not_found(created: &JobView, step: usize) -> Vec<(usize, &str)> {
    created.environment_statuses[step]
        .optional_entries_not_found
        .iter()
        .map(|n| (n.step_template_dependency_index, n.environment.as_str()))
        .collect()
}

/// What every result must satisfy: one entry per Step; the `Entered`
/// Job-level ones are exactly the ones each Step's Sessions enter, and its
/// `Entered` Step-level ones its `step_environments`. A Step without
/// statuses (no document lists ENV_PARAMS) is checked by
/// `assert_statuses_agree` alone.
fn check_invariants(created: &JobView) {
    let job = &created.job;
    assert_eq!(created.environment_statuses.len(), job.steps.len());
    for (step, s) in job.steps.iter().zip(&created.environment_statuses) {
        if step.environment_statuses.is_none() {
            continue;
        }
        let entered: Vec<(&Document, &str)> = job
            .job_environments
            .iter()
            .flatten()
            .zip(&created.environment_documents)
            .filter(|(e, d)| step.enters_job_environment(d, &e.name))
            .map(|(e, d)| (d, e.name.as_str()))
            .collect();
        let entered_by_status: Vec<(&Document, &str)> = s
            .environments
            .iter()
            .filter(|s| s.scope != EnvironmentScope::Step)
            .filter(|s| s.status == EnvironmentStatus::Entered)
            .map(|s| (&s.document, s.environment.as_str()))
            .collect();
        assert_eq!(entered, entered_by_status, "Step {}", step.name);
        let step_envs: Vec<&str> = step
            .step_environments
            .iter()
            .flatten()
            .map(|e| e.name.as_str())
            .collect();
        let step_entered: Vec<&str> = s
            .environments
            .iter()
            .filter(|s| s.scope == EnvironmentScope::Step)
            .filter(|s| s.status == EnvironmentStatus::Entered)
            .map(|s| s.environment.as_str())
            .collect();
        assert_eq!(step_envs, step_entered, "Step {}", step.name);
        for (k, st) in s.environments.iter().enumerate() {
            assert_eq!(
                st.scope == EnvironmentScope::Attached,
                !st.document.is_job_template(),
                "{st:?}"
            );
            // A Step Environment has no group; only a superseded one names
            // the Environment that superseded it.
            if st.scope == EnvironmentScope::Step {
                assert_eq!(st.exclusive_group, None, "{st:?}");
            }
            assert_eq!(
                st.superseded_by.is_some(),
                st.status == EnvironmentStatus::Superseded,
                "{st:?}"
            );
            // The winner is the first Entered member of the group, before
            // the superseded one in the Job's Environment order.
            if let Some(w) = &st.superseded_by {
                let group = st
                    .exclusive_group
                    .as_ref()
                    .expect("a superseded one has a group");
                let first = s.environments[..k]
                    .iter()
                    .find(|e| {
                        e.status == EnvironmentStatus::Entered
                            && e.exclusive_group.as_ref() == Some(group)
                    })
                    .unwrap_or_else(|| panic!("no entered member before {st:?}"));
                assert_eq!(
                    (&first.environment, &first.document, first.scope),
                    (&w.environment, &w.document, w.scope),
                    "Step {}: {st:?}",
                    step.name
                );
            }
        }
    }
}

/// A [`statuses_table`] row: a Job Template, its attachments and their
/// labels, and the [`statuses`] of each Step from the first.
type Considered = (String, Vec<String>, Vec<&'static str>, Vec<Vec<String>>);

/// A [`Considered`] row.
fn considered(
    jt_src: &str,
    env_srcs: &[&str],
    labels: &[&'static str],
    steps: &[&[&str]],
) -> Considered {
    let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    (
        jt_src.to_string(),
        own(env_srcs),
        labels.to_vec(),
        steps.iter().map(|s| own(s)).collect(),
    )
}

/// [`table`] of [`Considered`] rows, each Job created by [`create_labelled`].
fn statuses_table(rows: &[(&str, Considered)]) {
    table(rows, |(jt_src, env_srcs, labels, steps)| {
        let env_srcs: Vec<&str> = env_srcs.iter().map(String::as_str).collect();
        let created = create_labelled(jt_src, &env_srcs, labels);
        for (i, expected) in steps.iter().enumerate() {
            assert_eq!(statuses(&created, i), *expected, "Step {i}");
        }
    });
}

// ── Without ENV_PARAMS ─────────────────────────────────────────────

/// Job Environments `A` and `B`; Step S with the Step Environment `L`,
/// and Step T.
fn plain() -> String {
    format!(
        "{PLAIN_HEAD}jobEnvironments:\n- {{name: A, variables: {{V: a}}}}\n\
         - {{name: B, variables: {{V: b}}}}\n\
         steps:\n- name: S\n  stepEnvironments:\n  - {{name: L, variables: {{V: l}}}}\n  {RUN}\n\
         - name: T\n  {RUN}\n"
    )
}

#[test]
fn without_env_params_no_step_has_statuses() {
    // A Job Template without ENV_PARAMS, with nothing attached, has no
    // activation, enableIf or exclusiveGroup, so every Environment of each
    // Step is entered, and job creation records no statuses, no Job
    // Environment documents and nothing discarded; the Job's JSON has none
    // of their keys.
    let created = create(&plain(), &[]);
    for step in &created.job.steps {
        assert_eq!(step.environment_statuses, None, "{}", step.name);
        assert_eq!(
            entered_unless_every(&created.job, step),
            None,
            "{}",
            step.name
        );
        assert!(step.discarded_host_requirements.is_empty(), "{}", step.name);
    }
    assert_eq!(created.job.job_environment_documents, None);
    let json = serde_json::to_string(&created.job).unwrap();
    for key in [
        "environmentStatuses",
        "jobEnvironmentDocuments",
        "discardedHostRequirements",
    ] {
        assert!(!json.contains(key), "{key}: {json}");
    }
    // `create_job` is this route with nothing attached: the same Job.
    let jt = job_ok(&plain());
    let job = create_job(&jt, &job_params_with(&jt, &[], &[]), &template_ctx(&jt)).unwrap();
    assert_eq!(job, created.job);
}

#[test]
fn without_env_params_an_attached_environment_can_still_be_left_out() {
    // The attachments list ENV_PARAMS, so their own enableIf and group
    // apply even though the Job Template does not list it. (Without
    // ENV_PARAMS the Job Template has no `environment:` entries, so each
    // Step gets the same decisions.)
    let created = create(
        &plain(),
        &[
            &env("name: Q1, enableIf: false"),
            &env("name: Q2, exclusiveGroup: G"),
            &env("name: Q3, exclusiveGroup: G"),
        ],
    );
    assert_eq!(
        statuses(&created, 0),
        [
            "attached Q1@EnvironmentTemplate[0]: disabled",
            "attached Q2@EnvironmentTemplate[1] [G]: entered",
            "attached Q3@EnvironmentTemplate[2] [G]: superseded by attached Q2@EnvironmentTemplate[1]",
            "job A@JobTemplate: entered",
            "job B@JobTemplate: entered",
            "step L@JobTemplate: entered",
        ]
    );
    assert_eq!(
        statuses(&created, 1),
        [
            "attached Q1@EnvironmentTemplate[0]: disabled",
            "attached Q2@EnvironmentTemplate[1] [G]: entered",
            "attached Q3@EnvironmentTemplate[2] [G]: superseded by attached Q2@EnvironmentTemplate[1]",
            "job A@JobTemplate: entered",
            "job B@JobTemplate: entered",
        ]
    );
}

// ── Job Environments and Step Environments ─────────────────────────

/// Job Environments: `Def` (BY_DEFAULT), `Req` (ON_REQUEST), `Off`, `G1`
/// and `G2` in group `G`, the last three each disabled for a Step whose
/// entry gives it `On: 0` ([`TOGGLE`]). Step S declines `Def`, requests
/// `Req`, and turns off `G2`; Step T turns off `Off` and `G1`, disables its
/// Step Environment `L`, and requests nothing.
fn job() -> String {
    format!(
        "{HEAD}jobEnvironments:\n\
         - {{name: Def, variables: {{V: d}}}}\n\
         - {{name: Req, activation: ON_REQUEST, variables: {{V: r}}}}\n\
         - {{name: Off, {TOGGLE}, variables: {{V: o}}}}\n\
         - {{name: G1, exclusiveGroup: G, {TOGGLE}, variables: {{V: g}}}}\n\
         - {{name: G2, exclusiveGroup: G, {TOGGLE}, variables: {{V: g}}}}\n\
         steps:\n\
         - name: S\n  dependencies:\n  - {{environment: Def, enableIf: false}}\n  \
         - {{environment: Req}}\n  - {{environment: G2, parameters: {{On: 0}}}}\n  \
         stepEnvironments:\n  - {{name: L, variables: {{V: l}}}}\n  \
         {RUN}\n\
         - name: T\n  dependencies:\n  - {{environment: Off, parameters: {{On: 0}}}}\n  \
         - {{environment: G1, parameters: {{On: 0}}}}\n  stepEnvironments:\n  \
         - {{name: L, enableIf: \"Step.Name != 'T'\", variables: {{V: l}}}}\n  \
         - {{name: M, variables: {{V: m}}}}\n  \
         {RUN}\n"
    )
}

/// §7.4.1 steps 4 and 6: each status for [`job`]'s Steps, with nothing
/// attached and with an attachment in front of them, which takes no part
/// in their groups. S: Def declined, Req requested, Off enabled, G1
/// enabled and so supersedes G2, whose enableIf (false for S) is not
/// evaluated. T: Req is ON_REQUEST and not requested, so it is not
/// listed; Off and G1 are disabled by their enableIf, so G2 is the
/// group's first; the Step Environment L is disabled, M entered. A
/// disabled entry for an ON_REQUEST Environment has no effect: it is
/// neither requested nor declined, so it is not listed.
#[test]
fn job_and_step_environments_get_each_status() {
    let q = env("name: Q");
    let s = [
        "job Def@JobTemplate: declined",
        "job Req@JobTemplate: entered",
        "job Off@JobTemplate: entered",
        "job G1@JobTemplate [G]: entered",
        "job G2@JobTemplate [G]: superseded by job G1@JobTemplate",
        "step L@JobTemplate: entered",
    ];
    let t = [
        "job Def@JobTemplate: entered",
        "job Off@JobTemplate: disabled",
        "job G1@JobTemplate [G]: disabled",
        "job G2@JobTemplate [G]: entered",
        "step L@JobTemplate: disabled",
        "step M@JobTemplate: entered",
    ];
    // The statuses the attachment adds first.
    let with = |own: &[&'static str]| -> Vec<&'static str> {
        ["attached Q@queue/q.yaml: entered"]
            .into_iter()
            .chain(own.iter().copied())
            .collect()
    };
    let on_request = format!(
        "{HEAD}jobEnvironments:\n\
         - {{name: R, activation: ON_REQUEST, variables: {{V: a}}}}\n\
         - {{name: A, activation: ALWAYS, variables: {{V: b}}}}\n\
         steps:\n\
         - name: S\n  dependencies:\n  - {{environment: R, enableIf: false}}\n  \
         {RUN}\n\
         - name: T\n  dependencies:\n  - {{environment: R}}\n  \
         {RUN}\n\
         - name: U\n  {RUN}\n"
    );
    statuses_table(&[
        ("nothing attached", considered(&job(), &[], &[], &[&s, &t])),
        (
            "an attachment present",
            considered(&job(), &[&q], &["queue/q.yaml"], &[&with(&s), &with(&t)]),
        ),
        (
            "an ON_REQUEST Environment is listed only when requested",
            considered(
                &on_request,
                &[],
                &[],
                &[
                    &["job A@JobTemplate: entered"],
                    &["job R@JobTemplate: entered", "job A@JobTemplate: entered"],
                    &["job A@JobTemplate: entered"],
                ],
            ),
        ),
    ]);
}

// ── Attached Environment Templates ─────────────────────────────────

#[test]
fn an_optional_entry_for_an_environment_that_declares_none_still_requests_and_declines() {
    // An enabled `required: false` entry without parameters for an
    // attached Environment that declares none refers to it (§3.2.1 item 1).
    // S requests the ON_REQUEST `Lic`, so it enters `Lic`. `Zero` lists
    // ENV_PARAMS, declares no parameters and is BY_DEFAULT, so T's disabled
    // entry for it declines it (§3.2 item 3.2).
    // `Plain`'s Environment Template does not list ENV_PARAMS, so it
    // behaves as ALWAYS and T's disabled entry for it has no effect (§4
    // item 4): every Step enters it. A disabled entry supplies nothing, so
    // T's `parameters` are not checked (§3.2 item 3.2). U has no entries.
    let lic = env("name: Lic, activation: ON_REQUEST");
    let zero = env("name: Zero");
    let plain = "specificationVersion: environment-2023-09\n\
                 environment: {name: Plain, variables: {V: p}}\n";
    let jt = format!(
        "{HEAD}steps:\n\
         - name: S\n  dependencies:\n  \
         - {{environment: Lic, required: false}}\n  \
         - {{environment: Plain, required: false}}\n  \
         {RUN}\n\
         - name: T\n  dependencies:\n  \
         - {{environment: Zero, required: false, enableIf: false, parameters: {{Packages: x}}}}\n  \
         - {{environment: Plain, required: false, enableIf: false, parameters: {{Packages: x}}}}\n  \
         {RUN}\n\
         - name: U\n  {RUN}\n"
    );
    let created = create(&jt, &[&lic, &zero, plain]);
    assert_eq!(
        statuses(&created, 0),
        [
            "attached Lic@EnvironmentTemplate[0]: entered",
            "attached Zero@EnvironmentTemplate[1]: entered",
            "attached Plain@EnvironmentTemplate[2]: entered"
        ]
    );
    assert_eq!(
        statuses(&created, 1),
        [
            "attached Zero@EnvironmentTemplate[1]: declined",
            "attached Plain@EnvironmentTemplate[2]: entered"
        ]
    );
    assert_eq!(
        statuses(&created, 2),
        [
            "attached Zero@EnvironmentTemplate[1]: entered",
            "attached Plain@EnvironmentTemplate[2]: entered"
        ]
    );
    for step in 0..3 {
        assert!(not_found(&created, step).is_empty());
    }
}

/// Each status of attached Environments: Q1 ALWAYS; Q2 BY_DEFAULT
/// declined by S; Q3 ON_REQUEST requested by S only; Q4 disabled for T by
/// its enableIf; Q5 and Q6 in one group, Q6 superseded although its
/// enableIf is false. And every part of the Job's Environment order is in
/// order: attached, then Job, then Step Environments, each as written.
#[test]
fn attached_environments_get_each_status() {
    let jt = format!(
        "{HEAD}steps:\n\
         - name: S\n  dependencies:\n  - {{environment: Q2, enableIf: false}}\n  \
         - {{environment: Q3}}\n  {RUN}\n\
         - name: T\n  dependencies:\n  - {{environment: Q4, parameters: {{On: 0}}}}\n  \
         {RUN}\n"
    );
    let order = format!(
        "{HEAD}jobEnvironments:\n\
         - {{name: J2, variables: {{V: a}}}}\n- {{name: J1, variables: {{V: b}}}}\n\
         steps:\n- name: S\n  stepEnvironments:\n  - {{name: S2, variables: {{V: c}}}}\n  \
         - {{name: S1, variables: {{V: d}}}}\n  {RUN}\n"
    );
    statuses_table(&[
        (
            "each status",
            considered(
                &jt,
                &[
                    &env("name: Q1, activation: ALWAYS"),
                    &env("name: Q2"),
                    &env("name: Q3, activation: ON_REQUEST"),
                    &env(&format!("name: Q4, {TOGGLE}")),
                    &env("name: Q5, exclusiveGroup: G"),
                    &env("name: Q6, exclusiveGroup: G, enableIf: false"),
                ],
                &[],
                &[
                    &[
                        "attached Q1@EnvironmentTemplate[0]: entered",
                        "attached Q2@EnvironmentTemplate[1]: declined",
                        "attached Q3@EnvironmentTemplate[2]: entered",
                        "attached Q4@EnvironmentTemplate[3]: entered",
                        "attached Q5@EnvironmentTemplate[4] [G]: entered",
                        "attached Q6@EnvironmentTemplate[5] [G]: superseded by attached Q5@EnvironmentTemplate[4]",
                    ],
                    &[
                        "attached Q1@EnvironmentTemplate[0]: entered",
                        "attached Q2@EnvironmentTemplate[1]: entered",
                        "attached Q4@EnvironmentTemplate[3]: disabled",
                        "attached Q5@EnvironmentTemplate[4] [G]: entered",
                        "attached Q6@EnvironmentTemplate[5] [G]: superseded by attached Q5@EnvironmentTemplate[4]",
                    ],
                ],
            ),
        ),
        (
            "every part of the Job's Environment order in order",
            considered(
                &order,
                &[&env("name: Q2"), &env("name: Q1")],
                &[],
                &[&[
                    "attached Q2@EnvironmentTemplate[0]: entered",
                    "attached Q1@EnvironmentTemplate[1]: entered",
                    "job J2@JobTemplate: entered",
                    "job J1@JobTemplate: entered",
                    "step S2@JobTemplate: entered",
                    "step S1@JobTemplate: entered",
                ]],
            ),
        ),
    ]);
}

// ── exclusiveGroup and superseded_by ────────────────────────────────

#[test]
fn each_group_in_the_job_template_names_its_own_winner() {
    // Two interleaved groups and an ungrouped Environment. Step S enters
    // the first of each group, A1 and B1, and every later member names the
    // first of its own group. Step T turns off A1, so A2 wins G and A3
    // names A2, while H is unchanged.
    let jt = format!(
        "{HEAD}jobEnvironments:\n\
         - {{name: A1, exclusiveGroup: G, {TOGGLE}, variables: {{V: a}}}}\n\
         - {{name: B1, exclusiveGroup: H, variables: {{V: b}}}}\n\
         - {{name: U, variables: {{V: u}}}}\n\
         - {{name: A2, exclusiveGroup: G, variables: {{V: a}}}}\n\
         - {{name: B2, exclusiveGroup: H, variables: {{V: b}}}}\n\
         - {{name: A3, exclusiveGroup: G, variables: {{V: a}}}}\n\
         steps:\n\
         - name: S\n  {RUN}\n\
         - name: T\n  dependencies:\n  - {{environment: A1, parameters: {{On: 0}}}}\n  \
         {RUN}\n"
    );
    let created = create(&jt, &[]);
    assert_eq!(
        statuses(&created, 0),
        [
            "job A1@JobTemplate [G]: entered",
            "job B1@JobTemplate [H]: entered",
            "job U@JobTemplate: entered",
            "job A2@JobTemplate [G]: superseded by job A1@JobTemplate",
            "job B2@JobTemplate [H]: superseded by job B1@JobTemplate",
            "job A3@JobTemplate [G]: superseded by job A1@JobTemplate",
        ]
    );
    assert_eq!(
        statuses(&created, 1),
        [
            "job A1@JobTemplate [G]: disabled",
            "job B1@JobTemplate [H]: entered",
            "job U@JobTemplate: entered",
            "job A2@JobTemplate [G]: entered",
            "job B2@JobTemplate [H]: superseded by job B1@JobTemplate",
            "job A3@JobTemplate [G]: superseded by job A2@JobTemplate",
        ]
    );
    // The fields themselves, for an ungrouped one, a disabled one, and a
    // superseded one.
    let t = &created.environment_statuses[1].environments;
    assert_eq!((&t[2].exclusive_group, &t[2].superseded_by), (&None, &None));
    assert_eq!(
        (&t[0].exclusive_group, &t[0].superseded_by),
        (&Some("G".to_string()), &None)
    );
    assert_eq!(t[5].exclusive_group.as_deref(), Some("G"));
    assert_eq!(
        t[5].superseded_by,
        Some(SupersedingEnvironment {
            environment: "A2".into(),
            document: Document::JobTemplate,
            scope: EnvironmentScope::Job,
        })
    );
}

#[test]
fn the_winner_is_told_apart_from_a_job_environment_of_the_same_name() {
    // An attachment named like a Job Environment is unreachable by entries
    // (§3.2.1 item 4, a warning), but it is still an Environment of the
    // Job. Here it shares the Job Environment's group and comes first, so
    // the Job Template's Conda is superseded by the attached Conda, and
    // `superseded_by` says which by document and scope. A third member,
    // in the Job Template after an ungrouped one, names the same winner.
    let jt = format!(
        "{HEAD}jobEnvironments:\n\
         - {{name: Conda, exclusiveGroup: Soft, variables: {{V: c}}}}\n\
         - {{name: U, variables: {{V: u}}}}\n\
         - {{name: Pip, exclusiveGroup: Soft, variables: {{V: p}}}}\n\
         steps:\n- name: S\n  {RUN}\n"
    );
    let created = create_labelled(
        &jt,
        &[&env("name: Conda, exclusiveGroup: Soft")],
        &["queue/conda.yaml"],
    );
    assert_eq!(
        statuses(&created, 0),
        [
            "attached Conda@queue/conda.yaml [Soft]: entered",
            "job Conda@JobTemplate [Soft]: superseded by attached Conda@queue/conda.yaml",
            "job U@JobTemplate: entered",
            "job Pip@JobTemplate [Soft]: superseded by attached Conda@queue/conda.yaml",
        ]
    );
    let winner = SupersedingEnvironment {
        environment: "Conda".into(),
        document: Document::environment_template(0, Some("queue/conda.yaml")),
        scope: EnvironmentScope::Attached,
    };
    let s = &created.environment_statuses[0].environments;
    assert_eq!(s[1].superseded_by.as_ref(), Some(&winner));
    assert_ne!(
        (&s[1].document, s[1].scope),
        (&winner.document, winner.scope)
    );
    assert_eq!(s[3].superseded_by.as_ref(), Some(&winner));
}

/// §4 item 7 and §3.2 item 3.2: the statuses when a group spans the Job
/// Template and attachments. The rows: a declined BY_DEFAULT member's own
/// enableIf is not evaluated and it takes no group, so the next one is
/// entered; with the first attachment disabled and the second declined,
/// the first Job Environment wins and supersedes the second, at its place
/// after the attachments; the first attachment of a group takes it, and
/// each later member, attached or Job, names it, not the member just
/// before it; a second group taken by a later attachment names that
/// attachment, not the first group's winner; and an ON_REQUEST member a
/// Step does not request is not considered, so it takes no group and the
/// next member wins, while one it requests wins.
#[test]
fn which_member_of_a_group_each_environment_names() {
    statuses_table(&[
        (
            "a declined member takes no group",
            considered(
                &format!(
                    "{HEAD}jobEnvironments:\n\
                     - {{name: G1, exclusiveGroup: G, enableIf: false, variables: {{V: a}}}}\n\
                     - {{name: G2, exclusiveGroup: G, variables: {{V: b}}}}\n\
                     steps:\n- name: S\n  dependencies:\n  - {{environment: G1, enableIf: \
                     false}}\n  {RUN}\n"
                ),
                &[],
                &[],
                &[&[
                    "job G1@JobTemplate [G]: declined",
                    "job G2@JobTemplate [G]: entered",
                ]],
            ),
        ),
        (
            "a job environment wins after a disabled attachment",
            considered(
                &format!(
                    "{HEAD}jobEnvironments:\n\
                     - {{name: J1, exclusiveGroup: G, variables: {{V: a}}}}\n\
                     - {{name: J2, exclusiveGroup: G, variables: {{V: b}}}}\n\
                     steps:\n- name: S\n  dependencies:\n  - {{environment: Q2, enableIf: \
                     false}}\n  {RUN}\n"
                ),
                &[
                    &env("name: Q1, exclusiveGroup: G, enableIf: false"),
                    &env("name: Q2, exclusiveGroup: G"),
                ],
                &[],
                &[&[
                    "attached Q1@EnvironmentTemplate[0] [G]: disabled",
                    "attached Q2@EnvironmentTemplate[1] [G]: declined",
                    "job J1@JobTemplate [G]: entered",
                    "job J2@JobTemplate [G]: superseded by job J1@JobTemplate",
                ]],
            ),
        ),
        (
            "later members name the first attachment",
            considered(
                &format!(
                    "{HEAD}jobEnvironments:\n- {{name: J, exclusiveGroup: G, variables: {{V: \
                     j}}}}\nsteps:\n- name: S\n  {RUN}\n"
                ),
                &[
                    &env("name: A1, exclusiveGroup: G"),
                    &env("name: A2, exclusiveGroup: G"),
                    &env("name: A3, exclusiveGroup: G"),
                ],
                &[],
                &[&[
                    "attached A1@EnvironmentTemplate[0] [G]: entered",
                    "attached A2@EnvironmentTemplate[1] [G]: superseded by attached A1@EnvironmentTemplate[0]",
                    "attached A3@EnvironmentTemplate[2] [G]: superseded by attached A1@EnvironmentTemplate[0]",
                    "job J@JobTemplate [G]: superseded by attached A1@EnvironmentTemplate[0]",
                ]],
            ),
        ),
        (
            "two attached groups name their own winners",
            considered(
                &format!("{HEAD}steps:\n- name: S\n  {RUN}\n"),
                &[
                    &env("name: G1, exclusiveGroup: G"),
                    &env("name: H1, exclusiveGroup: H"),
                    &env("name: G2, exclusiveGroup: G"),
                    &env("name: H2, exclusiveGroup: H"),
                ],
                &[],
                &[&[
                    "attached G1@EnvironmentTemplate[0] [G]: entered",
                    "attached H1@EnvironmentTemplate[1] [H]: entered",
                    "attached G2@EnvironmentTemplate[2] [G]: superseded by attached G1@EnvironmentTemplate[0]",
                    "attached H2@EnvironmentTemplate[3] [H]: superseded by attached H1@EnvironmentTemplate[1]",
                ]],
            ),
        ),
        (
            "an ON_REQUEST member takes its group only when requested",
            considered(
                &format!(
                    "{HEAD}jobEnvironments:\n- {{name: J, exclusiveGroup: G, variables: {{V: j}}}}\n\
                     steps:\n\
                     - name: S\n  {RUN}\n\
                     - name: T\n  dependencies:\n  - {{environment: R}}\n  \
                     {RUN}\n"
                ),
                &[&env("name: R, activation: ON_REQUEST, exclusiveGroup: G")],
                &[],
                &[
                    &["job J@JobTemplate [G]: entered"],
                    &[
                        "attached R@EnvironmentTemplate[0] [G]: entered",
                        "job J@JobTemplate [G]: superseded by attached R@EnvironmentTemplate[0]",
                    ],
                ],
            ),
        ),
    ]);
}

// ── Optional entries that name nothing ─────────────────────────────

/// Step S: an enabled optional entry for `Gpu` (index 0), a required one
/// for `Docker` (index 1), a disabled optional one for `Licenses` (index
/// 2), and an enabled optional one for `Cache` (index 3).
fn optional() -> String {
    jt(&format!(
        "steps:\n- name: S\n  dependencies:\n  - {{environment: Gpu, required: false}}\n  \
         - {{environment: Docker}}\n  \
         - {{environment: Licenses, required: false, enableIf: false}}\n  \
         - {{environment: Cache, required: false}}\n  {RUN}\n"
    ))
}

#[test]
fn an_optional_entry_that_names_nothing_is_not_found() {
    // Docker is attached; Gpu and Cache name nothing. A disabled entry that
    // names nothing has no effect at all (§3.2.1), so Licenses is not
    // listed.
    let created = create(&optional(), &[&env("name: Docker, activation: ON_REQUEST")]);
    assert_eq!(not_found(&created, 0), [(0, "Gpu"), (3, "Cache")]);
    assert_eq!(
        statuses(&created, 0),
        ["attached Docker@EnvironmentTemplate[0]: entered"]
    );
    // Job creation reports no warning; check_environment_templates warns
    // for each.
    let warning = |i: usize, name: &str| {
        format!(
            "JobTemplate -> steps[0] -> dependencies[{i}] -> environment: names Environment \
             '{name}', which is not a jobEnvironments entry of the Job Template, and none of the \
             attached Environment Templates (EnvironmentTemplate[0]) defines it. The entry has \
             'required: false', so it has no effect."
        )
    };
    assert_eq!(
        check_ok(&optional(), &[&env("name: Docker, activation: ON_REQUEST")]),
        [warning(0, "Gpu"), warning(3, "Cache")]
    );
    // An optional entry that names an attachment is not in the list, even
    // when the attachment is then disabled for the Step.
    let created = create(
        &optional(),
        &[
            &env("name: Docker, activation: ON_REQUEST"),
            &env("name: Gpu, activation: ON_REQUEST, enableIf: false"),
        ],
    );
    assert_eq!(
        created.environment_statuses[0].optional_entries_not_found,
        [OptionalEntryNotFound {
            step_template_dependency_index: 3,
            environment: "Cache".into(),
        }]
    );
    assert_eq!(
        statuses(&created, 0),
        [
            "attached Docker@EnvironmentTemplate[0]: entered",
            "attached Gpu@EnvironmentTemplate[1]: disabled",
        ]
    );
}

#[test]
fn an_optional_entry_names_nothing_with_no_attachment() {
    // The `create_job` route: nothing attached, so every optional entry
    // naming no Job Environment is not found.
    let jt = format!(
        "{HEAD}jobEnvironments:\n- {{name: A, activation: ON_REQUEST, variables: {{V: a}}}}\n\
         steps:\n- name: S\n  dependencies:\n  - {{environment: A}}\n  \
         - {{environment: Gpu, required: false}}\n  \
         {RUN}\n"
    );
    let created = create(&jt, &[]);
    assert_eq!(not_found(&created, 0), [(1, "Gpu")]);
    assert_eq!(
        check_ok(&jt, &[]),
        [
            "steps[0] -> dependencies[1] -> environment: names Environment 'Gpu', which is not a \
          jobEnvironments entry of the Job Template, and no Environment Template is attached. The \
          entry has 'required: false', so it has no effect."
        ]
    );
    assert_eq!(statuses(&created, 0), ["job A@JobTemplate: entered"]);
}

// ── Before the Job is created ──────────────────────────────────────

/// `known_environment_statuses` reads each `enableIf` as template
/// validation knows it (§7.6 rule 5): `Mode` is a Job Parameter, so an
/// `enableIf` that reads it is decided at job creation. `Later`'s and
/// `L`'s own `enableIf` are not known; S's entries for `Maybe` and `Req`
/// are not known, so S may decline `Maybe` and may request `Req`. In
/// group `G`, `G1` may take the group and `G2` would, so `G3` is
/// certainly superseded, by one of them; in group `H`, `H1` is entered,
/// so `H2` is superseded by it, and `H3`, which S may request, is
/// undetermined; in group `K`, `K1` may take the group, so whether `K2`
/// is disabled or superseded is undetermined; in group `N`, S may decline
/// `N1`, so `N2` is undetermined too.
#[test]
fn known_statuses_are_undetermined_where_job_creation_decides() {
    let unknown = "enableIf: \"Param.Mode == 'on'\"";
    let jt = format!(
        "{HEAD}parameterDefinitions: [{{name: Mode, type: STRING, default: 'off'}}]\n\
         jobEnvironments:\n\
         - {{name: A, variables: {{V: a}}}}\n\
         - {{name: Off, enableIf: false, variables: {{V: o}}}}\n\
         - {{name: Later, {unknown}, variables: {{V: l}}}}\n\
         - {{name: Decl, variables: {{V: d}}}}\n\
         - {{name: Maybe, variables: {{V: m}}}}\n\
         - {{name: Req, activation: ON_REQUEST, variables: {{V: r}}}}\n\
         - {{name: G1, exclusiveGroup: G, {unknown}, variables: {{V: g}}}}\n\
         - {{name: G2, exclusiveGroup: G, variables: {{V: g}}}}\n\
         - {{name: G3, exclusiveGroup: G, variables: {{V: g}}}}\n\
         - {{name: H1, exclusiveGroup: H, variables: {{V: h}}}}\n\
         - {{name: H2, exclusiveGroup: H, variables: {{V: h}}}}\n\
         - {{name: H3, exclusiveGroup: H, activation: ON_REQUEST, variables: {{V: h}}}}\n\
         - {{name: K1, exclusiveGroup: K, {unknown}, variables: {{V: k}}}}\n\
         - {{name: K2, exclusiveGroup: K, enableIf: false, variables: {{V: k}}}}\n\
         - {{name: N1, exclusiveGroup: N, variables: {{V: n}}}}\n\
         - {{name: N2, exclusiveGroup: N, variables: {{V: n}}}}\n\
         steps:\n\
         - name: S\n  dependencies:\n  - {{environment: Decl, enableIf: false}}\n  \
         - {{environment: Maybe, {unknown}}}\n  - {{environment: Req, {unknown}}}\n  \
         - {{environment: H3, {unknown}}}\n  - {{environment: N1, {unknown}}}\n  \
         stepEnvironments:\n  - {{name: L, {unknown}, variables: {{V: l}}}}\n  \
         - {{name: M, enableIf: \"false\", variables: {{V: m}}}}\n  {RUN}\n\
         - name: T\n  {RUN}\n"
    );
    assert_eq!(
        known(&jt, &[], 0),
        [
            "job A@JobTemplate: entered",
            "job Off@JobTemplate: disabled",
            "job Later@JobTemplate: undetermined",
            "job Decl@JobTemplate: declined",
            "job Maybe@JobTemplate: undetermined",
            "job Req@JobTemplate: undetermined",
            "job G1@JobTemplate [G]: undetermined",
            "job G2@JobTemplate [G]: undetermined",
            "job G3@JobTemplate [G]: superseded",
            "job H1@JobTemplate [H]: entered",
            "job H2@JobTemplate [H]: superseded by job H1@JobTemplate",
            "job H3@JobTemplate [H]: undetermined",
            "job K1@JobTemplate [K]: undetermined",
            "job K2@JobTemplate [K]: undetermined",
            "job N1@JobTemplate [N]: undetermined",
            "job N2@JobTemplate [N]: undetermined",
            "step L@JobTemplate: undetermined",
            "step M@JobTemplate: disabled",
        ]
    );
    // T has no entries, so it does not consider Req, and decides Maybe.
    assert_eq!(known(&jt, &[], 1)[4], "job Maybe@JobTemplate: entered");
    assert_eq!(known(&jt, &[], 1).len(), 14);
    // Job creation agrees ([`check_known_agrees`]).
    create(&jt, &[]);
}

/// `known_environment_statuses` of attachments. One with `activation: ALWAYS`
/// is entered whatever an entry whose `enableIf` is not known says; a
/// `BY_DEFAULT` one that such an entry may decline is undetermined, also when
/// two attachments define its name (§3.2.1 item 3). An enabled entry that
/// names an attachment ambiguously stops its Step (§7.4.1 step 3), which then
/// has no fixed set, so every Environment it considers is undetermined. An
/// attachment's own `enableIf`, known to be `false`, that reads its `N`
/// (§3.2.2 item 2): not evaluated, so entered, when `N` has no value or a
/// literal that does not convert; disabled when `N` is a literal default that
/// converts; undetermined when `N` is a format string, which may fail to
/// resolve.
#[test]
fn known_statuses_of_attachments() {
    let named = format!(
        "{HEAD}steps:\n- name: S\n  dependencies:\n  \
         - {{environment: Al, enableIf: \"Job.Name == 'J'\"}}\n  \
         - {{environment: By, enableIf: \"Job.Name == 'J'\"}}\n  {RUN}\n\
         - name: T\n  dependencies: [{{environment: By}}]\n  {RUN}\n"
    );
    let att = |n: &str| {
        env(&format!(
            "name: A, activation: ON_REQUEST, enableIf: \"Env.Param.N > 5 and false\", \
             envParameterDefinitions: [{{name: N, type: INT{n}}}]"
        ))
    };
    let jt = |entry: &str| {
        format!(
            "{HEAD}parameterDefinitions: [{{name: X, type: INT, default: 1}}]\nsteps:\n- name: \
             S\n  dependencies: [{{environment: A{entry}}}]\n  {RUN}\n"
        )
    };
    let entered: &[&str] = &["attached A@EnvironmentTemplate[0]: entered"];
    let disabled: &[&str] = &["attached A@EnvironmentTemplate[0]: disabled"];
    let undetermined: &[&str] = &["attached A@EnvironmentTemplate[0]: undetermined"];
    let row = |jt: String, envs: Vec<String>, steps: &[&[&str]]| {
        let steps: Vec<Vec<String>> = steps
            .iter()
            .map(|s| s.iter().map(|l| l.to_string()).collect())
            .collect();
        (jt, envs, steps)
    };
    table(
        &[
            (
                "named by an entry that is not known",
                row(
                    named,
                    vec![
                        env("name: Al, activation: ALWAYS"),
                        env("name: By"),
                        env("name: By"),
                    ],
                    &[
                        &[
                            "attached Al@EnvironmentTemplate[0]: entered",
                            "attached By@EnvironmentTemplate[1]: undetermined",
                            "attached By@EnvironmentTemplate[2]: undetermined",
                        ],
                        &[
                            "attached Al@EnvironmentTemplate[0]: undetermined",
                            "attached By@EnvironmentTemplate[1]: undetermined",
                            "attached By@EnvironmentTemplate[2]: undetermined",
                        ],
                    ],
                ),
            ),
            (
                "an enableIf that reads a missing value",
                row(jt(""), vec![att("")], &[entered]),
            ),
            (
                "an enableIf that reads a default",
                row(jt(""), vec![att(", default: 1")], &[disabled]),
            ),
            (
                "an enableIf that reads a supplied literal",
                row(jt(", parameters: {N: 1}"), vec![att("")], &[disabled]),
            ),
            (
                "an enableIf that reads an unconvertible literal",
                row(jt(", parameters: {N: abc}"), vec![att("")], &[entered]),
            ),
            (
                "an enableIf that reads a format string",
                row(
                    jt(", parameters: {N: \"{{Param.X}}\"}"),
                    vec![att("")],
                    &[undetermined],
                ),
            ),
        ],
        |(jt, envs, steps)| {
            let envs: Vec<&str> = envs.iter().map(String::as_str).collect();
            for (i, want) in steps.iter().enumerate() {
                assert_eq!(known(jt, &envs, i), *want, "Step {i}");
            }
        },
    );
}

/// A Step with an error from §7.4.1 steps 2–4 is stopped, and has no fixed
/// set of Environments, so `known_environment_statuses` gives every
/// Environment it considers as undetermined, its Step Environments and a
/// `BY_DEFAULT` one it declines included; an `ON_REQUEST` attachment it
/// does not request is still not listed. Here S's required entry names
/// nothing (§3.2.1 item 2), and T, which is not stopped, keeps its
/// statuses. An enabled entry whose name two attachments define stops U
/// (§3.2.1 item 3) and requests neither, so U lists neither `ON_REQUEST`
/// copy.
#[test]
fn known_statuses_of_a_stopped_step() {
    let jt = format!(
        "{HEAD}steps:\n- name: S\n  dependencies: [{{environment: Nope}}, {{environment: Dec, \
         enableIf: false}}]\n  stepEnvironments:\n  - {{name: SE, variables: {{V: v}}}}\n  {RUN}\n\
         - name: T\n  dependencies: [{{environment: Dec, enableIf: false}}]\n  stepEnvironments:\n  \
         - {{name: TE, variables: {{V: v}}}}\n  {RUN}\n"
    );
    let envs = [
        env("name: Req, activation: ON_REQUEST"),
        env("name: By"),
        env("name: Dec"),
    ];
    let envs: Vec<&str> = envs.iter().map(String::as_str).collect();
    assert_eq!(
        known(&jt, &envs, 0),
        [
            "attached By@EnvironmentTemplate[1]: undetermined",
            "attached Dec@EnvironmentTemplate[2]: undetermined",
            "step SE@JobTemplate: undetermined",
        ]
    );
    assert_eq!(
        known(&jt, &envs, 1),
        [
            "attached By@EnvironmentTemplate[1]: entered",
            "attached Dec@EnvironmentTemplate[2]: declined",
            "step TE@JobTemplate: entered",
        ]
    );
    let ambiguous =
        format!("{HEAD}steps:\n- name: U\n  dependencies: [{{environment: Amb}}]\n  {RUN}\n");
    let amb = env("name: Amb, activation: ON_REQUEST");
    assert!(known(&ambiguous, &[&amb, &amb], 0).is_empty());
}

// ── A Job Template edited after decoding ───────────────────────────

/// Two `jobEnvironments` entries with one name (a template-validation
/// error, reachable only by editing a decoded template): an entry reaches
/// only the first, so a disabled one declines both (§7.4.1 step 4), and the
/// second gets no values and no decision of its own (steps 5 and 6), so it
/// neither takes nor loses a group, its requirements are not combined when
/// it declares parameters, and the single-layer rule counts the
/// Environments by name. `check_environment_templates` agrees.
#[test]
fn a_duplicated_job_environment_name_gets_no_decision_of_its_own() {
    let duplicated = |src: &str| {
        let mut s = submission(src, &[], &[]);
        let first = s.jt.job_environments.as_ref().unwrap()[0].clone();
        s.jt.job_environments.as_mut().unwrap().push(first);
        let checked = check_environment_templates(&s.jt, &[], &template_ctx(&s.jt));
        (s.create(), checked)
    };
    let declined = format!(
        "{HEAD}jobEnvironments:\n- {{name: A, variables: {{V: v}}}}\nsteps:\n- name: S\n  \
         dependencies: [{{environment: A, enableIf: false}}]\n  {RUN}\n"
    );
    let created = duplicated(&declined).0.unwrap();
    assert_eq!(
        statuses(&created, 0),
        ["job A@JobTemplate: declined", "job A@JobTemplate: declined"]
    );
    let hosts = format!(
        "{HEAD}jobEnvironments:\n- {{name: E, enableIf: false, envParameterDefinitions: [{{name: Q, \
         type: INT, default: 1}}], hostRequirements: {{amounts: [{{name: amount.worker.vcpu, min: \
         4}}]}}, variables: {{V: v}}}}\nsteps:\n- name: S\n  hostRequirements: {{amounts: [{{name: \
         amount.worker.vcpu, max: 2}}]}}\n  {RUN}\n"
    );
    let (created, checked) = duplicated(&hosts);
    created.unwrap();
    checked.unwrap();
    // A repeat with parameters and a conflicting requirement, renamed from
    // B after decoding: job creation gives it its first's values, so it
    // combines its requirements when the first is entered with parameters
    // and has values, and check agrees in each case.
    let renamed = |first: &str, entries: &str| {
        let mut s = submission(
            &format!(
                "{HEAD}jobEnvironments:\n- {{name: A, {first}variables: {{V: v}}}}\n- {{name: B, \
                 envParameterDefinitions: [{{name: Q, type: INT, default: 1}}], hostRequirements: \
                 {{amounts: [{{name: amount.worker.vcpu, min: 4}}]}}, variables: {{V: v}}}}\n\
                 steps:\n- name: S\n{entries}  hostRequirements: {{amounts: [{{name: \
                 amount.worker.vcpu, max: 2}}]}}\n  {RUN}\n"
            ),
            &[],
            &[],
        );
        s.jt.job_environments.as_mut().unwrap()[1].name = "A".to_string();
        let err = |r: Result<_, openjd_model::ModelError>| r.err().map(|e| e.to_string());
        let checked = err(check_environment_templates(&s.jt, &[], &template_ctx(&s.jt)).map(drop));
        (err(s.create().map(drop)), checked)
    };
    let q = "envParameterDefinitions: [{name: Q, type: INT, default: 1}], ";
    let (created, checked) = renamed(q, "");
    assert!(
        created
            .as_ref()
            .is_some_and(|e| e.contains("requires min 4")),
        "{created:?}"
    );
    assert_eq!(checked, created);
    assert_eq!(renamed("", ""), (None, None));
    // A first whose enableIf is not evaluated, since S's value for N does
    // not convert, has no values (template validation leaves a grouped Job
    // Environment's values to job creation).
    let not_evaluated = "exclusiveGroup: G, envParameterDefinitions: [{name: N, type: INT}], \
                         enableIf: \"Env.Param.N > 5 and false\", ";
    let (created, checked) = renamed(
        not_evaluated,
        "  dependencies: [{environment: A, parameters: {N: abc}}]\n",
    );
    assert!(
        created
            .as_ref()
            .is_some_and(|e| !e.contains("requires min 4")),
        "{created:?}"
    );
    assert_eq!(checked, created);
    let grouped = format!(
        "{HEAD}jobEnvironments:\n- {{name: A, exclusiveGroup: G, variables: {{V: v}}}}\n{STEP}"
    );
    let created = duplicated(&grouped).0.unwrap();
    assert_eq!(
        statuses(&created, 0),
        [
            "job A@JobTemplate [G]: entered",
            "job A@JobTemplate [G]: entered"
        ]
    );
    assert_eq!(
        entered_unless_every(&created.job, &created.job.steps[0]),
        None
    );
    let wrapping = format!(
        "{WRAP_HEAD}parameterDefinitions: [{{name: N, type: INT, default: 1}}]\n\
         jobEnvironments:\n- {{name: JG, enableIf: \"Param.N > 1\", {WRAP}}}\n{STEP}"
    );
    let err = duplicated(&wrapping).0.unwrap_err();
    assert_errors(
        &err.to_string(),
        "JobTemplate",
        &[&two_wrap_layers("steps[0]", &["'JG'", "'JG'"])],
    );
}

/// What job creation keeps on the Job survives a round trip through its
/// JSON: each Step's statuses, with an `exclusiveGroup` and a superseding
/// Environment, and the Job's per-Environment documents.
#[test]
fn statuses_and_documents_survive_a_json_round_trip() {
    let created = create(
        &plain(),
        &[
            &env("name: Q1, enableIf: false"),
            &env("name: Q2, exclusiveGroup: G"),
            &env("name: Q3, exclusiveGroup: G"),
        ],
    );
    let json: serde_json::Value = serde_json::to_value(&created.job).unwrap();
    assert_eq!(
        json["jobEnvironmentDocuments"],
        serde_json::json!([
            {"kind": "EnvironmentTemplate", "index": 0},
            {"kind": "EnvironmentTemplate", "index": 1},
            {"kind": "EnvironmentTemplate", "index": 2},
            {"kind": "JobTemplate"},
            {"kind": "JobTemplate"},
        ])
    );
    let documents: Vec<Document> =
        serde_json::from_value(json["jobEnvironmentDocuments"].clone()).unwrap();
    assert_eq!(Some(documents), created.job.job_environment_documents);
    assert_eq!(
        json["steps"][0]["environmentStatuses"]["environments"][2],
        serde_json::json!({
            "document": {"kind": "EnvironmentTemplate", "index": 2},
            "environment": "Q3",
            "scope": "ATTACHED",
            "status": "SUPERSEDED",
            "exclusiveGroup": "G",
            "supersededBy": {
                "document": {"kind": "EnvironmentTemplate", "index": 1},
                "environment": "Q2",
                "scope": "ATTACHED",
            },
        })
    );
    for (step, step_json) in created
        .job
        .steps
        .iter()
        .zip(json["steps"].as_array().unwrap())
    {
        let back: openjd_model::job::Step = serde_json::from_value(step_json.clone()).unwrap();
        assert_eq!(&back, step);
    }
}

// ── What a stored Step enters: the statuses alone ────────────────────

/// One row of a hand-built or decoded Step's statuses.
fn status_row(name: &str, scope: &str, status: &str) -> serde_json::Value {
    let document = if scope == "ATTACHED" {
        serde_json::json!({"kind": "EnvironmentTemplate", "index": 0})
    } else {
        serde_json::json!({"kind": "JobTemplate"})
    };
    serde_json::json!({
        "document": document,
        "environment": name,
        "scope": scope,
        "status": status,
    })
}

/// A Job with one Job Environment `A` and one Step.
fn one_environment_job() -> openjd_model::job::Job {
    create_labelled(
        &format!("{HEAD}jobEnvironments:\n- {{name: A, variables: {{V: a}}}}\n{STEP}"),
        &[],
        &[],
    )
    .job
}

/// A Step decoded from JSON with these statuses rows (`None`: no
/// `environmentStatuses` key), as a scheduler that stored it reads it.
fn decoded_step(rows: Option<Vec<serde_json::Value>>) -> openjd_model::job::Step {
    let mut job = one_environment_job();
    let mut json = serde_json::to_value(job.steps.remove(0)).unwrap();
    let obj = json.as_object_mut().unwrap();
    match rows {
        None => {
            obj.remove("environmentStatuses");
        }
        Some(rows) => {
            obj.insert(
                "environmentStatuses".to_string(),
                serde_json::json!({ "environments": rows }),
            );
        }
    }
    serde_json::from_value(json).unwrap()
}

/// A Job with Job Environments `names` (the Job Template's) and no Steps.
fn job_with_environments(names: &[&str]) -> openjd_model::job::Job {
    let mut job = one_environment_job();
    let template = job.job_environments.take().unwrap().remove(0);
    job.steps.clear();
    job.job_environments = (!names.is_empty()).then(|| {
        names
            .iter()
            .map(|n| openjd_model::job::Environment {
                name: (*n).to_string(),
                ..template.clone()
            })
            .collect()
    });
    job
}

/// Every source of a Step's statuses (a decoded Step, a hand-built one) ×
/// every kind of row a reader can meet: the statuses alone decide what the
/// Step enters. `None` statuses enter every Job Environment, even with
/// none; a `DECLINED`, `DISABLED`, `SUPERSEDED`, unknown or Step-scope row,
/// or no row at all, is not entered; an `ATTACHED` row is a Job
/// Environment; and a Step whose `ON_REQUEST` Environments are all
/// requested lists every one.
#[test]
fn what_a_step_enters_comes_from_its_statuses_alone() {
    struct Case {
        job_environments: &'static [&'static str],
        rows: Option<Vec<serde_json::Value>>,
        entered: &'static [&'static str],
    }
    let two: &[&str] = &["A", "B"];
    let row = status_row;
    table(
        &[
            (
                "no statuses, no Job Environments",
                Case {
                    job_environments: &[],
                    rows: None,
                    entered: &[],
                },
            ),
            (
                "no statuses: every Job Environment",
                Case {
                    job_environments: two,
                    rows: None,
                    entered: &["A", "B"],
                },
            ),
            (
                "empty statuses: none",
                Case {
                    job_environments: two,
                    rows: Some(vec![]),
                    entered: &[],
                },
            ),
            (
                "declined, disabled, superseded and missing rows are not entered",
                Case {
                    job_environments: two,
                    rows: Some(vec![
                        row("A", "JOB", "DECLINED"),
                        row("A", "JOB", "DISABLED"),
                        row("B", "JOB", "SUPERSEDED"),
                    ]),
                    entered: &[],
                },
            ),
            (
                "an unknown status is not entered",
                Case {
                    job_environments: two,
                    rows: Some(vec![row("A", "JOB", "LATER"), row("B", "JOB", "ENTERED")]),
                    entered: &["B"],
                },
            ),
            (
                "a Step-scope row of the same name is not a Job Environment",
                Case {
                    job_environments: two,
                    rows: Some(vec![row("A", "STEP", "ENTERED")]),
                    entered: &[],
                },
            ),
            (
                "every ON_REQUEST Environment requested: each is listed",
                Case {
                    job_environments: two,
                    rows: Some(vec![row("A", "JOB", "ENTERED"), row("B", "JOB", "ENTERED")]),
                    entered: &["A", "B"],
                },
            ),
        ],
        |case| {
            let job = job_with_environments(case.job_environments);
            let step = decoded_step(case.rows.clone());
            let entered: Vec<String> = job
                .entered_job_environments(&step)
                .into_iter()
                .map(|r| r.environment)
                .collect();
            assert_eq!(entered, case.entered);
            for name in case.job_environments {
                assert_eq!(
                    step.enters_job_environment(&Document::JobTemplate, name),
                    case.entered.contains(name),
                    "{name}"
                );
            }
            // Without statuses a Step cannot tell a Job Environment from any
            // other name, so it answers true for every name.
            if case.rows.is_none() {
                assert!(step.enters_job_environment(&Document::JobTemplate, "NotInTheJob"));
            }
            // A hand-built Step with the same statuses agrees.
            let mut built = decoded_step(None);
            built.environment_statuses = step.environment_statuses.clone();
            assert_eq!(
                job.entered_job_environments(&built),
                job.entered_job_environments(&step)
            );
            assert!(built.enters_same_job_environments(&step));
        },
    );
    // An attached Environment's row is a Job Environment of the Job.
    let step = decoded_step(Some(vec![status_row("A", "ATTACHED", "ENTERED")]));
    let attached = Document::EnvironmentTemplate {
        index: 0,
        label: None,
    };
    assert!(step.enters_job_environment(&attached, "A"));
    assert!(!step.enters_job_environment(&Document::JobTemplate, "A"));
}

/// `enters_same_job_environments` compares the entered rows only, in
/// order; a Step without statuses equals only another without them.
#[test]
fn steps_enter_the_same_job_environments_by_their_entered_rows() {
    let row = status_row;
    let a = decoded_step(Some(vec![
        row("A", "JOB", "ENTERED"),
        row("B", "JOB", "DECLINED"),
    ]));
    let b = decoded_step(Some(vec![
        row("A", "JOB", "ENTERED"),
        row("B", "JOB", "LATER"),
    ]));
    let c = decoded_step(Some(vec![row("A", "JOB", "ENTERED")]));
    let d = decoded_step(Some(vec![
        row("A", "JOB", "ENTERED"),
        row("A", "STEP", "ENTERED"),
    ]));
    let ab = decoded_step(Some(vec![
        row("A", "JOB", "ENTERED"),
        row("B", "JOB", "ENTERED"),
    ]));
    let ba = decoded_step(Some(vec![
        row("B", "JOB", "ENTERED"),
        row("A", "JOB", "ENTERED"),
    ]));
    let none = decoded_step(None);
    for other in [&b, &c, &d] {
        assert!(a.enters_same_job_environments(other));
        assert!(other.enters_same_job_environments(&a));
    }
    assert!(!a.enters_same_job_environments(&ab));
    assert!(!ab.enters_same_job_environments(&ba));
    assert!(none.enters_same_job_environments(&decoded_step(None)));
    // Without the Job, a Step with statuses that enters every Job
    // Environment is not known to equal one without statuses.
    assert!(!none.enters_same_job_environments(&ab));
    assert!(!ab.enters_same_job_environments(&none));
}

/// A stored Step whose statuses hold a status a later version wrote, for an
/// Environment otherwise entered: it decodes, the Environment is not
/// entered, and writing the Step back fails rather than drop the status.
/// An unknown scope or document kind still rejects the whole Step.
#[test]
fn a_stored_step_with_a_later_status_decodes_and_cannot_be_written_back() {
    let job = job_with_environments(&["A"]);
    let step = decoded_step(Some(vec![status_row("A", "JOB", "LATER")]));
    assert_eq!(
        step.environment_statuses.as_ref().unwrap().environments[0].status,
        EnvironmentStatus::Unrecognized
    );
    assert!(!step.enters_job_environment(&Document::JobTemplate, "A"));
    assert_eq!(job.entered_job_environments(&step), []);
    let err = serde_json::to_value(&step).unwrap_err();
    assert!(err.to_string().contains("Unrecognized"), "{err}");
    let mut base = serde_json::to_value(decoded_step(Some(vec![]))).unwrap();
    for bad in [
        status_row("A", "LATER_SCOPE", "ENTERED"),
        serde_json::json!({
            "document": {"kind": "ServiceTemplate"},
            "environment": "A",
            "scope": "JOB",
            "status": "ENTERED",
        }),
    ] {
        base["environmentStatuses"] = serde_json::json!({ "environments": [bad] });
        let err = serde_json::from_value::<openjd_model::job::Step>(base.clone()).unwrap_err();
        assert!(err.to_string().contains("unknown variant"), "{err}");
    }
}
