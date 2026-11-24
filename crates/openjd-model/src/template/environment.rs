// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Environment types per spec §4.

use super::actions::EnvironmentActions;
use super::constrained_strings::Description;
use super::env_parameters::EnvironmentParameterDefinition;
use super::expr_field::ExprField;
use super::host_requirements::HostRequirements;
use crate::format_string::FormatString;
use crate::job::EnvironmentStatus;
use crate::types::{EndOfLine, FileType};
use serde::Deserialize;
use std::collections::HashMap;

/// §4 Environment
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub struct Environment {
    pub name: String,
    pub description: Option<Description>,
    /// §4 item 3 `envParameterDefinitions` (`ENV_PARAMS` extension): the
    /// parameters a Step may supply through an `environment:` entry of its
    /// `dependencies`. Template validation rejects the field without
    /// `ENV_PARAMS` and on a `stepEnvironments` entry.
    pub env_parameter_definitions: Option<Vec<EnvironmentParameterDefinition>>,
    /// §4 item 4 `activation` (`ENV_PARAMS` extension): which Sessions enter
    /// this Environment. Absent means [`EnvironmentActivation::ByDefault`] in
    /// a document that lists `ENV_PARAMS`; see [`activation`](Self::activation).
    /// Template validation rejects the field without `ENV_PARAMS` and on a
    /// `stepEnvironments` entry.
    pub activation: Option<EnvironmentActivation>,
    /// §4 item 5 `hostRequirements` (`ENV_PARAMS` extension): requirements
    /// on the Worker Host that every Session entering this Environment must
    /// satisfy, in addition to the Step's. The Step's type and constraints.
    /// Its format strings are resolved at job creation once for each Step
    /// whose Sessions enter the Environment, with that Step's effective
    /// values, and combined with the Step's own (§3.3.3); see
    /// [`job::Step::host_requirements`](crate::job::Step::host_requirements).
    /// Template validation rejects the field without `ENV_PARAMS` and on a
    /// `stepEnvironments` entry.
    pub host_requirements: Option<HostRequirements>,
    /// §4 item 6 `enableIf` (`ENV_PARAMS`): an expression field
    /// of type `bool` (§7.6) deciding whether a Step's Sessions enter this
    /// Environment. Permitted on every position: a `jobEnvironments` entry,
    /// a `stepEnvironments` entry, and an Environment Template's
    /// `environment`. Template validation checks it in the scope §7.3.2 gives:
    /// for a Job Environment or an Environment Template, exactly its
    /// `hostRequirements` scope; for a Step
    /// Environment, the Step's template scope. Job creation resolves it once
    /// for each Step that the Environment applies to (§3.2 constraint 7) and
    /// for which no earlier Environment of its `exclusiveGroup` supersedes
    /// it, with that Step's concrete effective values (§3.2.2 item 2; it is
    /// not evaluated, and does not disable the Environment, when it reads a
    /// value that is missing, fails to resolve, or does not convert), and a
    /// Step for which it is `false` does not enter it. It never decides
    /// constraint 7: such a Step must supply every parameter without a
    /// `default` whatever the field is.
    #[serde(default, deserialize_with = "super::expr_field::deserialize_enable_if")]
    pub enable_if: Option<ExprField>,
    /// §4 item 7 `exclusiveGroup` (`ENV_PARAMS` extension): a name shared
    /// by Environments of which a Step's Sessions enter at most one. For
    /// each Step, of the Environments its Sessions would enter that share a
    /// group and whose `enableIf` is not `false` for it, only the first in
    /// the Job's Environment order (§1.1 item 7) is entered; the others are
    /// *superseded* for the Step, which disables them for it (§3.2.2), so
    /// the Step's values for them are not checked. They still apply to the
    /// Step, so constraint 7 still holds for them (§3.2 constraint 7). Job
    /// creation takes them in that order, and once one is entered, it does
    /// not evaluate the `enableIf` of the later ones for the Step (§7.4.1
    /// step 6, before the value checks of step 7). Template
    /// validation checks that the value is an `<Identifier>` (§7.1), and
    /// rejects the field without `ENV_PARAMS`, on a `stepEnvironments`
    /// entry, and on an Environment with `activation: ALWAYS` (constraint
    /// 1).
    pub exclusive_group: Option<String>,
    pub script: Option<EnvironmentScript>,
    pub variables: Option<HashMap<String, FormatString>>,
}

