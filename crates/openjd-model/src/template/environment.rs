// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Environment types per spec §4.

use super::actions::EnvironmentActions;
use super::constrained_strings::Description;
use super::env_parameters::EnvironmentParameterDefinition;
use super::expr_field::ExprField;
use super::host_requirements::HostRequirements;
use super::service::{ServiceHealthCheck, ServicePortProtocol};
use super::step::{listed_service_names, StepDependency};
use crate::format_string::FormatString;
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
    /// `ENV_PARAMS` and on a `stepEnvironments` entry, and checks the
    /// number of definitions, their names and each definition's own
    /// constraints (§4.5).
    #[serde(default, deserialize_with = "super::deserialize_present")]
    pub env_parameter_definitions: Option<Vec<EnvironmentParameterDefinition>>,
    /// §4 item 4 `activation` (`ENV_PARAMS` extension): which Sessions enter
    /// this Environment. Absent means [`EnvironmentActivation::ByDefault`] in
    /// a document that lists `ENV_PARAMS`; see [`activation`](Self::activation).
    /// Template validation rejects the field without `ENV_PARAMS` and on a
    /// `stepEnvironments` entry.
    #[serde(default, deserialize_with = "super::deserialize_present")]
    pub activation: Option<EnvironmentActivation>,
    /// §4 item 5 `hostRequirements` (`ENV_PARAMS` extension): requirements
    /// on the Worker Host that every Session entering this Environment must
    /// satisfy, in addition to the Step's, with the Step's type and
    /// constraints (§3.3), each object checked on its own, with the §3.3
    /// rules that `ENV_PARAMS` relaxes (an empty object means no
    /// requirements). Its format strings are resolved at job creation once for each Step
    /// whose Sessions enter the Environment, with that Step's effective
    /// values, and combined with the Step's own (§3.3.3); see
    /// [`job::Step::host_requirements`](crate::job::Step::host_requirements).
    /// They are also resolved, only so that their errors are reported, for
    /// each Step for which an earlier Environment of its `exclusiveGroup`
    /// supersedes it, unless its `enableIf` is `false` for the Step or a
    /// value is missing, and once for the Job, with every `Env.*` value
    /// unresolved, when no Step resolves them (§4 items 5 and 7, §7.4.1
    /// step 8).
    /// Template validation rejects the field without `ENV_PARAMS` and on a
    /// `stepEnvironments` entry, and pass 8 checks its format strings in
    /// the Environment's §7.3.2 scope.
    #[serde(default, deserialize_with = "super::deserialize_present")]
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
    /// Step for which it is `false` does not enter it. For a Step for which
    /// an earlier Environment supersedes it, it is evaluated only so that
    /// its errors are reported, with a value that fails to resolve or does
    /// not convert unresolved, and not when it reads a missing value. One
    /// that no Step evaluates is evaluated once for the Job, with every
    /// `Env.*` value unresolved; for a `stepEnvironments` entry that is the
    /// entry of a Step that is stopped, with `Step.Name` concrete and the
    /// Step's `let` bindings unresolved (§4 items 6 and 7, §7.4.1 step 6). It never
    /// decides constraint 7: such a Step must supply every parameter
    /// without a `default` whatever the field is.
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
    /// creation takes them in that order, and once one is entered, it
    /// evaluates the `enableIf` of each later one for the Step only so that
    /// its errors are reported; the result does not change which one the
    /// Step enters (§4 item 7, §7.4.1 step 6). Template
    /// validation checks that the value is an `<Identifier>` (§7.1), and
    /// rejects the field without `ENV_PARAMS`, on a `stepEnvironments`
    /// entry, and on an Environment with `activation: ALWAYS` (constraint
    /// 1).
    #[serde(default, deserialize_with = "super::deserialize_present")]
    pub exclusive_group: Option<String>,
    /// §4 item 8 (RFC 0009) — the Services this Environment depends on,
    /// each a [`StepDependency`] with the `service` key. Requires the
    /// `SERVICE` extension. Permitted only on a `jobEnvironments` entry and
    /// on an Environment Template's `environment`; a `stepEnvironments`
    /// entry follows its Step's `dependencies` and may not give a list of
    /// its own. Listing a Service is what makes `Service.<name>.<port>.port`
    /// / `.connectAddress` available to the Environment's format strings; a
    /// Job Environment that lists an inline Service puts every Step in that
    /// Service's scope (§9.1 rule 3). Held as written: validation reports a
    /// `dependsOn` entry, an unknown Service, or a duplicate with a field
    /// path. See [`listed_services`](Self::listed_services).
    pub dependencies: Option<Vec<StepDependency>>,
    pub script: Option<EnvironmentScript>,
    pub variables: Option<HashMap<String, FormatString>>,
    /// §4 item 12 `ports` (`ENV_DAEMON` extension, RFC 0014): the named
    /// ports of the Environment's daemon, each allocated by the runtime on
    /// `127.0.0.1` and read as `Env.Port.<name>` within this Environment.
    /// Template validation rejects the field without `ENV_DAEMON` and on an
    /// Environment whose script defines no `onDaemonRun`, and checks the
    /// count (1 to 10) and that the names are distinct identifiers (§4.6
    /// constraints 2 and 3).
    #[serde(default, deserialize_with = "super::deserialize_present")]
    pub ports: Option<Vec<EnvironmentDaemonPort>>,
    /// §4 item 13 `healthCheck` (`ENV_DAEMON` extension): how the runtime
    /// probes the daemon, a §9.4 `<ServiceHealthCheck>` read as §4.6 item 2
    /// says. Required on an Environment whose script defines `onDaemonRun`,
    /// with no default, and permitted only there (§4.6 constraints 2 and
    /// 4).
    #[serde(default, deserialize_with = "super::deserialize_present")]
    pub health_check: Option<ServiceHealthCheck>,
    /// §4 item 14 `restartPolicy` (`ENV_DAEMON` extension): how many times
    /// the runtime relaunches the daemon after a failure, each time a
    /// Session enters the Environment (§4.6.2). Absent means
    /// `{ maxRestarts: 0 }`. Permitted only on an Environment whose script
    /// defines `onDaemonRun`.
    #[serde(default, deserialize_with = "super::deserialize_present")]
    pub restart_policy: Option<EnvironmentDaemonRestartPolicy>,
}

