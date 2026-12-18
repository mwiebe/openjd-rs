// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Attaching Environment Templates to a Job (Template Schemas §7.4), and
//! resolving `environment:` entries against them (`ENV_PARAMS`, §3.2.1
//! "Resolving External Environments").
//!
//! A submission combines one Job Template with zero or more Environment
//! Templates that the scheduler attaches, in the scheduler's order
//! ([`AttachedEnvironmentTemplate`]). Each attachment's `environment` is an
//! Environment of the Job, before the Job Template's `jobEnvironments` in
//! the Job's Environment order (§1.1 item 7). Job creation resolves each
//! Step's `environment:` entries by name, a `jobEnvironments` entry first
//! and then the attachments ([`EntryTarget`]), and reports what the
//! attachments alone decide ([`Attachments`]); every other rule is that of
//! every Environment of the Job, in `env_params.rs`.
//!
//! [`check_environment_templates`] takes the same steps before any Job
//! Parameter value is known, and reports what is then certain, with the
//! conditions a submission should be warned about
//! ([`SubmissionWarning`]); [`known_environment_statuses`] gives the
//! statuses it knows.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::error::{path_field, path_to_string, ModelError, PathElement, ValidationErrors};
use crate::job;
use crate::template::validate_v2023_09::helpers::{capped_name_list, steps_phrase};
use crate::template::{
    self, EnvironmentActivation, EnvironmentTemplate, JobTemplate, KnownApplicability,
};
use crate::types::{JobParameterValues, ValidationContext};

use super::env_params::StepState;
use super::staged::{Stage, StagedErrors};

/// One Environment Template attached to a submission, with an optional
/// label naming the document in messages.
///
/// Without a label the document is named `EnvironmentTemplate[i]`, its
/// 0-based attachment index. A label, typically the file path the template
/// was read from, replaces that name, so an error path reads
/// `conda.yaml -> environment` instead of
/// `EnvironmentTemplate[0] -> environment`.
///
/// Job creation, [`check_environment_templates`],
/// [`preprocess_job_parameters`](crate::preprocess_job_parameters) and
/// [`merge_job_parameter_definitions`](crate::merge_job_parameter_definitions)
/// reject a label that could not name its document unambiguously, before any
/// other check: one longer than
/// [`MAX_LABEL_LEN`](Self::MAX_LABEL_LEN) bytes; an empty one; one with a
/// character that is not printable ([`openjd_expr::is_printable`]: Unicode
/// general categories `C*`, which are control, format, private-use and
/// unassigned code points, and `Z*`, the separators, other than U+0020
/// SPACE); one that starts or ends with a space or `->`, or contains ` -> `
/// (which separate the elements of an error path); `JobTemplate`; another
/// attachment's label; and `EnvironmentTemplate[j]`, the positional name of
/// another attachment `j` that has no label. Labels are caller-trusted queue
/// configuration, so look-alike characters, such as confusables and
/// `Default_Ignorable_Code_Point` fillers (U+3164 HANGUL FILLER), are
/// accepted.
#[derive(Debug, Clone, Copy)]
pub struct AttachedEnvironmentTemplate<'a> {
    /// The decoded, validated template.
    pub template: &'a EnvironmentTemplate,
    /// How to name this document in messages; `None` for the positional
    /// default.
    pub label: Option<&'a str>,
}

impl<'a> AttachedEnvironmentTemplate<'a> {
    /// The longest label, in bytes, that job creation accepts.
    ///
    /// Long enough for a file path relative to a queue's configuration, or
    /// most absolute ones (Windows' classic `MAX_PATH` is 260 characters).
    /// A label is copied into each Step's status row, `superseded_by`,
    /// values entry and discarded requirement for its document, and into
    /// messages, so without a cap the size of a Job and of its errors grows
    /// as Steps times attachments times label length.
    pub const MAX_LABEL_LEN: usize = 1024;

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

    /// Whether job creation accepts `label` on its own: every rule of the
    /// type's documentation except the two that depend on the other
    /// attachments, which a caller checks across its attachments: another
    /// attachment's label, and `EnvironmentTemplate[j]`, the positional
    /// name of another attachment `j` that has no label.
    #[must_use]
    pub fn is_valid_label(label: &str) -> bool {
        label_problem(label, 0, &[]).is_none()
    }
}

impl<'a> From<&'a EnvironmentTemplate> for AttachedEnvironmentTemplate<'a> {
    fn from(template: &'a EnvironmentTemplate) -> Self {
        Self::new(template)
    }
}

/// A condition of a submission that does not reject it but that its author
/// should hear about, which [`check_environment_templates`] reports: an
/// attached Environment named like a `jobEnvironments` entry (Template
/// Schemas §3.2.1 item 4) or like a `stepEnvironments` entry of a Step
/// (item 5), which no `environment:` entry of the Job Template, or of that
/// Step, can reach, the conditions §3.2.1 says an implementation should
/// warn of; and an enabled optional entry that names no Environment, which
/// has no effect (item 2 says only that it is ignored). Job creation
/// reports none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmissionWarning {
    /// Where the condition is: relative to the Job Template when no
    /// Environment Template is attached, and otherwise starting with the
    /// document (`JobTemplate`, the attachment's label, or
    /// `EnvironmentTemplate[i]`), as an error path does.
    pub path: Vec<PathElement>,
    /// What the condition is.
    pub message: String,
}

/// `path: message`, as an error is written.
impl std::fmt::Display for SubmissionWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", path_to_string(&self.path), self.message)
    }
}

/// Check the labels of `attached`
/// ([`AttachedEnvironmentTemplate`]), in attachment order: the first one
/// that could not name its document unambiguously is a
/// `ModelError::DecodeValidation`, the form of the job-creation pipeline's
/// other caller-argument errors (`preprocess_job_parameters`' template
/// directory), naming the attachment by its index. `create_job`,
/// `check_environment_templates`, `preprocess_job_parameters` and
/// `merge_job_parameter_definitions` each call it before any other check,
/// so a label fails the same way in all four.
pub(super) fn check_labels(attached: &[AttachedEnvironmentTemplate<'_>]) -> Result<(), ModelError> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (i, att) in attached.iter().enumerate() {
        let Some(label) = att.label else {
            continue;
        };
        let problem = label_problem(label, i, attached).or_else(|| {
            seen.get(label)
                .map(|j| format!("is '{label}', the label of attached Environment Template {j}"))
        });
        if let Some(problem) = problem {
            return Err(ModelError::DecodeValidation(format!(
                "The label of attached Environment Template {i} {problem}."
            )));
        }
        seen.insert(label, i);
    }
    Ok(())
}

/// What is wrong with `label`, the label of attachment `index` of
/// `attached`, on its own: `None` when it can name its document. The
/// length is checked first, so the other checks read at most
/// [`MAX_LABEL_LEN`](AttachedEnvironmentTemplate::MAX_LABEL_LEN) bytes.
///
/// A label is text a reader takes for the document's name, so every
/// character in it must be printable ([`openjd_expr::is_printable`], Python's
/// `str.isprintable`): not control (Unicode general category `Cc`, which
/// includes U+0085), format (`Cf`, such as U+200B ZERO WIDTH SPACE and U+202E
/// RIGHT-TO-LEFT OVERRIDE), private use (`Co`), unassigned (`Cn`) or a
/// separator (`Zs`, `Zl`, `Zp`) other than U+0020 SPACE, which may not start
/// or end it. Nor may it start or end with `->`, or contain ` -> `, which
/// separate the elements of an error path. The message names the first such
/// character by its code point, as a `control` character (`Cc`), a
/// `separator` (`Zs`, `Zl`, `Zp`), or otherwise a `non-printable` character
/// (`Cf`, `Co`, `Cn`). Labels are caller-trusted queue configuration:
/// look-alike characters, such as confusables and
/// `Default_Ignorable_Code_Point` fillers (U+3164 HANGUL FILLER), are
/// accepted.
fn label_problem(
    label: &str,
    index: usize,
    attached: &[AttachedEnvironmentTemplate<'_>],
) -> Option<String> {
    let max = AttachedEnvironmentTemplate::MAX_LABEL_LEN;
    if label.len() > max {
        return Some(format!(
            "is {} bytes long, more than the limit of {max} bytes",
            label.len()
        ));
    }
    if label.is_empty() {
        return Some("is empty".to_string());
    }
    let character = |kind: &str, c: char| {
        Some(format!(
            "contains the {kind} character U+{:04X}",
            u32::from(c)
        ))
    };
    if let Some(c) = label.chars().find(|c| !openjd_expr::is_printable(*c)) {
        // `is_control` is exactly `Cc`, and `is_whitespace` (`White_Space`)
        // outside `Cc` exactly `Zs`, `Zl` and `Zp`, of Rust's Unicode
        // version, which is not the crate tables' 16.0.0: openjd-expr's
        // `nonprintable_is_exactly_the_c_and_z_categories` checks that they
        // agree for every `char`.
        let kind = if c.is_control() {
            "control"
        } else if c.is_whitespace() {
            "separator"
        } else {
            "non-printable"
        };
        return character(kind, c);
    }
    if label.starts_with(' ') || label.ends_with(' ') {
        return Some("starts or ends with a space".to_string());
    }
    if label.contains(" -> ") {
        return Some("contains ' -> ', which separates the elements of an error path".to_string());
    }
    if label.starts_with("->") || label.ends_with("->") {
        return Some(
            "starts or ends with '->', which separates the elements of an error path".to_string(),
        );
    }
    if label == "JobTemplate" {
        return Some("is 'JobTemplate', the name of the Job Template in error paths".to_string());
    }
    // `EnvironmentTemplate[j]` names attachment `j` only when `j` has no
    // label; any other spelling, such as `EnvironmentTemplate[01]`, names
    // no document.
    let positional = label
        .strip_prefix("EnvironmentTemplate[")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|digits| digits.parse::<usize>().ok())
        .filter(|j| {
            *j != index
                && attached.get(*j).is_some_and(|a| a.label.is_none())
                && label == format!("EnvironmentTemplate[{j}]")
        });
    positional.map(|j| {
        format!("is '{label}', the name of attached Environment Template {j} without a label")
    })
}

