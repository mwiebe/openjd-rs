// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Attaching Environment Templates to a Job (`ENV_PARAMS`, Template
//! Schemas §3.2.1 "Resolving external Environments" and §3.2.2).
//!
//! A submission combines one Job Template with zero or more Environment
//! Templates that the scheduler attaches, in the scheduler's order. Job
//! creation resolves each Step's `environment:` entries against them by
//! name ([`Attachments`], §3.2.1), takes §7.4.1's steps for them as for
//! the Job Environments, and builds the combined Job ([`created_job`]).
//!
//! [`check_environment_templates`] runs the checks that need no Job
//! Parameter values, before any are known.
//!
//! With the `SERVICE` extension (RFC 0009, Template Schemas §1.2.2) an
//! Environment Template may define `services` as well as, or instead of,
//! an `environment`. They become the **external Services** of the Job
//! ([`AttachedServices`]), listed before the Job Template's own, each
//! stamped with its [`job::Document`], since Service names are per document
//! (§1.2.2 item 3). Each selects Environments among those of its own
//! document and of the Environment Templates attached before it, as a Step
//! does among the Job's ([`AttachedServiceChoices`], §1.2 item 6 constraint
//! 5). The checks that relate
//! documents only the scheduler sees together are made here: the
//! requirement matching of §1.2.2 item 2 ([`check_services`]), the Service
//! scopes and the dependency graph's cycles over the combined Job
//! (`composition`), and §4.3 WRAP_ACTIONS constraint 6 for the wrapping
//! Environments a Session enters (§1.2.2 item 4). An attachment that
//! defines only `services` contributes no Environment.

use std::collections::{HashMap, HashSet};

use openjd_expr::ExprValue;

use crate::error::{
    path_field, path_index, path_to_string, ModelError, PathElement, ValidationErrors,
};
use crate::job;
use crate::template::{EnvironmentTemplate, JobTemplate};
use crate::types::{ModelExtension, ValidationContext};

use super::env_params::{
    DeclaringEnvironment, EntityState, EnvironmentChoices, Requester, ResolvePolicy,
};
use super::host_requirements::JobObject;
use super::instantiate;
use super::staged::{Stage, StagedErrors, NO_SINGLE_INDEX};
use crate::job::{
    EnvironmentScope, EnvironmentStatus, StepEnvironmentStatus, StepEnvironmentStatuses,
    SupersedingEnvironment,
};
use crate::template::validate_v2023_09::env_params::{EntryNames, EntryTarget, RequesterKind};
use crate::template::validate_v2023_09::helpers::capped_name_list;
use crate::template::validate_v2023_09::wrap_actions::{
    report_service_wrap_layers, report_wrap_layers,
};
use crate::template::{EnvironmentActivation, KnownApplicability, KnownEntry};

/// One Environment Template attached to a submission, with an optional
/// label naming the document in messages.
///
/// Without a label the document is named `EnvironmentTemplate[i]`, its
/// 0-based attachment index. A label, typically the file path the template
/// was read from, replaces that name, so a message reads
/// `conda.yaml -> environment` instead of
/// `EnvironmentTemplate[0] -> environment`.
#[derive(Debug, Clone, Copy)]
pub struct AttachedEnvironmentTemplate<'a> {
    /// The decoded, validated template.
    pub template: &'a EnvironmentTemplate,
    /// How to name this document in messages; `None` for the positional
    /// default.
    pub label: Option<&'a str>,
}

impl<'a> AttachedEnvironmentTemplate<'a> {
    /// Attach `template` with the positional default name.
    #[must_use]
    pub fn new(template: &'a EnvironmentTemplate) -> Self {
        Self {
            template,
            label: None,
        }
    }

    /// Name this document `label` in messages.
    #[must_use]
    pub fn with_label(mut self, label: &'a str) -> Self {
        self.label = Some(label);
        self
    }
}

impl<'a> From<&'a EnvironmentTemplate> for AttachedEnvironmentTemplate<'a> {
    fn from(template: &'a EnvironmentTemplate) -> Self {
        Self::new(template)
    }
}

/// A condition a submission should be warned about but that does not
/// reject it (§3.2.1 item 4; RFC "External Environments are named
/// implicitly").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmissionWarning {
    /// Where the condition is: relative to the Job Template when no
    /// Environment Template is attached, and otherwise starting with the
    /// document (`JobTemplate`, `EnvironmentTemplate[i]`, or the
    /// attachment's label).
    pub path: Vec<PathElement>,
    /// What the condition is.
    pub message: String,
}

/// `path: message`, as the error paths are written.
impl std::fmt::Display for SubmissionWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", path_to_string(&self.path), self.message)
    }
}

/// The documents of a submission, for naming them in paths.
pub(super) struct Documents<'a> {
    pub(super) attached: &'a [AttachedEnvironmentTemplate<'a>],
}

impl Documents<'_> {
    /// The path prefix naming document `doc` (`JobTemplate` for the Job
    /// Template, else the attachment's label or `EnvironmentTemplate[i]`).
    pub(super) fn path(&self, doc: Option<usize>) -> Vec<PathElement> {
        match doc {
            None => vec![PathElement::Field("JobTemplate".to_string())],
            Some(i) => match self.attached[i].label {
                Some(label) => vec![PathElement::Field(label.to_string())],
                None => vec![
                    PathElement::Field("EnvironmentTemplate".to_string()),
                    PathElement::Index(i),
                ],
            },
        }
    }

    /// How to refer to document `doc` in prose.
    pub(super) fn name(&self, doc: Option<usize>) -> String {
        match doc {
            None => "the Job Template".to_string(),
            Some(_) => path_to_string(&self.path(doc)),
        }
    }
}

/// The attached Environment Templates of a submission, set up for
/// resolving entries against them. Shared by job creation and
/// [`check_environment_templates`], so both report the same conditions
/// with the same messages.
pub(crate) struct Attachments<'a> {
    /// Each attachment's name in messages, for the lists of attachments,
    /// which are capped like every list in these messages, since labels
    /// are caller-supplied and may be long.
    doc_names: Vec<String>,
    /// The name of the document of each attached Environment, index for
    /// index with [`declaring`](Self::declaring): an attachment that defines
    /// only `services` (RFC 0009) has none.
    env_doc_names: Vec<String>,
    pub(crate) declaring: Vec<DeclaringEnvironment<'a>>,
    /// The names an entry can refer to: the attachments', then the Job
    /// Environments'.
    names: EntryNames<'a>,
    /// Attachments no enabled entry can reach: named like a Job
    /// Environment (§3.2.1 item 4), which no entry reaches, or like another
    /// attachment (item 3), which only a disabled entry reaches, to decline
    /// it. The missing parameters of one with `activation: ALWAYS` or
    /// `BY_DEFAULT` are reported once, at the attachment, not per Step; one
    /// with `ON_REQUEST` is never entered.
    unreachable: HashSet<usize>,
    /// The attachment-level errors for an unreachable attachment with
    /// `activation: ALWAYS` or `BY_DEFAULT` and parameters without a
    /// `default`, by attachment, path, and message. No enabled entry can
    /// supply its parameters, so it applies to every Step that does not
    /// decline it, whatever its own `enableIf` or `exclusiveGroup` (§3.2
    /// constraint 7), and [`report_unreachable`](Self::report_unreachable)
    /// reports each one that applies to some Step that is not stopped.
    unreachable_required: Vec<(usize, Vec<PathElement>, String)>,
}