impl Environment {
    /// `activation` with its default applied (§4 item 4: absent means
    /// `BY_DEFAULT`), as it applies in a document that lists `ENV_PARAMS`.
    ///
    /// An Environment from a document that does not list `ENV_PARAMS`
    /// behaves as one with `activation: ALWAYS` and no `enableIf`, except
    /// that a Step's disabled `environment:` entry for it has no effect and
    /// is not an error (§4 item 4, §3.2 item 3.2). Job creation applies this
    /// to each attached Environment Template that does not list the
    /// extension; see
    /// [`create_job_with_environment_templates`](crate::create_job_with_environment_templates).
    /// This method does not know the document, so it returns the value as
    /// written, or `BY_DEFAULT`. In a Job Template that does not list
    /// `ENV_PARAMS` the two readings agree: no Step has an `environment:`
    /// entry and no Environment has an `enableIf`, so every Session enters
    /// every Job Environment either way.
    #[must_use]
    pub fn activation(&self) -> EnvironmentActivation {
        self.activation.unwrap_or_default()
    }

    /// Whether a Step's Sessions are known before the Job is created to enter
    /// the Environment (§4, after item 10), where `enabled` is what its own
    /// `enableIf` is known to be (§7.6 rule 5; `Some(true)` when absent) and
    /// `entry` what the Step's `environment:` entry for it is known to be:
    /// always for `ALWAYS`, which cannot be disabled or declined (§3.2.2
    /// item 6); for `BY_DEFAULT` when its `enableIf` is known to be `true`
    /// and the Step has no entry for it or one known to be enabled (a
    /// disabled entry declines it, and an undetermined one may, §3.2 item
    /// 3.2); and for `ON_REQUEST` when its `enableIf` is known to be `true`
    /// and an entry known to be enabled requests it.
    ///
    /// Template validation decides with what is known before the Job is
    /// created (§7.6 rule 5), job creation with what it evaluated, so the
    /// two read the rule from one place; [`decide_job_environments`] then
    /// applies the `exclusiveGroup` rule. It applies, or not, by its
    /// `activation` and the entry ([`applies`](Self::applies)). One that
    /// applies is entered when it cannot be disabled (`ALWAYS`, for which an
    /// `enableIf` that is `false` is an error the caller reports, §3.2.2
    /// item 6) or its `enableIf` is `true`, and disabled when that is
    /// `false`. One that does not apply is declined by a disabled entry
    /// (`BY_DEFAULT`), or not considered.
    ///
    /// Whether it applies is not what constraint 7 reads: that does not
    /// depend on its `enableIf` or its group (§3.2 constraint 7).
    pub(crate) fn certainly_entered(&self, enabled: Option<bool>, entry: KnownEntry) -> bool {
        self.applies(true, entry) == Known::Entered
            && (!self.activation().can_be_disabled() || enabled == Some(true))
    }

    /// The `activation` the Environment behaves with in a document that
    /// lists `ENV_PARAMS` exactly when `lists_env_params`: `ALWAYS` in one
    /// that does not, whatever it writes (§4 item 4), else
    /// [`activation`](Self::activation).
    pub(crate) fn effective_activation(&self, lists_env_params: bool) -> EnvironmentActivation {
        if lists_env_params {
            self.activation()
        } else {
            EnvironmentActivation::Always
        }
    }

    /// Whether the Environment applies to a Step whose `environment:` entry
    /// for it is `entry` (§4 item 4, §3.2 item 3.2, §3.2 constraint 7),
    /// before its own `enableIf` and its `exclusiveGroup`; see
    /// [`EnvironmentActivation::applies`]. One from a document that does not
    /// list `ENV_PARAMS` applies to every Step.
    pub(crate) fn applies(&self, lists_env_params: bool, entry: KnownEntry) -> Known {
        self.effective_activation(lists_env_params).applies(entry)
    }

    /// What a Step's disabled `environment:` entry naming the Environment
    /// does (§3.2 item 3.2): none for one from a document that does not
    /// list `ENV_PARAMS` (§4 item 4), else
    /// [`EnvironmentActivation::disabled_entry_effect`].
    pub(crate) fn disabled_entry_effect(&self, lists_env_params: bool) -> DisabledEntryEffect {
        if lists_env_params {
            self.activation().disabled_entry_effect()
        } else {
            DisabledEntryEffect::NoEffect
        }
    }