/// The document of attachment `index`, as statuses and values name it.
pub(super) fn attached_document(
    index: usize,
    attached: &AttachedEnvironmentTemplate<'_>,
) -> job::Document {
    job::Document::EnvironmentTemplate {
        index,
        label: attached.label.map(str::to_string),
    }
}

/// The path prefix naming attachment `index` in error paths: its label,
/// or `EnvironmentTemplate[i]`.
pub(super) fn attached_path(
    index: usize,
    attached: &AttachedEnvironmentTemplate<'_>,
) -> Vec<PathElement> {
    match attached.label {
        Some(label) => vec![PathElement::Field(label.to_string())],
        None => vec![
            PathElement::Field("EnvironmentTemplate".to_string()),
            PathElement::Index(index),
        ],
    }
}

/// What an `environment:` entry's name refers to (§3.2.1): an index into
/// the Environments of the Job ([`Submission::candidates`](super::Submission::candidates)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryTarget {
    /// The first `jobEnvironments` entry of that name; it is never
    /// resolved against the attachments (§3.2.1, first paragraph).
    JobEnvironment(usize),
    /// The one attachment of that name (item 1).
    Attached(usize),
    /// Two or more attachments, in attachment order (item 3).
    Ambiguous(Vec<usize>),
    /// None (item 2).
    Absent,
}

impl EntryTarget {
    /// The Environments the entry refers to: one, several for a name two or
    /// more attachments define, or none.
    pub(crate) fn targets(&self) -> &[usize] {
        match self {
            Self::JobEnvironment(c) | Self::Attached(c) => std::slice::from_ref(c),
            Self::Ambiguous(many) => many,
            Self::Absent => &[],
        }
    }

    /// The one Environment the entry refers to, if it refers to exactly
    /// one.
    pub(crate) fn single(&self) -> Option<usize> {
        match self {
            Self::JobEnvironment(c) | Self::Attached(c) => Some(*c),
            Self::Ambiguous(_) | Self::Absent => None,
        }
    }
}