impl<'a> Attachments<'a> {
    /// Index `attached`, reporting the attachment-level conditions: an
    /// attachment named like a Job Environment (a warning when the Job
    /// Template lists `ENV_PARAMS`, `job_lists_env_params`, since only
    /// then could an entry have named it; and an error when it has
    /// parameters without a `default`), an earlier attachment named like
    /// the `environment` of an Environment Template that has `services` (a
    /// warning, since no entry of those Services can reach it, §1.2 item 6
    /// constraint 5), an ambiguous name with such
    /// parameters that is not also a Job Environment's name, and every
    /// literal `default` that fails its checks (§4.5 item 2).
    pub(crate) fn new(
        sub: &'a super::Submission<'a>,
        errors: &mut ValidationErrors,
        warnings: &mut Vec<SubmissionWarning>,
    ) -> Self {
        let attached = sub.attached;
        let candidates = &sub.candidates;
        let job_lists_env_params = sub.lists_env_params;
        let default_symtab = &sub.default_symtab;
        let docs = Documents { attached };
        let doc_names: Vec<String> = (0..attached.len())
            .map(|d| path_to_string(&docs.path(Some(d))))
            .collect();
        let mut declaring = Vec::with_capacity(sub.attached_envs);
        let (own, job) = candidates.split_at(sub.attached_envs);
        let env_doc_names: Vec<String> = own
            .iter()
            .map(|c| doc_names[c.attachment.unwrap_or_default()].clone())
            .collect();
        // Who the messages below name: the Steps, and the Services too when
        // the Job Template lists `SERVICE` (one without it has none).
        let (entities, every) = if sub
            .job_template
            .profile()
            .has_extension(ModelExtension::Service)
        {
            ("Step or Service", "every Step and Service")
        } else {
            ("Step", "every Step")
        };
        let names = EntryNames::new(
            own.iter().map(|c| c.environment.name.as_str()),
            job.iter().map(|c| c.environment.name.as_str()),
        );
        let mut unreachable: HashSet<usize> = HashSet::new();
        let mut unreachable_required = Vec::new();
        for (doc, c) in own.iter().enumerate() {
            let att = &attached[c.attachment.unwrap_or_default()];
            let env = c.environment;
            // §4 item 4: an Environment from a document that does not list
            // `ENV_PARAMS` behaves as `ALWAYS`.
            let pre_extension = !att
                .template
                .profile()
                .has_extension(ModelExtension::EnvParams);
            let env_path = &c.path;
            // No enabled entry can reach the attachment when its name is a
            // Job Environment's (§3.2.1 item 4) or another attachment's
            // (item 3; a disabled entry can only decline a `BY_DEFAULT`
            // one). An entry naming a Job Environment's name is not
            // resolved against the attachments, so item 3 does not apply
            // to attachments with that name: item 4's error is their only
            // one.
            if let Some(why) = Unreachable::of(&names, &env.name) {
                // One with parameters without a `default` rejects the
                // submission where it applies to a Step. Say so here, once,
                // at the attachment, rather than once per Step with "must
                // supply" advice no entry can follow. (A warning is dropped
                // when the submission is rejected.) With `activation:
                // ON_REQUEST` no Session enters it, since no entry can
                // request it.
                let required = required_names(env);
                if !required.is_empty()
                    && env.applies(!pre_extension, KnownEntry::Absent)
                        == KnownApplicability::Applies
                {
                    unreachable_required.push((
                        doc,
                        path_field(env_path, "envParameterDefinitions"),
                        unreachable_message(
                            env,
                            &why,
                            &Unreached::Job { entities, every },
                            &required,
                            &env_doc_names,
                        ),
                    ));
                }
                // Without ENV_PARAMS in the Job Template there are no
                // entries to reach any attachment, and such a submission
                // gets no warning it did not get before the extension (RFC
                // Backward compatibility).
                if matches!(why, Unreachable::Hidden) && job_lists_env_params {
                    warnings.push(hidden_warning(&env.name, env_path, None));
                }
                unreachable.insert(doc);
            }
            declaring.push(DeclaringEnvironment::new(
                c.document.clone(),
                env,
                env_path,
                pre_extension,
            ));
        }
        // Item 4's warning for the Services of each Environment Template
        // that has some, whose entries resolve with its own `environment`
        // in the place of the Job Environments (§1.2 item 6 constraint 5):
        // an earlier attachment's Environment of that name is hidden from
        // them. A document with `services` lists `SERVICE`, so `ENV_PARAMS`
        // too (`service::check_prerequisites`), and its Services' entries
        // can name an Environment.
        for (d, att) in attached.iter().enumerate() {
            if att.template.services().is_empty() {
                continue;
            }
            let service_names = ServiceEntryNames::of(sub, d);
            for &(name, c) in &service_names.earlier {
                if matches!(
                    Unreachable::of(&service_names.names, name),
                    Some(Unreachable::Hidden)
                ) {
                    warnings.push(hidden_warning(
                        name,
                        &candidates[c].path,
                        Some(&doc_names[d]),
                    ));
                }
            }
        }
        for (de, c) in declaring.iter().zip(own) {
            de.check_literal_defaults(default_symtab, ResolvePolicy::new(&c.ctx), errors);
        }
        Self {
            doc_names,
            env_doc_names,
            declaring,
            names,
            unreachable,
            unreachable_required,
        }
    }

    /// Report the attachment-level error of each unreachable attachment
    /// with `activation: ALWAYS` or `BY_DEFAULT` and parameters without a
    /// `default` (see
    /// [`unreachable_required`](Self::unreachable_required)) for which
    /// `applies(doc)` holds: it applies to some Step that is not stopped
    /// (§3.2 constraint 7). Each goes to `add` with the attachment's index,
    /// its path and its message.
    pub(crate) fn report_unreachable(
        &self,
        mut add: impl FnMut(usize, &[PathElement], String),
        applies: impl Fn(usize) -> bool,
    ) {
        for (doc, path, message) in &self.unreachable_required {
            if applies(*doc) {
                add(*doc, path, message.clone());
            }
        }
    }

    /// What an entry naming `environment` refers to (§3.2.1).
    pub(crate) fn resolve(&self, environment: &str) -> EntryTarget {
        self.names.resolve(environment)
    }

    /// Report what an enabled entry naming `environment` resolved to
    /// (`target`, §3.2.1 items 1–3): an error into `errors` for a missing
    /// required Environment or an ambiguous name, and a warning into
    /// `warnings` for a missing optional one. `env_path` is the entry's
    /// `environment` key; `kind` is the kind of entity the entry belongs to,
    /// for the advice.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn report_entry(
        &self,
        kind: RequesterKind,
        target: &EntryTarget,
        environment: &str,
        required: bool,
        env_path: Vec<PathElement>,
        errors: &mut ValidationErrors,
        warnings: &mut Vec<SubmissionWarning>,
    ) {
        match target {
            EntryTarget::Absent => {
                let attached_list = if self.doc_names.is_empty() {
                    "no Environment Template is attached".to_string()
                } else {
                    format!(
                        "none of the attached Environment Templates ({}) defines it",
                        capped_name_list(
                            self.doc_names.iter().map(String::as_str),
                            self.doc_names.len()
                        )
                    )
                };
                if required {
                    errors.add(
                        &env_path,
                        format!(
                            "names Environment '{environment}', which is not a jobEnvironments \
                             entry of the Job Template, and {attached_list}. The entry is \
                             required; set 'required: false' if the {} can run without the \
                             Environment (Template Schemas §3.2.1 item 2).",
                            kind.noun()
                        ),
                    );
                } else {
                    warnings.push(SubmissionWarning {
                        path: env_path,
                        message: format!(
                            "names Environment '{environment}', which is not a jobEnvironments \
                             entry of the Job Template, and {attached_list}. The entry has \
                             'required: false', so it has no effect."
                        ),
                    });
                }
            }
            EntryTarget::Ambiguous(many) => {
                self.report_ambiguous(environment, many, &env_path, errors);
            }
            EntryTarget::JobEnvironment(_) | EntryTarget::Attached(_) => {}
        }
    }

    /// §3.2.1 item 3: the error for an enabled entry, whose `environment`
    /// key is at `env_path`, naming `environment`, which the attached
    /// Environments `many` define.
    fn report_ambiguous(
        &self,
        environment: &str,
        many: &[usize],
        env_path: &[PathElement],
        errors: &mut ValidationErrors,
    ) {
        errors.add(
            env_path,
            format!(
                "names Environment '{environment}', which {} attached Environment Templates \
                 define ({}); an entry must match exactly one (Template Schemas §3.2.1 item 3).",
                many.len(),
                capped_name_list(
                    many.iter().map(|d| self.env_doc_names[*d].as_str()),
                    many.len()
                )
            ),
        );
    }

    /// Sort the parameters without a `default` of attachment `doc` that a
    /// Step does not supply (`names`): nothing to do when there are none
    /// or the attachment is unreachable (reported once, at the
    /// attachment); an error at `step_path` when the Step has a
    /// `stepEnvironments` entry of the same name (§3.2.1 item 5), since no
    /// entry of the Step can reach it, so it applies to the Step only
    /// because its `activation` is `ALWAYS` or `BY_DEFAULT`, whatever its
    /// `enableIf` or group (§3.2 constraint 7); otherwise pushed to
    /// `missing` for the Step's constraint 7 error about its attached
    /// Environments.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn report_or_collect_missing_parameters<'n>(
        &self,
        doc: usize,
        names: Vec<&'n str>,
        step_env_names: &HashSet<&str>,
        step_path: &[PathElement],
        missing: &mut Vec<(String, Vec<&'n str>)>,
        errors: &mut ValidationErrors,
    ) {
        let de = &self.declaring[doc];
        if names.is_empty() || self.unreachable.contains(&doc) {
            return;
        }
        if step_env_names.contains(de.name) {
            errors.add(
                step_path,
                format!(
                    "cannot supply the parameters without a default of Environment {}: {}. It \
                     has the same name as a stepEnvironments entry of this Step, so no \
                     'environment:' dependency of this Step can reach it (Template Schemas \
                     §3.2.1 item 5), and its activation is {}, so it applies to this Step (§3.2 \
                     constraint 7).",
                    de.label,
                    capped_name_list(names.iter().copied(), names.len()),
                    de.activation.as_str()
                ),
            );
        } else {
            missing.push((de.label.clone(), names));
        }
    }
}

/// The names of `env`'s parameters without a `default`.
fn required_names(env: &crate::template::Environment) -> Vec<&str> {
    env.env_parameter_definitions
        .iter()
        .flatten()
        .filter(|d| d.default.is_none())
        .map(|d| d.name())
        .collect()
}

/// Why no enabled `environment:` entry can reach an attached Environment
/// (Template Schemas §3.2.1 items 3 and 4).
enum Unreachable {
    /// An entry with its name refers to another Environment, which names
    /// resolve to first: a Job Environment (item 4), or, for an
    /// Environment Template's Service, its own document's `environment`,
    /// which stands in for one (§1.2 item 6 constraint 5).
    Hidden,
    /// Two or more attached Environments have its name, these (item 3).
    /// Only a disabled entry refers to them, to decline each `BY_DEFAULT`
    /// one.
    Ambiguous(Vec<usize>),
}

impl Unreachable {
    /// Why no enabled entry resolved against `names` reaches an attached
    /// Environment named `name`, one of the attached ones of `names` (not
    /// one that stands in for a Job Environment); `None` when one does.
    fn of(names: &EntryNames<'_>, name: &str) -> Option<Self> {
        match names.resolve(name) {
            EntryTarget::JobEnvironment(_) => Some(Self::Hidden),
            EntryTarget::Ambiguous(many) => Some(Self::Ambiguous(many)),
            EntryTarget::Attached(_) | EntryTarget::Absent => None,
        }
    }
}

/// Whose entries cannot reach an [`Unreachable`] attachment, for its
/// message.
enum Unreached<'s> {
    /// The Job Template's: `entities` names its kinds of entity (`Step`,
    /// or `Step or Service` when it lists `SERVICE`) and `every` all of
    /// them.
    Job { entities: &'s str, every: &'s str },
    /// An Environment Template's Service, `label` (`Service 'S'
    /// (<document>)`), whose own document is named `document`.
    Service { label: &'s str, document: &'s str },
}