/// §4.6.1 `<EnvironmentDaemonPort>` (`ENV_DAEMON` extension): one named
/// port of an Environment's daemon. It has no number: the runtime
/// allocates one on `127.0.0.1` when a Session enters the Environment, so
/// a `port` key is an unknown field.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentDaemonPort {
    /// The port's `<Identifier>`, read as `Env.Port.<name>`.
    pub name: String,
    /// `TCP` (the default) or `UDP`.
    #[serde(default)]
    pub protocol: ServicePortProtocol,
}

/// §4.6.2 `<EnvironmentDaemonRestartPolicy>` (`ENV_DAEMON` extension). It
/// has only `maxRestarts`: a daemon serves the Tasks of one Session, so
/// `completedTasks` is an unknown field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentDaemonRestartPolicy {
    /// `<integer> | <intstring>` (`@fmtstring`), `>= 0`: how many times the
    /// runtime relaunches the daemon, or re-enters its Environment (§4.6
    /// item 4), after a failure, from the time a Session enters the
    /// Environment. The initial launch is not counted. Default
    /// [`DEFAULT_MAX_RESTARTS`](Self::DEFAULT_MAX_RESTARTS). A format string
    /// is resolved at job creation.
    #[serde(
        default,
        deserialize_with = "super::numeric_format_string::deserialize_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_restarts: Option<FormatString>,
}

impl EnvironmentDaemonRestartPolicy {
    /// §4.6.2 default for `maxRestarts`: the daemon is not relaunched, and
    /// its failure fails the Session. An `i64`, as
    /// [`ServiceRestartPolicy::DEFAULT_MAX_RESTARTS`](super::ServiceRestartPolicy::DEFAULT_MAX_RESTARTS) is.
    pub const DEFAULT_MAX_RESTARTS: i64 = 0;
}