    /// Whether the Environment defines any of the `WRAP_ACTIONS` hooks
    /// (RFC 0008), which the single-layer rule counts.
    pub(crate) fn defines_wrap_hooks(&self) -> bool {
        self.script
            .as_ref()
            .is_some_and(|s| s.actions.has_any_wrap_hook())
    }

    /// The `exclusiveGroup` that the superseding rule (§4 item 7) applies
    /// with: none for an Environment whose `activation` does not
    /// [allow one](EnvironmentActivation::allows_group) (constraint 1,
    /// reported by template validation).
    pub(crate) fn group(&self) -> Option<&str> {
        self.exclusive_group
            .as_deref()
            .filter(|_| self.activation().allows_group())
    }
}

/// What is known before the Job is created about whether a Step's Sessions
/// enter one Environment (§4, after item 10; §7.6 rule 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Known {
    /// Known to be entered.
    Entered,
    /// Known not to be entered.
    NotEntered,
    /// Decided only when the Job is created.
    Undetermined,
}

/// What §7.4.1 steps 4 and 6 decide about one Environment for one Step, as
/// far as their inputs are known ([`Environment::step_status`]). Job creation
/// knows every input, so it never gets `NotKnown`; template validation gets
/// it wherever an `enableIf` it depends on is not known (§7.6 rule 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownStatus {
    /// The Step considers it, with this status.
    Known(EnvironmentStatus),
    /// The Step does not consider it: an `ON_REQUEST` one it does not
    /// request.
    NotConsidered,
    /// Decided only when the Job is created.
    NotKnown,
}

impl KnownStatus {
    /// The status of an Environment that applies to the Step and can be
    /// disabled, or of a Step Environment, whose own `enableIf` is
    /// `enabled` (`None` when not known): entered when `true`, disabled
    /// when `false`.
    pub(crate) fn from_enable_if(enabled: Option<bool>) -> Self {
        match enabled {
            Some(true) => Self::Known(EnvironmentStatus::Entered),
            Some(false) => Self::Known(EnvironmentStatus::Disabled),
            None => Self::NotKnown,
        }
    }

    /// Whether the Step's Sessions certainly enter it.
    pub(crate) fn certainly_entered(self) -> bool {
        self == Self::Known(EnvironmentStatus::Entered)
    }
}

/// What a Step's `environment:` entry for one Environment is known to be
/// before the Job is created (§3.2 item 3.2, checked-at paragraph; §7.6 rule
/// 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownEntry {
    /// The Step has no entry for the Environment.
    Absent,
    /// An entry whose `enableIf` is absent or known to be `true`.
    Enabled,
    /// An entry whose `enableIf` is known to be `false`: it
    /// requests nothing, declines a `BY_DEFAULT` Environment, is an error
    /// for an `ALWAYS` one, and has no effect on one from a document that
    /// does not list `ENV_PARAMS`.
    Disabled,
    /// An entry whose `enableIf` is not known before the Job is created
    /// (§7.6 rule 5), decided then.
    Undetermined,
}

impl KnownEntry {
    /// The state of a Step's entry for an Environment from what is known of
    /// it: disabled, else enabled, else undetermined, else absent.
    pub(crate) fn of(disabled: bool, enabled: bool, undetermined: bool) -> Self {
        if disabled {
            Self::Disabled
        } else if enabled {
            Self::Enabled
        } else if undetermined {
            Self::Undetermined
        } else {
            Self::Absent
        }
    }

    /// The state of an entry whose `enableIf` is known to be `known`
    /// (§7.6 rule 5): `Some(true)` enabled, `Some(false)` disabled, `None`
    /// undetermined.
    pub(crate) fn from_known(known: Option<bool>) -> Self {
        match known {
            Some(true) => Self::Enabled,
            Some(false) => Self::Disabled,
            None => Self::Undetermined,
        }
    }
}

