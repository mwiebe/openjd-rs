// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Pass 11: validate or reject `ENV_PARAMS` features (RFC 0010).
//!
//! Seven schema additions are gated by the `ENV_PARAMS` extension:
//! - `envParameterDefinitions` on an `<Environment>` (§4 item 3, §4.5);
//! - `activation` on an `<Environment>` (§4 item 4);
//! - `hostRequirements` on an `<Environment>` (§4 item 5);
//! - `enableIf` on an `<Environment>` (§4 item 6), on every position,
//!   whose value pass 8 checks;
//! - `exclusiveGroup` on an `<Environment>` (§4 item 7);
//! - the `step:` form of a `<StepDependency>`, a synonym of `dependsOn:`
//!   whose Step rules are pass 6's (§3.2 item 2);
//! - the `environment:` form of a `<StepDependency>` (§3.2).
//!
//! A document that lists `ENV_PARAMS` must also list `EXPR` (§1.1 item 3,
//! §1.2 item 3); [`check_expr_prerequisite`] rejects one that does not
//! before any pass runs, so every rule here and in pass 8 takes `EXPR` as
//! listed wherever `ENV_PARAMS` is.
//!
//! Without the extension each use is an error. With it, this pass checks
//! the structural rules that do not involve format strings:
//!
//! - §4 item 3 constraints 1–3: 1–50 definitions with unique names; §4,
//!   after item 11: no `envParameterDefinitions`, `activation`, or
//!   `hostRequirements` on a `stepEnvironments` entry; §4 item 4: no
//!   `enableIf` known to be `false` on an Environment with `activation: ALWAYS`,
//!   which cannot be disabled (§3.2.2 item 6);
//! - §4.5 and its item 2: each type's definition checks (every Job
//!   Parameter type is available, since `EXPR` is listed), which include
//!   those of a
//!   `userInterface`, `objectType`, or `dataFlow` (permitted, and
//!   informational);
//! - §4.5 item 2: a literal `default` against
//!   the parameter's type and constraints; item 1: a non-literal list
//!   `default` is a single `{{ }}` expression;
//! - §3.2 constraints 2–4 and 8 for every `environment:`
//!   entry, and the forms of a literal value that no parameter type accepts
//!   (an object, `null`, a list nested too deeply);
//! - §3.2 item 3.2: an entry whose `enableIf` is known to be `false` (§7.6
//!   rule 5) and that names a `jobEnvironments` entry with `activation:
//!   ALWAYS` is an error, naming the Step and the Environment;
//! - §3.2 constraints 5 and 6 (against literal values) for entries that
//!   name a `jobEnvironments` entry of the same Job Template and whose
//!   `enableIf` is known to be `true`, constraint 6 only where
//!   [`IndexedJobEnvironment::checks_values`] holds;
//! - §3.2 constraint 7 over the `jobEnvironments` entries that apply to
//!   each Step, by their `activation` and the Step's entries alone, for
//!   entries whose `enableIf` is known (the checked-at paragraph; §7.6 rule
//!   5), where a disabled one declines a `BY_DEFAULT` Environment (§3.2
//!   item 3.2). An Environment's own `enableIf` and `exclusiveGroup` do not
//!   matter: a Step must supply its parameters without a `default`
//!   whatever they are.
//!
//! Each `enableIf` is known as [`KnownEnableIfs`] gives it, the same value
//! that passes 8 and 10 read.
//!
//! With `SERVICE` (Template Schemas §3.2, the paragraph before constraint 10) a Job Template's
//! Services have `environment:` entries too, and every rule above applies
//! to them as to a Step's. So do an Environment Template's Services (§1.2
//! item 6 constraint 5), with the document's own `environment` in the place
//! of the Job Environments ([`own_environment_index`]); an entry that names
//! any other Environment is resolved and checked at job creation, and pass
//! 12 adds the rule that an enabled one gives `required: false`.
//!
//! §3.2 constraint 1 (exactly one of `dependsOn`, `step`, and
//! `environment`) is checked with the other dependency rules in pass 6. Format-string
//! values, `default`s, and `enableIf` expressions are checked against their
//! scopes in pass 8.

use super::helpers::{
    validate_environment_name, validate_identifier, validate_parameter_definitions,
    validate_parameter_name_length, EnvPlacement,
};
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use super::helpers::capped_name_list;
use super::EffectiveLimits;
use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::expr_parameters::BoolValue;
use crate::template::{
    DisabledEntryEffect, Environment, EnvironmentParameterDefinition, EnvironmentParameterValue,
    EnvironmentTemplate, FlexFloat, FlexInt, JobTemplate, KnownApplicability, KnownEntry, Service,
    StepDependency, StepTemplate,
};
use crate::types::{JobParameterType, ModelExtension, ValidationContext};

use super::format_strings::KnownEnableIfs;

/// §4 item 3 constraint 2 and §3.2 constraint 4: at most 50 definitions
/// on an Environment and at most 50 entries in a `parameters` map. Fixed
/// by the spec; not raised by `FEATURE_BUNDLE_1`.
const MAX_ENV_PARAMS: usize = 50;

/// The longest list of declared names a constraint 5 message carries.
const MAX_DECLARED_LIST_CHARS: usize = 512;

/// One `jobEnvironments` entry, indexed for the checks of the entries that
/// name it in passes 8 and 11. Built once per template, so each lookup is
/// O(1), the Environment's `enableIf` is parsed once, and the constraint 5
/// list of declared names is built at most once, and only if a message
/// needs it.
pub(crate) struct IndexedJobEnvironment<'a> {
    /// The Environment.
    pub(crate) env: &'a Environment,
    /// What its own `enableIf` is known to be (§7.6 rule 5).
    enabled: Option<bool>,
    /// The definitions its `enableIf` reads ([`enable_if_reads`]).
    reads: Vec<&'a EnvironmentParameterDefinition>,
    /// Their names.
    read_names: HashSet<&'a str>,
    /// The definitions by name; for a duplicated name, the first.
    pub(crate) defs: HashMap<&'a str, &'a EnvironmentParameterDefinition>,
    /// The declared names in written order, each once.
    names: Vec<&'a str>,
    /// The constraint 5 message's list of declared names.
    declared: OnceCell<String>,
}

/// The [`IndexedJobEnvironment`] of each `jobEnvironments` entry, looked up by the
/// name an `environment:` entry gives: the first entry of a duplicated
/// name. For an Environment Template (RFC 0009) the document's own
/// `environment` stands in for the one `jobEnvironments` entry
/// ([`own_environment_index`]): its Services' entries for it are checked as
/// a Job Template Service's entries for a Job Environment are (§1.2 item 6
/// constraint 5).
pub(crate) struct IndexedJobEnvironments<'a> {
    names: HashMap<&'a str, usize>,
    envs: Vec<IndexedJobEnvironment<'a>>,
    /// Which document the Environments are of, for messages.
    owner: EnvsOwner,
}

/// The document whose Environments an [`IndexedJobEnvironments`] indexes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnvsOwner {
    /// A Job Template's `jobEnvironments`.
    JobTemplate,
    /// An Environment Template's `environment` (RFC 0009).
    EnvironmentTemplate,
}

impl<'a> IndexedJobEnvironments<'a> {
    /// The `jobEnvironments` entry an entry naming `name` refers to.
    pub(crate) fn get(&self, name: &str) -> Option<&IndexedJobEnvironment<'a>> {
        self.index_of(name).map(|k| &self.envs[k])
    }

    /// The index of the `jobEnvironments` entry an entry naming `name` refers to.
    fn index_of(&self, name: &str) -> Option<usize> {
        self.names.get(name).copied()
    }
}

/// The [`IndexedJobEnvironments`] of `jt`, empty when it does not list `ENV_PARAMS`: pass
/// 11 then rejects every `environment:` entry and Environment parameter.
pub(crate) fn index_job_environments<'a>(
    jt: &'a JobTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
) -> IndexedJobEnvironments<'a> {
    let envs: &[Environment] = if ctx.profile.has_extension(ModelExtension::EnvParams) {
        jt.job_environments.as_deref().unwrap_or(&[])
    } else {
        &[]
    };
    index_environments(envs, ctx, known, EnvsOwner::JobTemplate)
}

/// The [`IndexedJobEnvironments`] of an Environment Template (RFC 0009, §1.2 item 6
/// constraint 5): its own `environment`, in the place of the one Job
/// Environment, so that an entry of one of its Services that names it
/// resolves to it and is checked against it; empty for a document without
/// an `environment` or one that does not list `ENV_PARAMS`. `known` is
/// [`known_environment_template_enable_ifs`](super::format_strings::known_environment_template_enable_ifs)'s.
pub(crate) fn own_environment_index<'a>(
    et: &'a EnvironmentTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
) -> IndexedJobEnvironments<'a> {
    let envs: &[Environment] = match &et.environment {
        Some(env) if ctx.profile.has_extension(ModelExtension::EnvParams) => {
            std::slice::from_ref(env)
        }
        _ => &[],
    };
    index_environments(envs, ctx, known, EnvsOwner::EnvironmentTemplate)
}

