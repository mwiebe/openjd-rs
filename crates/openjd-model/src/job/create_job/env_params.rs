// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Each Step's Environments and its effective Environment parameter values
//! (`ENV_PARAMS`, Template Schemas §3.2.2), decided by job creation in the
//! steps of §7.4.1.
//!
//! Job creation keeps one [`EntityState`] per requesting entity and takes
//! the steps in order, each a function named after it: [`step2_entry_enable_ifs`],
//! [`step3_resolve_entries`], [`step4_environment_set`], then, for a Step
//! with no error from those, [`step5_effective_values`],
//! [`step6_enable_ifs_and_groups`] and [`step7_value_checks`]; then
//! [`report_shared_errors`]. Each Environment of the Job, in the Job's
//! Environment order ([`Environments`]), is a [`DeclaringEnvironment`],
//! whose values from every document convert and are checked the same way
//! (§4.5). `check_environment_templates` takes the same steps before any
//! Job Parameter value is known ([`KnownInputs`]). See
//! `specs/model/job-creation.md`, "Environments and their values
//! (ENV_PARAMS)".
//!
//! With `SERVICE` (Template Schemas §3.2, the paragraph before constraint 10) a Job Template's
//! Service requests, declines and supplies values to Environments exactly
//! as a Step does, so it takes the same steps over the same Environments:
//! a requesting entity is a Step or a Service ([`Requester`]), named
//! `Step 'X'` or `Service 'X'` in messages ([`Who`]), and its errors are
//! filed after every Step's. An Environment Template's Service takes the
//! same steps among fewer Environments, its own document's and the earlier
//! attachments' ([`EnvironmentChoices`]), with Environments set up for it
//! alone (`external`).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::{ExprType, ExprValue, FormatStringOptions, SymbolTable};

use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::format_string::FormatString;
use crate::job;
use crate::template::expr_field::{self, ExprField, ExprFieldEval};
use crate::template::validate_v2023_09::env_params::{
    self as tv, always_entry_disabled_message, EntryTarget, RequesterKind,
};
use crate::template::validate_v2023_09::format_strings as tvfs;
use crate::template::{
    self, DisabledEntryEffect, EnvironmentParameterDefinition, EnvironmentParameterValue,
    KnownApplicability, KnownEntry,
};
use crate::types::{JobParameterType, ValidationContext};

use super::external::{every_attached_environment, Attachments, SubmissionWarning};
use super::host_requirements::{
    enable_if_for_the_job_note, entity_list, evaluated_for_entities_note, with_note,
    STEP_ENABLE_IF_FOR_THE_JOB_NOTE,
};
use super::parameters::coerce_from_str;
use super::staged::{Stage, StagedErrors, NO_SINGLE_INDEX};
use super::{EvalBudgets, Submission};
use crate::job::{DiscardedHostRequirement, EnvironmentStatus, OptionalEntryNotFound};
use crate::template::validate_v2023_09::helpers::ByValues;

/// The context and evaluation budgets every value conversion reads.
#[derive(Clone, Copy)]
pub(crate) struct ResolvePolicy<'a> {
    pub(crate) ctx: &'a ValidationContext,
    pub(crate) budgets: EvalBudgets,
}

impl<'a> ResolvePolicy<'a> {
    pub(crate) fn new(ctx: &'a ValidationContext) -> Self {
        Self {
            ctx,
            budgets: EvalBudgets::from_ctx(ctx),
        }
    }
}

/// The values one `environment:` entry supplies to one Environment.
pub(crate) struct Supplied<'s> {
    /// `Step` or, with `SERVICE`, `Service`: the kind of entity whose
    /// entry it is.
    pub(crate) noun: &'s str,
    /// The name of the Step (or Service) whose entry it is, which the
    /// constraint 5 messages name first.
    pub(crate) entity: &'s str,
    /// The entry's `parameters`, by name; empty for an entry without them.
    pub(crate) params: &'s BTreeMap<String, EnvironmentParameterValue>,
    /// The scope its format strings resolve in (§3.2 bullet 2).
    pub(crate) symtab: &'s SymbolTable,
    /// The entry's full path, `... -> steps[i] -> dependencies[j]`.
    pub(crate) entry_path: Vec<PathElement>,
}

/// A requesting entity as job creation names and files it: a Step or, with
/// `SERVICE`, a Service (Template Schemas §3.2, the paragraph before constraint 10).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Who<'s> {
    /// How messages name it: `Step 'X'`, `Service 'X'`, or for an
    /// Environment Template's Service `Service 'X' (<document>)`.
    pub(crate) label: &'s str,
    /// The index its errors are filed under ([`StagedErrors`]): a Step's
    /// own index, then the Job Template's Services, then the attached
    /// Services, so that in each §7.4.1 step a Service's errors come after
    /// every Step's.
    pub(crate) index: usize,
}

impl Who<'_> {
    fn owned(self) -> (String, usize) {
        (self.label.to_string(), self.index)
    }
}

/// How [`DeclaringEnvironment::values_for_step`] takes a Step's values.
#[derive(Clone, Copy)]
pub(crate) enum Mode<'s> {
    /// At job creation: every value and `default` is resolved, in its
    /// scope, and the value checks wait for the Environment's `enableIf`
    /// ([`DeclaringEnvironment::commit_values`]). `default_symtab` is the scope of
    /// a `default` (§4.5 item 1).
    Concrete { default_symtab: &'s SymbolTable },
    /// Before any Job Parameter value is known: no `default` is resolved
    /// (a literal one is checked by
    /// [`check_literal_defaults`](DeclaringEnvironment::check_literal_defaults)),
    /// each supplied literal is converted and checked, and each format
    /// string is checked only against the single-expression rule for a
    /// list-typed parameter; as in `Concrete`, those checks wait for
    /// [`commit_values`](DeclaringEnvironment::commit_values). No value is computed.
    Static,
}

/// One Environment that may declare parameters, set up for computing each
/// Step's effective values and deciding its own `enableIf` for each Step.
pub(crate) struct DeclaringEnvironment<'a> {
    /// The document that declares the Environment.
    pub(crate) document: job::Document,
    /// The Environment.
    pub(crate) env: &'a template::Environment,
    /// The Environment's `name`.
    pub(crate) name: &'a str,
    /// The Environment's `activation`, with its default applied: `ALWAYS`
    /// for an Environment from a document that does not list `ENV_PARAMS`
    /// (`pre_extension`), whatever it writes (§4 item 4).
    pub(crate) activation: template::EnvironmentActivation,
    /// Whether the Environment comes from an Environment Template that does
    /// not list `ENV_PARAMS`. It behaves as `ALWAYS` with no `enableIf`, and
    /// a Step's disabled `environment:` entry for it has no effect and is
    /// not an error (§4 item 4, §3.2 item 3.2). Always `false` for a Job
    /// Environment, which is taken as written: a Job Template that does not
    /// list `ENV_PARAMS` has no entries and no `enableIf`, so every Session
    /// enters its Environments whichever `activation` they are read as.
    pub(crate) pre_extension: bool,
    /// How messages name the Environment: `'Name'`, plus the document for
    /// an attached one.
    pub(crate) label: String,
    defs: &'a [EnvironmentParameterDefinition],
    /// The full path of the Environment.
    env_path: Vec<PathElement>,
    /// Each definition's resolved `default`, resolved on first use.
    defaults: Vec<OnceCell<DefaultOutcome>>,
    /// The declared names in written order.
    names: Vec<&'a str>,
    /// The constraint 5 message's capped list of declared names, built on
    /// first use.
    declared_list: OnceCell<String>,
    /// The `enableIf` results so far, one per distinct set of the values
    /// it reads (§3.2.2), with the entities they were evaluated for
    /// ([`Who`]), in the order they were decided.
    decisions: RefCell<EnableIfDecisions>,
    /// The names of the parameters the `enableIf` reads, found on first
    /// use ([`enable_if_reads`](Self::enable_if_reads)).
    reads: OnceCell<Option<HashSet<String>>>,
    /// For an Environment with `activation: ALWAYS`, the entities its
    /// `enableIf` is `false` for, by label and index, in the order they were
    /// decided: each is an error (§4 item 4, §3.2.2 item 6), reported once
    /// for all of them by
    /// [`report_enable_if_errors`](Self::report_enable_if_errors).
    always_disabled: RefCell<Vec<(String, usize)>>,
}

/// A resolved `default` (§4.5 item 1): the value converted to the
/// parameter's type, if it converts, and the errors of the checks it
/// failed, reported once, by the first Step for which the Environment is
/// not disabled that takes it (or, for a literal, when the Environment is
/// set up, §4.5 item 2).
struct DefaultOutcome {
    value: Option<ExprValue>,
    errors: Vec<crate::error::ValidationError>,
    reported: Cell<bool>,
}

/// An Environment's `enableIf` results, keyed by the values it reads that
/// they were evaluated with, with the entities each was resolved for, by
/// label and index ([`Who`]): `true` or `false`, `None` for an unresolved
/// result (only a superseded Environment's, which may read a value as
/// `unresolved[T]`), or the error.
type EnableIfDecisions = ByValues<Result<Option<bool>, String>, (String, usize)>;

/// What an Environment's own `enableIf` (§4 item 6) decides for one Step
/// (§3.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnableIf {
    /// Absent, or `true`: the Environment is entered.
    Enabled,
    /// `false`: the Environment is disabled for the Step.
    Disabled,
    /// Not evaluated: it reads (references) a parameter whose effective
    /// value is missing, fails to resolve, or does not convert (§3.2.2 item
    /// 2). That value is an error already, of constraint 7 or 6, so Job
    /// creation fails; the Environment is not disabled for the Step, and
    /// its other value checks are made.
    NotEvaluated,
    /// The evaluation failed or did not fit `bool` (reported once, by
    /// [`DeclaringEnvironment::report_enable_if_errors`]). Job creation
    /// fails either way; which other errors to report is an implementation
    /// choice. The Environment is checked as if it is not disabled, so the
    /// Step's other mistakes for it (a value that breaks a constraint) are
    /// reported in the same run.
    Failed,
}

/// One value check of [`PendingValues`] whose report waits for the
/// Environment's `enableIf`.
enum Deferred {
    /// An error of a supplied value.
    Error(crate::error::ValidationError),
    /// The failed checks of definition `k`'s resolved `default`.
    Default(usize),
}

