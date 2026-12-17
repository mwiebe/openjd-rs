// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Each Step's and Service's Environment statuses, effective Environment
//! parameter values and discarded host requirements on the Job that
//! [`create_job`](super::create_job()) returns, and the last checks of
//! §7.4.1 over each entity's set of Environments as job creation decides
//! it.

use crate::error::{path_field, ModelError};
use crate::job;
use crate::template::validate_v2023_09::wrap_actions::{
    report_service_wrap_layers, report_wrap_layers, service_wrap_layers_of_documents,
    wrap_layers_of_documents,
};
use crate::template::KnownStatus;
use crate::types::ModelExtension;

use super::env_params::EntityState;
use super::services::{self, job_object, job_order, service_state, AttachedServices, JobObject};
use super::staged::{Stage, StagedErrors, NO_SINGLE_INDEX};

/// The combined Job of `sub`, from `job`, the Job built from the Job
/// Template alone, every Step's and Job Template Service's `states`, after
/// §7.4.1 steps 1–6 and 7's value checks, and the attached Services
/// (`external`, [`AttachedServices`]): the attached Environments before the Job Template's own
/// (§1.1 item 7), the attached Services before its own (RFC 0009), each
/// Step's and Service's values; then, with every Session's set known, the
/// Services' scopes; then the `enableIf`s no entity evaluated, once for the
/// Job; then the `WRAP_ACTIONS` single-layer rule over each Step's and each
/// used Service's set (RFC 0008, step 7), Template Schemas §4.3
/// WRAP_ACTIONS constraint 6, and each Step's and used Service's combined
/// host requirements over the Environments `envs` (§3.3.3, step 8); then
/// each entity's statuses and discarded host requirements. `bindings` are
/// the requirement bindings of §1.2.2 item 2. Every error in `staged` is
/// reported in one `ModelValidation` error ([`StagedErrors::finish`]); the
/// caller limits only when there is no other, measured before step 8, on
/// the Steps and every Environment of the Job, which it does not change.
///
/// The scopes are computed by the §9.1 rules over the combined Job, with
/// the dependency graph's cycle check (`composition`), only when no Step or
/// Service is stopped, since a stopped one has no fixed set of
/// Environments: a cycle is reported at the Job Template's root, or at an
/// attachment's `services` when every node of it is one of that
/// attachment's Services; an inline Service whose scope is empty is an
/// error (§9.1 rule 4); and an attached Service whose scope is not empty
/// is *used*, which reports its buffered errors and makes it subject to
/// the Service checks after this. Without the scopes no attached Service
/// is used.
pub(super) fn created_job<'a>(
    sub: &super::Submission<'a>,
    envs: &super::env_params::Environments<'_>,
    mut job: job::Job,
    mut states: Vec<EntityState<'a>>,
    external: AttachedServices<'_, 'a>,
    mut staged: StagedErrors,
    bindings: Vec<job::RequirementBinding>,
) -> Result<job::Job, ModelError> {
    let n_steps = job.steps.len();
    let documents: Vec<job::Document> = sub.candidates.iter().map(|c| c.document.clone()).collect();
    if sub.attached_envs > 0 {
        let attached = sub.candidates[..sub.attached_envs].iter().map(|c| {
            // Filtered to the symbols the Environment references, so
            // `Job.EnvNames` is kept only by one that reads it.
            super::convert_environment_with_symtab(c.environment, Some(&sub.attached_symtab))
        });
        let environments: Vec<_> = attached
            .chain(job.job_environments.take().into_iter().flatten())
            .collect();
        job.job_environment_documents = Some(documents.clone());
        job.job_environments = Some(environments);
    }
    // The caller limits abort job creation alone, and only when no other
    // error was found, so they are reported after every other check.
    let limits = super::check_caller_limits(
        &job.steps,
        job.job_environments.as_deref(),
        job.job_environment_documents.as_deref(),
        sub.ctx,
    );
    // The Services: the attached ones first, then the Job Template's own.
    let own_services = job.services.take().unwrap_or_default();
    let mut all_services = Vec::with_capacity(external.services.len() + own_services.len());
    let mut buffers = Vec::with_capacity(external.services.len());
    let mut choices = Vec::with_capacity(external.services.len());
    for svc in external.services {
        all_services.push(svc.service);
        states.push(svc.state);
        buffers.push(svc.buffer);
        choices.push(svc.choices);
    }
    let n_external = all_services.len();
    all_services.extend(own_services);
    job.services = (!all_services.is_empty()).then_some(all_services);
    let n_entities = n_steps + job.services.as_ref().map_or(0, Vec::len);
    // Per attached Service, whether it evaluated each Environment's own
    // `enableIf`: set when §7.4.1 steps 5–7 are taken for it.
    let mut evaluated: Vec<Vec<bool>> = vec![Vec::new(); n_external];
    // Per attached Service, whether steps 5–7 were taken for it.
    let mut finished = vec![false; n_external];
    // Per entity, its effective values in the Job's Environment order.
    let mut values: Vec<Option<Vec<job::EnvironmentParameterValues>>> = vec![None; n_entities];
    // entered[i][c]: the Sessions of the `i`th entity of the Job (its Steps,
    // then `job.services`, index for index) enter `sub.candidates[c]`. The
    // scopes and cycles below read it; the entities' statuses, which
    // record the same decisions, are set only once every check has passed.
    let mut entered: Vec<Vec<bool>> = vec![vec![false; sub.candidates.len()]; n_entities];
    let take_row = |state: &mut EntityState<'a>| {
        let vals: Vec<_> = state
            .envs
            .iter_mut()
            .filter_map(|e| e.values.take())
            .collect();
        let row: Vec<bool> = (0..sub.candidates.len())
            .map(|c| state.enters_job_environment(c))
            .collect();
        ((!vals.is_empty()).then_some(vals), row)
    };
    for t in 0..states.len() {
        if states[t].requester.attachment().is_some() {
            // §7.4.1 steps 5–7 are not yet taken for it (below).
            continue;
        }
        let i = match job_object(n_steps, &states, t) {
            JobObject::Step(s) => s,
            JobObject::Service(k) => n_steps + k,
        };
        let (v, row) = take_row(&mut states[t]);
        values[i] = v;
        entered[i] = row;
    }
    // An attached Service takes steps 5–7 only once its scope is known not
    // to be empty (Template Schemas §1.2.2), which `analyze` finds.
    let pending: Vec<bool> = (0..n_entities)
        .map(|i| (n_steps..n_steps + n_external).contains(&i))
        .collect();

    // Which entities' Sessions run: every Step, every Job Template Service
    // unless its scope is found empty, and an attached Service only when
    // its scope is found not to be.
    let mut used: Vec<bool> = states
        .iter()
        .map(|s| s.requester.attachment().is_none())
        .collect();
    // Whether the scopes over the combined Job were computed.
    let mut scopes_known = false;
    if !states.iter().any(|s| s.stopped) {
        let mut decide = |i: usize| -> Vec<bool> {
            let x = i - n_steps;
            let t = service_state(n_steps, &states, x);
            services::finish_attached_service(sub, &choices[x], &mut states[t], &mut buffers[x]);
            evaluated[x] = choices[x].evaluated();
            finished[x] = true;
            let (v, row) = take_row(&mut states[t]);
            values[i] = v;
            row
        };
        let analysis = super::composition::analyze(
            &job,
            &documents,
            &mut entered,
            &bindings,
            &pending,
            &mut decide,
        );
        if let Some(cycle) = analysis.cycle {
            let path = match analysis.cycle_document {
                Some(job::Document::EnvironmentTemplate { index, .. }) => path_field(
                    &super::environment_templates::attached_path(index, &sub.attached[index]),
                    "services",
                ),
                _ => sub.job_path.clone(),
            };
            staged
                .at(Stage::Step7, NO_SINGLE_INDEX, 0)
                .add(&path, cycle.to_string());
        } else {
            let repeated = crate::template::validate_v2023_09::service::repeated_service_names(
                sub.job_template.services(),
            );
            let mut unused = Vec::new();
            for (k, scope) in analysis.scopes.into_iter().enumerate() {
                let t = service_state(n_steps, &states, k);
                let empty =
                    matches!(&scope, job::ServiceScope::Steps { steps } if steps.is_empty());
                debug_assert!(k >= n_external || empty != analysis.reached[n_steps + k]);
                // A repeated name, which only an edited template has, is
                // reported as such (`report_duplicate_service_names`); every
                // reference reaches the first, so the repeat's scope is
                // empty and is not also reported as unused.
                let repeats = k >= n_external && repeated[k - n_external];
                if k >= n_external && empty && !repeats {
                    // §9.1 rule 4 at job creation: an `enableIf` that
                    // template validation could not decide left the inline
                    // Service without a Step.
                    unused.push(t);
                }
                used[t] = !empty;
                if let Some(svc) = job.services.as_mut().map(|s| &mut s[k]) {
                    svc.scope = scope;
                }
            }
            report_unused_services(sub, &states, unused, &mut staged);
            scopes_known = true;
            // Each Service's state, found once: service_state searches.
            let service_states: Vec<usize> = (0..job.services.as_ref().map_or(0, Vec::len))
                .map(|k| service_state(n_steps, &states, k))
                .collect();
            services::check_placements(
                &analysis.graph,
                n_steps,
                job.services.as_deref().unwrap_or(&[]),
                |k| used[service_states[k]],
                |k| &states[service_states[k]],
                &mut staged,
            );
        }
    }
    for (i, v) in values.into_iter().enumerate() {
        match i.checked_sub(n_steps) {
            None => job.steps[i].environment_parameters = v,
            Some(k) => {
                if let Some(svc) = job.services.as_mut().map(|s| &mut s[k]) {
                    svc.environment_parameters = v;
                }
            }
        }
    }
    // An attached Service for which steps 5–7 were not taken (its scope is
    // empty, or the scopes were not computed) has decided only what steps
    // 2–4 decide: which `BY_DEFAULT` Environments it declines. Its other
    // statuses were set as if every `enableIf` were `true`, so they are
    // dropped (Template Schemas §1.2.2).
    for (x, done) in finished.iter().enumerate() {
        if *done {
            continue;
        }
        let t = service_state(n_steps, &states, x);
        for env in &mut states[t].envs {
            if env.status != Some(job::EnvironmentStatus::Declined) {
                env.status = None;
                env.superseded_by = None;
            }
        }
    }
    let used_external: Vec<bool> = (0..n_external)
        .map(|x| used[service_state(n_steps, &states, x)])
        .collect();
    // Each used attached Service's own `hostRequirements`, in attachment
    // order: they are resolved only once its scope is known not to be empty
    // (`OwnHostRequirements::WhenUsed`, Template Schemas §1.2.2). A failure
    // aborts job creation alone, naming the Service's document.
    for (x, used) in used_external.iter().enumerate() {
        if !*used {
            continue;
        }
        let t = service_state(n_steps, &states, x);
        let super::env_params::Requester::Service {
            template: svc,
            k,
            attachment: Some(doc),
        } = states[t].requester
        else {
            unreachable!("an attached Service's state names its attachment");
        };
        let att = &sub.attached[doc];
        let att_ctx = super::attachment_context(att, sub.ctx);
        let (requirements, discarded) = super::instantiate::resolve_service_host_requirements(
            svc,
            &states[t].symtab,
            &att_ctx,
            super::EvalBudgets::from_ctx(&att_ctx),
            &crate::error::path_index(&path_field(&[], "services"), k),
            ("Submission", &[]),
        )
        .map_err(|e| {
            services::in_document(e, &super::environment_templates::attached_path(doc, att))
        })?;
        if let Some(service) = job.services.as_mut().map(|s| &mut s[x]) {
            service.host_requirements = requirements;
        }
        states[t].discarded_host_requirements = discarded;
    }
    for (buffer, used) in buffers.into_iter().zip(&used_external) {
        if *used {
            staged.absorb(buffer);
        }
    }
    // §4 item 6: an `enableIf` that no Step or Service evaluated, once for
    // the Job. An attached Service whose scope is empty is never started,
    // and steps 5–7 are not taken for it, so it evaluated nothing.
    let by_used: Vec<bool> = (0..sub.candidates.len())
        .map(|c| {
            evaluated
                .iter()
                .zip(&used_external)
                .any(|(ev, used)| *used && ev.get(c) == Some(&true))
        })
        .collect();
    super::env_params::evaluate_enable_ifs_for_job(
        sub,
        envs,
        |c| !by_used[c],
        job.services.is_some(),
        &mut staged,
    );
    check_wrap_layers(sub, &states, &used, &mut staged);
    services::check_wrap_hooks(sub, &states, &used, &mut staged);
    services::check_wrapped_daemons(sub, &states, &used, &mut staged);
    super::host_requirements::combine_step_host_requirements(
        &mut job,
        sub,
        envs,
        &mut states,
        &used,
        &mut staged,
    );
    if scopes_known {
        super::host_requirements::check_with_consumers_attributes(
            &job,
            &states,
            &used,
            &mut staged,
        );
    }
    staged.finish(sub.model_name())?;
    limits?;

    // Some exactly when a document of the Job lists `ENV_PARAMS`.
    let lists_env_params = sub.lists_env_params
        || sub.attached.iter().any(|a| {
            a.template
                .profile()
                .has_extension(ModelExtension::EnvParams)
        });
    let objects: Vec<JobObject> = (0..states.len())
        .map(|t| job_object(n_steps, &states, t))
        .collect();
    for (object, mut state) in objects.into_iter().zip(states) {
        let discarded = std::mem::take(&mut state.discarded_host_requirements);
        let statuses = step_statuses(sub, envs, state);
        // The scope and cycle analysis read `entered`; the statuses record
        // the same decisions.
        debug_assert!({
            let i = match object {
                JobObject::Step(s) => s,
                JobObject::Service(k) => n_steps + k,
            };
            statuses
                .entered_job_environment_rows()
                .map(|r| (&r.document, r.environment.as_str()))
                .eq(sub
                    .candidates
                    .iter()
                    .zip(&entered[i])
                    .filter(|(_, enters)| **enters)
                    .map(|(c, _)| (&c.document, c.environment.name.as_str())))
        });
        let statuses = lists_env_params.then_some(statuses);
        match object {
            JobObject::Step(s) => {
                let step = &mut job.steps[s];
                step.environment_statuses = statuses;
                step.discarded_host_requirements = discarded;
            }
            JobObject::Service(k) => {
                if let Some(svc) = job.services.as_mut().map(|s| &mut s[k]) {
                    svc.environment_statuses = statuses;
                    svc.discarded_host_requirements = discarded;
                }
            }
        }
    }
    job.requirement_bindings = bindings;
    Ok(job)
}