/// The [`IndexedJobEnvironments`] of `envs`, whose `enableIf`s are known as
/// [`KnownEnableIfs::job_environment`] gives them.
fn index_environments<'a>(
    envs: &'a [Environment],
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
    owner: EnvsOwner,
) -> IndexedJobEnvironments<'a> {
    let index = |(k, env): (usize, &'a Environment)| {
        let mut defs = HashMap::new();
        let mut names = Vec::new();
        for d in env.env_parameter_definitions.iter().flatten() {
            if !defs.contains_key(d.name()) {
                defs.insert(d.name(), d);
                names.push(d.name());
            }
        }
        let reads = enable_if_reads(env, ctx);
        IndexedJobEnvironment {
            env,
            enabled: known.job_environment(k),
            read_names: reads.iter().map(|d| d.name()).collect(),
            reads,
            defs,
            names,
            declared: OnceCell::new(),
        }
    };
    let mut names = HashMap::new();
    for (k, env) in envs.iter().enumerate() {
        names.entry(env.name.as_str()).or_insert(k);
    }
    IndexedJobEnvironments {
        names,
        envs: envs.iter().enumerate().map(index).collect(),
        owner,
    }
}

impl IndexedJobEnvironment<'_> {
    /// Whether template validation checks a Step's values for the
    /// Environment against their types and constraints (constraint 6, for
    /// literal values in pass 11), where `entry` is what is known of the
    /// Step's `environment:` entry for it and `supplied` that entry's
    /// `parameters`. Pass 8 checks a format-string value in full under
    /// [`certainly_resolved`](Self::certainly_resolved), which includes this.
    ///
    /// Constraint 6 does not apply to a Step for which the Environment is
    /// disabled (§3.2.2), and a check before job creation reports only a
    /// violation that holds whatever the values unknown then turn out to be
    /// (the checked-at paragraph of §3.2; §7.6 rule 5). So the values are
    /// checked only when the Step is certainly not left out:
    /// - the entry is absent or known to be enabled: a disabled one
    ///   supplies nothing (§3.2 item 3.2), and one not known may be
    ///   disabled;
    /// - the Environment applies to the Step (constraint 7);
    /// - the Environment has no `exclusiveGroup` (§4 item 7): an attached
    ///   Environment of its group may come first and supersede it. This is
    ///   the rule [`decide_job_environments`](crate::template::decide_job_environments)
    ///   applies with `earlier_documents_known` `false` for the single-layer
    ///   rule; a validator given the attachments would change both;
    /// - and it is certainly entered ([`Environment::step_status`]: its
    ///   `activation` is `ALWAYS`, which cannot be disabled, or its own
    ///   `enableIf` is known not to disable it for the Step,
    ///   [`known_enable_if_for_step`]).
    ///
    /// For any other Step the values are checked when the Job is created.
    /// Constraints 5 and 7 do not depend on this.
    pub(crate) fn checks_values(
        &self,
        entry: KnownEntry,
        supplied: Option<&BTreeMap<String, EnvironmentParameterValue>>,
    ) -> bool {
        matches!(entry, KnownEntry::Absent | KnownEntry::Enabled)
            && self.env.effective_exclusive_group().is_none()
            && self
                .env
                .step_status(
                    true,
                    entry,
                    known_enable_if_for_step(self.enabled, &self.reads, supplied),
                )
                .certainly_entered()
    }

    /// Which of the Step's values for the Environment job creation
    /// certainly resolves, where `entry` and `supplied` are as for
    /// [`checks_values`](Self::checks_values): every one where those
    /// values are checked, and otherwise each one the Environment's own
    /// `enableIf` reads, since evaluating it for the Step needs the value
    /// (§3.2.2 item 2). Pass 8 checks those values in full and the others
    /// only for names that resolve nowhere and exceeded budgets (Template
    /// Schemas §7.4.2, as the RFC 0011 change to the specification proposes
    /// it). The `enableIf` is evaluated for the Step whatever it turns out
    /// to be where the entry is absent or known to be enabled, the
    /// Environment applies to the Step, and no Environment of an
    /// `exclusiveGroup` can supersede it. Decided once for the entry; the
    /// result tells a parameter's name in O(1).
    pub(crate) fn certainly_resolved(
        &self,
        entry: KnownEntry,
        supplied: Option<&BTreeMap<String, EnvironmentParameterValue>>,
    ) -> impl Fn(&str) -> bool + '_ {
        let all = self.checks_values(entry, supplied);
        let read = matches!(entry, KnownEntry::Absent | KnownEntry::Enabled)
            && self.env.effective_exclusive_group().is_none()
            && self.env.applies(true, entry) == KnownApplicability::Applies;
        move |name| all || (read && self.read_names.contains(name))
    }
}

/// For each Environment of `job_envs`, the names of its parameters whose
/// `default` some Step of `steps` (or, with `SERVICE`, some Service of
/// `services`) is known to take (§4.5 item 2): a Step whose first
/// `environment:` entry naming the Environment (a second is a constraint 3
/// error) does not supply the parameter, or that has no such entry, and
/// for which job creation [certainly resolves](IndexedJobEnvironment::certainly_resolved)
/// the value. Empty for an entry that is not the one its name resolves to
/// (a duplicated name, reported elsewhere), which no Step's entry reaches.
/// One pass over the Steps' `dependencies` entries, each checked against
/// at most the 50 definitions of the Environment it names.
pub(crate) fn defaults_taken<'a>(
    steps: &[StepTemplate],
    services: &[Service],
    job_envs: &IndexedJobEnvironments<'a>,
    known: &KnownEnableIfs,
) -> Vec<HashSet<&'a str>> {
    let mut taken = vec![HashSet::new(); job_envs.envs.len()];
    // The number of Steps with an entry naming each Environment.
    let mut with_entry = vec![0usize; job_envs.envs.len()];
    let mut take =
        |k: usize,
         entry: KnownEntry,
         supplied: Option<&BTreeMap<String, EnvironmentParameterValue>>| {
            let index = &job_envs.envs[k];
            let resolved = index.certainly_resolved(entry, supplied);
            for &name in &index.names {
                if !supplied.is_some_and(|p| p.contains_key(name)) && resolved(name) {
                    taken[k].insert(name);
                }
            }
        };
    // Every Step, then (Template Schemas §9 item 4) every Service, which
    // takes defaults as a Step does.
    type KnownEntryOf<'k> = Box<dyn Fn(usize) -> Option<bool> + 'k>;
    let requesters: Vec<(Option<&[StepDependency]>, KnownEntryOf<'_>)> = steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let known_entry: Box<dyn Fn(usize) -> Option<bool>> =
                Box::new(move |j| known.entry(i, j));
            (step.dependencies.as_deref(), known_entry)
        })
        .chain(services.iter().enumerate().map(|(k, svc)| {
            let known_entry: Box<dyn Fn(usize) -> Option<bool>> =
                Box::new(move |j| known.service_entry(k, j));
            (svc.dependencies.as_deref(), known_entry)
        }))
        .collect();
    for (dependencies, known_entry) in &requesters {
        let mut seen = HashSet::new();
        for (j, d) in dependencies.iter().copied().flatten().enumerate() {
            let Some(name) = d.environment().filter(|n| seen.insert(*n)) else {
                continue;
            };
            let Some(k) = job_envs.index_of(name) else {
                continue;
            };
            with_entry[k] += 1;
            let entry = KnownEntry::from_known_enable_if(known_entry(j));
            take(k, entry, d.parameters.as_ref().map(|p| &p.0));
        }
    }
    // The Steps and Services with no entry take the defaults alike.
    for (k, n) in with_entry.into_iter().enumerate() {
        let reached = job_envs.index_of(job_envs.envs[k].env.name.as_str()) == Some(k);
        if reached && n < requesters.len() {
            take(k, KnownEntry::Absent, None);
        }
    }
    taken
}

/// The §3.2 constraint 7 message for the Step or (RFC 0009) Service, as
/// `noun` says, named `entity`: `missing` holds each Environment's label and
/// its missing parameter names, in order. It opens with what is wrong (the
/// entity and the parameters it does not supply), then gives the rule.
/// `why` says which Environments apply to the entity, and cites the rule.
/// A label in `disabled` names an Environment the entity has an
/// `environment:` entry for whose `enableIf` disabled it (§3.2 item 3.2),
/// which its group says, since a reader would otherwise take the entity's
/// entry as enabled. The
/// message also says that the Environments' own `enableIf` does not
/// matter, since constraint 7 is checked whatever it is (§3.2 constraint
/// 7).
///
/// One message lists every missing parameter of the Environments `why`
/// names, so the report grows with the number of Steps and not with Steps
/// times parameters. The list holds at most 50 names and
/// [`MAX_DECLARED_LIST_CHARS`] characters (the first name is always
/// listed, however long), then "and N more".
pub(crate) fn missing_parameters_message<L: AsRef<str>>(
    noun: &str,
    entity: &str,
    missing: &[(L, Vec<&str>)],
    why: &str,
    disabled: &HashSet<&str>,
) -> String {
    let disabled_note = disabled_note(noun);
    let total: usize = missing.iter().map(|(_, names)| names.len()).sum();
    let mut list = String::new();
    let mut listed = 0usize;
    'groups: for (label, names) in missing {
        let label = label.as_ref();
        let note = if disabled.contains(label) {
            disabled_note.as_str()
        } else {
            ""
        };
        let suffix = format!(" of Environment {label}{note}");
        let mut opened = false;
        for name in names {
            let sep = match (opened, list.is_empty()) {
                (true, _) => ", ",
                (false, true) => "",
                (false, false) => "; ",
            };
            if listed == MAX_ENV_PARAMS
                || (listed > 0
                    && list.len() + sep.len() + name.len() + 2 + suffix.len()
                        > MAX_DECLARED_LIST_CHARS)
            {
                if opened {
                    list.push_str(&suffix);
                }
                break 'groups;
            }
            list.push_str(&format!("{sep}'{name}'"));
            opened = true;
            listed += 1;
        }
        if opened {
            list.push_str(&suffix);
        }
    }
    if total > listed {
        list.push_str(&format!("; and {} more", total - listed));
    }
    let parameters = if total == 1 {
        "parameter"
    } else {
        "parameters"
    };
    format!(
        "{noun} '{entity}' does not supply required {parameters} {list}. In an 'environment:' \
         dependency, a {noun} must supply every parameter without a default of each \
         Environment that applies to it ({why}), whatever that Environment's own enableIf is."
    )
}