/// §4 item 4 `<EnvironmentActivation>` (`ENV_PARAMS` extension): which Sessions of a
/// Job enter an Environment, and whether its own `enableIf` (§4 item 6) may
/// leave a Step's Sessions out. Values are case-sensitive; an unrecognized
/// value is rejected at decode (constraint 1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EnvironmentActivation {
    /// `ALWAYS`: every Session of the Job enters the Environment, in its
    /// position in the Job's Environment order, and it cannot be disabled
    /// or declined: its `enableIf` being `false` for a Step is an error
    /// (§4 item 4, §3.2.2 item 6), and so is a Step's disabled
    /// `environment:` entry for it (§3.2 item 3.2). Each is reported naming
    /// the Step and the Environment: at template validation when it is
    /// known then (an `enableIf` known to be `false`, §7.6 rule 5, such as
    /// the scalar or `"false"`, on the Environment, or on an entry naming
    /// a Job Environment), otherwise when the Job is created. An
    /// Environment from a document that does not list `ENV_PARAMS` behaves
    /// as `ALWAYS`, but a disabled entry for it has no effect and is not an
    /// error (see [`Environment::activation`]).
    Always,
    /// `BY_DEFAULT`: every Session of the Job enters the Environment, in its
    /// position in the Job's Environment order, except the Sessions of a
    /// Step that declines it with a disabled `environment:` entry (§3.2
    /// item 3.2), of a Step for which its `enableIf` is `false`, and of a
    /// Step for which an earlier Environment of its `exclusiveGroup`
    /// supersedes it (§4 item 7). The default in a document that lists
    /// `ENV_PARAMS`. An Environment from a document that does not list it
    /// behaves as `ALWAYS` instead, except that a disabled entry for it has
    /// no effect (see [`Environment::activation`]).
    #[default]
    ByDefault,
    /// `ON_REQUEST`: only the Sessions of a Step that requests the
    /// Environment through an enabled `environment:` entry of its
    /// `dependencies` enter it, less any for which its `enableIf` is
    /// `false` or an earlier Environment of its `exclusiveGroup` supersedes
    /// it (§4 item 7).
    OnRequest,
}

impl EnvironmentActivation {
    /// Whether an Environment with this `activation`, in a document that
    /// lists `ENV_PARAMS`, applies to a Step whose `environment:` entry for
    /// it is `entry`, before its own `enableIf` and its `exclusiveGroup`
    /// (§4 item 4, §3.2 item 3.2): `ALWAYS` applies to every Step;
    /// `BY_DEFAULT` to every Step but one whose disabled entry declines it;
    /// `ON_REQUEST` to a Step whose enabled entry requests it. An entry
    /// whose `enableIf` is not known leaves a `BY_DEFAULT` or `ON_REQUEST`
    /// one undetermined. Constraint 7 holds for each Environment that
    /// applies (§3.2 constraint 7).
    pub(crate) fn applies(self, entry: KnownEntry) -> Known {
        use KnownEntry::{Absent, Disabled, Enabled, Undetermined};
        match (self, entry) {
            (Self::Always, Absent | Enabled | Disabled | Undetermined)
            | (Self::ByDefault, Absent | Enabled)
            | (Self::OnRequest, Enabled) => Known::Entered,
            (Self::ByDefault | Self::OnRequest, Undetermined) => Known::Undetermined,
            (Self::ByDefault, Disabled) | (Self::OnRequest, Absent | Disabled) => Known::NotEntered,
        }
    }

    /// Whether an Environment with this `activation` can be disabled for a
    /// Step, by its own `enableIf` or by a Step's disabled entry: not for
    /// `ALWAYS`, for which either is an error (§4 item 4, §3.2.2 item 6).
    pub(crate) fn can_be_disabled(self) -> bool {
        match self {
            Self::Always => false,
            Self::ByDefault | Self::OnRequest => true,
        }
    }

    /// Whether an Environment with this `activation` may have an
    /// `exclusiveGroup`: not `ALWAYS` (§4 item 7 constraint 1).
    pub(crate) fn allows_group(self) -> bool {
        match self {
            Self::Always => false,
            Self::ByDefault | Self::OnRequest => true,
        }
    }

    /// What a Step's disabled `environment:` entry does to an Environment
    /// with this `activation`, in a document that lists `ENV_PARAMS` (§3.2
    /// item 3.2): it declines a `BY_DEFAULT` one, requests nothing of an
    /// `ON_REQUEST` one, and is an error for an `ALWAYS` one, which no
    /// Step can leave out (§3.2.2 item 6).
    pub(crate) fn disabled_entry_effect(self) -> DisabledEntryEffect {
        match self {
            Self::Always => DisabledEntryEffect::Error,
            Self::ByDefault => DisabledEntryEffect::Declines,
            Self::OnRequest => DisabledEntryEffect::NoEffect,
        }
    }
}