/// §9.1 rule 4 at job creation: each Job Template Service of `unused`
/// (indices into `states`, in the Job Template's order) has no Step in its
/// scope. Job creation reports each whose scope it finds empty once every
/// `enableIf` and `exclusiveGroup` is decided, and `check_environment_templates`
/// each whose scope is empty whatever they decide. Template validation
/// allows at most ten Services in a list (`validate_service_list`), so only
/// a template edited after decoding can have more than ten unused; the
/// first ten are reported, at their Services, and the rest counted in one
/// error at the list, as
/// `service::CappedReports` counts a list's errors (Q14).
pub(super) fn report_unused_services(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    unused: impl IntoIterator<Item = usize>,
    staged: &mut StagedErrors,
) {
    let mut unused = unused.into_iter();
    for t in unused
        .by_ref()
        .take(crate::template::validate_v2023_09::service::MAX_REPORTED_LIST_ERRORS)
    {
        staged
            .at(Stage::Step7, states[t].index, NO_SINGLE_INDEX)
            .add(
                &states[t].path,
                format!(
                    "Service '{}' is unused: no Step is in its scope once every \
                 enableIf and exclusiveGroup is decided (Template Schemas §9.1 rule 4).",
                    crate::template::validate_v2023_09::service::shortened_name(
                        states[t].requester.name()
                    )
                ),
            );
    }
    let more = unused.count();
    if more > 0 {
        staged.at(Stage::Step7, NO_SINGLE_INDEX, 0).add(
            &path_field(&sub.job_path, "services"),
            format!("and {more} more unused Services."),
        );
    }
}