/// The note [`missing_parameters_message`] adds to an Environment's group
/// when the requesting entity's entry for it is disabled by its
/// `enableIf`; `noun` is `Step` or `Service`.
fn disabled_note(noun: &str) -> String {
    format!(
        " (the {noun}'s 'environment:' dependency for it is disabled by its enableIf, so it \
         supplies nothing; Template Schemas §3.2 item 3.2)"
    )
}

/// The constraint 7 reason for `jobEnvironments` entries, which completes
/// [`missing_parameters_message`].
pub(crate) const EVERY_JOB_ENVIRONMENT: &str =
    "every jobEnvironments entry with activation ALWAYS, each one with \
     activation BY_DEFAULT that the Step does not decline, and each one \
     with activation ON_REQUEST that the Step requests; Template Schemas §3.2 \
     constraint 7";

/// Constraint 5 (§3.2) for the keys of one `environment:` entry's
/// `parameters`: an Environment that declares
/// no parameters takes none, and every key must name a declared parameter.
/// Only the first undeclared key of an entry lists the declared names, so
/// an entry with many does not repeat the list.
pub(crate) struct SuppliedKeys<'a> {
    /// `Step` or (RFC 0009) `Service`: the kind of entity whose entry
    /// supplies the keys.
    noun: &'a str,
    /// The name of the Step (or Service) whose entry supplies the keys,
    /// which every message names first.
    entity: &'a str,
    /// How messages name the Environment: `'Name'`.
    label: &'a str,
    /// The declared names in written order (each once in a template that
    /// passed validation, which rejects a duplicated name).
    names: &'a [&'a str],
    /// The capped list of `names`, built on first use.
    list: &'a OnceCell<String>,
    params_path: Vec<PathElement>,
    listed: bool,
}

impl<'a> SuppliedKeys<'a> {
    /// The check of Step `entity`'s entry (or, with `noun` `Service`,
    /// Service `entity`'s) whose `parameters` are at `params_path`, for an
    /// Environment labelled `label` that declares `names`; `list` caches
    /// their capped list across entries.
    pub(crate) fn new(
        noun: &'a str,
        entity: &'a str,
        label: &'a str,
        names: &'a [&'a str],
        list: &'a OnceCell<String>,
        params_path: Vec<PathElement>,
    ) -> Self {
        Self {
            noun,
            entity,
            label,
            names,
            list,
            params_path,
            listed: false,
        }
    }

    /// Report, once, an entry that supplies `keys` (in the entry's key
    /// order, which is sorted) to an Environment that declares no
    /// parameters. `true` when it did, so the
    /// caller checks no key: every key would repeat the error.
    pub(crate) fn report_if_none_declared<'k>(
        &self,
        keys: impl ExactSizeIterator<Item = &'k str>,
        errors: &mut ValidationErrors,
    ) -> bool {
        if !self.names.is_empty() || keys.len() == 0 {
            return false;
        }
        let total = keys.len();
        errors.add(
            &self.params_path,
            format!(
                "{} '{}' supplies {} {} to Environment {}, which declares no parameters, so \
                 this entry must not supply any.",
                self.noun,
                self.entity,
                if total == 1 {
                    "parameter"
                } else {
                    "parameters"
                },
                capped_name_list(keys, total),
                self.label,
            ),
        );
        true
    }

    /// Report `key`, which names no declared parameter.
    pub(crate) fn report_undeclared(&mut self, key: &str, errors: &mut ValidationErrors) {
        let problem = format!(
            "{} '{}' supplies parameter '{key}' to Environment {}, which declares no such \
             parameter.",
            self.noun, self.entity, self.label
        );
        let msg = if self.listed {
            problem
        } else {
            self.listed = true;
            let list = self
                .list
                .get_or_init(|| capped_name_list(self.names.iter().copied(), self.names.len()));
            format!("{problem} Declared: {list}.")
        };
        errors.add(&path_field(&self.params_path, key), msg);
    }
}

/// The message for a disabled `environment:` entry of a Step (or, with
/// `SERVICE`, a Service) that names an Environment with `activation:
/// ALWAYS`, reported at the entry's `enableIf` (§3.2 item 3.2, §3.2.2
/// item 6): no Step can leave such an Environment out, and RFC 0009 has a
/// Service's entries work exactly as a Step's. `label` names the
/// Environment as constraint 7 messages do (`'Name'`).
pub(crate) fn always_entry_disabled_message(
    kind: RequesterKind,
    name: &str,
    label: &str,
) -> String {
    let noun = kind.noun();
    format!(
        "is false, so {noun} '{name}' would decline Environment {label}, whose activation is \
         ALWAYS: no {noun} can leave out an ALWAYS Environment (Template Schemas §3.2 item 3.2)."
    )
}

/// The constraint 7 reason for a Service's `jobEnvironments` entries
/// (Template Schemas §3.2, the paragraph before constraint 10, which
/// applies RFC 0010's rules to a Service as to a Step), which completes
/// [`missing_parameters_message`].
pub(crate) const SERVICE_EVERY_JOB_ENVIRONMENT: &str =
    "every jobEnvironments entry with activation ALWAYS, each one with activation BY_DEFAULT \
     that the Service does not decline, and each one with activation ON_REQUEST that the \
     Service requests; Template Schemas §3.2 constraint 7, §9 item 4";

/// The constraint 7 reason for an Environment Template's Service (RFC 0009)
/// at template validation, which completes [`missing_parameters_message`]:
/// the document's own `environment` stands in for a `jobEnvironments` entry
/// (§1.2 item 6 constraint 5).
pub(crate) const SERVICE_OWN_ENVIRONMENT: &str =
    "the document's environment when its activation is ALWAYS, when it is BY_DEFAULT and the \
     Service does not decline it, and when it is ON_REQUEST and the Service requests it; \
     Template Schemas §3.2 constraint 7, §1.2 item 6 constraint 5";

impl EnvsOwner {
    /// The constraint 7 reason for an entity of `kind` whose Sessions may
    /// enter these Environments.
    fn every_environment(self, kind: RequesterKind) -> &'static str {
        match self {
            Self::JobTemplate => kind.every_job_environment(),
            Self::EnvironmentTemplate => SERVICE_OWN_ENVIRONMENT,
        }
    }

    /// The constraint 8 message for an entry naming `env_name`, one of
    /// these Environments, that gives `required: false`.
    fn always_present(self, env_name: &str) -> String {
        match self {
            Self::JobTemplate => format!(
                "must not be false: '{env_name}' is a jobEnvironments entry, which is always \
                 present."
            ),
            Self::EnvironmentTemplate => format!(
                "must not be false: '{env_name}' is this document's environment, which is always \
                 present (Template Schemas §1.2 item 6 constraint 5)."
            ),
        }
    }
}

/// The kind of entity that requests Environments with `environment:`
/// entries (RFC 0010; RFC 0009 adds the Services).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequesterKind {
    /// A `<StepTemplate>`.
    Step,
    /// A `<Service>` (RFC 0009).
    Service,
}

impl RequesterKind {
    /// `Step` or `Service`, for messages.
    pub(crate) fn noun(self) -> &'static str {
        match self {
            Self::Step => "Step",
            Self::Service => "Service",
        }
    }

    /// `name`, a Step's or an Environment's, as a message about an entity
    /// of this kind echoes it: whole for a Step, as openjd-rs's `ENV_PARAMS`
    /// messages are, and for a Service shortened as every `SERVICE` message
    /// shortens a name ([`shortened_name`](super::service::shortened_name)).
    pub(crate) fn shown_name(self, name: &str) -> std::borrow::Cow<'_, str> {
        use super::service::EchoedName;
        match self {
            Self::Step => EchoedName::Whole,
            Self::Service => EchoedName::Shortened,
        }
        .shown(name)
    }

    /// The constraint 7 reason for the `jobEnvironments` entries that apply
    /// to an entity of this kind.
    pub(crate) fn every_job_environment(self) -> &'static str {
        match self {
            Self::Step => EVERY_JOB_ENVIRONMENT,
            Self::Service => SERVICE_EVERY_JOB_ENVIRONMENT,
        }
    }
}

