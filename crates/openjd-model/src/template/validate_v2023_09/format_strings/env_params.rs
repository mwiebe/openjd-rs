// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

use std::collections::HashSet;

use openjd_expr::eval::ParsedExpression;
use openjd_expr::symbol_table::SymbolTable;
use openjd_expr::types::ExprType;
use openjd_expr::FormatString;

use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::expr_field;
use crate::template::*;
use crate::types::{ModelExtension, ValidationContext};

use super::super::steps_scope::{StepLocation, StepsReader};
use super::eval::{add_fs_validation_error, FsEval};
use super::host_requirements::{validate_host_requirements_fs, HostRequirementsRules};
use super::lets::evaluate_let_binding;
use super::scope::FsCtx;
use super::IndexedJobEnvironments;

/// What each `enableIf` of a Job Template is known to be at template
/// validation (Template Schemas §7.6 rule 5, §3.2.2 item 5): `Some(true)`
/// or `Some(false)` when it is absent (`true`), a boolean scalar, or an
/// expression that evaluates to one with every Job Parameter, `Job.*`,
/// `Step.Name`, and `Env.Param.*` value as `unresolved[T]` of its type
/// ([`expr_field::known_bool`]); `None` when it is not known. Every check
/// before job creation that depends on whether an entry is enabled or an
/// Environment is disabled reads these, so they all agree.
#[derive(Debug, Default)]
pub(crate) struct KnownEnableIfs {
    /// Per `jobEnvironments` entry, in order.
    job_environments: Vec<Option<bool>>,
    /// Per Step, per `dependencies` entry: the entry's `enableIf`,
    /// `Some(true)` for one that is absent or not an `environment:`
    /// entry.
    entries: Vec<Vec<Option<bool>>>,
    /// Per Step, per `stepEnvironments` entry.
    step_environments: Vec<Vec<Option<bool>>>,
    /// Per Step: whether it is known to be enabled (`CONTROL_FLOW`, RFC
    /// 0011 `<Environment>` item 3, "Known to be enabled"): its `enableIf`
    /// is absent or known to be `true` by §7.6 rule 5, with `Steps.*`,
    /// `Loop.*`, and `RawLoop.*` not yet known, and for a body Step its
    /// loop's `enableIf` is too and the loop has no `while` or one known to
    /// be `true`. `true` for every Step without `CONTROL_FLOW`.
    steps_known_enabled: Vec<bool>,
}

impl KnownEnableIfs {
    /// Whether Step `i` (its index in [`JobTemplate::step_templates`]) is
    /// known to be enabled before Job creation. The checks of RFC 0010
    /// whose outcome depends on whether a Step runs or on which
    /// Environments its Sessions enter are made before Job creation only
    /// for such a Step (RFC 0011 `<Environment>` item 3).
    pub(crate) fn step_known_enabled(&self, i: usize) -> bool {
        self.steps_known_enabled.get(i).copied().unwrap_or(true)
    }

    /// The `enableIf` of `jobEnvironments[k]`.
    pub(crate) fn job_environment(&self, k: usize) -> Option<bool> {
        self.job_environments.get(k).copied().unwrap_or(Some(true))
    }

    /// The `enableIf` of Step `i`'s `dependencies[j]` (`i` is its index in
    /// [`JobTemplate::step_templates`]).
    pub(crate) fn entry(&self, i: usize, j: usize) -> Option<bool> {
        self.entries
            .get(i)
            .and_then(|e| e.get(j))
            .copied()
            .unwrap_or(Some(true))
    }

    /// The `enableIf` of Step `i`'s `stepEnvironments[j]`.
    pub(crate) fn step_environment(&self, i: usize, j: usize) -> Option<bool> {
        self.step_environments
            .get(i)
            .and_then(|e| e.get(j))
            .copied()
            .unwrap_or(Some(true))
    }

    /// What Step `i`'s first well-formed `environment:` entry naming
    /// `name` is known to be (§3.2 constraint 3 forbids a second; template
    /// validation does not check it).
    pub(crate) fn entry_in_step(&self, i: usize, step: &StepTemplate, name: &str) -> KnownEntry {
        let found = step
            .dependencies
            .iter()
            .flatten()
            .position(|d| d.environment() == Some(name));
        match found {
            None => KnownEntry::Absent,
            Some(j) => KnownEntry::from_known_enable_if(self.entry(i, j)),
        }
    }
}