/// What hides an [`Unreachable::Hidden`] attachment, for its messages: a
/// `jobEnvironments` entry of the Job Template, or, for the Services of an
/// Environment Template named `document`, that document's `environment`
/// (§1.2 item 6 constraint 5).
fn hidden_by(document: Option<&str>) -> String {
    match document {
        None => "has the same name as a jobEnvironments entry of the Job Template".to_string(),
        Some(document) => format!("has the same name as the environment of {document}"),
    }
}

/// Template Schemas §3.2.1 item 4's warning for the attached Environment
/// `name`, whose `environment` key is at `env_path`, which no entry of the
/// Job Template can reach (`document` `None`), or no entry of a Service of
/// the Environment Template named `document` (§1.2 item 6 constraint 5).
fn hidden_warning(
    name: &str,
    env_path: &[PathElement],
    document: Option<&str>,
) -> SubmissionWarning {
    let (whose, cite) = match document {
        None => ("the Job Template".to_string(), ""),
        Some(document) => (
            format!("a Service of {document}"),
            ", §1.2 item 6 constraint 5",
        ),
    };
    SubmissionWarning {
        path: path_field(env_path, "name"),
        message: format!(
            "Environment '{name}' {}, so no 'environment:' dependency of {whose} can reach it \
             (Template Schemas §3.2.1 item 4{cite}).",
            hidden_by(document)
        ),
    }
}

/// The error for the attached Environment `env`, which no enabled entry
/// of `who` can reach (`why`), so that its parameters without a `default`,
/// `required`, cannot be supplied, though it applies by its `activation`
/// whatever its `enableIf` or `exclusiveGroup` (§3.2 constraint 7).
/// `env_doc_names` names the document of each attached Environment.
/// Shared by the Job's attachments ([`Attachments::new`]) and each
/// Environment Template's Service's ([`AttachedServiceChoices`]).
fn unreachable_message(
    env: &crate::template::Environment,
    why: &Unreachable,
    who: &Unreached<'_>,
    required: &[&str],
    env_doc_names: &[String],
) -> String {
    let (hidden, enabled, item) = match (why, who) {
        (Unreachable::Hidden, Unreached::Job { .. }) => (hidden_by(None), "", "item 4"),
        (Unreachable::Hidden, Unreached::Service { document, .. }) => {
            (hidden_by(Some(document)), "", "item 4")
        }
        (Unreachable::Ambiguous(many), _) => (
            format!(
                "is defined by {} attached Environment Templates ({})",
                many.len(),
                capped_name_list(many.iter().map(|d| env_doc_names[*d].as_str()), many.len())
            ),
            "enabled ",
            "item 3",
        ),
    };
    let (of, cite, supply) = match who {
        Unreached::Job { entities, .. } => (String::new(), "", format!("no {entities} can supply")),
        Unreached::Service { label, .. } => (
            format!(" of {label}"),
            ", §1.2 item 6 constraint 5",
            "the Service cannot supply".to_string(),
        ),
    };
    let grouped = env.enable_if.is_some() || env.effective_exclusive_group().is_some();
    let declinable = matches!(why, Unreachable::Ambiguous(_));
    // A disabled entry can decline an ambiguous `BY_DEFAULT` one, and this
    // error is reported only where some entity does not.
    let applies = match (env.activation(), who) {
        (EnvironmentActivation::ByDefault, Unreached::Job { entities, every }) => {
            match (declinable, grouped) {
                (false, true) => format!(
                    "Its activation is BY_DEFAULT, so it applies to {every} whatever its \
                     enableIf and exclusiveGroup (§3.2 constraint 7)"
                ),
                (false, false) => "Its activation is BY_DEFAULT, so every Session enters it".into(),
                (true, true) => format!(
                    "Its activation is BY_DEFAULT, so it applies to {every} that does not \
                     decline it with a disabled entry, whatever its enableIf and \
                     exclusiveGroup (§3.2 constraint 7), and at least one {entities} does not \
                     decline it"
                ),
                (true, false) => format!(
                    "Its activation is BY_DEFAULT, so it applies to {every} that does not \
                     decline it with a disabled entry, and at least one {entities} does not \
                     decline it"
                ),
            }
        }
        (EnvironmentActivation::ByDefault, Unreached::Service { .. }) => {
            let declined = if declinable {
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
        // An `ON_REQUEST` attachment has no such error, since no entry can
        // request it.
        (
            EnvironmentActivation::Always | EnvironmentActivation::OnRequest,
            Unreached::Job { .. },
        ) => "Its activation is ALWAYS, so every Session enters it".to_string(),
        (
            EnvironmentActivation::Always | EnvironmentActivation::OnRequest,
            Unreached::Service { .. },
        ) => "Its activation is ALWAYS, so the Service's Sessions enter it".to_string(),
    };
    format!(
        "Environment '{}' {hidden}, so no {enabled}'environment:' dependency{of} can reach it \
         (Template Schemas §3.2.1 {item}{cite}), and it has parameters without a default that \
         {supply}: {}. {applies}, and the submission is rejected (§3.2.1).",
        env.name,
        capped_name_list(required.iter().copied(), required.len()),
    )
}

/// The constraint 7 reason for attached Environments, which completes
/// [`missing_parameters_message`](crate::template::validate_v2023_09::env_params::missing_parameters_message).
const EVERY_ATTACHED_ENVIRONMENT: &str =
    "every attached Environment with activation ALWAYS, each one with \
     activation BY_DEFAULT that the Step does not decline, and each one \
     with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1";

/// [`EVERY_ATTACHED_ENVIRONMENT`] for a Job Template's Service (RFC 0009).
const SERVICE_EVERY_ATTACHED: &str =
    "every attached Environment with activation ALWAYS, each one with activation BY_DEFAULT that \
     the Service does not decline, and each one with activation ON_REQUEST that the Service \
     requests; Template Schemas §3.2.1 and §3.2, the paragraph before constraint 10";

/// The constraint 7 reason for attached Environments for an entity of
/// `kind`.
pub(crate) fn every_attached_environment(kind: RequesterKind) -> &'static str {
    match kind {
        RequesterKind::Step => EVERY_ATTACHED_ENVIRONMENT,
        RequesterKind::Service => SERVICE_EVERY_ATTACHED,
    }
}

/// The constraint 7 reason for an Environment Template's Service (RFC
/// 0009), which completes
/// [`missing_parameters_message`](crate::template::validate_v2023_09::env_params::missing_parameters_message).
const EVERY_ENVIRONMENT_OF_EXTERNAL_SERVICE: &str =
    "every Environment of its own document and of the Environment Templates attached before it \
     with activation ALWAYS, each one with activation BY_DEFAULT that the Service does not \
     decline, and each one with activation ON_REQUEST that the Service requests; Template \
     Schemas §3.2 constraint 7, §1.2 item 6 constraint 5";

/// The names the `environment:` entries of a Service of one Environment
/// Template resolve against (RFC 0009, §1.2 item 6 constraint 5): its own
/// document's `environment`, in the place of the Job Environments, and
/// the Environments of the Environment Templates attached before it, in
/// the place of the attached ones.
struct ServiceEntryNames<'a> {
    names: EntryNames<'a>,
    /// The name of the document's own `environment`, if it has one.
    own: Option<&'a str>,
    /// Each earlier attachment's Environment's name, with its index in
    /// [`Submission::candidates`](super::Submission::candidates).
    earlier: Vec<(&'a str, usize)>,
}

impl<'a> ServiceEntryNames<'a> {
    /// The names for the Services of attachment `doc` of `sub`.
    fn of(sub: &super::Submission<'a>, doc: usize) -> Self {
        let mut own = None;
        let mut own_names = Vec::new();
        let mut earlier = Vec::new();
        for (c, cand) in sub.candidates[..sub.attached_envs].iter().enumerate() {
            let name = cand.environment.name.as_str();
            match cand.attachment {
                Some(d) if d < doc => earlier.push((name, c)),
                Some(d) if d == doc => {
                    own = Some(name);
                    own_names.push((name, c));
                }
                _ => {}
            }
        }
        Self {
            names: EntryNames::indexed(earlier.iter().copied(), own_names),
            own,
            earlier,
        }
    }
}

/// The Environments an Environment Template's Service chooses among (RFC
/// 0009, Template Schemas §4 item 8, §1.2 item 6 constraint 5): those of its
/// own document and of the Environment Templates attached before it,
/// whatever their names, with no exception for one that lists it. Its
/// entries follow a Step's rules ([`EnvironmentChoices`]), with its own
/// document's `environment` in the place of the Job Environments: an
/// entry's name resolves to that one if it has the name, and otherwise
/// among the earlier attachments' Environments, where one whose name two
/// or more define refers to each of them and none has no effect. An enabled
/// entry that does not name its own document's `environment` must give
/// `required: false`
/// ([`other_document_request_message`](crate::template::validate_v2023_09::service::other_document_request_message)).
/// An earlier attachment's Environment that no enabled entry reaches, one
/// its own document's `environment` hides or one of an ambiguous name, gets
/// the error a Job's unreachable attachment gets ([`unreachable_message`])
/// where it applies to the Service and has parameters without a `default`.
///
/// Each Service decides with Environments of its own
/// ([`DeclaringEnvironment`]s set up for it), so that an `enableIf` or
/// `default` failure is reported only with the Service it belongs to
/// ([`report_enable_if_errors`](Self::report_enable_if_errors)).
pub(crate) struct AttachedServiceChoices<'e, 'a> {
    /// The Job's attachments, which name the documents in messages.
    job: &'e Attachments<'a>,
    /// How many Environments the Job has.
    len: usize,
    /// How many of them are attached.
    attached: usize,
    /// The names of the Environment Templates attached before the
    /// Service's own.
    earlier: Vec<&'e str>,
    /// The name of the Service's own document's `environment`, if it has
    /// one.
    own: Option<&'a str>,
    names: EntryNames<'a>,
    /// Per Environment of the Job, the Service's own set-up of it, for
    /// those it chooses among.
    declaring: Vec<Option<DeclaringEnvironment<'a>>>,
    /// How messages name the Service: `Service 'S' (<document>)`.
    label: String,
    /// The name of the Service's own document.
    document: &'e str,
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
        job: &'e Attachments<'a>,
        doc: usize,
        label: &str,
    ) -> Self {
        let mut declaring: Vec<Option<DeclaringEnvironment<'a>>> =
            (0..sub.candidates.len()).map(|_| None).collect();
        for (c, cand) in sub.candidates[..sub.attached_envs].iter().enumerate() {
            let Some(d) = cand.attachment.filter(|d| *d <= doc) else {
                continue;
            };
            let pre_extension = !sub.attached[d]
                .template
                .profile()
                .has_extension(ModelExtension::EnvParams);
            let de = DeclaringEnvironment::new(
                cand.document.clone(),
                cand.environment,
                &cand.path,
                pre_extension,
            );
            // The literal `default`s were checked for the Job's own
            // Environments (§4.5 item 2); marking them reported here keeps a
            // failed one from being reported again for this Service.
            de.check_literal_defaults(
                &sub.default_symtab,
                ResolvePolicy::new(&cand.ctx),
                &mut ValidationErrors::default(),
            );
            declaring[c] = Some(de);
        }
        let ServiceEntryNames {
            names,
            own,
            earlier,
        } = ServiceEntryNames::of(sub, doc);
        let mut unreachable: Vec<Option<(Unreachable, Vec<PathElement>)>> =
            (0..sub.candidates.len()).map(|_| None).collect();
        for (name, c) in earlier {
            unreachable[c] =
                Unreachable::of(&names, name).map(|why| (why, sub.candidates[c].path.clone()));
        }
        Self {
            job,
            len: sub.candidates.len(),
            attached: sub.attached_envs,
            earlier: job.doc_names[..doc].iter().map(String::as_str).collect(),
            own,
            names,
            declaring,
            label: label.to_string(),
            document: &job.doc_names[doc],
            unreachable,
        }
    }

    /// Report each failed `enableIf` of the Environments the Service
    /// chose among, into `add` (§7.4.1 step 6).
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
}

