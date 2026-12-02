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

use std::collections::{HashMap, HashSet};

use openjd_expr::ExprValue;

use crate::error::{path_field, path_to_string, ModelError, PathElement, ValidationErrors};
use crate::job;
use crate::template::{EnvironmentTemplate, JobTemplate};
use crate::types::{ModelExtension, ValidationContext};

use super::env_params::{DeclaringEnvironment, ResolvePolicy, StepState};
use super::staged::{Stage, StagedErrors, NO_SINGLE_INDEX};
use crate::job::{
    EnvironmentScope, EnvironmentStatus, StepEnvironmentStatus, StepEnvironmentStatuses,
    SupersedingEnvironment,
};
use crate::template::validate_v2023_09::env_params::{EntryNames, EntryTarget};
use crate::template::validate_v2023_09::helpers::capped_name_list;
use crate::template::validate_v2023_09::wrap_actions::report_wrap_layers;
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
/// implicitly"). Template validation reports its warnings, such as RFC
/// 0011's null-discard warning, with the same type (see
/// [`decode_job_template_with_warnings`](crate::template::parse::decode_job_template_with_warnings)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmissionWarning {
    /// Where the condition is: relative to the Job Template when no
    /// Environment Template is attached, and otherwise starting with the
    /// document (`JobTemplate`, `EnvironmentTemplate[i]`, or the
    /// attachment's label). A template validation warning's path is
    /// relative to the Job Template.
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
    /// Each entry also says whether it is for an ambiguous name (§3.2.1
    /// item 3) rather than for a Job Environment's name (item 4).
    unreachable_required: Vec<(usize, Vec<PathElement>, String, bool)>,
    /// With `CONTROL_FLOW`, the attachments whose parameters no Step can
    /// supply because their name is ambiguous (§3.2.1 item 3), and not also
    /// a Job Environment's (item 4), each with the error a Step it applies
    /// to gets, at the Step's path. That is a constraint 7 error of the
    /// Step, so it is part of its Environment selection (RFC 0011
    /// `<Environment>` item 3), and
    /// [`report_unreachable`](Self::report_unreachable) leaves out the
    /// attachment-level error. Empty without `CONTROL_FLOW`.
    ambiguous_required: HashMap<usize, String>,
    /// Whether the Job Template lists `CONTROL_FLOW`.
    control_flow: bool,
}