/// `step`'s template scope as template validation builds it (pass 8,
/// §7.3.2), under `ctx`'s profile and caller budgets, with every Job
/// Parameter, `Job.*` and `Step.Name` value as `unresolved[T]` of its type
/// and each `let` binding evaluated there, so bound to a value whose type
/// is the binding's static type; `None` when a binding failed there (for
/// example under a caller budget lower than the one the template was
/// validated with), so its static type is not known. Job creation reads a
/// stopped Step's binding types from it to evaluate its Step Environments'
/// `enableIf`s once for the Job (§4 item 6: the bindings are
/// `unresolved[T]` of their types).
pub(crate) fn step_template_scope(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    step: &crate::template::StepTemplate,
) -> Option<openjd_expr::SymbolTable> {
    let f = FsCtx::new(ctx, jt.parameter_definitions.as_deref());
    let mut errors = ValidationErrors::default();
    let scope = f.step_let_scope(step, &[], &mut errors);
    errors.is_empty().then_some(scope.symtab)
}

/// [`KnownEnableIfs`] for `jt`, in each `enableIf`'s template-validation
/// scope (§7.3.2): a `jobEnvironments` entry's, the `hostRequirements` scope; an
/// entry's and a Step Environment's, the Step's template scope with its
/// `let` bindings evaluated (a failed binding is `unresolved`).
/// `Job.EnvNames` is `env_names` when it is given, the combined Job's for
/// `check_environment_templates`, else `unresolved`.
pub(crate) fn known_enable_ifs(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    env_names: Option<&openjd_expr::ExprValue>,
) -> KnownEnableIfs {
    let f = FsCtx {
        env_names: env_names.cloned(),
        ..FsCtx::new(ctx, jt.parameter_definitions.as_deref())
    };
    let job_environments = jt
        .job_environments
        .iter()
        .flatten()
        .map(|env| match &env.enable_if {
            None => Some(true),
            Some(field) => {
                expr_field::known_bool(Some(field), &f.env_host_requirements_scope(env), &f.field)
            }
        })
        .collect();
    let control_flow = ctx.profile.has_extension(ModelExtension::ControlFlow);
    let f = FsCtx {
        cf: control_flow.then_some(jt),
        ..f
    };
    let mut entries = Vec::new();
    let mut step_environments = Vec::new();
    let mut steps_known_enabled = Vec::new();
    for st in jt.step_templates() {
        let step = st.step;
        let has_expression = step
            .dependencies
            .iter()
            .flatten()
            .any(|d| matches!(d.enable_if, Some(ExprField::Expression(_))))
            || step
                .step_environments
                .iter()
                .flatten()
                .any(|e| matches!(e.enable_if, Some(ExprField::Expression(_))))
            || matches!(step.enable_if, Some(ExprField::Expression(_)))
            || st.step_loop.is_some_and(|l| {
                matches!(l.enable_if, Some(ExprField::Expression(_)))
                    || matches!(
                        l.loop_definition.while_condition,
                        Some(ExprField::Expression(_))
                    )
            });
        // The Step's template scope, built only when an expression needs
        // it. Pass 8 reports its `let` errors. With CONTROL_FLOW, the
        // `Steps.*`, `Loop.*`, and `RawLoop.*` symbols its fields may read
        // are not yet known, so they are `unresolved` of their types (§7.6
        // rule 5).
        let reader = StepsReader::Step(StepLocation::of(&st));
        let symtab = if has_expression {
            f.step_let_scope_for(step, reader, &[], &mut ValidationErrors::default())
                .symtab
        } else {
            SymbolTable::new()
        };
        let known = |field: Option<&ExprField>| expr_field::known_bool(field, &symtab, &f.field);
        entries.push(
            step.dependencies
                .iter()
                .flatten()
                .map(|d| {
                    if d.environment().is_some() {
                        known(d.enable_if.as_ref())
                    } else {
                        Some(true)
                    }
                })
                .collect(),
        );
        step_environments.push(
            step.step_environments
                .iter()
                .flatten()
                .map(|e| known(e.enable_if.as_ref()))
                .collect(),
        );
        // RFC 0011 `<Environment>` item 3: a Step's own `enableIf` (which
        // reads no `let`), and a body Step's loop's `enableIf` and
        // `while`, read in the same scope with `Loop.*` not yet known.
        steps_known_enabled.push(
            !control_flow
                || (known(step.enable_if.as_ref()) == Some(true)
                    && st.step_loop.is_none_or(|l| {
                        known(l.enable_if.as_ref()) == Some(true)
                            && known(l.loop_definition.while_condition.as_ref()) == Some(true)
                    })),
        );
    }
    KnownEnableIfs {
        job_environments,
        entries,
        step_environments,
        steps_known_enabled,
    }
}