/// The prerequisite of `ENV_PARAMS`: a document that lists it must also
/// list `EXPR` (Template Schemas §1.1 item 3; §1.2 item 3 gives an
/// Environment Template the same prerequisites). `section` is the item
/// the message cites. Reports at `extensions` and returns `false` when
/// the document breaks the rule; the caller then runs no other pass, so
/// every other check here, in pass 8, and at job creation may take `EXPR`
/// as listed wherever `ENV_PARAMS` is.
pub(super) fn check_expr_prerequisite(
    ctx: &ValidationContext,
    section: &str,
    errors: &mut ValidationErrors,
) -> bool {
    let ok = !ctx.profile.has_extension(ModelExtension::EnvParams)
        || ctx.profile.has_extension(ModelExtension::Expr);
    if !ok {
        errors.add(
            &path_field(&[], "extensions"),
            format!(
                "ENV_PARAMS requires EXPR; both must be listed in the template's `extensions` \
                 (Template Schemas {section})."
            ),
        );
    }
    ok
}

/// Validate `ENV_PARAMS` rules for a Job Template; `job_envs` is
/// [`index_job_environments`]'s.
pub fn validate_env_params_job_template(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
    job_envs: &IndexedJobEnvironments<'_>,
    errors: &mut ValidationErrors,
) {
    let active = ctx.profile.has_extension(ModelExtension::EnvParams);
    let limits = EffectiveLimits::from_context(ctx);

    let root: Vec<PathElement> = vec![];
    if let Some(envs) = &jt.job_environments {
        let envs_path = path_field(&root, "jobEnvironments");
        for (i, env) in envs.iter().enumerate() {
            check_environment(
                env,
                &path_index(&envs_path, i),
                EnvPlacement::Declaring,
                active,
                known.job_environment(i),
                &limits,
                errors,
            );
        }
    }

    for (i, step) in jt.steps.iter().enumerate() {
        let step_path = path_index(&path_field(&root, "steps"), i);
        if let Some(envs) = &step.step_environments {
            let envs_path = path_field(&step_path, "stepEnvironments");
            for (j, env) in envs.iter().enumerate() {
                check_environment(
                    env,
                    &path_index(&envs_path, j),
                    EnvPlacement::Step,
                    active,
                    known.step_environment(i, j),
                    &limits,
                    errors,
                );
            }
        }

        check_requester_entries(
            RequesterKind::Step,
            &step.name,
            step.dependencies.as_deref(),
            |j| known.entry(i, j),
            &path_field(&step_path, "dependencies"),
            step.step_environments
                .iter()
                .flatten()
                .map(|e| e.name.as_str())
                .collect(),
            job_envs,
            active,
            &limits,
            errors,
        );
    }
    // Template Schemas §3.2, the paragraph before constraint 10: a Job
    // Template's Services request Environments as Steps do. (Without
    // SERVICE there are none.)
    check_service_entries(jt.services(), known, job_envs, active, &limits, errors);

    if active {
        check_required_parameters_supplied(
            jt.job_environments.as_deref().unwrap_or_default(),
            &jt.steps,
            jt.services(),
            job_envs,
            known,
            errors,
        );
    }
}

/// The `environment:` entries of each Service of `services`, a Job
/// Template's or an Environment Template's, checked as a Step's are
/// ([`check_requester_entries`]) against `job_envs`.
fn check_service_entries(
    services: &[Service],
    known: &KnownEnableIfs,
    job_envs: &IndexedJobEnvironments<'_>,
    active: bool,
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    for (k, svc) in services.iter().enumerate() {
        // The name only appears in messages, shortened as SERVICE messages
        // echo a Service's name.
        let shown = super::service::shortened_name(&svc.name);
        check_requester_entries(
            RequesterKind::Service,
            &shown,
            svc.dependencies.as_deref(),
            |j| known.service_entry(k, j),
            &path_field(&path_index(&path_field(&[], "services"), k), "dependencies"),
            HashSet::new(),
            job_envs,
            active,
            limits,
            errors,
        );
    }
}

/// The `environment:` entries of one requesting entity's `dependencies`
/// (a Step's, or with `SERVICE` a Job Template Service's), at `deps_path`:
/// the gating of the `step` and `environment` forms, the Environment name,
/// and [`check_environment_entry`]. `kind` and `name` name the entity for
/// messages; `known_entry(j)` is what the `enableIf` of `dependencies[j]`
/// is known to be (§7.6 rule 5); `env_names` are its own
/// `stepEnvironments` names (none for a Service).
#[allow(clippy::too_many_arguments)]
fn check_requester_entries<'a>(
    kind: RequesterKind,
    name: &'a str,
    deps: Option<&'a [StepDependency]>,
    known_entry: impl Fn(usize) -> Option<bool>,
    deps_path: &[PathElement],
    env_names: HashSet<&'a str>,
    job_envs: &IndexedJobEnvironments<'_>,
    active: bool,
    limits: &'a EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    let Some(deps) = deps else {
        return;
    };
    let mut step_ctx = StepCtx {
        kind,
        name,
        env_names,
        seen: HashSet::new(),
        limits,
        owner: job_envs.owner,
    };
    for (j, dep) in deps.iter().enumerate() {
        let dep_path = path_index(deps_path, j);
        // §3.2 item 2: `step` is the ENV_PARAMS synonym of `dependsOn`;
        // its Step rules are pass 6's.
        if dep.step.is_some() && !active {
            errors.add(
                &dep_path,
                "the 'step' form of a dependency requires the ENV_PARAMS extension.",
            );
        }
        let Some(env) = &dep.environment else {
            continue;
        };
        if !active {
            errors.add(
                &dep_path,
                "the 'environment' form of a dependency requires the ENV_PARAMS extension.",
            );
            continue;
        }
        // §4.1 `<EnvironmentName>`: the name is checked whatever the
        // entry's form, since an invalid name can never resolve.
        validate_environment_name(env, &path_field(&dep_path, "environment"), limits, errors);
        // A malformed entry (`environment` with `dependsOn`, `step` or
        // `service`) is reported by pass 6; its environment half is not
        // checked.
        if let Some(env_name) = dep.environment() {
            check_environment_entry(
                dep,
                env_name,
                known_entry(j),
                &dep_path,
                &mut step_ctx,
                job_envs.get(env_name),
                errors,
            );
        }
    }
}

/// Validate `ENV_PARAMS` rules for an Environment Template: its
/// `environment`, and with `SERVICE` (§1.2 item 6 constraint 5) the
/// `environment:` entries of its Services, checked as a Job Template
/// Service's are, with the document's own `environment` in the place of a
/// Job Environment (`own_env`, [`own_environment_index`]): constraints 2–8,
/// item 3.2, and constraint 7 for that Environment. An entry that names any
/// other Environment is resolved among the Environment Templates attached
/// before this one, which only job creation knows.
pub fn validate_env_params_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
    own_env: &IndexedJobEnvironments<'_>,
    errors: &mut ValidationErrors,
) {
    let active = ctx.profile.has_extension(ModelExtension::EnvParams);
    let limits = EffectiveLimits::from_context(ctx);
    // A services-only Environment Template (RFC 0009) has no Environment
    // to check.
    if let Some(env) = &et.environment {
        check_environment(
            env,
            &path_field(&[], "environment"),
            EnvPlacement::Declaring,
            active,
            known.job_environment(0),
            &limits,
            errors,
        );
    }
    // Without SERVICE, pass 12's gate rejects `services`.
    if !ctx.profile.has_extension(ModelExtension::Service) {
        return;
    }
    check_service_entries(et.services(), known, own_env, active, &limits, errors);
    if active {
        check_required_parameters_supplied(
            et.environment.as_slice(),
            &[],
            et.services(),
            own_env,
            known,
            errors,
        );
    }
}

