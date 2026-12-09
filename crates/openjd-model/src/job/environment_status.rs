// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! What job creation decided about each Step's Environments (`ENV_PARAMS`),
//! kept on the Job: [`Step::environment_statuses`](super::Step::environment_statuses)
//! and [`Step::discarded_host_requirements`](super::Step::discarded_host_requirements).

use serde::{Deserialize, Serialize};

use super::{Document, EnvironmentRef};

/// A host requirement that resolved to nothing for a Step and was
/// discarded (`ENV_PARAMS`, Template Schemas §3.3): an amount whose `min`
/// and `max` both resolved to `null`, or an attribute whose `anyOf` and
/// `allOf`, each written as one expression, resolved to `null`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscardedHostRequirement {
    /// The Environment whose `hostRequirements` held it, by `(document,
    /// environment)`; `None` for the Step's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentRef>,
    /// Whether it was an amount or an attribute requirement.
    pub kind: HostRequirementKind,
    /// Its resolved capability name.
    pub name: String,
}

/// The kind of a `hostRequirements` entry (Template Schemas §3.3).
/// Serialized as `"AMOUNT"` or `"ATTRIBUTE"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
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

/// What job creation decided about one Environment a Step considered:
/// whether the Step's Sessions enter it, and if not, which decision of
/// Template Schemas §7.4.1 left it out.
///
/// Serialized in upper case, such as `"ENTERED"` or `"NOT_KNOWN"`.
/// `Entered` is the only status whose Job Environment a Session enters: for
/// a row of a scope other than [`EnvironmentScope::Step`], every other
/// status, including any a later version adds, means it is not entered. So
/// a reader decodes a status it does not know as
/// [`Unrecognized`](Self::Unrecognized) and treats it as not entered. The
/// Step Environments a Session enters are the Step's `step_environments`,
/// which its `Step`-scope rows only record. A
/// later revision may add statuses, so a `match` needs a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum EnvironmentStatus {
    /// Job creation decided the Step's Sessions enter it. For a row of a
    /// scope other than [`EnvironmentScope::Step`], the only status whose
    /// Job Environment is entered.
    Entered,
    /// A `BY_DEFAULT` Environment that a disabled `environment:` entry of
    /// the Step declines (§3.2 item 3.2, §7.4.1 step 4). Its own `enableIf`
    /// is not evaluated for the Step (one that no Step or Service evaluates
    /// is evaluated once for the Job, §4 item 6). Never an attached Environment whose
    /// Environment Template does not list `ENV_PARAMS`: it behaves as
    /// `ALWAYS`, and a disabled entry has no effect on it (§4 item 4).
    Declined,
    /// Its own `enableIf` (§4 item 6) is `false` for the Step (§7.4.1 step
    /// 6).
    Disabled,
    /// An earlier Environment of its `exclusiveGroup` remains in the Step's
    /// set (§4 item 7, §7.4.1 step 6). Its own `enableIf` is still
    /// evaluated for the Step unless it reads a missing value, and its
    /// `hostRequirements` resolved unless that is `false` or a value is
    /// missing, only so that their errors are reported.
    Superseded,
    /// Given only by [`known_environment_statuses`](crate::known_environment_statuses), before the Job is
    /// created, never by job creation: which of the others it is, or for an
    /// `ON_REQUEST` one whether the Step considers it at all, depends on an
    /// `enableIf` that is not known before then (§4, after item 11; §7.6
    /// rule 5), or the Step has an error from §7.4.1 steps 2–4, so it has
    /// no fixed set.
    NotKnown,
    /// A status this version does not know, decoded from JSON that a later
    /// version wrote: for a row of a scope other than
    /// [`EnvironmentScope::Step`], the Job Environment is not entered. The
    /// status itself is
    /// lost, so any two unknown statuses decode equal. Job creation never
    /// writes it, and serializing it is an error, so a reader cannot write
    /// back a status it lost.
    #[serde(other, skip_serializing)]
    Unrecognized,
}