impl<'a> Attachments<'a> {
    /// Index `attached`, reporting the attachment-level conditions: an
    /// attachment named like a Job Environment (a warning when the Job
    /// Template lists `ENV_PARAMS`, `job_lists_env_params`, since only
    /// then could an entry have named it; and an error when it has
    /// parameters without a `default`), an ambiguous name with such
    /// parameters that is not also a Job Environment's name, and every
    /// literal `default` that fails its checks (§4.5 item 2). With
    /// `CONTROL_FLOW` (`control_flow`), the per-Step form of the ambiguous
    /// name's error is kept too
    /// ([`ambiguous_required`](Self::ambiguous_required)).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        attached: &'a [AttachedEnvironmentTemplate<'a>],
        candidates: &'a [super::Candidate<'a>],
        job_lists_env_params: bool,
        control_flow: bool,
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
        let mut ambiguous_required = HashMap::new();
        // How the messages below say the attachment applies to the Steps
        // (§3.2 constraint 7): whatever its `enableIf` or `exclusiveGroup`,
        // since no entry can decline it.
        let entered = |env: &crate::template::Environment| match env.activation() {
            EnvironmentActivation::ByDefault
                if env.enable_if.is_some() || env.effective_exclusive_group().is_some() =>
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
                    && env.applies(!pre_extension, KnownEntry::Absent)
                        == KnownApplicability::Applies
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
                        false,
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
            if required.is_empty()
                || declaring[doc].applies(KnownEntry::Absent) != KnownApplicability::Applies
            {
                continue;
            }
            if control_flow {
                ambiguous_required.insert(
                    doc,
                    format!(
                        "Environment '{}' ({}) applies to this Step, and it is defined by {} \
                         attached Environment Templates ({}), so no enabled 'environment:' \
                         dependency can reach it (Template Schemas §3.2.1 item 3). It has \
                         parameters without a default that the Step cannot supply: {} (§3.2 \
                         constraint 7).{}",
                        env.name,
                        doc_names[doc],
                        others.len(),
                        capped_name_list(
                            others.iter().map(|d| doc_names[*d].as_str()),
                            others.len()
                        ),
                        capped_name_list(required.iter().copied(), required.len()),
                        if env.activation() == EnvironmentActivation::ByDefault {
                            " A disabled 'environment:' dependency of the Step can decline it."
                        } else {
                            ""
                        }
                    ),
                );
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
                            if env.enable_if.is_some()
                                || env.effective_exclusive_group().is_some() =>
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
                true,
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
            ambiguous_required,
            control_flow,
        }
    }

    /// With `CONTROL_FLOW`, the constraint 7 error a Step that attachment
    /// `doc` applies to gets when its name is ambiguous and it has
    /// parameters without a `default` ([`ambiguous_required`](Self::ambiguous_required));
    /// `None` otherwise, and for any index past the attachments.
    pub(crate) fn ambiguous_required(&self, doc: usize) -> Option<&str> {
        self.ambiguous_required.get(&doc).map(String::as_str)
    }

    /// Report the attachment-level error of each unreachable attachment
    /// with `activation: ALWAYS` or `BY_DEFAULT` and parameters without a
    /// `default` (see
    /// [`unreachable_required`](Self::unreachable_required)) for which
    /// `applies(doc)` holds: it applies to some Step that is not stopped
    /// (§3.2 constraint 7). With `CONTROL_FLOW`, the error for an
    /// ambiguous name (§3.2.1 item 3) is left out: it is filed per Step
    /// instead ([`ambiguous_required`](Self::ambiguous_required)). Each goes
    /// to `add` with the attachment's index, its path and its message.
    pub(crate) fn report_unreachable(
        &self,
        mut add: impl FnMut(usize, &[PathElement], String),
        applies: impl Fn(usize) -> bool,
    ) {
        for (doc, path, message, ambiguous) in &self.unreachable_required {
            if self.control_flow && *ambiguous {
                continue;
            }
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

/// The constraint 7 reason for attached Environments, which completes
/// [`missing_parameters_message`](crate::template::validate_v2023_09::env_params::missing_parameters_message).
pub(crate) const EVERY_ATTACHED_ENVIRONMENT: &str =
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
) -> Result<job::Job, ModelError> {
    // The caller limits abort job creation alone, and only when no other
    // error was found, so they are reported after every other check.
    let limits =
        super::check_caller_limits(&job.steps, job.job_environments.as_deref(), true, sub.ctx);
    let environments = combined_environments(sub, job.job_environments.take());
    for (step, state) in job.steps.iter_mut().zip(&mut states) {
        set_step_environments(sub, step, state);
    }
    check_wrap_layers(sub, &states, |_| true, &mut staged);
    super::host_requirements::combine_step_host_requirements(
        &mut job.steps,
        sub,
        &mut states,
        &mut staged,
        None,
    );
    staged.finish(sub.model_name())?;
    limits?;

    job.job_environments = (!environments.is_empty()).then_some(environments);
    job.job_environment_documents = (!sub.attached.is_empty())
        .then(|| sub.candidates.iter().map(|c| c.document.clone()).collect());
    let any_lists_env_params = sub.lists_env_params
        || sub.attached.iter().any(|a| {
            a.template
                .profile()
                .has_extension(ModelExtension::EnvParams)
        });
    for (step, state) in job.steps.iter_mut().zip(states) {
        let (statuses, discarded) = step_statuses(sub, state);
        step.entered_job_environments = entered_job_environments(&statuses, sub.candidates.len());
        step.environment_statuses = any_lists_env_params.then_some(statuses);
        step.discarded_host_requirements = discarded;
    }
    Ok(job)
}

/// One Step's [`job::Step::entered_job_environments`], from its `statuses`:
/// the `Entered` Environments of the Job (attached and Job Template ones),
/// in order, or `None` when that is all `job_environment_count` of them.
fn entered_job_environments(
    statuses: &job::StepEnvironmentStatuses,
    job_environment_count: usize,
) -> Option<Vec<job::EnvironmentRef>> {
    let entered: Vec<job::EnvironmentRef> = statuses
        .environments
        .iter()
        .filter(|s| s.scope != EnvironmentScope::Step)
        .filter(|s| s.status == EnvironmentStatus::Entered)
        .map(|s| job::EnvironmentRef {
            document: s.document.clone(),
            environment: s.environment.clone(),
        })
        .collect();
    (entered.len() < job_environment_count).then_some(entered)
}

/// The Job's Environments: the attached ones, in the scheduler's order,
/// before the Job Template's own (`own`), which is the Job's Environment
/// order (§1.1 item 7).
pub(super) fn combined_environments(
    sub: &super::Submission<'_>,
    own: Option<Vec<job::Environment>>,
) -> Vec<job::Environment> {
    let mut environments: Vec<job::Environment> = sub.candidates[..sub.attached.len()]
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
    environments.extend(own.unwrap_or_default());
    debug_assert_eq!(environments.len(), sub.candidates.len());
    environments
}

/// Set `step`'s `environment_parameters` (its checked values, taken from
/// `state`, in the Job's Environment order) and `environments` (the Job's
/// Environments its Sessions enter, or `None` when they enter every one).
pub(super) fn set_step_environments(
    sub: &super::Submission<'_>,
    step: &mut job::Step,
    state: &mut StepState<'_>,
) {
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
    step.entered_job_environments = (entered().count() < sub.candidates.len()).then(|| {
        entered()
            .map(|(_, c)| job::EnvironmentRef {
                document: c.document.clone(),
                environment: c.environment.name.clone(),
            })
            .collect()
    });
}

/// The scope an Environment of the Job has, from its document.
fn scope_of(document: &job::Document) -> EnvironmentScope {
    if document.is_job_template() {
        EnvironmentScope::Job
    } else {
        EnvironmentScope::Attached
    }
}

/// What job creation decided about one Step of `sub`: every Environment it
/// considered, with its status, and its discarded host requirements.
pub(super) fn step_statuses(
    sub: &super::Submission<'_>,
    state: StepState<'_>,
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
        .template
        .step_environments
        .iter()
        .flatten()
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

/// The `WRAP_ACTIONS` single-layer rule (RFC 0008) over each Step's final
/// Environment set (§7.4.1 step 7): the Environments of the Job its
/// Sessions enter and its own Step Environments, as §7.4.1 step 6 leaves
/// them. Template validation checks the Job Template's own layers that are
/// certainly entered (§7.6 rule 5); this check also covers an `enableIf`
/// that is not known there and the attached Environments. Before the Job
/// is created ([`check_environment_templates`]) it counts only the layers
/// that are certainly entered. Steps with the same layers get one error,
/// filed under the first of those `included` accepts (by Step index); a
/// Step it rejects is not checked.
fn check_wrap_layers(
    sub: &super::Submission<'_>,
    states: &[StepState<'_>],
    included: impl Fn(usize) -> bool,
    staged: &mut StagedErrors,
) {
    // A stopped Step enters no Environment for the rule, so it neither
    // joins nor heads a group, and neither does one `included` leaves out.
    let steps = states
        .iter()
        .filter(|state| !state.stopped && included(state.index))
        .map(|state| {
            let mut layers = job_wrap_layers(sub, state);
            layers.extend(
                state
                    .template
                    .step_environments
                    .iter()
                    .flatten()
                    .zip(&state.step_environments_enabled)
                    .filter(|(env, enabled)| **enabled == Some(true) && env.defines_wrap_hooks())
                    .map(|(env, _)| format!("'{}' (stepEnvironments)", env.name)),
            );
            (state.index, state.template.name.as_str(), layers)
        });
    // Which Environments a Step's Sessions enter depends on the Step, so no
    // layer is shared by all of them.
    report_wrap_layers(&[], steps, |i, message| {
        staged
            .at(Stage::Step7, i, NO_SINGLE_INDEX)
            .add(&states[i].path, message);
    });
}

/// The wrap-hook layers the Step of `state` enters from the Job's
/// Environments (the attachments and the Job Template's own), labelled as
/// the single-layer message names them.
pub(super) fn job_wrap_layers(sub: &super::Submission<'_>, state: &StepState<'_>) -> Vec<String> {
    // By `(document, name)`, as a Step's `environments` names them.
    let enters = |cand: &super::Candidate<'_>| {
        sub.candidates.iter().enumerate().any(|(d, other)| {
            state.enters(d)
                && other.document == cand.document
                && other.environment.name == cand.environment.name
        })
    };
    sub.candidates
        .iter()
        .filter(|cand| cand.environment.defines_wrap_hooks() && enters(cand))
        .map(|cand| wrap_layer_label(&cand.environment.name, &cand.document))
        .collect()
}

/// How the single-layer message names a Job Environment or an attached one.
fn wrap_layer_label(name: &str, doc: &job::Document) -> String {
    match doc {
        job::Document::JobTemplate => format!("'{name}'"),
        other => format!("'{name}' ({other})"),
    }
}

/// Whether `env` defines a wrap hook (RFC 0008).
fn environment_wraps(env: &job::Environment) -> bool {
    env.script
        .as_ref()
        .is_some_and(|s| s.actions.has_any_wrap_hook())
}

/// The single-layer rule's message for `step`, whose Sessions enter the
/// wrapping Job and attached Environments `layers` and its own Step
/// Environments: `None` when there is at most one layer.
pub(super) fn step_wrap_layers_error(mut layers: Vec<String>, step: &job::Step) -> Option<String> {
    layers.extend(
        step.step_environments
            .iter()
            .flatten()
            .filter(|env| environment_wraps(env))
            .map(|env| format!("'{}' (stepEnvironments)", env.name)),
    );
    (layers.len() > 1).then(|| wrap_layers_message(&layers))
}

/// The single-layer rule's message for one Step whose Sessions would enter
/// the wrapping Environments `layers` (two or more), as
/// [`report_wrap_layers`] words it.
pub(super) fn wrap_layers_message(layers: &[String]) -> String {
    let mut message = String::new();
    report_wrap_layers(&[], [(0, "", layers.to_vec())], |_, m| message = m);
    message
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
/// the attachments are checked under their own profiles. Returns the warnings, or one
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

/// With `CONTROL_FLOW` (RFC 0011 `<Environment>` item 3, "Before Job
/// creation"; Template Schemas §4 `CONTROL_FLOW` rule 3): the
/// `hostRequirements` of each Job Environment with an `exclusiveGroup` that
/// template validation leaves to job creation, since a Step not known to be
/// enabled may enter it ([`job_environment_value_deferred`]), when the
/// attachments show that it is not such a value after all: by the bullets
/// after Template Schemas §4 item 10, read for every Step whether or not it
/// has an error, a Step known to be enabled (`step_runs`) is known to enter
/// it, or no Step that is not known to be enabled may enter it, such as
/// when an attached member of its group that each such Step is known to
/// enter supersedes it. It is then checked as `ENV_PARAMS`
/// checks it, which is in full. `ENV_PARAMS` checks a grouped Job
/// Environment's non-literal `default`s before the Job is created only as
/// values Job creation may not evaluate, which template validation has
/// done, so this does not check them.
/// Filed after the Steps' errors of §7.4.1 step 5.
///
/// [`job_environment_value_deferred`]: crate::template::validate_v2023_09::format_strings::job_environment_value_deferred
fn check_grouped_job_environments(
    sub: &super::Submission<'_>,
    envs: &super::env_params::Environments<'_>,
    states: &[StepState<'_>],
    step_runs: &[bool],
    staged: &mut StagedErrors,
) {
    use crate::template::validate_v2023_09::format_strings as tvfs;
    let Some(known) = &sub.known else {
        return;
    };
    let attached = sub.attached.len();
    let attachment_enabled = |a: usize| known.attached.get(a).copied().flatten();
    // The bullets after §4 item 10, for every Step, with an error or not:
    // an attachment is known to be entered by the bullets other than the
    // `exclusiveGroup` one when it certainly applies to the Step (step 4)
    // and its `enableIf` is known to be `true`, and known not to be when its
    // `enableIf` is known to be `false`, or step 4 leaves it out or declines
    // it, or step 6 disables or supersedes it. (Step 6 is not taken for a
    // stopped Step, and leaves an attachment whose entry is not known
    // `Undetermined`, so its `enableIf` is read here.) A Job Environment is
    // read as template validation reads it, by `Environment::may_be_entered`.
    let attachment_entered = |state: &StepState<'_>, a: usize| {
        state.certainly_applies(a) && attachment_enabled(a) == Some(true)
    };
    let attachment_not_entered = |state: &StepState<'_>, a: usize| {
        attachment_enabled(a) == Some(false)
            || !matches!(
                state.envs[a].status,
                Some(EnvironmentStatus::Entered | EnvironmentStatus::NotKnown)
            )
    };
    // `k` has a group: the loop below takes only those.
    let in_group = |a: usize, k: usize| {
        envs.get(a).env.effective_exclusive_group() == envs.job[k].env.effective_exclusive_group()
    };
    // Whether the Step may enter Job Environment `k`: by the Job Template,
    // and unless an attachment of its group is known to be entered.
    let may_enter = |state: &StepState<'_>, k: usize| {
        tvfs::step_may_enter_job_environment(
            sub.job_template,
            &known.enable_ifs,
            k,
            state.index,
            state.template,
        ) && !(0..attached).any(|a| in_group(a, k) && attachment_entered(state, a))
    };
    // Whether the Step is known to enter Job Environment `k`: by the other
    // bullets, and every earlier member of its group, attached or not, is
    // known not to be entered by them. (One known not to be entered only by
    // the `exclusiveGroup` bullet has an earlier member that is known to be
    // entered, which already makes `k` not known to be entered.)
    let known_to_enter = |state: &StepState<'_>, k: usize| {
        let jt = sub.job_template;
        let job_envs = jt.job_environments.as_deref().unwrap_or(&[]);
        tvfs::known_to_enter_before_groups(jt, &known.enable_ifs, k, state.index, state.template)
            && (0..attached).all(|a| !in_group(a, k) || attachment_not_entered(state, a))
            && (0..k).all(|e| {
                job_envs[e].effective_exclusive_group() != job_envs[k].effective_exclusive_group()
                    || !job_envs[e].may_be_entered(
                        known.enable_ifs.job_environment(e),
                        known.enable_ifs.entry_in_step(
                            state.index,
                            state.template,
                            &job_envs[e].name,
                        ),
                    )
            })
    };
    for k in 0..envs.job.len() {
        if envs.job[k].env.effective_exclusive_group().is_none()
            || !tvfs::job_environment_value_deferred(sub.job_template, &known.enable_ifs, k, None)
        {
            continue;
        }
        let known_enters = states
            .iter()
            .zip(step_runs)
            .any(|(state, runs)| *runs && known_to_enter(state, k));
        let may = states
            .iter()
            .zip(step_runs)
            .any(|(state, runs)| !runs && may_enter(state, k));
        if known_enters || !may {
            let found = tvfs::check_job_environment_host_requirements(sub.job_template, sub.ctx, k);
            staged
                .at(Stage::Step5, NO_SINGLE_INDEX, 0)
                .extend_remapped(found, |p| [sub.job_path.as_slice(), p].concat());
        }
    }
}