/// What an Environment Template's own `enableIf` is known to be at
/// template validation, in its `hostRequirements` scope (§7.3.2, §7.6
/// rule 5); `Some(true)` when it is absent. `Job.EnvNames` is `env_names`
/// when it is given, as for [`known_enable_ifs`].
pub(crate) fn known_environment_template_enable_if(
    et: &crate::template::EnvironmentTemplate,
    ctx: &ValidationContext,
    env_names: Option<&openjd_expr::ExprValue>,
) -> Option<bool> {
    let env = &et.environment;
    let Some(field) = &env.enable_if else {
        return Some(true);
    };
    let f = FsCtx {
        env_names: env_names.cloned(),
        ..FsCtx::new(ctx, et.parameter_definitions.as_deref())
    };
    expr_field::known_bool(Some(field), &f.env_host_requirements_scope(env), &f.field)
}

/// Pass-8 check of one format-string Environment parameter value against
/// `symtab`: the default scope for a `default`, the entry-value scope for
/// an `environment:` entry value. `param_type` is the parameter's type,
/// whose expression type a single `{{ }}` expression resolves with (§3.2,
/// §4.5 item 1), or `None` when the parameter is not known here.
///
/// An error of a value whose type is known, which job creation can report
/// too, is worded as job creation words it
/// (`create_job::env_params::resolve_format_string`): `could not be
/// resolved as a value of type T: ` and the evaluation error, in place of
/// pass 8's `Failed to parse interpolation expression at [s, e]. `, so one
/// failing value reads the same at both stages. A name that resolves
/// nowhere keeps pass 8's wording: a template with one is rejected here, so
/// job creation never reports it.
///
/// `full` says whether job creation certainly evaluates the value and
/// reports its failures. Where it may not (`false`), an error is reported
/// only when it holds whatever the values not yet known are (§7.6 rule 6):
/// the value is checked as the Expression Language checks a part of an
/// expression that a run may skip, reporting only a name that resolves
/// nowhere and an exceeded budget
/// ([`openjd_expr::ExpressionError::is_independent_of_values`]).
/// The other failures are not reported here (Template Schemas §7.4.2, as
/// the RFC 0011 change to the specification proposes it); job creation
/// reports them where it evaluates the value.
fn validate_env_param_value_fs(
    fs: &FormatString,
    param_type: Option<crate::types::JobParameterType>,
    full: bool,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if fs.is_literal() {
        return;
    }
    let target = param_type.map(|t| t.expr_type());
    if let Err(e) = fs.validate_expressions(symtab, &ev.options(target.as_ref())) {
        let reported = full
            || e.expression_error
                .as_deref()
                .is_none_or(openjd_expr::ExpressionError::is_independent_of_values);
        if !reported {
            return;
        }
        let before = errors.len();
        add_fs_validation_error(&e, path, errors);
        let Some(param_type) = param_type else {
            return;
        };
        if e.expression_error
            .as_deref()
            .is_none_or(names_resolve_nowhere)
        {
            return;
        }
        let prefix = format!("{}{}, {}]. ", super::eval::FS_ERROR_PREFIX, e.start, e.end);
        for error in &mut errors.errors[before..] {
            if let Some(rest) = error.message.strip_prefix(&prefix) {
                error.message = format!(
                    "could not be resolved as a value of type {}: {rest}",
                    param_type.as_spec_str()
                );
            }
        }
    }
}