/// Where an Environment of a Job comes from, the three parts of the Job's
/// Environment order (Template Schemas §1.1 item 7).
///
/// Serialized as `"ATTACHED"`, `"JOB"` or `"STEP"`. A reader rejects a
/// scope it does not know, and with it the whole Step, since it cannot
/// tell which Environment the row names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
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
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepEnvironmentStatus {
    /// The document that declares it. Job creation writes
    /// [`Document::EnvironmentTemplate`] for an attached one, else
    /// [`Document::JobTemplate`].
    pub document: Document,
    /// The Environment's `name`, as [`EnvironmentRef::environment`] names it.
    pub environment: String,
    /// Its part of the Job's Environment order. `Attached` exactly when
    /// `document` is an Environment Template.
    pub scope: EnvironmentScope,
    /// What job creation decided about it ([`EnvironmentStatus`]).
    pub status: EnvironmentStatus,
    /// The Environment's `exclusiveGroup` (Template Schemas §4 item 7),
    /// whatever its `status`; `None` for one without, which includes every
    /// Step Environment (the field is not permitted there). Not serialized
    /// when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_group: Option<String>,
    /// For a `Superseded` one, the member of its `exclusiveGroup` the Step's
    /// Sessions enter: the earliest one in the Job's Environment order that
    /// remains in the Step's set (§7.4.1 step 6). `None` for every other
    /// `status`, and, from [`known_environment_statuses`](crate::known_environment_statuses), when which one
    /// that is is not known. Not serialized when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<SupersedingEnvironment>,
}

/// The Environment that superseded another for a Step
/// ([`StepEnvironmentStatus::superseded_by`]): an attached or Job
/// Environment, since a Step Environment has no `exclusiveGroup`. `environment`
/// and `document` identify it among the Job's Environments, also when an
/// attached Environment and a Job Environment share a name; `scope`
/// follows from `document` and is given so the winner's status item can
/// be matched on the same three fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupersedingEnvironment {
    /// The document that declares it, as in
    /// [`StepEnvironmentStatus::document`].
    pub document: Document,
    /// The Environment's `name`.
    pub environment: String,
    /// Its part of the Job's Environment order: `Attached` or `Job`.
    pub scope: EnvironmentScope,
}

/// An enabled `environment:` entry with `required: false` that resolved to
/// no Environment (Template Schemas §3.2.1 item 2), so it has no effect.
/// Job creation reports no warning for it; this record is how a consumer
/// learns of it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionalEntryNotFound {
    /// The entry's 0-based index in the Step template's `dependencies`
    /// (the Job Template path `steps[i] -> dependencies[j]`).
    /// [`Step::dependencies`](super::Step::dependencies) keeps only the
    /// Step's `step:` entries, so this is not an index into that list.
    /// In a Service's statuses ([`Service::environment_statuses`](super::Service::environment_statuses),
    /// `SERVICE`) it is the entry's index in that Service template's
    /// `dependencies` (the path `services[k] -> dependencies[j]`), despite the
    /// name.
    pub step_template_dependency_index: usize,
    /// The Environment name the entry gives.
    pub environment: String,
}

/// Every Environment one Step considered ([`Step::environment_statuses`](super::Step::environment_statuses)), with whether
/// its Sessions enter it, and its optional entries that named nothing; or,
/// from [`known_environment_statuses`](crate::known_environment_statuses), what is known of them before the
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepEnvironmentStatuses {
    /// The considered Environments. Job creation lists them in the Job's
    /// Environment order: attached ones in attachment order, then the Job
    /// Template's `jobEnvironments`, then the Step's `stepEnvironments`,
    /// each in written order; a decoded Step's rows are read as written.
    /// The `Entered` ones of a scope other than
    /// [`EnvironmentScope::Step`], in their order, are the Job Environments
    /// ([`Job::entered_job_environments`](super::Job::entered_job_environments)),
    /// and a Job Environment with no row is not entered.
    pub environments: Vec<StepEnvironmentStatus>,
    /// The Step's enabled `required: false` entries that named no
    /// Environment, in the Step template's `dependencies` order. Not
    /// serialized when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_entries_not_found: Vec<OptionalEntryNotFound>,
}