/// One Step's effective values for one Environment (§3.2.2), computed
/// before the Environment's own `enableIf` decides whether they are
/// checked.
pub(crate) struct PendingValues<'a> {
    /// The values, when every parameter has one and every check passed.
    values: Option<job::EnvironmentParameterValues>,
    /// For each definition, in order, the value known to the `enableIf`, in
    /// transport form: the effective value when it converts to the type,
    /// whether or not it meets the other constraints, and `None` (unknown)
    /// when it is missing or does not convert.
    known: Vec<Option<ExprValue>>,
    /// The value checks' errors, reported only when the Environment is not
    /// disabled for the Step.
    deferred: Vec<Deferred>,
    /// The parameters with neither a supplied value nor a `default`
    /// (constraint 7), reported whatever the Environment's `enableIf` or
    /// group decides (§3.2 constraint 7, §7.4.1 step 5).
    pub(crate) missing: Vec<&'a str>,
}

impl<'a> DeclaringEnvironment<'a> {
    /// Whether the Environment applies to a Step whose entry for it is
    /// `entry` ([`template::Environment::applies`]).
    pub(crate) fn applies(&self, entry: KnownEntry) -> KnownApplicability {
        self.env.applies(!self.pre_extension, entry)
    }

    /// What a Step's disabled entry naming the Environment does
    /// ([`template::Environment::disabled_entry_effect`]).
    pub(crate) fn disabled_entry_effect(&self) -> DisabledEntryEffect {
        self.env.disabled_entry_effect(!self.pre_extension)
    }

    /// Set up `env`, whose path is `env_path`. A duplicated parameter name
    /// is a template-validation error, so names are taken as unique.
    /// `pre_extension` is whether `env` comes from an Environment Template
    /// that does not list `ENV_PARAMS` (see
    /// [`pre_extension`](Self::pre_extension)).
    pub(crate) fn new(
        document: job::Document,
        env: &'a template::Environment,
        env_path: &[PathElement],
        pre_extension: bool,
    ) -> Self {
        let defs = env.env_parameter_definitions.as_deref().unwrap_or(&[]);
        let label = if document.is_job_template() {
            format!("'{}'", env.name)
        } else {
            format!("'{}' ({document})", env.name)
        };
        Self {
            document,
            env,
            name: &env.name,
            activation: env.effective_activation(!pre_extension),
            pre_extension,
            label,
            defs,
            env_path: env_path.to_vec(),
            defaults: (0..defs.len()).map(|_| OnceCell::new()).collect(),
            names: defs
                .iter()
                .map(EnvironmentParameterDefinition::name)
                .collect(),
            declared_list: OnceCell::new(),
            decisions: RefCell::new(EnableIfDecisions::default()),
            reads: OnceCell::new(),
            always_disabled: RefCell::new(Vec::new()),
        }
    }

    /// True when the Environment declares parameters, so every Step gets
    /// effective values for it.
    pub(crate) fn declares_parameters(&self) -> bool {
        !self.defs.is_empty()
    }

    /// §4.5 item 2: check every literal `default` now, so a literal that
    /// fails a check is an error even when every Step supplies the
    /// parameter, or the Environment is disabled for every Step that takes
    /// it: the check is of the definition, not of a Step's effective value.
    pub(crate) fn check_literal_defaults(
        &self,
        default_symtab: &SymbolTable,
        policy: ResolvePolicy<'_>,
        errors: &mut ValidationErrors,
    ) {
        for (k, def) in self.defs.iter().enumerate() {
            if matches!(def.default, Some(EnvironmentParameterValue::Literal(_))) {
                let outcome = self.default_outcome(k, default_symtab, policy);
                if !outcome.reported.replace(true) {
                    errors.errors.extend(outcome.errors.iter().cloned());
                }
            }
        }
    }

    /// The resolved `default` of definition `k`, which has one, resolving
    /// it on first use. Its errors are not reported here.
    fn default_outcome(
        &self,
        k: usize,
        default_symtab: &SymbolTable,
        policy: ResolvePolicy<'_>,
    ) -> &DefaultOutcome {
        self.defaults[k].get_or_init(|| {
            let def = &self.defs[k];
            let path = path_field(
                &path_index(&path_field(&self.env_path, "envParameterDefinitions"), k),
                "default",
            );
            let mut scratch = ValidationErrors::default();
            let value = def.default.as_ref().and_then(|default| {
                resolve_value(def, default, default_symtab, policy, &path, &mut scratch)
            });
            DefaultOutcome {
                value,
                errors: scratch.errors,
                reported: Cell::new(false),
            }
        })
    }

    /// The effective values of this Environment for a Step (§3.2.2), which
    /// supplies `supplied` when it has an `environment:` entry naming this
    /// Environment, taken as `mode` says.
    ///
    /// Reports into `errors` at once the checks that apply whatever the
    /// `enableIf` decides: every key the Environment does not declare
    /// (constraint 5). The parameters it lacks (constraint 7) are kept in
    /// [`PendingValues::missing`], for the caller's constraint 7 error,
    /// which it reports whatever the `enableIf` decides. The value checks
    /// (constraint 6, §4.5 item 3) are kept in the result, for
    /// [`commit_values`](Self::commit_values) to report when the Environment is not
    /// disabled for the Step.
    pub(crate) fn values_for_step(
        &self,
        supplied: Option<&Supplied<'_>>,
        mode: Mode<'_>,
        policy: ResolvePolicy<'_>,
        errors: &mut ValidationErrors,
    ) -> PendingValues<'a> {
        let mut pending = PendingValues {
            values: None,
            known: Vec::with_capacity(self.defs.len()),
            deferred: Vec::new(),
            missing: Vec::new(),
        };
        let mut table = SymbolTable::new();
        let mut complete = true;