/// The `ENV_PARAMS` fields of one Environment: where each is permitted
/// (§4 items 3–7, and the paragraph after item 11), then, where they are,
/// the rules of `activation` (§4 item 4), `exclusiveGroup` (§4 item 7) and
/// `envParameterDefinitions` (§4 item 3, §4.5). `enabled` is what its
/// `enableIf` is known to be (§7.6 rule 5). An `enableIf`'s value, and the
/// format strings of `hostRequirements`, are checked by pass 8, and their
/// §3.3 structure by pass 6.
fn check_environment(
    env: &Environment,
    env_path: &[PathElement],
    placement: EnvPlacement,
    active: bool,
    enabled: Option<bool>,
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    const OWN_STEP_ONLY: &str =
        "is not permitted on a stepEnvironments entry, which only its own Step's Sessions enter.";
    // Each field, whether the Environment has it, and the error for it on a
    // `stepEnvironments` entry (`None`: permitted there).
    let fields = [
        ("enableIf", env.enable_if.is_some(), None),
        ("activation", env.activation.is_some(), Some(OWN_STEP_ONLY)),
        (
            "hostRequirements",
            env.host_requirements.is_some(),
            Some(
                "is not permitted on a stepEnvironments entry, whose Step has hostRequirements \
                 of its own.",
            ),
        ),
        (
            "exclusiveGroup",
            env.exclusive_group.is_some(),
            Some(OWN_STEP_ONLY),
        ),
        (
            "envParameterDefinitions",
            env.env_parameter_definitions.is_some(),
            Some(
                "is not permitted on a stepEnvironments entry; only a jobEnvironments entry or an \
                 Environment Template's environment may declare parameters.",
            ),
        ),
    ];
    if !active || placement == EnvPlacement::Step {
        for (field, _, on_step) in fields.into_iter().filter(|(_, present, _)| *present) {
            let path = path_field(env_path, field);
            if !active {
                errors.add(
                    &path,
                    format!("{field} on an Environment requires the ENV_PARAMS extension."),
                );
            } else if let Some(msg) = on_step {
                errors.add(&path, msg);
            }
        }
        return;
    }
    // §4 item 4 and §3.2.2 item 6: an `ALWAYS` Environment cannot be
    // disabled, and an `enableIf` known to be `false` is known here (§7.6
    // rule 5). Any other is decided at job creation.
    if !env.activation().can_be_disabled() && enabled == Some(false) {
        errors.add(
            &path_field(env_path, "enableIf"),
            format!(
                "Environment '{}' has activation ALWAYS, so it cannot be disabled, but its \
                 enableIf is false for every Step (Template Schemas §4 item 4).",
                env.name
            ),
        );
    }
    // §4 item 7: an `<Identifier>` (§7.1), and not on an `ALWAYS`
    // Environment (constraint 1).
    if let Some(group) = &env.exclusive_group {
        let path = path_field(env_path, "exclusiveGroup");
        validate_identifier(group, "exclusiveGroup", &path, limits, errors);
        if !env.activation().allows_group() {
            errors.add(
                &path,
                format!(
                    "Environment '{}' has activation ALWAYS, which cannot be disabled, so it \
                     must not have an exclusiveGroup (Template Schemas §4 item 7 constraint \
                     1).",
                    env.name
                ),
            );
        }
    }
    let Some(defs) = &env.env_parameter_definitions else {
        return;
    };
    validate_parameter_definitions(
        defs,
        &path_field(env_path, "envParameterDefinitions"),
        MAX_ENV_PARAMS,
        EnvironmentParameterDefinition::name,
        |def, def_path, errors| check_definition(def, def_path, limits, errors),
        errors,
    );
}

/// §4.5 for one definition, and its literal `default`.
fn check_definition(
    def: &EnvironmentParameterDefinition,
    def_path: &[PathElement],
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    let pt = def.job_param_type();
    validate_parameter_name_length(def.name(), def_path, limits, errors);
    // §4.5: any type a `<JobParameterDefinition>` has in a document
    // that lists `EXPR`, which `ENV_PARAMS` requires, so every type decodes
    // to one that is allowed. §4.5: `userInterface`,
    // `objectType`, and `dataFlow` are permitted, with the shape and
    // constraints of the Job Parameter of the same type (checked by
    // `validate_definition` below); they are informational and change
    // nothing about job creation or how the Job runs.
    //
    // §4.5 item 2: the definition's own constraints, as for the Job
    // Parameter of the same type. Decode keeps the `default` out of
    // `definition`; it is checked below.
    if let Err(msgs) = def.definition.validate_definition(limits) {
        for m in msgs {
            errors.add(def_path, m);
        }
    }
    let Some(default) = &def.default else {
        return;
    };
    let default_path = path_field(def_path, "default");
    match default {
        // §4.5 item 2: a literal `default` is checked at template
        // validation against the type and constraints.
        EnvironmentParameterValue::Literal(lit) => {
            convert_and_check_literal_value(def, lit, &default_path, errors);
        }
        // §4.5 item 1: a list type has no string form.
        EnvironmentParameterValue::FormatString(fs) => {
            check_list_format_string(pt, fs, &default_path, errors);
        }
    }
}

/// What the checks of one Step's (or, with `SERVICE`, one Service's)
/// `environment:` entries share.
struct StepCtx<'a> {
    /// Whether the entries are a Step's or a Service's, for messages.
    kind: RequesterKind,
    /// The Step's or Service's name.
    name: &'a str,
    /// The names of its `stepEnvironments` entries (constraint 2).
    env_names: HashSet<&'a str>,
    /// The Environments its earlier entries name (constraint 3).
    seen: HashSet<&'a str>,
    limits: &'a EffectiveLimits,
    /// The document of the Environments its entries are checked against.
    owner: EnvsOwner,
}

/// §3.2 for one well-formed `environment:` entry of a Step, naming
/// `env_name`, whose `enableIf` is known to be `known` (§7.6 rule 5);
/// `job_env` is that Environment when it is a `jobEnvironments` entry. Checks the
/// rules for entries as written ([`check_entry_as_written`], and the form
/// of each key and literal value), then constraints 5 and 6 for an entry
/// known to be enabled. A disabled entry's parameters are not checked (§3.2 item 3.2),
/// and one whose `enableIf` is not known may be disabled, so it is checked
/// when the Job is created (§7.6 rule 6). An external Environment's definitions are known
/// only when the Job is created.
fn check_environment_entry<'a>(
    dep: &'a StepDependency,
    env_name: &'a str,
    known: Option<bool>,
    dep_path: &[PathElement],
    step: &mut StepCtx<'a>,
    job_env: Option<&IndexedJobEnvironment<'_>>,
    errors: &mut ValidationErrors,
) {
    check_entry_as_written(dep, env_name, known, dep_path, step, job_env, errors);
    let Some(params) = &dep.parameters else {
        return;
    };
    let params_path = path_field(dep_path, "parameters");
    let job_env = job_env.filter(|_| known == Some(true));
    let checks_values = job_env
        .is_some_and(|e| e.checks_values(KnownEntry::from_known_enable_if(known), Some(&params.0)));
    // Constraint 5.
    let label = format!("'{}'", step.kind.shown_name(env_name));
    let mut keys = job_env.map(|e| {
        SuppliedKeys::new(
            step.kind.noun(),
            step.name,
            &label,
            &e.names,
            &e.declared,
            params_path.clone(),
        )
    });
    if keys
        .as_ref()
        .is_some_and(|k| k.report_if_none_declared(params.0.keys().map(String::as_str), errors))
    {
        return;
    }
    for (key, value) in params.iter() {
        let value_path = path_field(&params_path, key);
        if !check_key_as_written(key, value, &value_path, step.limits, errors) {
            continue;
        }
        let (Some(job_env), Some(keys)) = (job_env, keys.as_mut()) else {
            continue;
        };
        let Some(def) = job_env.defs.get(key.as_str()) else {
            keys.report_undeclared(key, errors);
            continue;
        };
        // Constraint 6, against literal values, and the single-expression
        // rule for a list-typed parameter (a list type has no string form,
        // so another format string cannot convert to it).
        if !checks_values {
            continue;
        }
        match value {
            EnvironmentParameterValue::Literal(lit) => {
                convert_and_check_literal_value(def, lit, &value_path, errors);
            }
            EnvironmentParameterValue::FormatString(fs) => {
                check_list_format_string(def.job_param_type(), fs, &value_path, errors);
            }
        }
    }
}

/// The §3.2 rules that apply to an `environment:` entry as written:
/// constraints 2, 3, 4 and 8, and item 3.2 for an entry known to be
/// disabled that names a `jobEnvironments` entry with `activation: ALWAYS`.
fn check_entry_as_written<'a>(
    dep: &StepDependency,
    env_name: &'a str,
    known: Option<bool>,
    dep_path: &[PathElement],
    step: &mut StepCtx<'a>,
    job_env: Option<&IndexedJobEnvironment<'_>>,
    errors: &mut ValidationErrors,
) {
    let env_path = path_field(dep_path, "environment");
    // Constraint 2.
    if step.env_names.contains(env_name) {
        errors.add(
            &env_path,
            format!(
                "must not name '{env_name}', a stepEnvironments entry of the same Step. \
                 A Step Environment cannot declare parameters."
            ),
        );
    }
    // Constraint 3.
    if !step.seen.insert(env_name) {
        errors.add(
            &env_path,
            format!(
                "duplicate environment dependency '{}'.",
                step.kind.shown_name(env_name)
            ),
        );
    }
    // §3.2 item 3.2: a disabled entry for an `ALWAYS` Environment is an
    // error, known here for an entry known to be disabled that names a `jobEnvironments`
    // entry (§7.6 rule 5); job creation reports the others.
    if known == Some(false)
        && job_env.is_some_and(|e| e.env.disabled_entry_effect(true) == DisabledEntryEffect::Error)
    {
        errors.add(
            &path_field(dep_path, "enableIf"),
            always_entry_disabled_message(
                step.kind,
                step.name,
                &format!("'{}'", step.kind.shown_name(env_name)),
            ),
        );
    }
    // Constraint 8.
    if job_env.is_some() && dep.required == Some(false) {
        errors.add(
            &path_field(dep_path, "required"),
            step.owner.always_present(&step.kind.shown_name(env_name)),
        );
    }
    // Constraint 4.
    let Some(params) = &dep.parameters else {
        return;
    };
    let params_path = path_field(dep_path, "parameters");
    if params.is_empty() {
        errors.add(
            &params_path,
            "if provided, must contain at least one entry.",
        );
    }
    if params.len() > MAX_ENV_PARAMS {
        errors.add(
            &params_path,
            format!("must not contain more than {MAX_ENV_PARAMS} entries."),
        );
    }
}