/// What [`check_environment_templates`] knows, before any Job Parameter
/// value is, of each Step's Environments for a Job of `job_template` with
/// exactly `attached`: for each Step, index for index (with `CONTROL_FLOW`, in
/// [`JobTemplate::step_templates`] order, a loop's body Steps included), every Environment it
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
    let sub = super::Submission::before_job_creation(job_template, attached, &none, &job_ctx);
    let mut staged = StagedErrors::default();
    let mut warnings = Vec::new();
    let envs = super::env_params::Environments {
        attached: Attachments::new(
            attached,
            &sub.candidates,
            sub.lists_env_params,
            sub.control_flow,
            &sub.default_symtab,
            staged.at(Stage::Validation, NO_SINGLE_INDEX, 0),
            &mut warnings,
        ),
        job: super::env_params::job_environments(&sub, staged.at(Stage::Validation, 0, 0)),
    };
    // CONTROL_FLOW (RFC 0011 `<Environment>` item 3): the checks whose
    // outcome depends on whether a Step runs are made here only for a Step
    // known to be enabled (Template Schemas §7.6 rule 5), and otherwise in
    // its Environment selection, at job creation or later. Every Step is
    // known to be enabled without CONTROL_FLOW.
    let step_runs: Vec<bool> = (0..job_template.step_templates().count())
        .map(|i| {
            sub.known
                .as_ref()
                .is_none_or(|k| k.enable_ifs.step_known_enabled(i))
        })
        .collect();
    let mut not_run = HashSet::new();
    let mut kept_warnings = Vec::new();
    let states: Vec<StepState<'_>> = job_template
        .step_templates()
        .enumerate()
        .map(|(i, st)| {
            let path = sub.job_path.iter().cloned().chain(st.path()).collect();
            let mut state = StepState::new(
                &sub,
                i,
                st.step,
                path,
                openjd_expr::SymbolTable::new(),
                Vec::new(),
            );
            let mut step_warnings = Vec::new();
            super::take_job_creation_steps(
                &sub,
                &envs,
                &mut state,
                &mut staged,
                &mut step_warnings,
            );
            // A Step's entry warnings are part of its Environment selection.
            if step_runs[i] {
                kept_warnings.extend(step_warnings);
            } else {
                not_run.insert(i);
            }
            state
        })
        .collect();
    warnings.extend(kept_warnings);
    if sub.control_flow {
        check_grouped_job_environments(&sub, &envs, &states, &step_runs, &mut staged);
    }
    super::env_params::report_shared_errors(&sub, &envs, &states, &mut staged);
    // The rule is checked for a Step known to be enabled only (RFC 0011
    // `<Environment>` item 3), so a Step that is not neither joins a group
    // nor heads one, whose error its own Step's drop would then take.
    check_wrap_layers(&sub, &states, |i| step_runs[i], &mut staged);
    // Job creation skips the requirements of an Environment that declares
    // parameters and has no values for the Step (§3.3.3): one an ambiguous
    // entry may name, and a Job Environment whose name an earlier one has
    // when that one, whose values it is given, has none; and of one whose
    // `enableIf` is not evaluated, whose values fail, and which that
    // `enableIf` decides once they are fixed.
    let declares = |c: usize| envs.get(c).declares_parameters();
    let skipped = |s: usize, c: usize| {
        let state = &states[s];
        let first = envs.reached_environment(c);
        let has_values = first == c
            || state.enters(first) && declares(first) && !state.enable_if_not_evaluated(first);
        state.enable_if_not_evaluated(c)
            || declares(c) && (state.named_ambiguously(c) || !has_values)
    };
    super::host_requirements::check_literal_combined_host_requirements(
        job_template,
        &sub.candidates,
        |s, c| step_runs[s] && states[s].enters(c) && !skipped(s, c),
        &sub.job_path,
        &job_ctx,
        sub.budgets,
        staged.at(Stage::Step8, NO_SINGLE_INDEX, 0),
    );
    staged.drop_steps(&not_run);
    let result = staged.finish(sub.model_name());
    let statuses = states
        .into_iter()
        .map(|mut state| {
            // A stopped Step has no fixed set of Environments, so nothing
            // about one it considers is certain.
            if state.stopped {
                for env in &mut state.envs {
                    if env.status.is_some() {
                        env.status = Some(EnvironmentStatus::NotKnown);
                    }
                }
                state.step_environments_enabled.fill(None);
            }
            step_statuses(&sub, state).0
        })
        .collect();
    (result, warnings, statuses)
}