        if let Some(s) = supplied {
            self.check_supplied_keys(s, errors);
        }
        for (k, def) in self.defs.iter().enumerate() {
            let given = supplied.and_then(|s| s.params.get(def.name()).map(|v| (s, v)));
            // The value, and whether it met every check.
            let (value, ok) = match (given, mode) {
                (Some((s, value)), Mode::Concrete { .. }) => {
                    let path = path_field(&path_field(&s.entry_path, "parameters"), def.name());
                    let mut scratch = ValidationErrors::default();
                    let v = resolve_value(def, value, s.symtab, policy, &path, &mut scratch);
                    let ok = scratch.is_empty();
                    pending
                        .deferred
                        .extend(scratch.errors.into_iter().map(Deferred::Error));
                    (v, ok)
                }
                (Some((s, value)), Mode::Static) => {
                    let path = path_field(&path_field(&s.entry_path, "parameters"), def.name());
                    let mut scratch = ValidationErrors::default();
                    match value {
                        EnvironmentParameterValue::Literal(_) => {
                            resolve_value(def, value, s.symtab, policy, &path, &mut scratch);
                        }
                        EnvironmentParameterValue::FormatString(fs) => {
                            tv::check_list_format_string(
                                def.job_param_type(),
                                fs,
                                &path,
                                &mut scratch,
                            );
                        }
                    }
                    pending
                        .deferred
                        .extend(scratch.errors.into_iter().map(Deferred::Error));
                    (None, false)
                }
                (None, _) if def.default.is_none() => {
                    pending.missing.push(def.name());
                    (None, false)
                }
                (None, Mode::Concrete { default_symtab }) => {
                    let outcome = self.default_outcome(k, default_symtab, policy);
                    let ok = outcome.errors.is_empty();
                    if !ok {
                        pending.deferred.push(Deferred::Default(k));
                    }
                    (outcome.value.clone(), ok)
                }
                (None, Mode::Static) => (None, false),
            };
            let value = value.map(|v| to_transport(def.job_param_type(), v));
            match (&value, ok) {
                // A definition's name is an `<Identifier>`, so `set`
                // cannot fail on it.
                (Some(v), true) => {
                    if table.set(def.name(), v.clone()).is_err() {
                        complete = false;
                    }
                }
                _ => complete = false,
            }
            pending.known.push(value);
        }
        pending.values =
            (complete && self.declares_parameters()).then(|| job::EnvironmentParameterValues {
                document: self.document.clone(),
                environment: self.name.to_string(),
                values: openjd_expr::SerializedSymbolTable::from_symtab(&table),
            });
        pending
    }

    /// Report the value checks of `pending`, for the requesting entity
    /// `who` for which the Environment is not disabled, and return its
    /// values (`None` when a parameter has no value or a check failed). A
    /// failed resolved `default` is reported once, naming the first entity
    /// that reports it. The parameters it lacks (constraint 7) are the caller's
    /// to report, from [`PendingValues::missing`], before this is called.
    pub(crate) fn commit_values(
        &self,
        pending: PendingValues<'a>,
        who: Who<'_>,
        errors: &mut ValidationErrors,
    ) -> Option<job::EnvironmentParameterValues> {
        for d in pending.deferred {
            match d {
                Deferred::Error(e) => errors.errors.push(e),
                Deferred::Default(k) => {
                    let Some(outcome) = self.defaults[k].get() else {
                        continue;
                    };
                    if outcome.reported.replace(true) {
                        continue;
                    }
                    for e in &outcome.errors {
                        let mut e = e.clone();
                        e.message = format!(
                            "for {}, which does not supply this parameter: {}",
                            who.label, e.message
                        );
                        errors.errors.push(e);
                    }
                }
            }
        }
        pending.values
    }

    /// Decide this Environment's own `enableIf` (§4 item 6) for the
    /// requesting entity `who`, whose effective values for it are `pending`
    /// (§3.2.2): absent is [`EnableIf::Enabled`], a boolean scalar is used
    /// as written, and an expression is evaluated in its scope (§7.3.2):
    /// `base`, which holds the document's Job Parameters, `Job.Name`, and
    /// `Job.EnvNames`, plus this Environment's `Env.RawParam.*` of any type
    /// (a path as its unmapped string) and `Env.Param.*` of types other
    /// than PATH and LIST[PATH], each bound to its concrete value (§3.2.2
    /// item 2).
    ///
    /// The `enableIf` sees only concrete values. When it reads (references,
    /// whether or not evaluation reaches the reference) a parameter whose
    /// value is missing, fails to resolve, or does not convert, it is not
    /// evaluated: the result is [`EnableIf::NotEvaluated`], and the value
    /// is reported by constraint 7 or by [`commit_values`](Self::commit_values). A value
    /// it does not read is not bound, and need not convert. A value it
    /// reads is used whether or not it meets the parameter's other
    /// constraints.
    ///
    /// Entities with the same values share one evaluation, whose error, if
    /// any, [`report_enable_if_errors`](Self::report_enable_if_errors)
    /// reports once, naming them all.
    ///
    /// An Environment with `activation: ALWAYS` cannot be disabled (§4 item
    /// 4, §3.2.2 item 6): a `false` result records the entity for that error,
    /// which `report_enable_if_errors` reports, and returns
    /// [`EnableIf::Enabled`], so the Step is checked as entering it and its
    /// other mistakes for it are reported in the same run. An `enableIf`
    /// that is not evaluated is also [`EnableIf::Enabled`] for it.
    pub(crate) fn decide_enable_if(
        &self,
        pending: &PendingValues<'_>,
        who: Who<'_>,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
    ) -> EnableIf {
        let decision = self.own_enable_if_before_activation(pending, who, base, policy);
        if self.activation.can_be_disabled() {
            return decision;
        }
        match decision {
            EnableIf::Disabled => {
                self.always_disabled.borrow_mut().push(who.owned());
                EnableIf::Enabled
            }
            EnableIf::NotEvaluated => EnableIf::Enabled,
            EnableIf::Enabled | EnableIf::Failed => decision,
        }
    }

    /// The names of the parameters this Environment's own `enableIf` reads
    /// (§3.2.2 item 2): every `Env.Param.<name>` and `Env.RawParam.<name>`
    /// its expression references. `None` for a scalar, or for an
    /// expression that does not parse, which template validation reported.
    fn enable_if_reads(&self, ev: &ExprFieldEval) -> Option<&HashSet<String>> {
        self.reads
            .get_or_init(|| {
                let field = self.env.enable_if.as_ref()?;
                let symbols = expr_field::accessed_symbols(field, ev)?;
                Some(
                    symbols
                        .iter()
                        .filter_map(|s| {
                            s.strip_prefix("Env.Param.")
                                .or_else(|| s.strip_prefix("Env.RawParam."))
                        })
                        .map(|rest| rest.split('.').next().unwrap_or(rest).to_string())
                        .collect(),
                )
            })
            .as_ref()
    }

    /// The result of the Environment's own `enableIf` for the Step, as
    /// [`decide_enable_if`](Self::decide_enable_if) describes, before its `activation` is
    /// applied.
    fn own_enable_if_before_activation(
        &self,
        pending: &PendingValues<'_>,
        who: Who<'_>,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
    ) -> EnableIf {
        let Some(field) = self.env.enable_if.as_ref() else {
            return EnableIf::Enabled;
        };
        if let Some(b) = field.as_bool() {
            return if b {
                EnableIf::Enabled
            } else {
                EnableIf::Disabled
            };
        }
        match self.evaluate_enable_if(field, pending, who, base, policy, false) {
            None => EnableIf::NotEvaluated,
            Some(Err(())) => EnableIf::Failed,
            Some(Ok(Some(false))) => EnableIf::Disabled,
            // Every value it reads is concrete here, so the result is too.
            Some(Ok(_)) => EnableIf::Enabled,
        }
    }

    /// §4 item 7, §7.4.1 step 6: evaluate the own `enableIf` of this
    /// Environment, which is superseded for the requesting entity `who`, so
    /// that its error is reported (once, with the entities that share its
    /// values, by [`report_enable_if_errors`](Self::report_enable_if_errors)).
    /// The entity's values `pending` are not checked: one that fails to
    /// resolve or does not convert is read as `unresolved[T]` of its
    /// parameter's type, and one that is missing (constraint 7) stops the
    /// evaluation, as for any Environment (§3.2.2 item 2). The result does
    /// not change the entity's set.
    ///
    /// Returns whether the Environment's `hostRequirements` are resolved for
    /// the entity (§4 item 7): unless the `enableIf` is `false`, which an
    /// unresolved or failed result is not, and unless a value is missing,
    /// which is already an error (as for an entered Environment whose
    /// values were rejected, step 8).
    pub(crate) fn superseded_requirements_resolved(
        &self,
        pending: &PendingValues<'_>,
        who: Who<'_>,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
    ) -> bool {
        let not_false = match self.env.enable_if.as_ref() {
            None => true,
            Some(field) => match field.as_bool() {
                Some(b) => b,
                None => !matches!(
                    self.evaluate_enable_if(field, pending, who, base, policy, true),
                    Some(Ok(Some(false)))
                ),
            },
        };
        not_false && pending.missing.is_empty()
    }

    /// Evaluate the expression `field`, this Environment's `enableIf`, for
    /// the requesting entity `who`, with its values `pending`, in `base`
    /// plus this Environment's `Env.RawParam.*` of any type (a path as its
    /// unmapped string) and `Env.Param.*` of types other than PATH and
    /// LIST[PATH] (§7.3.2). Only the values it reads (references, whether
    /// or not evaluation reaches the reference) are bound. `None` when it
    /// is not evaluated: it reads a value that is missing, or, unless
    /// `superseded`, one that fails to resolve or does not convert
    /// (§3.2.2 item 2). For a `superseded` Environment such a value is
    /// `unresolved[T]` of its parameter's type (§4 item 7).
    ///
    /// Entities with the same values share one evaluation. The result is
    /// `Ok` with the value (`None` when it is unresolved), or `Err` when it
    /// failed, which `report_enable_if_errors` reports.
    fn evaluate_enable_if(
        &self,
        field: &ExprField,
        pending: &PendingValues<'_>,
        who: Who<'_>,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
        superseded: bool,
    ) -> Option<Result<Option<bool>, ()>> {
        // The evaluator pass 8 checked the field with: its document's
        // profile, in template scope, with POSIX paths.
        let ev = ExprFieldEval::for_template_scope(policy.ctx);
        let reads = self.enable_if_reads(&ev);
        let read = |name: &str| reads.is_none_or(|r| r.contains(name));
        let known = || self.defs.iter().zip(&pending.known);
        let missing = |name: &str| pending.missing.contains(&name);
        // §3.2.2 item 2: a value it reads must be concrete, except that a
        // superseded Environment's may be unresolved, though not missing.
        if known().any(|(def, value)| {
            value.is_none() && read(def.name()) && (!superseded || missing(def.name()))
        }) {
            return None;
        }
        // The key holds only the values it reads, so entities that differ
        // in the others share one evaluation (§3.2.2 equality). The read
        // parameters it lacks are the unresolved ones, so it says which
        // those are too.
        let mut read_values = SymbolTable::new();
        let mut unresolved = Vec::new();
        for (def, value) in known().filter(|(def, _)| read(def.name())) {
            match value {
                // A parameter name is an `<Identifier>`, so `set` cannot fail.
                Some(v) => {
                    let _ = read_values.set(def.name(), v.clone());
                }
                None => unresolved.push((def.name(), def.job_param_type())),
            }
        }
        let key = job::equality_key(
            openjd_expr::SerializedSymbolTable::from_symtab(&read_values).as_value(),
        );
        let evaluate = || {
            let mut symtab = base.clone();
            let mut bound = Ok(());
            for (def, value) in known() {
                let Some(value) = value.as_ref().filter(|_| read(def.name())) else {
                    continue;
                };
                // Before a host is known: a path type has no `Env.Param.*`.
                bound = bound.and_then(|()| {
                    job::bind_environment_parameter(&mut symtab, def.name(), value, None, |e| e)
                });
            }
            tvfs::add_params(&mut symtab, "Env.", unresolved.iter().copied(), false);
            bound.and_then(|()| {
                expr_field::resolve_partially(field, &ExprType::BOOL, &symtab, &ev)
                    // `resolve_partially` returns only values that fit `bool`.
                    .map(|v| v.map(|v| v == ExprValue::Bool(true)))
            })
        };
        let mut decisions = self.decisions.borrow_mut();
        let result = decisions.add(key, who.owned(), evaluate);
        Some(result.as_ref().copied().map_err(|_| ()))
    }

    /// Whether this Environment's own `enableIf` was evaluated for some
    /// requesting entity, entered or superseded
    /// ([`decide_enable_if`](Self::decide_enable_if),
    /// [`superseded_requirements_resolved`](Self::superseded_requirements_resolved)).
    pub(crate) fn evaluated(&self) -> bool {
        !self.decisions.borrow().groups().is_empty()
    }

    /// §4 item 6, §7.4.1 step 6: when no Step or Service
    /// [evaluated](Self::evaluated) this Environment's own `enableIf` (an
    /// expression), whatever the reason, evaluate it once for the Job, in
    /// `base` with every `Env.Param.*` and `Env.RawParam.*` as
    /// `unresolved[T]` of its parameter's type, its `default` unused. An
    /// error is reported, at `<environment> -> enableIf`, only where it
    /// holds whatever those values are, with `note` added; the result is
    /// discarded.
    pub(crate) fn evaluate_enable_if_for_job(
        &self,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
        note: &str,
        errors: &mut ValidationErrors,
    ) {
        let Some(field @ ExprField::Expression(_)) = self.env.enable_if.as_ref() else {
            return;
        };
        if self.evaluated() {
            return;
        }
        let mut symtab = base.clone();
        tvfs::add_params(
            &mut symtab,
            "Env.",
            tvfs::env_param_names_and_types(self.env),
            false,
        );
        let ev = ExprFieldEval::for_template_scope(policy.ctx);
        if let Err(msg) = expr_field::resolve_partially(field, &ExprType::BOOL, &symtab, &ev) {
            errors.add(
                &path_field(&self.env_path, "enableIf"),
                with_note(&msg, note),
            );
        }
    }

    /// Report each failed `enableIf` evaluation of [`decide_enable_if`](Self::decide_enable_if)
    /// at `<environment> -> enableIf`, once per set of known values, naming
    /// the entities it was evaluated for; then, for an Environment with
    /// `activation: ALWAYS`, one error naming every entity its `enableIf`
    /// is `false` for (§4 item 4, §3.2.2 item 6). Each goes to `add` with
    /// the [`Who::index`] of the first entity it names, its path and its
    /// message.
    pub(crate) fn report_enable_if_errors(
        &self,
        mut add: impl FnMut(usize, Vec<PathElement>, String),
    ) {
        let labels = |entities: &[(String, usize)]| -> Vec<String> {
            entities.iter().map(|(label, _)| label.clone()).collect()
        };
        for (result, entities) in self.decisions.borrow().groups() {
            let Err(msg) = result else {
                continue;
            };
            // The note goes after the first line, as for host
            // requirements, so an expression error's source and caret
            // lines stay last.
            add(
                entities[0].1,
                path_field(&self.env_path, "enableIf"),
                with_note(msg, &evaluated_for_entities_note(&labels(entities))),
            );
        }
        let disabled = self.always_disabled.borrow();
        if let Some((_, first)) = disabled.first() {
            add(
                *first,
                path_field(&self.env_path, "enableIf"),
                format!(
                    "Environment '{}' has activation ALWAYS, so it cannot be disabled, but its \
                     enableIf is false for {} (Template Schemas §4 item 4).",
                    self.name,
                    entity_list(&labels(&disabled))
                ),
            );
        }
    }

    /// Constraint 5: every supplied key names a declared parameter. An
    /// Environment that declares none rejects any key, with one error. As
    /// at template validation, only an entry's first undeclared key lists
    /// the declared names, and every list is capped ([`capped_name_list`]),
    /// so messages stay short however long the names are.
    ///
    /// [`capped_name_list`]: crate::template::validate_v2023_09::helpers::capped_name_list
    fn check_supplied_keys(&self, s: &Supplied<'_>, errors: &mut ValidationErrors) {
        let mut keys = tv::SuppliedKeys::new(
            s.noun,
            s.entity,
            &self.label,
            &self.names,
            &self.declared_list,
            path_field(&s.entry_path, "parameters"),
        );
        if keys.report_if_none_declared(s.params.keys().map(String::as_str), errors) {
            return;
        }
        for key in s.params.keys() {
            if !self.names.contains(&key.as_str()) {
                keys.report_undeclared(key, errors);
            }
        }
    }
}