/// What a Step's disabled `environment:` entry does to the Environment it
/// names (§3.2 item 3.2); see [`Environment::disabled_entry_effect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisabledEntryEffect {
    /// None: the Environment is `ON_REQUEST`, or from a document that does
    /// not list `ENV_PARAMS`.
    NoEffect,
    /// The Step declines the `BY_DEFAULT` Environment: its Sessions do not
    /// enter it, and it does not apply to the Step.
    Declines,
    /// An error: the Environment is `ALWAYS`.
    Error,
}

impl EnvironmentActivation {
    /// The value as a template writes it: `ALWAYS`, `BY_DEFAULT`, or
    /// `ON_REQUEST`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "ALWAYS",
            Self::ByDefault => "BY_DEFAULT",
            Self::OnRequest => "ON_REQUEST",
        }
    }
}

/// §4.1 EnvironmentScript
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub struct EnvironmentScript {
    #[serde(rename = "let")]
    pub let_bindings: Option<Vec<String>>,
    pub actions: EnvironmentActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

/// §6 EmbeddedFile
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub struct EmbeddedFile {
    pub name: String,
    #[serde(rename = "type")]
    pub file_type: FileType,
    pub filename: Option<String>,
    pub data: Option<FormatString>,
    pub runnable: Option<bool>,
    #[serde(rename = "endOfLine")]
    pub end_of_line: Option<EndOfLine>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use EnvironmentActivation::{Always, ByDefault, OnRequest};
    use KnownEntry::{Absent, Disabled, Enabled, Undetermined};

    fn env(activation: EnvironmentActivation) -> Environment {
        Environment {
            name: "E".into(),
            description: None,
            env_parameter_definitions: None,
            activation: Some(activation),
            host_requirements: None,
            enable_if: None,
            exclusive_group: None,
            script: None,
            variables: None,
        }
    }

    /// The §4 item 4 / §3.2 item 3.2 table, for every activation and entry.
    #[test]
    fn applies_follows_the_activation_and_entry_table() {
        use Known::{Entered as E, NotEntered as N, Undetermined as U};
        let table = [
            (Always, [E, E, E, E]),
            (ByDefault, [E, E, N, U]),
            (OnRequest, [N, E, N, U]),
        ];
        for (activation, row) in table {
            for (entry, want) in [Absent, Enabled, Disabled, Undetermined]
                .into_iter()
                .zip(row)
            {
                assert_eq!(activation.applies(entry), want, "{activation:?} {entry:?}");
                assert_eq!(env(activation).applies(true, entry), want);
                // Without ENV_PARAMS every Environment behaves as ALWAYS.
                assert_eq!(env(activation).applies(false, entry), E);
            }
        }
    }

    #[test]
    fn a_disabled_entry_declines_by_default_and_is_an_error_for_always() {
        use DisabledEntryEffect::{Declines, Error, NoEffect};
        for (activation, want) in [
            (Always, Error),
            (ByDefault, Declines),
            (OnRequest, NoEffect),
        ] {
            assert_eq!(activation.disabled_entry_effect(), want);
            assert_eq!(env(activation).disabled_entry_effect(true), want);
            // §4 item 4: no effect in a document without ENV_PARAMS.
            assert_eq!(env(activation).disabled_entry_effect(false), NoEffect);
            assert_eq!(env(activation).effective_activation(true), activation);
            assert_eq!(env(activation).effective_activation(false), Always);
        }
    }

    #[test]
    fn only_always_cannot_be_disabled_or_have_a_group() {
        for (activation, want) in [(Always, false), (ByDefault, true), (OnRequest, true)] {
            assert_eq!(activation.can_be_disabled(), want, "{activation:?}");
            assert_eq!(activation.allows_group(), want, "{activation:?}");
        }
        let mut grouped = env(Always);
        grouped.exclusive_group = Some("G".into());
        assert_eq!(grouped.group(), None);
        grouped.activation = Some(ByDefault);
        assert_eq!(grouped.group(), Some("G"));
    }

    /// `certainly_entered` is `applies`, and for an Environment that is not
    /// `ALWAYS`, an `enableIf` known to be `true`.
    #[test]
    fn certainly_entered_combines_applies_with_the_enable_if() {
        let by_default = env(ByDefault);
        for enabled in [Some(true), None, Some(false)] {
            let known_true = enabled == Some(true);
            assert_eq!(by_default.certainly_entered(enabled, Absent), known_true);
            assert_eq!(by_default.certainly_entered(enabled, Enabled), known_true);
            assert!(!by_default.certainly_entered(enabled, Undetermined));
            assert!(!by_default.certainly_entered(enabled, Disabled));
            assert!(!env(OnRequest).certainly_entered(enabled, Absent));
            assert!(env(Always).certainly_entered(enabled, Disabled));
        }
    }
}

/// §4 item 4 `<EnvironmentActivation>` (`ENV_PARAMS` extension): which
/// Sessions of a Job enter an Environment. Values are case-sensitive; an
/// unrecognized value is rejected at decode (constraint 1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EnvironmentActivation {
    /// `ALWAYS`: every Session of the Job enters the Environment, and it
    /// cannot be disabled or declined (§4 item 4, §3.2.2 item 6).
    Always,
    /// `BY_DEFAULT`: every Session of the Job enters the Environment,
    /// except the Sessions of a Step that declines it or for which it is
    /// disabled (§4 items 4, 6 and 7, §3.2 item 3.2). The default in a
    /// document that lists `ENV_PARAMS`.
    #[default]
    ByDefault,
    /// `ON_REQUEST`: only the Sessions of a Step that requests the
    /// Environment through an enabled `environment:` entry of its
    /// `dependencies` enter it (§4 item 4).
    OnRequest,
}