impl Environment {
    /// The Service names this Environment lists in `dependencies` with the
    /// `service` key (§4 item 8), in list order. Empty when the list is
    /// absent; a `dependsOn` entry (a validation error) yields nothing here.
    pub fn listed_services(&self) -> impl Iterator<Item = &str> + '_ {
        listed_service_names(self.dependencies.as_deref())
    }

    /// True when this Environment lists any Service in `dependencies` (§4
    /// item 8).
    pub fn depends_on_service(&self) -> bool {
        self.listed_services().next().is_some()
    }

    /// True when this Environment's script defines `onDaemonRun`, so that it
    /// runs a daemon (`ENV_DAEMON`, Template Schemas §4.6).
    #[must_use]
    pub fn defines_daemon(&self) -> bool {
        self.script
            .as_ref()
            .is_some_and(|s| s.actions.on_daemon_run.is_some())
    }

    /// The names of the daemon's `ports` whose protocol is TCP, in order:
    /// the ports a `TCP_CONNECT` health check probes when it names none
    /// (§4 item 13 constraint 1).
    pub fn daemon_tcp_port_names(&self) -> impl Iterator<Item = &str> {
        self.ports
            .iter()
            .flatten()
            .filter(|p| p.protocol == ServicePortProtocol::Tcp)
            .map(|p| p.name.as_str())
    }

    /// True when any format string of this Environment (`variables`,
    /// actions, embedded files, script `let`) references a `Service.*`
    /// value.
    pub fn references_service(&self) -> bool {
        super::service_scope::environment_references_service(self)
    }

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
    /// the Environment (§4, after item 11), where `enabled` is what its own
    /// `enableIf` is known to be (§7.6 rule 5; `Some(true)` when absent) and
    /// `entry` what the Step's `environment:` entry for it is known to be:
    /// always for `ALWAYS`, which cannot be disabled or declined (§3.2.2
    /// item 6); for `BY_DEFAULT` when its `enableIf` is known to be `true`
    /// and the Step has no entry for it or one known to be enabled (a
    /// disabled entry declines it, and one not known may, §3.2 item
    /// 3.2); and for `ON_REQUEST` when its `enableIf` is known to be `true`
    /// and an entry known to be enabled requests it.
    ///
    /// This is before the `exclusiveGroup` rule (§4 item 7). It is not what
    /// constraint 7 reads: whether an Environment applies to a Step does not
    /// depend on its `enableIf` or its group (§3.2 constraint 7).
    pub(crate) fn certainly_entered(&self, enabled: Option<bool>, entry: KnownEntry) -> bool {
        self.known_entrance(enabled, entry) == KnownEntrance::Entered
    }

    /// What is known before the Job is created about whether a Step's
    /// Sessions enter the Environment, where `enabled` is what its own
    /// `enableIf` is known to be and `entry` what the Step's `environment:`
    /// entry for it is known to be (§4, after item 11, its first three
    /// bullets), before the `exclusiveGroup` rule: entered as
    /// [`certainly_entered`](Self::certainly_entered) describes; not
    /// entered when it does not apply ([`applies`](Self::applies)) or its
    /// own `enableIf` is known to be `false` (unless it is `ALWAYS`, which
    /// cannot be disabled); and not known otherwise.
    pub(crate) fn known_entrance(&self, enabled: Option<bool>, entry: KnownEntry) -> KnownEntrance {
        self.known_entrance_in(true, enabled, entry)
    }

    /// [`known_entrance`](Self::known_entrance) for an Environment of a
    /// document that lists `ENV_PARAMS` exactly when `lists_env_params`.
    /// One from a document that does not list it behaves as `ALWAYS` with
    /// no `enableIf` (§4 item 4), so it is known to be entered whatever
    /// `entry` is.
    pub(crate) fn known_entrance_in(
        &self,
        lists_env_params: bool,
        enabled: Option<bool>,
        entry: KnownEntry,
    ) -> KnownEntrance {
        let applies = self.applies(lists_env_params, entry);
        let enabled = if self
            .effective_activation(lists_env_params)
            .can_be_disabled()
        {
            enabled
        } else {
            Some(true)
        };
        match (applies, enabled) {
            (KnownApplicability::DoesNotApply, _) | (_, Some(false)) => KnownEntrance::NotEntered,
            (KnownApplicability::Applies, Some(true)) => KnownEntrance::Entered,
            _ => KnownEntrance::NotKnown,
        }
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
    pub(crate) fn applies(&self, lists_env_params: bool, entry: KnownEntry) -> KnownApplicability {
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
    pub(crate) fn effective_exclusive_group(&self) -> Option<&str> {
        self.exclusive_group
            .as_deref()
            .filter(|_| self.activation().allows_group())
    }
}

/// What is known before the Job is created about whether an Environment
/// applies to a Step or Service (§4, after item 11; §7.6 rule 5): decided
/// from its `activation` and the entity's entry, before its own `enableIf`
/// and its `exclusiveGroup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownApplicability {
    /// Known to apply.
    Applies,
    /// Known not to apply.
    DoesNotApply,
    /// Not known before the Job is created; decided then.
    NotKnown,
}