/// Whether `e` is, or contains, a name that resolves nowhere: an undefined
/// symbol, an unknown function, or a member no type has.
fn names_resolve_nowhere(e: &openjd_expr::ExpressionError) -> bool {
    use openjd_expr::ExpressionErrorKind as K;
    matches!(
        e.kind(),
        K::UndefinedVariable { .. } | K::UnknownFunction { .. } | K::UnknownMember { .. }
    ) || e.sub_errors().iter().any(names_resolve_nowhere)
}

/// Pass-8 checks of a Step's format-string `environment:` entry values
/// (`ENV_PARAMS`, §3.2) against `symtab`, the Step's template scope. A
/// value for a `jobEnvironments` entry's parameter has that parameter's type as
/// its target type; one for an external Environment, whose definitions are
/// known only when the Job is created, has none. A value is checked in full
/// where job creation
/// [certainly resolves](super::super::env_params::IndexedJobEnvironment::certainly_resolved) it,
/// and otherwise as one that job creation may not evaluate: for an
/// external Environment, for an entry whose `enableIf` is not known to be
/// `true`, and wherever the Environment may be disabled for the Step and
/// its own `enableIf` does not read the value.
///
/// With `CONTROL_FLOW`, an entry may not read `Steps.*`, `Loop.*`, or
/// `RawLoop.*`, directly or through a `let` binding (RFC 0011
/// `<Environment>` item 2), which `scope` reports, and for a Step not known
/// to be enabled, resolving a value is part of its Environment selection
/// (RFC 0011 `<Environment>` item 3, "Before Job creation"), so the value is
/// checked as one that job creation may not evaluate.
#[allow(clippy::too_many_arguments)]
pub(super) fn validate_env_entry_values(
    f: &FsCtx<'_>,
    job_envs: &IndexedJobEnvironments<'_>,
    step: &StepTemplate,
    step_index: usize,
    known: &KnownEnableIfs,
    scope: &EntryScope,
    step_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let symtab = &scope.symtab;
    let step_runs = known.step_known_enabled(step_index);
    let Some(deps) = &step.dependencies else {
        return;
    };
    let deps_path = path_field(step_path, "dependencies");
    for (j, dep) in deps.iter().enumerate() {
        let (Some(env_name), Some(params)) = (dep.environment(), &dep.parameters) else {
            continue;
        };
        let job_env = job_envs.get(env_name);
        let entry = KnownEntry::from_known_enable_if(known.entry(step_index, j));
        let resolved = job_env.map(|e| e.certainly_resolved(entry, Some(&params.0)));
        let params_path = path_field(&path_index(&deps_path, j), "parameters");
        for (key, value) in params.iter() {
            let EnvironmentParameterValue::FormatString(fs) = value else {
                continue;
            };
            let param_type = job_env
                .and_then(|e| e.defs.get(key.as_str()))
                .map(|d| d.job_param_type());
            let value_path = path_field(&params_path, key);
            let run_time = scope.run_time_references(fs.accessed_symbols().into_iter());
            if !run_time.is_empty() {
                for message in run_time {
                    errors.add(&value_path, message);
                }
                continue;
            }
            let full = step_runs && resolved.as_ref().is_some_and(|r| r(key));
            validate_env_param_value_fs(
                fs,
                param_type,
                full,
                symtab,
                &f.template,
                &value_path,
                errors,
            );
        }
    }
}

/// Pass-8 check of each `environment:` entry's `enableIf` (`ENV_PARAMS`,
/// §3.2 item 3.2 and constraint 9): an expression field of type
/// `bool` (§7.6), checked against `symtab`, the Step's template scope,
/// which is the scope of a `parameters` value. A scalar must be a boolean,
/// a `null` is an error, and an expression must parse and have a type that
/// fits `bool` (a `bool?` is accepted, its `null` being an error when the
/// Job is created). An `enableIf` on an entry that is not a well-formed
/// `environment:` entry is reported by pass 6 and not checked here.
pub(super) fn validate_enable_if(
    f: &FsCtx<'_>,
    step: &StepTemplate,
    scope: &EntryScope,
    step_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let deps_path = path_field(step_path, "dependencies");
    for (j, dep) in step.dependencies.iter().flatten().enumerate() {
        let (Some(_), Some(enable_if)) = (dep.environment(), &dep.enable_if) else {
            continue;
        };
        let path = path_field(&path_index(&deps_path, j), "enableIf");
        let run_time = scope.run_time_references(
            expr_field::accessed_symbols_with_profile(enable_if, &f.template.profile).into_iter(),
        );
        if !run_time.is_empty() {
            for message in run_time {
                errors.add(&path, message);
            }
            continue;
        }
        if let Err(msg) = expr_field::validate(enable_if, &ExprType::BOOL, &scope.symtab, &f.field)
        {
            errors.add(&path, msg);
        }
    }
}