/// Report, at `entity_path`, the parameters without a `default` that the
/// Step (or the Service, `noun`) named `entity` does not supply (constraint
/// 7): one error for the Environments `why` names, with the list capped as
/// template validation caps it ([`tv::missing_parameters_message`]).
/// `missing` holds each Environment's label with its missing names; `why`
/// says which Environments apply to the entity, and cites the rule. No
/// group gets the disabled-entry note: a disabled entry for an Environment
/// with parameters that applies to the entity is one for an `ALWAYS` one,
/// which stops the entity at step 4.
pub(crate) fn report_missing_parameters(
    entity_path: &[PathElement],
    noun: &str,
    entity: &str,
    missing: &[(String, Vec<&str>)],
    why: &str,
    errors: &mut ValidationErrors,
) {
    if missing.iter().all(|(_, names)| names.is_empty()) {
        return;
    }
    errors.add(
        entity_path,
        tv::missing_parameters_message(noun, entity, missing, why, &HashSet::new()),
    );
}

/// Convert one written value (a `default` or an entry value) to the
/// parameter's type and check it, reporting every failure at `path`.
/// Returns the value in Job Parameter form (a string for PATH, a list of
/// strings for LIST[PATH]) when it converts to the parameter's type, even
/// when it breaks a constraint, since it is known to an Environment's
/// `enableIf` (§3.2.2); `None` when it does not convert. A PATH or
/// LIST[PATH] value is used as given (§4.5 item 3): only its constraints
/// are checked.
fn resolve_value(
    def: &EnvironmentParameterDefinition,
    value: &EnvironmentParameterValue,
    symtab: &SymbolTable,
    policy: ResolvePolicy<'_>,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) -> Option<ExprValue> {
    let fs = match value {
        // The template-validation check: the Job Parameter `default`
        // decoder of the type, list elements that are not format strings,
        // and the definition's constraints, checked as written.
        EnvironmentParameterValue::Literal(lit) => {
            return tv::convert_and_check_literal_value(def, lit, path, errors).0;
        }
        EnvironmentParameterValue::FormatString(fs) => fs,
    };
    let (value, text) =
        resolve_format_string(def.job_param_type(), fs, symtab, policy, path, errors)?;
    // The constraints see the value that is stored, so every effective
    // value satisfies its definition (§4.5 item 2). A RANGE_EXPR with a
    // written string is checked as that string, which for an Environment
    // parameter checks both it and its canonical form
    // (`check_value_constraints` passes `AsWrittenAndCanonical`). It also
    // applies the length limit of §4.5 item 5.
    let checked = text.map_or_else(|| value.clone(), ExprValue::String);
    if let Err(e) = def.check_value_constraints(&checked) {
        errors.add(path, e);
    }
    Some(value)
}

/// Resolve a format-string value of type `pt` in `symtab` and convert it,
/// reporting a failure at `path`. Returns the value in Job Parameter form,
/// with, for RANGE_EXPR, the value as written, which its length
/// constraints check besides its canonical form (§4.5 item 4): the
/// resolved string, or a single `{{ }}` expression's string result (`None`
/// for one whose result is a `range_expr`, which has only its canonical
/// form, and for every other type).
///
/// Format strings are TEMPLATE-scope fields, resolved at Job creation
/// (§7.3.2, §7.4), so they evaluate with POSIX semantics, as every other
/// job-creation field does (Expression Language §1.2.1): path operations
/// (`path(RawParam.Dir) / 'sub'`) use POSIX rules on every host.
fn resolve_format_string(
    pt: JobParameterType,
    fs: &FormatString,
    symtab: &SymbolTable,
    policy: ResolvePolicy<'_>,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) -> Option<(ExprValue, Option<String>)> {
    let before = errors.len();
    tv::check_list_format_string(pt, fs, path, errors);
    if errors.len() > before {
        return None;
    }
    let opts = policy.budgets.fs_options();
    let resolved = if fs.segment_count() == 1 {
        resolve_single_expression(pt, fs, symtab, &opts)
    } else {
        fs.resolve_string_with(symtab, &opts)
            .map_err(|e| e.to_string())
            .and_then(|s| {
                let value = coerce_from_str(&s, pt)?;
                Ok((value, (pt == JobParameterType::RangeExpr).then_some(s)))
            })
    };
    resolved
        .map_err(|e| {
            errors.add(
                path,
                format!(
                    "could not be resolved as a value of type {}: {e}",
                    pt.as_spec_str()
                ),
            );
        })
        .ok()
}

/// A single `{{ }}` expression of type `pt`, as [`resolve_format_string`]
/// returns it. It evaluates with the parameter's type as its target type
/// (INT, FLOAT, BOOL, RANGE_EXPR, ... convert as before). For PATH and
/// LIST[PATH] a `string` result converts to a POSIX `path`, which keeps
/// its text unchanged, so the value is the string as written:
/// `{{RawParam.Dir}}` with `C:\x` stays `C:\x`, as the literal and any
/// multi-segment format string give it.
fn resolve_single_expression(
    pt: JobParameterType,
    fs: &FormatString,
    symtab: &SymbolTable,
    opts: &FormatStringOptions<'_>,
) -> Result<(ExprValue, Option<String>), String> {
    let target = pt.expr_type();
    let resolved = fs
        .resolve_with(symtab, &opts.clone().with_target_type(&target))
        .map_err(|e| e.to_string())?;
    let value = super::parameters::coerce_to_job_parameter_type(&paths_to_strings(resolved), pt)?;
    // The canonical form of a computed range_expr must be a valid
    // <IntRangeExpr>; an empty range_expr (a slice of nothing, for
    // example) is not.
    if let ExprValue::RangeExpr(r) = &value {
        coerce_from_str(&r.to_string(), pt)?;
    }
    // The target type converts a string result to a `range_expr`, so the
    // string the expression wrote is read by evaluating it again with no
    // target type. Only a string result has a spelling to check (§4.5 item
    // 4); a `range_expr` result has only its canonical form.
    let text = match pt {
        JobParameterType::RangeExpr => match fs.resolve_with(symtab, opts) {
            Ok(ExprValue::String(s)) => Some(s),
            _ => None,
        },
        _ => None,
    };
    Ok((value, text))
}

/// A `path` result converted to its Job Parameter form (a string), and a
/// `list[path]` to a list of strings; any other value unchanged.
fn paths_to_strings(v: ExprValue) -> ExprValue {
    match v {
        ExprValue::Path { value, .. } => ExprValue::String(value),
        ExprValue::ListPath(items, _, _) => {
            ExprValue::make_list(
                items.into_iter().map(ExprValue::String).collect(),
                ExprType::STRING,
            )
            // A list of strings is always constructible.
            .unwrap_or(ExprValue::Null)
        }
        other => other,
    }
}

/// The transport form of a checked value: PATH as a `path`, LIST[PATH] as
/// a `list[path]`, so the stored type is the parameter's own. The strings
/// are kept (POSIX construction does not rewrite separators). A RANGE_EXPR
/// keeps its `range_expr`, which a symbol table serializes in canonical
/// form.
fn to_transport(pt: JobParameterType, v: ExprValue) -> ExprValue {
    match (pt, v) {
        (JobParameterType::Path, ExprValue::String(s)) => ExprValue::new_path(s, PathFormat::Posix),
        (JobParameterType::ListPath, ExprValue::ListString(items, _)) => ExprValue::make_list(
            items
                .into_iter()
                .map(|s| ExprValue::new_path(s, PathFormat::Posix))
                .collect(),
            ExprType::PATH,
        )
        // A list of paths is always constructible.
        .unwrap_or(ExprValue::Null),
        (_, v) => v,
    }
}

/// The value of an `enableIf` (an expression field of type `bool`, §7.6)
/// at `owner_path -> enableIf`, resolved in `symtab` with the profile and
/// library of the Step's template scope: `true` when it is absent. `None`
/// after reporting a value that fails to evaluate or does not resolve to
/// `true` or `false` (`null` included).
fn resolve_enable_if(
    field: Option<&ExprField>,
    symtab: &SymbolTable,
    policy: ResolvePolicy<'_>,
    owner_path: &[PathElement],
    errors: &mut ValidationErrors,
) -> Option<bool> {
    let Some(field) = field else {
        return Some(true);
    };
    // The evaluator pass 8 checked the field with: the Step's template
    // scope, with POSIX paths (not host context).
    let ev = ExprFieldEval::for_template_scope(policy.ctx);
    match expr_field::resolve(field, &ExprType::BOOL, symtab, &ev) {
        Ok(ExprValue::Bool(b)) => Some(b),
        // `resolve` returns only values that fit `bool`.
        Ok(other) => unreachable!("an expression field of type bool resolved to {other:?}"),
        Err(msg) => {
            errors.add(&path_field(owner_path, "enableIf"), msg);
            None
        }
    }
}

/// The Environments of the Job, in the Job's Environment order (§1.1 item
/// 7): the attached Environments, then `jobEnvironments`. An index into
/// them is an index into [`Submission::candidates`].
pub(crate) struct Environments<'a> {
    /// The attached Environment Templates.
    pub(crate) attached: Attachments<'a>,
    /// One per `jobEnvironments` entry, in written order.
    pub(crate) job: Vec<DeclaringEnvironment<'a>>,
}

impl<'a> Environments<'a> {
    /// How many there are.
    pub(crate) fn len(&self) -> usize {
        self.attached.declaring.len() + self.job.len()
    }