/// The attachments of a submission, set up for resolving `environment:`
/// entries against them and for the conditions they alone decide.
pub(crate) struct Attachments {
    /// How many there are; they are Environments `0..len` of the Job.
    len: usize,
    /// Each attachment's document name, for the lists of attachments in
    /// messages, which are capped like every list there, since labels are
    /// caller-supplied and may be long.
    doc_names: Vec<String>,
    /// Each `jobEnvironments` name's first entry, as an index into the
    /// Environments of the Job.
    job: HashMap<String, usize>,
    /// The attachments of each name, in attachment order.
    attached: HashMap<String, Vec<usize>>,
    /// Attachments no enabled entry can reach: every attachment when the
    /// Job Template does not list `ENV_PARAMS`, so it has no
    /// `environment:` entries (§3.2 item 3); else one named like a
    /// `jobEnvironments` entry (§3.2.1 item 4), which no entry reaches, or like another
    /// attachment (item 3), which only a disabled entry reaches, to decline
    /// it. Their missing parameters are not reported for each Step
    /// ([`missing_parameters`](Self::missing_parameters)), but once, at the
    /// attachment ([`unreachable_required`](Self::unreachable_required)).
    unreachable: HashSet<usize>,
    /// For each unreachable attachment that applies to a Step with no entry
    /// for it (`ALWAYS` or `BY_DEFAULT`) and has parameters without a
    /// `default`: the attachment, the path, and the message, which
    /// [`report_unreachable`](Self::report_unreachable) reports where it
    /// applies to some Step that is not stopped (§3.2 constraint 7). Each
    /// entry also says whether it is for an ambiguous name (§3.2.1 item 3)
    /// rather than for a Job Environment's name (item 4) or a Job Template
    /// that does not list `ENV_PARAMS`.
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

impl Attachments {
    /// Index the Environments of the Job, `candidates`, the first
    /// `attached` of which are the attachments, each with its document's
    /// name and whether that document lists `ENV_PARAMS`, in a Job
    /// Template that lists `ENV_PARAMS` exactly when `job_lists_env_params`,
    /// and `CONTROL_FLOW` exactly when `control_flow`, which also keeps the
    /// per-Step form of an ambiguous name's error
    /// ([`ambiguous_required`](Self::ambiguous_required)).
    pub(crate) fn new(
        candidates: &[super::Candidate<'_>],
        attached: usize,
        job_lists_env_params: bool,
        control_flow: bool,
    ) -> Self {
        let (own, job_envs) = candidates.split_at(attached);
        let mut job = HashMap::new();
        for (k, c) in job_envs.iter().enumerate() {
            job.entry(c.environment.name.clone())
                .or_insert(attached + k);
        }
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (d, c) in own.iter().enumerate() {
            by_name
                .entry(c.environment.name.clone())
                .or_default()
                .push(d);
        }
        let doc_names: Vec<String> = own.iter().map(|c| c.document.to_string()).collect();
        let mut unreachable = HashSet::new();
        let mut unreachable_required = Vec::new();
        let mut ambiguous_required = HashMap::new();
        for (d, c) in own.iter().enumerate() {
            let env = c.environment;
            let same_name = &by_name[&env.name];
            let named_like_job = job.contains_key(&env.name);
            if job_lists_env_params && !named_like_job && same_name.len() < 2 {
                continue;
            }
            unreachable.insert(d);
            let required = required_names(env);
            if required.is_empty()
                || env.applies(c.lists_env_params, template::KnownEntry::Absent)
                    != KnownApplicability::Applies
            {
                continue;
            }
            let required_list = capped_name_list(required.iter().copied(), required.len());
            let path = path_field(&c.path, "envParameterDefinitions");
            let ambiguous = job_lists_env_params && !named_like_job;
            if control_flow && ambiguous {
                ambiguous_required.insert(
                    d,
                    format!(
                        "Environment '{}' ({}) applies to this Step, and it is defined by {} \
                         attached Environment Templates ({}), so no enabled 'environment:' \
                         dependency can reach it (Template Schemas §3.2.1 item 3). It has \
                         parameters without a default that the Step cannot supply: \
                         {required_list} (§3.2 constraint 7).{}",
                        env.name,
                        doc_names[d],
                        same_name.len(),
                        capped_name_list(
                            same_name.iter().map(|d| doc_names[*d].as_str()),
                            same_name.len()
                        ),
                        if env.activation() == EnvironmentActivation::ByDefault {
                            " A disabled 'environment:' dependency of the Step can decline it."
                        } else {
                            ""
                        }
                    ),
                );
            }
            let message = if !job_lists_env_params {
                format!(
                    "Environment '{}' is attached to a Job Template that does not list \
                     ENV_PARAMS, so no 'environment:' dependency can reach it (Template Schemas \
                     §3.2 item 3), and it has parameters without a default that no Step can \
                     supply: {required_list}. {}, and the submission is rejected (§3.2.1).",
                    env.name,
                    applies_phrase(env, false)
                )
            } else if named_like_job {
                format!(
                    "Environment '{}' has the same name as a jobEnvironments entry of the Job \
                     Template, so no 'environment:' dependency can reach it (Template Schemas \
                     §3.2.1 item 4), and it has parameters without a default that no Step can \
                     supply: {required_list}. {}, and the submission is rejected (§3.2.1).",
                    env.name,
                    applies_phrase(env, false)
                )
            } else {
                format!(
                    "Environment '{}' is defined by {} attached Environment Templates ({}), so \
                     no enabled 'environment:' dependency can reach it (Template Schemas §3.2.1 \
                     item 3), and it has parameters without a default that no Step can supply: \
                     {required_list}. {}, and the submission is rejected (§3.2.1).",
                    env.name,
                    same_name.len(),
                    capped_name_list(
                        same_name.iter().map(|d| doc_names[*d].as_str()),
                        same_name.len()
                    ),
                    applies_phrase(env, true)
                )
            };
            unreachable_required.push((d, path, message, ambiguous));
        }
        Self {
            len: attached,
            doc_names,
            job,
            attached: by_name,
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

    /// What an entry naming `name` refers to: a `jobEnvironments` entry first,
    /// then the attachments of that name (§3.2.1).
    pub(crate) fn resolve(&self, name: &str) -> EntryTarget {
        if let Some(&c) = self.job.get(name) {
            return EntryTarget::JobEnvironment(c);
        }
        match self.attached.get(name).map_or(&[][..], Vec::as_slice) {
            [] => EntryTarget::Absent,
            [d] => EntryTarget::Attached(*d),
            many => EntryTarget::Ambiguous(many.to_vec()),
        }
    }

    /// Report what an enabled entry naming `environment` resolved to
    /// (`target`, §3.2.1 items 1–3) at `env_path`, its `environment` key:
    /// an error for a required one that names nothing, and for a name two
    /// or more attachments define. Returns whether it is an optional one
    /// that names nothing, which has no effect.
    pub(crate) fn report_entry(
        &self,
        target: &EntryTarget,
        environment: &str,
        required: bool,
        env_path: &[PathElement],
        errors: &mut ValidationErrors,
    ) -> bool {
        match target {
            EntryTarget::Absent if !required => true,
            EntryTarget::Absent => {
                errors.add(
                    env_path,
                    format!(
                        "names Environment '{environment}', which is not a jobEnvironments entry \
                         of the Job Template, and {}. The entry is required; set \
                         'required: false' if the Step can run without the Environment \
                         (Template Schemas §3.2.1 item 2).",
                        self.none_defines()
                    ),
                );
                false
            }
            EntryTarget::Ambiguous(many) => {
                errors.add(
                    env_path,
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
                false
            }
            EntryTarget::JobEnvironment(_) | EntryTarget::Attached(_) => false,
        }
    }

    /// Why an entry's name resolves to nothing, after "which is not a
    /// jobEnvironments entry of the Job Template, and": no attachment, or
    /// none of the attachments, named in a capped list, defines it.
    fn none_defines(&self) -> String {
        if self.doc_names.is_empty() {
            "no Environment Template is attached".to_string()
        } else {
            format!(
                "none of the attached Environment Templates ({}) defines it",
                capped_name_list(
                    self.doc_names.iter().map(String::as_str),
                    self.doc_names.len()
                )
            )
        }
    }

    /// The warning for an enabled optional entry naming `environment`,
    /// which names nothing, at `env_path`, its `environment` key (§3.2.1
    /// item 2): it has no effect.
    pub(crate) fn optional_entry_warning(
        &self,
        environment: &str,
        env_path: Vec<PathElement>,
    ) -> SubmissionWarning {
        SubmissionWarning {
            path: env_path,
            message: format!(
                "names Environment '{environment}', which is not a jobEnvironments entry of the \
                 Job Template, and {}. The entry has 'required: false', so it has no effect \
                 (Template Schemas §3.2.1 item 2).",
                self.none_defines()
            ),
        }
    }

    /// Whether Environment `c` of the Job is an attachment.
    pub(crate) fn is_attached(&self, c: usize) -> bool {
        c < self.len
    }

    /// Whether attachment `doc` is unreachable by every enabled entry
    /// ([`unreachable`](Self::unreachable)), so its missing parameters are
    /// reported once, at the attachment, and not for each Step.
    pub(crate) fn is_unreachable(&self, doc: usize) -> bool {
        self.unreachable.contains(&doc)
    }

    /// Report, through `add`, the attachment-level error of each
    /// unreachable attachment with parameters no Step can supply
    /// ([`unreachable_required`](Self::unreachable_required)) for which
    /// `applies(doc)` holds: it applies to some Step that is not stopped.
    /// With `CONTROL_FLOW`, the error for an ambiguous name (§3.2.1 item 3)
    /// is left out: it is filed per Step instead
    /// ([`ambiguous_required`](Self::ambiguous_required)).
    pub(crate) fn report_unreachable(
        &self,
        applies: impl Fn(usize) -> bool,
        mut add: impl FnMut(usize, &[PathElement], String),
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
}

/// How the unreachable-attachment messages say that `env` applies to the
/// Steps (§3.2 constraint 7), whatever its `enableIf` or `exclusiveGroup`.
/// `declinable` says whether a disabled entry can decline it (an
/// ambiguous name, §3.2.1 item 3, in a Job Template that lists
/// `ENV_PARAMS`), in which case it is reported only where some Step does
/// not.
fn applies_phrase(env: &template::Environment, declinable: bool) -> &'static str {
    let decided_alone = env.enable_if.is_some() || env.effective_exclusive_group().is_some();
    match (env.activation(), declinable, decided_alone) {
        (EnvironmentActivation::ByDefault, true, true) => {
            "Its activation is BY_DEFAULT, so it applies to every Step that does not decline it \
             with a disabled entry, whatever its enableIf and exclusiveGroup (§3.2 constraint \
             7), and at least one Step does not decline it"
        }
        (EnvironmentActivation::ByDefault, true, false) => {
            "Its activation is BY_DEFAULT, so it applies to every Step that does not decline it \
             with a disabled entry, and at least one Step does not decline it"
        }
        (EnvironmentActivation::ByDefault, false, true) => {
            "Its activation is BY_DEFAULT, so it applies to every Step whatever its enableIf \
             and exclusiveGroup (§3.2 constraint 7)"
        }
        (EnvironmentActivation::ByDefault, false, false) => {
            "Its activation is BY_DEFAULT, so every Session enters it"
        }
        // An `ON_REQUEST` one applies to no Step without an entry, so it has
        // no such error.
        (EnvironmentActivation::Always | EnvironmentActivation::OnRequest, _, _) => {
            "Its activation is ALWAYS, so every Session enters it"
        }
    }
}

/// The names of `env`'s parameters without a `default`, once each.
fn required_names(env: &template::Environment) -> Vec<&str> {
    let mut seen = HashSet::new();
    env.env_parameter_definitions
        .iter()
        .flatten()
        .filter(|d| seen.insert(d.name()) && d.default.is_none())
        .map(|d| d.name())
        .collect()
}

/// The error, at the Step, for the parameters without a `default`,
/// `names`, that a Step does not supply for `env`, an attached Environment
/// labelled `label` that has the name of a `stepEnvironments` entry of the
/// Step (§3.2.1 item 5): no entry of the Step can reach it, so it applies
/// to the Step only by its `activation` (§3.2 constraint 7), and the
/// constraint 7 advice to supply them could not be followed.
pub(crate) fn named_like_step_environment_message(
    env: &template::Environment,
    label: &str,
    names: &[&str],
) -> String {
    format!(
        "cannot supply the parameters without a default of Environment {label}: {}. It has the \
         same name as a stepEnvironments entry of this Step, so no 'environment:' dependency of \
         this Step can reach it (Template Schemas §3.2.1 item 5), and its activation is {}, so \
         it applies to this Step (§3.2 constraint 7).",
        capped_name_list(names.iter().copied(), names.len()),
        env.activation().as_str()
    )
}

/// The constraint 7 reason for attached Environments, which completes
/// [`missing_parameters_message`](crate::template::validate_v2023_09::env_params::missing_parameters_message).
pub(crate) const EVERY_ATTACHED_ENVIRONMENT: &str =
    "every attached Environment with activation ALWAYS, each one with \
     activation BY_DEFAULT that the Step does not decline, and each one \
     with activation ON_REQUEST that the Step requests; Template Schemas §3.2.1";

/// Check a Job Template against the Environment Templates a scheduler
/// would attach to its submission, in the scheduler's order, before any
/// Job Parameter value is known (Template Schemas §3.2, last paragraph: a
/// validator given the Environment Templates can check constraints 5–7
/// early).
///
/// It takes [`create_job`](super::create_job())'s
/// steps (§7.4.1 steps 2–8) with what is known before then: `Job.EnvNames`,
/// the combined Job's (§7.4.1 step 1), `Step.Name`, and each Step `let`
/// binding of them. A field that reads only those is evaluated by job
/// creation's own evaluators and resolvers, with job creation's messages
/// and paths; one that reads anything else is left to job creation (an
/// `enableIf` there is what template validation knows of it, §7.6 rule 5).
/// It rejects only a submission job creation rejects for every Job
/// Parameter value, unless the caller's budgets are exceeded only because
/// an evaluation with a value unresolved counts both branches of an
/// `if`/`else`, or, with CONTROL_FLOW, for an error that RFC 0011
/// Validation item 10 or RFC 0013 Validation item 11 has template
/// validation report whatever skips the field: in a Step's own fields
/// whatever its `enableIf`, in a loop's body Steps, and in a loop's own
/// expressions, such as its `until`, which job creation evaluates only for
/// a Step it runs, or never at Job creation. Beyond that it is best effort:
/// its errors are job creation's where it can know them, and it may report fewer, name fewer
/// Steps, or miss a check job creation makes (with CONTROL_FLOW,
/// `specs/model/job-creation.md` lists where it reports fewer, more, or
/// other forms of them). A known gap: a Step `let`
/// binding or an aborting field that reads a Job Parameter and fails for
/// some or every allowed value hides, at job creation, errors this still
/// reports. Each attachment's label must name its document unambiguously, as at job creation. `ctx` supplies the
/// caller limits; the Job Template is checked under its own profile and
/// each attachment under its own. Returns the warnings
/// ([`SubmissionWarning`]), in attachment order and then Step and entry
/// order, or the error, of the form job creation's has: one
/// `ModelValidation` for `JobTemplate`, or for `Submission` with paths
/// starting with their document when Environment Templates are attached,
/// or for an abort its check's own error, job creation's too (a label's
/// `DecodeValidation`, Job Parameter definitions that do not merge). A submission that passes can
/// still be rejected at job creation, for a value or an `enableIf` that is
/// not known before then. See `specs/model/job-creation.md`,
/// "check_environment_templates".
pub fn check_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Result<Vec<SubmissionWarning>, ModelError> {
    check_labels(attached)?;
    // The Job Parameter definitions of every document must merge (§1.2.1),
    // which needs no value; job creation aborts with the same error.
    super::parameters::merge_definitions(job_template, attached)?;
    let (result, warnings, _) = known_steps(job_template, attached, ctx, Wanted::Errors);
    result.map(|()| warnings)
}

/// What [`check_environment_templates`] knows, before any Job Parameter
/// value is, of each Step's Environments for a Job of `job_template` with
/// exactly `attached`: for each Step, index for index, every Environment it
/// may consider, with its status where that is certain and
/// [`job::EnvironmentStatus::NotKnown`] where it is decided only when the
/// Job is created, and for every Environment of a Step with an error from
/// §7.4.1 steps 2–4, which has no fixed set. An `ON_REQUEST` Environment
/// is listed only for a Step that may request it, and each optional entry
/// known to name nothing in `optional_entries_not_found`. It reports
/// nothing, labels included: call `check_environment_templates` for the
/// errors. See `specs/model/job-creation.md`,
/// "check_environment_templates".
#[must_use]
pub fn known_environment_statuses(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Vec<job::StepEnvironmentStatuses> {
    known_steps(job_template, attached, ctx, Wanted::Statuses).2
}

/// What a caller of [`known_steps`] reads of what it returns.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// The errors, and the warnings and statuses.
    Errors,
    /// Only the statuses, so these checks, which only file errors, are not
    /// made: the re-run of pass 8 ([`check_fields_with_env_names`]),
    /// each Step's own `hostRequirements` and `parameterSpace`
    /// ([`known_step_fields`]), and the checks made once every Step is
    /// decided (the Environments' `enableIf` errors, the unreachable
    /// attachments, the single-layer rule and the combined
    /// `hostRequirements`), and with CONTROL_FLOW each entry's `enableIf`
    /// and loop `parameterSpace` ([`known_entry_fields`]), the evaluation
    /// once for the Job of Step Environments' `enableIf`s, and the job
    /// outputs. The Environments' definitions are still
    /// checked as [`super::env_params::environments`] reads them, and those
    /// errors discarded. Each Step's statuses depend on none of the
    /// skipped checks:
    /// a Step is stopped only by its own errors of §7.4.1 steps 2–4
    /// ([`StagedErrors::stopped`]), which `take_job_creation_steps`
    /// files, and the statuses are read from the Steps' states, which
    /// none of the skipped checks writes.
    Statuses,
}

/// §7.4.1 steps 2–8 for every Step of `job_template` with `attached`, with
/// what is known before any Job Parameter value is
/// ([`Submission::before_job_creation`](super::Submission::before_job_creation)):
/// the errors, the warnings and each Step's statuses. With
/// [`Wanted::Statuses`], the errors are only those the statuses depend on.
fn known_steps(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
    wanted: Wanted,
) -> (
    Result<(), ModelError>,
    Vec<SubmissionWarning>,
    Vec<job::StepEnvironmentStatuses>,
) {
    let job_ctx = job_template
        .default_validation_context()
        .with_caller_limits(ctx.caller_limits.clone());
    let none = JobParameterValues::new();
    let sub = super::Submission::before_job_creation(job_template, attached, &none, &job_ctx);
    let mut staged = StagedErrors::default();
    // In job creation's order: the Environments' resolved-value checks,
    // their definitions, then the Steps' (Error order, Validation).
    let (environment_fields, step_fields) = if wanted == Wanted::Errors {
        check_fields_with_env_names(&sub)
    } else {
        (ValidationErrors::default(), ValidationErrors::default())
    };
    let validation = staged.at(Stage::Validation, 0, 0);
    validation.errors.extend(environment_fields.errors);
    let envs = super::env_params::environments(&sub, validation);
    if sub.control_flow {
        // Job creation reports the Steps' errors entry by entry, in template
        // order ([`validation_entry`]).
        for e in step_fields.errors {
            let entry = validation_entry(&sub, &e);
            staged.at(Stage::Validation, entry, 0).errors.push(e);
        }
    } else {
        validation.errors.extend(step_fields.errors);
    }
    // Each Step's known scope: its template scope as far as it is known
    // before any Job Parameter value is (`Job.EnvNames`, `Step.Name`, and
    // each `let` binding that reads only those), in which every field
    // that reads only what it holds is resolved by job creation's own
    // resolver. A field that reads anything else is left to job creation.
    //
    // With CONTROL_FLOW every Step, top-level or in a loop's body, in
    // `step_templates()` order, and the checks whose outcome depends on
    // whether a Step runs are made here only for a Step known to be enabled
    // (Template Schemas §7.6 rule 5, RFC 0011 `<Environment>` item 3), and
    // otherwise in its Environment selection, at job creation or later.
    // Every Step is known to be enabled without CONTROL_FLOW.
    let step_templates: Vec<_> = job_template.step_templates().collect();
    let step_runs: Vec<bool> = (0..step_templates.len())
        .map(|i| {
            sub.known
                .as_ref()
                .is_none_or(|k| k.enable_ifs.step_known_enabled(i))
        })
        .collect();
    // The error job creation aborts with, for each entry of the Job
    // Template's `steps`, the first of its groups that fails, in its
    // groups' order. Without CONTROL_FLOW only the first entry's is kept,
    // in template order.
    let mut entry_aborts: Vec<Option<EntryAbort>> =
        (0..job_template.steps.len()).map(|_| None).collect();
    // With CONTROL_FLOW, each entry whose `enableIf` is known to be `false`.
    let mut entry_disabled = vec![false; job_template.steps.len()];
    if sub.control_flow && wanted == Wanted::Errors {
        known_entry_fields(&sub, &mut entry_aborts, &mut entry_disabled);
    }
    let mut let_failed = Vec::with_capacity(step_templates.len());
    // Per Step template, whether job creation reaches its host selection
    // group, as far as its known `let` bindings tell.
    let mut host_reached = Vec::with_capacity(step_templates.len());
    let mut own_requirements = Vec::with_capacity(step_templates.len());
    let mut states: Vec<StepState<'_>> = Vec::with_capacity(step_templates.len());
    for (i, sr) in step_templates.iter().enumerate() {
        let st = sr.step;
        let (symtab, failed_lets) = known_step_scope(&sub, st);
        let failed = !failed_lets.is_empty();
        let mut own = None;
        // With CONTROL_FLOW a failed `let` binding fails only the group that
        // evaluates it, and the groups go in order, each evaluating the
        // bindings its fields read first, directly or through another
        // binding: the Task enumeration group, then the host selection
        // group, then the remaining group, which reads every binding. A
        // field that reads a failed binding reads what the known scope does
        // not hold, so it is left out; the host selection group is reached
        // only where the Task enumeration group reads no failed binding.
        let host_group_reached = failed_lets.is_empty()
            || super::binding::StepGroups::of(job_template, st)
                .tasks_lets()
                .is_disjoint(&failed_lets);
        host_reached.push(host_group_reached);
        if (!failed || sub.control_flow) && wanted == Wanted::Errors {
            match known_step_fields(&sub, &sr.path(), st, &symtab, host_group_reached) {
                Ok(requirements) => own = requirements,
                Err(error) => {
                    let entry = if sub.control_flow { sr.entry_index } else { 0 };
                    entry_aborts[entry].get_or_insert(EntryAbort {
                        error,
                        enablement: false,
                    });
                }
            }
        }
        let path = sub.job_path.iter().cloned().chain(sr.path()).collect();
        let mut state = StepState::new(&sub, i, st, path, symtab, Vec::new());
        if failed && !sub.control_flow {
            // Without CONTROL_FLOW a Step whose `let` binding fails cannot be
            // instantiated, so job creation takes none of §7.4.1's steps for
            // it and reports none of their errors; its statuses are taken only to list what it
            // may consider, and it has no fixed set, as a stopped Step has
            // none.
            super::take_job_creation_steps(&sub, &envs, &mut state, &mut StagedErrors::default());
            state.stopped = true;
        } else {
            super::take_job_creation_steps(&sub, &envs, &mut state, &mut staged);
        }
        if sub.control_flow && sr.body_index.is_some() {
            // Job creation evaluates a body Step's Step Environments'
            // `enableIf`s once for the Job, below, and step 6 never.
            let from = envs.len();
            staged.retain(|stage, step, at| !(stage == Stage::Step6 && step == i && at >= from));
        }
        let_failed.push(failed);
        own_requirements.push(own);
        states.push(state);
    }
    if sub.control_flow && wanted == Wanted::Errors {
        // The evaluation once for the Job of each body Step's Step
        // Environments' `enableIf`s, as job creation makes it (Template
        // Schemas §4 `CONTROL_FLOW` rule 3): only one that reads nothing but
        // what the Step's known scope binds is evaluated before the Job is
        // created.
        // So is a top-level Step's that is not known to be enabled: job
        // creation evaluates its group of `stepEnvironments` and `script`
        // fields only once its `enableIf` is decided `true`.
        for (sr, state) in step_templates.iter().zip(&states) {
            if sr.body_index.is_some() || !step_runs[state.index] {
                super::env_params::evaluate_step_environment_enable_ifs_for_job_with_control_flow(
                    &sub,
                    &envs,
                    &super::env_params::ForJobStep::of_unapplied(sr, state),
                    &mut staged,
                );
            }
        }
    }
    if let_failed.contains(&true) && !sub.control_flow {
        // As at job creation, the other Steps get only §7.4.1 step 2. With
        // CONTROL_FLOW a failed `let` binding fails only its own Step's
        // group, and the other Steps go on.
        staged.discard_after(Stage::Step2);
    } else if wanted == Wanted::Errors {
        // Whether it is certain that no Step evaluates Environment c's own
        // `enableIf` at job creation: each Step that is not stopped (whose
        // stop is certain) certainly does not consider it, or declines it.
        // With CONTROL_FLOW job creation evaluates it for a Step only in a
        // selection it applies then: a top-level Step's whose `enableIf` is
        // `true` at Job creation, never a loop's body Step's.
        let not_applied = |state: &StepState<'_>| {
            sub.control_flow && {
                let sr = &step_templates[state.index];
                sr.body_index.is_some() || entry_disabled[sr.entry_index]
            }
        };
        let no_step_evaluates = |c: usize| {
            states.iter().all(|state| {
                state.stopped
                    || not_applied(state)
                    || matches!(
                        state.envs[c].status,
                        None | Some(job::EnvironmentStatus::Declined)
                    )
            })
        };
        let not_applied_names: HashSet<&str> = states
            .iter()
            .filter(|state| not_applied(state))
            .map(|state| state.template.name.as_str())
            .collect();
        super::env_params::report_enable_if_errors(
            &sub,
            &envs,
            no_step_evaluates,
            |name| !not_applied_names.contains(name),
            &mut staged,
        );
        super::env_params::report_unreachable_attachments(
            &envs,
            &states,
            sub.control_flow,
            &mut staged,
        );
        // The rule is checked for a Step known to be enabled only (RFC 0011
        // `<Environment>` item 3), so a Step that is not neither joins a
        // group nor heads one, whose error its own Step's drop would then
        // take.
        super::statuses::check_wrap_layers(&sub, &states, |i| step_runs[i], &mut staged);
        // Job creation stops a Step whose entry names an Environment two or
        // more attachments define, whether the entry is enabled (§3.2.1 item
        // 3) or, for an `ALWAYS` one, disabled, so it combines none of their
        // requirements; the requirements of one whose values are not known
        // for the Step (a value fails, so its `enableIf` is not evaluated,
        // or a `jobEnvironments` entry named like an earlier one that has
        // none) are left out by `values_of`.
        super::host_requirements::check_known_combined_host_requirements(
            &sub,
            &own_requirements,
            |s, c| {
                if step_runs[s] {
                    known_use(&states[s], &envs, c)
                } else {
                    super::host_requirements::KnownUse::No
                }
            },
            &mut staged,
        );
        if sub.control_flow {
            // A top-level Step's combined host requirements are combined in
            // its host selection group at job creation, whose conflict aborts
            // it, after its own fields' aborts. A failed `let` binding that
            // stops the Step before that group leaves them uncombined.
            for (i, sr) in step_templates.iter().enumerate() {
                if sr.body_index.is_some() {
                    continue;
                }
                let conflicts = staged.take(Stage::Step8, i, super::staged::NO_SINGLE_INDEX);
                if !host_reached[i] {
                    continue;
                }
                if let Err(error) = conflicts.into_result(sub.model_name()) {
                    entry_aborts[sr.entry_index].get_or_insert(EntryAbort {
                        error,
                        enablement: false,
                    });
                }
            }
        }
    }
    let not_run: HashSet<usize> = (0..step_runs.len()).filter(|&i| !step_runs[i]).collect();
    staged.drop_steps(&not_run);
    let result = if sub.control_flow {
        finish_with_control_flow(
            &sub,
            &step_templates,
            entry_aborts,
            staged,
            envs.len(),
            wanted,
        )
    } else {
        // An abort stops job creation at once, with the errors filed so
        // far dropped.
        match entry_aborts.into_iter().flatten().next() {
            Some(abort) => Err(abort.error),
            None => staged.finish(sub.model_name()),
        }
    };
    let mut warnings = attachment_warnings(&sub, &envs.attachments);
    // A Step's entry warnings are reported only for a Step known to be
    // enabled, since whether its entries apply depends on its `enableIf`
    // (RFC 0011 `<Environment>` item 3).
    for state in states.iter().filter(|s| step_runs[s.index]) {
        for entry in &state.not_found {
            let path = path_field(
                &crate::error::path_index(
                    &path_field(&state.path, "dependencies"),
                    entry.step_template_dependency_index,
                ),
                "environment",
            );
            warnings.push(
                envs.attachments
                    .optional_entry_warning(&entry.environment, path),
            );
        }
    }
    for state in &mut states {
        // A stopped Step has no fixed set of Environments, so nothing about
        // one it considers is certain.
        if state.stopped {
            // Nor is a winner certain: one whose `let` binding fails took
            // step 6 into scratch, for what it may consider.
            for env in &mut state.envs {
                if env.status.is_some() {
                    env.status = Some(job::EnvironmentStatus::NotKnown);
                    env.superseded_by = None;
                }
            }
            state.step_environments_enabled.fill(None);
        }
    }
    let statuses = states
        .into_iter()
        .map(|state| super::statuses::step_statuses(&sub, &envs, &state))
        .collect();
    (result, warnings, statuses)
}

/// A group of an entry of the Job Template's `steps` whose failure aborts
/// job creation ([`known_steps`]).
struct EntryAbort {
    /// The error, a `JobTemplate` one with CONTROL_FLOW.
    error: ModelError,
    /// Whether it is the entry's enablement group (its `enableIf`), which
    /// job creation evaluates before the Step's Environment selection.
    enablement: bool,
}

/// With CONTROL_FLOW, the entry of `sub`'s Job Template's `steps` that a
/// re-run error `e` (at its path starting with its document) is about,
/// counted from 1, so that it is filed under [`Stage::Validation`] after
/// the Environments' errors (0): `steps[i] -> ...` is `i + 1`.
fn validation_entry(sub: &super::Submission<'_>, e: &crate::error::ValidationError) -> usize {
    match e.path.get(sub.job_path.len() + 1) {
        Some(PathElement::Index(i)) => i.saturating_add(1),
        _ => 0,
    }
}

/// [`known_steps`]' result with CONTROL_FLOW, in the form of job
/// creation's: the staged errors, or the abort job creation stops at.
///
/// Job creation binds the entries in dependency order and stops at the
/// first whose group fails. So of the entries in `entry_aborts`, the first
/// in dependency order aborts, except a Step whose abort comes after its
/// enablement group and whose Environment selection, made in that group,
/// has an error: job creation fails the Step's enablement group with the
/// selection's errors first, and goes on. A Step's Step Environments are
/// decided in its remaining group, after its abort, so their `enableIf`
/// errors (filed under §7.4.1 step 6 from `step_environments_from` on) are
/// not the selection's. The abort is reported alone: job creation also
/// reports the errors it found before it, which the check leaves out.
///
/// With no abort, the job outputs are evaluated once every other check
/// passes, as job creation evaluates them once every Step is bound without
/// an error ([`super::job_outputs::check_known`]).
fn finish_with_control_flow(
    sub: &super::Submission<'_>,
    step_templates: &[template::StepTemplateRef<'_>],
    mut entry_aborts: Vec<Option<EntryAbort>>,
    staged: StagedErrors,
    step_environments_from: usize,
    wanted: Wanted,
) -> Result<(), ModelError> {
    let entries = sub.job_template.steps.len();
    let order = crate::template::validate_v2023_09::step_dependency_order(&sub.job_template.steps)
        .unwrap_or_else(|| (0..entries).collect());
    // The Step template of each Step entry, and `None` for a loop.
    let mut top_level: Vec<Option<usize>> = vec![None; entries];
    for (i, sr) in step_templates.iter().enumerate() {
        if sr.body_index.is_none() {
            top_level[sr.entry_index] = Some(i);
        }
    }
    let selection_fails = |step: usize| {
        staged.has_errors_for_step(step, |stage, at| {
            stage >= Stage::Step2 && !(stage == Stage::Step6 && at >= step_environments_from)
        })
    };
    let aborted = order.iter().find_map(|&entry| {
        let abort = entry_aborts[entry].take()?;
        let fails_first = !abort.enablement && top_level[entry].is_some_and(selection_fails);
        (!fails_first).then_some(abort)
    });
    if let Some(abort) = aborted {
        return Err(super::binding::for_submission(
            abort.error,
            !sub.attached.is_empty(),
        ));
    }
    staged.finish(sub.model_name())?;
    if wanted != Wanted::Errors {
        return Ok(());
    }
    super::job_outputs::check_known(sub.job_template, &sub.symtab, sub.budgets)
        .map_err(|e| super::binding::for_submission(e, !sub.attached.is_empty()))
}

/// What is known of whether job creation resolves Environment `c`'s
/// `hostRequirements` for the Step of `state`, and with which values
/// ([`super::host_requirements::KnownUse`]). A stopped Step's stop is
/// certain, and job creation resolves nothing for one. A Step that names
/// the Environment ambiguously is stopped by it. A `jobEnvironments` entry
/// whose name an earlier one has gets the first's values, as at job
/// creation. A superseded one is resolved where step 6 decided so; whether
/// it is resolved may depend on an `enableIf` not known before then.
fn known_use<'s, 'd>(
    state: &'s StepState<'d>,
    envs: &'s super::env_params::Environments<'d>,
    c: usize,
) -> super::host_requirements::KnownUse<'s, 'd> {
    use super::host_requirements::KnownUse;
    use job::EnvironmentStatus::{Entered, NotKnown, Superseded};
    if state.stopped || state.names_environment_ambiguously(c) {
        return KnownUse::No;
    }
    match state.envs[c].status {
        Some(Entered) => KnownUse::Enters(state.envs[envs.reached_environment(c)].values.as_ref()),
        Some(Superseded) => match state.values_for_superseded_environment(c, envs.get(c)) {
            Some(sv) => KnownUse::Superseded(sv),
            // Its `enableIf` was evaluated before the Job is created and is
            // `false`, or a value is missing: job creation does not resolve
            // them for the Step either.
            None if state.superseded_requirements_decided(c) => KnownUse::No,
            None => KnownUse::Maybe,
        },
        Some(NotKnown) => KnownUse::Maybe,
        _ => KnownUse::No,
    }
}

/// Step `st`'s known scope before any Job Parameter value is known:
/// `sub`'s TEMPLATE scope as far as it is known (`Job.EnvNames` with
/// `ENV_PARAMS`), `Step.Name` and, in order, each `let` binding that reads
/// only what the scope holds, evaluated as job creation evaluates it; a
/// binding that reads anything else is left out, so whatever reads it is
/// not known either. Returns the scope and the indices of the bindings
/// that certainly fail, which job creation reports (here, through
/// [`check_fields_with_env_names`]). Without CONTROL_FLOW the first that
/// fails leaves the Step uninstantiable, and the bindings after it are not
/// evaluated. With CONTROL_FLOW a failed binding fails only the group of
/// the Step that evaluates it, so the bindings after it are evaluated too;
/// one that reads a failed binding reads what the scope does not hold, so
/// it is left out.
fn known_step_scope(
    sub: &super::Submission<'_>,
    st: &template::StepTemplate,
) -> (openjd_expr::SymbolTable, BTreeSet<usize>) {
    let mut symtab = sub.symtab.clone();
    let mut failed = BTreeSet::new();
    if !sub.has_expr {
        return (symtab, failed);
    }
    // `Step.Name` is a valid symbol name.
    let _ = symtab.set("Step.Name", openjd_expr::ExprValue::String(st.name.clone()));
    for (j, binding) in st.let_bindings.iter().flatten().enumerate() {
        let Some((_, expr)) = binding.split_once('=') else {
            continue;
        };
        let field = template::ExprField::Expression(expr.trim().to_string());
        if !super::env_params::field_reads_only(&field, &symtab, sub.ctx) {
            continue;
        }
        let mut errors = ValidationErrors::default();
        crate::template::validate_v2023_09::format_strings::check_carried_forward_let_bindings(
            std::slice::from_ref(binding),
            &[],
            &mut symtab,
            sub.ctx,
            openjd_expr::HostContext::None,
            &mut errors,
        );
        if !errors.is_empty() {
            failed.insert(j);
            if !sub.control_flow {
                break;
            }
        }
    }
    (symtab, failed)
}

/// The fields of Step `st`, at `step_path` (relative to the Job Template),
/// that job creation resolves while
/// it instantiates the Step and whose failure aborts it, resolved by job
/// creation's own resolvers in the Step's known scope `symtab` where they
/// read only what it holds: its own `hostRequirements` (when every item
/// does; they are returned for step 8) and its `parameterSpace` (when every
/// range does), each whole, so its errors and their order are job
/// creation's. An error is job creation's abort. With CONTROL_FLOW they
/// are taken as step input binding takes them
/// ([`known_step_fields_with_control_flow`]).
fn known_step_fields(
    sub: &super::Submission<'_>,
    step_path: &[PathElement],
    st: &template::StepTemplate,
    symtab: &openjd_expr::SymbolTable,
    host_group_reached: bool,
) -> Result<Option<job::HostRequirements>, ModelError> {
    if sub.control_flow {
        return known_step_fields_with_control_flow(sub, step_path, st, symtab, host_group_reached);
    }
    let mut own = None;
    if let Some(hr) = st
        .host_requirements
        .as_ref()
        .filter(|hr| super::host_requirements::all_known(hr, symtab, false))
    {
        own = super::host_requirements::resolve_host_requirements(
            hr,
            symtab,
            sub.ctx,
            &super::host_requirements::Site::step_at(
                step_path,
                &st.name,
                sub.model_name(),
                &sub.job_path,
            ),
            sub.budgets,
            sub.lists_env_params,
        )?
        .requirements;
    }
    if let Some(ps) = &st.parameter_space {
        if parameter_space_format_strings(ps)
            .iter()
            .all(|fs| super::env_params::reads_only(fs, symtab))
        {
            let resolved = super::ranges::resolve_parameter_space(
                ps,
                symtab,
                &sub.limits,
                sub.budgets,
                super::ranges::RangeRules {
                    expr: sub.template_expr,
                    control_flow: sub.control_flow,
                },
            )?;
            crate::job::step_param_space::StepParameterSpaceIterator::new(&resolved)?;
        }
    }
    Ok(own)
}

/// [`known_step_fields`] with `CONTROL_FLOW`, as step input binding
/// evaluates them at job creation: the Task enumeration group's
/// `parameterSpace`, then the host selection group's own `hostRequirements`,
/// each with its errors at their paths under `step_path`
/// ([`super::binding::located_parameter_space`],
/// [`super::binding::located_own_host_requirements`]). The
/// `hostRequirements` only when `host_group_reached`: no failed `let`
/// binding stops the Step in its Task enumeration group first.
fn known_step_fields_with_control_flow(
    sub: &super::Submission<'_>,
    step_path: &[PathElement],
    st: &template::StepTemplate,
    symtab: &openjd_expr::SymbolTable,
    host_group_reached: bool,
) -> Result<Option<job::HostRequirements>, ModelError> {
    if let Some(ps) = st
        .parameter_space
        .as_ref()
        .filter(|ps| parameter_space_known(ps, symtab))
    {
        super::binding::located_parameter_space(
            ps,
            symtab,
            &sub.limits,
            sub.budgets,
            sub.template_expr,
            &path_field(step_path, "parameterSpace"),
        )?;
    }
    let Some(hr) = st
        .host_requirements
        .as_ref()
        .filter(|hr| host_group_reached && super::host_requirements::all_known(hr, symtab, false))
    else {
        return Ok(None);
    };
    Ok(super::binding::located_own_host_requirements(
        hr,
        symtab,
        sub.ctx,
        step_path,
        &st.name,
        sub.budgets,
    )?
    .requirements)
}

/// With `CONTROL_FLOW`, the fields of each top-level entry of `sub`'s Job
/// Template, a Step or a loop, that job creation evaluates before its
/// Step's own fields ([`known_step_fields`]) and whose failure aborts it,
/// where they read only what is known before the Job is created (the
/// entry's known scope: `sub`'s scope and `Step.Name`, the entry's name):
/// its `enableIf` (the enablement group), and a loop's `parameterSpace`
/// (its strand enumeration group). Each entry's first error is put in
/// `entry_aborts`, at the entry's index, and `entry_disabled` is set for
/// each entry whose `enableIf` is `false`, whose Environment selection job
/// creation does not make. A Step's `enableIf` reads no `let` binding, and
/// a loop has none.
fn known_entry_fields(
    sub: &super::Submission<'_>,
    entry_aborts: &mut [Option<EntryAbort>],
    entry_disabled: &mut [bool],
) {
    use template::StepEntry;
    for (i, entry) in sub.job_template.steps.iter().enumerate() {
        let (name, enable_if) = match entry {
            StepEntry::Step(st) => (&st.name, st.enable_if.as_ref()),
            StepEntry::Loop(l) => (&l.name, l.enable_if.as_ref()),
        };
        let mut symtab = sub.symtab.clone();
        if sub.has_expr {
            // `Step.Name` is a valid symbol name.
            let _ = symtab.set("Step.Name", openjd_expr::ExprValue::String(name.clone()));
        }
        let entry_path = [
            PathElement::Field("steps".to_string()),
            PathElement::Index(i),
        ];
        if let Some(field) =
            enable_if.filter(|f| super::env_params::field_reads_only(f, &symtab, sub.ctx))
        {
            match super::binding::evaluate_condition(
                sub.job_template,
                Some(field),
                &symtab,
                sub.budgets,
                &path_field(&entry_path, "enableIf"),
            ) {
                Ok(enabled) => entry_disabled[i] = !enabled,
                Err(error) => {
                    entry_aborts[i] = Some(EntryAbort {
                        error,
                        enablement: true,
                    });
                    continue;
                }
            }
        }
        let StepEntry::Loop(l) = entry else {
            continue;
        };
        let Some(ps) = l
            .parameter_space
            .as_ref()
            .filter(|ps| parameter_space_known(ps, &symtab))
        else {
            continue;
        };
        if let Err(error) = super::binding::located_parameter_space(
            ps,
            &symtab,
            &sub.limits,
            sub.budgets,
            sub.template_expr,
            &path_field(&entry_path, "parameterSpace"),
        ) {
            entry_aborts[i] = Some(EntryAbort {
                error,
                enablement: false,
            });
        }
    }
}

/// Whether every range and chunk count of the parameter space `ps` reads
/// only what `symtab` holds.
fn parameter_space_known(
    ps: &template::StepParameterSpaceDefinition,
    symtab: &openjd_expr::SymbolTable,
) -> bool {
    parameter_space_format_strings(ps)
        .iter()
        .all(|fs| super::env_params::reads_only(fs, symtab))
}

/// Every format string of the parameter space `ps`: its ranges' items or
/// expressions and its chunk counts.
fn parameter_space_format_strings(
    ps: &template::StepParameterSpaceDefinition,
) -> Vec<&crate::format_string::FormatString> {
    use template::TaskParameterDefinition as T;
    use template::{FloatRange, FloatRangeItem, IntOrFormatString, IntRange, StringRange};
    fn int(r: &IntRange) -> Vec<&crate::format_string::FormatString> {
        match r {
            IntRange::List(items) => items
                .iter()
                .filter_map(|i| match i {
                    IntOrFormatString::FormatString(fs) => Some(fs),
                    IntOrFormatString::Int(_) => None,
                })
                .collect(),
            IntRange::Expression(fs) => vec![fs],
        }
    }
    let mut out = Vec::new();
    for tp in &ps.task_parameter_definitions {
        match tp {
            T::INT(d) => out.extend(int(&d.range)),
            T::CHUNK_INT(d) => {
                out.extend(int(&d.range));
                for count in std::iter::once(&d.chunks.default_task_count)
                    .chain(d.chunks.target_runtime_seconds.as_ref())
                {
                    if let IntOrFormatString::FormatString(fs) = count {
                        out.push(fs);
                    }
                }
            }
            T::FLOAT(d) => match &d.range {
                FloatRange::List(items) => out.extend(items.iter().filter_map(|i| match i {
                    FloatRangeItem::FormatString(fs) => Some(fs),
                    _ => None,
                })),
                FloatRange::Expression(fs) => out.push(fs),
            },
            T::STRING(template::StringTaskParameterDefinition { range, .. })
            | T::PATH(template::PathTaskParameterDefinition { range, .. }) => match range {
                StringRange::List(items) => out.extend(items),
                StringRange::Expression(fs) => out.push(fs),
            },
        }
    }
    out
}

/// The warnings about the attachments of `sub`, in attachment order, when
/// its Job Template lists `ENV_PARAMS` (without it the Job Template has no
/// `environment:` entries that could reach any attachment, and a
/// submission gets no warning it did not get before the extension, RFC
/// 0010 "Backward compatibility"): an attachment named like a
/// `jobEnvironments` entry (§3.2.1 item 4), which no entry reaches; else
/// one named like a `stepEnvironments` entry of some Steps (item 5), which
/// no entry of those Steps reaches, naming them in a capped list.
fn attachment_warnings(
    sub: &super::Submission<'_>,
    attachments: &Attachments,
) -> Vec<SubmissionWarning> {
    if !sub.lists_env_params {
        return Vec::new();
    }
    // The Steps of each `stepEnvironments` name, in Step order, once each.
    let mut step_envs: HashMap<&str, Vec<&str>> = HashMap::new();
    for st in sub.job_template.step_templates().map(|r| r.step) {
        let mut seen = HashSet::new();
        for env in st.step_environments.iter().flatten() {
            if seen.insert(env.name.as_str()) {
                step_envs
                    .entry(env.name.as_str())
                    .or_default()
                    .push(st.name.as_str());
            }
        }
    }
    let mut warnings = Vec::new();
    for cand in &sub.candidates[..sub.attached.len()] {
        let name = cand.environment.name.as_str();
        let message = if attachments.job.contains_key(name) {
            format!(
                "Environment '{name}' has the same name as a jobEnvironments entry of the Job \
                 Template, so no 'environment:' dependency of the Job Template can reach it \
                 (Template Schemas §3.2.1 item 4)."
            )
        } else if let Some(steps) = step_envs.get(name) {
            format!(
                "Environment '{name}' has the same name as a stepEnvironments entry of {}, so \
                 no 'environment:' dependency of {} can reach it (Template Schemas §3.2.1 item \
                 5).",
                steps_phrase(steps),
                if steps.len() == 1 {
                    "that Step"
                } else {
                    "those Steps"
                }
            )
        } else {
            continue;
        };
        warnings.push(SubmissionWarning {
            path: path_field(&cand.path, "name"),
            message,
        });
    }
    warnings
}

/// Whether a pass-8 error at `path`, relative to its document, is in a
/// field that [`check_fields_with_env_names`] leaves to job creation, which
/// resolves it per Step with messages of its own: an `enableIf`, a
/// `hostRequirements`, a `parameterSpace`, an `environment:` entry's
/// `parameters`, or an Environment's `envParameterDefinitions` (a
/// parameter's `default` is resolved per Step that takes it, §4.5 item 1,
/// or checked as a literal with the definitions; pass 8 reports a budget
/// error for one no Step may take).
///
/// The name is matched only where it is a field of the object that owns
/// it, never deeper: a key of `variables`, whose names are the author's, is
/// a `Field` element too, and an error in a variable named `parameters` is
/// checked like one in a variable named `V`. Pass 8 reports these fields at
/// these paths, so the owner's field is the element after the prefix:
///
/// - `environment -> <field>`, an Environment Template's Environment;
/// - `jobEnvironments[i] -> <field>`, a Job Environment;
/// - `steps[i] -> <field>`, a Step;
/// - `steps[i] -> stepEnvironments[j] -> <field>`, a Step Environment;
/// - `steps[i] -> dependencies[j] -> <field>`, an `environment:` entry.
///
/// With `CONTROL_FLOW`, the same fields of a loop's body Step's Step
/// Environments and `environment:` entries, `steps[i] -> loop -> steps[k]
/// -> stepEnvironments[j] -> <field>` and `... -> dependencies[j] ->
/// <field>`, which the checks below make for the body Step as job creation
/// makes them, are left out too. A body Step's own `enableIf`,
/// `hostRequirements` and `parameterSpace` are kept: RFC 0011 Validation
/// item 10 has template validation report their errors whatever the
/// loop's `enableIf`.
fn left_to_job_creation(path: &[PathElement]) -> bool {
    use PathElement::{Field, Index};
    let owner_field = match path {
        [Field(d), Index(_), Field(l), Field(b), Index(_), Field(e), Index(_), field, ..]
            if d == "steps"
                && l == "loop"
                && b == "steps"
                && (e == "stepEnvironments" || e == "dependencies") =>
        {
            field
        }
        [Field(d), field, ..] if d == "environment" => field,
        [Field(d), Index(_), Field(e), Index(_), field, ..]
            if d == "steps" && (e == "stepEnvironments" || e == "dependencies") =>
        {
            field
        }
        [Field(d), Index(_), field, ..] if d == "jobEnvironments" || d == "steps" => field,
        _ => return false,
    };
    matches!(owner_field, Field(f) if matches!(f.as_str(), "enableIf" | "hostRequirements"
        | "parameters" | "parameterSpace" | "envParameterDefinitions"))
}

/// The resolved-value checks of the fields of `sub`'s documents that job
/// creation resolves, with `Job.EnvNames` the combined Job's (§7.4.1,
/// step 1) and the caller's budgets, as job creation checks them: template
/// validation's format-string pass (pass 8) run again over each attachment
/// and the Job Template, with the list known and every other value as
/// template validation has it, so a value the list makes invalid, such as
/// an action `timeout` of `{{ len(Job.EnvNames) - 3 }}`, is reported here
/// as it is at job creation, at its path starting with its document.
/// Returned in job creation's order: the Environments' errors (the
/// attachments', then the `jobEnvironments` entries'), then the Steps'.
///
/// The fields [`left_to_job_creation`] names are left out, since job
/// creation resolves them per Step with messages of its own; an entry's
/// `parameters` value is resolved by step 5 here where it reads only what
/// is known ([`super::env_params::StepState`]'s `symtab`). Job creation
/// reports those.
fn check_fields_with_env_names(
    sub: &super::Submission<'_>,
) -> (ValidationErrors, ValidationErrors) {
    use crate::template::validate_v2023_09::{env_params, format_strings};
    let mut environments = ValidationErrors::default();
    let mut steps = ValidationErrors::default();
    let Some(known) = &sub.known else {
        return (environments, steps);
    };
    let kept = |e: &crate::error::ValidationError| !left_to_job_creation(&e.path);
    let prefix = |prefix: &[PathElement], mut e: crate::error::ValidationError| {
        e.path.splice(0..0, prefix.iter().cloned());
        e
    };
    for (d, (att, cand)) in sub.attached.iter().zip(&sub.candidates).enumerate() {
        let mut found = ValidationErrors::default();
        format_strings::validate_format_strings_environment_template_in_fields(
            format_strings::Fields::JobEnvironments,
            att.template,
            &cand.ctx,
            Some(&known.env_names),
            &mut found,
        );
        let path = attached_path(d, att);
        environments.errors.extend(
            found
                .errors
                .into_iter()
                .filter(kept)
                .map(|e| prefix(&path, e)),
        );
    }
    let jt = sub.job_template;
    let job_envs = env_params::index_job_environments(jt, sub.ctx, &known.enable_ifs);
    // The `jobEnvironments` entries' errors from the whole template; each
    // Step's from a template of that Step alone, with its `Step.Name` known,
    // as job creation knows it. Each field is evaluated in one of the two. An error at another
    // path, such as a comprehension-variable error, which has none, is
    // template validation's alone.
    //
    // With CONTROL_FLOW a Step's fields read other Steps' outputs
    // (`Steps.*`) and a loop's body Steps are in its entry, so a template of
    // one entry alone would not validate. Both the `jobEnvironments`
    // entries' and the Steps' errors are then taken from one pass over every
    // field of the whole template ([`format_strings::Fields::All`]), with
    // `Step.Name` unresolved as at template validation, so an error that
    // only a known `Step.Name` shows is left to job creation. That pass also
    // evaluates the fields [`left_to_job_creation`] names, whose errors
    // `kept` drops; of a loop's body Step (`steps[i] -> loop -> steps[j] ->
    // ...`) it names only the entries' and Step Environments' fields, so the
    // errors of its own fields, such as one that `Job.EnvNames` makes in a
    // body Step's `enableIf`, are kept, as RFC 0011 Validation item 10 has
    // template validation report them whatever the loop's `enableIf`.
    let fields = if sub.control_flow {
        format_strings::Fields::All
    } else {
        format_strings::Fields::JobEnvironments
    };
    let mut found = ValidationErrors::default();
    format_strings::validate_format_strings_in_fields(
        fields,
        jt,
        sub.ctx,
        &known.enable_ifs,
        &job_envs,
        Some(&known.env_names),
        None,
        &mut found,
    );
    for e in found.errors.into_iter().filter(kept) {
        match e.path.first() {
            Some(PathElement::Field(f)) if f == "jobEnvironments" => {
                environments.errors.push(prefix(&sub.job_path, e));
            }
            Some(PathElement::Field(f)) if f == "steps" && sub.control_flow => {
                steps.errors.push(prefix(&sub.job_path, e));
            }
            _ => {}
        }
    }
    if sub.control_flow {
        // The pass checks the `let` bindings of the Steps with
        // `hostRequirements` before any other Step's; `known_steps` files
        // the errors entry by entry, keeping each entry's in the pass's
        // order.
        return (environments, steps);
    }
    // One template whose single Step is each Step in turn. Its other fields
    // are copied from `jt` once, without the `jobEnvironments`, and each
    // Step is copied once. Each pass still builds its scope from the Job
    // Parameter definitions, so the loop costs the Steps' total size plus
    // the number of Steps times the number of Job Parameters, which
    // decoding caps.
    let JobTemplate {
        specification_version,
        schema,
        extensions,
        name,
        description,
        parameter_definitions,
        job_environments: _,
        steps: _,
        job_output_definitions: _,
    } = jt;
    let mut one = JobTemplate {
        specification_version: specification_version.clone(),
        schema: schema.clone(),
        extensions: extensions.clone(),
        name: name.clone(),
        description: description.clone(),
        parameter_definitions: parameter_definitions.clone(),
        job_environments: None,
        steps: Vec::new(),
        job_output_definitions: None,
    };
    // What is known of the `enableIf`s is read only by the checks of the
    // fields left to job creation, which a Step's pass does not make
    // ([`format_strings::Fields::Steps`]), so it is not computed for it.
    let no_known = format_strings::KnownEnableIfs::default();
    for (i, st) in jt.steps.iter().enumerate() {
        one.steps = vec![st.clone()];
        let one_envs = env_params::index_job_environments(&one, sub.ctx, &no_known);
        let mut found = ValidationErrors::default();
        format_strings::validate_format_strings_in_fields(
            format_strings::Fields::Steps,
            &one,
            sub.ctx,
            &no_known,
            &one_envs,
            Some(&known.env_names),
            Some(st.name()),
            &mut found,
        );
        for mut e in found.errors.into_iter().filter(kept) {
            // `steps[0]` in the one-Step template is `steps[i]`.
            match e.path.as_mut_slice() {
                [PathElement::Field(f), PathElement::Index(k), ..] if f == "steps" => *k = i,
                _ => continue,
            }
            steps.errors.push(prefix(&sub.job_path, e));
        }
    }
    (environments, steps)
}

#[cfg(test)]
mod tests {
    use super::left_to_job_creation;
    use crate::error::PathElement;

    /// A path from `a -> b[0] -> c` notation: `[k]` is an index of the
    /// field before it.
    fn path(s: &str) -> Vec<PathElement> {
        let mut out = Vec::new();
        for part in s.split(" -> ") {
            match part.split_once('[') {
                Some((field, index)) => {
                    out.push(PathElement::Field(field.to_string()));
                    let index = index.trim_end_matches(']').parse().expect("an index");
                    out.push(PathElement::Index(index));
                }
                None => out.push(PathElement::Field(part.to_string())),
            }
        }
        out
    }

    /// The five names are left to job creation only as the field of the
    /// object that owns them, after the prefixes pass 8 reports them under;
    /// a variable of the same name, and a prefix of another shape, are not.
    #[test]
    fn left_to_job_creation_matches_the_owners_field_only() {
        let cases = [
            ("environment -> enableIf", true),
            ("environment -> hostRequirements -> amounts[0] -> min", true),
            ("environment -> envParameterDefinitions[0] -> default", true),
            ("environment -> variables -> enableIf", false),
            ("jobEnvironments[0] -> enableIf", true),
            ("jobEnvironments[1] -> hostRequirements -> anyOf[0]", true),
            (
                "jobEnvironments[0] -> envParameterDefinitions[2] -> default",
                true,
            ),
            ("jobEnvironments[0] -> variables -> parameters", false),
            (
                "jobEnvironments[0] -> script -> actions -> onEnter -> timeout",
                false,
            ),
            ("steps[0] -> hostRequirements -> amounts[0] -> min", true),
            (
                "steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
                true,
            ),
            ("steps[0] -> dependencies[1] -> parameters -> N", true),
            ("steps[0] -> dependencies[1] -> enableIf", true),
            (
                "steps[0] -> dependencies[1] -> parameters -> enableIf",
                true,
            ),
            ("steps[2] -> stepEnvironments[1] -> enableIf", true),
            (
                "steps[0] -> stepEnvironments[0] -> variables -> parameters",
                false,
            ),
            ("steps[0] -> stepEnvironments[0] -> variables -> V", false),
            ("steps[0] -> script -> actions -> onRun -> args[0]", false),
            ("steps[0] -> let[0]", false),
            // A loop's body Step's entries and Step Environments.
            (
                "steps[1] -> loop -> steps[0] -> stepEnvironments[2] -> enableIf",
                true,
            ),
            (
                "steps[1] -> loop -> steps[0] -> dependencies[0] -> parameters -> N",
                true,
            ),
            (
                "steps[1] -> loop -> steps[0] -> dependencies[0] -> enableIf",
                true,
            ),
            (
                "steps[1] -> loop -> steps[0] -> stepEnvironments[0] -> variables -> enableIf",
                false,
            ),
            // A body Step's own fields are reported whatever the loop's
            // `enableIf` (RFC 0011 Validation item 10).
            ("steps[1] -> loop -> steps[0] -> enableIf", false),
            (
                "steps[1] -> loop -> steps[0] -> hostRequirements -> amounts[0] -> min",
                false,
            ),
            (
                "steps[1] -> loop -> steps[0] -> parameterSpace -> taskParameterDefinitions[0] -> range",
                false,
            ),
            ("steps[1] -> loop -> until", false),
            // `steps` and `loop` only.
            (
                "jobEnvironments[1] -> loop -> steps[0] -> stepEnvironments[0] -> enableIf",
                false,
            ),
            (
                "steps[1] -> lop -> steps[0] -> stepEnvironments[0] -> enableIf",
                false,
            ),
            (
                "steps[1] -> loop -> stp -> stepEnvironments[0] -> enableIf",
                false,
            ),
            // `dependencies` and `stepEnvironments` are a Step's only.
            ("jobEnvironments[0] -> dependencies[0] -> enableIf", false),
            // A list other than `jobEnvironments` and `steps`.
            ("parameterDefinitions[0] -> enableIf", false),
            ("name", false),
        ];
        for (p, want) in cases {
            assert_eq!(left_to_job_creation(&path(p)), want, "{p}");
        }
    }
}