/// The scope of a Step's `environment:` entries' values and `enableIf` at
/// template validation (§7.3.2): the Step's template scope (`RawParam.*`,
/// non-PATH `Param.*`, `Job.Name`, `Job.EnvNames`, `Step.Name`, and the
/// Step's `let` names). With `CONTROL_FLOW` an entry may not read
/// `Steps.*`, `Loop.*`, or `RawLoop.*`, directly or through a `let` binding
/// (RFC 0011 `<Environment>` item 2), so those symbols are not in it, and
/// neither are the bindings that read them, however indirectly
/// (`run_time_lets`).
pub(super) struct EntryScope {
    symtab: SymbolTable,
    run_time_lets: HashSet<String>,
}

impl EntryScope {
    /// The scope for `step`: `step_scope`, its template scope with its
    /// `let` bindings evaluated, without `CONTROL_FLOW`; with it, the
    /// Step's base scope with only the bindings that read no run-time
    /// symbol evaluated in.
    pub(super) fn of(f: &FsCtx<'_>, step: &StepTemplate, step_scope: &SymbolTable) -> Self {
        let mut run_time_lets = HashSet::new();
        if f.cf.is_none() || !f.expr {
            return Self {
                symtab: step_scope.clone(),
                run_time_lets,
            };
        }
        let mut symtab = f.step_base_scope();
        let mut scratch = ValidationErrors::default();
        for binding in step.let_bindings.iter().flatten() {
            let Some(eq_pos) = binding.find('=') else {
                continue;
            };
            let name = binding[..eq_pos].trim();
            let reads_run_time = ParsedExpression::new(binding[eq_pos + 1..].trim())
                .map(|p| {
                    // A binding read through a property (`p.name`) is read by
                    // its root name.
                    p.accessed_symbols().iter().any(|s| {
                        is_run_time_symbol(s)
                            || run_time_lets.contains(s.split('.').next().unwrap_or(s))
                    })
                })
                .unwrap_or(false);
            if reads_run_time {
                run_time_lets.insert(name.to_string());
                continue;
            }
            evaluate_let_binding(
                binding,
                eq_pos,
                &[],
                false,
                &mut symtab,
                &f.template,
                &mut scratch,
            );
        }
        Self {
            symtab,
            run_time_lets,
        }
    }

    /// The errors for the `symbols` an entry's field reads that it may not:
    /// a `Steps.*`, `Loop.*`, or `RawLoop.*` symbol, or a `let` binding that
    /// reads one, directly or through a property (`p.name` reads `p`). One per
    /// symbol or binding, in that order (symbols first, each sorted), as
    /// [`control_flow_ref_errors`](super::super::steps_scope::control_flow_ref_errors) orders its own.
    fn run_time_references(&self, symbols: impl Iterator<Item = String>) -> Vec<String> {
        let mut run_time = std::collections::BTreeSet::new();
        let mut lets = std::collections::BTreeSet::new();
        for sym in symbols {
            if is_run_time_symbol(&sym) {
                run_time.insert(sym);
            } else if let Some(binding) = self.run_time_let(&sym) {
                lets.insert(binding.to_string());
            }
        }
        let run_time = run_time.into_iter().map(|sym| {
            format!(
                "'{sym}': an environment entry may not read Steps.*, Loop.*, or RawLoop.* \
                 (RFC 0011 <Environment> item 2): which Environments a Step's Sessions \
                 enter, and its Environment parameter values, depend only on values known \
                 when the Job is created."
            )
        });
        let lets = lets.into_iter().map(|binding| {
            format!(
                "'{binding}' is a let binding that reads Steps.*, Loop.*, or RawLoop.*, which an \
                 environment entry may not read, directly or through a let binding (RFC 0011 \
                 <Environment> item 2)."
            )
        });
        run_time.chain(lets).collect()
    }

