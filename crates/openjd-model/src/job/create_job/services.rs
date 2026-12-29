// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The Services of a submission (RFC 0009 `SERVICE`, Template Schemas
//! §1.2.2): the checks that relate documents only the scheduler sees
//! together.
//!
//! An attached Environment Template may define `services` as well as, or
//! instead of, an `environment`. They become the **external Services** of
//! the Job ([`AttachedServices`]), listed before the Job Template's own,
//! each stamped with its [`job::Document`], since Service names are per
//! document (§1.2.2 item 3). Each selects Environments among those of its
//! own document and of the Environment Templates attached before it, as a
//! Step does among the Job's ([`AttachedServiceChoices`], §1.2 item 6
//! constraint 5). The requirement matching of §1.2.2 item 2 is
//! [`check_services`]; the Service scopes and the dependency graph's cycles
//! over the combined Job are in `composition.rs` and, before the Job is
//! created, [`known_used`] and [`certain_cycle`]; §4.3 WRAP_ACTIONS
//! constraint 6 for the wrapping Environments a Session enters (§1.2.2
//! item 4) is [`check_wrap_hooks`].

use std::collections::HashMap;

use crate::error::{
    path_field, path_index, path_to_string, ModelError, PathElement, ValidationErrors,
};
use crate::job;
use crate::template::validate_v2023_09::env_params::RequesterKind;
use crate::template::validate_v2023_09::helpers::capped_name_list;
use crate::template::validate_v2023_09::service::shortened_name;
use crate::template::EnvironmentActivation;
use crate::types::ModelExtension;

use super::env_params::{DeclaringEnvironment, EntityState, EnvironmentChoices, Requester};
use super::environment_templates::{
    attached_path, AttachedEnvironmentTemplate, Attachments, EntryTarget, SubmissionWarning,
};
use super::instantiate;
use super::staged::{Stage, StagedErrors, NO_SINGLE_INDEX};

/// What the entity of `states[t]` is in the Job: a Step, by index into
/// `job.steps`, or a Service, by index into `job.services`, where the
/// attached Services come before the Job Template's own. `states` holds the
/// `n_steps` Steps, then the Job Template's Services, then the attached
/// ones.
pub(super) enum JobObject {
    /// `job.steps[i]`.
    Step(usize),
    /// `job.services[k]`.
    Service(usize),
}