    /// Environment `c`.
    pub(crate) fn get(&self, c: usize) -> &DeclaringEnvironment<'a> {
        let attached = self.attached.declaring.len();
        if c < attached {
            &self.attached.declaring[c]
        } else {
            &self.job[c - attached]
        }
    }

    /// The Environment an entry naming Environment `c` reaches: `c`
    /// itself, except for a `jobEnvironments` entry whose name an earlier
    /// one has (a template-validation error), which an entry reaches only
    /// as the first, and which gets no values and no `enableIf` decision of
    /// its own.
    pub(crate) fn reached_environment(&self, c: usize) -> usize {
        match self.attached.resolve(self.get(c).name) {
            EntryTarget::JobEnvironment(first) if c >= self.attached.declaring.len() => first,
            _ => c,
        }
    }
}

/// The Environments of the Job one requesting entity chooses among, as
/// §7.4.1's steps 3–7 read them: every index is into
/// [`Submission::candidates`], the Job's Environment order. A Step and a Job
/// Template Service choose among them all, with an entry's name resolved
/// against the Job Environments first ([`Environments`]); an Environment
/// Template's Service (RFC 0009) among those of its own document and of the
/// Environment Templates attached before it, with its own document's
/// `environment` in the place of the Job Environments (§1.2 item 6
/// constraint 5; `external::AttachedServiceChoices`). One implementation of
/// the steps serves both.
pub(crate) trait EnvironmentChoices<'a> {
    /// How many Environments the Job has.
    fn len(&self) -> usize;

    /// How many of them are attached Environments, which come first.
    fn attached(&self) -> usize;

    /// Whether the entity chooses among Environment `c`. The steps consider
    /// no other: its Sessions never enter it.
    fn offers(&self, c: usize) -> bool;

    /// Environment `c`, which the entity [chooses among](Self::offers).
    fn get(&self, c: usize) -> &DeclaringEnvironment<'a>;

    /// The Environment an entry naming Environment `c` reaches
    /// ([`Environments::reached_environment`]).
    fn reached_environment(&self, c: usize) -> usize;

    /// What an entry naming `name` refers to (§3.2.1).
    fn resolve(&self, name: &str) -> EntryTarget;

    /// Report what the enabled entry `dep`, at `entry_path`, naming `name`,
    /// resolved to (`target`): an error into `errors` or a warning into
    /// `warnings` (§3.2.1 items 1–3). `kind` is the kind of entity the entry
    /// belongs to.
    #[allow(clippy::too_many_arguments)]
    fn report_entry(
        &self,
        kind: RequesterKind,
        name: &str,
        dep: &template::StepDependency,
        entry_path: &[PathElement],
        target: &EntryTarget,
        errors: &mut ValidationErrors,
        warnings: &mut Vec<SubmissionWarning>,
    );

    /// Sort the parameters without a `default` of attached Environment `c`
    /// that the entity does not supply (`names`) into `missing` for its
    /// constraint 7 error, or report them into `errors` where no entry of
    /// the entity can reach `c`: at `step_path` for a Step's Step
    /// Environment of the same name ([`Attachments::report_or_collect_missing_parameters`]), and at
    /// the attachment for an Environment Template's Service
    /// (`external::AttachedServiceChoices`).
    #[allow(clippy::too_many_arguments)]
    fn report_or_collect_missing_parameters<'n>(
        &self,
        c: usize,
        names: Vec<&'n str>,
        step_env_names: &HashSet<&str>,
        step_path: &[PathElement],
        missing: &mut Vec<(String, Vec<&'n str>)>,
        errors: &mut ValidationErrors,
    );

    /// The constraint 7 reasons for an entity of `kind`: for its attached
    /// Environments, then for the Job Environments.
    fn missing_reasons(&self, kind: RequesterKind) -> [&'static str; 2];
}

impl<'a> EnvironmentChoices<'a> for Environments<'a> {
    fn len(&self) -> usize {
        Environments::len(self)
    }

    fn attached(&self) -> usize {
        self.attached.declaring.len()
    }

    fn offers(&self, _c: usize) -> bool {
        true
    }

    fn get(&self, c: usize) -> &DeclaringEnvironment<'a> {
        Environments::get(self, c)
    }

    fn reached_environment(&self, c: usize) -> usize {
        Environments::reached_environment(self, c)
    }

    fn resolve(&self, name: &str) -> EntryTarget {
        self.attached.resolve(name)
    }

    fn report_entry(
        &self,
        kind: RequesterKind,
        name: &str,
        dep: &template::StepDependency,
        entry_path: &[PathElement],
        target: &EntryTarget,
        errors: &mut ValidationErrors,
        warnings: &mut Vec<SubmissionWarning>,
    ) {
        self.attached.report_entry(
            kind,
            target,
            name,
            dep.is_required(),
            path_field(entry_path, "environment"),
            errors,
            warnings,
        );
    }

    fn report_or_collect_missing_parameters<'n>(
        &self,
        c: usize,
        names: Vec<&'n str>,
        step_env_names: &HashSet<&str>,
        step_path: &[PathElement],
        missing: &mut Vec<(String, Vec<&'n str>)>,
        errors: &mut ValidationErrors,
    ) {
        self.attached.report_or_collect_missing_parameters(
            c,
            names,
            step_env_names,
            step_path,
            missing,
            errors,
        );
    }

    fn missing_reasons(&self, kind: RequesterKind) -> [&'static str; 2] {
        [
            every_attached_environment(kind),
            kind.every_job_environment(),
        ]
    }
}

impl Submission<'_> {
    /// The context Environment `c`'s values convert with, and the table
    /// its own `enableIf` resolves in before its `Env.*` symbols (§7.3.2):
    /// an attachment's own context and `Job.EnvNames` (only an attachment
    /// that lists `ENV_PARAMS`, and so `EXPR`, has an `enableIf`); the Job
    /// Template's context and TEMPLATE scope for a Job Environment.
    fn scope(&self, c: usize) -> (ResolvePolicy<'_>, &SymbolTable) {
        let policy = ResolvePolicy::new(&self.candidates[c].ctx);
        if c < self.attached_envs {
            (policy, self.env_names_scope(c))
        } else {
            (policy, &self.symtab)
        }
    }
}

/// One [`DeclaringEnvironment`] per `jobEnvironments` entry of `sub`, with
/// every literal `default` checked into `errors` (§4.5 item 2).
pub(crate) fn job_environments<'a>(
    sub: &Submission<'a>,
    errors: &mut ValidationErrors,
) -> Vec<DeclaringEnvironment<'a>> {
    let job: Vec<_> = sub.candidates[sub.attached_envs..]
        .iter()
        .map(|c| {
            DeclaringEnvironment::new(job::Document::JobTemplate, c.environment, &c.path, false)
        })
        .collect();
    // A duplicated name (a template-validation error) keeps the first.
    let mut seen = HashSet::new();
    for de in job.iter().filter(|de| seen.insert(de.name)) {
        de.check_literal_defaults(&sub.default_symtab, ResolvePolicy::new(sub.ctx), errors);
    }
    job
}

/// An entity that requests Environments with `environment:` entries of its
/// `dependencies`: a Step (RFC 0010) or, with `SERVICE`, a Service (Template
/// Schemas §3.2, the paragraph before constraint 10, which reads RFC 0010's "Step" as
/// "Service" for the entity that requests an Environment, supplies its
/// values, and is held to its rules).
#[derive(Clone, Copy)]
pub(crate) enum Requester<'a> {
    /// A Step of the Job Template.
    Step(&'a template::StepTemplate),
    /// `services[k]` of the Job Template (`attachment` is `None`) or of the
    /// attached Environment Template `attachment`.
    Service {
        template: &'a template::Service,
        k: usize,
        attachment: Option<usize>,
    },
}

impl<'a> Requester<'a> {
    /// Step or Service.
    pub(crate) fn kind(self) -> RequesterKind {
        match self {
            Self::Step(_) => RequesterKind::Step,
            Self::Service { .. } => RequesterKind::Service,
        }
    }

    /// Its `name`.
    pub(crate) fn name(self) -> &'a str {
        match self {
            Self::Step(st) => &st.name,
            Self::Service { template, .. } => &template.name,
        }
    }

    /// Its `dependencies`, as written.
    pub(crate) fn dependencies(self) -> &'a [template::StepDependency] {
        match self {
            Self::Step(st) => st.dependencies.as_deref(),
            Self::Service { template, .. } => template.dependencies.as_deref(),
        }
        .unwrap_or_default()
    }

    /// Its `stepEnvironments`: none for a Service.
    pub(crate) fn step_environments(self) -> &'a [template::Environment] {
        match self {
            Self::Step(st) => st.step_environments.as_deref().unwrap_or_default(),
            Self::Service { .. } => &[],
        }
    }

    /// Its own `hostRequirements`.
    pub(crate) fn host_requirements(self) -> Option<&'a template::HostRequirements> {
        match self {
            Self::Step(st) => st.host_requirements.as_ref(),
            Self::Service { template, .. } => template.host_requirements.as_ref(),
        }
    }

    /// The attached Environment Template that defines it, for an
    /// Environment Template's Service.
    pub(crate) fn attachment(self) -> Option<usize> {
        match self {
            Self::Step(_) => None,
            Self::Service { attachment, .. } => attachment,
        }
    }
}

/// What job creation has decided about one requesting entity's
/// Environments so far: a Step's, or with `SERVICE` a Service's.
pub(crate) struct EntityState<'a> {
    /// The index its errors are filed under ([`Who::index`]): `i` for
    /// `steps[i]`, `n + k` for the Job Template's `services[k]` in a Job of
    /// `n` Steps, and for an Environment Template's Service its position
    /// among the attached Services after those.
    pub(crate) index: usize,
    /// What the entity is.
    pub(crate) requester: Requester<'a>,
    /// `Step 'X'` or `Service 'X'`, with the document for an Environment
    /// Template's Service: how messages name it.
    pub(crate) label: String,
    /// `steps[i]` or `services[k]`, with its document.
    pub(crate) path: Vec<PathElement>,
    /// The entity's full template scope (`Param.*` other than PATH,
    /// `RawParam.*`, `Job.Name`, `Job.EnvNames`, its `let` bindings, and for
    /// a Step `Step.Name`), the scope of an entry's format strings and
    /// `enableIf` and of a Step Environment's `enableIf` (§7.3.2). They
    /// resolve in it with POSIX paths: they are TEMPLATE-scope fields, not
    /// host context (Expression Language §1.2.1, §7.6).
    pub(crate) symtab: SymbolTable,
    /// The entity's `environment:` entries, in `dependencies` order,
    /// without a duplicate (step 2).
    entries: Vec<Entry<'a>>,
    /// Per Environment of the Job ([`Environments`]).
    pub(crate) envs: Vec<EnvState<'a>>,
    /// Per `stepEnvironments` entry, whether its own `enableIf` lets the
    /// Step's Sessions enter it (step 6): `Some(true)` when it is absent,
    /// `true`, or failed (reported); `None` when it is not known before the
    /// Job is created.
    pub(crate) step_environments_enabled: Vec<Option<bool>>,
    /// Its enabled `required: false` entries that named no Environment
    /// (step 3).
    pub(crate) not_found: Vec<OptionalEntryNotFound>,
    /// Its own host requirements that resolved to nothing and were
    /// discarded (§3.3), in written order with amounts first, then each
    /// entered Environment's (step 8).
    pub(crate) discarded_host_requirements: Vec<DiscardedHostRequirement>,
    /// Whether it has an error from steps 2–4, so that it has no fixed set
    /// of Environments and steps 5–8 are not taken for it.
    pub(crate) stopped: bool,
}