    /// The `let` binding that reads a run-time symbol which `sym` reads: the
    /// binding itself, or one whose property `sym` is.
    fn run_time_let<'s>(&self, sym: &'s str) -> Option<&'s str> {
        let root = sym.split('.').next().unwrap_or(sym);
        self.run_time_lets.contains(root).then_some(root)
    }
}

/// Whether `sym` is a `Steps.*`, `Loop.*`, or `RawLoop.*` symbol.
fn is_run_time_symbol(sym: &str) -> bool {
    ["Steps.", "Loop.", "RawLoop."]
        .iter()
        .any(|p| sym.starts_with(p))
}

/// Pass-8 check of an Environment's own `enableIf` (`ENV_PARAMS`, §4 item
/// 6): an expression field of type `bool` (§7.6), checked
/// against `symtab`, the scope §7.3.2 gives it. For a
/// `jobEnvironments` entry or an Environment Template's `environment` that
/// is its `hostRequirements` scope (§7.3.2); for a `stepEnvironments`
/// entry, the Step's template scope (`RawParam.*`, non-PATH `Param.*`,
/// `Job.Name`, `Job.EnvNames`, `Step.Name`, and the Step's `let`). The
/// caller checks it only in a document that lists `ENV_PARAMS`; pass 11
/// rejects it otherwise.
pub(super) fn validate_env_enable_if(
    f: &FsCtx<'_>,
    env: &Environment,
    symtab: &SymbolTable,
    env_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let Some(enable_if) = &env.enable_if else {
        return;
    };
    let path = path_field(env_path, "enableIf");
    // CONTROL_FLOW (RFC 0011 <Environment> item 1): a `Steps.*`,
    // `Loop.*`, or `RawLoop.*` reference this Environment may not read is
    // explained one by one, as for a format string.
    let steps_errors = f
        .template
        .steps_errors(&expr_field::accessed_symbols_with_profile(
            enable_if,
            &f.template.profile,
        ));
    if !steps_errors.is_empty() {
        for message in steps_errors {
            errors.add(&path, message);
        }
        return;
    }
    if let Err(msg) = expr_field::validate(enable_if, &ExprType::BOOL, symtab, &f.field) {
        errors.add(&path, msg);
    }
}

/// Pass-8 checks of the format-string `default`s of an Environment's
/// `envParameterDefinitions` (`ENV_PARAMS`, §4.5 item 1, §7.3.2). A `default` may
/// reference `RawParam.*` and the non-PATH `Param.*` of the same
/// document's top-level `parameterDefinitions`, and `Job.Name`, and nothing
/// else, so it is
/// checked against `default_symtab`, the template-scope table of the
/// document's own parameters with `Job.Name`
/// ([`FsCtx::env_default_scope`]), which the caller builds once per
/// document. A `default` is checked in full when `taken` says that some
/// Step is known to take it, and otherwise as a value that job creation
/// may not evaluate (§4.5 item 2; [`validate_env_param_value_fs`]).
pub(super) fn validate_env_param_defaults(
    env: &Environment,
    taken: &dyn Fn(&str) -> bool,
    default_symtab: &SymbolTable,
    ev: &FsEval<'_>,
    env_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let Some(defs) = &env.env_parameter_definitions else {
        return;
    };
    let defs_path = path_field(env_path, "envParameterDefinitions");
    for (k, def) in defs.iter().enumerate() {
        let Some(EnvironmentParameterValue::FormatString(fs)) = &def.default else {
            continue;
        };
        validate_env_param_value_fs(
            fs,
            Some(def.job_param_type()),
            taken(def.name()),
            default_symtab,
            ev,
            &path_field(&path_index(&defs_path, k), "default"),
            errors,
        );
    }
}