impl<'a> EnvironmentChoices<'a> for AttachedServiceChoices<'_, 'a> {
    fn len(&self) -> usize {
        self.len
    }

    fn attached(&self) -> usize {
        self.attached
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
        warnings: &mut Vec<SubmissionWarning>,
    ) {
        // Constraint 5's own rule is checked beside the rules it takes from
        // a Step's entry, not in place of them, so an entry that breaks it
        // and names an ambiguous name gets the item 3 error a Step's entry
        // gets too.
        let must_be_optional =
            crate::template::validate_v2023_09::service::other_document_request_message(
                dep, name, self.own,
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
            EntryTarget::Absent if required_error => {}
            EntryTarget::Absent => {
                let earlier = if self.earlier.is_empty() {
                    "no Environment Template is attached before this one".to_string()
                } else {
                    format!(
                        "none of the Environment Templates attached before this one ({}) defines \
                         it",
                        capped_name_list(self.earlier.iter().copied(), self.earlier.len())
                    )
                };
                warnings.push(SubmissionWarning {
                    path: env_path,
                    message: format!(
                        "names Environment '{name}', which is not this document's environment, \
                         and {earlier}. The entry has 'required: false', so it has no effect."
                    ),
                });
            }
            EntryTarget::Ambiguous(many) => {
                self.job.report_ambiguous(name, many, &env_path, errors);
            }
            EntryTarget::JobEnvironment(_) | EntryTarget::Attached(_) => {}
        }
    }

    fn report_or_collect_missing_parameters<'n>(
        &self,
        c: usize,
        names: Vec<&'n str>,
        _step_env_names: &HashSet<&str>,
        _step_path: &[PathElement],
        missing: &mut Vec<(String, Vec<&'n str>)>,
        errors: &mut ValidationErrors,
    ) {
        // A Service has no `stepEnvironments`. An earlier attachment's
        // Environment that no enabled entry of it reaches still applies by
        // its `activation`, and no entry can supply its parameters, so it
        // gets the error a Job's unreachable attachment gets, at the
        // attachment, in place of constraint 7's advice.
        if names.is_empty() {
            return;
        }
        match &self.unreachable[c] {
            Some((why, path)) => errors.add(
                &path_field(path, "envParameterDefinitions"),
                unreachable_message(
                    self.get(c).env,
                    why,
                    &Unreached::Service {
                        label: &self.label,
                        document: self.document,
                    },
                    &names,
                    &self.job.env_doc_names,
                ),
            ),
            None => missing.push((self.get(c).label.clone(), names)),
        }
    }

    fn missing_reasons(&self, _kind: RequesterKind) -> [&'static str; 2] {
        [EVERY_ENVIRONMENT_OF_EXTERNAL_SERVICE; 2]
    }
}

/// The external (attached) Services of a submission (RFC 0009, Template
/// Schemas §1.2.2): every attached Environment Template's `services`, in
/// attachment order and then `services` order, instantiated, with what job
/// creation decided about each one's Environments.
pub(crate) struct AttachedServices<'a> {
    /// Each instantiated Service, stamped with its document; its state,
    /// filed after the Job Template's Services; the errors that are
    /// reported only once its scope is known not to be empty, since a
    /// Service nothing uses is never started; and, per Environment of the
    /// Job, whether it evaluated the Environment's own `enableIf`
    /// ([`decide_attached_service`]).
    services: Vec<(job::Service, EntityState<'a>, StagedErrors, Vec<bool>)>,
}

impl<'a> AttachedServices<'a> {
    /// Instantiate the attached Services of `sub` and decide each one's
    /// Environments.
    ///
    /// Each attachment is evaluated under its own profile, with the merged
    /// Job Parameters and `Job.Name`, and `Job.EnvNames` when it lists
    /// `EXPR`. Its Services are instantiated as a `services` entry is
    /// ([`instantiate::instantiate_service`]), each depending only on the
    /// Services of its own document it lists, whose endpoints it may read.
    /// Every check failure is filed with the template-validation-style
    /// errors, after the attachments' literal `default`s, at paths that
    /// start with the document's; a resolution failure aborts alone,
    /// naming its document ([`in_document`]). Each attachment's Environment
    /// gets its carried-forward checks afterwards, from
    /// `Submission::check_attached_environments_carried_forward`, with the
    /// endpoints of the Services it lists.
    ///
    /// Then each Service's Environments are decided
    /// ([`decide_attached_service`]) among those `job` attaches to the Job,
    /// with each warning it finds pushed to `warnings`.
    pub(crate) fn new(
        sub: &'a super::Submission<'a>,
        job: &Attachments<'a>,
        staged: &mut StagedErrors,
        warnings: &mut Vec<SubmissionWarning>,
    ) -> Result<Self, ModelError> {
        let docs = Documents {
            attached: sub.attached,
        };
        let n_own = sub.job_template.services().len();
        let first = sub.job_template.steps.len() + n_own;
        let mut services = Vec::new();
        for (doc, att) in sub.attached.iter().enumerate() {
            let doc_path = docs.path(Some(doc));
            let document = sub.attachment_document(doc);
            let att_ctx = super::attachment_context(att, sub.ctx);
            let has_expr = att_ctx.profile.has_extension(ModelExtension::Expr);
            let symtab = if has_expr {
                &sub.expr_symtab
            } else {
                &sub.default_symtab
            };
            let own = att.template.services();
            let icx = instantiate::InstantiateCtx {
                has_expr,
                ctx: &att_ctx,
                budgets: super::EvalBudgets::from_ctx(&att_ctx),
                requirements: &[],
            };
            // This document's check failures, re-rooted under its path.
            let mut doc_errors = ValidationErrors::default();
            for (k, svc) in own.iter().enumerate() {
                let built = instantiate::instantiate_service(
                    svc,
                    symtab,
                    icx,
                    &path_index(&path_field(&[], "services"), k),
                    crate::template::listed_services(svc.dependencies.as_deref(), own),
                    job::ServiceScope::steps::<[&str; 0], &str>([]),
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
                    first + services.len(),
                    Requester::Service {
                        template: svc,
                        k,
                        attachment: Some(doc),
                    },
                    path_index(&path_field(&doc_path, "services"), k),
                    symtab,
                    discarded,
                );
                services.push((service, state, StagedErrors::default(), Vec::new()));
            }
            staged
                .at(Stage::Validation, NO_SINGLE_INDEX, 1 + doc)
                .extend_remapped(doc_errors, |p| doc_path.iter().chain(p).cloned().collect());
        }
        for (_, state, buffer, evaluated) in &mut services {
            *evaluated = decide_attached_service(sub, job, state, staged, buffer, warnings);
        }
        Ok(Self { services })
    }
}

/// The Environments of an Environment Template's Service, `state` (Template
/// Schemas §4 item 8, §1.2 item 6 constraint 5): §7.4.1 steps 2–7, as for a
/// Step, among the Environments [`AttachedServiceChoices`] offers it, those
/// of its own document and of the Environment Templates attached before it.
/// The errors of steps 2–4 (an entry's `enableIf`, its resolution, and a
/// decline of an `ALWAYS` Environment) go to `staged`; those of steps 5–7,
/// and each failed `enableIf` of those Environments, to `buffer`, which job
/// creation reports only when the Service's scope is not empty. Returns,
/// per Environment of the Job, whether the Service
/// [evaluated](DeclaringEnvironment::evaluated) its own `enableIf`, entered
/// or superseded, which then is not evaluated again for the Job when the
/// Service is used ([`created_job`]).
fn decide_attached_service<'a>(
    sub: &super::Submission<'a>,
    job: &Attachments<'a>,
    state: &mut EntityState<'a>,
    staged: &mut StagedErrors,
    buffer: &mut StagedErrors,
    warnings: &mut Vec<SubmissionWarning>,
) -> Vec<bool> {
    let Some(doc) = state.requester.attachment() else {
        return Vec::new();
    };
    let choices = AttachedServiceChoices::new(sub, job, doc, &state.label);
    super::take_job_creation_steps_2_to_4(sub, &choices, state, staged, warnings);
    super::take_job_creation_steps_5_to_7(sub, &choices, state, buffer);
    choices.report_enable_if_errors(|first, c, path, message| {
        buffer.at(Stage::Step6, first, c).add(&path, message);
    });
    (0..choices.len())
        .map(|c| choices.offers(c) && choices.get(c).evaluated())
        .collect()
}