/// The forms of one `parameters` key and value as written: the key is an
/// `<Identifier>`, and a literal value has a form some parameter type
/// accepts. `false` when it reported an error.
fn check_key_as_written(
    key: &str,
    value: &EnvironmentParameterValue,
    path: &[PathElement],
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) -> bool {
    if !validate_identifier(key, "parameter name", path, limits, errors) {
        return false;
    }
    match value {
        EnvironmentParameterValue::Literal(lit) => check_literal_form(lit, path, errors),
        EnvironmentParameterValue::FormatString(_) => true,
    }
}

/// §3.2 constraint 7, for the Environments of `job_envs` (`environments`,
/// as written): every Step of `steps` and Service of `services` supplies
/// every parameter without a `default` of every one of them (a
/// `jobEnvironments` entry, or an Environment Template's own `environment`)
/// that
/// [applies](crate::template::EnvironmentActivation::applies) to it by its `activation` and
/// the Step's entry for it, as far as that entry is known (§7.6 rule 5;
/// [`KnownEnableIfs::entry`]). Its own `enableIf` (§4 item 6) and
/// `exclusiveGroup` (§4 item 7) do not matter, so a Step that would leave
/// it out by either is still held to the constraint. An entry known to be
/// enabled supplies its values; one known to be disabled supplies nothing,
/// and for an `ALWAYS` Environment is an error of its own (reported by
/// [`check_entry_as_written`]), so its names are listed with the
/// disabled-entry note. An entry whose `enableIf` is not known leaves a
/// `BY_DEFAULT` or `ON_REQUEST` Environment to job creation, since a
/// violation need not hold whatever it resolves to (§7.6 rule 6).
///
/// A Step costs O(its entries plus the required parameters). An
/// Environment name or a parameter name that is duplicated (reported
/// elsewhere) is checked once, against the first entry that names the
/// Environment.
fn check_required_parameters_supplied(
    environments: &[Environment],
    steps: &[StepTemplate],
    services: &[Service],
    job_envs: &IndexedJobEnvironments<'_>,
    known: &KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    // Distinct `jobEnvironments` entries in written order, with their label
    // for a Step and for a Service ([`RequesterKind::shown_name`]) and the
    // names of their parameters without a `default`.
    let mut required: Vec<(&IndexedJobEnvironment<'_>, [String; 2], Vec<&str>)> = Vec::new();
    let mut seen = HashSet::new();
    for env in environments {
        let Some(index) = job_envs
            .get(env.name.as_str())
            .filter(|_| seen.insert(&env.name))
        else {
            continue;
        };
        let names: Vec<&str> = index
            .names
            .iter()
            .copied()
            .filter(|n| index.defs[n].default.is_none())
            .collect();
        if !names.is_empty() {
            let labels = [RequesterKind::Step, RequesterKind::Service]
                .map(|kind| format!("'{}'", kind.shown_name(&env.name)));
            required.push((index, labels, names));
        }
    }
    if required.is_empty() {
        return;
    }
    // The requesting entities: every Step, then (Template Schemas §9 item
    // 4) every Service, which is held to the same rule.
    let requesters = steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            (
                path_index(&path_field(&[], "steps"), i),
                std::borrow::Cow::Borrowed(step.name.as_str()),
                step.dependencies.as_deref(),
                RequesterKind::Step,
                i,
            )
        })
        .chain(services.iter().enumerate().map(|(k, svc)| {
            (
                path_index(&path_field(&[], "services"), k),
                // Only messages read it: a Service's name as they echo it.
                std::borrow::Cow::Owned(super::service::shortened_name(&svc.name)),
                svc.dependencies.as_deref(),
                RequesterKind::Service,
                k,
            )
        }));
    for (entity_path, entity_name, dependencies, kind, i) in requesters {
        let known_entry = |j: usize| match kind {
            RequesterKind::Step => known.entry(i, j),
            RequesterKind::Service => known.service_entry(i, j),
        };
        // The first entry naming each Environment, matched on the
        // `environment` key as written, so an entry that also has
        // `dependsOn` (reported by pass 6) does not add a second,
        // cascading error here.
        let mut entries: HashMap<&str, (&StepDependency, Option<bool>)> = HashMap::new();
        for (j, d) in dependencies.into_iter().flatten().enumerate() {
            if let Some(env) = d.environment.as_deref() {
                entries.entry(env).or_insert((d, known_entry(j)));
            }
        }
        let mut missing: Vec<(&str, Vec<&str>)> = Vec::new();
        let mut disabled: HashSet<&str> = HashSet::new();
        for (index, labels, names) in &required {
            let label = &labels[usize::from(kind == RequesterKind::Service)];
            let entry = entries.get(index.env.name.as_str());
            let state = entry.map_or(KnownEntry::Absent, |(_, k)| {
                KnownEntry::from_known_enable_if(*k)
            });
            if index.env.applies(true, state) != KnownApplicability::Applies {
                continue;
            }
            if state == KnownEntry::Disabled {
                disabled.insert(label.as_str());
            }
            let supplied = entry
                .filter(|_| state != KnownEntry::Disabled)
                .and_then(|(d, _)| d.parameters.as_ref());
            let names: Vec<&str> = names
                .iter()
                .copied()
                .filter(|n| !supplied.is_some_and(|p| p.get(n).is_some()))
                .collect();
            if !names.is_empty() {
                missing.push((label.as_str(), names));
            }
        }
        if !missing.is_empty() {
            errors.add(
                &entity_path,
                missing_parameters_message(
                    kind.noun(),
                    &entity_name,
                    &missing,
                    job_envs.owner.every_environment(kind),
                    &disabled,
                ),
            );
        }
    }
}

/// The definitions of `env`'s parameters that its own `enableIf` (§4 item
/// 6) reads, through `Env.Param.*` or `Env.RawParam.*`; none
/// for an `enableIf` that is absent, a scalar, or does not parse.
pub(crate) fn enable_if_reads<'a>(
    env: &'a Environment,
    ctx: &ValidationContext,
) -> Vec<&'a EnvironmentParameterDefinition> {
    use crate::template::expr_field::{self, ExprField, ExprFieldEval};
    let Some(field @ ExprField::Expression(_)) = &env.enable_if else {
        return Vec::new();
    };
    let Some(symbols) =
        expr_field::accessed_symbols(field, &ExprFieldEval::for_template_scope(ctx))
    else {
        return Vec::new();
    };
    let defs = env.env_parameter_definitions.as_deref().unwrap_or(&[]);
    let mut out: Vec<&EnvironmentParameterDefinition> = Vec::new();
    for symbol in &symbols {
        let Some(rest) = symbol
            .strip_prefix("Env.Param.")
            .or_else(|| symbol.strip_prefix("Env.RawParam."))
        else {
            continue;
        };
        let name = rest.split('.').next().unwrap_or(rest);
        out.extend(defs.iter().find(|d| d.name() == name));
    }
    out
}

/// What an Environment's own `enableIf`, known to be `known` (§7.6 rule 5),
/// is known to be for a Step that supplies `supplied` (its enabled
/// `environment:` entry's `parameters`, if any), as job creation decides it.
/// Job creation does not evaluate an `enableIf` that reads (`reads`,
/// [`enable_if_reads`]) a value of the Step's that is missing, fails to
/// resolve or does not convert, and the Environment is then not disabled
/// (§3.2.2 item 2). So it is `Some(true)` when it reads a value of the
/// Step's, supplied or the `default`, that is missing (a constraint 7 error
/// already) or a literal that does not convert; it is not known when it reads
/// a format-string value, which may fail to resolve, and `known` is `false`;
/// and `known` otherwise. Template validation's checks of the Step's values
/// ([`IndexedJobEnvironment::checks_values`]) and its single-layer rule
/// (`wrap_actions::known_step_statuses`) both read it.
pub(crate) fn known_enable_if_for_step(
    known: Option<bool>,
    reads: &[&EnvironmentParameterDefinition],
    supplied: Option<&BTreeMap<String, EnvironmentParameterValue>>,
) -> Option<bool> {
    let mut may_fail = false;
    for def in reads {
        match supplied
            .and_then(|p| p.get(def.name()))
            .or(def.default.as_ref())
        {
            None => return Some(true),
            Some(EnvironmentParameterValue::FormatString(_)) => may_fail = true,
            Some(EnvironmentParameterValue::Literal(lit)) => {
                let converted = convert_and_check_literal_value(
                    def,
                    lit,
                    &[],
                    &mut ValidationErrors::default(),
                );
                if converted.0.is_none() {
                    return Some(true);
                }
            }
        }
    }
    known.filter(|k| *k || !may_fail)
}

