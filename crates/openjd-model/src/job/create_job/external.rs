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

use std::collections::{BTreeMap, HashSet};

use openjd_expr::ExprValue;

use crate::error::{path_field, path_to_string, ModelError, PathElement, ValidationErrors};
use crate::job;
use crate::template::{EnvironmentParameterValue, EnvironmentTemplate, JobTemplate};
use crate::types::{ModelExtension, ValidationContext};

use super::env_params::{DeclaringEnvironment, ResolvePolicy, StepState};
use super::staged::{Stage, StagedErrors, ANY};
use crate::template::validate_v2023_09::env_params::{capped_name_list, EntryNames, EntryTarget};
use crate::template::validate_v2023_09::wrap_actions::report_wrap_layers;
use crate::template::{EnvironmentActivation, Known, KnownEntry};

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

/// A Job created from a Job Template and the Environment Templates
/// attached to its submission, returned by
/// [`create_job_with_environment_templates`](super::create_job_with_environment_templates).
#[derive(Debug, Clone, PartialEq)]
pub struct CreatedJob {
    /// The combined Job: its `job_environments` are the attached
    /// Environments, in attachment order, followed by the Job Template's
    /// own, which is the Job's Environment order, the order a Session enters
    /// them (Template Schemas §1.1 item 7). Each Step's
    /// `environment_parameters` and `environments` cover both.
    pub job: job::Job,
    /// The document of each entry of `job.job_environments`, index for
    /// index: [`job::Document::EnvironmentTemplate`] for the attached ones,
    /// then [`job::Document::JobTemplate`].
    pub environment_documents: Vec<job::Document>,
    /// Conditions to warn about, in the order found: an attached
    /// Environment named like a Job Environment, which no entry of the Job
    /// Template can reach (§3.2.1 item 4), when the Job Template lists
    /// `ENV_PARAMS` (without it no entry exists, and the submission gets
    /// no warning it did not get before the extension); an enabled `required: false`
    /// entry that resolves to no Environment (RFC "External Environments
    /// are named implicitly" item 3); and an enabled `required: false`
    /// entry whose `parameters` an attached Environment that declares none
    /// ignores (§3.2.1 item 1).
    pub warnings: Vec<SubmissionWarning>,
    /// For each Step of `job`, index for index, every Environment the Step
    /// considered, in the Job's Environment order, with whether its
    /// Sessions enter it or which decision left it out (declined,
    /// disabled, superseded), and the Step's `required: false` entries that
    /// named no Environment. `job` leaves the `Disabled` and `Superseded`
    /// ones out of the Step's [`environments`](job::Step::environments) and
    /// [`step_environments`](job::Step::step_environments).
    pub environment_statuses: Vec<StepEnvironmentStatuses>,
    /// For each Step of `job`, index for index, the host requirements that
    /// resolved to nothing for that Step and were discarded (`ENV_PARAMS`,
    /// Template Schemas §3.3): the Step's own first, then each entered
    /// Environment's, in Job order, each in written order with amounts
    /// first. For display; empty for a Step with none.
    pub discarded_host_requirements: Vec<Vec<DiscardedHostRequirement>>,
}

/// A host requirement that resolved to nothing for a Step and was
/// discarded (`ENV_PARAMS`, Template Schemas §3.3): an amount whose `min`
/// and `max` both resolved to `null`, or an attribute whose `anyOf` and
/// `allOf`, each written as one expression, resolved to `null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardedHostRequirement {
    /// The Environment whose `hostRequirements` held it, by `(document,
    /// environment)`; `None` for the Step's own.
    pub environment: Option<job::EnvironmentRef>,
    /// Whether it was an amount or an attribute requirement.
    pub kind: HostRequirementKind,
    /// Its resolved capability name.
    pub name: String,
}

/// The kind of a `hostRequirements` entry (Template Schemas §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostRequirementKind {
    /// An `amounts` entry (§3.3.1).
    Amount,
    /// An `attributes` entry (§3.3.2).
    Attribute,
}

impl From<crate::template::validate_v2023_09::helpers::CapabilityKind> for HostRequirementKind {
    fn from(kind: crate::template::validate_v2023_09::helpers::CapabilityKind) -> Self {
        match kind {
            crate::template::validate_v2023_09::helpers::CapabilityKind::Amount => Self::Amount,
            crate::template::validate_v2023_09::helpers::CapabilityKind::Attribute => {
                Self::Attribute
            }
        }
    }
}