impl EnvironmentActivation {
    /// Whether an Environment with this `activation` may have an
    /// `exclusiveGroup`: not `ALWAYS` (§4 item 7 constraint 1).
    pub(crate) fn allows_group(self) -> bool {
        match self {
            Self::Always => false,
            Self::ByDefault | Self::OnRequest => true,
        }
    }

    /// The value as a template writes it: `ALWAYS`, `BY_DEFAULT`, or
    /// `ON_REQUEST`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "ALWAYS",
            Self::ByDefault => "BY_DEFAULT",
            Self::OnRequest => "ON_REQUEST",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EnvironmentActivation::{Always, ByDefault, OnRequest};
    use KnownEntry::{Absent, Disabled, Enabled, NotKnown};

    fn env(activation: EnvironmentActivation) -> Environment {
        Environment {
            name: "E".into(),
            description: None,
            env_parameter_definitions: None,
            activation: Some(activation),
            host_requirements: None,
            enable_if: None,
            exclusive_group: None,
            script: None,
            variables: None,
        }
    }

    /// The §4 item 4 / §3.2 item 3.2 table, for every activation and entry.
    #[test]
    fn applies_follows_the_activation_and_entry_table() {
        use KnownApplicability::{Applies as A, DoesNotApply as D, NotKnown as N};
        let table = [
            (Always, [A, A, A, A]),
            (ByDefault, [A, A, D, N]),
            (OnRequest, [D, A, D, N]),
        ];
        for (activation, row) in table {
            for (entry, want) in [Absent, Enabled, Disabled, NotKnown].into_iter().zip(row) {
                assert_eq!(activation.applies(entry), want, "{activation:?} {entry:?}");
                assert_eq!(env(activation).applies(true, entry), want);
                // Without ENV_PARAMS every Environment behaves as ALWAYS.
                assert_eq!(env(activation).applies(false, entry), A);
            }
        }
    }

    #[test]
    fn a_disabled_entry_declines_by_default_and_is_an_error_for_always() {
        use DisabledEntryEffect::{Declines, Error, NoEffect};
        for (activation, want) in [
            (Always, Error),
            (ByDefault, Declines),
            (OnRequest, NoEffect),
        ] {
            assert_eq!(activation.disabled_entry_effect(), want);
            assert_eq!(env(activation).disabled_entry_effect(true), want);
            // §4 item 4: no effect in a document without ENV_PARAMS.
            assert_eq!(env(activation).disabled_entry_effect(false), NoEffect);
            assert_eq!(env(activation).effective_activation(true), activation);
            assert_eq!(env(activation).effective_activation(false), Always);
        }
    }

    #[test]
    fn only_always_cannot_be_disabled_or_have_a_group() {
        for (activation, want) in [(Always, false), (ByDefault, true), (OnRequest, true)] {
            assert_eq!(activation.can_be_disabled(), want, "{activation:?}");
            assert_eq!(activation.allows_group(), want, "{activation:?}");
        }
        let mut grouped = env(Always);
        grouped.exclusive_group = Some("G".into());
        assert_eq!(grouped.effective_exclusive_group(), None);
        grouped.activation = Some(ByDefault);
        assert_eq!(grouped.effective_exclusive_group(), Some("G"));
    }