/// §3.2 `<EnvironmentParameterValue>`, last sentence, and §4.5 item 1: a
/// list-typed parameter has no string form, so a format-string value for
/// it must be a single `{{ }}` expression.
pub(crate) fn check_list_format_string(
    pt: JobParameterType,
    fs: &crate::format_string::FormatString,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if crate::job::create_job::parameters::list_element_type(pt).is_some()
        && fs.segment_count() != 1
    {
        errors.add(
            path,
            format!(
                "a {} parameter has no string form, so a format-string value for it must be a \
                 single '{{{{ }}}}' expression.",
                pt.as_spec_str()
            ),
        );
    }
}

/// The literal forms of an entry value that no parameter type accepts:
/// an object or `null` anywhere, and a list nested more than one level,
/// since `LIST[LIST[INT]]` is the only nested type. Returns `false` when
/// it reported an error.
fn check_literal_form(
    lit: &serde_json::Value,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) -> bool {
    let before = errors.len();
    check_no_object_or_null(lit, path, errors);
    if errors.len() > before {
        return false;
    }
    if let serde_json::Value::Array(items) = lit {
        // A list either holds lists (LIST[LIST[INT]], the only nested
        // type) or holds none: no type accepts a mix.
        let nested = items.iter().filter(|i| i.is_array()).count();
        if nested != 0 && nested != items.len() {
            errors.add(
                path,
                "must not mix lists and other values: LIST[LIST[INT]] is the only nested type.",
            );
            return false;
        }
        for (k, item) in items.iter().enumerate() {
            if let serde_json::Value::Array(inner) = item {
                for (m, v) in inner.iter().enumerate() {
                    // An inner element is an INT literal, decoded as the
                    // LIST[LIST[INT]] `default` decodes it.
                    if serde_json::from_value::<FlexInt>(v.clone()).is_err() {
                        errors.add(
                            &path_index(&path_index(path, k), m),
                            "a nested list may hold only integers or integer strings \
                             (LIST[LIST[INT]] is the only nested type).",
                        );
                    }
                }
            }
        }
    }
    errors.len() == before
}

/// Report an object or `null`, at any depth of `lit`.
fn check_no_object_or_null(
    lit: &serde_json::Value,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    match lit {
        serde_json::Value::Null => errors.add(
            path,
            "must not be null: no parameter type has a null value.",
        ),
        serde_json::Value::Object(_) => errors.add(
            path,
            "must not be an object: no parameter type has an object value.",
        ),
        serde_json::Value::Array(items) => {
            for (k, item) in items.iter().enumerate() {
                check_no_object_or_null(item, &path_index(path, k), errors);
            }
        }
        _ => {}
    }
}

/// Check a literal `default` or entry value against its definition: the
/// form a `<JobParameterDefinition>` `default` of the same type accepts,
/// and then the definition's constraints (§4.5 item 2; §3.2 constraint 6).
///
/// The form check decodes the literal with exactly the decoder the Job
/// Parameter type's `default` field uses, so a STRING value must be a
/// string, an INT value an integer or `<intstring>`, and so on. A list
/// literal's elements are literals: an element containing `{{` is an
/// error. Returns the value in Job Parameter form, or `None` when it does
/// not convert (reported), and whether it also met the definition's
/// constraints (a violation is reported). Job creation needs the converted
/// value either way, since it is known to an Environment's `enableIf`
/// whether or not it meets its constraints (§3.2.2).
pub(crate) fn convert_and_check_literal_value(
    def: &EnvironmentParameterDefinition,
    lit: &serde_json::Value,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) -> (Option<openjd_expr::ExprValue>, bool) {
    let pt = def.job_param_type();
    let before = errors.len();
    check_no_object_or_null(lit, path, errors);
    if errors.len() > before {
        return (None, false);
    }
    if let serde_json::Value::Array(items) = lit {
        for (k, item) in items.iter().enumerate() {
            if item.as_str().is_some_and(|s| s.contains("{{")) {
                errors.add(
                    &path_index(path, k),
                    "the elements of a list literal are literals, not format strings. Write the \
                     whole value as one '{{ }}' expression, for example \
                     '{{ [RawParam.Dir] }}'.",
                );
            }
        }
        if errors.len() > before {
            return (None, false);
        }
    }
    // Decode with the Job Parameter `default` decoder, then coerce its
    // canonical form, so a literal the Job Parameter `default` accepts
    // (for example the `<intstring>` " 3 ", which FlexInt trims) is
    // accepted here too.
    let canonical = match decode_literal_form(pt, lit) {
        Ok(v) => v,
        Err(e) => {
            errors.add(
                path,
                format!("is not a valid {} value: {e}", pt.as_spec_str()),
            );
            return (None, false);
        }
    };
    let value =
        match crate::job::create_job::parameters::coerce_json_to_job_parameter_type(&canonical, pt)
        {
            Ok(v) => v,
            Err(e) => {
                errors.add(
                    path,
                    format!("is not a valid {} value: {e}", pt.as_spec_str()),
                );
                return (None, false);
            }
        };
    // A RANGE_EXPR literal is checked as written, which for an Environment
    // parameter checks both its string and its canonical form (§4.5 item 4,
    // §2.10). `check_value_constraints` also applies the length limit of
    // §4.5 item 5.
    let written = match (pt, lit.as_str()) {
        (JobParameterType::RangeExpr, Some(s)) => {
            Some(openjd_expr::ExprValue::String(s.to_string()))
        }
        _ => None,
    };
    if let Err(e) = def.check_value_constraints(written.as_ref().unwrap_or(&value)) {
        errors.add(path, e);
        return (Some(value), false);
    }
    (Some(value), true)
}