/// Whether one Step's Sessions enter an Environment they considered, and
/// if not, which decision of Template Schemas §7.4.1 left it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvironmentStatus {
    /// The Step's Sessions enter it.
    Entered,
    /// A `BY_DEFAULT` Environment that a disabled `environment:` entry of
    /// the Step declines (§3.2 item 3.2, §7.4.1 step 4). Its own `enableIf`
    /// is not evaluated for the Step. Never an attached Environment whose
    /// Environment Template does not list `ENV_PARAMS`: it behaves as
    /// `ALWAYS`, and a disabled entry has no effect on it (§4 item 4).
    Declined,
    /// Its own `enableIf` (§4 item 6) is `false` for the Step (§7.4.1 step
    /// 6).
    Disabled,
    /// An earlier Environment of its `exclusiveGroup` remains in the Step's
    /// set (§4 item 7, §7.4.1 step 6). Its own `enableIf` is not evaluated
    /// for the Step.
    Superseded,
    /// Given only by [`known_environment_statuses`], before the Job is
    /// created, never by job creation: which of the others it is, or for an
    /// `ON_REQUEST` one whether the Step considers it at all, depends on an
    /// `enableIf` that is not known before then (§4, after item 10; §7.6
    /// rule 5), or the Step has an error from §7.4.1 steps 2–4, so it has
    /// no fixed set.
    Undetermined,
}

/// Where an Environment of a Job comes from, the three parts of the Job's
/// Environment order (Template Schemas §1.1 item 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvironmentScope {
    /// An attached Environment Template's `environment`.
    Attached,
    /// A `jobEnvironments` entry of the Job Template.
    Job,
    /// A `stepEnvironments` entry of the Step.
    Step,
}

/// One Environment a Step's Sessions considered, and whether they enter it
/// ([`StepEnvironmentStatuses`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StepEnvironmentStatus {
    /// The Environment's `name`.
    pub name: String,
    /// The document that declares it: [`job::Document::EnvironmentTemplate`]
    /// for an attached one, else [`job::Document::JobTemplate`].
    pub document: job::Document,
    /// Its part of the Job's Environment order. `Attached` exactly when
    /// `document` is an Environment Template.
    pub scope: EnvironmentScope,
    /// Whether the Step's Sessions enter it, or why not.
    pub status: EnvironmentStatus,
    /// The Environment's `exclusiveGroup` (Template Schemas §4 item 7),
    /// whatever its `status`; `None` for one without, which includes every
    /// Step Environment (the field is not permitted there).
    pub exclusive_group: Option<String>,
    /// For a `Superseded` one, the member of its `exclusiveGroup` the Step's
    /// Sessions enter: the earliest one in the Job's Environment order that
    /// remains in the Step's set (§7.4.1 step 6). `None` for every other
    /// `status`, and, from [`known_environment_statuses`], when which one
    /// that is is not known.
    pub superseded_by: Option<SupersedingEnvironment>,
}

/// The Environment that superseded another for a Step
/// ([`StepEnvironmentStatus::superseded_by`]): an attached or Job
/// Environment, since a Step Environment has no `exclusiveGroup`. `name`
/// and `document` identify it among the Job's Environments, also when an
/// attached Environment and a Job Environment share a name; `scope`
/// follows from `document` and is given so the winner's status item can
/// be matched on the same three fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SupersedingEnvironment {
    /// The Environment's `name`.
    pub name: String,
    /// The document that declares it, as in
    /// [`StepEnvironmentStatus::document`].
    pub document: job::Document,
    /// Its part of the Job's Environment order: `Attached` or `Job`.
    pub scope: EnvironmentScope,
}

/// An enabled `environment:` entry with `required: false` that resolved to
/// no Environment (Template Schemas §3.2.1 item 2), so it has no effect.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OptionalEntryNotFound {
    /// The entry's 0-based position in the Step's `dependencies` list.
    pub dependency_index: usize,
    /// The Environment name the entry gives.
    pub environment: String,
}