/// A Step's values for an Environment superseded for it, with which its
/// `hostRequirements` are resolved for the Step
/// ([`EntityState::superseded_values`]).
pub(crate) struct SupersededValues<'d> {
    /// The values that convert; `None` for an Environment that declares
    /// no parameters.
    pub(crate) values: Option<job::EnvironmentParameterValues>,
    /// The name and type of each parameter whose value fails to resolve or
    /// does not convert, read as `unresolved[T]`.
    pub(crate) unresolved: Vec<(&'d str, JobParameterType)>,
}

/// One `environment:` entry of a Step.
pub(crate) struct Entry<'a> {
    /// Its index in the Step's `dependencies`.
    index: usize,
    dep: &'a template::StepDependency,
    /// The Environment name it gives.
    name: &'a str,
    /// Its full path.
    path: Vec<PathElement>,
    /// Its `enableIf` (step 2); `None` when that failed (reported), or,
    /// before the Job is created, is not known (§7.6 rule 5).
    enabled: Option<bool>,
    /// What its name refers to (step 3).
    target: EntryTarget,
}

impl Entry<'_> {
    /// The Environments of the Job the entry refers to (§3.2.1): one,
    /// several for a name two or more attachments define, or none.
    fn targets(&self) -> &[usize] {
        match &self.target {
            EntryTarget::JobEnvironment(c) | EntryTarget::Attached(c) => std::slice::from_ref(c),
            EntryTarget::Ambiguous(many) => many.as_slice(),
            EntryTarget::Absent => &[],
        }
    }
}

/// One Step's decisions about one Environment of the Job.
#[derive(Default)]
pub(crate) struct EnvState<'a> {
    /// `None` when the Step does not consider it (step 4), else whether
    /// its Sessions enter it, or why not (steps 4 and 6).
    pub(crate) status: Option<EnvironmentStatus>,
    /// Whether it certainly applies to the Step (step 4, §3.2 constraint 7),
    /// whatever its own `enableIf` or group.
    pub(crate) applies: bool,
    /// Before the Job is created: whether its own `enableIf` is not
    /// evaluated for the Step, since it reads a value that is missing or
    /// does not convert (step 6, §3.2.2 item 2).
    enable_if_not_evaluated: bool,
    /// The Step's effective values for it, not yet checked (step 5).
    pending: Option<PendingValues<'a>>,
    /// For a superseded one, the member of its group the Step's Sessions
    /// enter (step 6).
    pub(crate) superseded_by: Option<usize>,
    /// For a superseded one at job creation, whether its `hostRequirements`
    /// are resolved for the Step, only to report their errors (step 6,
    /// [`DeclaringEnvironment::superseded_requirements_resolved`]).
    pub(crate) resolves_superseded_requirements: bool,
    /// The Step's checked values for it (step 7).
    pub(crate) values: Option<job::EnvironmentParameterValues>,
}

impl<'a> EntityState<'a> {
    /// `steps[i]` of `sub`, whose template scope is `symtab`, before any
    /// §7.4.1 step.
    pub(crate) fn step(
        sub: &Submission<'_>,
        i: usize,
        template: &'a template::StepTemplate,
        symtab: SymbolTable,
        discarded_host_requirements: Vec<DiscardedHostRequirement>,
    ) -> Self {
        Self::new(
            sub,
            i,
            Requester::Step(template),
            path_index(&path_field(&sub.job_path, "steps"), i),
            symtab,
            discarded_host_requirements,
        )
    }

    /// The entity `requester` of `sub`, at `path`, filed under `index`,
    /// whose template scope is `symtab`, before any §7.4.1 step.
    pub(crate) fn new(
        sub: &Submission<'_>,
        index: usize,
        requester: Requester<'a>,
        path: Vec<PathElement>,
        symtab: SymbolTable,
        discarded_host_requirements: Vec<DiscardedHostRequirement>,
    ) -> Self {
        let label = match requester.attachment() {
            None => format!("{} '{}'", requester.kind().noun(), requester.name()),
            Some(doc) => format!(
                "Service '{}' ({})",
                requester.name(),
                sub.attachment_document(doc)
            ),
        };
        Self {
            index,
            requester,
            label,
            path,
            symtab,
            entries: Vec::new(),
            envs: (0..sub.candidates.len())
                .map(|_| EnvState::default())
                .collect(),
            step_environments_enabled: vec![Some(true); requester.step_environments().len()],
            not_found: Vec::new(),
            discarded_host_requirements,
            stopped: false,
        }
    }

    /// How job creation names and files the entity.
    pub(crate) fn who(&self) -> Who<'_> {
        Who {
            label: &self.label,
            index: self.index,
        }
    }

    /// What the `enableIf` of `dependencies[j]` is known to be before the
    /// Job is created (§7.6 rule 5): as its document's template validation
    /// knows it, for a Job Template's Step or Service and for an
    /// Environment Template's Service alike.
    fn known_entry(&self, known: &KnownInputs, j: usize) -> Option<bool> {
        match self.requester {
            Requester::Step(_) => known.enable_ifs.entry(self.index, j),
            Requester::Service {
                k,
                attachment: None,
                ..
            } => known.enable_ifs.service_entry(k, j),
            Requester::Service {
                k,
                attachment: Some(doc),
                ..
            } => known
                .attached_services
                .get(doc)
                .map_or(Some(true), |known| known.service_entry(k, j)),
        }
    }

    /// Whether the Step's Sessions enter Environment `c` of the Job: never
    /// for a [`stopped`](Self::stopped) Step.
    pub(crate) fn enters(&self, c: usize) -> bool {
        !self.stopped && self.envs[c].status == Some(EnvironmentStatus::Entered)
    }

    /// Whether an entry that is not known to be disabled names Environment
    /// `c` ambiguously (§3.2.1 item 3): job creation computes no values
    /// for it then, since such an enabled entry stops the Step.
    pub(crate) fn named_ambiguously(&self, c: usize) -> bool {
        self.entries.iter().any(|e| {
            e.enabled != Some(false)
                && matches!(&e.target, EntryTarget::Ambiguous(many) if many.contains(&c))
        })
    }

    /// Whether Environment `c`'s own `enableIf` is not evaluated for the
    /// Step before the Job is created ([`EnvState::enable_if_not_evaluated`]): its
    /// values fail, so job creation skips its requirements (§3.3.3), and
    /// once they are fixed the `enableIf` decides.
    pub(crate) fn enable_if_not_evaluated(&self, c: usize) -> bool {
        self.envs[c].enable_if_not_evaluated
    }

    /// Whether the Step's values for Environment `c` are not known before
    /// the Job is created: an entry whose `enableIf` is not known may name
    /// it. (An enabled entry that names it ambiguously stops the Step.)
    fn values_unknown(&self, c: usize) -> bool {
        self.entries
            .iter()
            .any(|e| e.enabled.is_none() && e.targets().contains(&c))
    }

    /// For Environment `c`, superseded for the Step, when its
    /// `hostRequirements` are resolved for the Step (step 8,
    /// [`EnvState::resolves_superseded_requirements`]): the Step's values for it that
    /// convert, whether or not they meet the other constraints, and the
    /// name and type of each of the others, which fail to resolve or do not
    /// convert, and are read as `unresolved[T]` (§4 item 7). `None` when
    /// they are not resolved for the Step.
    pub(super) fn superseded_values<'d>(
        &self,
        c: usize,
        candidate: &super::Candidate<'d>,
    ) -> Option<SupersededValues<'d>> {
        let env = &self.envs[c];
        if env.status != Some(EnvironmentStatus::Superseded)
            || !env.resolves_superseded_requirements
        {
            return None;
        }
        let pending = env.pending.as_ref()?;
        let mut table = SymbolTable::new();
        let mut unresolved = Vec::new();
        let defs = candidate.environment.env_parameter_definitions.as_deref();
        let defs = defs.unwrap_or(&[]);
        for (def, value) in defs.iter().zip(&pending.known) {
            match value {
                // A definition's name is an `<Identifier>`, so `set`
                // cannot fail on it.
                Some(v) => {
                    let _ = table.set(def.name(), v.clone());
                }
                None => unresolved.push((def.name(), def.job_param_type())),
            }
        }
        let values = (!defs.is_empty()).then(|| job::EnvironmentParameterValues {
            document: candidate.document.clone(),
            environment: candidate.environment.name.clone(),
            values: openjd_expr::SerializedSymbolTable::from_symtab(&table),
        });
        Some(SupersededValues { values, unresolved })
    }

    /// What the Step's enabled entry for Environment `c` supplies, if it
    /// has one.
    pub(crate) fn supplied<'s>(
        &'s self,
        c: usize,
        none: &'s BTreeMap<String, EnvironmentParameterValue>,
    ) -> Option<Supplied<'s>> {
        let entry = self.entries.iter().find(|e| {
            e.enabled == Some(true)
                && matches!(e.target, EntryTarget::JobEnvironment(t) | EntryTarget::Attached(t) if t == c)
        })?;
        let params = match &entry.dep.parameters {
            Some(p) => &p.0,
            None => none,
        };
        Some(Supplied {
            noun: self.requester.kind().noun(),
            entity: self.requester.name(),
            params,
            symtab: &self.symtab,
            entry_path: entry.path.clone(),
        })
    }
}