/// What is known before the Job is created about whether a Step's or
/// Service's Sessions enter one Environment (§4, after item 11; §7.6 rule
/// 5), from whether it applies ([`KnownApplicability`]) and what its own
/// `enableIf` is known to be ([`Environment::known_entrance`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownEntrance {
    /// Known to be entered.
    Entered,
    /// Known not to be entered.
    NotEntered,
    /// Not known before the Job is created; decided then.
    NotKnown,
}

/// Apply the `exclusiveGroup` bullet of §4 (after item 11) to one entity's
/// Environments, given in the Job's Environment order (§1.1 item 7) as each
/// one's [`Environment::effective_exclusive_group`] and its state before the
/// rule ([`Environment::known_entrance`]): one with a group is known to be entered
/// only when, in addition, every earlier one of its group is known not to
/// be entered, and is known not to be entered when an earlier one of its
/// group would, by its state before the rule, be known to be entered, since
/// that one, or one before it, is then the group's first. Any other one
/// keeps its state. Job creation's §7.4.1 step 6 applies the same bullet,
/// with what is known of each Environment of the combined Job, before the
/// Job is created (`check_environment_templates`).
pub(crate) fn apply_exclusive_groups<'g>(
    states: impl IntoIterator<Item = (Option<&'g str>, KnownEntrance)>,
) -> Vec<KnownEntrance> {
    // Per group: whether an earlier member is known to be entered, and
    // whether one is not known.
    let mut seen: std::collections::HashMap<&str, (bool, bool)> = std::collections::HashMap::new();
    states
        .into_iter()
        .map(|(group, state)| {
            let Some(group) = group else {
                return state;
            };
            let earlier = seen.entry(group).or_insert((false, false));
            let result = match (*earlier, state) {
                (_, KnownEntrance::NotEntered) | ((true, _), _) => KnownEntrance::NotEntered,
                ((false, false), KnownEntrance::Entered) => KnownEntrance::Entered,
                _ => KnownEntrance::NotKnown,
            };
            earlier.0 |= state == KnownEntrance::Entered;
            earlier.1 |= state == KnownEntrance::NotKnown;
            result
        })
        .collect()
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
    NotKnown,
}

impl KnownEntry {
    /// The state of a Step's entry for an Environment from what is known of
    /// it: disabled, else enabled, else not known, else absent.
    pub(crate) fn from_entry_flags(disabled: bool, enabled: bool, not_known: bool) -> Self {
        if disabled {
            Self::Disabled
        } else if enabled {
            Self::Enabled
        } else if not_known {
            Self::NotKnown
        } else {
            Self::Absent
        }
    }