/// How many of `states[n_steps..]` are the Job Template's own Services.
/// They come before the attached ones ([`JobObject`]), so this is a binary
/// search: [`job_object`] and [`service_state`] are called per entity and
/// per Environment, so a linear count here would make job creation grow
/// with the fourth power of the number of attachments.
fn own_service_count(n_steps: usize, states: &[EntityState<'_>]) -> usize {
    let services = states.get(n_steps..).unwrap_or_default();
    services.partition_point(|s| s.requester.attachment().is_none())
}

/// See [`JobObject`].
pub(super) fn job_object(n_steps: usize, states: &[EntityState<'_>], t: usize) -> JobObject {
    if t < n_steps {
        return JobObject::Step(t);
    }
    let own = own_service_count(n_steps, states);
    let k = t - n_steps;
    if k < own {
        JobObject::Service(states.len() - n_steps - own + k)
    } else {
        JobObject::Service(k - own)
    }
}

/// The indices of `states` in the Job's order: the Steps, then the
/// Services in `job.services` order (the attached ones first).
pub(super) fn job_order(n_steps: usize, states: &[EntityState<'_>]) -> Vec<usize> {
    let own = own_service_count(n_steps, states);
    debug_assert!(
        states[n_steps + own..]
            .iter()
            .all(|s| s.requester.attachment().is_some()),
        "the Job Template's Services come before the attached ones"
    );
    (0..n_steps)
        .chain(n_steps + own..states.len())
        .chain(n_steps..n_steps + own)
        .collect()
}

/// The index into `states` of `job.services[k]` ([`JobObject`]), the
/// inverse of [`job_object`]; [`NO_SINGLE_INDEX`] when there is none.
pub(super) fn service_state(n_steps: usize, states: &[EntityState<'_>], k: usize) -> usize {
    let own = own_service_count(n_steps, states);
    let external = states.len().saturating_sub(n_steps + own);
    if k < external {
        n_steps + own + k
    } else if k < external + own {
        n_steps + (k - external)
    } else {
        NO_SINGLE_INDEX
    }
}

/// How to refer to document `doc` of `attached` in prose: `the Job
/// Template`, or the attachment's label or `EnvironmentTemplate[i]`.
pub(super) fn document_name(
    attached: &[AttachedEnvironmentTemplate<'_>],
    doc: Option<usize>,
) -> String {
    match doc {
        None => "the Job Template".to_string(),
        Some(d) => path_to_string(&attached_path(d, &attached[d])),
    }
}

/// Why no enabled `environment:` entry of an Environment Template's
/// Service can reach an Environment of an Environment Template attached
/// before its own (Template Schemas §3.2.1 items 3 and 4, §1.2 item 6
/// constraint 5).
enum Unreachable {
    /// Its own document's `environment` has its name, and an entry's name
    /// resolves to that first.
    Hidden,
    /// Two or more earlier attached Environments have its name, these
    /// (item 3). Only a disabled entry refers to them, to decline each
    /// `BY_DEFAULT` one.
    Ambiguous(Vec<usize>),
}

/// The names the `environment:` entries of a Service of one Environment
/// Template resolve against (RFC 0009, §1.2 item 6 constraint 5): its own
/// document's `environment`, in the place of the `jobEnvironments` entries,
/// and the Environments of the Environment Templates attached before it,
/// in the place of the attached ones. Indices are into
/// [`Submission::candidates`](super::Submission::candidates).
struct ServiceEntryNames<'a> {
    /// The document's own `environment`, by name and index, if it has one.
    own: Option<(&'a str, usize)>,
    /// The earlier attachments' Environments of each name, in attachment
    /// order.
    earlier: HashMap<&'a str, Vec<usize>>,
    /// Each earlier attachment's Environment's name, with its index, in
    /// attachment order.
    earlier_list: Vec<(&'a str, usize)>,
}

impl<'a> ServiceEntryNames<'a> {
    /// The names for the Services of attachment `doc` of `sub`.
    fn of(sub: &super::Submission<'a>, doc: usize) -> Self {
        let mut own = None;
        let mut earlier: HashMap<&'a str, Vec<usize>> = HashMap::new();
        let mut earlier_list = Vec::new();
        for (c, cand) in sub.candidates[..sub.attached_envs].iter().enumerate() {
            let name = cand.environment.name.as_str();
            match cand.attachment {
                Some(d) if d < doc => {
                    earlier.entry(name).or_default().push(c);
                    earlier_list.push((name, c));
                }
                Some(d) if d == doc => own = Some((name, c)),
                _ => {}
            }
        }
        Self {
            own,
            earlier,
            earlier_list,
        }
    }

    /// What an entry naming `name` refers to: the document's own
    /// `environment` first, then the earlier attachments of that name.
    fn resolve(&self, name: &str) -> EntryTarget {
        if let Some((own, c)) = self.own {
            if own == name {
                return EntryTarget::JobEnvironment(c);
            }
        }
        match self.earlier.get(name).map_or(&[][..], Vec::as_slice) {
            [] => EntryTarget::Absent,
            [c] => EntryTarget::Attached(*c),
            many => EntryTarget::Ambiguous(many.to_vec()),
        }
    }

    /// Why no enabled entry reaches the earlier attached Environment named
    /// `name`; `None` when one does.
    /// Decided by the rule the Job Template's entries follow
    /// ([`unreachable_kind`](super::environment_templates::unreachable_kind)),
    /// with the document's own `environment` in the place of the
    /// `jobEnvironments` entries.
    fn unreachable(&self, name: &str) -> Option<Unreachable> {
        let earlier = self.earlier.get(name).map_or(&[][..], Vec::as_slice);
        let named_like_own = self.own.is_some_and(|(own, _)| own == name);
        match super::environment_templates::unreachable_kind(named_like_own, earlier.len())? {
            super::environment_templates::UnreachableKind::Hidden => Some(Unreachable::Hidden),
            super::environment_templates::UnreachableKind::Ambiguous => {
                Some(Unreachable::Ambiguous(earlier.to_vec()))
            }
        }
    }
}

/// Template Schemas §3.2.1 item 4's warnings for the Services of each
/// attached Environment Template that has some, whose entries resolve with
/// its own `environment` in the place of the `jobEnvironments` entries
/// (§1.2 item 6 constraint 5): an earlier attachment's Environment of that
/// name is hidden from them. A document with `services` lists `SERVICE`,
/// so `ENV_PARAMS` too (`service::check_prerequisites`), and its Services'
/// entries can name an Environment.
pub(super) fn hidden_environment_warnings(sub: &super::Submission<'_>) -> Vec<SubmissionWarning> {
    let mut warnings = Vec::new();
    for (d, att) in sub.attached.iter().enumerate() {
        if att.template.services().is_empty() {
            continue;
        }
        let names = ServiceEntryNames::of(sub, d);
        let document = document_name(sub.attached, Some(d));
        for &(name, c) in &names.earlier_list {
            if matches!(names.unreachable(name), Some(Unreachable::Hidden)) {
                warnings.push(SubmissionWarning {
                    path: path_field(&sub.candidates[c].path, "name"),
                    message: format!(
                        "Environment '{}' has the same name as the environment of \
                         {document}, so no 'environment:' dependency of a Service of {document} \
                         can reach it (Template Schemas §3.2.1 item 4, §1.2 item 6 constraint 5).",
                        shortened_name(name)
                    ),
                });
            }
        }
    }
    warnings
}

/// The error for the earlier attached Environment `env`, which no enabled
/// entry of the Environment Template's Service `label`, of the document
/// named `document`, can reach (`why`), so that its parameters without a
/// `default`, `required`, cannot be supplied, though it applies to the
/// Service by its `activation` whatever its `enableIf` or `exclusiveGroup`
/// (§3.2 constraint 7). `env_doc_names` names the document of each
/// attached Environment.
fn unreachable_message(
    env: &crate::template::Environment,
    why: &Unreachable,
    label: &str,
    document: &str,
    required: &[&str],
    env_doc_names: &[String],
) -> String {
    let (hidden, enabled, item) = match why {
        Unreachable::Hidden => (
            format!("has the same name as the environment of {document}"),
            "",
            "item 4",
        ),
        Unreachable::Ambiguous(many) => (
            format!(
                "is defined by {} attached Environment Templates ({})",
                many.len(),
                capped_name_list(many.iter().map(|d| env_doc_names[*d].as_str()), many.len())
            ),
            "enabled ",
            "item 3",
        ),
    };
    let grouped = env.enable_if.is_some() || env.effective_exclusive_group().is_some();
    // A disabled entry can decline an ambiguous `BY_DEFAULT` one, and this
    // error is reported only where the Service does not.
    let applies = match env.activation() {
        EnvironmentActivation::ByDefault => {
            let declined = if matches!(why, Unreachable::Ambiguous(_)) {
                " and the Service does not decline it with a disabled entry"
            } else {
                ""
            };
            if grouped {
                format!(
                    "Its activation is BY_DEFAULT{declined}, so it applies to the Service \
                     whatever its enableIf and exclusiveGroup (§3.2 constraint 7)"
                )
            } else {
                format!(
                    "Its activation is BY_DEFAULT{declined}, so the Service's Sessions enter it"
                )
            }
        }
        // An `ON_REQUEST` one has no such error, since no entry can
        // request it.
        EnvironmentActivation::Always | EnvironmentActivation::OnRequest => {
            "Its activation is ALWAYS, so the Service's Sessions enter it".to_string()
        }
    };
    format!(
        "Environment '{}' {hidden}, so no {enabled}'environment:' dependency of {label} can reach \
         it (Template Schemas §3.2.1 {item}, §1.2 item 6 constraint 5), and it has parameters \
         without a default that the Service cannot supply: {}. {applies}, and the submission is \
         rejected (§3.2.1).",
        shortened_name(&env.name),
        capped_name_list(required.iter().copied(), required.len()),
    )
}

/// The constraint 7 reason for an Environment Template's Service (RFC
/// 0009), which completes
/// [`missing_parameters_message`](crate::template::validate_v2023_09::env_params::missing_parameters_message).
const EVERY_ENVIRONMENT_OF_EXTERNAL_SERVICE: &str =
    "every Environment of its own document and of the Environment Templates attached before it \
     with activation ALWAYS, each one with activation BY_DEFAULT that the Service does not \
     decline, and each one with activation ON_REQUEST that the Service requests; Template \
     Schemas §3.2 constraint 7, §1.2 item 6 constraint 5";

/// The Environments an Environment Template's Service chooses among (RFC
/// 0009, Template Schemas §4 item 8, §1.2 item 6 constraint 5): those of
/// its own document and of the Environment Templates attached before it,
/// whatever their names, with no exception for one that lists it. Its
/// entries follow a Step's rules ([`EnvironmentChoices`]), with its own
/// document's `environment` in the place of the `jobEnvironments` entries:
/// an entry's name resolves to that one if it has the name, and otherwise
/// among the earlier attachments' Environments, where one whose name two or
/// more define refers to each of them and none has no effect. An enabled
/// entry that does not name its own document's `environment` must give
/// `required: false`
/// ([`other_document_request_message`](crate::template::validate_v2023_09::service::other_document_request_message)).
/// An earlier attachment's Environment that no enabled entry reaches, one
/// its own document's `environment` hides or one of an ambiguous name, gets
/// an error at the attachment ([`unreachable_message`]) where it applies to
/// the Service and has parameters without a `default`.
///
/// Each Service decides with Environments of its own
/// ([`DeclaringEnvironment`]s set up for it), so that an `enableIf` or
/// `default` failure is reported only with the Service it belongs to
/// ([`report_enable_if_errors`](Self::report_enable_if_errors)).
pub(crate) struct AttachedServiceChoices<'e, 'a> {
    /// The Job's attachments, which name the documents in messages.
    job: &'e Attachments,
    /// How many Environments the Job has.
    len: usize,
    /// How many of them are attached.
    attached: usize,
    /// The names of the Environment Templates attached before the
    /// Service's own.
    earlier: Vec<String>,
    names: ServiceEntryNames<'a>,
    /// Per Environment of the Job, the Service's own set-up of it, for
    /// those it chooses among.
    declaring: Vec<Option<DeclaringEnvironment<'a>>>,
    /// How messages name the Service: `Service 'S' (<document>)`.
    label: String,
    /// The name of the Service's own document.
    document: String,
    /// Per Environment of the Job, why no enabled entry of the Service
    /// reaches it, with its path, for an earlier attachment's that the
    /// Service's own document's `environment` hides or whose name two or
    /// more earlier attachments define (§3.2.1 items 4 and 3, §1.2 item 6
    /// constraint 5).
    unreachable: Vec<Option<(Unreachable, Vec<PathElement>)>>,
}

impl<'e, 'a> AttachedServiceChoices<'e, 'a> {
    /// The Environments the Service `label` of attachment `doc` of `sub`
    /// chooses among; `job` holds the Job's attachments.
    pub(crate) fn new(
        sub: &super::Submission<'a>,
        job: &'e Attachments,
        doc: usize,
        label: &str,
    ) -> Self {
        let mut declaring: Vec<Option<DeclaringEnvironment<'a>>> =
            (0..sub.candidates.len()).map(|_| None).collect();
        for (c, cand) in sub.candidates[..sub.attached_envs].iter().enumerate() {
            if cand.attachment.is_none_or(|d| d > doc) {
                continue;
            }
            let de = DeclaringEnvironment::new(
                cand.document.clone(),
                cand.environment,
                &cand.path,
                cand.lists_env_params,
            );
            // The definitions were checked for the Job's own Environments
            // (§4.5 item 2); checking them into a scratch list marks each
            // failed literal `default` reported, so it is not reported again
            // for this Service.
            de.check_definitions(
                &sub.default_symtab,
                sub.budgets,
                &mut ValidationErrors::default(),
            );
            declaring[c] = Some(de);
        }
        let names = ServiceEntryNames::of(sub, doc);
        let mut unreachable: Vec<Option<(Unreachable, Vec<PathElement>)>> =
            (0..sub.candidates.len()).map(|_| None).collect();
        for &(name, c) in &names.earlier_list {
            unreachable[c] = names
                .unreachable(name)
                .map(|why| (why, sub.candidates[c].path.clone()));
        }
        Self {
            job,
            len: sub.candidates.len(),
            attached: sub.attached_envs,
            earlier: (0..doc)
                .map(|d| document_name(sub.attached, Some(d)))
                .collect(),
            names,
            declaring,
            label: label.to_string(),
            document: document_name(sub.attached, Some(doc)),
            unreachable,
        }
    }

    /// Report each failed `enableIf` of the Environments the Service
    /// chose among, into `add` with the index of the first entity it names
    /// and the Environment (§7.4.1 step 6).
    pub(crate) fn report_enable_if_errors(
        &self,
        mut add: impl FnMut(usize, usize, Vec<PathElement>, String),
    ) {
        for (c, de) in self.declaring.iter().enumerate() {
            if let Some(de) = de {
                de.report_enable_if_errors(|first, path, message| add(first, c, path, message));
            }
        }
    }

    /// Per Environment of the Job, whether the Service
    /// [evaluated](DeclaringEnvironment::evaluated) its own `enableIf`.
    pub(crate) fn evaluated(&self) -> Vec<bool> {
        self.declaring
            .iter()
            .map(|de| de.as_ref().is_some_and(DeclaringEnvironment::evaluated))
            .collect()
    }
}

impl<'a> EnvironmentChoices<'a> for AttachedServiceChoices<'_, 'a> {
    fn len(&self) -> usize {
        self.len
    }

    fn is_attached(&self, c: usize) -> bool {
        c < self.attached
    }

    fn offers(&self, c: usize) -> bool {
        self.declaring.get(c).is_some_and(Option::is_some)
    }

    fn get(&self, c: usize) -> &DeclaringEnvironment<'a> {
        self.declaring[c]
            .as_ref()
            .expect("the steps take only an Environment the Service chooses among")
    }

    fn reached_environment(&self, c: usize) -> usize {
        // The document's own `environment` is its only one, and an
        // attachment of an earlier document is never reached in its place.
        c
    }

    fn resolve(&self, name: &str) -> EntryTarget {
        self.names.resolve(name)
    }

    fn report_entry(
        &self,
        _kind: RequesterKind,
        name: &str,
        dep: &crate::template::StepDependency,
        entry_path: &[PathElement],
        target: &EntryTarget,
        errors: &mut ValidationErrors,
    ) -> bool {
        // Constraint 5's own rule is checked beside the rules it takes from
        // a Step's entry, not in place of them, so an entry that breaks it
        // and names an ambiguous name gets the item 3 error a Step's entry
        // gets too.
        let must_be_optional =
            crate::template::validate_v2023_09::service::other_document_request_message(
                dep,
                name,
                self.names.own.map(|(own, _)| own),
            );
        let required_error = must_be_optional.is_some();
        if let Some(msg) = must_be_optional {
            errors.add(entry_path, msg);
        }
        let env_path = path_field(entry_path, "environment");
        match target {
            // An entry naming nothing is not the document's own
            // `environment`, so a required one has the error above, which
            // stands in for item 2's: a Step's entry gets the one error
            // telling it to give `required: false`, and so does this one.
            EntryTarget::Absent => !required_error,
            EntryTarget::Ambiguous(many) => {
                self.job
                    .report_ambiguous(&shortened_name(name), many, &env_path, errors);
                false
            }
            EntryTarget::JobEnvironment(_) | EntryTarget::Attached(_) => false,
        }
    }

    fn optional_entry_warning(&self, name: &str, env_path: Vec<PathElement>) -> SubmissionWarning {
        let earlier = if self.earlier.is_empty() {
            "no Environment Template is attached before this one".to_string()
        } else {
            format!(
                "none of the Environment Templates attached before this one ({}) defines it",
                capped_name_list(self.earlier.iter().map(String::as_str), self.earlier.len())
            )
        };
        SubmissionWarning {
            path: env_path,
            message: format!(
                "names Environment '{}', which is not this document's environment, and \
                 {earlier}. The entry has 'required: false', so it has no effect (Template \
                 Schemas §3.2.1 item 2).",
                shortened_name(name)
            ),
        }
    }

    fn reported_apart(&self, c: usize, names: &[&str], errors: &mut ValidationErrors) -> bool {
        // A Service has no `stepEnvironments`. An earlier attachment's
        // Environment that no enabled entry of it reaches still applies by
        // its `activation`, and no entry can supply its parameters, so it
        // gets an error at the attachment in place of constraint 7's
        // advice.
        let Some((why, path)) = &self.unreachable[c] else {
            return false;
        };
        errors.add(
            &path_field(path, "envParameterDefinitions"),
            unreachable_message(
                self.get(c).env,
                why,
                &self.label,
                &self.document,
                names,
                &self.job.doc_names,
            ),
        );
        true
    }

    fn missing_reasons(&self, _kind: RequesterKind) -> [&'static str; 2] {
        [EVERY_ENVIRONMENT_OF_EXTERNAL_SERVICE; 2]
    }
}

/// One attached Service ([`AttachedServices`]): the instantiated Service,
/// stamped with its document; its state, filed after the Job Template's
/// Services, after §7.4.1 steps 2–4; and the Environments it chooses
/// among. Steps 5–7 are taken for it only once its scope is known not to be
/// empty ([`finish_attached_service`], Template Schemas §1.2.2), and their
/// errors go to `buffer`.
pub(crate) struct AttachedService<'e, 'a> {
    pub(crate) service: job::Service,
    pub(crate) state: EntityState<'a>,
    pub(crate) choices: AttachedServiceChoices<'e, 'a>,
    pub(crate) buffer: StagedErrors,
}

/// The external (attached) Services of a submission (RFC 0009, Template
/// Schemas §1.2.2): every attached Environment Template's `services`, in
/// attachment order and then `services` order, instantiated, with what job
/// creation decided about each one's Environments.
pub(crate) struct AttachedServices<'e, 'a> {
    pub(crate) services: Vec<AttachedService<'e, 'a>>,
}

impl<'e, 'a> AttachedServices<'e, 'a> {
    /// Instantiate the attached Services of `sub` and take §7.4.1 steps
    /// 2–4 for each, among the Environments `envs` attaches to the Job.
    ///
    /// Each attachment is evaluated under its own profile, with the merged
    /// Job Parameters and `Job.Name`, and `Job.EnvNames` when it lists
    /// `EXPR`. Its Services are instantiated as a `services` entry is
    /// ([`instantiate::instantiate_service`]), each depending only on the
    /// Services of its own document it lists, whose endpoints it may read.
    /// Every check failure is filed with the template-validation-style
    /// errors, after every other, under the attachment's own position
    /// (`1 + doc`), at paths that start with the document's; a resolution
    /// failure aborts alone, naming its document ([`in_document`]). A
    /// Service's own `hostRequirements` are not resolved here, but only once
    /// it is known to be used ([`instantiate::OwnHostRequirements::WhenUsed`]).
    pub(crate) fn new(
        sub: &'a super::Submission<'a>,
        envs: &'e super::env_params::Environments<'a>,
        staged: &mut StagedErrors,
    ) -> Result<Self, ModelError> {
        let n_own = sub.job_template.services().len();
        let first = sub.job_template.steps.len() + n_own;
        let mut built_services: Vec<(job::Service, EntityState<'a>)> = Vec::new();
        for (doc, att) in sub.attached.iter().enumerate() {
            let doc_path = attached_path(doc, att);
            let document = sub.attachment_document(doc);
            let att_ctx = super::attachment_context(att, sub.ctx);
            let has_expr = att_ctx.profile.has_extension(ModelExtension::Expr);
            let symtab = if has_expr {
                &sub.attached_symtab
            } else {
                &sub.default_symtab
            };
            let own = att.template.services();
            let icx = instantiate::InstantiateCtx {
                has_expr,
                ctx: &att_ctx,
                budgets: super::EvalBudgets::from_ctx(&att_ctx),
                requirements: &sub.listed.no_requirements,
                error_root: ("Submission", &[]),
            };
            // This document's check failures, re-rooted under its path.
            let mut doc_errors = ValidationErrors::default();
            for (k, svc) in own.iter().enumerate() {
                let built = instantiate::instantiate_service(
                    svc,
                    symtab,
                    icx,
                    &path_index(&path_field(&[], "services"), k),
                    sub.listed.attached_services[doc].listed(svc.dependencies.as_deref()),
                    job::ServiceScope::steps::<[&str; 0], &str>([]),
                    // Resolved only once it is used (`statuses::created_job`).
                    instantiate::OwnHostRequirements::WhenUsed,
                    &mut doc_errors,
                )
                .map_err(|e| in_document(e, &doc_path))?;
                // One that declined to build has filed its failure; the
                // submission fails on it.
                let Some((mut service, symtab, discarded)) = built else {
                    continue;
                };
                // §1.2.2 item 3: the Service is known by (document, name).
                service.document = document.clone();
                let state = EntityState::new(
                    sub,
                    first + built_services.len(),
                    Requester::Service {
                        template: svc,
                        k,
                        attachment: Some(doc),
                    },
                    path_index(&path_field(&doc_path, "services"), k),
                    symtab,
                    discarded,
                );
                built_services.push((service, state));
            }
            staged
                .at(Stage::Validation, NO_SINGLE_INDEX, 1 + doc)
                .extend_remapped(doc_errors, |p| doc_path.iter().chain(p).cloned().collect());
        }
        let services = built_services
            .into_iter()
            .map(|(service, mut state)| {
                let choices = begin_attached_service(sub, &envs.attachments, &mut state, staged);
                AttachedService {
                    service,
                    state,
                    choices,
                    buffer: StagedErrors::default(),
                }
            })
            .collect();
        Ok(Self { services })
    }
}

/// The Environments of an Environment Template's Service, `state` (Template
/// Schemas §4 item 8, §1.2 item 6 constraint 5): §7.4.1 steps 2–7, as for a
/// Step, among the Environments [`AttachedServiceChoices`] offers it, those
/// of its own document and of the Environment Templates attached before it:
/// [`begin_attached_service`], then [`finish_attached_service`]. Returns
/// the Environments it chose among.
pub(super) fn decide_attached_service<'e, 'a>(
    sub: &super::Submission<'a>,
    job: &'e Attachments,
    state: &mut EntityState<'a>,
    staged: &mut StagedErrors,
    buffer: &mut StagedErrors,
) -> AttachedServiceChoices<'e, 'a> {
    let choices = begin_attached_service(sub, job, state, staged);
    finish_attached_service(sub, &choices, state, buffer);
    choices
}

/// §7.4.1 steps 2–4 for the Environment Template's Service `state`, whose
/// errors (an entry's `enableIf`, its resolution, and a decline of an
/// `ALWAYS` Environment) go to `staged` and are reported whatever its scope
/// (Template Schemas §1.2.2). Returns the Environments it chooses among.
pub(super) fn begin_attached_service<'e, 'a>(
    sub: &super::Submission<'a>,
    job: &'e Attachments,
    state: &mut EntityState<'a>,
    staged: &mut StagedErrors,
) -> AttachedServiceChoices<'e, 'a> {
    let doc = state.requester.attachment().unwrap_or_default();
    let choices = AttachedServiceChoices::new(sub, job, doc, &state.label);
    super::take_job_creation_steps_2_to_4(sub, &choices, state, staged);
    choices
}

/// §7.4.1 steps 5–7 for the Environment Template's Service `state`, after
/// [`begin_attached_service`] returned `choices`: its effective values, the
/// `enableIf`s and `exclusiveGroup`s of the Environments it chooses among,
/// and its value checks. Their errors, and each failed `enableIf` of those
/// Environments, go to `buffer`, which job creation reports only when the
/// Service's scope is not empty; job creation takes these steps only for
/// such a Service (Template Schemas §1.2.2). Afterwards
/// [`evaluated`](AttachedServiceChoices::evaluated) says which own
/// `enableIf`s it evaluated, entered or superseded, which then are not
/// evaluated again for the Job.
pub(super) fn finish_attached_service<'a>(
    sub: &super::Submission<'a>,
    choices: &AttachedServiceChoices<'_, 'a>,
    state: &mut EntityState<'a>,
    buffer: &mut StagedErrors,
) {
    super::take_job_creation_steps_5_to_7(sub, choices, state, buffer);
    choices.report_enable_if_errors(|first, c, path, message| {
        buffer.at(Stage::Step6, first, c).add(&path, message);
    });
}

/// Template Schemas §4.3 WRAP_ACTIONS constraint 6 over the combined Job,
/// once every entity's Environments are known (Template Schemas §1.2.2 item
/// 4). A wrapping Environment of the Job that a Task Session enters must
/// define `onWrapEnvEnter`, `onWrapTaskRun`, and `onWrapEnvExit`, and one
/// that the Sessions of a used Service (`used`, index for index with
/// `states`) enter must define `onWrapEnvEnter`, `onWrapEnvExit`, and the
/// four `onWrapService*` hooks. The Task-Session case is checked here only
/// for an Environment from a document that declares `SERVICE` or
/// `ENV_DAEMON`: without either, RFC 0008's rule that a wrapper defines all
/// three of its hooks was checked at template validation. The Service-Session case covers every
/// document: one that does not declare `SERVICE` cannot define the hooks. A
/// wrapping Step Environment is entered only by its Step's Task Sessions;
/// template validation checked the ones whose `enableIf` is known to be
/// `true` (§7.6 rule 5), and the others are checked here. A stopped entity
/// enters no Environment of the Job, and a stopped Step's Step Environments
/// are skipped. Each error names the first Step and the first Service (in
/// the Job's order) whose Sessions enter the Environment, and is filed
/// under §7.4.1 step 7, after every entity's errors.
pub(super) fn check_wrap_hooks(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    used: &[bool],
    staged: &mut StagedErrors,
) {
    use crate::template::validate_v2023_09::wrap_actions::defined_wrap_hooks;
    let n_steps = sub.job_template.steps.len();
    let order = job_order(n_steps, states);
    let errors = staged.at(Stage::Step7, NO_SINGLE_INDEX, 1);
    for (c, cand) in sub.candidates.iter().enumerate() {
        let declares_service = cand.ctx.profile.has_extension(ModelExtension::Service);
        // Without SERVICE or ENV_DAEMON, RFC 0008's rule that a wrapper
        // defines all three of its hooks was checked at template validation.
        let every_action_rule =
            declares_service || cand.ctx.profile.has_extension(ModelExtension::EnvDaemon);
        let task = every_action_rule
            .then(|| {
                order
                    .iter()
                    .find(|t| **t < n_steps && states[**t].enters_job_environment(c))
                    .map(|t| states[*t].shown_label())
            })
            .flatten();
        let service = order
            .iter()
            .find(|t| **t >= n_steps && used[**t] && states[**t].enters_job_environment(c))
            .map(|t| states[*t].label.as_str());
        report_wrap_hooks(
            &cand.environment.name,
            cand.environment
                .script
                .as_ref()
                .map(|s| defined_wrap_hooks(&s.actions.wrap_hooks())),
            &document_name(sub.attached, cand.attachment),
            &cand.path,
            declares_service,
            cand.ctx.profile.has_extension(ModelExtension::EnvParams),
            task.as_deref(),
            service,
            errors,
        );
    }
    let job_profile = sub.job_template.profile();
    if !job_profile.has_extension(ModelExtension::Service)
        && !job_profile.has_extension(ModelExtension::EnvDaemon)
    {
        return;
    }
    let job_ctx = sub
        .job_template
        .default_validation_context()
        .with_caller_limits(sub.ctx.caller_limits.clone());
    let known = crate::template::validate_v2023_09::format_strings::known_enable_ifs(
        sub.job_template,
        &job_ctx,
        None,
    );
    for state in states[..n_steps].iter().filter(|s| !s.stopped) {
        let envs = state.requester.step_environments();
        for (j, (env, enabled)) in envs
            .iter()
            .zip(&state.step_environments_enabled)
            .enumerate()
        {
            if *enabled != Some(true) || known.step_environment(state.index, j) == Some(true) {
                continue;
            }
            report_wrap_hooks(
                &env.name,
                env.script
                    .as_ref()
                    .map(|s| defined_wrap_hooks(&s.actions.wrap_hooks())),
                &document_name(sub.attached, None),
                &path_index(&path_field(&state.path, "stepEnvironments"), j),
                true,
                true,
                Some(&state.shown_label()),
                None,
                errors,
            );
        }
    }
}

/// Template Schemas §4.6.3 over the combined Job, once every entity's
/// Environments are known, with the one implementation of the rule that
/// template validation also uses
/// ([`WrappedDaemonCheck`](crate::template::validate_v2023_09::env_daemon::WrappedDaemonCheck)):
/// for the Sessions of each Step that is not stopped, and of each used
/// Service (`used`, index for index with `states`), the Environments they
/// enter in order (the Environments of the Job they enter, then, for a
/// Step, its Step Environments that its Sessions enter). A wrapper's
/// document may not declare `ENV_DAEMON`, and the message then says how to
/// fix it. Filed under §7.4.1 step 7, after `check_wrap_hooks`'s errors.
/// Template validation reported the pairs in the Job Template that its
/// Sessions were known to enter, so a Job reaches this check only without
/// them.
pub(super) fn check_wrapped_daemons(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    used: &[bool],
    staged: &mut StagedErrors,
) {
    use crate::template::validate_v2023_09::env_daemon::{EnteredEnvironment, WrappedDaemonCheck};
    let n_steps = sub.job_template.steps.len();
    let job_declares = sub
        .job_template
        .profile()
        .has_extension(ModelExtension::EnvDaemon);
    // `(None, c)` for `sub.candidates[c]`, `(Some(t), j)` for entity `t`'s
    // `stepEnvironments[j]`.
    let mut check = WrappedDaemonCheck::<(Option<usize>, usize)>::new();
    let errors = staged.at(Stage::Step7, NO_SINGLE_INDEX, 2);
    for t in job_order(n_steps, states) {
        let state = &states[t];
        // Every Step is used; a Service is used when its scope is not empty.
        if state.stopped || !used[t] {
            continue;
        }
        let mut entered: Vec<EnteredEnvironment<'_, _>> = sub
            .candidates
            .iter()
            .enumerate()
            .filter(|(c, _)| state.enters_job_environment(*c))
            .map(|(c, cand)| EnteredEnvironment {
                env: cand.environment,
                path: cand.path.clone(),
                label: format!(
                    "'{}', defined by {}",
                    crate::template::validate_v2023_09::service::shortened_name(
                        &cand.environment.name
                    ),
                    document_name(sub.attached, cand.attachment)
                ),
                declares_env_daemon: cand.ctx.profile.has_extension(ModelExtension::EnvDaemon),
                key: (None, c),
            })
            .collect();
        // A Service has no Step Environments.
        for (j, (env, enabled)) in state
            .requester
            .step_environments()
            .iter()
            .zip(&state.step_environments_enabled)
            .enumerate()
        {
            if *enabled == Some(true) {
                entered.push(EnteredEnvironment {
                    env,
                    path: path_index(&path_field(&state.path, "stepEnvironments"), j),
                    label: format!(
                        "'{}' (stepEnvironments of {})",
                        crate::template::validate_v2023_09::service::shortened_name(&env.name),
                        state.shown_label()
                    ),
                    declares_env_daemon: job_declares,
                    key: (Some(t), j),
                });
            }
        }
        check.check(&state.shown_label(), &entered, errors);
    }
    check.finish(errors);
}

/// Template Schemas §4.3 WRAP_ACTIONS constraint 6 for one wrapping
/// Environment `name`, shortened in its messages ([`shortened_name`]), with
/// the hooks `defined` (`None` without a script), defined by `document`
/// (named in prose) at `env_path`: when the Sessions of `task` (`Step 'X'`,
/// its name shortened) enter it, it must define the three Task-Session
/// hooks, and when those of `service` (`Service 'X'`, with its document
/// when attached) do, the six Service-Session hooks (Template Schemas
/// §1.2.2 item 4). A document that does not declare `SERVICE`
/// (`declares_service`) cannot define the latter, and the message says so,
/// with the remedies §1.2.2 item 4 gives, which depend on whether it lists
/// `ENV_PARAMS` (`declares_env_params`).
#[allow(clippy::too_many_arguments)]
fn report_wrap_hooks(
    name: &str,
    defined: Option<Vec<(&'static str, bool)>>,
    document: &str,
    env_path: &[PathElement],
    declares_service: bool,
    declares_env_params: bool,
    task: Option<&str>,
    service: Option<&str>,
    errors: &mut ValidationErrors,
) {
    use crate::template::validate_v2023_09::wrap_actions::{join_hook_names, missing_wrap_hooks};
    let Some(defined) = defined else {
        return;
    };
    let actions_path = path_field(&path_field(env_path, "script"), "actions");
    let name = shortened_name(name);
    if let (Some(task), Some((required, missing))) = (task, missing_wrap_hooks(&defined, true)) {
        errors.add(
            &actions_path,
            format!(
                "the Sessions of {task} enter wrapping Environment '{name}', defined by \
                 {document}, which therefore must define {}; missing: {} \
                 (Template Schemas §4.3 WRAP_ACTIONS constraint 6).",
                join_hook_names(&required),
                missing.join(", ")
            ),
        );
    }
    if let (Some(who), Some((required, missing))) = (service, missing_wrap_hooks(&defined, false)) {
        let note = if declares_service {
            String::new()
        } else if declares_env_params {
            format!(
                " Its document, {document}, does not declare the SERVICE extension, so it \
                 cannot define the onWrapService* hooks: declare SERVICE and define them, or \
                 keep the Service's Sessions out of the Environment, either by making it \
                 ON_REQUEST, so that only the Steps that request it enter it, or by leaving or \
                 making it BY_DEFAULT and having the Service decline it with a disabled \
                 'environment:' dependency."
            )
        } else {
            format!(
                " Its document, {document}, does not declare the SERVICE extension, so it \
                 cannot define the onWrapService* hooks: declare SERVICE and define them, or \
                 declare ENV_PARAMS and EXPR and either make the Environment ON_REQUEST, so that \
                 only the Steps that request it enter it, or leave it BY_DEFAULT, so that the \
                 Service can decline it with a disabled 'environment:' dependency."
            )
        };
        errors.add(
            &actions_path,
            format!(
                "the Sessions of {who} enter wrapping Environment '{name}', defined by \
                 {document}, which therefore must define {}; missing: {} \
                 (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §1.2.2 item 4).{note}",
                join_hook_names(&required),
                missing.join(", ")
            ),
        );
    }
}

/// Attribute an error raised while evaluating one attached document to that
/// document: validation errors get `doc` prefixed to every path and report
/// for `Submission`; a `DecodeValidation` error, which here is a
/// host-requirement rule broken once its values resolve, in the form
/// `<path>: <message>` with the path relative to the document
/// (`host_requirements::Site::err`), gets `doc` prefixed to that path; and
/// format-string and expression errors get the document name prefixed to
/// their message.
pub(super) fn in_document(err: ModelError, doc: &[PathElement]) -> ModelError {
    match err {
        ModelError::ModelValidation(mut ve) => {
            for e in &mut ve.errors {
                let mut path = doc.to_vec();
                path.append(&mut e.path);
                e.path = path;
            }
            ModelError::ModelValidation(ve.with_model_name("Submission"))
        }
        ModelError::FormatStringError {
            message,
            input,
            start,
            end,
            source,
        } => ModelError::FormatStringError {
            message: format!("{}: {message}", path_to_string(doc)),
            input,
            start,
            end,
            source,
        },
        ModelError::Expression(e) => ModelError::Expression(openjd_expr::ExpressionError::new(
            format!("{}: {e}", path_to_string(doc)),
        )),
        ModelError::DecodeValidation(message) => {
            ModelError::DecodeValidation(format!("{} -> {message}", path_to_string(doc)))
        }
        other => other,
    }
}

/// Template Schemas §1.1 item 8 constraint 3 and §1.2 item 6 constraint 3: no two
/// Services of one document's `services` share a name. Template validation
/// rejects a repeat; a template edited after it was decoded can still have
/// one, and job creation and [`check_environment_templates`] then report
/// it, at the repeat's path and with template validation's message
/// ([`duplicate_service_name`](crate::template::validate_v2023_09::service::duplicate_service_name)),
/// whatever the repeat declares. Like a repeated `jobEnvironments` name
/// (`env_params::environments`), the Job Template's are filed with the
/// Environments' definitions (`Validation`, position 0) and an
/// attachment's with its other check failures (`Validation`, `1 + doc`). A
/// Service named like another document's is not a repeat: it is known by
/// (document, name) (§1.2.2 item 3). Such a template has no cap on its
/// lists, so the repeats are bounded per document's `services`, as
/// [`report_invalid_service_names`] bounds its errors (Q14): the first ten
/// are reported and the rest counted in one error at the list (`and 19989
/// more duplicate Service names.`). A repeated `externalServices` name
/// (§1.1 item 9) is reported the same way, with the Job Template's,
/// at `externalServices[i]` (`duplicate service requirement name: 'R'`,
/// `and N more duplicate requirement names.`).
///
/// [`check_environment_templates`]: super::check_environment_templates
pub(super) fn report_duplicate_service_names(
    sub: &super::Submission<'_>,
    staged: &mut StagedErrors,
) {
    let report = |services: &[crate::template::Service],
                  list_path: Vec<PathElement>,
                  errors: &mut ValidationErrors| {
        let mut repeats = crate::template::validate_v2023_09::service::CappedReports::default();
        for (k, repeat) in
            crate::template::validate_v2023_09::service::repeated_service_names(services)
                .into_iter()
                .enumerate()
        {
            if repeat {
                repeats.add(errors, &path_index(&list_path, k), || {
                    crate::template::validate_v2023_09::service::duplicate_service_name(
                        &services[k].name,
                    )
                });
            }
        }
        repeats.finish(errors, &list_path, "duplicate Service names");
    };
    report(
        sub.job_template.services(),
        path_field(&sub.job_path, "services"),
        staged.at(Stage::Validation, 0, 0),
    );
    // The Job Template's `externalServices` (§1.1 item 9), likewise.
    let requirements = sub.job_template.external_services();
    let list_path = path_field(&sub.job_path, "externalServices");
    let errors = staged.at(Stage::Validation, 0, 0);
    let mut repeats = crate::template::validate_v2023_09::service::CappedReports::default();
    for (i, repeat) in crate::template::validate_v2023_09::service::repeated_names(
        requirements.iter().map(|r| r.name.as_str()),
    )
    .into_iter()
    .enumerate()
    {
        if repeat {
            repeats.add(errors, &path_index(&list_path, i), || {
                crate::template::validate_v2023_09::service::duplicate_requirement_name(
                    &requirements[i].name,
                )
            });
        }
    }
    repeats.finish(errors, &list_path, "duplicate requirement names");
    for (doc, att) in sub.attached.iter().enumerate() {
        report(
            att.template.services(),
            path_field(&attached_path(doc, att), "services"),
            staged.at(Stage::Validation, NO_SINGLE_INDEX, 1 + doc),
        );
    }
}

/// Template Schemas §9.2, §9.3 item 1 and §9.8: each name of a Service, a
/// port or an `externalServices` entry is an `<Identifier>` within the
/// identifier length limit, and not `File`; (§9 item 6, §9.8) each
/// `ports` list of a Service or an entry has 1–10 entries and names no port
/// twice; (§9 item 7, §9.4 item 2) a Service's `TCP_CONNECT` health
/// check has a TCP port to probe, and its own `ports`, when given, has 1–10
/// entries, names no port twice and names only declared TCP ports; and
/// (§9.7 item 3) a Service defines `onHealthCheck` exactly when its health
/// check is `COMMAND`.
/// Template validation rejects a name or a list that breaks these;
/// a template edited after it was decoded can still have one, and job
/// creation and [`check_environment_templates`] then report it, at its
/// path and with template validation's message
/// ([`validate_service_identifier`], [`EMPTY_PORTS_MESSAGE`],
/// [`check_ports_length`], [`repeated_names`], [`duplicate_port_name`],
/// [`check_tcp_connect_has_tcp_port`], [`check_tcp_connect_ports`] and
/// [`check_on_health_check`]). Such a name can
/// make `Service.<name>.<port>.*` keys nest (a port `p.port` beside `p`, a
/// Service `File` beside its own `Service.File.*` files), and the check
/// tables are seeded so that a key that conflicts is dropped
/// ([`seed_unresolved_service_symbols`](crate::job::service_symbols::seed_unresolved_service_symbols)),
/// so this error is the one reported. Filed as
/// [`report_duplicate_service_names`] files a repeat: the Job Template's
/// with the Environments' definitions (`Validation`, position 0), each
/// attachment's with its other check failures (`Validation`, `1 + doc`),
/// in written order, under each document's own limits. Such a template
/// has no cap on its lists, so the errors are bounded per list, as
/// template validation bounds its errors of one kind in a `ports` list
/// (Q14): of a document's `services`, and of the `externalServices`, the
/// errors of the first ten entries with an invalid name are reported and
/// the rest counted in one error at that list (`and 5 more invalid Service
/// names.`, `invalid requirement names`), and so are those of the ports of
/// all of its entries together (`and 19990 more invalid port names.`), the
/// empty `ports` lists of its entries (`and 5 more empty ports lists.`),
/// the `ports` lists over ten entries (`and 5 more ports lists that are too
/// long.`),
/// the repeated port names of its entries (`and 19990 more duplicate
/// port names.`), and the Services whose health check's ports are in error
/// (`and 5 more Services with invalid health check ports.`; a Service's own
/// health-check errors are bounded as template validation bounds them), and
/// the Services whose `onHealthCheck` breaks §9.7 item 3 (`and 5 more
/// Services whose onHealthCheck does not match their health check.`).
///
/// [`check_environment_templates`]: super::check_environment_templates
/// [`validate_service_identifier`]: crate::template::validate_v2023_09::service::validate_service_identifier
/// [`EMPTY_PORTS_MESSAGE`]: crate::template::validate_v2023_09::service::EMPTY_PORTS_MESSAGE
/// [`repeated_names`]: crate::template::validate_v2023_09::service::repeated_names
/// [`duplicate_port_name`]: crate::template::validate_v2023_09::service::duplicate_port_name
/// [`check_tcp_connect_has_tcp_port`]: crate::template::validate_v2023_09::service::check_tcp_connect_has_tcp_port
/// [`check_tcp_connect_ports`]: crate::template::validate_v2023_09::service::check_tcp_connect_ports
/// [`check_ports_length`]: crate::template::validate_v2023_09::service::check_ports_length
/// [`check_on_health_check`]: crate::template::validate_v2023_09::service::check_on_health_check
pub(super) fn report_invalid_service_names(sub: &super::Submission<'_>, staged: &mut StagedErrors) {
    use crate::template::validate_v2023_09::service::{
        check_on_health_check, check_ports_length, check_tcp_connect_has_tcp_port,
        check_tcp_connect_ports, duplicate_port_name, repeated_names, validate_service_identifier,
        CappedReports, EMPTY_PORTS_MESSAGE,
    };
    use crate::template::validate_v2023_09::EffectiveLimits;
    /// The errors of `name`, of the entry at `entry_path`.
    fn name_errors(
        name: &str,
        entry_path: &[PathElement],
        limits: &EffectiveLimits,
    ) -> ValidationErrors {
        let mut found = ValidationErrors::default();
        validate_service_identifier(name, &path_field(entry_path, "name"), limits, &mut found);
        found
    }
    /// The counts of one list of Services or requirements, which every
    /// `ports` list of its entries shares.
    #[derive(Default)]
    struct PortCounts {
        invalid: CappedReports,
        empty: CappedReports,
        long: CappedReports,
        repeated: CappedReports,
    }
    impl PortCounts {
        /// `and N more ...` at `list_path` for each kind counted.
        fn finish(self, errors: &mut ValidationErrors, list_path: &[PathElement]) {
            self.invalid.finish(errors, list_path, "invalid port names");
            self.empty.finish(errors, list_path, "empty ports lists");
            self.long
                .finish(errors, list_path, "ports lists that are too long");
            self.repeated
                .finish(errors, list_path, "duplicate port names");
        }
    }
    /// The `ports` at `ports_path`, whose port names are `names`, in the
    /// order template validation reports them: the list if it is empty or
    /// too long, then each port's repeat and its name.
    fn report_ports<'n>(
        names: impl Iterator<Item = &'n str> + Clone,
        ports_path: Vec<PathElement>,
        limits: &EffectiveLimits,
        counts: &mut PortCounts,
        errors: &mut ValidationErrors,
    ) {
        if names.clone().next().is_none() {
            counts
                .empty
                .add(errors, &ports_path, || EMPTY_PORTS_MESSAGE.to_string());
        }
        let mut long = ValidationErrors::default();
        check_ports_length(names.clone().count(), &ports_path, &mut long);
        counts.long.add_entry(errors, long);
        for ((j, name), repeat) in names.clone().enumerate().zip(repeated_names(names)) {
            let port_path = path_index(&ports_path, j);
            if repeat {
                counts
                    .repeated
                    .add(errors, &port_path, || duplicate_port_name(name));
            }
            counts
                .invalid
                .add_entry(errors, name_errors(name, &port_path, limits));
        }
    }
    /// The errors of the ports the health check of `svc`, at `svc_path`,
    /// probes, as template validation reports them (§9 item 7, §9.4 item 2;
    /// each bounded within the Service, as there).
    fn health_check_port_errors(
        svc: &crate::template::Service,
        svc_path: &[PathElement],
    ) -> ValidationErrors {
        let mut found = ValidationErrors::default();
        check_tcp_connect_has_tcp_port(svc, svc_path, &mut found);
        if let Some(crate::template::ServiceHealthCheck::TcpConnect {
            ports: Some(probed),
            ..
        }) = &svc.health_check
        {
            let declared: Vec<(&str, crate::template::ServicePortProtocol)> = svc
                .ports
                .iter()
                .map(|p| (p.name.as_str(), p.protocol))
                .collect();
            check_tcp_connect_ports(
                probed,
                &declared,
                &path_field(&path_field(svc_path, "healthCheck"), "ports"),
                &mut found,
            );
        }
        found
    }
    let report = |services: &[crate::template::Service],
                  list_path: Vec<PathElement>,
                  limits: &EffectiveLimits,
                  errors: &mut ValidationErrors| {
        let mut invalid = CappedReports::default();
        let mut ports = PortCounts::default();
        let mut health = CappedReports::default();
        let mut actions = CappedReports::default();
        for (k, svc) in services.iter().enumerate() {
            let svc_path = path_index(&list_path, k);
            invalid.add_entry(errors, name_errors(&svc.name, &svc_path, limits));
            report_ports(
                svc.ports.iter().map(|p| p.name.as_str()),
                path_field(&svc_path, "ports"),
                limits,
                &mut ports,
                errors,
            );
            health.add_entry(errors, health_check_port_errors(svc, &svc_path));
            let mut found = ValidationErrors::default();
            check_on_health_check(svc, &svc_path, &mut found);
            actions.add_entry(errors, found);
        }
        invalid.finish(errors, &list_path, "invalid Service names");
        ports.finish(errors, &list_path);
        health.finish(
            errors,
            &list_path,
            "Services with invalid health check ports",
        );
        actions.finish(
            errors,
            &list_path,
            "Services whose onHealthCheck does not match their health check",
        );
    };
    let errors = staged.at(Stage::Validation, 0, 0);
    report(
        sub.job_template.services(),
        path_field(&sub.job_path, "services"),
        &sub.limits,
        errors,
    );
    let list_path = path_field(&sub.job_path, "externalServices");
    let mut invalid = CappedReports::default();
    let mut ports = PortCounts::default();
    for (i, req) in sub.job_template.external_services().iter().enumerate() {
        let req_path = path_index(&list_path, i);
        invalid.add_entry(errors, name_errors(&req.name, &req_path, &sub.limits));
        report_ports(
            req.ports.iter().map(|p| p.name.as_str()),
            path_field(&req_path, "ports"),
            &sub.limits,
            &mut ports,
            errors,
        );
    }
    invalid.finish(errors, &list_path, "invalid requirement names");
    ports.finish(errors, &list_path);
    for (doc, att) in sub.attached.iter().enumerate() {
        let limits = EffectiveLimits::from_context(&super::attachment_context(att, sub.ctx));
        report(
            att.template.services(),
            path_field(&attached_path(doc, att), "services"),
            &limits,
            staged.at(Stage::Validation, NO_SINGLE_INDEX, 1 + doc),
        );
    }
}

/// The port names `names` of a provider, as a requirement-matching
/// message lists them: each shortened ([`shortened_name`]), at most
/// [`MAX_LISTED_NAMES`](crate::template::validate_v2023_09::helpers::MAX_LISTED_NAMES)
/// of them and then a count
/// ([`capped_name_list`](crate::template::validate_v2023_09::helpers::capped_name_list)),
/// since the message is repeated for each missing port.
fn shortened_port_list<'n>(names: impl Iterator<Item = &'n str>, total: usize) -> String {
    use crate::template::validate_v2023_09::helpers::MAX_LISTED_NAMES;
    let shortened: Vec<String> = names.take(MAX_LISTED_NAMES).map(shortened_name).collect();
    capped_name_list(shortened.iter().map(String::as_str), total)
}

/// Template Schemas §4.6 constraint 3 (`ENV_DAEMON`): a daemon's `ports`
/// has 1 to 10 entries, each named by an `<Identifier>` within the
/// identifier length limit, no two by the same name. Template validation
/// rejects a list that breaks it; a template edited after it was decoded can
/// still have one, and job creation and [`check_environment_templates`] then
/// report it with template validation's findings and messages
/// ([`check_daemon_ports`]): an empty list, a list over 10 (by its count
/// alone), a repeated name, and a name that is no identifier. The check
/// tables add `Env.Port.<name>` only for a name that is an identifier
/// (`add_unresolved_daemon_ports`), so a name's error is the one the name
/// causes.
///
/// The Environments are the Job Template's `jobEnvironments`, then each
/// Step's `stepEnvironments`, filed with the Job Template's other
/// definitions (`Validation`, position 0), then each attached Environment
/// Template's, filed with that attachment's check failures (`Validation`,
/// `1 + doc`), in written order, under each document's own limits. As
/// [`report_invalid_service_names`] caps a list's port names, the lists of
/// one document share one cap: the findings of the first ten entries or
/// lists with one are reported, and the rest are counted in one error, `and
/// N more invalid daemon ports or port lists.`, at the Job Template (the
/// whole document, since its lists are in its `jobEnvironments` and in each
/// Step) or at an attachment's `environment`.
///
/// It also rechecks each daemon's health check, after that daemon's
/// `ports`, with pass 13's findings and messages and in its order: §4.6
/// constraint 2 (a `healthCheck` is given), §4 item 13 constraint 1 and
/// §4.6 constraint 4 with §9.4 items 2 to 6 (a TCP port to probe, the
/// check's own `ports`, each literal number a `<posinteger>`, a `STDOUT`
/// `failureThreshold` only beside `healthIntervalSeconds`:
/// [`daemon_health_check_errors`]), then constraint 4's
/// `onDaemonHealthCheck` exactly with a `COMMAND` check
/// ([`daemon_probe_action_errors`]). Each daemon's errors of each of the
/// two are one finding, and the daemons of one document share a cap of
/// ten for each, then `and N more daemons with invalid health checks.` and
/// `and N more daemons whose onDaemonHealthCheck does not match their
/// health check.` at the same place. So the errors stay bounded however
/// many Environments or ports an edited template has (Q14).
///
/// [`check_environment_templates`]: super::check_environment_templates
/// [`check_daemon_ports`]: crate::template::validate_v2023_09::env_daemon::check_daemon_ports
/// [`daemon_health_check_errors`]: crate::template::validate_v2023_09::env_daemon::daemon_health_check_errors
/// [`daemon_probe_action_errors`]: crate::template::validate_v2023_09::env_daemon::daemon_probe_action_errors
pub(super) fn report_invalid_daemon_port_names(
    sub: &super::Submission<'_>,
    staged: &mut StagedErrors,
) {
    use crate::template::validate_v2023_09::env_daemon::{
        check_daemon_ports, daemon_health_check_errors, daemon_probe_action_errors,
    };
    use crate::template::validate_v2023_09::service::CappedReports;
    use crate::template::validate_v2023_09::EffectiveLimits;
    /// The counts of one document, which all of its daemons share.
    #[derive(Default)]
    struct DaemonCounts {
        ports: CappedReports,
        health: CappedReports,
        probe: CappedReports,
    }
    impl DaemonCounts {
        /// `and N more ...` at `path` for each kind counted.
        fn finish(self, errors: &mut ValidationErrors, path: &[PathElement]) {
            self.ports
                .finish(errors, path, "invalid daemon ports or port lists");
            self.health
                .finish(errors, path, "daemons with invalid health checks");
            self.probe.finish(
                errors,
                path,
                "daemons whose onDaemonHealthCheck does not match their health check",
            );
        }
    }
    let report = |env: &crate::template::Environment,
                  env_path: &[PathElement],
                  limits: &EffectiveLimits,
                  counts: &mut DaemonCounts,
                  errors: &mut ValidationErrors| {
        if let Some(ports) = &env.ports {
            check_daemon_ports(
                ports,
                &path_field(env_path, "ports"),
                limits,
                &mut |found| {
                    counts.ports.add_entry(errors, found);
                },
            );
        }
        counts
            .health
            .add_entry(errors, daemon_health_check_errors(env, env_path));
        counts
            .probe
            .add_entry(errors, daemon_probe_action_errors(env, env_path));
    };
    let errors = staged.at(Stage::Validation, 0, 0);
    let mut counts = DaemonCounts::default();
    let job_envs_path = path_field(&sub.job_path, "jobEnvironments");
    for (k, env) in sub
        .job_template
        .job_environments
        .iter()
        .flatten()
        .enumerate()
    {
        report(
            env,
            &path_index(&job_envs_path, k),
            &sub.limits,
            &mut counts,
            errors,
        );
    }
    let steps_path = path_field(&sub.job_path, "steps");
    for (i, step) in sub.job_template.steps.iter().enumerate() {
        let step_envs_path = path_field(&path_index(&steps_path, i), "stepEnvironments");
        for (k, env) in step.step_environments.iter().flatten().enumerate() {
            report(
                env,
                &path_index(&step_envs_path, k),
                &sub.limits,
                &mut counts,
                errors,
            );
        }
    }
    counts.finish(errors, &sub.job_path);
    for (doc, att) in sub.attached.iter().enumerate() {
        let Some(env) = att.template.environment() else {
            continue;
        };
        let limits = EffectiveLimits::from_context(&super::attachment_context(att, sub.ctx));
        let env_path = path_field(&attached_path(doc, att), "environment");
        let errors = staged.at(Stage::Validation, NO_SINGLE_INDEX, 1 + doc);
        let mut counts = DaemonCounts::default();
        report(env, &env_path, &limits, &mut counts, errors);
        counts.finish(errors, &env_path);
    }
}

/// The RFC 0009 requirement matching against the combined Job (Template
/// Schemas §1.2.2 item 2): each entry of the Job Template's
/// `externalServices` matches exactly one attached Service with the same
/// `name` (none or two or more is an error naming the documents), and that
/// Service declares every listed port with the same `protocol`, reported
/// at `JobTemplate -> externalServices[i]`. `requirements` are the Job
/// Template's `externalServices`. A submission with no attachment has no
/// Service to match, so each entry is then an error. (Item 4, the wrapping
/// Environments a Service Session enters, needs every entity's Environments
/// and is checked by [`check_wrap_hooks`].)
///
/// A template edited after decoding has no cap on a requirement's `ports`,
/// so the missing and mismatched ports of each requirement are reported
/// ten times at most, and the rest counted in one error at the requirement
/// (`and N more ports the provider does not match.`).
///
/// Returns the requirement bindings, or one `ModelValidation` error holding
/// every violation, shaped as job creation's (for `Submission` with paths
/// starting `JobTemplate` when Environment Templates are attached, for
/// `JobTemplate` at its own paths, `job_path` empty, when none is). Service
/// names are otherwise not compared across documents (§1.2.2 item 3).
pub(crate) fn check_services(
    requirements: &[crate::template::ServiceRequirement],
    attached: &[AttachedEnvironmentTemplate<'_>],
    job_path: &[PathElement],
) -> Result<Vec<job::RequirementBinding>, ModelError> {
    let mut errors = ValidationErrors::default();
    let mut requirement_bindings = Vec::new();
    let requirements_path = path_field(job_path, "externalServices");
    // Each document's first Service of each name: a repeated name within
    // one document, which only an edited template has, is not a second
    // provider. It is reported as such ([`report_duplicate_service_names`])
    // unless this check fails, whose failure is reported alone. Built once,
    // so each requirement is one lookup per document.
    let by_name: Vec<HashMap<&str, &crate::template::Service>> = attached
        .iter()
        .map(|att| {
            let mut first = HashMap::new();
            for s in att.template.services() {
                first.entry(s.name.as_str()).or_insert(s);
            }
            first
        })
        .collect();
    // A template edited after decoding has no cap on its lists, so the
    // errors are bounded (Q14): those of each requirement as below, and of
    // the first ten requirements with any, then a count. A repeated
    // requirement name is not matched again: the first decides, and the
    // repeat is reported as such ([`report_duplicate_service_names`])
    // unless this check fails, whose failure is reported alone.
    let repeats = crate::template::validate_v2023_09::service::repeated_names(
        requirements.iter().map(|r| r.name.as_str()),
    );
    let mut matching = crate::template::validate_v2023_09::service::CappedReports::default();
    for ((i, req), repeat) in requirements.iter().enumerate().zip(repeats) {
        if repeat {
            continue;
        }
        let req_path = path_index(&requirements_path, i);
        let mut found = ValidationErrors::default();
        let candidates: Vec<(usize, &crate::template::Service)> = by_name
            .iter()
            .enumerate()
            .filter_map(|(doc, first)| first.get(req.name.as_str()).map(|s| (doc, *s)))
            .collect();
        match candidates.as_slice() {
            [] => {
                let where_ = if attached.is_empty() {
                    "no Environment Template is attached".to_string()
                } else {
                    format!(
                        "none of the attached Environment Templates ({}) defines a Service named \
                         '{}'",
                        (0..attached.len())
                            .map(|d| document_name(attached, Some(d)))
                            .collect::<Vec<_>>()
                            .join(", "),
                        shortened_name(&req.name)
                    )
                };
                found.add(
                    &req_path,
                    format!(
                        "required Service '{}' is not provided: {where_} (Template Schemas \
                         §1.2.2 item 2).",
                        shortened_name(&req.name)
                    ),
                );
            }
            [(doc, svc)] => {
                // The provider's first port of each name, looked up once per
                // requirement port. A template edited after decoding has no
                // cap on either list, so the errors are bounded per
                // requirement: ten, then a count (Q14).
                let mut provided: HashMap<&str, &crate::template::ServicePort> = HashMap::new();
                for p in &svc.ports {
                    provided.entry(p.name.as_str()).or_insert(p);
                }
                let ports_clause = if svc.ports.is_empty() {
                    "it declares no ports".to_string()
                } else {
                    format!(
                        "its ports: {}",
                        shortened_port_list(svc.port_names(), svc.ports.len())
                    )
                };
                let mut unmatched =
                    crate::template::validate_v2023_09::service::CappedReports::default();
                for port in &req.ports {
                    match provided.get(port.name.as_str()) {
                        None => unmatched.add(&mut found, &req_path, || {
                            format!(
                                "required Service '{}' is provided by {}, which is missing port \
                                 '{}'; {ports_clause} (Template Schemas §1.2.2 item 2).",
                                shortened_name(&req.name),
                                document_name(attached, Some(*doc)),
                                shortened_name(&port.name),
                            )
                        }),
                        Some(p) if p.protocol != port.protocol => {
                            unmatched.add(&mut found, &req_path, || {
                                format!(
                                    "required Service '{}' is provided by {}, whose port '{}' \
                                     has protocol {} but the requirement declares {} (Template \
                                     Schemas §1.2.2 item 2).",
                                    shortened_name(&req.name),
                                    document_name(attached, Some(*doc)),
                                    shortened_name(&port.name),
                                    p.protocol,
                                    port.protocol
                                )
                            })
                        }
                        Some(_) => {}
                    }
                }
                unmatched.finish(&mut found, &req_path, "ports the provider does not match");
                requirement_bindings.push(job::RequirementBinding {
                    requirement: req.name.clone(),
                    document: super::environment_templates::attached_document(
                        *doc,
                        &attached[*doc],
                    ),
                    service: svc.name.clone(),
                });
            }
            many => {
                let providers: Vec<String> = many
                    .iter()
                    .map(|(doc, _)| document_name(attached, Some(*doc)))
                    .collect();
                found.add(
                    &req_path,
                    format!(
                        "required Service '{}' is ambiguous: {} attached Environment Templates \
                         define a Service with that name ({}); a requirement must match exactly \
                         one (Template Schemas §1.2.2 item 2).",
                        shortened_name(&req.name),
                        many.len(),
                        providers.join(", ")
                    ),
                );
            }
        }
        matching.add_entry(&mut errors, found);
    }
    matching.finish(
        &mut errors,
        &requirements_path,
        "requirements that are not matched",
    );
    errors.into_result(if attached.is_empty() {
        "JobTemplate"
    } else {
        "Submission"
    })?;
    Ok(requirement_bindings)
}

/// The scopes of the Job Template's Services as they are known before the
/// Job is created ([`compute_service_scopes_with`] over what each
/// `enableIf` is known to be), for [`known_used`] and
/// [`known_unused_job_services`]; `None` when the Job Template's own
/// Services form a cycle.
///
/// [`compute_service_scopes_with`]: crate::template::service_scope::compute_service_scopes_with
pub(super) fn known_scopes(sub: &super::Submission<'_>) -> Option<crate::template::ServiceScopes> {
    let jt = sub.job_template;
    let all_known = crate::template::validate_v2023_09::format_strings::KnownEnableIfs::default();
    let known = sub.known.as_ref().map_or(&all_known, |k| &k.enable_ifs);
    crate::template::service_scope::compute_service_scopes_with(
        jt,
        &crate::template::Entrances::from_known_enable_ifs(jt, known),
    )
    .ok()
}

/// The indices into `states` of the Job Template's Services that no Step
/// can be in the scope of, whatever each `enableIf` and `exclusiveGroup`
/// decides (§9.1 rule 4, [`ComputedServiceScope::is_unused`]), in the Job
/// Template's order: those job creation reports unused
/// (`statuses::report_unused_services`) whenever it computes the scopes,
/// that is, when no Step or Service is stopped and there is no cycle
/// (`specs/model/job-creation.md` names the gap where a Job Parameter
/// decides either). A repeated name, which only an
/// edited template has, is reported as such instead
/// ([`report_duplicate_service_names`]), as at job creation. The Job
/// Template's Services are `states[n_steps..]`, in order.
///
/// [`ComputedServiceScope::is_unused`]: crate::template::ComputedServiceScope::is_unused
pub(super) fn known_unused_job_services(
    sub: &super::Submission<'_>,
    n_steps: usize,
    scopes: Option<&crate::template::ServiceScopes>,
) -> Vec<usize> {
    let Some(scopes) = scopes else {
        return Vec::new();
    };
    let services = sub.job_template.services();
    let repeated = crate::template::validate_v2023_09::service::repeated_service_names(services);
    services
        .iter()
        .zip(repeated)
        .enumerate()
        .filter(|(_, (svc, repeat))| {
            !repeat && scopes.get(&svc.name).is_some_and(|s| s.is_unused())
        })
        .map(|(k, _)| n_steps + k)
        .collect()
}

/// For each entity of `states`, whether it is an attached Service that
/// nothing can list: no requirement of the Job Template is bound to it
/// (`bindings`), and no Service of its document and not its document's
/// `environment` lists its name. Job creation never uses such a Service
/// (§1.2.2, §9.1), so it takes §7.4.1's steps 5–7 for it never, and
/// evaluates no Environment's own `enableIf` for it. A Service a lister
/// may reach is not marked, whether or not the lister is used, so this is a
/// lower bound of the attached Services job creation leaves unused.
pub(super) fn attached_services_nothing_lists(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    bindings: &[job::RequirementBinding],
) -> Vec<bool> {
    let listed: Vec<std::collections::HashSet<&str>> = sub
        .attached
        .iter()
        .map(|att| {
            let et = att.template;
            et.services()
                .iter()
                .flat_map(|svc| crate::template::listed_service_names(svc.dependencies.as_deref()))
                .chain(et.environment.iter().flat_map(|env| env.listed_services()))
                .collect()
        })
        .collect();
    let bound: std::collections::HashSet<(usize, &str)> = bindings
        .iter()
        .filter_map(|b| match &b.document {
            job::Document::EnvironmentTemplate { index, .. } => Some((*index, b.service.as_str())),
            _ => None,
        })
        .collect();
    states
        .iter()
        .map(|state| match state.requester {
            Requester::Service {
                template,
                attachment: Some(doc),
                ..
            } => {
                !listed[doc].contains(template.name.as_str())
                    && !bound.contains(&(doc, template.name.as_str()))
            }
            _ => false,
        })
        .collect()
}

/// Whether each entity of `states` is known to be used before the Job is
/// created (Template Schemas §9 item 5): every Step; a Job Template
/// Service whose scope is known not to be empty; and every Service that a
/// used entity reaches in the graph of the edges that are certain without
/// Job Parameter values ([`certain_graph`]), through its own `dependencies`
/// (a Job Template `service:` entry naming a requirement reaches the
/// attached Service the requirement is bound to) or through a Job
/// Environment its Sessions certainly enter (§9.1 rules 1–3). An attached
/// Service's Sessions are followed only once it is used (§1.2.2), as
/// `composition::analyze` does at job creation. While some Step or Service
/// is stopped, no attached Service is, as at job creation.
pub(super) fn known_used(
    states: &[EntityState<'_>],
    certain: &CertainGraph,
    scopes: Option<&crate::template::ServiceScopes>,
) -> Vec<bool> {
    let non_empty = |scope: &job::ServiceScope| !matches!(scope, job::ServiceScope::Steps { steps } if steps.is_empty());
    let mut used: Vec<bool> = states
        .iter()
        .map(|s| match s.requester {
            Requester::Step(_) => true,
            Requester::Service {
                attachment: None,
                template,
                ..
            } => scopes.is_some_and(|sc| non_empty(&sc.scope_of(&template.name))),
            Requester::Service { .. } => false,
        })
        .collect();
    // Job creation computes no scopes when a Step or Service is stopped,
    // and then uses no attached Service (`created_job`), so none is known
    // to be used here either.
    if states.iter().any(|s| s.stopped) {
        return used;
    }
    // §9.1 rules 2 and 3 from every used entity, following an entity's
    // edges only once it is used.
    let mut work: std::collections::VecDeque<usize> =
        (0..states.len()).filter(|t| used[*t]).collect();
    while let Some(t) = work.pop_front() {
        for edge in &certain.graph.edges[certain.node[t]] {
            let to = certain.order[edge.to];
            if !used[to] {
                used[to] = true;
                work.push_back(to);
            }
        }
    }
    used
}

/// The dependency graph of Template Schemas §3.2 constraint 12 over the
/// edges that are certain without Job Parameter values, for
/// `check_environment_templates`. The nodes are the Steps, then the
/// Services in the Job's order (the attached ones, then the Job
/// Template's), labeled and connected as `composition::analyze` does: each
/// entity's `step:` and `service:` entries, then, for each entity, an edge
/// to each Service listed by each Environment of the Job its Sessions
/// certainly enter. A `service:` entry of the Job Template that names no
/// Service of its own names the attached Service its requirement is bound
/// to (`bindings`). A state that `excluded` marks (an attached Service with a
/// check failure, which job creation leaves out of the Job) is a node with
/// no edge, and no entry names it, as `composition::analyze` has no node
/// for it. The same rules at job creation are
/// `composition::analyze`, and for one Job Template at template validation
/// [`compute_service_scopes_with`](crate::template::service_scope::compute_service_scopes_with);
/// `tests/integration/test_service_scope_agreement.rs` pins them together.
pub(super) struct CertainGraph {
    graph: crate::template::service_scope::DependencyGraph,
    /// The state of each node.
    order: Vec<usize>,
    /// The node of each state.
    node: Vec<usize>,
}

pub(super) fn certain_graph(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    bindings: &[job::RequirementBinding],
    excluded: &[bool],
) -> CertainGraph {
    use crate::template::service_scope::DependencyGraph;
    let n_steps = sub.job_template.steps.len();
    let order = job_order(n_steps, states);
    let mut node = vec![0; states.len()];
    for (i, t) in order.iter().enumerate() {
        node[*t] = i;
    }
    // The state with each (document, name), `None` for the Job Template.
    let mut by_name: HashMap<(Option<usize>, &str), usize> = HashMap::new();
    for (t, state) in states.iter().enumerate().skip(n_steps) {
        if excluded[t] {
            continue;
        }
        by_name
            .entry((state.requester.attachment(), state.requester.name()))
            .or_insert(t);
    }
    // The node a `service: <name>` written in document `doc` (`None` for
    // the Job Template) names.
    let resolve = |doc: Option<usize>, name: &str| -> Option<usize> {
        by_name
            .get(&(doc, name))
            .copied()
            .or_else(|| {
                let b = bindings.iter().find(|b| b.requirement == name)?;
                (doc.is_none()).then_some(())?;
                let d =
                    (0..sub.attached.len()).find(|d| sub.attachment_document(*d) == b.document)?;
                by_name.get(&(Some(d), b.service.as_str())).copied()
            })
            .map(|t| node[t])
    };
    let mut graph = DependencyGraph::default();
    let mut step_index: HashMap<&str, usize> = HashMap::new();
    for &t in &order {
        let state = &states[t];
        let i = match state.requester {
            Requester::Step(st) => graph.node(format!("Step {}", st.name)),
            Requester::Service {
                template,
                attachment,
                ..
            } => {
                let document = attachment.map(|d| sub.attachment_document(d).to_string());
                graph.service_node(&template.name, document.as_deref())
            }
        };
        if let Requester::Step(st) = state.requester {
            step_index.entry(st.name.as_str()).or_insert(i);
        }
    }
    let certain = |d: &&crate::template::StepDependency| d.literal_enabled() == Some(true);
    for &t in order.iter().filter(|t| !excluded[**t]) {
        let state = &states[t];
        let doc = state.requester.attachment();
        let i = node[t];
        for dep in state.requester.dependencies().iter().filter(certain) {
            let to = match (dep.step(), dep.service()) {
                (Some(name), _) if doc.is_none() => step_index.get(name).copied(),
                (_, Some(name)) => resolve(doc, name),
                _ => None,
            };
            if let Some(to) = to.filter(|to| *to != i) {
                graph.edge(i, to, None);
            }
        }
    }
    let env_lists: Vec<Vec<usize>> = sub
        .candidates
        .iter()
        .map(|c| {
            let mut out = Vec::new();
            for name in c.environment.listed_services() {
                if let Some(k) = resolve(c.attachment, name) {
                    if !out.contains(&k) {
                        out.push(k);
                    }
                }
            }
            out
        })
        .collect();
    let env_ids: Vec<_> = sub
        .candidates
        .iter()
        .map(|c| {
            let document = c.attachment.map(|_| c.document.to_string());
            graph.environment("Job Environment", &c.environment.name, document.as_deref())
        })
        .collect();
    for &t in order.iter().filter(|t| !excluded[**t]) {
        for (c, listed) in env_lists.iter().enumerate() {
            if !states[t].enters_job_environment(c) {
                continue;
            }
            for &k in listed {
                graph.edge(node[t], k, Some(env_ids[c]));
            }
        }
    }
    CertainGraph { graph, order, node }
}

impl CertainGraph {
    /// The graph without the edges of the Sessions of each attached Service
    /// that is not known to be used (`used`, [`known_used`]): one whose
    /// scope is empty has no Sessions (§1.2.2), so job creation does not
    /// count them either (`composition::analyze`); its own `dependencies`
    /// edges stay. [`certain_cycle`] and [`check_certain_placements`] both
    /// read this graph.
    pub(super) fn without_unused_sessions(
        mut self,
        states: &[EntityState<'_>],
        used: &[bool],
    ) -> Self {
        for (t, state) in states.iter().enumerate() {
            if state.requester.attachment().is_some() && !used[t] {
                self.graph.edges[self.node[t]].retain(|e| e.via_environment.is_none());
            }
        }
        self
    }
}

/// The first cycle of the combined dependency graph (Template Schemas §3.2
/// constraint 12) over the edges that are certain without Job Parameter
/// values (`certain`, [`certain_graph`], then
/// [`CertainGraph::without_unused_sessions`]), for
/// `check_environment_templates`. Returns the cycle with the attachment
/// every node of it is a Service of, when there is one.
pub(super) fn certain_cycle(
    states: &[EntityState<'_>],
    certain: &CertainGraph,
) -> Option<(crate::template::ServiceDependencyCycle, Option<usize>)> {
    let graph = &certain.graph;
    let cycle = graph.find_cycle()?;
    // The attachment every node of the cycle is a Service of, when there is
    // one: as in `composition::analyze`, the cycle is then that document's.
    let node_doc = |label: &String| -> Option<usize> {
        let i = graph.labels.iter().position(|l| l == label)?;
        states[certain.order[i]].requester.attachment()
    };
    let first = cycle.path.first().and_then(node_doc);
    let doc = first.filter(|d| cycle.path.iter().all(|l| node_doc(l) == Some(*d)));
    Some((cycle, doc))
}

/// Template Schemas §9.10 constraints 1 and 2 for
/// [`check_environment_templates`](super::environment_templates::check_environment_templates),
/// over the edges that are certain without Job Parameter values (`certain`,
/// [`certain_graph`], then [`CertainGraph::without_unused_sessions`], as
/// for [`certain_cycle`]): each Service known to be used (`used`) whose
/// placement is `ANY_HOST` and that certainly depends on a
/// `WITH_CONSUMERS` Service is reported with job creation's message, at
/// its path, under step 7; the Service it depends on need not be known to
/// be used, since [`known_used`] does not follow every edge. An attached
/// Service not known to be used is not checked, and its Sessions add no
/// edge. A Service of a document that does not list `COLOCATED_SERVICE` is
/// `ANY_HOST`.
pub(super) fn check_certain_placements(
    states: &[EntityState<'_>],
    used: &[bool],
    certain: &CertainGraph,
    staged: &mut StagedErrors,
) {
    use crate::template::service_scope::any_host_on_with_consumers;
    let (graph, order) = (&certain.graph, &certain.order);
    let placement_of = |i: usize| match states[order[i]].requester {
        Requester::Service { template, .. } => Some(template.placement()),
        Requester::Step(_) => None,
    };
    // Only the depending Service need be known to be used: a Service it
    // certainly depends on is used whenever it is.
    for (from, message) in any_host_on_with_consumers(graph, placement_of, |i| used[order[i]]) {
        let state = &states[order[from]];
        staged
            .at(Stage::Step7, state.index, NO_SINGLE_INDEX)
            .add(&state.path, message);
    }
}

/// Template Schemas §9.10 constraints 1 and 2 over a combined Job's
/// dependency `graph` (the `n_steps` Steps, then `services`, index for
/// index): each used Service (`used`, by index into `services`) whose
/// placement is `ANY_HOST` that
/// lists a `WITH_CONSUMERS` Service, or whose Sessions enter an
/// Environment that lists one, is an error at the depending Service's path
/// (`state_of`), filed under step 7 with the scopes. A Service of a
/// document that does not list `COLOCATED_SERVICE` is `ANY_HOST`
/// ([`job::Service::placement`]). An attached Service whose scope is empty
/// is not checked (§1.2.2): its `service` entries name only its own
/// document's Services, which that document's validation checked.
/// Template validation has rejected every edge it knew, so each error
/// here is one known only for the combined Job.
pub(super) fn check_placements<'s>(
    graph: &crate::template::service_scope::DependencyGraph,
    n_steps: usize,
    services: &[job::Service],
    used: impl Fn(usize) -> bool,
    state_of: impl Fn(usize) -> &'s EntityState<'s>,
    staged: &mut StagedErrors,
) {
    use crate::template::service_scope::any_host_on_with_consumers;
    let placement_of = |i: usize| {
        i.checked_sub(n_steps)
            .and_then(|k| services.get(k))
            .map(|svc| svc.placement)
    };
    // A Service a used one depends on is in its scope's reach, so only the
    // depending Service's use matters.
    let checked = |i: usize| i.checked_sub(n_steps).is_some_and(&used);
    for (from, message) in any_host_on_with_consumers(graph, placement_of, checked) {
        let state = state_of(from - n_steps);
        staged
            .at(Stage::Step7, state.index, NO_SINGLE_INDEX)
            .add(&state.path, message);
    }
}