/// §7.4.1 step 2: each `environment:` entry's `enableIf` (§3.2 item 3.2).
///
/// It resolves in the Step's template scope; before the Job is created it
/// is what template validation knows (§7.6 rule 5). A duplicate entry is
/// §3.2 constraint 3, which template validation checks; it is checked again
/// for a template edited after decoding, so a second entry is not silently
/// ignored.
pub(crate) fn step2_entry_enable_ifs(
    sub: &Submission<'_>,
    state: &mut EntityState<'_>,
    staged: &mut StagedErrors,
) {
    // An Environment Template's Service resolves under its own document's
    // context, as its other fields do.
    let att_ctx = state
        .requester
        .attachment()
        .map(|doc| super::attachment_context(&sub.attached[doc], sub.ctx));
    let policy = ResolvePolicy::new(att_ctx.as_ref().unwrap_or(sub.ctx));
    let deps_path = path_field(&state.path, "dependencies");
    let mut seen = HashSet::new();
    for (j, dep) in state.requester.dependencies().iter().enumerate() {
        let Some(name) = dep.environment() else {
            continue;
        };
        let path = path_index(&deps_path, j);
        let errors = staged.at(Stage::Step2, state.index, j);
        if !seen.insert(name) {
            errors.add(
                &path_field(&path, "environment"),
                format!("duplicate environment dependency '{name}'."),
            );
            continue;
        }
        let enabled = match &sub.known {
            Some(known) => state.known_entry(known, j),
            None => resolve_enable_if(dep.enable_if.as_ref(), &state.symtab, policy, &path, errors),
        };
        state.entries.push(Entry {
            index: j,
            dep,
            name,
            path,
            enabled,
            target: EntryTarget::Absent,
        });
    }
}

/// §7.4.1 step 3: each entry's name resolved (§3.2.1 items 1–5).
///
/// A Job Environment comes first, then the attachments. For an enabled
/// entry, a required one that resolves to nothing, and a name two or more
/// attachments define, are errors; an optional one that resolves to nothing
/// has no effect, with a warning (item 2). An enabled entry's `parameters`
/// are checked at step 5 whatever `required` says, so one for an
/// Environment that declares none is an error (§3.2 constraint 5). A
/// disabled entry, or one whose `enableIf` is not known, supplies nothing,
/// so it is resolved only to learn what it may mean (step 4): one that
/// resolves to nothing has no effect, whatever `required` says, and a name
/// two or more attachments define refers to each of them (item 3).
pub(crate) fn step3_resolve_entries(
    envs: &dyn EnvironmentChoices<'_>,
    state: &mut EntityState<'_>,
    staged: &mut StagedErrors,
    warnings: &mut Vec<SubmissionWarning>,
) {
    for e in &mut state.entries {
        e.target = envs.resolve(e.name);
        if e.enabled != Some(true) {
            continue;
        }
        envs.report_entry(
            state.requester.kind(),
            e.name,
            e.dep,
            &e.path,
            &e.target,
            staged.at(Stage::Step3, state.index, e.index),
            warnings,
        );
        // A required entry that names nothing is an error, which stops the
        // Step, so only an optional one's `not_found` is ever returned.
        if matches!(e.target, EntryTarget::Absent) {
            state.not_found.push(OptionalEntryNotFound {
                step_template_dependency_index: e.index,
                environment: e.name.to_string(),
            });
        }
    }
}

/// §7.4.1 step 4: the Step's set of Environments (§4 item 4, §3.2 item 3.2).
///
/// Its Sessions would enter every Environment with `activation:
/// ALWAYS` (or from a document that does not list `ENV_PARAMS`), every
/// `BY_DEFAULT` one that no disabled entry declines, and every
/// `ON_REQUEST` one an enabled entry requests; one an entry whose
/// `enableIf` is not known may name is `NotKnown`, unless it is
/// `ALWAYS`. A disabled entry for an `ALWAYS` one is an error naming the
/// Step and the Environment, at the entry's `enableIf`.
pub(crate) fn step4_environment_set(
    envs: &dyn EnvironmentChoices<'_>,
    state: &mut EntityState<'_>,
    staged: &mut StagedErrors,
) {
    let mut entry = vec![(false, false, false); envs.len()];
    for e in &state.entries {
        // An enabled entry naming several is an error (step 3), which stops
        // the Step, and it requests none of them.
        let ambiguous = matches!(e.target, EntryTarget::Ambiguous(_));
        for &c in e.targets() {
            match e.enabled {
                Some(true) if ambiguous => {}
                Some(true) => entry[c].1 = true,
                None => entry[c].2 = true,
                Some(false) => {
                    entry[c].0 = true;
                    let de = envs.get(c);
                    if de.disabled_entry_effect() == DisabledEntryEffect::Error {
                        staged.at(Stage::Step4, state.index, e.index).add(
                            &path_field(&e.path, "enableIf"),
                            always_entry_disabled_message(
                                state.requester.kind(),
                                state.requester.name(),
                                &de.label,
                            ),
                        );
                    }
                }
            }
        }
    }
    for (c, env) in state.envs.iter_mut().enumerate() {
        if !envs.offers(c) {
            continue;
        }
        let de = envs.get(c);
        let (disabled, requested, not_known) = entry[envs.reached_environment(c)];
        let applies = de.applies(KnownEntry::from_entry_flags(disabled, requested, not_known));
        env.applies = applies == KnownApplicability::Applies;
        env.status = match applies {
            KnownApplicability::Applies => Some(EnvironmentStatus::Entered),
            KnownApplicability::NotKnown => Some(EnvironmentStatus::NotKnown),
            // Only a disabled entry leaves a Step's Sessions out of a
            // `BY_DEFAULT` one.
            KnownApplicability::DoesNotApply => (de.disabled_entry_effect()
                == DisabledEntryEffect::Declines)
                .then_some(EnvironmentStatus::Declined),
        };
    }
}

/// §7.4.1 step 5: the Step's effective values (§3.2.2), constraints 5 and 7.
///
/// They are computed for each Environment in the Step's set, with
/// constraint 5 (an entry's keys) and constraint 7 (every parameter without
/// a `default` supplied), whatever the Environment's own `enableIf` or
/// `exclusiveGroup` decide (§3.2 constraint 7); not for one whose values
/// are not known before the Job is created. One error lists the
/// attachments' missing parameters and one the Job Environments', each
/// filed under the first Environment it lists
/// ([`Attachments::report_or_collect_missing_parameters`] sorts out the attachments no entry of the
/// Step can reach).
pub(crate) fn step5_effective_values<'a>(
    sub: &Submission<'_>,
    envs: &dyn EnvironmentChoices<'a>,
    state: &mut EntityState<'a>,
    staged: &mut StagedErrors,
) {
    let none = BTreeMap::new();
    let step_env_names: HashSet<&str> = state
        .requester
        .step_environments()
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    let attached = envs.attached();
    let mode = match sub.known {
        Some(_) => Mode::Static,
        None => Mode::Concrete {
            default_symtab: &sub.default_symtab,
        },
    };
    // The attachments' missing parameters, then the Job Environments', each
    // with the first Environment that has some.
    let mut missing: [(Vec<_>, Option<usize>); 2] = Default::default();
    for c in 0..envs.len() {
        if state.envs[c].status != Some(EnvironmentStatus::Entered)
            || envs.reached_environment(c) != c
            || state.values_unknown(c)
        {
            continue;
        }
        let de = envs.get(c);
        let errors = staged.at(Stage::Step5, state.index, c);
        let pending = de.values_for_step(
            state.supplied(c, &none).as_ref(),
            mode,
            sub.scope(c).0,
            errors,
        );
        // Kept in `pending` too: a superseded Environment's `enableIf` is
        // not evaluated where a value is missing (step 6).
        let names = pending.missing.clone();
        let (list, first) = &mut missing[usize::from(c >= attached)];
        let before = list.len();
        if c < attached {
            envs.report_or_collect_missing_parameters(
                c,
                names,
                &step_env_names,
                &state.path,
                list,
                errors,
            );
        } else if !names.is_empty() {
            list.push((de.label.clone(), names));
        }
        if list.len() > before {
            first.get_or_insert(c);
        }
        state.envs[c].pending = Some(pending);
    }
    let kind = state.requester.kind();
    for ((list, first), why) in missing.into_iter().zip(envs.missing_reasons(kind)) {
        report_missing_parameters(
            &state.path,
            kind.noun(),
            state.requester.name(),
            &list,
            why,
            staged.at(Stage::Step5, state.index, first.unwrap_or(NO_SINGLE_INDEX)),
        );
    }
}