impl StepEnvironmentStatuses {
    /// The rows of the Job Environments the Step's Sessions enter, in
    /// order: the [`EnvironmentStatus::Entered`] rows whose scope is not
    /// [`EnvironmentScope::Step`]. The one home of that rule, which
    /// [`Job::entered_job_environments`](super::Job::entered_job_environments)
    /// and the two `Step` methods that read the statuses share, and so do
    /// their Service forms ([`Job::service_entered_job_environments`](super::Job::service_entered_job_environments),
    /// [`Service::enters_job_environment`](super::Service::enters_job_environment)).
    pub(super) fn entered_job_environment_rows(
        &self,
    ) -> impl Iterator<Item = &StepEnvironmentStatus> {
        self.environments
            .iter()
            .filter(|s| s.scope != EnvironmentScope::Step && s.status == EnvironmentStatus::Entered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A status that a later version wrote decodes as `Unrecognized`, and
    /// `Unrecognized` cannot be written back; an unknown scope still fails.
    #[test]
    fn an_unknown_status_decodes_as_unrecognized_and_cannot_be_written() {
        let row = |scope: &str, status: &str| {
            format!(
                r#"{{"document":{{"kind":"JobTemplate"}},"environment":"A","scope":"{scope}","status":"{status}"}}"#
            )
        };
        for status in ["LATER", "", "entered", "Entered"] {
            let decoded: StepEnvironmentStatus = serde_json::from_str(&row("JOB", status)).unwrap();
            assert_eq!(
                decoded.status,
                EnvironmentStatus::Unrecognized,
                "{status:?}"
            );
            let err = serde_json::to_string(&decoded).unwrap_err();
            assert!(err.to_string().contains("Unrecognized"), "{err}");
        }
        assert_eq!(
            serde_json::to_string(&EnvironmentStatus::Unrecognized)
                .unwrap_err()
                .to_string(),
            "the enum variant EnvironmentStatus::Unrecognized cannot be serialized"
        );
        // Every status this version writes reads back as itself.
        for status in [
            EnvironmentStatus::Entered,
            EnvironmentStatus::Declined,
            EnvironmentStatus::Disabled,
            EnvironmentStatus::Superseded,
            EnvironmentStatus::NotKnown,
        ] {
            let json = serde_json::to_string(&status).unwrap();
            assert_eq!(
                serde_json::from_str::<EnvironmentStatus>(&json).unwrap(),
                status
            );
        }
        // The status itself is lost: two unknown statuses decode equal.
        let [a, b] = ["LATER", "OTHER"].map(|status| {
            serde_json::from_str::<StepEnvironmentStatus>(&row("JOB", status)).unwrap()
        });
        assert_eq!(a, b);
        // A number is not a status of any version. serde also reads a unit
        // variant from a one-key map, so `{"LATER": null}` is an unknown
        // status too, and `{"ENTERED": 5}` is not one.
        assert!(serde_json::from_str::<EnvironmentStatus>("1").is_err());
        assert_eq!(
            serde_json::from_str::<EnvironmentStatus>(r#"{"LATER":null}"#).unwrap(),
            EnvironmentStatus::Unrecognized
        );
        assert!(serde_json::from_str::<EnvironmentStatus>(r#"{"ENTERED":5}"#).is_err());
        assert_eq!(
            serde_json::from_str::<EnvironmentStatus>(r#"{"ENTERED":null}"#).unwrap(),
            EnvironmentStatus::Entered
        );
        let err = serde_json::from_str::<StepEnvironmentStatus>(&row("LATER_SCOPE", "ENTERED"))
            .unwrap_err();
        assert!(
            err.to_string().contains("unknown variant `LATER_SCOPE`"),
            "{err}"
        );
    }
}