    /// `step_status` over every `activation`, entry and `enableIf`, in a
    /// document that lists `ENV_PARAMS` and in one that does not: what
    /// template validation and job creation both decide from.
    #[test]
    fn step_status_combines_applies_with_the_enable_if() {
        use crate::job::EnvironmentStatus::{Declined, Disabled as Off, Entered};
        use KnownStatus::{Known, NotConsidered, NotKnown as Unknown};
        let by_enable_if = |e: Option<bool>| match e {
            Some(true) => Known(Entered),
            Some(false) => Known(Off),
            None => Unknown,
        };
        for enabled in [Some(true), None, Some(false)] {
            for (activation, entry, want) in [
                (Always, Absent, Known(Entered)),
                (Always, Enabled, Known(Entered)),
                (Always, Disabled, Known(Entered)),
                (Always, NotKnown, Known(Entered)),
                (ByDefault, Absent, by_enable_if(enabled)),
                (ByDefault, Enabled, by_enable_if(enabled)),
                (ByDefault, Disabled, Known(Declined)),
                (ByDefault, NotKnown, Unknown),
                (OnRequest, Absent, NotConsidered),
                (OnRequest, Enabled, by_enable_if(enabled)),
                (OnRequest, Disabled, NotConsidered),
                (OnRequest, NotKnown, Unknown),
            ] {
                let e = env(activation);
                assert_eq!(
                    e.step_status(true, entry, enabled),
                    want,
                    "{activation:?} {entry:?} {enabled:?}"
                );
                assert_eq!(
                    e.step_status(true, entry, enabled).certainly_entered(),
                    want == Known(Entered)
                );
                // §4 item 4: without ENV_PARAMS it behaves as ALWAYS.
                assert_eq!(e.step_status(false, entry, enabled), Known(Entered));
            }
        }
    }

    #[test]
    fn activation_decodes_case_sensitively_with_by_default_as_default() {
        for (written, want) in [
            ("ALWAYS", EnvironmentActivation::Always),
            ("BY_DEFAULT", EnvironmentActivation::ByDefault),
            ("ON_REQUEST", EnvironmentActivation::OnRequest),
        ] {
            let got: EnvironmentActivation =
                serde_json::from_value(serde_json::json!(written)).unwrap();
            assert_eq!(got, want);
            assert_eq!(got.as_str(), written);
        }
        assert!(
            serde_json::from_value::<EnvironmentActivation>(serde_json::json!("always")).is_err()
        );
        assert_eq!(
            EnvironmentActivation::default(),
            EnvironmentActivation::ByDefault
        );
    }