    /// The state of an entry whose `enableIf` is known to be `known`
    /// (§7.6 rule 5): `Some(true)` enabled, `Some(false)` disabled, `None`
    /// not known.
    pub(crate) fn from_known_enable_if(known: Option<bool>) -> Self {
        match known {
            Some(true) => Self::Enabled,
            Some(false) => Self::Disabled,
            None => Self::NotKnown,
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
    /// `ON_REQUEST` to a Step whose enabled entry requests it. Whether a
    /// `BY_DEFAULT` or `ON_REQUEST` one applies is not known when the
    /// entry's `enableIf` is not known. Constraint 7 holds for each
    /// Environment that applies (§3.2 constraint 7).
    pub(crate) fn applies(self, entry: KnownEntry) -> KnownApplicability {
        use KnownEntry::{Absent, Disabled, Enabled, NotKnown};
        match (self, entry) {
            (Self::Always, Absent | Enabled | Disabled | NotKnown)
            | (Self::ByDefault, Absent | Enabled)
            | (Self::OnRequest, Enabled) => KnownApplicability::Applies,
            (Self::ByDefault | Self::OnRequest, NotKnown) => KnownApplicability::NotKnown,
            (Self::ByDefault, Disabled) | (Self::OnRequest, Absent | Disabled) => {
                KnownApplicability::DoesNotApply
            }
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
    //! The decode + validate surface is covered by
    //! `tests/integration/test_service_environments.rs` and the
    //! `test_env_params_*` suites; these pin the accessor semantics on bare
    //! structs.

    use super::*;
    use EnvironmentActivation::{Always, ByDefault, OnRequest};
    use KnownEntry::{Absent, Disabled, Enabled, NotKnown};

    fn env(activation: EnvironmentActivation) -> Environment {
        Environment {
            name: "E".into(),
            description: None,
            dependencies: None,
            env_parameter_definitions: None,
            activation: Some(activation),
            host_requirements: None,
            enable_if: None,
            exclusive_group: None,
            script: None,
            variables: None,
            ports: None,
            health_check: None,
            restart_policy: None,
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

    /// `certainly_entered` is `applies`, and for an Environment that is not
    /// `ALWAYS`, an `enableIf` known to be `true`.
    #[test]
    fn certainly_entered_combines_applies_with_the_enable_if() {
        let by_default = env(ByDefault);
        for enabled in [Some(true), None, Some(false)] {
            let known_true = enabled == Some(true);
            assert_eq!(by_default.certainly_entered(enabled, Absent), known_true);
            assert_eq!(by_default.certainly_entered(enabled, Enabled), known_true);
            assert!(!by_default.certainly_entered(enabled, NotKnown));
            assert!(!by_default.certainly_entered(enabled, Disabled));
            assert!(!env(OnRequest).certainly_entered(enabled, Absent));
            assert!(env(Always).certainly_entered(enabled, Disabled));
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

    #[test]
    fn listed_services_follow_the_dependencies_list() {
        let mut e = env(ByDefault);
        assert!(!e.references_service());
        assert!(!e.depends_on_service());
        assert_eq!(e.listed_services().count(), 0);
        e.dependencies = Some(vec![
            StepDependency::on_service("Cache"),
            // A `dependsOn` entry (rejected by validation) is not a Service.
            StepDependency::on_step("Prepare"),
        ]);
        assert_eq!(e.listed_services().collect::<Vec<_>>(), vec!["Cache"]);
        assert!(e.depends_on_service());
        assert!(!e.references_service());
    }

    #[test]
    fn a_reference_is_not_a_listing() {
        // A Job Environment that references a Service without listing it is
        // a validation error; the accessors report the two separately.
        let mut e = env(ByDefault);
        e.variables = Some(
            [(
                "ADDR".to_string(),
                FormatString::new("{{ Service.Cache.main.connectAddress }}").unwrap(),
            )]
            .into_iter()
            .collect(),
        );
        assert!(e.references_service());
        assert!(!e.depends_on_service());
    }
}