/// The scope of an Environment of the Job declared by `document`.
fn scope_of(document: &job::Document) -> job::EnvironmentScope {
    match document {
        job::Document::JobTemplate => job::EnvironmentScope::Job,
        job::Document::EnvironmentTemplate { .. } => job::EnvironmentScope::Attached,
    }
}

/// What job creation decided about one Step's or Service's Environments:
/// every Environment it considered, with its status, and its optional
/// entries that named nothing.
pub(super) fn step_statuses(
    sub: &super::Submission<'_>,
    envs: &super::env_params::Environments<'_>,
    state: EntityState<'_>,
) -> job::StepEnvironmentStatuses {
    let job_envs = sub
        .candidates
        .iter()
        .zip(&state.envs)
        .enumerate()
        .filter_map(|(c, (cand, decided))| {
            let status = decided.status?;
            debug_assert!(
                decided.superseded_by.is_none() || status == job::EnvironmentStatus::Superseded,
                "a winner is recorded only for a superseded Environment"
            );
            // A `jobEnvironments` entry whose name an earlier one has (a
            // template-validation error) takes the first's decision, its
            // group's included (`Environments::reached_environment`), so
            // its row records the first's group. An Environment from a
            // document that does not list `ENV_PARAMS` has no group (§4
            // item 4), whatever was set in code.
            let first = &sub.candidates[envs.reached_environment(c)];
            Some(job::StepEnvironmentStatus {
                document: cand.document.clone(),
                environment: cand.environment.name.clone(),
                scope: scope_of(&cand.document),
                status,
                exclusive_group: first
                    .environment
                    .effective_exclusive_group()
                    .filter(|_| first.lists_env_params)
                    .map(str::to_string),
                superseded_by: decided.superseded_by.map(|w| {
                    let winner = &sub.candidates[w];
                    job::SupersedingEnvironment {
                        document: winner.document.clone(),
                        environment: winner.environment.name.clone(),
                        scope: scope_of(&winner.document),
                    }
                }),
            })
        });
    let step = state
        .requester
        .step_environments()
        .iter()
        .zip(&state.step_environments_enabled)
        .map(|(env, &enabled)| job::StepEnvironmentStatus {
            document: job::Document::JobTemplate,
            environment: env.name.clone(),
            scope: job::EnvironmentScope::Step,
            status: match KnownStatus::from_enable_if(enabled) {
                KnownStatus::Known(status) => status,
                // Only before the Job is created.
                KnownStatus::NotKnown | KnownStatus::NotConsidered => {
                    job::EnvironmentStatus::NotKnown
                }
            },
            // Template validation rejects `exclusiveGroup` on a
            // `stepEnvironments` entry, so none is superseded.
            exclusive_group: None,
            superseded_by: None,
        });
    job::StepEnvironmentStatuses {
        environments: job_envs.chain(step).collect(),
        optional_entries_not_found: state.not_found,
    }
}