    /// `decide_job_environments` over a group in each input state, with
    /// every earlier document known (job creation) and not (template
    /// validation): who is entered, disabled, superseded or not known, and
    /// who superseded whom; `enabled` is not called for one superseded or
    /// one that does not apply, and `superseded` is called for each one
    /// superseded.
    #[test]
    fn decide_job_environments_applies_the_group_rule() {
        use crate::job::EnvironmentStatus::{Declined, Disabled as Off, Entered, Superseded};
        use KnownStatus::{Known, NotConsidered, NotKnown as Unknown};
        let grouped = |activation, group: &str| {
            let mut e = env(activation);
            e.exclusive_group = Some(group.into());
            e
        };
        // Each row: the Environments with their entries and own enableIfs,
        // then for known and not known earlier documents the decisions.
        type Row<'a> = (
            &'a str,
            Vec<(Environment, KnownEntry, Option<bool>)>,
            Vec<(KnownStatus, Option<usize>)>,
            Vec<(KnownStatus, Option<usize>)>,
        );
        let g = |a| grouped(a, "G");
        let rows: Vec<Row> = vec![
            (
                "the first enabled member is entered, the later superseded",
                vec![
                    (g(ByDefault), Absent, Some(true)),
                    (g(ByDefault), Absent, Some(true)),
                ],
                vec![(Known(Entered), None), (Known(Superseded), Some(0))],
                vec![(Unknown, None), (Known(Superseded), None)],
            ),
            (
                "a disabled member lets the next in",
                vec![
                    (g(ByDefault), Absent, Some(false)),
                    (g(ByDefault), Absent, Some(true)),
                ],
                vec![(Known(Off), None), (Known(Entered), None)],
                vec![(Unknown, None), (Unknown, None)],
            ),
            (
                "a member not known to be enabled may take the group",
                vec![
                    (g(ByDefault), Absent, None),
                    (g(ByDefault), Absent, Some(true)),
                    (g(ByDefault), Absent, Some(true)),
                ],
                vec![(Unknown, None), (Unknown, None), (Known(Superseded), None)],
                vec![(Unknown, None), (Unknown, None), (Known(Superseded), None)],
            ),
            (
                "an entry not known: not certain, but it may take the group",
                vec![
                    (g(ByDefault), NotKnown, Some(true)),
                    (g(ByDefault), Absent, Some(true)),
                    (g(OnRequest), NotKnown, Some(true)),
                ],
                vec![(Unknown, None), (Unknown, None), (Unknown, None)],
                vec![(Unknown, None), (Unknown, None), (Unknown, None)],
            ),
            (
                "declined and not requested members take no part",
                vec![
                    (g(ByDefault), Disabled, Some(true)),
                    (g(OnRequest), Absent, Some(true)),
                    (g(ByDefault), Absent, Some(true)),
                ],
                vec![
                    (Known(Declined), None),
                    (NotConsidered, None),
                    (Known(Entered), None),
                ],
                vec![
                    (Known(Declined), None),
                    (NotConsidered, None),
                    (Unknown, None),
                ],
            ),
            (
                "another group and an ungrouped one are decided alone",
                vec![
                    (g(ByDefault), Absent, Some(true)),
                    (grouped(ByDefault, "H"), Absent, Some(true)),
                    (env(ByDefault), Absent, Some(false)),
                    (env(Always), Absent, Some(false)),
                ],
                vec![
                    (Known(Entered), None),
                    (Known(Entered), None),
                    (Known(Off), None),
                    (Known(Entered), None),
                ],
                vec![
                    (Unknown, None),
                    (Unknown, None),
                    (Known(Off), None),
                    (Known(Entered), None),
                ],
            ),
            (
                // Constraint 1, reported by template validation: an ALWAYS
                // Environment's group has no effect.
                "an ALWAYS member's group has no effect",
                vec![
                    (g(Always), Absent, Some(true)),
                    (g(ByDefault), Absent, Some(true)),
                ],
                vec![(Known(Entered), None), (Known(Entered), None)],
                vec![(Known(Entered), None), (Unknown, None)],
            ),
        ];
        for (name, envs, known, not_known) in &rows {
            for (earlier_known, want) in [(true, known), (false, not_known)] {
                let mut asked = Vec::new();
                let mut superseded = Vec::new();
                let got = decide_job_environments(
                    envs.iter().map(|(e, entry, _)| (e, *entry, true)),
                    true,
                    earlier_known,
                    |i| {
                        asked.push(i);
                        envs[i].2
                    },
                    |i| superseded.push(i),
                );
                let got: Vec<_> = got.iter().map(|d| (d.status, d.superseded_by)).collect();
                assert_eq!(
                    &got, want,
                    "{name}, earlier documents known: {earlier_known}"
                );
                for (i, (status, _)) in got.iter().enumerate() {
                    assert_eq!(
                        superseded.contains(&i),
                        *status == Known(Superseded),
                        "{name}: superseded({i})"
                    );
                    // Neither a superseded one nor one that does not apply
                    // is asked for its enableIf.
                    if *status == Known(Superseded)
                        || envs[i].0.applies(true, envs[i].1) == KnownApplicability::DoesNotApply
                    {
                        assert!(!asked.contains(&i), "{name}: enabled({i})");
                    }
                }
            }
        }
        // Without ENV_PARAMS there is no group, and every one is entered.
        let envs = [g(ByDefault), g(ByDefault)];
        let got = decide_job_environments(
            envs.iter().map(|e| (e, Absent, true)),
            false,
            true,
            |_| Some(true),
            |_| panic!("nothing is superseded"),
        );
        assert!(got.iter().all(|d| d.status == Known(Entered)));
        // One that does not decide gets step 4's status alone.
        let got = decide_job_environments(
            envs.iter().map(|e| (e, Absent, false)),
            true,
            true,
            |_| panic!("not asked"),
            |_| panic!("nothing is superseded"),
        );
        assert!(got
            .iter()
            .all(|d| d.status == Known(Entered) && d.superseded_by.is_none()));
    }
}
