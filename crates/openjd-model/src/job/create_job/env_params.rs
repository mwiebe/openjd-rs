// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Each Step's Environments and its effective Environment parameter values
//! (`ENV_PARAMS`, Template Schemas §3.2.2), decided by job creation in the
//! steps of §7.4.1.
//!
//! Job creation keeps one [`StepState`] per Step and takes the steps in
//! order, each a function named after it: [`step2_entry_enable_ifs`],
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

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::{ExprType, ExprValue, FormatStringOptions, SymbolTable};

use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::format_string::FormatString;
use crate::job;
use crate::template::expr_field::{self, ExprField, ExprFieldEval};
use crate::template::validate_v2023_09::env_params::{
    self as tv, always_entry_disabled_message, EntryTarget, EVERY_JOB_ENVIRONMENT,
};
use crate::template::validate_v2023_09::format_strings as tvfs;
use crate::template::validate_v2023_09::steps_scope;
use crate::template::{
    self, DisabledEntryEffect, EnvironmentParameterDefinition, EnvironmentParameterValue,
    KnownApplicability, KnownEntry,
};
use crate::types::{JobParameterType, ValidationContext};

use super::external::{Attachments, SubmissionWarning, EVERY_ATTACHED_ENVIRONMENT};
use super::host_requirements::{
    evaluated_for_steps_note, with_note, CONTROL_FLOW_ENABLE_IF_FOR_THE_JOB_NOTE,
    CONTROL_FLOW_STEP_ENABLE_IF_FOR_THE_JOB_NOTE, ENABLE_IF_FOR_THE_JOB_NOTE,
    STEP_ENABLE_IF_FOR_THE_JOB_NOTE,
};
use super::parameters::coerce_from_str;
use super::staged::{Stage, StagedErrors, NO_SINGLE_INDEX};
use super::{EvalBudgets, Submission};
use crate::job::{DiscardedHostRequirement, EnvironmentStatus, OptionalEntryNotFound};
use crate::template::validate_v2023_09::helpers::{steps_phrase, ByValues};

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
    /// The name of the Step whose entry it is, which the constraint 5
    /// messages name first.
    pub(crate) step: &'s str,
    /// The entry's `parameters`, by name; empty for an entry without them.
    pub(crate) params: &'s BTreeMap<String, EnvironmentParameterValue>,
    /// The scope its format strings resolve in (§3.2 bullet 2).
    pub(crate) symtab: &'s SymbolTable,
    /// The entry's full path, `... -> steps[i] -> dependencies[j]`.
    pub(crate) entry_path: Vec<PathElement>,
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
    /// it reads (§3.2.2), with the Steps they were evaluated for, in Step
    /// order.
    decisions: RefCell<EnableIfDecisions>,
    /// The names of the parameters the `enableIf` reads, found on first
    /// use ([`enable_if_reads`](Self::enable_if_reads)).
    reads: OnceCell<Option<HashSet<String>>>,
    /// For an Environment with `activation: ALWAYS`, the Steps its
    /// `enableIf` is `false` for, in the order they were decided: each is an
    /// error (§4 item 4, §3.2.2 item 6), reported once for all of them by
    /// [`report_enable_if_errors`](Self::report_enable_if_errors).
    always_disabled: RefCell<Vec<String>>,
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
/// they were evaluated with, with the names of the Steps each was resolved
/// for: `true` or `false`, `None` for an unresolved result (only a
/// superseded Environment's, which may read a value as `unresolved[T]`),
/// or the error.
type EnableIfDecisions = ByValues<Result<Option<bool>, String>, String>;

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

    /// Report the value checks of `pending`, for a Step named `step_name`
    /// for which the Environment is not disabled, and return its values
    /// (`None` when a parameter has no value or a check failed). A failed
    /// resolved `default` is reported once, naming the first Step that
    /// reports it. The parameters it lacks (constraint 7) are the caller's
    /// to report, from [`PendingValues::missing`], before this is called.
    ///
    /// With `per_step` (`CONTROL_FLOW`), a failed resolved `default` that
    /// is not a literal is reported once for each Step, since each Step's
    /// Environment selection is applied, or never made, on its own (RFC
    /// 0011 `<Environment>` item 3).
    pub(crate) fn commit_values(
        &self,
        pending: PendingValues<'a>,
        step_name: &str,
        per_step: bool,
        errors: &mut ValidationErrors,
    ) -> Option<job::EnvironmentParameterValues> {
        for d in pending.deferred {
            match d {
                Deferred::Error(e) => errors.errors.push(e),
                Deferred::Default(k) => {
                    let Some(outcome) = self.defaults[k].get() else {
                        continue;
                    };
                    // A literal `default` is checked once, as a definition
                    // (`check_literal_defaults`), whatever `per_step`.
                    let literal = matches!(
                        self.defs[k].default,
                        Some(EnvironmentParameterValue::Literal(_))
                    );
                    if outcome.reported.replace(true) && (!per_step || literal) {
                        continue;
                    }
                    for e in &outcome.errors {
                        let mut e = e.clone();
                        e.message = format!(
                            "for Step '{step_name}', which does not supply this parameter: {}",
                            e.message
                        );
                        errors.errors.push(e);
                    }
                }
            }
        }
        pending.values
    }

    /// Decide this Environment's own `enableIf` (§4 item 6) for the Step
    /// named `step_name`, whose effective values for it are `pending`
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
    /// Steps with the same values share one evaluation, whose error, if
    /// any, [`report_enable_if_errors`](Self::report_enable_if_errors)
    /// reports once, naming them all.
    ///
    /// An Environment with `activation: ALWAYS` cannot be disabled (§4 item
    /// 4, §3.2.2 item 6): a `false` result records the Step for that error,
    /// which `report_enable_if_errors` reports, and returns
    /// [`EnableIf::Enabled`], so the Step is checked as entering it and its
    /// other mistakes for it are reported in the same run. An `enableIf`
    /// that is not evaluated is also [`EnableIf::Enabled`] for it.
    pub(crate) fn decide_enable_if(
        &self,
        pending: &PendingValues<'_>,
        step_name: &str,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
    ) -> EnableIf {
        let decision = self.own_enable_if_before_activation(pending, step_name, base, policy);
        if self.activation.can_be_disabled() {
            return decision;
        }
        match decision {
            EnableIf::Disabled => {
                self.always_disabled
                    .borrow_mut()
                    .push(step_name.to_string());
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
        step_name: &str,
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
        match self.evaluate_enable_if(field, pending, step_name, base, policy, false) {
            None => EnableIf::NotEvaluated,
            Some(Err(())) => EnableIf::Failed,
            Some(Ok(Some(false))) => EnableIf::Disabled,
            // Every value it reads is concrete here, so the result is too.
            Some(Ok(_)) => EnableIf::Enabled,
        }
    }

    /// §4 item 7, §7.4.1 step 6: evaluate the own `enableIf` of this
    /// Environment, which is superseded for the Step named `step_name`, so
    /// that its error is reported (once, with the Steps that share its
    /// values, by [`report_enable_if_errors`](Self::report_enable_if_errors)).
    /// The Step's values `pending` are not checked: one that fails to
    /// resolve or does not convert is read as `unresolved[T]` of its
    /// parameter's type, and one that is missing (constraint 7) stops the
    /// evaluation, as for any Environment (§3.2.2 item 2). The result does
    /// not change the Step's set.
    ///
    /// Returns whether the Environment's `hostRequirements` are resolved for
    /// the Step (§4 item 7): unless the `enableIf` is `false`, which an
    /// unresolved or failed result is not, and unless a value is missing,
    /// which is already an error (as for an entered Environment whose
    /// values were rejected, step 8).
    pub(crate) fn superseded_requirements_resolved(
        &self,
        pending: &PendingValues<'_>,
        step_name: &str,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
    ) -> bool {
        let not_false = match self.env.enable_if.as_ref() {
            None => true,
            Some(field) => match field.as_bool() {
                Some(b) => b,
                None => !matches!(
                    self.evaluate_enable_if(field, pending, step_name, base, policy, true),
                    Some(Ok(Some(false)))
                ),
            },
        };
        not_false && pending.missing.is_empty()
    }

    /// Evaluate the expression `field`, this Environment's `enableIf`, for
    /// the Step named `step_name`, with its values `pending`, in `base`
    /// plus this Environment's `Env.RawParam.*` of any type (a path as its
    /// unmapped string) and `Env.Param.*` of types other than PATH and
    /// LIST[PATH] (§7.3.2). Only the values it reads (references, whether
    /// or not evaluation reaches the reference) are bound. `None` when it
    /// is not evaluated: it reads a value that is missing, or, unless
    /// `superseded`, one that fails to resolve or does not convert
    /// (§3.2.2 item 2). For a `superseded` Environment such a value is
    /// `unresolved[T]` of its parameter's type (§4 item 7).
    ///
    /// Steps with the same values share one evaluation. The result is
    /// `Ok` with the value (`None` when it is unresolved), or `Err` when it
    /// failed, which `report_enable_if_errors` reports.
    fn evaluate_enable_if(
        &self,
        field: &ExprField,
        pending: &PendingValues<'_>,
        step_name: &str,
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
        // The key holds only the values it reads, so Steps that differ in
        // the others share one evaluation (§3.2.2 equality). The read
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
        let result = decisions.add(key, step_name.to_string(), evaluate);
        Some(result.as_ref().copied().map_err(|_| ()))
    }

    /// §4 item 6, §7.4.1 step 6: when no Step evaluated this Environment's
    /// own `enableIf` (an expression), whatever the reason, evaluate it
    /// once for the Job, in `base` with every `Env.Param.*` and
    /// `Env.RawParam.*` as `unresolved[T]` of its parameter's type, its
    /// `default` unused. An error is reported, at `<environment> ->
    /// enableIf`, only where it holds whatever those values are; the
    /// result is discarded.
    pub(crate) fn evaluate_enable_if_for_job(
        &self,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
        errors: &mut ValidationErrors,
    ) {
        self.evaluate_enable_if_for_job_unless(
            |_| true,
            base,
            policy,
            ENABLE_IF_FOR_THE_JOB_NOTE,
            errors,
        );
    }

    /// [`evaluate_enable_if_for_job`](Self::evaluate_enable_if_for_job), unless a Step named
    /// in `counts` evaluated the `enableIf`, with `note` on its error. With
    /// `CONTROL_FLOW`, `counts` names the Steps whose Environment selection
    /// job creation applies (Template Schemas §4 `CONTROL_FLOW` rule 3).
    pub(crate) fn evaluate_enable_if_for_job_unless(
        &self,
        counts: impl Fn(&str) -> bool,
        base: &SymbolTable,
        policy: ResolvePolicy<'_>,
        note: &str,
        errors: &mut ValidationErrors,
    ) {
        let Some(field @ ExprField::Expression(_)) = self.env.enable_if.as_ref() else {
            return;
        };
        if self
            .decisions
            .borrow()
            .groups()
            .iter()
            .any(|(_, steps)| steps.iter().any(|s| counts(s)))
        {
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
    /// the Steps it was evaluated for; then, for an Environment with
    /// `activation: ALWAYS`, one error naming every Step its `enableIf` is
    /// `false` for (§4 item 4, §3.2.2 item 6). Each goes to `add` with the
    /// name of the first Step it names, its path and its message.
    ///
    /// With `per_step` (`CONTROL_FLOW`), each error is reported once per
    /// Step it holds for, naming only that Step, since each Step's
    /// Environment selection is applied, or never made, on its own (RFC
    /// 0011 `<Environment>` item 3).
    pub(crate) fn report_enable_if_errors(
        &self,
        per_step: bool,
        mut add: impl FnMut(&str, Vec<PathElement>, String),
    ) {
        let groups = |steps: &[String]| -> Vec<Vec<String>> {
            if per_step {
                steps.iter().map(|s| vec![s.clone()]).collect()
            } else {
                vec![steps.to_vec()]
            }
        };
        for (result, all_steps) in self.decisions.borrow().groups() {
            let Err(msg) = result else {
                continue;
            };
            for steps in groups(all_steps) {
                // The note goes after the first line, as for host
                // requirements, so an expression error's source and caret
                // lines stay last.
                add(
                    &steps[0],
                    path_field(&self.env_path, "enableIf"),
                    with_note(msg, &evaluated_for_steps_note(&steps)),
                );
            }
        }
        let all_disabled = self.always_disabled.borrow();
        let disabled_groups = if all_disabled.is_empty() {
            Vec::new()
        } else {
            groups(&all_disabled)
        };
        for disabled in disabled_groups {
            add(
                &disabled[0],
                path_field(&self.env_path, "enableIf"),
                format!(
                    "Environment '{}' has activation ALWAYS, so it cannot be disabled, but its \
                     enableIf is false for {} (Template Schemas §4 item 4).",
                    self.name,
                    steps_phrase(&disabled)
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
            s.step,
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

/// Report, at `step_path`, the parameters without a `default` that the Step
/// named `step` does not supply (constraint 7): one error for the Environments `why`
/// names, with the list
/// capped as template validation caps it
/// ([`tv::missing_parameters_message`]). `missing` holds each
/// Environment's label with its missing names; `why` says which
/// Environments apply to the Step, and cites the rule. No group gets the
/// disabled-entry note: a disabled entry for an Environment with
/// parameters that applies to the Step is one for an `ALWAYS` one, which
/// stops the Step at step 4.
pub(crate) fn report_missing_parameters(
    step_path: &[PathElement],
    step: &str,
    missing: &[(String, Vec<&str>)],
    why: &str,
    errors: &mut ValidationErrors,
) {
    if missing.iter().all(|(_, names)| names.is_empty()) {
        return;
    }
    errors.add(
        step_path,
        tv::missing_parameters_message(step, missing, why, &HashSet::new()),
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
        // `resolve` returns only values that fit `bool`, but one that reads
        // a symbol that is not concrete resolves to an unresolved value.
        Ok(other) => {
            errors.add(
                &path_field(owner_path, "enableIf"),
                format!(
                    "internal error: resolved to {} rather than a bool.",
                    other.expr_type()
                ),
            );
            None
        }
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

impl Submission<'_> {
    /// The context Environment `c`'s values convert with, and the table
    /// its own `enableIf` resolves in before its `Env.*` symbols (§7.3.2):
    /// an attachment's own context and `Job.EnvNames` (only an attachment
    /// that lists `ENV_PARAMS`, and so `EXPR`, has an `enableIf`); the Job
    /// Template's context and TEMPLATE scope for a Job Environment.
    fn scope(&self, c: usize) -> (ResolvePolicy<'_>, &SymbolTable) {
        let policy = ResolvePolicy::new(&self.candidates[c].ctx);
        if c < self.attached.len() {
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
    let job: Vec<_> = sub.candidates[sub.attached.len()..]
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

/// What job creation has decided about one Step's Environments so far.
pub(crate) struct StepState<'a> {
    /// The Step's index.
    pub(crate) index: usize,
    pub(crate) template: &'a template::StepTemplate,
    /// `steps[i]`, with its document.
    pub(crate) path: Vec<PathElement>,
    /// The Step's full template scope (`Param.*` other than PATH,
    /// `RawParam.*`, `Job.Name`, `Job.EnvNames`, `Step.Name`, and the
    /// Step's `let` bindings), the scope of an entry's format strings and
    /// `enableIf` and of a Step Environment's `enableIf` (§7.3.2). They
    /// resolve in it with POSIX paths: they are TEMPLATE-scope fields, not
    /// host context (Expression Language §1.2.1, §7.6).
    pub(crate) symtab: SymbolTable,
    /// The Step's `environment:` entries, in `dependencies` order, without
    /// a duplicate (step 2).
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
    /// With `CONTROL_FLOW`: a step `let` binding that an `environment:`
    /// entry reads failed (filed under step 2), so its entries are not
    /// evaluated, and the Step is taken as having none.
    pub(crate) entries_failed: bool,
}

/// A Step's values for an Environment superseded for it, with which its
/// `hostRequirements` are resolved for the Step
/// ([`StepState::superseded_values`]).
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
    applies: bool,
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

impl<'a> StepState<'a> {
    /// Step `index` of `sub`, in [`JobTemplate::step_templates`](template::JobTemplate::step_templates)
    /// order, at `path` (starting with its document), whose template scope
    /// is `symtab`, before any §7.4.1 step.
    pub(crate) fn new(
        sub: &Submission<'_>,
        index: usize,
        template: &'a template::StepTemplate,
        path: Vec<PathElement>,
        symtab: SymbolTable,
        discarded_host_requirements: Vec<DiscardedHostRequirement>,
    ) -> Self {
        Self {
            index,
            template,
            path,
            symtab,
            entries: Vec::new(),
            envs: (0..sub.candidates.len())
                .map(|_| EnvState::default())
                .collect(),
            step_environments_enabled: vec![
                Some(true);
                template.step_environments.iter().flatten().count()
            ],
            not_found: Vec::new(),
            discarded_host_requirements,
            stopped: false,
            entries_failed: false,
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
            step: &self.template.name,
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
    state: &mut StepState<'_>,
    staged: &mut StagedErrors,
) {
    if state.entries_failed {
        return;
    }
    let policy = ResolvePolicy::new(sub.ctx);
    let deps_path = path_field(&state.path, "dependencies");
    let mut seen = HashSet::new();
    let st = state.template;
    for (j, dep) in st.dependencies.iter().flatten().enumerate() {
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
            Some(known) => known.enable_ifs.entry(state.index, j),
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
    envs: &Environments<'_>,
    state: &mut StepState<'_>,
    staged: &mut StagedErrors,
    warnings: &mut Vec<SubmissionWarning>,
) {
    let set = &envs.attached;
    for e in &mut state.entries {
        e.target = set.resolve(e.name);
        if e.enabled != Some(true) {
            continue;
        }
        let required = e.dep.is_required();
        set.report_entry(
            &e.target,
            e.name,
            required,
            path_field(&e.path, "environment"),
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
    envs: &Environments<'_>,
    state: &mut StepState<'_>,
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
                            always_entry_disabled_message(&state.template.name, &de.label),
                        );
                    }
                }
            }
        }
    }
    for (c, env) in state.envs.iter_mut().enumerate() {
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
    envs: &Environments<'a>,
    state: &mut StepState<'a>,
    staged: &mut StagedErrors,
) {
    let none = BTreeMap::new();
    let st = state.template;
    let step_env_names: HashSet<&str> = st
        .step_environments
        .iter()
        .flatten()
        .map(|e| e.name.as_str())
        .collect();
    let attached = envs.attached.declaring.len();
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
        {
            continue;
        }
        // With CONTROL_FLOW, an ambiguous attachment that no Step can
        // supply is a constraint 7 error of each Step it applies to, made in
        // that Step's Environment selection (RFC 0011 `<Environment>` item
        // 3).
        if let Some(message) = envs.attached.ambiguous_required(c) {
            staged
                .at(Stage::Step5, state.index, c)
                .add(&state.path, message.to_string());
        }
        if state.values_unknown(c) {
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
            envs.attached.report_or_collect_missing_parameters(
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
    for ((list, first), why) in missing
        .into_iter()
        .zip([EVERY_ATTACHED_ENVIRONMENT, EVERY_JOB_ENVIRONMENT])
    {
        report_missing_parameters(
            &state.path,
            &state.template.name,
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
/// certain (§4, after item 10); otherwise it is `NotKnown`.
pub(crate) fn step6_enable_ifs_and_groups<'a>(
    sub: &Submission<'_>,
    envs: &Environments<'a>,
    state: &mut StepState<'a>,
    staged: &mut StagedErrors,
) {
    let st = state.template;
    let policy = ResolvePolicy::new(sub.ctx);
    for (j, env) in st.step_environments.iter().flatten().enumerate() {
        state.step_environments_enabled[j] = match &sub.known {
            Some(known) => known.enable_ifs.step_environment(state.index, j),
            // With CONTROL_FLOW a Step Environment's `enableIf` may read
            // `Steps.*`, so it is decided in the Step's remaining group (RFC
            // 0011 `<Environment>` item 4), not here.
            None if sub.control_flow => None,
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
        let de = envs.get(c);
        let certain = match state.envs[c].status {
            Some(EnvironmentStatus::Entered) => true,
            Some(EnvironmentStatus::NotKnown) => false,
            _ => continue,
        };
        let group = de.env.effective_exclusive_group();
        if let Some(&(first, first_certain, true)) = group.and_then(|g| groups.get(g)) {
            let env = &mut state.envs[c];
            if certain {
                env.status = Some(EnvironmentStatus::Superseded);
                env.superseded_by = first_certain.then_some(first);
                // §4 item 7: its own `enableIf` is still evaluated for the
                // Step, so that an error in it is reported.
                if let (None, Some(pending)) = (&sub.known, &env.pending) {
                    let (policy, base) = sub.scope(c);
                    env.resolves_superseded_requirements =
                        de.superseded_requirements_resolved(pending, &st.name, base, policy);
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
                Some(de.decide_enable_if(pending, &st.name, base, policy) != EnableIf::Disabled)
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
        envs: &Environments<'_>,
        state: &StepState<'_>,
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
    sub: &Submission<'_>,
    envs: &Environments<'a>,
    state: &mut StepState<'a>,
    staged: &mut StagedErrors,
) {
    let name = &state.template.name;
    for (c, env) in state.envs.iter_mut().enumerate() {
        if env.status != Some(EnvironmentStatus::Entered) {
            continue;
        }
        if let Some(pending) = env.pending.take() {
            env.values = envs.get(c).commit_values(
                pending,
                name,
                sub.control_flow,
                staged.at(Stage::Step7, state.index, c),
            );
        }
    }
}

/// The errors about no single Step: each failed `enableIf` of an
/// Environment, reported once for all the Steps it was resolved for and
/// filed under the first (§7.4.1 step 6); at job creation, the errors of
/// each Environment `enableIf` that no Step evaluated, evaluated once for
/// the Job ([`DeclaringEnvironment::evaluate_enable_if_for_job`]); and each
/// unreachable attachment
/// with parameters no Step can supply, where it applies to some Step that
/// is not stopped (§3.2 constraint 7), filed after the Steps' errors of
/// step 5.
///
/// With `CONTROL_FLOW`, a failed `enableIf` is reported once for each Step,
/// as part of that Step's Environment selection (RFC 0011 `<Environment>`
/// item 3). A stopped Step may never run, but an attachment named like a
/// Job Environment is rejected whatever any Step's `enableIf`, so it still
/// counts as a Step every `ALWAYS` and `BY_DEFAULT` attachment applies to;
/// an ambiguous attachment's error is each Step's own instead
/// ([`Attachments::ambiguous_required`]).
pub(crate) fn report_shared_errors(
    sub: &Submission<'_>,
    envs: &Environments<'_>,
    states: &[StepState<'_>],
    staged: &mut StagedErrors,
) {
    let mut step_index: HashMap<&str, usize> = HashMap::new();
    for state in states {
        step_index
            .entry(state.template.name.as_str())
            .or_insert(state.index);
    }
    let first_step = |name: &str| step_index.get(name).copied().unwrap_or(NO_SINGLE_INDEX);
    for c in 0..envs.len() {
        // §4 item 6: at job creation, an `enableIf` that no Step evaluated
        // is evaluated once for the Job, after every Step's; so is a
        // duplicate-named Job Environment's (a template-validation error),
        // which no Step reaches, as its `hostRequirements` are (step 8).
        // With CONTROL_FLOW, job creation makes this evaluation once it
        // knows which Steps' selections it applies
        // ([`evaluate_enable_ifs_for_job_with_control_flow`]).
        if sub.known.is_none() && !sub.control_flow {
            let (policy, base) = sub.scope(c);
            envs.get(c).evaluate_enable_if_for_job(
                base,
                policy,
                staged.at(Stage::Step6, NO_SINGLE_INDEX, c),
            );
        }
        envs.get(c)
            .report_enable_if_errors(sub.control_flow, |first, path, message| {
                staged
                    .at(Stage::Step6, first_step(first), c)
                    .add(&path, message);
            });
    }
    let applies: Vec<bool> = (0..envs.attached.declaring.len())
        .map(|doc| {
            states.iter().any(|s| {
                if s.stopped {
                    sub.control_flow
                        && envs.attached.declaring[doc].activation
                            != template::EnvironmentActivation::OnRequest
                } else {
                    s.envs[doc].applies
                }
            })
        })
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

/// §4 item 6: at job creation, the Step Environments' `enableIf`s of
/// `state`, a Step that is [`stopped`](StepState::stopped), so that step 6
/// evaluates none of them, evaluated once for the Job: in the Step's
/// template scope with `Step.Name` concrete and every `let` binding as
/// `unresolved[T]` of the type of its value. An error is reported only
/// where it holds whatever those values are, filed after every Step's
/// errors of step 6 and the Environments evaluated for the Job, by Step and
/// then entry, and the result is discarded.
pub(crate) fn evaluate_step_environment_enable_ifs_for_job(
    sub: &Submission<'_>,
    envs: &Environments<'_>,
    state: &StepState<'_>,
    staged: &mut StagedErrors,
) {
    if sub.known.is_some() {
        return;
    }
    evaluate_step_environment_enable_ifs_once_for_job(
        sub,
        envs,
        state.template,
        state.index,
        &state.path,
        || lets_unresolved(state.symtab.clone(), state.template),
        STEP_ENABLE_IF_FOR_THE_JOB_NOTE,
        staged,
    );
}

/// The Step Environments' `enableIf`s of the Step `step` at `step_path`,
/// each an expression, evaluated once for the Job in the scope `scope`
/// gives, which is built only if there is one: an error is reported, with
/// `note`, only where it holds whatever the unresolved values in that
/// scope are, filed after every Step's errors of step 6 and the
/// Environments evaluated for the Job, by the Step's index `step_index`
/// and then entry, and the result is discarded.
/// [`evaluate_step_environment_enable_ifs_for_job`] and, with `CONTROL_FLOW`,
/// [`evaluate_enable_ifs_for_job_with_control_flow`] make this evaluation.
#[allow(clippy::too_many_arguments)]
fn evaluate_step_environment_enable_ifs_once_for_job(
    sub: &Submission<'_>,
    envs: &Environments<'_>,
    step: &template::StepTemplate,
    step_index: usize,
    step_path: &[PathElement],
    scope: impl FnOnce() -> SymbolTable,
    note: &str,
    staged: &mut StagedErrors,
) {
    let mut scope = Some(scope);
    let mut symtab: Option<SymbolTable> = None;
    let ev = ExprFieldEval::for_template_scope(sub.ctx);
    for (j, env) in step.step_environments.iter().flatten().enumerate() {
        let Some(field @ ExprField::Expression(_)) = env.enable_if.as_ref() else {
            continue;
        };
        // `scope` is taken only here, the first time.
        let symtab = symtab.get_or_insert_with(|| scope.take().map(|f| f()).unwrap_or_default());
        if let Err(msg) = expr_field::resolve_partially(field, &ExprType::BOOL, symtab, &ev) {
            let path = path_index(&path_field(step_path, "stepEnvironments"), j);
            // One position per Step, after the Environments', so two
            // Steps' errors follow the template's order.
            staged
                .at(
                    Stage::Step6,
                    NO_SINGLE_INDEX,
                    envs.len().saturating_add(step_index),
                )
                .add(&path_field(&path, "enableIf"), with_note(&msg, note));
        }
    }
}

/// One Step, top-level or of a loop's body, as the evaluation once for the
/// Job with `CONTROL_FLOW` sees it ([`evaluate_enable_ifs_for_job_with_control_flow`]).
pub(crate) struct ForJobStep<'a> {
    /// The Step as written.
    pub(crate) template: &'a template::StepTemplate,
    /// Its index among the Job's Steps, top-level and of loops' bodies, in
    /// template order ([`StepState::index`]).
    pub(crate) index: usize,
    /// Where it is in the Job Template.
    pub(crate) location: steps_scope::StepLocation,
    /// Its path, starting with its document.
    pub(crate) path: &'a [PathElement],
    /// Whether job creation applies its Environment selection.
    pub(crate) applied: bool,
    /// Whether job creation evaluates its group of `stepEnvironments` and
    /// `script` fields.
    pub(crate) remaining_evaluated: bool,
}

/// With `CONTROL_FLOW` (Template Schemas §4 `CONTROL_FLOW` rule 3, RFC 0011
/// `<Environment>` item 3): ENV_PARAMS's evaluation once for the Job of an
/// Environment's `enableIf` (§4 item 6), made at job creation after the
/// Environment selections and groups that job creation makes, whatever any
/// Step's `enableIf`. It is made for each Job Environment and attached
/// Environment whose `enableIf` no Step whose selection job creation
/// applies evaluated ([`DeclaringEnvironment::evaluate_enable_if_for_job_unless`]),
/// and for the Step Environments of each Step whose group of
/// `stepEnvironments` and `script` fields job creation does not evaluate,
/// which includes every Step of a loop's body. A Step Environment's
/// `enableIf` is evaluated in its Step's template scope, with `Step.Name`
/// concrete, every `let` binding as `unresolved[T]` of the type of its
/// value, and every `Steps.*`, `Loop.*` and `RawLoop.*` value the Step may
/// read as `unresolved[T]` of its type. Each evaluation decides nothing for
/// any Step: a Step whose selection or group comes later evaluates these
/// fields with its own values.
pub(crate) fn evaluate_enable_ifs_for_job_with_control_flow(
    sub: &Submission<'_>,
    envs: &Environments<'_>,
    steps: &[ForJobStep<'_>],
    staged: &mut StagedErrors,
) {
    let applied: HashSet<&str> = steps
        .iter()
        .filter(|s| s.applied)
        .map(|s| s.template.name.as_str())
        .collect();
    for c in 0..envs.len() {
        let (policy, base) = sub.scope(c);
        envs.get(c).evaluate_enable_if_for_job_unless(
            |name| applied.contains(name),
            base,
            policy,
            CONTROL_FLOW_ENABLE_IF_FOR_THE_JOB_NOTE,
            staged.at(Stage::Step6, NO_SINGLE_INDEX, c),
        );
    }
    for step in steps.iter().filter(|s| !s.remaining_evaluated) {
        evaluate_step_environment_enable_ifs_once_for_job(
            sub,
            envs,
            step.template,
            step.index,
            step.path,
            || control_flow_step_scope(sub, step),
            CONTROL_FLOW_STEP_ENABLE_IF_FOR_THE_JOB_NOTE,
            staged,
        );
    }
}

/// The scope of `step`'s Step Environments' `enableIf` in the evaluation
/// once for the Job with `CONTROL_FLOW`: the Job's template scope,
/// `Step.Name`, the `Steps.*`, `Loop.*` and `RawLoop.*` values the Step may
/// read as `unresolved[T]` of their types, and the Step's `let` bindings,
/// evaluated there and then made `unresolved[T]` of the types of their
/// values. A binding's error is not reported here: the binding is
/// `unresolved[any]`, and the error is reported only where a group of the
/// Step evaluates the binding, which for a skipped Step is never.
fn control_flow_step_scope(sub: &Submission<'_>, step: &ForJobStep<'_>) -> SymbolTable {
    let mut symtab = sub.symtab.clone();
    // The Job's template scope has no `Step` root, so `set` cannot fail.
    let _ = symtab.set("Step.Name", ExprValue::String(step.template.name.clone()));
    // Seeding fails only on a symbol-table collision, which template
    // validation rejects.
    let _ = steps_scope::add_control_flow_scope(
        &mut symtab,
        sub.job_template,
        steps_scope::StepsReader::Step(step.location),
        steps_scope::StepsFieldScope::Template,
    );
    if let Some(bindings) = &step.template.let_bindings {
        let mut scratch = ValidationErrors::default();
        tvfs::check_carried_forward_let_bindings_where(
            bindings,
            &[],
            &mut symtab,
            sub.ctx,
            openjd_expr::HostContext::None,
            &mut scratch,
            |_| true,
        );
    }
    lets_unresolved(symtab, step.template)
}

/// `symtab` with each of `step`'s `let` bindings that it holds as
/// `unresolved[T]` of the type of its value.
fn lets_unresolved(mut symtab: SymbolTable, step: &template::StepTemplate) -> SymbolTable {
    for name in step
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `bool` expression field that reads a value that is not concrete
    /// resolves to an unresolved value, which is reported, not taken as a
    /// decision. Job creation never passes one (a failing `let` an entry
    /// reads fails the Step's selection first), so this guards the arm.
    #[test]
    fn an_unresolved_enable_if_is_reported() {
        let ctx = ValidationContext::new(crate::types::SpecificationRevision::V2023_09);
        let mut symtab = SymbolTable::new();
        symtab
            .set("x", ExprValue::unresolved(ExprType::BOOL))
            .unwrap();
        let field = ExprField::Expression("x".to_string());
        let mut errors = ValidationErrors::default();
        let path = vec![PathElement::Field("e".to_string())];
        let decision = resolve_enable_if(
            Some(&field),
            &symtab,
            ResolvePolicy::new(&ctx),
            &path,
            &mut errors,
        );
        assert_eq!(decision, None);
        assert_eq!(
            errors.into_result("M").unwrap_err().to_string(),
            "Model validation error: 1 validation error for M\ne -> enableIf:\n\tinternal \
             error: resolved to unresolved[bool] rather than a bool."
        );
    }
}