/// The combined Job of `sub`, from `job`, the Job built from the Job
/// Template alone, every Step's and Job Template Service's `states`, after
/// §7.4.1 steps 1–7, and the attached Services: the attached Environments
/// before the Job Template's own, the attached Services before its own
/// (RFC 0009), each Step's and Service's values, Environments and statuses;
/// then, with every Session's set known, the Services' scopes; then the
/// `WRAP_ACTIONS` single-layer rule over each Step's and each used
/// Service's final set (RFC 0008, step 7), Template Schemas §4.3
/// WRAP_ACTIONS constraint 6, and each Step's and used Service's combined
/// host requirements (§3.3.3, step 8). Every error in `staged` is reported
/// in one `ModelValidation` error ([`StagedErrors::finish`]); the caller
/// limits only when there is no other.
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn created_job<'a>(
    sub: &super::Submission<'_>,
    envs: &super::env_params::Environments<'_>,
    mut job: job::Job,
    mut states: Vec<EntityState<'a>>,
    external: AttachedServices<'a>,
    mut staged: StagedErrors,
    bindings: Vec<job::RequirementBinding>,
) -> Result<job::Job, ModelError> {
    let n_steps = job.steps.len();
    // The caller limits abort job creation alone, and only when no other
    // error was found, so they are reported after every other check.
    let limits = super::check_caller_limits(&job.steps, job.job_environments.as_deref(), sub.ctx);
    let mut environments: Vec<job::Environment> = sub.candidates[..sub.attached_envs]
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let symtab = if c.ctx.profile.has_extension(ModelExtension::Expr) {
                sub.env_names_scope(i)
            } else {
                &sub.default_symtab
            };
            super::convert_environment_with_symtab(c.environment, Some(symtab))
        })
        .collect();
    environments.extend(job.job_environments.take().unwrap_or_default());
    debug_assert_eq!(environments.len(), sub.candidates.len());
    // The Services: the attached ones first, then the Job Template's own.
    let own_services = job.services.take().unwrap_or_default();
    let mut services = Vec::with_capacity(external.services.len() + own_services.len());
    let mut buffers = Vec::with_capacity(external.services.len());
    let mut evaluated = Vec::with_capacity(external.services.len());
    for (service, state, buffer, ev) in external.services {
        services.push(service);
        states.push(state);
        buffers.push(buffer);
        evaluated.push(ev);
    }
    let n_external = services.len();
    services.extend(own_services);
    job.services = (!services.is_empty()).then_some(services);
    // entered[i][c]: the Sessions of the `i`th entity of the Job (its Steps,
    // then `job.services`, index for index) enter `sub.candidates[c]`. The
    // scopes and cycles below read it; the entities' statuses, which
    // record the same decisions, are set only once every check has passed.
    let mut entered: Vec<Vec<bool>> =
        vec![Vec::new(); n_steps + job.services.as_ref().map_or(0, Vec::len)];
    for t in 0..states.len() {
        let state = &mut states[t];
        // The values in the Job's Environment order.
        let values: Vec<_> = state
            .envs
            .iter_mut()
            .filter_map(|e| e.values.take())
            .collect();
        let row: Vec<bool> = (0..sub.candidates.len()).map(|c| state.enters(c)).collect();
        let values = (!values.is_empty()).then_some(values);
        match super::host_requirements::job_object(n_steps, &states, t) {
            JobObject::Step(s) => {
                job.steps[s].environment_parameters = values;
                entered[s] = row;
            }
            JobObject::Service(k) => {
                if let Some(svc) = job.services.as_mut().map(|s| &mut s[k]) {
                    svc.environment_parameters = values;
                    entered[n_steps + k] = row;
                }
            }
        }
    }
    job.job_environments = (!environments.is_empty()).then_some(environments);
    let documents: Vec<job::Document> = sub.candidates.iter().map(|c| c.document.clone()).collect();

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
        let analysis = super::composition::analyze(&job, &documents, &entered, &bindings);
        if let Some(cycle) = analysis.cycle {
            let path = match analysis.cycle_document {
                Some(job::Document::EnvironmentTemplate { index, .. }) => path_field(
                    &Documents {
                        attached: sub.attached,
                    }
                    .path(Some(index)),
                    "services",
                ),
                _ => sub.job_path.clone(),
            };
            staged
                .at(Stage::Step7, NO_SINGLE_INDEX, 0)
                .add(&path, cycle.to_string());
        } else {
            for (k, scope) in analysis.scopes.into_iter().enumerate() {
                let t = service_state(n_steps, &states, k);
                let empty =
                    matches!(&scope, job::ServiceScope::Steps { steps } if steps.is_empty());
                if k >= n_external && empty {
                    // §9.1 rule 4 at job creation: an `enableIf` that
                    // template validation could not decide left the inline
                    // Service without a Step.
                    staged.at(Stage::Step7, states[t].index, NO_SINGLE_INDEX).add(
                        &states[t].path,
                        format!(
                            "Service '{}' is unused: no Step is in its scope once every \
                             enableIf and exclusiveGroup is decided (Template Schemas §9.1 rule 4).",
                            states[t].requester.name()
                        ),
                    );
                }
                used[t] = !empty;
                if let Some(svc) = job.services.as_mut().map(|s| &mut s[k]) {
                    svc.scope = scope;
                }
            }
            scopes_known = true;
            // Each Service's state, found once: service_state searches.
            let service_states: Vec<usize> = (0..job.services.as_ref().map_or(0, Vec::len))
                .map(|k| service_state(n_steps, &states, k))
                .collect();
            check_placements(
                &analysis.graph,
                n_steps,
                job.services.as_deref().unwrap_or(&[]),
                |k| used[service_states[k]],
                |k| &states[service_states[k]],
                &mut staged,
            );
        }
    }
    for (x, buffer) in buffers.into_iter().enumerate() {
        if used[service_state(n_steps, &states, x)] {
            staged.absorb(buffer);
        }
    }
    // §4 item 6: an `enableIf` that no Step or Service evaluated, once for
    // the Job. An attached Service whose scope is empty is never started,
    // and its step 5–7 errors are not reported, so its evaluation does not
    // count.
    let by_used: Vec<bool> = (0..sub.candidates.len())
        .map(|c| {
            evaluated
                .iter()
                .enumerate()
                .any(|(x, ev)| used[service_state(n_steps, &states, x)] && ev.get(c) == Some(&true))
        })
        .collect();
    super::env_params::evaluate_enable_ifs_for_job(
        sub,
        envs,
        |c| by_used[c],
        job.services.is_some(),
        &mut staged,
    );
    check_wrap_layers(sub, &states, &used, &mut staged);
    check_wrap_hooks(sub, &states, &used, &mut staged);
    check_wrapped_daemons(sub, &states, &used, &mut staged);
    super::host_requirements::combine_step_host_requirements(
        &mut job,
        sub,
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

    job.job_environment_documents = (sub.attached_envs > 0).then_some(documents);
    let any_lists_env_params = sub.lists_env_params
        || sub.attached.iter().any(|a| {
            a.template
                .profile()
                .has_extension(ModelExtension::EnvParams)
        });
    let objects: Vec<JobObject> = (0..states.len())
        .map(|t| super::host_requirements::job_object(n_steps, &states, t))
        .collect();
    for (object, state) in objects.into_iter().zip(states) {
        let (statuses, discarded) = step_statuses(sub, state);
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
        let statuses = any_lists_env_params.then_some(statuses);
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
fn check_placements<'s>(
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

/// The index into `states` of `job.services[k]`, `states` holding the
/// `n_steps` Steps, then the Job Template's Services, then the attached
/// ones ([`JobObject`]).
fn service_state(n_steps: usize, states: &[EntityState<'_>], k: usize) -> usize {
    (n_steps..states.len())
        .find(|t| {
            matches!(
                super::host_requirements::job_object(n_steps, states, *t),
                JobObject::Service(j) if j == k
            )
        })
        .unwrap_or(NO_SINGLE_INDEX)
}

/// The scope an Environment of the Job has, from its document.
fn scope_of(document: &job::Document) -> EnvironmentScope {
    if document.is_job_template() {
        EnvironmentScope::Job
    } else {
        EnvironmentScope::Attached
    }
}

/// What job creation decided about one Step or Service of `sub`: every
/// Environment it considered, with its status, and its discarded host
/// requirements.
fn step_statuses(
    sub: &super::Submission<'_>,
    state: EntityState<'_>,
) -> (StepEnvironmentStatuses, Vec<job::DiscardedHostRequirement>) {
    let attached_and_job = sub
        .candidates
        .iter()
        .zip(&state.envs)
        .filter_map(|(c, decided)| {
            let status = decided.status?;
            debug_assert!(
                decided.superseded_by.is_none() || status == EnvironmentStatus::Superseded,
                "a winner is recorded only for a superseded Environment"
            );
            Some(StepEnvironmentStatus {
                document: c.document.clone(),
                environment: c.environment.name.clone(),
                scope: scope_of(&c.document),
                status,
                exclusive_group: c.environment.exclusive_group.clone(),
                superseded_by: decided.superseded_by.map(|w| {
                    let winner = &sub.candidates[w];
                    SupersedingEnvironment {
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
        .map(|(env, enabled)| StepEnvironmentStatus {
            document: job::Document::JobTemplate,
            environment: env.name.clone(),
            scope: EnvironmentScope::Step,
            status: match enabled {
                Some(true) => EnvironmentStatus::Entered,
                Some(false) => EnvironmentStatus::Disabled,
                None => EnvironmentStatus::NotKnown,
            },
            // Template validation rejects `exclusiveGroup` on a
            // `stepEnvironments` entry, so none is superseded.
            exclusive_group: None,
            superseded_by: None,
        });
    (
        StepEnvironmentStatuses {
            environments: attached_and_job.chain(step).collect(),
            optional_entries_not_found: state.not_found,
        },
        state.discarded_host_requirements,
    )
}

/// `Job.EnvNames` as an expression value: a `list[string]`.
pub(crate) fn env_names_value(names: &[String]) -> ExprValue {
    ExprValue::make_list(
        names.iter().cloned().map(ExprValue::String).collect(),
        openjd_expr::ExprType::STRING,
    )
    // A list of strings is always constructible.
    .unwrap_or(ExprValue::Null)
}

/// How a layer of the single-layer rule names Environment `cand`: `'E'`,
/// with its document for an attached one.
fn layer_name(cand: &super::Candidate<'_>) -> String {
    match &cand.document {
        job::Document::JobTemplate => format!("'{}'", cand.environment.name),
        other => format!("'{}' ({other})", cand.environment.name),
    }
}

/// The wrapping Environments of the Job that the entity of `state` enters,
/// by `(document, name)`, as layers of the single-layer rule.
fn job_layers(sub: &super::Submission<'_>, state: &EntityState<'_>) -> Vec<String> {
    let entered: HashSet<(&job::Document, &str)> = sub
        .candidates
        .iter()
        .enumerate()
        .filter(|(d, _)| state.enters(*d))
        .map(|(_, cand)| (&cand.document, cand.environment.name.as_str()))
        .collect();
    sub.candidates
        .iter()
        .filter(|cand| {
            cand.environment.defines_wrap_hooks()
                && entered.contains(&(&cand.document, cand.environment.name.as_str()))
        })
        .map(layer_name)
        .collect()
}

/// The `WRAP_ACTIONS` single-layer rule (RFC 0008) over each Step's final
/// Environment set (§7.4.1 step 7): the Environments of the Job its Sessions
/// enter and its own Step Environments, as §7.4.1 step 6 leaves them; and
/// over each used Service's (RFC 0009; `used`, index for index with
/// `states`), whose Sessions enter no Step Environment. Template validation
/// checks the Job Template's own layers that are certainly entered (§7.6 rule
/// 5); this check also covers an `enableIf` that is not known there, a
/// grouped Job Environment (which an attachment's group member may supersede,
/// so template validation does not count it), and the attached Environments.
/// Before the Job is created ([`check_environment_templates`]) it counts only
/// the layers that are certainly entered, for every Step and used Service
/// alike. Steps with the same layers get one error, filed under the first,
/// and so do Services.
fn check_wrap_layers(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    used: &[bool],
    staged: &mut StagedErrors,
) {
    let n_steps = sub.job_template.steps.len();
    // A stopped entity enters no Environment for the rule, so it neither
    // joins nor heads a group.
    let steps = states[..n_steps.min(states.len())]
        .iter()
        .enumerate()
        .filter(|(_, state)| !state.stopped)
        .map(|(t, state)| {
            let mut layers = job_layers(sub, state);
            layers.extend(
                state
                    .requester
                    .step_environments()
                    .iter()
                    .zip(&state.step_environments_enabled)
                    .filter(|(env, enabled)| **enabled == Some(true) && env.defines_wrap_hooks())
                    .map(|(env, _)| format!("'{}' (stepEnvironments)", env.name)),
            );
            (t, state.requester.name(), layers)
        });
    // Which Environments a Step's Sessions enter depends on the Step, so no
    // layer is shared by all of them.
    report_wrap_layers(&[], steps, |t, message| {
        staged
            .at(Stage::Step7, states[t].index, NO_SINGLE_INDEX)
            .add(&states[t].path, message);
    });
    let services = super::host_requirements::job_order(n_steps, states)
        .into_iter()
        .filter(|t| *t >= n_steps && used[*t] && !states[*t].stopped)
        .map(|t| (t, states[t].requester.name(), job_layers(sub, &states[t])))
        .collect::<Vec<_>>();
    report_service_wrap_layers(services, |t, message| {
        staged
            .at(Stage::Step7, states[t].index, NO_SINGLE_INDEX)
            .add(&states[t].path, message);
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
fn check_wrap_hooks(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    used: &[bool],
    staged: &mut StagedErrors,
) {
    use crate::template::validate_v2023_09::wrap_actions::defined_wrap_hooks;
    let docs = Documents {
        attached: sub.attached,
    };
    let n_steps = sub.job_template.steps.len();
    let order = super::host_requirements::job_order(n_steps, states);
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
                    .find(|t| **t < n_steps && states[**t].enters(c))
                    .map(|t| states[*t].label.as_str())
            })
            .flatten();
        let service = order
            .iter()
            .find(|t| **t >= n_steps && used[**t] && states[**t].enters(c))
            .map(|t| states[*t].label.as_str());
        report_wrap_hooks(
            &cand.environment.name,
            cand.environment
                .script
                .as_ref()
                .map(|s| defined_wrap_hooks(&s.actions.wrap_hooks())),
            &docs.name(cand.attachment),
            &cand.path,
            declares_service,
            cand.ctx.profile.has_extension(ModelExtension::EnvParams),
            task,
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
                &docs.name(None),
                &path_index(&path_field(&state.path, "stepEnvironments"), j),
                true,
                true,
                Some(&state.label),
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
fn check_wrapped_daemons(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    used: &[bool],
    staged: &mut StagedErrors,
) {
    use crate::template::validate_v2023_09::env_daemon::{EnteredEnvironment, WrappedDaemonCheck};
    let docs = Documents {
        attached: sub.attached,
    };
    let n_steps = sub.job_template.steps.len();
    let job_declares = sub
        .job_template
        .profile()
        .has_extension(ModelExtension::EnvDaemon);
    // `(None, c)` for `sub.candidates[c]`, `(Some(t), j)` for entity `t`'s
    // `stepEnvironments[j]`.
    let mut check = WrappedDaemonCheck::<(Option<usize>, usize)>::new();
    let errors = staged.at(Stage::Step7, NO_SINGLE_INDEX, 2);
    for t in super::host_requirements::job_order(n_steps, states) {
        let state = &states[t];
        // Every Step is used; a Service is used when its scope is not empty.
        if state.stopped || !used[t] {
            continue;
        }
        let mut entered: Vec<EnteredEnvironment<'_, _>> = sub
            .candidates
            .iter()
            .enumerate()
            .filter(|(c, _)| state.enters(*c))
            .map(|(c, cand)| EnteredEnvironment {
                env: cand.environment,
                path: cand.path.clone(),
                label: format!(
                    "'{}', defined by {}",
                    cand.environment.name,
                    docs.name(cand.attachment)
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
                    label: format!("'{}' (stepEnvironments of {})", env.name, state.label),
                    declares_env_daemon: job_declares,
                    key: (Some(t), j),
                });
            }
        }
        check.check(&state.label, &entered, errors);
    }
}

/// Template Schemas §4.3 WRAP_ACTIONS constraint 6 for one wrapping
/// Environment `name`, with the hooks `defined` (`None` without a script),
/// defined by `document` (named in prose) at `env_path`: when the Sessions
/// of `task` (`Step 'X'`) enter it, it must define the three Task-Session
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
/// for `Submission`; format-string and expression errors get the document
/// name prefixed to their message.
fn in_document(err: ModelError, doc: &[PathElement]) -> ModelError {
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
        other => other,
    }
}

/// The RFC 0009 requirement matching against the combined Job (Template
/// Schemas §1.2.2 item 2): each entry of the Job Template's
/// `externalServices` matches exactly one attached Service with the same
/// `name` (none or two or more is an error naming the documents), and that
/// Service declares every listed port with the same `protocol`, reported
/// at `JobTemplate -> externalServices[i]`. `requirements` are the Job
/// Template's `externalServices`. (Item 4, the wrapping Environments a Service
/// Session enters, needs every entity's Environments and is checked by
/// `check_wrap_hooks`.)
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
    let docs = Documents { attached };

    let mut errors = ValidationErrors::default();

    // ── §1.2.2 item 2: requirement matching ──
    let mut requirement_bindings = Vec::new();
    let requirements_path = path_field(job_path, "externalServices");
    for (i, req) in requirements.iter().enumerate() {
        let req_path = path_index(&requirements_path, i);
        let candidates: Vec<(usize, &crate::template::Service)> = attached
            .iter()
            .enumerate()
            .flat_map(|(doc, att)| {
                att.template
                    .services()
                    .iter()
                    .filter(|s| s.name == req.name)
                    .map(move |s| (doc, s))
            })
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
                            .map(|d| docs.name(Some(d)))
                            .collect::<Vec<_>>()
                            .join(", "),
                        req.name
                    )
                };
                errors.add(
                    &req_path,
                    format!(
                        "required Service '{}' is not provided: {where_} (Template Schemas \
                         §1.2.2 item 2).",
                        req.name
                    ),
                );
            }
            [(doc, svc)] => {
                for port in &req.ports {
                    match svc.ports.iter().find(|p| p.name == port.name) {
                        None => errors.add(
                            &req_path,
                            format!(
                                "required Service '{}' is provided by {}, which is missing port \
                                 '{}'; its ports: {} (Template Schemas §1.2.2 item 2).",
                                req.name,
                                docs.name(Some(*doc)),
                                port.name,
                                svc.port_names().collect::<Vec<_>>().join(", ")
                            ),
                        ),
                        Some(p) if p.protocol != port.protocol => errors.add(
                            &req_path,
                            format!(
                                "required Service '{}' is provided by {}, whose port '{}' has \
                                 protocol {} but the requirement declares {} (Template Schemas \
                                 §1.2.2 item 2).",
                                req.name,
                                docs.name(Some(*doc)),
                                port.name,
                                p.protocol,
                                port.protocol
                            ),
                        ),
                        Some(_) => {}
                    }
                }
                requirement_bindings.push(job::RequirementBinding {
                    requirement: req.name.clone(),
                    document: job::Document::environment_template(*doc, attached[*doc].label),
                    service: svc.name.clone(),
                });
            }
            many => {
                let providers: Vec<String> =
                    many.iter().map(|(doc, _)| docs.name(Some(*doc))).collect();
                errors.add(
                    &req_path,
                    format!(
                        "required Service '{}' is ambiguous: {} attached Environment Templates \
                         define a Service with that name ({}); a requirement must match exactly \
                         one (Template Schemas §1.2.2 item 2).",
                        req.name,
                        many.len(),
                        providers.join(", ")
                    ),
                );
            }
        }
    }

    errors.into_result(if attached.is_empty() {
        "JobTemplate"
    } else {
        "Submission"
    })?;
    Ok(requirement_bindings)
}

/// Check a Job Template against the Environment Templates it would be
/// submitted with, before any Job Parameter values are known (Template
/// Schemas §3.2, last paragraph: "a validator given the Environment
/// Templates can check constraints 5–7 early").
///
/// It takes job creation's §7.4.1 steps 2–8 with what is known before
/// then (§7.6 rule 5) in place of the values, and reports, with job
/// creation's messages and paths, the violations that are then certain.
/// As at job creation, a Step with an error from steps 2–4 is stopped, so
/// its later errors are not reported. `ctx` supplies the caller limits;
/// the attachments are checked under their own profiles. With `SERVICE`
/// (RFC 0009) it first matches the `externalServices` entries, reporting a
/// failure alone, and checks the Job Template's Services as its Steps, the
/// attached Services' entries and their constraint 7, the cycles whose
/// edges are certain, §4.3 WRAP_ACTIONS constraint 6, and the Services'
/// single-layer rule and host requirements. Returns the warnings, or one
/// `ModelValidation` error shaped as job creation's is. See
/// `specs/model/job-creation.md`, "check_environment_templates".
pub fn check_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Result<Vec<SubmissionWarning>, ModelError> {
    let known = known_steps(job_template, attached, ctx);
    known.result.map(|()| known.warnings)
}

/// What [`check_environment_templates`] knows, before any Job Parameter
/// value is, of each Step's Environments for a Job of `job_template` with
/// exactly `attached`: for each Step, index for index, every Environment it
/// may consider, with its status where that is certain and
/// [`EnvironmentStatus::NotKnown`] where it is decided only when the
/// Job is created, and for every Environment of a Step with an error from
/// §7.4.1 steps 2–4, which has no fixed set. An `ON_REQUEST` Environment is listed only for a Step
/// that may request it. It reports nothing: call
/// `check_environment_templates` for the errors. See
/// `specs/model/job-creation.md`, "check_environment_templates".
#[must_use]
pub fn known_environment_statuses(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Vec<StepEnvironmentStatuses> {
    known_steps(job_template, attached, ctx).steps
}

/// [`known_environment_statuses`] for the Services (RFC 0009): for each
/// Service of a Job of `job_template` with exactly `attached`, in the order
/// of [`job::Job::services`] (the attached Services, in attachment order
/// and then `services` order, then the Job Template's own), what is known
/// before any Job Parameter value is of the Environments it considers. Its
/// statuses are given whether or not its scope is known not to be empty.
#[must_use]
pub fn known_service_environment_statuses(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Vec<StepEnvironmentStatuses> {
    known_steps(job_template, attached, ctx).services
}

/// What [`known_steps`] finds.
struct KnownSteps {
    result: Result<(), ModelError>,
    warnings: Vec<SubmissionWarning>,
    /// Per Step.
    steps: Vec<StepEnvironmentStatuses>,
    /// Per Service, in the Job's order.
    services: Vec<StepEnvironmentStatuses>,
}

/// §7.4.1 steps 2–8 for every Step and Service of `job_template` with
/// `attached`, with what is known before any Job Parameter value is: the
/// errors, the warnings and each entity's statuses.
fn known_steps(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> KnownSteps {
    let job_ctx = job_template
        .default_validation_context()
        .with_caller_limits(ctx.caller_limits.clone());
    let none = crate::types::JobParameterValues::new();
    let sub = super::Submission::before_job_creation(job_template, attached, &none, &job_ctx);
    // Template Schemas §1.2.2 item 2 first, as at job creation: it needs no
    // Job Parameter value, and a failure is reported alone.
    let matched = check_services(job_template.external_services(), attached, &sub.job_path);
    let mut staged = StagedErrors::default();
    let mut warnings = Vec::new();
    let envs = super::env_params::Environments {
        attached: Attachments::new(
            &sub,
            staged.at(Stage::Validation, NO_SINGLE_INDEX, 0),
            &mut warnings,
        ),
        job: super::env_params::job_environments(&sub, staged.at(Stage::Validation, 0, 0)),
    };
    let n_steps = job_template.steps.len();
    let mut states: Vec<EntityState<'_>> = job_template
        .steps
        .iter()
        .enumerate()
        .map(|(i, st)| EntityState::step(&sub, i, st, openjd_expr::SymbolTable::new(), Vec::new()))
        .chain(job_template.services().iter().enumerate().map(|(k, svc)| {
            EntityState::new(
                &sub,
                n_steps + k,
                Requester::Service {
                    template: svc,
                    k,
                    attachment: None,
                },
                path_index(&path_field(&sub.job_path, "services"), k),
                openjd_expr::SymbolTable::new(),
                Vec::new(),
            )
        }))
        .collect();
    for state in &mut states {
        super::take_job_creation_steps(&sub, &envs, state, &mut staged, &mut warnings);
    }
    super::env_params::report_shared_errors(&envs, &states, &mut staged);
    // The attached Services, filed after the Job Template's, each deciding
    // among its own Environments as at job creation; the errors of steps
    // 5–7 are reported for one known to be used.
    let docs = Documents { attached };
    let mut buffers = Vec::new();
    for (doc, att) in attached.iter().enumerate() {
        for (k, svc) in att.template.services().iter().enumerate() {
            let mut state = EntityState::new(
                &sub,
                states.len(),
                Requester::Service {
                    template: svc,
                    k,
                    attachment: Some(doc),
                },
                path_index(&path_field(&docs.path(Some(doc)), "services"), k),
                openjd_expr::SymbolTable::new(),
                Vec::new(),
            );
            let mut buffer = StagedErrors::default();
            decide_attached_service(
                &sub,
                &envs.attached,
                &mut state,
                &mut staged,
                &mut buffer,
                &mut warnings,
            );
            buffers.push((states.len(), buffer));
            states.push(state);
        }
    }
    let used = known_used(&sub, &states, matched.as_deref().unwrap_or_default());
    for (t, buffer) in buffers {
        if used[t] {
            staged.absorb(buffer);
        }
    }
    // A stopped entity has no edge through an Environment, so the cycles
    // found are certain whether or not some entity is stopped.
    if let Some((cycle, doc)) = certain_cycle(&sub, &states, matched.as_deref().unwrap_or_default())
    {
        // The checks that need the scopes are not made.
        let path = match doc {
            Some(d) => path_field(&docs.path(Some(d)), "services"),
            None => sub.job_path.clone(),
        };
        staged
            .at(Stage::Step7, NO_SINGLE_INDEX, 0)
            .add(&path, cycle.to_string());
    } else {
        check_certain_placements(
            &sub,
            &states,
            &used,
            matched.as_deref().unwrap_or_default(),
            &mut staged,
        );
        check_wrap_layers(&sub, &states, &used, &mut staged);
        check_wrap_hooks(&sub, &states, &used, &mut staged);
        check_wrapped_daemons(&sub, &states, &used, &mut staged);
        // Job creation skips the requirements of an Environment that
        // declares parameters and has no values for the entity (§3.3.3):
        // one an ambiguous entry may name, and a Job Environment whose name
        // an earlier one has when that one, whose values it is given, has
        // none; and of one whose `enableIf` is not evaluated, whose values
        // fail, and which that `enableIf` decides once they are fixed.
        let declares = |c: usize| envs.get(c).declares_parameters();
        let skipped = |state: &EntityState<'_>, c: usize| {
            let first = envs.reached_environment(c);
            let has_values = first == c
                || state.enters(first) && declares(first) && !state.enable_if_not_evaluated(first);
            state.enable_if_not_evaluated(c)
                || declares(c) && (state.named_ambiguously(c) || !has_values)
        };
        // Each attached Service's own requirements resolve under its
        // document's context, as at job creation.
        let att_ctxs: Vec<ValidationContext> = attached
            .iter()
            .map(|att| super::attachment_context(att, ctx))
            .collect();
        let targets: Vec<super::host_requirements::LiteralTarget<'_>> =
            super::host_requirements::job_order(n_steps, &states)
                .into_iter()
                .filter(|t| used[*t])
                .map(|t| {
                    let state = &states[t];
                    let rel_skip = state
                        .requester
                        .attachment()
                        .map_or(sub.job_path.len(), |d| docs.path(Some(d)).len());
                    super::host_requirements::LiteralTarget {
                        who: &state.label,
                        path: &state.path,
                        rel_path: state.path[rel_skip..].to_vec(),
                        own: state.requester.host_requirements(),
                        ctx: state
                            .requester
                            .attachment()
                            .map_or(&job_ctx, |d| &att_ctxs[d]),
                        entered: (0..sub.candidates.len())
                            .map(|c| state.enters(c) && !skipped(state, c))
                            .collect(),
                    }
                })
                .collect();
        super::host_requirements::check_literal_combined_host_requirements(
            &targets,
            &sub.candidates,
            sub.budgets,
            staged.at(Stage::Step8, NO_SINGLE_INDEX, 0),
        );
    }
    let result = matched.and_then(|_| staged.finish(sub.model_name()));
    let order = super::host_requirements::job_order(n_steps, &states);
    let mut by_state: Vec<Option<StepEnvironmentStatuses>> = states
        .into_iter()
        .map(|mut state| {
            // A stopped entity has no fixed set of Environments, so nothing
            // about one it considers is certain.
            if state.stopped {
                for env in &mut state.envs {
                    if env.status.is_some() {
                        env.status = Some(EnvironmentStatus::NotKnown);
                        env.superseded_by = None;
                    }
                }
                state.step_environments_enabled.fill(None);
            }
            Some(step_statuses(&sub, state).0)
        })
        .collect();
    let mut steps = Vec::with_capacity(n_steps);
    let mut services = Vec::new();
    for (i, t) in order.into_iter().enumerate() {
        if let Some(statuses) = by_state[t].take() {
            if i < n_steps {
                steps.push(statuses);
            } else {
                services.push(statuses);
            }
        }
    }
    KnownSteps {
        result,
        warnings,
        steps,
        services,
    }
}

/// Whether each entity of `states` is known to be used before the Job is
/// created (Template Schemas §9 item 5): every Step; a Job Template
/// Service whose scope is known not to be empty; and an attached Service
/// whose own document's Environment lists it and a used Step or Job
/// Template Service certainly enters, or that the requirement `bindings`
/// bound to a requirement whose scope is known not to be empty, or that a
/// used Service of its own document lists (§9.1 rules 1–3). While some Step
/// or Service is stopped, no attached Service is, as at job creation.
fn known_used(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    bindings: &[job::RequirementBinding],
) -> Vec<bool> {
    let jt = sub.job_template;
    let all_known = crate::template::validate_v2023_09::format_strings::KnownEnableIfs::default();
    let known = sub.known.as_ref().map_or(&all_known, |k| &k.enable_ifs);
    let scopes = crate::template::service_scope::compute_service_scopes_with(
        jt,
        &crate::template::Entrances::from_known_enable_ifs(jt, known),
    )
    .ok();
    let non_empty = |scope: &job::ServiceScope| !matches!(scope, job::ServiceScope::Steps { steps } if steps.is_empty());
    let mut used: Vec<bool> = states
        .iter()
        .map(|s| match s.requester {
            Requester::Step(_) => true,
            Requester::Service {
                attachment: None,
                template,
                ..
            } => scopes
                .as_ref()
                .is_some_and(|sc| non_empty(&sc.scope_of(&template.name))),
            Requester::Service { .. } => false,
        })
        .collect();
    // Job creation computes no scopes when a Step or Service is stopped,
    // and then uses no attached Service (`created_job`), so none is known
    // to be used here either.
    if states.iter().any(|s| s.stopped) {
        return used;
    }
    let required = scopes
        .as_ref()
        .map(crate::template::ServiceScopes::required_service_scopes)
        .unwrap_or_default();
    for t in 0..states.len() {
        let Requester::Service {
            template,
            attachment: Some(doc),
            ..
        } = states[t].requester
        else {
            continue;
        };
        let via_env = sub.candidates[..sub.attached_envs]
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.attachment == Some(doc)
                    && c.environment.listed_services().any(|n| n == template.name)
            })
            .any(|(c, _)| {
                states
                    .iter()
                    .zip(&used)
                    .any(|(s, u)| *u && s.requester.attachment().is_none() && s.enters(c))
            });
        let via_requirement = bindings.iter().any(|b| {
            b.service == template.name
                && b.document == sub.attachment_document(doc)
                && required.get(&b.requirement).is_some_and(non_empty)
        });
        used[t] = via_env || via_requirement;
    }
    // Rule 2 within a document: a used attached Service makes the Services
    // of its document it lists used.
    loop {
        let mut changed = false;
        for t in 0..states.len() {
            let Requester::Service {
                template,
                attachment: Some(doc),
                ..
            } = states[t].requester
            else {
                continue;
            };
            if used[t] {
                continue;
            }
            let reached = states.iter().zip(&used).any(|(from, u)| {
                *u && from.requester.attachment() == Some(doc)
                    && crate::template::lists_service(
                        Some(from.requester.dependencies()),
                        &template.name,
                    )
            });
            if reached {
                used[t] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    used
}

/// The first cycle of the combined dependency graph (Template Schemas §3.2
/// constraint 12) over the edges that are certain without Job Parameter
/// values, for [`check_environment_templates`]. The nodes are the Steps,
/// then the Services in the Job's order (the attached ones, then the Job
/// Template's), labeled and connected as `composition::analyze` does: each
/// entity's `step:` and `service:` entries whose `enableIf` is absent or
/// `true`, then, entity by entity, an edge to each Service listed by each
/// Environment of the Job its Sessions certainly enter. A `service:` entry
/// of the Job Template that names no Service of its own names the attached
/// Service its requirement is bound to (`bindings`). Returns the cycle with
/// the attachment every node of it is a Service of, when there is one.
fn certain_cycle(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    bindings: &[job::RequirementBinding],
) -> Option<(crate::template::ServiceDependencyCycle, Option<usize>)> {
    let (graph, order) = certain_graph(sub, states, bindings);
    let cycle = graph.find_cycle()?;
    // The attachment every node of the cycle is a Service of, when there is
    // one: as in `composition::analyze`, the cycle is then that document's.
    let node_doc = |label: &String| -> Option<usize> {
        let i = graph.labels.iter().position(|l| l == label)?;
        states[order[i]].requester.attachment()
    };
    let first = cycle.path.first().and_then(node_doc);
    let doc = first.filter(|d| cycle.path.iter().all(|l| node_doc(l) == Some(*d)));
    Some((cycle, doc))
}

/// Template Schemas §9.10 constraints 1 and 2 for
/// [`check_environment_templates`], over the edges that are certain
/// without Job Parameter values ([`certain_graph`]): each Service known to
/// be used (`used`) whose placement is `ANY_HOST` and that certainly
/// depends on a `WITH_CONSUMERS` Service is reported with job creation's
/// message, at its path, under step 7; the Service it depends on need not
/// be known to be used, since [`known_used`] does not follow every edge. A
/// Service of a document that does not list `COLOCATED_SERVICE` is
/// `ANY_HOST`.
fn check_certain_placements(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    used: &[bool],
    bindings: &[job::RequirementBinding],
    staged: &mut StagedErrors,
) {
    use crate::template::service_scope::any_host_on_with_consumers;
    let (graph, order) = certain_graph(sub, states, bindings);
    let placement_of = |i: usize| match states[order[i]].requester {
        Requester::Service { template, .. } => Some(template.placement()),
        Requester::Step(_) => None,
    };
    // Only the depending Service need be known to be used: a Service it
    // certainly depends on is used whenever it is.
    for (from, message) in any_host_on_with_consumers(&graph, placement_of, |i| used[order[i]]) {
        let state = &states[order[from]];
        staged
            .at(Stage::Step7, state.index, NO_SINGLE_INDEX)
            .add(&state.path, message);
    }
}

/// The combined dependency graph (Template Schemas §3.2 constraint 12)
/// over the edges that are certain without Job Parameter values, as
/// [`certain_cycle`] describes it, and the state of each node, index for
/// index.
fn certain_graph(
    sub: &super::Submission<'_>,
    states: &[EntityState<'_>],
    bindings: &[job::RequirementBinding],
) -> (crate::template::service_scope::DependencyGraph, Vec<usize>) {
    use crate::template::service_scope::DependencyGraph;
    let n_steps = sub.job_template.steps.len();
    let order = super::host_requirements::job_order(n_steps, states);
    // The node of each state.
    let mut node = vec![0; states.len()];
    for (i, t) in order.iter().enumerate() {
        node[*t] = i;
    }
    // The node a `service: <name>` written in document `doc` (`None` for
    // the Job Template) names.
    let resolve = |doc: Option<usize>, name: &str| -> Option<usize> {
        let in_doc = |d: Option<usize>, name: &str| {
            (n_steps..states.len()).find(|t| {
                states[*t].requester.attachment() == d && states[*t].requester.name() == name
            })
        };
        in_doc(doc, name)
            .or_else(|| {
                let b = bindings.iter().find(|b| b.requirement == name)?;
                (doc.is_none()).then_some(())?;
                let d =
                    (0..sub.attached.len()).find(|d| sub.attachment_document(*d) == b.document)?;
                in_doc(Some(d), &b.service)
            })
            .map(|t| node[t])
    };
    let mut graph = DependencyGraph::default();
    let mut step_index: HashMap<&str, usize> = HashMap::new();
    for &t in &order {
        let state = &states[t];
        let i = graph.node(match state.requester {
            Requester::Step(st) => format!("Step {}", st.name),
            Requester::Service {
                template,
                attachment: None,
                ..
            } => format!("Service {}", template.name),
            Requester::Service {
                template,
                attachment: Some(d),
                ..
            } => format!("Service {} ({})", template.name, sub.attachment_document(d)),
        });
        if let Requester::Step(st) = state.requester {
            step_index.entry(st.name.as_str()).or_insert(i);
        }
    }
    let certain = |d: &&crate::template::StepDependency| d.literal_enabled() == Some(true);
    for &t in &order {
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
    let env_labels: Vec<String> = sub
        .candidates
        .iter()
        .map(|c| match c.attachment {
            Some(_) => format!("Job Environment '{}' ({})", c.environment.name, c.document),
            None => format!("Job Environment '{}'", c.environment.name),
        })
        .collect();
    for &t in &order {
        for (c, listed) in env_lists.iter().enumerate() {
            if !states[t].enters(c) {
                continue;
            }
            for &k in listed {
                graph.edge(node[t], k, Some(env_labels[c].clone()));
            }
        }
    }
    (graph, order)
}