/// The `WRAP_ACTIONS` single-layer rule (RFC 0008) over each Step's
/// Environment set (§7.4.1 step 7): the Environments of the Job its
/// Sessions enter, attached ones included, each named with its document,
/// and its Step Environments whose own `enableIf` is not `false`, as steps
/// 4 and 6 decided them, built with [`wrap_layers_of_documents`] as
/// template validation builds them (§7.6 rule 5, from what it knows): the
/// Step's final set, without a disabled or superseded one. This check also
/// covers an `enableIf` known only at job creation, on an entry or an
/// Environment, an `exclusiveGroup` that template validation does not
/// decide, and the attached Environments, which it does not know. Steps
/// with the same layers get one error, filed under the first. The rule is
/// then taken over each used Service's set (RFC 0009; `used`, index for
/// index with `states`), whose Sessions enter no Step Environment, in the
/// Job's order, with one error for Services with the same layers.
pub(super) fn check_wrap_layers(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    used: &[bool],
    staged: &mut StagedErrors,
) {
    use job::EnvironmentStatus::Entered;
    let n_steps = sub.job_template.steps.len();
    let job_layers = |state: &EntityState<'_>| -> Vec<_> {
        // Step 6 gives a `jobEnvironments` entry whose name an earlier one
        // has (a template-validation error) the first's decision, so each
        // counts exactly when the entity's statuses mark it `Entered`.
        sub.candidates
            .iter()
            .enumerate()
            .map(|(c, cand)| {
                let status = if state.enters_job_environment(c) {
                    KnownStatus::Known(Entered)
                } else {
                    KnownStatus::NotConsidered
                };
                let document = match &cand.document {
                    job::Document::JobTemplate => None,
                    attached => Some(attached),
                };
                (cand.environment, document, status)
            })
            .collect()
    };
    // A stopped entity enters no Environment for the rule, so it neither
    // joins nor heads a group.
    let steps = states[..n_steps.min(states.len())]
        .iter()
        .filter(|state| !state.stopped)
        .map(|state| {
            let step_envs = state
                .requester
                .step_environments()
                .iter()
                .zip(&state.step_environments_enabled)
                .map(|(env, &enabled)| (env, KnownStatus::from_enable_if(enabled)));
            (
                state.index,
                state.requester.name(),
                wrap_layers_of_documents(job_layers(state), step_envs),
            )
        });
    // Which Environments a Step's Sessions enter depends on the Step, so no
    // layer is shared by all of them.
    report_wrap_layers(&[], steps, |i, message| {
        staged
            .at(Stage::Step7, i, NO_SINGLE_INDEX)
            .add(&states[i].path, message);
    });
    let services: Vec<_> = job_order(n_steps, states)
        .into_iter()
        .filter(|t| *t >= n_steps && used[*t] && !states[*t].stopped)
        .map(|t| {
            (
                t,
                states[t].requester.name(),
                service_wrap_layers_of_documents(
                    job_layers(&states[t])
                        .into_iter()
                        .enumerate()
                        .map(|(c, (env, document, status))| (c, env, document, status)),
                ),
            )
        })
        .collect();
    report_service_wrap_layers(services, |t, message| {
        staged
            .at(Stage::Step7, states[t].index, NO_SINGLE_INDEX)
            .add(&states[t].path, message);
    });
}