/// Every Environment one Step of a [`CreatedJob`] considered, with whether
/// its Sessions enter it, and its optional entries that named nothing; or,
/// from [`known_environment_statuses`], what is known of them before the
/// Job is created.
///
/// An Environment is *considered* by a Step when the Step's Sessions would
/// enter it by its `activation` (Template Schemas §4 item 4): every
/// `ALWAYS` and `BY_DEFAULT` Environment, every `ON_REQUEST` one an enabled
/// `environment:` entry of the Step requests, and every Step Environment of
/// the Step. An `ON_REQUEST` Environment the Step does not request is not
/// listed. A Job Template without `ENV_PARAMS` has neither `activation`,
/// `enableIf` nor `exclusiveGroup`, so its own Environments are all
/// `Entered`; only attached ones can be otherwise. An attached one whose
/// Environment Template does not list `ENV_PARAMS` behaves as `ALWAYS`
/// (Template Schemas §4 item 4), so it is `Entered` too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepEnvironmentStatuses {
    /// The considered Environments in the Job's Environment order: attached
    /// ones in attachment order, then the Job Template's `jobEnvironments`,
    /// then the Step's `stepEnvironments`, each in written order. The
    /// `Entered` ones, in this order, are the Environments the Step's
    /// Sessions enter.
    pub environments: Vec<StepEnvironmentStatus>,
    /// The Step's enabled `required: false` entries that named no
    /// Environment, in `dependencies` order. Each also produced a
    /// [`SubmissionWarning`] of job creation or
    /// [`check_environment_templates`].
    pub not_found: Vec<OptionalEntryNotFound>,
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
    /// parameters without a `default`), an ambiguous name with such
    /// parameters that is not also a Job Environment's name, and every
    /// literal `default` that fails its checks (§4.5 item 2).
    pub(crate) fn new(
        attached: &'a [AttachedEnvironmentTemplate<'a>],
        candidates: &'a [super::Candidate<'a>],
        job_lists_env_params: bool,
        default_symtab: &openjd_expr::SymbolTable,
        errors: &mut ValidationErrors,
        warnings: &mut Vec<SubmissionWarning>,
    ) -> Self {
        let docs = Documents { attached };
        let doc_names: Vec<String> = (0..attached.len())
            .map(|d| path_to_string(&docs.path(Some(d))))
            .collect();
        let mut declaring = Vec::with_capacity(attached.len());
        let (own, job) = candidates.split_at(attached.len());
        let names = EntryNames::new(
            own.iter().map(|c| c.environment.name.as_str()),
            job.iter().map(|c| c.environment.name.as_str()),
        );
        let is_job_environment =
            |name: &str| matches!(names.resolve(name), EntryTarget::JobEnvironment(_));
        let mut unreachable: HashSet<usize> = HashSet::new();
        let mut unreachable_required = Vec::new();
        // How the messages below say the attachment applies to the Steps
        // (§3.2 constraint 7): whatever its `enableIf` or `exclusiveGroup`,
        // since no entry can decline it.
        let entered = |env: &crate::template::Environment| match env.activation() {
            EnvironmentActivation::ByDefault
                if env.enable_if.is_some() || env.group().is_some() =>
            {
                "Its activation is BY_DEFAULT, so it applies to every Step whatever its enableIf \
                 and exclusiveGroup (§3.2 constraint 7)"
            }
            EnvironmentActivation::ByDefault => {
                "Its activation is BY_DEFAULT, so every Session enters it"
            }
            // An `ON_REQUEST` attachment has no such error.
            EnvironmentActivation::Always | EnvironmentActivation::OnRequest => {
                "Its activation is ALWAYS, so every Session enters it"
            }
        };
        for (doc, (att, c)) in attached.iter().zip(own).enumerate() {
            let env = c.environment;
            // §4 item 4: an Environment from a document that does not list
            // `ENV_PARAMS` behaves as `ALWAYS`.
            let pre_extension = !att
                .template
                .profile()
                .has_extension(ModelExtension::EnvParams);
            let env_path = &c.path;
            if is_job_environment(&env.name) {
                // No entry can supply a parameter of this attachment, so
                // one without a `default` rejects the submission. Say so
                // here, at the attachment, rather than once per Step with
                // "must supply" advice no entry can follow. (A warning is
                // dropped when the submission is rejected.)
                // With `activation: ON_REQUEST` no Session enters it,
                // since no entry can request it.
                let required = required_names(env);
                if !required.is_empty()
                    && env.applies(!pre_extension, KnownEntry::Absent) == Known::Entered
                {
                    unreachable_required.push((
                        doc,
                        path_field(env_path, "envParameterDefinitions"),
                        format!(
                            "Environment '{}' has the same name as a jobEnvironments entry of \
                             the Job Template, so no 'environment:' dependency can reach it \
                             (Template Schemas §3.2.1 item 4), and it has parameters without a \
                             default that no Step can supply: {}. {}, and the submission is \
                             rejected (§3.2.1).",
                            env.name,
                            capped_name_list(required.iter().copied(), required.len()),
                            entered(env)
                        ),
                    ));
                }
                // Without ENV_PARAMS in the Job Template there are no
                // entries to reach any attachment, and such a submission
                // gets no warning it did not get before the extension (RFC
                // Backward compatibility).
                if job_lists_env_params {
                    warnings.push(SubmissionWarning {
                        path: path_field(env_path, "name"),
                        message: format!(
                            "Environment '{}' has the same name as a jobEnvironments entry of \
                             the Job Template, so no 'environment:' dependency of the Job \
                             Template can reach it (Template Schemas §3.2.1 item 4).",
                            env.name
                        ),
                    });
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
        // §3.2.1 item 3: an enabled entry naming an Environment that two or
        // more attachments define is rejected, so no entry can supply their
        // parameters (a disabled one can only decline a `BY_DEFAULT` one).
        // One without a `default` rejects the submission where it applies
        // to a Step; say so once per attachment, rather than per Step with
        // "must supply" advice that an entry could only follow by naming
        // the ambiguous name. An entry naming a Job Environment's name is
        // not resolved against the attachments, so item 3 does not apply
        // to attachments with that name: item 4's error, above, is their
        // only one.
        for (doc, att) in attached.iter().enumerate() {
            let env = att.template.environment();
            let others = names.attached(&env.name);
            if others.len() < 2 {
                continue;
            }
            unreachable.insert(doc);
            if is_job_environment(&env.name) {
                continue;
            }
            let required = required_names(env);
            if required.is_empty() || declaring[doc].applies(KnownEntry::Absent) != Known::Entered {
                continue;
            }
            unreachable_required.push((
                doc,
                path_field(&own[doc].path, "envParameterDefinitions"),
                format!(
                    "Environment '{}' is defined by {} attached Environment Templates ({}), so \
                     no enabled 'environment:' dependency can reach it (Template Schemas \
                     §3.2.1 item 3), and it has parameters without a default that no Step can \
                     supply: {}. {}, and the submission is rejected (§3.2.1).",
                    env.name,
                    others.len(),
                    capped_name_list(others.iter().map(|d| doc_names[*d].as_str()), others.len()),
                    capped_name_list(required.iter().copied(), required.len()),
                    // A disabled entry can decline a `BY_DEFAULT` one, and
                    // this error is reported only where some Step does not.
                    match env.activation() {
                        EnvironmentActivation::ByDefault
                            if env.enable_if.is_some() || env.group().is_some() =>
                        {
                            "Its activation is BY_DEFAULT, so it applies to every Step that does \
                             not decline it with a disabled entry, whatever its enableIf and \
                             exclusiveGroup (§3.2 constraint 7), and at least one Step does not \
                             decline it"
                        }
                        EnvironmentActivation::ByDefault => {
                            "Its activation is BY_DEFAULT, so it applies to every Step that does \
                             not decline it with a disabled entry, and at least one Step does not \
                             decline it"
                        }
                        EnvironmentActivation::Always | EnvironmentActivation::OnRequest => {
                            entered(env)
                        }
                    }
                ),
            ));
        }
        for (de, c) in declaring.iter().zip(own) {
            de.check_literal_defaults(default_symtab, ResolvePolicy::new(&c.ctx), errors);
        }
        Self {
            doc_names,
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

    /// §3.2.1 item 1: whether an enabled entry that resolved to attachment
    /// `doc` has its `parameters` ignored, which is when the attachment
    /// declares no `envParameterDefinitions`, the entry has
    /// `required: false`, and it supplies parameters. An ignored entry
    /// supplies no values: its values are not resolved, and constraints 5
    /// and 6 do not apply to them. It still refers to the attachment, so it
    /// still requests an `ON_REQUEST` one. Each ignored entry gets a
    /// warning at its `parameters`, naming the Environment and the ignored
    /// keys. `entry_path` is the entry's full path.
    pub(crate) fn ignores_parameters(
        &self,
        doc: usize,
        required: bool,
        params: &BTreeMap<String, EnvironmentParameterValue>,
        entry_path: &[PathElement],
        warnings: &mut Vec<SubmissionWarning>,
    ) -> bool {
        let de = &self.declaring[doc];
        if required || params.is_empty() || de.declares_parameters() {
            return false;
        }
        warnings.push(SubmissionWarning {
            path: path_field(entry_path, "parameters"),
            message: ignored_parameters_message(&de.label, params),
        });
        true
    }

    /// What an entry naming `environment` refers to (§3.2.1).
    pub(crate) fn resolve(&self, environment: &str) -> EntryTarget {
        self.names.resolve(environment)
    }

    /// Report what an enabled entry naming `environment` resolved to
    /// (`target`, §3.2.1 items 1–3): an error into `errors` for a missing
    /// required Environment or an ambiguous name, and a warning into
    /// `warnings` for a missing optional one. `env_path` is the entry's
    /// `environment` key.
    pub(crate) fn report_entry(
        &self,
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
                             required; set 'required: false' if the Step can run without the \
                             Environment (Template Schemas §3.2.1 item 2)."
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
                errors.add(
                    &env_path,
                    format!(
                        "names Environment '{environment}', which {} attached Environment \
                         Templates define ({}); an entry must match exactly one (Template \
                         Schemas §3.2.1 item 3).",
                        many.len(),
                        capped_name_list(
                            many.iter().map(|d| self.doc_names[*d].as_str()),
                            many.len()
                        )
                    ),
                );
            }
            EntryTarget::JobEnvironment(_) | EntryTarget::Attached(_) => {}
        }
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
    pub(crate) fn sort_missing<'n>(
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

/// The warning for an entry whose `parameters` an attachment that declares
/// none ignores (§3.2.1 item 1), naming the Environment by `label` and the
/// ignored keys, capped as the other name lists are.
fn ignored_parameters_message(
    label: &str,
    params: &BTreeMap<String, EnvironmentParameterValue>,
) -> String {
    format!(
        "Environment {label} declares no parameters, and this entry has 'required: false', so \
         its parameters are ignored: {}. The Step's Sessions get no values from it (Template \
         Schemas §3.2.1 item 1).",
        capped_name_list(params.keys().map(String::as_str), params.len())
    )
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

/// The constraint 7 reason for attached Environments, which completes
/// [`missing_parameters_message`](crate::template::validate_v2023_09::env_params::missing_parameters_message).
pub(crate) const EVERY_ATTACHED: &str =
    "every attached Environment with activation ALWAYS, each one with \
     activation BY_DEFAULT that the Step does not decline, and each one \
     with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1";

/// The combined Job of `sub`, from `job`, the Job built from the Job
/// Template alone, and every Step's `states`, after §7.4.1 steps 1–7:
/// the attached Environments before the Job Template's own, each Step's
/// values, Environments and statuses, then the `WRAP_ACTIONS` single-layer
/// rule over each Step's final set (RFC 0008, step 7) and each Step's
/// combined host requirements (§3.3.3, step 8). Every error in `staged` is
/// reported in one `ModelValidation` error ([`StagedErrors::finish`]); the
/// caller limits only when there is no other.
pub(crate) fn created_job(
    sub: &super::Submission<'_>,
    mut job: job::Job,
    mut states: Vec<StepState<'_>>,
    mut staged: StagedErrors,
    warnings: Vec<SubmissionWarning>,
) -> Result<CreatedJob, ModelError> {
    // The caller limits abort job creation alone, and only when no other
    // error was found, so they are reported after every other check.
    let limits = super::check_caller_limits(&job.steps, job.job_environments.as_deref(), sub.ctx);
    let mut environments: Vec<job::Environment> = sub.candidates[..sub.attached.len()]
        .iter()
        .map(|c| {
            let symtab = if c.ctx.profile.has_extension(ModelExtension::Expr) {
                &sub.expr_symtab
            } else {
                &sub.default_symtab
            };
            super::convert_environment_with_symtab(c.environment, Some(symtab))
        })
        .collect();
    environments.extend(job.job_environments.take().unwrap_or_default());
    debug_assert_eq!(environments.len(), sub.candidates.len());
    for (step, state) in job.steps.iter_mut().zip(&mut states) {
        // The values in the Job's Environment order.
        let values: Vec<_> = state
            .envs
            .iter_mut()
            .filter_map(|e| e.values.take())
            .collect();
        step.environment_parameters = (!values.is_empty()).then_some(values);
        let entered = || {
            sub.candidates
                .iter()
                .enumerate()
                .filter(|(c, _)| state.enters(*c))
        };
        step.environments = (entered().count() < sub.candidates.len()).then(|| {
            entered()
                .map(|(_, c)| job::EnvironmentRef {
                    document: c.document.clone(),
                    environment: c.environment.name.clone(),
                })
                .collect()
        });
    }
    check_wrap_layers(sub, &states, &mut staged);
    super::host_requirements::combine_step_host_requirements(
        &mut job,
        sub,
        &mut states,
        &mut staged,
    );
    staged.finish(sub.model())?;
    limits?;

    job.job_environments = (!environments.is_empty()).then_some(environments);
    let (environment_statuses, discarded_host_requirements): (Vec<_>, Vec<_>) = states
        .into_iter()
        .map(|state| step_statuses(sub, state))
        .unzip();
    Ok(CreatedJob {
        job,
        environment_documents: sub.candidates.iter().map(|c| c.document.clone()).collect(),
        warnings,
        environment_statuses,
        discarded_host_requirements,
    })
}

/// The scope an Environment of the Job has, from its document.
fn scope_of(document: &job::Document) -> EnvironmentScope {
    if document.is_job_template() {
        EnvironmentScope::Job
    } else {
        EnvironmentScope::Attached
    }
}

/// What one Step of `sub` reports in a [`CreatedJob`]: every Environment it
/// considered, with its status, and its discarded host requirements.
fn step_statuses(
    sub: &super::Submission<'_>,
    state: StepState<'_>,
) -> (StepEnvironmentStatuses, Vec<DiscardedHostRequirement>) {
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
                name: c.environment.name.clone(),
                document: c.document.clone(),
                scope: scope_of(&c.document),
                status,
                exclusive_group: c.environment.exclusive_group.clone(),
                superseded_by: decided.superseded_by.map(|w| {
                    let winner = &sub.candidates[w];
                    SupersedingEnvironment {
                        name: winner.environment.name.clone(),
                        document: winner.document.clone(),
                        scope: scope_of(&winner.document),
                    }
                }),
            })
        });
    let step = state
        .template
        .step_environments
        .iter()
        .flatten()
        .zip(&state.step_environments)
        .map(|(env, enabled)| StepEnvironmentStatus {
            name: env.name.clone(),
            document: job::Document::JobTemplate,
            scope: EnvironmentScope::Step,
            status: match enabled {
                Some(true) => EnvironmentStatus::Entered,
                Some(false) => EnvironmentStatus::Disabled,
                None => EnvironmentStatus::Undetermined,
            },
            // Template validation rejects `exclusiveGroup` on a
            // `stepEnvironments` entry, so none is superseded.
            exclusive_group: None,
            superseded_by: None,
        });
    (
        StepEnvironmentStatuses {
            environments: attached_and_job.chain(step).collect(),
            not_found: state.not_found,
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

/// The `WRAP_ACTIONS` single-layer rule (RFC 0008) over each Step's final
/// Environment set (§7.4.1 step 7): the Environments of the Job its
/// Sessions enter and its own Step Environments, as §7.4.1 step 6 leaves
/// them. Template validation checks the Job Template's own layers that are
/// certainly entered (§7.6 rule 5); this check also covers an `enableIf`
/// that is not known there and the attached Environments. Before the Job
/// is created ([`check_environment_templates`]) it counts only the layers
/// that are certainly entered. Steps with the same layers get one error,
/// filed under the first.
fn check_wrap_layers(
    sub: &super::Submission<'_>,
    states: &[StepState<'_>],
    staged: &mut StagedErrors,
) {
    // A stopped Step enters no Environment for the rule, so it neither
    // joins nor heads a group.
    let steps = states.iter().filter(|state| !state.stopped).map(|state| {
        // By `(document, name)`, as a Step's `environments` names them.
        let enters = |cand: &super::Candidate<'_>| {
            sub.candidates.iter().enumerate().any(|(d, other)| {
                state.enters(d)
                    && other.document == cand.document
                    && other.environment.name == cand.environment.name
            })
        };
        let mut layers: Vec<String> = sub
            .candidates
            .iter()
            .filter(|cand| cand.environment.defines_wrap_hooks() && enters(cand))
            .map(|cand| match &cand.document {
                job::Document::JobTemplate => format!("'{}'", cand.environment.name),
                other => format!("'{}' ({other})", cand.environment.name),
            })
            .collect();
        layers.extend(
            state
                .template
                .step_environments
                .iter()
                .flatten()
                .zip(&state.step_environments)
                .filter(|(env, enabled)| **enabled == Some(true) && env.defines_wrap_hooks())
                .map(|(env, _)| format!("'{}' (stepEnvironments)", env.name)),
        );
        (state.index, state.template.name.as_str(), layers)
    });
    report_wrap_layers(steps, |i, message| {
        staged
            .at(Stage::Step7, i, ANY)
            .add(&states[i].path, message);
    });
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
/// its later errors are not reported. `ctx` supplies the caller limits; the attachments are
/// checked under their own profiles. Returns the warnings, or one
/// `ModelValidation` error shaped as job creation's is. See
/// `specs/model/job-creation.md`, "check_environment_templates".
pub fn check_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Result<Vec<SubmissionWarning>, ModelError> {
    let (result, warnings, _) = known_steps(job_template, attached, ctx);
    result.map(|()| warnings)
}

/// What [`check_environment_templates`] knows, before any Job Parameter
/// value is, of each Step's Environments for a Job of `job_template` with
/// exactly `attached`: for each Step, index for index, every Environment it
/// may consider, with its status where that is certain and
/// [`EnvironmentStatus::Undetermined`] where it is decided only when the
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
    known_steps(job_template, attached, ctx).2
}

/// §7.4.1 steps 2–8 for every Step of `job_template` with `attached`, with
/// what is known before any Job Parameter value is: the errors, the
/// warnings and each Step's statuses.
fn known_steps(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> (
    Result<(), ModelError>,
    Vec<SubmissionWarning>,
    Vec<StepEnvironmentStatuses>,
) {
    let job_ctx = job_template
        .default_validation_context()
        .with_caller_limits(ctx.caller_limits.clone());
    let none = crate::types::JobParameterValues::new();
    let sub = super::Submission::known(job_template, attached, &none, &job_ctx);
    let mut staged = StagedErrors::default();
    let mut warnings = Vec::new();
    let envs = super::env_params::Environments {
        attached: Attachments::new(
            attached,
            &sub.candidates,
            sub.lists_env_params,
            &sub.default_symtab,
            staged.at(Stage::Validation, ANY, 0),
            &mut warnings,
        ),
        job: super::env_params::job_environments(&sub, staged.at(Stage::Validation, 0, 0)),
    };
    let states: Vec<StepState<'_>> = job_template
        .steps
        .iter()
        .enumerate()
        .map(|(i, st)| {
            let mut state =
                StepState::new(&sub, i, st, openjd_expr::SymbolTable::new(), Vec::new());
            super::take_steps(&sub, &envs, &mut state, &mut staged, &mut warnings);
            state
        })
        .collect();
    super::env_params::report_shared_errors(&sub, &envs, &states, &mut staged);
    check_wrap_layers(&sub, &states, &mut staged);
    // Job creation skips the requirements of an Environment that declares
    // parameters and has no values for the Step (§3.3.3): one an ambiguous
    // entry may name, and a Job Environment whose name an earlier one has
    // when that one, whose values it is given, has none; and of one whose
    // `enableIf` is not evaluated, whose values fail, and which that
    // `enableIf` decides once they are fixed.
    let declares = |c: usize| envs.get(c).declares_parameters();
    let skipped = |s: usize, c: usize| {
        let state = &states[s];
        let first = envs.reached_as(c);
        let has_values =
            first == c || state.enters(first) && declares(first) && !state.not_evaluated(first);
        state.not_evaluated(c) || declares(c) && (state.named_ambiguously(c) || !has_values)
    };
    super::host_requirements::check_literal_combinations(
        job_template,
        &sub.candidates,
        |s, c| states[s].enters(c) && !skipped(s, c),
        &sub.job_path,
        &job_ctx,
        sub.budgets,
        staged.at(Stage::Step8, ANY, 0),
    );
    let result = staged.finish(sub.model());
    let statuses = states
        .into_iter()
        .map(|mut state| {
            // A stopped Step has no fixed set of Environments, so nothing
            // about one it considers is certain.
            if state.stopped {
                for env in &mut state.envs {
                    if env.status.is_some() {
                        env.status = Some(EnvironmentStatus::Undetermined);
                        env.superseded_by = None;
                    }
                }
                state.step_environments.fill(None);
            }
            step_statuses(&sub, state).0
        })
        .collect();
    (result, warnings, statuses)
}