/// §7.4.1 step 6: the Environments' own `enableIf`s and groups (§4 items 6, 7).
///
/// First each Step Environment's, in the Step's template scope; then the
/// Environments that remain in the Step's set, in the Job's
/// Environment order (§4 items 6 and 7). One whose `exclusiveGroup` an
/// earlier one that remains in the set already has is superseded. At job
/// creation its own `enableIf` is still evaluated with the Step's values,
/// only to report an error, and decides whether its `hostRequirements` are
/// resolved for the Step (step 8) but not the Step's set
/// ([`DeclaringEnvironment::superseded_requirements_resolved`]). For any other, its own
/// `enableIf` is decided with the Step's values
/// ([`DeclaringEnvironment::decide_enable_if`]), and one it does not disable takes
/// its group. Before the Job is created, an
/// `enableIf` is what is known of it ([`KnownInputs::enabled`]), and an
/// Environment is entered, disabled or superseded only when that is
/// certain (§4, after item 11); otherwise it is `NotKnown`.
pub(crate) fn step6_enable_ifs_and_groups<'a>(
    sub: &Submission<'_>,
    envs: &dyn EnvironmentChoices<'a>,
    state: &mut EntityState<'a>,
    staged: &mut StagedErrors,
) {
    let policy = ResolvePolicy::new(sub.ctx);
    for (j, env) in state.requester.step_environments().iter().enumerate() {
        state.step_environments_enabled[j] = match &sub.known {
            Some(known) => known.enable_ifs.step_environment(state.index, j),
            None => {
                let path = path_index(&path_field(&state.path, "stepEnvironments"), j);
                // Step Environments come after every Job Environment in the
                // Job's Environment order.
                let errors = staged.at(Stage::Step6, state.index, envs.len() + j);
                let enabled =
                    resolve_enable_if(env.enable_if.as_ref(), &state.symtab, policy, &path, errors);
                Some(enabled != Some(false))
            }
        };
    }
    // Per group: the first Environment that may take it, whether that one
    // certainly does, and whether one certainly has.
    let mut groups: HashMap<&str, (usize, bool, bool)> = HashMap::new();
    for c in 0..envs.len() {
        // A Job Environment whose name an earlier one has gets no decision
        // of its own.
        if envs.reached_environment(c) != c {
            continue;
        }
        let certain = match state.envs[c].status {
            Some(EnvironmentStatus::Entered) => true,
            Some(EnvironmentStatus::NotKnown) => false,
            _ => continue,
        };
        let de = envs.get(c);
        let group = de.env.effective_exclusive_group();
        if let Some(&(first, first_certain, true)) = group.and_then(|g| groups.get(g)) {
            let who = Who {
                label: &state.label,
                index: state.index,
            };
            let env = &mut state.envs[c];
            if certain {
                env.status = Some(EnvironmentStatus::Superseded);
                env.superseded_by = first_certain.then_some(first);
                // §4 item 7: its own `enableIf` is still evaluated for the
                // entity, so that an error in it is reported.
                if let (None, Some(pending)) = (&sub.known, &env.pending) {
                    let (policy, base) = sub.scope(c);
                    env.resolves_superseded_requirements =
                        de.superseded_requirements_resolved(pending, who, base, policy);
                }
            }
            continue;
        }
        let enabled = match &sub.known {
            Some(known) => {
                let (enabled, enable_if_not_evaluated) = known.enabled(sub, envs, state, c);
                state.envs[c].enable_if_not_evaluated = enable_if_not_evaluated;
                enabled
            }
            None => {
                let Some(pending) = &state.envs[c].pending else {
                    unreachable!("step 5 gives every entered Environment values")
                };
                let (policy, base) = sub.scope(c);
                Some(de.decide_enable_if(pending, state.who(), base, policy) != EnableIf::Disabled)
            }
        };
        // An earlier one of its group that may take the group leaves it
        // `NotKnown`: superseded, or decided by its own enableIf.
        let first = group.is_none_or(|g| !groups.contains_key(g));
        let env = &mut state.envs[c];
        if enabled == Some(false) {
            if certain && first {
                env.status = Some(EnvironmentStatus::Disabled);
            } else {
                env.status = Some(EnvironmentStatus::NotKnown);
            }
            continue;
        }
        // Entered by itself, it takes the group if no earlier one does, so
        // the group is then certainly taken.
        let own = certain && enabled == Some(true);
        let certain = own && first;
        if !certain {
            env.status = Some(EnvironmentStatus::NotKnown);
        }
        if let Some(group) = group {
            groups.entry(group).or_insert((c, certain, false)).2 |= own;
        }
    }
}

/// What is known before the Job is created (§7.6 rule 5), with which
/// `check_environment_templates` takes §7.4.1's steps in place of the
/// values job creation resolves.
pub(crate) struct KnownInputs {
    /// The Job Template's `enableIf`s, as template validation knows them.
    pub(crate) enable_ifs: tvfs::KnownEnableIfs,
    /// Each attached Environment's own `enableIf`, as its Environment
    /// Template's validation knows it.
    pub(crate) attached: Vec<Option<bool>>,
    /// Per attached Environment Template, the `enableIf`s of its Services'
    /// entries (RFC 0009), as its validation knows them.
    pub(crate) attached_services: Vec<tvfs::KnownEnableIfs>,
}

impl KnownInputs {
    /// What Environment `c`'s own `enableIf` is known to be for the Step of
    /// `state`, and whether it is not evaluated: `Some(true)` for one with
    /// `activation: ALWAYS`, which cannot be disabled (§3.2.2 item 6), and,
    /// not evaluated, for one that reads a value of the Step's that is
    /// missing or a literal that does not convert (§3.2.2 item 2); not known
    /// when it reads a format string, which may fail to resolve, and is not
    /// known to be `true`.
    fn enabled(
        &self,
        sub: &Submission<'_>,
        envs: &dyn EnvironmentChoices<'_>,
        state: &EntityState<'_>,
        c: usize,
    ) -> (Option<bool>, bool) {
        let de = envs.get(c);
        if !de.activation.can_be_disabled() {
            return (Some(true), false);
        }
        let none = BTreeMap::new();
        let supplied = state.supplied(c, &none);
        let params = supplied.as_ref().map_or(&none, |s| s.params);
        let reads = tv::enable_if_reads(de.env, &sub.candidates[c].ctx);
        let mut may_fail = false;
        for def in &reads {
            match params.get(def.name()).or(def.default.as_ref()) {
                None => return (Some(true), true),
                Some(EnvironmentParameterValue::FormatString(_)) => may_fail = true,
                Some(EnvironmentParameterValue::Literal(_)) => {}
            }
        }
        if tv::reads_unconvertible_literal(&reads, Some(params)) {
            return (Some(true), true);
        }
        let attached = self.attached.len();
        let known = if c < attached {
            self.attached[c]
        } else {
            self.enable_ifs.job_environment(c - attached)
        };
        (known.filter(|k| *k || !may_fail), false)
    }
}

/// §7.4.1 step 7: the value checks (§3.2 constraint 6).
///
/// They are made for each Environment with values from step 5 that remains
/// in the Step's set, whose values the Step keeps.
pub(crate) fn step7_value_checks<'a>(
    envs: &dyn EnvironmentChoices<'a>,
    state: &mut EntityState<'a>,
    staged: &mut StagedErrors,
) {
    let who = Who {
        label: &state.label,
        index: state.index,
    };
    for (c, env) in state.envs.iter_mut().enumerate() {
        if env.status != Some(EnvironmentStatus::Entered) {
            continue;
        }
        if let Some(pending) = env.pending.take() {
            env.values =
                envs.get(c)
                    .commit_values(pending, who, staged.at(Stage::Step7, who.index, c));
        }
    }
}

/// The errors about no single entity: each failed `enableIf` of an
/// Environment, reported once for all the Steps and Services it was
/// resolved for and filed under the first (§7.4.1 step 6), and each
/// unreachable attachment with parameters no entity can supply, where it
/// applies to some entity of `states` that is not stopped (§3.2 constraint
/// 7), filed after the entities' errors of step 5. An Environment
/// Template's Service never applies here: it decides its Environments with
/// Environments of its own (`external`).
pub(crate) fn report_shared_errors(
    envs: &Environments<'_>,
    states: &[EntityState<'_>],
    staged: &mut StagedErrors,
) {
    for c in 0..envs.len() {
        envs.get(c).report_enable_if_errors(|first, path, message| {
            staged.at(Stage::Step6, first, c).add(&path, message);
        });
    }
    let applies: Vec<bool> = (0..envs.attached.declaring.len())
        .map(|doc| states.iter().any(|s| !s.stopped && s.envs[doc].applies))
        .collect();
    envs.attached.report_unreachable(
        |doc, path, message| {
            staged
                .at(Stage::Step5, NO_SINGLE_INDEX, doc)
                .add(path, message)
        },
        |doc| applies[doc],
    );
}

/// §4 item 6, §7.4.1 step 6, at job creation: the own `enableIf` of each
/// Environment of `envs` that no Step or Service evaluated, evaluated once
/// for the Job ([`DeclaringEnvironment::evaluate_enable_if_for_job`]) and filed after
/// every entity's errors of step 6; so is a duplicate-named Job
/// Environment's (a template-validation error), which no entity reaches, as
/// its `hostRequirements` are (step 8). An evaluation for a Service counts
/// as one for a Step (Template Schemas §3.2, the paragraph before
/// constraint 10). The Steps and the Job Template's Services decide with
/// `envs`; an Environment Template's Service decides with Environments of
/// its own (`external`), so `by_attached_service(c)` says whether one that
/// is used evaluated Environment `c`'s. `services` is whether the Job has a
/// Service, which the note then names.
pub(crate) fn evaluate_enable_ifs_for_job(
    sub: &Submission<'_>,
    envs: &Environments<'_>,
    by_attached_service: impl Fn(usize) -> bool,
    services: bool,
    staged: &mut StagedErrors,
) {
    if sub.known.is_some() {
        return;
    }
    let note = enable_if_for_the_job_note(services);
    for c in 0..envs.len() {
        if by_attached_service(c) {
            continue;
        }
        let (policy, base) = sub.scope(c);
        envs.get(c).evaluate_enable_if_for_job(
            base,
            policy,
            &note,
            staged.at(Stage::Step6, NO_SINGLE_INDEX, c),
        );
    }
}

/// §4 item 6: at job creation, the Step Environments' `enableIf`s of
/// `state`, a Step that is [`stopped`](EntityState::stopped), so that step 6
/// evaluates none of them, evaluated once for the Job: in the Step's
/// template scope with `Step.Name` concrete and every `let` binding as
/// `unresolved[T]` of the type of its value. An error is reported only
/// where it holds whatever those values are, filed after every Step's
/// errors of step 6 and the Environments evaluated for the Job, by Step and
/// then entry, and the result is discarded. A Service has no Step
/// Environments, so there is nothing to evaluate for one.
pub(crate) fn evaluate_step_environment_enable_ifs_for_job(
    sub: &Submission<'_>,
    envs: &dyn EnvironmentChoices<'_>,
    state: &EntityState<'_>,
    staged: &mut StagedErrors,
) {
    let Requester::Step(st) = state.requester else {
        return;
    };
    if sub.known.is_some() {
        return;
    }
    let mut symtab: Option<SymbolTable> = None;
    let policy = ResolvePolicy::new(sub.ctx);
    let ev = ExprFieldEval::for_template_scope(policy.ctx);
    for (j, env) in st.step_environments.iter().flatten().enumerate() {
        let Some(field @ ExprField::Expression(_)) = env.enable_if.as_ref() else {
            continue;
        };
        let symtab = symtab.get_or_insert_with(|| {
            let mut symtab = state.symtab.clone();
            for name in st
                .let_bindings
                .iter()
                .flatten()
                .filter_map(|b| b.split_once('=').map(|(name, _)| name.trim()))
            {
                if let Some(v) = symtab.get_value(name) {
                    let t = v.expr_type();
                    // The name is already bound, so `set` cannot fail.
                    let _ = symtab.set(name, ExprValue::unresolved(t));
                }
            }
            symtab
        });
        if let Err(msg) = expr_field::resolve_partially(field, &ExprType::BOOL, symtab, &ev) {
            let path = path_index(&path_field(&state.path, "stepEnvironments"), j);
            // One position per Step, after the Environments', so two
            // stopped Steps' errors follow the template's order.
            staged
                .at(
                    Stage::Step6,
                    NO_SINGLE_INDEX,
                    envs.len().saturating_add(state.index),
                )
                .add(
                    &path_field(&path, "enableIf"),
                    with_note(&msg, STEP_ENABLE_IF_FOR_THE_JOB_NOTE),
                );
        }
    }
}