/// Whether Step `i` of `jt` is known to enter `jobEnvironments[k]` by the
/// bullets after Template Schemas §4 item 10 other than the
/// `exclusiveGroup` one: by its `activation` and the Step's entry for it,
/// with the Environment's own `enableIf` absent or known to be `true`, as the
/// paragraph after the bullets asks of an `ALWAYS` one too. The Step's own
/// `enableIf` does not count.
pub(crate) fn known_to_enter_before_groups(
    jt: &JobTemplate,
    known: &KnownEnableIfs,
    k: usize,
    i: usize,
    step: &StepTemplate,
) -> bool {
    let Some(env) = jt.job_environments.as_deref().and_then(|e| e.get(k)) else {
        return false;
    };
    known.job_environment(k) == Some(true)
        && env.certainly_entered(Some(true), known.entry_in_step(i, step, &env.name))
}

/// Whether a Step known to be enabled certainly enters `jobEnvironments[k]`
/// of `jt` (RFC 0011 `<Environment>` item 3, Template Schemas §4
/// `CONTROL_FLOW` rule 3), and, when `parameter` is given, takes that
/// parameter's `default`: none of its entries for the Environment gives a
/// value for it. Entered is [`Environment::certainly_entered`]: by the
/// bullets after §4 item 10 other than the `exclusiveGroup` one, as
/// [`known_to_enter_before_groups`] reads them, except that an `ALWAYS`
/// Environment counts whatever its own `enableIf` is known to be. Rule 3
/// counts it as known to be entered, as §7.4.2 case 4 does, since the
/// Step's values for it are resolved before that `enableIf` is evaluated
/// and a `false` result rejects the Job. A Job Environment with an `exclusiveGroup` is never
/// known to be entered here: an attached Environment, which comes first in
/// the Job's Environment order, may supersede it (§4, after item 10).
fn job_environment_taken(
    jt: &JobTemplate,
    known: &KnownEnableIfs,
    k: usize,
    parameter: Option<&str>,
) -> bool {
    let Some(env) = jt.job_environments.as_deref().and_then(|e| e.get(k)) else {
        return false;
    };
    if env.effective_exclusive_group().is_some() {
        return false;
    }
    jt.step_templates().enumerate().any(|(i, st)| {
        let deps = st.step.dependencies.as_deref().unwrap_or(&[]);
        let supplied = parameter.is_some_and(|name| {
            deps.iter().any(|d| {
                d.environment() == Some(env.name.as_str())
                    && d.parameters.as_ref().is_some_and(|p| p.get(name).is_some())
            })
        });
        known.step_known_enabled(i)
            && !supplied
            && env.certainly_entered(
                known.job_environment(k),
                known.entry_in_step(i, st.step, &env.name),
            )
    })
}

/// Whether Step `i` of `jt` may enter `jobEnvironments[k]`, by the bullets
/// after Template Schemas §4 item 10 and what the Job Template alone tells:
/// unless its Sessions are known not to, by [`Environment::may_be_entered`],
/// or, for one with an `exclusiveGroup`, because an earlier Job Environment
/// of its group is one the Step is known to enter by the other bullets
/// ([`known_to_enter_before_groups`]). The Step's own `enableIf` does not
/// count. An attachment of the group may also supersede it, which only a
/// validator given the Environment Templates knows
/// (`check_grouped_job_environments`). Job creation decides the same
/// supersession with concrete values in ENV_PARAMS's step 6
/// (`job::create_job::env_params`), whose statuses before the Job is created
/// [`crate::known_environment_statuses`] reports;
/// `template_validation_supersession_agrees_with_known_environment_statuses`
/// pins the two together where step 6 decides it.
pub(crate) fn step_may_enter_job_environment(
    jt: &JobTemplate,
    known: &KnownEnableIfs,
    k: usize,
    i: usize,
    step: &StepTemplate,
) -> bool {
    let envs = jt.job_environments.as_deref().unwrap_or(&[]);
    let Some(env) = envs.get(k) else {
        return false;
    };
    if !env.may_be_entered(
        known.job_environment(k),
        known.entry_in_step(i, step, &env.name),
    ) {
        return false;
    }
    !env.effective_exclusive_group().is_some_and(|g| {
        envs[..k].iter().enumerate().any(|(e, earlier)| {
            earlier.effective_exclusive_group() == Some(g)
                && known_to_enter_before_groups(jt, known, e, i, step)
        })
    })
}