/// Decode `lit` with the decoder of the Job Parameter `default` field of
/// type `pt`, and return the decoded value in canonical JSON form: an
/// integer for INT, a number or the trimmed `<floatstring>` for FLOAT, a
/// bool for BOOL, and lists of those.
// The decoder for each type is the one the type's `<JobParameterDefinition>`
// `default` field uses (template/parameters.rs, template/expr_parameters.rs);
// `decode_literal_form_matches_the_job_parameter_default_decoders` pins the
// two together.
pub(crate) fn decode_literal_form(
    pt: JobParameterType,
    lit: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    use serde_json::Value;
    fn decode<T: serde::de::DeserializeOwned>(lit: &Value) -> Result<T, String> {
        serde_json::from_value::<T>(lit.clone()).map_err(|e| e.to_string())
    }
    fn int(v: &FlexInt) -> Value {
        Value::from(v.0)
    }
    fn float(v: &FlexFloat) -> Value {
        match &v.1 {
            Some(text) => Value::String(text.clone()),
            None => serde_json::Number::from_f64(v.0).map_or(Value::Null, Value::Number),
        }
    }
    let list = |items: Vec<Value>| Value::Array(items);
    Ok(match pt {
        JobParameterType::String | JobParameterType::Path | JobParameterType::RangeExpr => {
            Value::String(decode::<String>(lit)?)
        }
        JobParameterType::Int => int(&decode::<FlexInt>(lit)?),
        JobParameterType::Float => float(&decode::<FlexFloat>(lit)?),
        JobParameterType::Bool => Value::Bool(decode::<BoolValue>(lit)?.0),
        JobParameterType::ListString | JobParameterType::ListPath => list(
            decode::<Vec<String>>(lit)?
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
        JobParameterType::ListInt => list(decode::<Vec<FlexInt>>(lit)?.iter().map(int).collect()),
        JobParameterType::ListFloat => {
            list(decode::<Vec<FlexFloat>>(lit)?.iter().map(float).collect())
        }
        JobParameterType::ListBool => list(
            decode::<Vec<BoolValue>>(lit)?
                .into_iter()
                .map(|b| Value::Bool(b.0))
                .collect(),
        ),
        JobParameterType::ListListInt => list(
            decode::<Vec<Vec<FlexInt>>>(lit)?
                .iter()
                .map(|inner| list(inner.iter().map(int).collect()))
                .collect(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `known_enable_if_for_step` over each kind of value the `enableIf`
    /// reads: a missing value and an unconvertible literal make it known
    /// not to disable the Environment, a format string makes a known
    /// `false` not known (it may fail to resolve, and is then not
    /// evaluated) but keeps a known `true`, and a converting literal keeps
    /// what is known.
    #[test]
    fn known_enable_if_for_step_follows_what_job_creation_evaluates() {
        let def: EnvironmentParameterDefinition =
            serde_json::from_value(serde_json::json!({"name": "N", "type": "INT"})).unwrap();
        let value = |v: serde_json::Value| -> EnvironmentParameterValue {
            serde_json::from_value(v).unwrap()
        };
        let supplied =
            |v: Option<serde_json::Value>| v.map(|v| BTreeMap::from([("N".to_string(), value(v))]));
        for (what, given, want) in [
            ("missing", None, [Some(true), Some(true), Some(true)]),
            (
                "unconvertible literal",
                Some(serde_json::json!("many")),
                [Some(true); 3],
            ),
            (
                "format string",
                Some(serde_json::json!("{{Param.N}}")),
                [Some(true), None, None],
            ),
            (
                "literal",
                Some(serde_json::json!(2)),
                [Some(true), Some(false), None],
            ),
        ] {
            let params = supplied(given);
            for (known, want) in [Some(true), Some(false), None].into_iter().zip(want) {
                assert_eq!(
                    known_enable_if_for_step(known, &[&def], params.as_ref()),
                    want,
                    "{what}, known {known:?}"
                );
            }
        }
        // An `enableIf` that reads nothing is what is known.
        assert_eq!(
            known_enable_if_for_step(Some(false), &[], None),
            Some(false)
        );
    }

    /// `decode_literal_form` accepts a literal exactly when the `default` of
    /// a `<JobParameterDefinition>` of the same type does (§4.5 item 1).
    #[test]
    fn decode_literal_form_matches_the_job_parameter_default_decoders() {
        use serde_json::json;
        let literals = [
            json!("a"),
            json!(" 3 "),
            json!("+5"),
            json!("5.0"),
            json!("1_000"),
            json!(3),
            json!(-2),
            json!(5.5),
            json!(true),
            json!("yes"),
            json!("FALSE"),
            json!("1-3"),
            json!([]),
            json!(["a", "b"]),
            json!([1, "2", " 3 "]),
            json!([1.5, "2.5"]),
            json!([true, "no", "maybe"]),
            json!([[1, 2], ["3"]]),
            json!([[1.5]]),
            json!([1, [2]]),
        ];
        for pt in [
            JobParameterType::String,
            JobParameterType::Path,
            JobParameterType::Int,
            JobParameterType::Float,
            JobParameterType::Bool,
            JobParameterType::RangeExpr,
            JobParameterType::ListString,
            JobParameterType::ListPath,
            JobParameterType::ListInt,
            JobParameterType::ListFloat,
            JobParameterType::ListBool,
            JobParameterType::ListListInt,
        ] {
            for lit in &literals {
                let job = serde_json::from_value::<crate::template::JobParameterDefinition>(
                    json!({"name": "P", "type": pt.as_spec_str(), "default": lit}),
                );
                assert_eq!(
                    decode_literal_form(pt, lit).is_ok(),
                    job.is_ok(),
                    "{} {lit}",
                    pt.as_spec_str()
                );
            }
        }
    }

    fn messages(errors: &ValidationErrors) -> Vec<String> {
        errors
            .errors
            .iter()
            .map(|e| format!("{}: {}", crate::error::path_to_string(&e.path), e.message))
            .collect()
    }

    /// An Environment that declares none gets one error naming the keys,
    /// and none for an entry that supplies none.
    #[test]
    fn supplied_keys_to_an_environment_that_declares_none() {
        let list = OnceCell::new();
        let path = path_field(&[], "parameters");
        let keys = SuppliedKeys::new("Step", "S", "'E'", &[], &list, path);
        let mut errors = ValidationErrors::default();
        assert!(!keys.report_if_none_declared([].into_iter(), &mut errors));
        assert!(errors.errors.is_empty());
        assert!(keys.report_if_none_declared(["A", "B"].into_iter(), &mut errors));
        assert_eq!(
            messages(&errors),
            [
                "parameters: Step 'S' supplies parameters A, B to Environment 'E', which declares \
                 no parameters, so this entry must not supply any."
            ]
        );
    }

    /// Only the first undeclared key lists the declared names; an
    /// Environment that declares some takes any keys past `report_if_none_declared`.
    #[test]
    fn only_the_first_undeclared_key_lists_the_declared_names() {
        let list = OnceCell::new();
        let names = ["X", "Y"];
        let mut keys = SuppliedKeys::new("Step", "S", "'E' (t.yaml)", &names, &list, vec![]);
        let mut errors = ValidationErrors::default();
        assert!(!keys.report_if_none_declared(["Z"].into_iter(), &mut errors));
        keys.report_undeclared("Z", &mut errors);
        keys.report_undeclared("W", &mut errors);
        assert_eq!(
            messages(&errors),
            [
                "Z: Step 'S' supplies parameter 'Z' to Environment 'E' (t.yaml), which declares no \
                 such parameter. Declared: X, Y.",
                "W: Step 'S' supplies parameter 'W' to Environment 'E' (t.yaml), which declares no \
                 such parameter.",
            ]
        );
        // The list is built once and shared by later entries.
        assert_eq!(list.get().map(String::as_str), Some("X, Y"));
    }

    /// `pairs` grouped by consecutive label, as callers pass them.
    fn groups<'a>(pairs: &[(&'a str, &'a str)]) -> Vec<(&'a str, Vec<&'a str>)> {
        let mut out: Vec<(&str, Vec<&str>)> = Vec::new();
        for &(label, name) in pairs {
            match out.last_mut() {
                Some((last, names)) if *last == label => names.push(name),
                _ => out.push((label, vec![name])),
            }
        }
        out
    }

    fn names(n: usize, len: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:0>len$}")).collect()
    }

    #[test]
    fn missing_parameters_list_counts_every_character_up_to_512() {
        let msg = |pairs: &[(&str, &str)]| {
            missing_parameters_message("Step", "S", &groups(pairs), "X", &HashSet::new())
        };
        let prefix = "Step 'S' does not supply required parameters ";
        let rule = " In an 'environment:' dependency, a Step must supply every parameter without \
                    a default of each Environment that applies to it (X), whatever that \
                    Environment's own enableIf is.";
        // One group: "'n1', 'n2' of Environment 'E'" is 243 + 244 + 25 = 512
        // characters, so both names fit; one more character does not.
        let (n1, n2) = ("p".repeat(243), "q".repeat(244));
        let list = format!("'{n1}', '{n2}' of Environment 'E'");
        assert_eq!(list.len(), 512);
        assert_eq!(
            msg(&[("'E'", &n1), ("'E'", &n2)]),
            format!("{prefix}{list}.{rule}")
        );
        let n2 = "q".repeat(245);
        assert_eq!(
            msg(&[("'E'", &n1), ("'E'", &n2)]),
            format!("{prefix}'{n1}' of Environment 'E'; and 1 more.{rule}")
        );
        // Two groups: the "; " between them counts too (234 + 234 + 44 = 512).
        let (x, y) = ("x".repeat(234), "y".repeat(234));
        let list = format!("'{x}' of Environment 'A'; '{y}' of Environment 'B'");
        assert_eq!(list.len(), 512);
        assert_eq!(
            msg(&[("'A'", &x), ("'B'", &y)]),
            format!("{prefix}{list}.{rule}")
        );
        let y = "y".repeat(235);
        assert_eq!(
            msg(&[("'A'", &x), ("'B'", &y)]),
            format!("{prefix}'{x}' of Environment 'A'; and 1 more.{rule}")
        );
        // A group that fills the list ends it: no later group is listed.
        let (a1, a2) = ("a".repeat(200), "a".repeat(300));
        assert_eq!(
            msg(&[("'A'", &a1), ("'A'", &a2), ("'B'", "b")]),
            format!("{prefix}'{a1}' of Environment 'A'; and 2 more.{rule}")
        );
        // A disabled entry's note counts too: "'n1', 'n2' of Environment
        // 'E'<note>" is 512 bytes, so both names fit; one more does not.
        let disabled: HashSet<&str> = ["'E'"].into_iter().collect();
        let noted = |pairs: &[(&str, &str)]| {
            missing_parameters_message("Step", "S", &groups(pairs), "X", &disabled)
        };
        let dnote = disabled_note("Step");
        let room = 512 - dnote.len() - "'', '' of Environment 'E'".len();
        let (n1, n2) = ("p".repeat(room / 2), "q".repeat(room - room / 2));
        let list = format!("'{n1}', '{n2}' of Environment 'E'{dnote}");
        assert_eq!(list.len(), 512);
        assert_eq!(
            noted(&[("'E'", &n1), ("'E'", &n2)]),
            format!("{prefix}{list}.{rule}")
        );
        let n2 = format!("{n2}q");
        assert_eq!(
            noted(&[("'E'", &n1), ("'E'", &n2)]),
            format!("{prefix}'{n1}' of Environment 'E'{dnote}; and 1 more.{rule}")
        );
        // Only the disabled Environment's group gets the note.
        assert_eq!(
            noted(&[("'A'", "a"), ("'E'", "e")]),
            format!("{prefix}'a' of Environment 'A'; 'e' of Environment 'E'{dnote}.{rule}")
        );
        // The first name is listed however long it is.
        let long = "z".repeat(600);
        assert_eq!(
            msg(&[("'E'", &long)]),
            format!(
                "Step 'S' does not supply required parameter '{long}' of Environment 'E'.{rule}"
            )
        );
        // At most 50 names, across groups.
        let many = names(60, 2);
        let pairs: Vec<(&str, &str)> = many
            .iter()
            .enumerate()
            .map(|(i, n)| (if i < 30 { "'A'" } else { "'B'" }, n.as_str()))
            .collect();
        let quoted = |r: std::ops::Range<usize>| {
            many[r]
                .iter()
                .map(|n| format!("'{n}'"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        assert_eq!(
            msg(&pairs),
            format!(
                "{prefix}{} of Environment 'A'; {} of Environment 'B'; and 10 more.{rule}",
                quoted(0..30),
                quoted(30..50)
            )
        );
    }
}