/// Whether a Step that is not known to be enabled may enter
/// `jobEnvironments[k]` of `jt` ([`step_may_enter_job_environment`]; RFC
/// 0011 `<Environment>` item 3, Template Schemas §4 `CONTROL_FLOW` rule 3),
/// and, when `parameter` is given, may take that parameter's `default`: none
/// of its entries for the Environment both gives the parameter a value and
/// has an `enableIf` that is absent or known to be `true`. A body Step's
/// loop's `enableIf` and `while` do not count. This and
/// [`job_environment_taken`] decide which values of a Job Environment are
/// checked before Job creation only as values that Job creation may not
/// evaluate.
fn job_environment_may_be_taken(
    jt: &JobTemplate,
    known: &KnownEnableIfs,
    k: usize,
    parameter: Option<&str>,
) -> bool {
    let Some(env) = jt.job_environments.as_deref().and_then(|e| e.get(k)) else {
        return false;
    };
    jt.step_templates().enumerate().any(|(i, st)| {
        if known.step_known_enabled(i) || !step_may_enter_job_environment(jt, known, k, i, st.step)
        {
            return false;
        }
        let deps = st.step.dependencies.as_deref().unwrap_or(&[]);
        let supplied = parameter.is_some_and(|name| {
            deps.iter().enumerate().any(|(j, d)| {
                d.environment() == Some(env.name.as_str())
                    && known.entry(i, j) == Some(true)
                    && d.parameters.as_ref().is_some_and(|p| p.get(name).is_some())
            })
        });
        !supplied
    })
}

/// Whether the values of `jobEnvironments[k]` of `jt` that `parameter`
/// names (its `default` when given, else its `hostRequirements`) are, with
/// `CONTROL_FLOW`, checked before Job creation only as values that Job
/// creation may not evaluate: a Step that is not known to be enabled may
/// take or enter them ([`job_environment_may_be_taken`]) and no Step known
/// to be enabled is known to ([`job_environment_taken`]). Otherwise they
/// are checked as `ENV_PARAMS` checks them (Template Schemas §4
/// `CONTROL_FLOW` rule 3). Rule 3 also never defers a `default` that a Step
/// known to be enabled certainly uses for the Environment's own `enableIf`;
/// pass 8 applies that with
/// [`defaults_read_for_enable_if`](super::super::env_params::defaults_read_for_enable_if),
/// which needs the Environments' index.
pub(crate) fn job_environment_value_deferred(
    jt: &JobTemplate,
    known: &KnownEnableIfs,
    k: usize,
    parameter: Option<&str>,
) -> bool {
    job_environment_may_be_taken(jt, known, k, parameter)
        && !job_environment_taken(jt, known, k, parameter)
}

/// The full check of `jobEnvironments[k]`'s `hostRequirements` values,
/// which pass 8 leaves to Job creation for a Job Environment that a Step not
/// known to be enabled may enter ([`job_environment_value_deferred`]). A
/// validator given the Environment Templates (`check_environment_templates`)
/// makes it, with `CONTROL_FLOW`, for a grouped one that the attachments show
/// a Step known to be enabled enters, or that no Step not known to be
/// enabled may enter (RFC 0011 `<Environment>` item 3, "Before Job
/// creation"). `jt` has passed template validation, so only errors in the
/// values are new. Paths are relative to the Job Template.
pub(crate) fn check_job_environment_host_requirements(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    k: usize,
) -> ValidationErrors {
    let mut errors = ValidationErrors::default();
    let Some(env) = jt.job_environments.as_deref().and_then(|e| e.get(k)) else {
        return errors;
    };
    let f = FsCtx::new(ctx, jt.parameter_definitions.as_deref());
    let f = f.for_reader(StepsReader::None, None);
    let env_path = path_index(&path_field(&[], "jobEnvironments"), k);
    if let Some(hr) = &env.host_requirements {
        let hr_scope = f.env_host_requirements_scope(env);
        let hr_path = path_field(&env_path, "hostRequirements");
        validate_host_requirements_fs(
            &f,
            hr,
            &hr_scope,
            &hr_path,
            HostRequirementsRules {
                env_params: true,
                known_value_checks: true,
            },
            &mut errors,
        );
    }
    errors
}
