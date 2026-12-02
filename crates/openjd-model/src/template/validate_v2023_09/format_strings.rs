// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Pass 8: Format string validation.
//!
//! Validates all format string references resolve to defined variables by
//! building scope-appropriate symbol tables and evaluating expressions against
//! them. This works for both base spec (simple `{{Param.X}}` references) and
//! EXPR (full expressions) — the evaluator handles both.

use std::collections::HashSet;

use openjd_expr::eval::ParsedExpression;
use openjd_expr::function_library::FunctionLibrary;
use openjd_expr::path_mapping::PathFormat;
use openjd_expr::symbol_table::SymbolTable;
use openjd_expr::types::ExprType;
use openjd_expr::value::ExprValue;
use openjd_expr::FormatString;

use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::expr_field::{self, ExprFieldEval};
use crate::template::*;
use crate::types::{fixed_type, JobParameterType, ModelExtension, ValidationContext};

use super::env_params::IndexedJobEnvironments;
use super::helpers;
use super::null_discard::{check_null_discard, nullable_lets, NullableLets, WholeFieldNull};
use super::steps_scope::{
    add_control_flow_scope, add_job_output_steps_scope, control_flow_ref_errors, LoopField,
    StepLocation, StepsFieldScope, StepsReader, StepsRefContext,
};

/// Maximum length of a `let` binding's `<UserIdentifier>` (§3.6.1).
///
/// Flat, so not `EffectiveLimits::max_identifier_len`: that is the §7.1 cap, 64
/// without `FEATURE_BUNDLE_1`, and a 512-character name must be accepted with
/// EXPR alone.
const MAX_LET_IDENTIFIER_LEN: usize = 512;

/// Reported at a format string that uses more than a bare reference in a
/// template without `EXPR` (Template Schemas §7.3).
const COMPLEX_EXPRESSION_REQUIRES_EXPR: &str = "complex expressions require the EXPR extension.";

/// Reported at a STRING, PATH or FLOAT task parameter `range` written as
/// one format string in a template without `EXPR` (Template Schemas
/// §3.4.1; the form is Expression Language §1.3.12's).
const RANGE_EXPRESSION_REQUIRES_EXPR: &str =
    "A range expression (format string) requires the EXPR extension.";

/// Add `{prefix}Param.<name>` and `{prefix}RawParam.<name>` for each
/// definition in `defs`, as unresolved values of the types Template Schemas
/// §7.3.1 gives them: `Param` has the expression type of the parameter
/// type, and `RawParam` the same except `string` for PATH and
/// `list[string]` for LIST[PATH]. Without `host`, the `Param` of a PATH or
/// LIST[PATH] parameter is left out, since mapping a path needs a host
/// (the template scope, §7.3.2). A name that `defs` yields twice (an error
/// another pass reports) is set by each in turn.
///
/// `prefix` is `""` for Job Parameters and `"Env."` for an Environment's
/// own `envParameterDefinitions` (`ENV_PARAMS`, §4.5).
pub(crate) fn add_params<'d>(
    symtab: &mut SymbolTable,
    prefix: &str,
    defs: impl IntoIterator<Item = (&'d str, JobParameterType)>,
    host: bool,
) {
    for (name, pt) in defs {
        // A parameter name is an `<Identifier>`, so `set` cannot fail.
        if host || !matches!(pt, JobParameterType::Path | JobParameterType::ListPath) {
            let _ = symtab.set(
                &format!("{prefix}Param.{name}"),
                ExprValue::unresolved(pt.expr_type()),
            );
        }
        let _ = symtab.set(
            &format!("{prefix}RawParam.{name}"),
            ExprValue::unresolved(pt.raw_expr_type()),
        );
    }
}

/// The name and type of each Job Parameter definition, for [`add_params`].
fn job_param_names_and_types(
    params: Option<&[JobParameterDefinition]>,
) -> impl Iterator<Item = (&str, JobParameterType)> {
    params
        .into_iter()
        .flatten()
        .map(|p| (p.name(), p.job_param_type()))
}

/// The name and type of each of `env`'s `envParameterDefinitions`, for
/// [`add_params`]. A duplicated name (reported by pass 11) is typed by its
/// first definition, as the entry checks type it.
pub(crate) fn env_param_names_and_types(
    env: &Environment,
) -> impl Iterator<Item = (&str, JobParameterType)> {
    let mut seen = HashSet::new();
    env.env_parameter_definitions
        .iter()
        .flatten()
        .filter(move |d| seen.insert(d.name()))
        .map(|d| (d.name(), d.job_param_type()))
}

/// Add `Session.*` (§7.3.1), which only a Session on a host binds.
fn add_session_symbols(symtab: &mut SymbolTable) {
    for (name, t) in [
        ("Session.WorkingDirectory", ExprType::PATH),
        ("Session.HasPathMappingRules", ExprType::BOOL),
        ("Session.PathMappingRulesFile", ExprType::PATH),
    ] {
        symtab.set(name, ExprValue::unresolved(t)).expect("symtab");
    }
}

/// Add the `Job.*` symbols of the template and session scopes, for a
/// caller that has checked the `EXPR` extension: `Job.Name`, and with
/// `env_names_active` (`ENV_PARAMS`, which requires `EXPR`) `Job.EnvNames`,
/// whose value is known only when the Job is created (Template Schemas
/// §7.3.1, §7.4). Neither is in the scope of the Job Template's `name`, and
/// an Environment parameter `default` has `Job.Name` only
/// ([`FsCtx::env_default_scope`]).
fn add_job_symbols(symtab: &mut SymbolTable, env_names_active: bool) {
    symtab
        .set("Job.Name", ExprValue::unresolved(ExprType::STRING))
        .expect("symtab");
    if env_names_active {
        symtab
            .set(
                "Job.EnvNames",
                ExprValue::unresolved(fixed_type(ExprType::list(ExprType::STRING))),
            )
            .expect("symtab");
    }
}

/// Add `{prefix}File.<name>` (`Env.File.*` or `Task.File.*`) for each
/// embedded file of a script. A `filename` is a plain string, so a Session
/// allocates the files before it evaluates the script's `let` bindings,
/// and these are in their scope.
fn add_files(symtab: &mut SymbolTable, prefix: &str, files: Option<&[EmbeddedFile]>) {
    for f in files.into_iter().flatten() {
        symtab
            .set(
                &format!("{prefix}File.{}", f.name),
                ExprValue::unresolved(ExprType::PATH),
            )
            .expect("symtab");
    }
}

/// The names `bindings` bind, in order: the text before each `=`, trimmed.
fn let_name_strs(bindings: Option<&[String]>) -> impl Iterator<Item = &str> {
    bindings
        .into_iter()
        .flatten()
        .filter_map(|b| b.find('=').map(|eq| b[..eq].trim()))
}

/// The names `bindings` bind, as a set.
fn let_names(bindings: Option<&[String]>) -> HashSet<String> {
    let_name_strs(bindings).map(str::to_string).collect()
}

/// Copy the values of `step`'s `let` bindings from `step_scope`, its
/// template scope, into `symtab`. They are copied last: a binding named like
/// a scope root (`Session`, an error pass 8 reports) collides with it and is
/// dropped, and a dotted name (an error too) sets the symbol it names. A
/// binding with an empty name or no expression, which pass 8 reports and
/// does not evaluate, has no value and is not copied. `symtab` is a host
/// scope, so a value whose type contains `path` is then made unresolved
/// ([`unresolve_template_paths`]).
fn copy_step_lets(symtab: &mut SymbolTable, step: &StepTemplate, step_scope: &SymbolTable) {
    if step.let_bindings.is_none() {
        return;
    }
    for binding in step.let_bindings.iter().flatten() {
        let Some(eq) = binding.find('=') else {
            continue;
        };
        let name = binding[..eq].trim();
        if name.is_empty() || binding[eq + 1..].trim().is_empty() {
            continue;
        }
        if let Some(value) = step_scope.get_value(name) {
            let _ = symtab.set(name, value.clone());
        }
    }
    unresolve_template_paths(symtab);
}

/// A step's template-scope symtab with its step-level `let` bindings
/// evaluated in, built by [`FsCtx::step_let_scope_for`] (or from [`RetainedBindings`])
/// and shared by the sites of one step when evaluating them reported
/// nothing.
struct StepLetScope {
    symtab: SymbolTable,
    names: HashSet<String>,
}

/// Most bytes [`RetainedBindings`] may hold across all steps at once. This
/// is the extra peak memory sharing with host requirements costs; real
/// templates keep a few kilobytes.
const RETAINED_SCOPE_BUDGET: usize = 4 * 1024 * 1024;

/// A step's clean `let` values, kept from the host-requirements loop for the
/// step's ranges and body. Only the bindings are kept, not the symtab, and
/// only values whose heap size is known exactly, so [`Self::bytes`] plus
/// [`Self::DEQUE_MIN_BYTES`] is at least the bytes their allocations request
/// (allocator rounding is not counted).
struct RetainedBindings {
    step: usize,
    bindings: Vec<(String, ExprValue)>,
    bytes: usize,
}

impl RetainedBindings {
    /// The deque's smallest nonzero buffer (four entries) less what the
    /// first entry's charge covers, charged before anything is kept.
    const DEQUE_MIN_BYTES: usize = 2 * std::mem::size_of::<Self>();

    /// The scope's bindings, or `None` when there are none (nothing to save)
    /// or a value's heap size is not known exactly.
    fn from_scope(step: usize, scope: StepLetScope) -> Option<Self> {
        if scope.names.is_empty() {
            return None;
        }
        // The deque holding entries may have twice the capacity it uses
        // (its smallest buffer is charged up front, see `DEQUE_MIN_BYTES`).
        let mut bytes = 2 * std::mem::size_of::<Self>()
            + scope.names.len() * std::mem::size_of::<(String, ExprValue)>();
        let mut bindings = Vec::with_capacity(scope.names.len());
        for name in scope.names {
            let value = scope.symtab.get_value(&name)?.clone();
            bytes += name.capacity() + exact_heap_size(&value)?;
            bindings.push((name, value));
        }
        Some(Self {
            step,
            bindings,
            bytes,
        })
    }

    /// Bytes charged: twice this entry's deque slot (for spare capacity),
    /// the bindings vector, and each name's and value's allocation.
    fn bytes(&self) -> usize {
        self.bytes
    }

    /// The step's scope again: the base symtab with the bindings set in.
    fn into_scope(self, base: SymbolTable) -> StepLetScope {
        let mut symtab = base;
        let mut names = HashSet::with_capacity(self.bindings.len());
        for (name, value) in self.bindings {
            let _ = symtab.set(&name, value);
            names.insert(name);
        }
        StepLetScope { symtab, names }
    }
}

/// Heap bytes a scalar value owns, or `None` for lists, ranges, unresolved
/// types with parameters, and any variant added later, whose allocation this
/// crate cannot measure.
fn exact_heap_size(value: &ExprValue) -> Option<usize> {
    match value {
        ExprValue::Null | ExprValue::Bool(_) | ExprValue::Int(_) => Some(0),
        // A parameterless type (`unresolved[int]`) owns no heap.
        ExprValue::Unresolved(t) if t.params().is_empty() => Some(0),
        // `memory_size` counts a float's preserved spelling exactly.
        ExprValue::Float(_) => Some(value.memory_size() - std::mem::size_of::<ExprValue>()),
        ExprValue::String(s) | ExprValue::Path { value: s, .. } => Some(s.capacity()),
        _ => None,
    }
}

/// What pass 8 uses throughout one document: the validation context, the
/// document's own Job Parameters, the extensions that change a scope, the
/// evaluators, the limits and the standard capabilities. Its methods build
/// the scopes of Template Schemas §7.3.2.
#[derive(Clone)]
struct FsCtx<'a> {
    ctx: &'a ValidationContext,
    params: Option<&'a [JobParameterDefinition]>,
    /// `CONTROL_FLOW`, set by [`validate_format_strings`] for a Job
    /// Template: its fields see the `Steps.*`, `Loop.*`, and `RawLoop.*`
    /// symbols their location allows, and a reference that is not
    /// available is explained ([`steps_scope`](super::steps_scope)).
    /// `None` for an Environment Template and the job-creation re-checks,
    /// which only see templates that passed this check.
    cf: Option<&'a JobTemplate>,
    /// `EXPR`: `let`, `Job.*`, `Step.Name`, the comprehension-variable
    /// rules, and the whole-field STRING, PATH and FLOAT `range`.
    /// [`FsEval`] carries the same flag for expressions beyond a reference.
    expr: bool,
    /// `ENV_PARAMS`, which requires `EXPR`.
    env_params: bool,
    /// Whether the Job Template itself lists `EXPR`, which decides the
    /// target type of a numeric range list element
    /// (`TaskParameterType::range_list_item_target`). `false` for an
    /// Environment Template, which has no Steps.
    template_expr: bool,
    /// Template scope: no host functions.
    template: FsEval<'a>,
    /// Session and task scopes: host functions type-check, unresolved.
    host: FsEval<'a>,
    /// Expression fields (`enableIf`), in template scope.
    field: ExprFieldEval,
    limits: super::EffectiveLimits,
    standards: HostRequirementsStandards,
}

impl<'a> FsCtx<'a> {
    fn new(ctx: &'a ValidationContext, params: Option<&'a [JobParameterDefinition]>) -> Self {
        let env_params = ctx.profile.has_extension(ModelExtension::EnvParams);
        // Only an unsupported revision errs, and it cannot reach v2023-09
        // validation.
        let attributes = crate::capabilities::standard_attribute_capabilities(
            ctx.profile.revision(),
            ctx.profile.extensions(),
        )
        .unwrap_or(&[]);
        let amounts = crate::capabilities::standard_amount_capability_names(
            ctx.profile.revision(),
            ctx.profile.extensions(),
        )
        .unwrap_or(&[]);
        Self {
            ctx,
            params,
            cf: None,
            expr: ctx.profile.has_extension(ModelExtension::Expr),
            env_params,
            template_expr: false,
            template: FsEval::new(ctx, openjd_expr::HostContext::None),
            host: FsEval::new(ctx, openjd_expr::HostContext::Unresolved),
            field: ExprFieldEval::for_template_scope(ctx),
            limits: super::EffectiveLimits::from_context(ctx),
            standards: HostRequirementsStandards {
                amounts,
                attribute_names: attributes.iter().map(|(name, _)| *name).collect(),
                attributes,
                values_checked: true,
            },
        }
    }

    /// Add the `Steps.*`, `Loop.*`, and `RawLoop.*` symbols `reader` may
    /// read in `scope` to `symtab`, with `CONTROL_FLOW`.
    fn seed_steps(&self, symtab: &mut SymbolTable, reader: StepsReader, scope: StepsFieldScope) {
        if let Some(jt) = self.cf {
            add_control_flow_scope(symtab, jt, reader, scope).expect("symtab");
        }
    }

    /// The `Steps.*` reference context for `reader` in `scope`, with
    /// `CONTROL_FLOW`.
    fn steps_ref(
        &self,
        reader: StepsReader,
        scope: StepsFieldScope,
    ) -> Option<StepsRefContext<'a>> {
        self.cf.map(|jt| StepsRefContext { jt, reader, scope })
    }

    /// This context with `lets` as the session- and task-scope `let`
    /// bindings that read a `Steps.*` value of type `T?`.
    fn with_host_lets<'b>(&self, lets: &'b NullableLets) -> FsCtx<'b>
    where
        'a: 'b,
    {
        let mut f: FsCtx<'b> = self.clone();
        f.host = self.host.with_nullable_lets(Some(lets));
        f
    }

    /// This context for the fields of `reader`: its evaluators explain a
    /// `Steps.*` reference `reader` may not read, and know `lets`, the
    /// `let` bindings in scope that read a `Steps.*` value of type `T?`.
    fn for_reader<'b>(&self, reader: StepsReader, lets: Option<&'b NullableLets>) -> FsCtx<'b>
    where
        'a: 'b,
    {
        let mut f: FsCtx<'b> = self.clone();
        f.template = self
            .template
            .with_steps(self.steps_ref(reader, StepsFieldScope::Template))
            .with_nullable_lets(lets);
        f.host = self
            .host
            .with_steps(self.steps_ref(reader, StepsFieldScope::Host))
            .with_nullable_lets(lets);
        f
    }

    /// The template scope (§7.3.2): `RawParam.*` and the non-PATH
    /// `Param.*`. The scope of the Job Template's `name`.
    fn template_scope(&self) -> SymbolTable {
        let mut symtab = SymbolTable::new();
        add_params(
            &mut symtab,
            "",
            job_param_names_and_types(self.params),
            false,
        );
        symtab
    }

    /// The template scope and, with `EXPR`, `Job.Name` (and `Job.EnvNames`
    /// with `ENV_PARAMS`): the scope of a Job Environment's fields that are
    /// resolved when the Job is created, such as `timeout`.
    fn job_scope(&self) -> SymbolTable {
        let mut symtab = self.template_scope();
        if self.expr {
            add_job_symbols(&mut symtab, self.env_params);
        }
        symtab
    }

    /// A Step's template scope before its `let` bindings: the job scope
    /// and, with `EXPR`, `Step.Name`.
    fn step_base_scope(&self) -> SymbolTable {
        let mut symtab = self.job_scope();
        if self.expr {
            symtab
                .set("Step.Name", ExprValue::unresolved(ExprType::STRING))
                .expect("symtab");
        }
        symtab
    }

    /// A Step's template scope: [`step_base_scope`](Self::step_base_scope)
    /// with `reader`'s `Steps.*`, `Loop.*`, and `RawLoop.*` symbols
    /// ([`seed_steps`](Self::seed_steps)) and, under `EXPR`, the Step's
    /// `let` bindings evaluated in by `validate_let_bindings`, which reports
    /// into `errors`. The scope of the Step's `hostRequirements`,
    /// `parameterSpace`, `environment:` entries, `timeout`s, and Step
    /// Environment `enableIf`s. Without `EXPR` it evaluates nothing, and the
    /// Step body reports the `let`.
    fn step_let_scope_for(
        &self,
        step: &StepTemplate,
        reader: StepsReader,
        step_path: &[PathElement],
        errors: &mut ValidationErrors,
    ) -> StepLetScope {
        let mut base = self.step_base_scope();
        self.seed_steps(&mut base, reader, StepsFieldScope::Template);
        self.step_let_scope_from(base, step, step_path, errors)
    }

    /// `base` with, under `EXPR`, `step`'s `let` bindings evaluated in.
    fn step_let_scope_from(
        &self,
        base: SymbolTable,
        step: &StepTemplate,
        step_path: &[PathElement],
        errors: &mut ValidationErrors,
    ) -> StepLetScope {
        let mut symtab = base;
        let mut names = HashSet::new();
        if let (true, Some(bindings)) = (self.expr, &step.let_bindings) {
            validate_let_bindings(
                bindings,
                &path_field(step_path, "let"),
                &HashSet::new(),
                &mut symtab,
                &self.template,
                errors,
            );
            names = let_names(Some(bindings));
        }
        StepLetScope { symtab, names }
    }

    /// The scope of an Environment parameter `default` (`ENV_PARAMS`,
    /// §4.5 item 1, §7.3.2): the template scope of the document's own Job
    /// Parameters, and `Job.Name`. `Job.EnvNames` is not in it.
    fn env_default_scope(&self) -> SymbolTable {
        let mut symtab = self.template_scope();
        add_job_symbols(&mut symtab, false);
        symtab
    }

    /// The scope of an Environment's `hostRequirements` and of a Job
    /// Environment's or an Environment Template's `enableIf` (`ENV_PARAMS`,
    /// §7.3.2): the template scope, `Job.Name`, `Job.EnvNames`, and the
    /// Environment's own `Env.RawParam.*` and non-PATH `Env.Param.*`. No
    /// `Step.Name`, `let` binding, `Session.*`, or `Env.File.*`.
    fn env_host_requirements_scope(&self, env: &Environment) -> SymbolTable {
        let mut symtab = self.template_scope();
        add_job_symbols(&mut symtab, true);
        add_params(&mut symtab, "Env.", env_param_names_and_types(env), false);
        symtab
    }

    /// What the session and task scopes share: every `Param.*` and
    /// `RawParam.*`, `Session.*`, and, with `EXPR`, `Job.Name` (and with
    /// `ENV_PARAMS`, `Job.EnvNames`) and, for a Step, `Step.Name`.
    fn host_scope(&self, step: bool) -> SymbolTable {
        let mut symtab = SymbolTable::new();
        add_params(
            &mut symtab,
            "",
            job_param_names_and_types(self.params),
            true,
        );
        add_session_symbols(&mut symtab);
        if self.expr {
            add_job_symbols(&mut symtab, self.env_params);
            if step {
                symtab
                    .set("Step.Name", ExprValue::unresolved(ExprType::STRING))
                    .expect("symtab");
            }
        }
        symtab
    }

    /// `env`'s session scope: the host scope, the Environment's `Env.File.*`,
    /// and its own `Env.Param.*` and `Env.RawParam.*` (`ENV_PARAMS`, §7.3.1),
    /// and for a Step Environment, with `EXPR`, `Step.Name` and the Step's
    /// `let` values from `step`, the Step and its template scope. Only the
    /// Environment's own parameters are added, so a reference to another
    /// Environment's is an undefined variable.
    fn session_scope(
        &self,
        env: &Environment,
        step: Option<(&StepTemplate, &SymbolTable)>,
    ) -> SymbolTable {
        let mut symtab = self.host_scope(step.is_some());
        add_files(
            &mut symtab,
            "Env.",
            env.script
                .as_ref()
                .and_then(|s| s.embedded_files.as_deref()),
        );
        add_params(&mut symtab, "Env.", env_param_names_and_types(env), true);
        if let (true, Some((step, step_scope))) = (self.expr, step) {
            copy_step_lets(&mut symtab, step, step_scope);
        }
        symtab
    }

    /// `step`'s task scope, the scope of its script: the host scope with
    /// `Step.Name`, `Task.Param.*`, `Task.RawParam.*` (`string` for PATH),
    /// `Task.File.*`, and the Step's `let` values from `step_scope`, its
    /// template scope. `Env.File.*` is only in an Environment's own scripts
    /// (§7.3).
    fn task_scope(&self, step: &StepTemplate, step_scope: &SymbolTable) -> SymbolTable {
        let mut symtab = self.host_scope(true);
        for tp in step
            .parameter_space
            .iter()
            .flat_map(|ps| &ps.task_parameter_definitions)
        {
            for (key, t) in tp.task_symbols() {
                symtab.set(&key, ExprValue::unresolved(t)).expect("symtab");
            }
        }
        let script = step.resolve_syntax_sugar();
        add_files(
            &mut symtab,
            "Task.",
            script.as_ref().and_then(|s| s.embedded_files.as_deref()),
        );
        if self.expr {
            copy_step_lets(&mut symtab, step, step_scope);
        }
        symtab
    }

    /// Validate `bindings` and evaluate them into `symtab` with `ev`, or,
    /// without `EXPR`, report them at `let_path`. `enclosing` holds the
    /// names an enclosing scope binds.
    fn validate_lets(
        &self,
        bindings: Option<&[String]>,
        let_path: &[PathElement],
        enclosing: &HashSet<String>,
        symtab: &mut SymbolTable,
        ev: &FsEval<'_>,
        errors: &mut ValidationErrors,
    ) {
        let Some(bindings) = bindings else { return };
        if self.expr {
            validate_let_bindings(bindings, let_path, enclosing, symtab, ev, errors);
        } else {
            errors.add(let_path, "'let' requires the EXPR extension.");
        }
    }
}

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

/// [`KnownEnableIfs`] for `jt`, in each `enableIf`'s template-validation
/// scope (§7.3.2): a Job Environment's, the `hostRequirements` scope; an
/// entry's and a Step Environment's, the Step's template scope with its
/// `let` bindings evaluated (a failed binding is `unresolved`).
pub(crate) fn known_enable_ifs(jt: &JobTemplate, ctx: &ValidationContext) -> KnownEnableIfs {
    let f = FsCtx::new(ctx, jt.parameter_definitions.as_deref());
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
/// rule 5); `Some(true)` when it is absent.
pub(crate) fn known_environment_template_enable_if(
    et: &crate::template::EnvironmentTemplate,
    ctx: &ValidationContext,
) -> Option<bool> {
    let env = &et.environment;
    let Some(field) = &env.enable_if else {
        return Some(true);
    };
    let f = FsCtx::new(ctx, et.parameter_definitions.as_deref());
    expr_field::known_bool(Some(field), &f.env_host_requirements_scope(env), &f.field)
}

/// Pass-8 check of one format-string Environment parameter value against
/// `symtab`: the default scope for a `default`, the entry-value scope for
/// an `environment:` entry value. `target` is the parameter's expression
/// type, which a single `{{ }}` expression resolves with (§3.2, §4.5 item
/// 1), or `None` when the parameter is not known here.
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
    target: Option<&ExprType>,
    full: bool,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if fs.is_literal() {
        return;
    }
    if let Err(e) = fs.validate_expressions(symtab, &ev.options(target)) {
        let reported = full
            || e.expression_error
                .as_deref()
                .is_none_or(openjd_expr::ExpressionError::is_independent_of_values);
        if reported {
            add_fs_validation_error(&e, path, errors);
        }
    }
}

/// Pass-8 checks of a Step's format-string `environment:` entry values
/// (`ENV_PARAMS`, §3.2) against `symtab`, the Step's template scope. A
/// value for a Job Environment's parameter has that parameter's type as
/// its target type; one for an external Environment, whose definitions are
/// known only when the Job is created, has none. A value is checked in full
/// where job creation
/// [certainly resolves](super::env_params::IndexedJobEnvironment::certainly_resolved) it,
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
fn validate_env_entry_values(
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
            let target = job_env
                .and_then(|e| e.defs.get(key.as_str()))
                .map(|d| d.job_param_type().expr_type());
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
                target.as_ref(),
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
fn validate_enable_if(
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
struct EntryScope {
    symtab: SymbolTable,
    run_time_lets: HashSet<String>,
}

impl EntryScope {
    /// The scope for `step`: `step_scope`, its template scope with its
    /// `let` bindings evaluated, without `CONTROL_FLOW`; with it, the
    /// Step's base scope with only the bindings that read no run-time
    /// symbol evaluated in.
    fn of(f: &FsCtx<'_>, step: &StepTemplate, step_scope: &SymbolTable) -> Self {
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
    /// [`control_flow_ref_errors`] orders its own.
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
fn validate_env_enable_if(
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
fn validate_env_param_defaults(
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
            Some(&def.job_param_type().expr_type()),
            taken(def.name()),
            default_symtab,
            ev,
            &path_field(&path_index(&defs_path, k), "default"),
            errors,
        );
    }
}

/// Soft cap, in characters, on the resolved length of a numeric
/// (`<posintstring>` / `<intstring>` / float-string) format-string field,
/// not counting white space.
///
/// White space around a numeric string is ignored (Template Schemas §7.5),
/// so it is not counted: see [`min_numeric_len`]. A format string padded
/// with white space therefore passes exactly when the same padded literal
/// does. There is no exact maximum on the rest either, because leading
/// zeros are permitted. Any value longer than this is unreasonable for a
/// numeric field, though (an i64 needs at most 20 characters), so a lower
/// bound past it is reported at template validation time rather than
/// failing later at job creation or on the worker.
const MAX_RESOLVED_NUMERIC_LEN: usize = 100;

/// Lower bound, in characters, on the length of what `fs` resolves to,
/// not counting white space (Template Schemas §7.5), for the cap
/// [`MAX_RESOLVED_NUMERIC_LEN`].
///
/// When the resolved value is known this is exact: the resolved text with
/// the white space around it removed. Otherwise (a segment is unresolved,
/// or the concatenation passed `MAX_STATIC_RESOLVED_VALUE_LEN` so no value
/// was kept) it is
/// `min_resolved_string_len` less the white space in the literal segments,
/// which always appears in the resolution. White space that a concrete
/// expression segment evaluates to (`{{ ' ' * 200 }}` before an
/// unresolved segment, or in a value too long to keep) still counts, since the static resolution only
/// reports the total length. White space is the Unicode `White_Space`
/// property, what `str::trim` removes, as in job creation's parse.
fn min_numeric_len(sr: &openjd_expr::StaticResolution, fs: &FormatString) -> usize {
    match &sr.resolved_value {
        Some(ExprValue::Null) => 0,
        Some(v) => v.to_display_string().trim().chars().count(),
        None => {
            let literal_ws: usize = fs
                .literal_segments()
                .map(|text| text.chars().filter(|c| c.is_whitespace()).count())
                .sum();
            sr.min_resolved_string_len.saturating_sub(literal_ws)
        }
    }
}

/// Longest valid resolved cancelation `mode` value.
const MODE_MAX_LEN: usize = "NOTIFY_THEN_TERMINATE".len();

/// §5 action `timeout` (`<posintstring>` with FEATURE_BUNDLE_1): the
/// resolved value must be a positive integer; whole-field `null` is unset.
const TIMEOUT_CONSTRAINT: ResolvedConstraint<'static> = ResolvedConstraint::Int {
    min: 1,
    min_msg: "timeout must be > 0.",
    max: None,
    parse_msg: "timeout must be a positive integer.",
    nullable: true,
};

/// §5.3.2 `notifyPeriodInSeconds`: positive integer with a spec-mandated
/// maximum of 600; whole-field `null` is unset.
const NOTIFY_PERIOD_CONSTRAINT: ResolvedConstraint<'static> = ResolvedConstraint::Int {
    min: 1,
    min_msg: "notifyPeriodInSeconds must be > 0.",
    max: Some((600, "notifyPeriodInSeconds must not exceed 600.")),
    parse_msg: "notifyPeriodInSeconds must be a positive integer.",
    nullable: true,
};

/// A spec-mandated constraint on the value a format string resolves to
/// — a constraint the spec applies to the value the format string
/// resolves to, "after the format string has been resolved" in the
/// spec's wording. Enforcing it here makes template validation the
/// earliest of the spec's three processing stages (Template Schemas
/// §7.4: template validation, job creation, task execution on the
/// worker host) to catch a violation that is already knowable.
///
/// Applied to the [`openjd_expr::StaticResolution`] that
/// `validate_expressions` returns, in two stages:
///
/// 1. **Lower bound** — if `min_resolved_string_len` already exceeds the
///    field's limit, no run-time resolution can conform, so validation
///    fails without knowing the unresolved parts. Numeric fields use the
///    soft [`MAX_RESOLVED_NUMERIC_LEN`] on the length without white space
///    ([`min_numeric_len`]; no exact maximum exists — leading zeros); the
///    cancelation mode uses the longest valid enum literal.
/// 2. **Full value check** — when `resolved_value` is present the field is
///    fully static, and the same check job creation or the worker would
///    run on the resolved value runs here.
///
/// Target types match resolution: every constrained field resolves its
/// single whole-field expressions with the schema-derived target type
/// from Expression Language §1.3.2 ([`Self::target_type`]), and job
/// creation and the session runtime resolve with the same targets.
/// Multi-segment strings concatenate
/// to a string regardless, and the stage-2 checks mirror the downstream
/// `display → trim → parse` handling for that case exactly.
///
/// Literal (non-interpolated) fields are excluded for the spec-mandated
/// constraints: the raw-text passes (structure/limits) already check
/// those, and for literals raw text and resolved value coincide. The
/// opt-in caps ([`Self::ResolvedString`] / [`Self::ArgListItem`]) have no
/// raw-text pass, so `validate_fs_with` checks a literal field's exact
/// raw length against them instead.
#[derive(Clone)]
enum ResolvedConstraint<'a> {
    /// A string field with a maximum resolved length in characters.
    /// `forbid_control_chars` and `forbid_empty` add the §1.1.1 checks
    /// for the job name when the value is fully static (environment
    /// variable values set neither: §4.4.2's minimum length is 0 and any
    /// character is allowed).
    Text {
        max_len: usize,
        forbid_control_chars: bool,
        forbid_empty: bool,
    },
    /// A list-item string field (STRING and PATH task-parameter range
    /// elements, Template Schemas §3.4.2; INT, CHUNK[INT] and FLOAT
    /// elements of a template with EXPR use [`Self::NumericListItem`]). Per Expression Language §1.3.2 a
    /// whole-field expression targets `string? | list[string]`: `null`
    /// skips the element, a list flattens inline, and `max_len` applies
    /// to each resulting element. `forbid_empty` applies §3.4.2's
    /// minimum length of 1 — set for PATH elements only, matching the
    /// reference implementation, which accepts empty STRING elements
    /// (see `resolve_string_range` in create_job/ranges.rs).
    TextListItem { max_len: usize, forbid_empty: bool },
    /// A format string element of an INT, CHUNK[INT] or FLOAT range list
    /// (Template Schemas §3.4.1.1, §3.4.1.2) with the EXPR extension, with
    /// the list-item `target` from
    /// [`TaskParameterType::range_list_item_target`]: `null` skips the
    /// element and a list flattens. Static typing against the target is
    /// the whole check here. A value that only fails once known, such as a
    /// string that does not parse as a number, fails at job creation.
    /// Without EXPR these elements resolve to strings and have no
    /// constraint.
    ///
    /// [`TaskParameterType::range_list_item_target`]: crate::types::TaskParameterType::range_list_item_target
    NumericListItem { target: ExprType },
    /// A `hostRequirements` attribute value (§3.3.2.2): 100-char
    /// identifier-like values, or membership in the allowed set for a
    /// standard capability. Also a list item, with the same
    /// `string? | list[string]` skip/flatten semantics as
    /// [`Self::TextListItem`]; the §3.3.2.2 checks apply to each
    /// resulting element.
    AttributeValue {
        capability_name: &'a str,
        standard: &'static [(&'static str, &'static [&'static str])],
    },
    /// A `hostRequirements` attribute's `anyOf` or `allOf` written as one
    /// expression (`ENV_PARAMS`, §3.3.2), resolved with the target type
    /// `list[string]?`. When the value is fully static, `null` omits the
    /// field and a list is checked as the list form is after resolution:
    /// 1 to 50 elements, each an `<AttributeCapabilityValue>` for
    /// `capability_name` (`""` when the name is not known), and at most
    /// one for `allOf` of a single-valued attribute when `single_valued`.
    AttributeValueList {
        capability_name: &'a str,
        standard: &'static [(&'static str, &'static [&'static str])],
        single_valued: bool,
    },
    /// A `hostRequirements` amount or attribute `name` (§3.3.1.1 /
    /// §3.3.2.1): at most 100 characters, and when fully static, the
    /// capability name pattern for `kind` and the reserved scopes, checked
    /// by [`helpers::check_capability_name`] exactly as for a literal name
    /// and the resolved name at job creation. `standard` holds the
    /// standard capability names for `kind`.
    CapabilityName {
        kind: helpers::CapabilityKind,
        standard: &'a [&'a str],
    },
    /// An integer field (`<posintstring>` / `<intstring>`), resolved
    /// with target `int` — or `int?` when `nullable`, where a
    /// whole-field `null` resolution means the field is unset (schema
    /// defaults apply) — so a static `{{ 120.0 }}` coerces to the int it
    /// denotes. The messages match the raw-text checks for the literal
    /// forms of the same fields.
    Int {
        min: i64,
        min_msg: &'static str,
        max: Option<(i64, &'static str)>,
        parse_msg: &'static str,
        nullable: bool,
    },
    /// An amount capability bound (`min`/`max`): non-negative or
    /// strictly-positive finite float.
    Float { positive: bool, msg: &'static str },
    /// The cancelation `mode` enum (FEATURE_BUNDLE_1 deferred form):
    /// resolves to `TERMINATE`, `NOTIFY_THEN_TERMINATE`, or `null`.
    CancelationMode,
    /// A field consumed as one whole string with an opt-in caller cap:
    /// an action `command` (§5.1, `CallerLimits::max_resolved_arg_len`)
    /// or an embedded-file `data` value (§6.1.2,
    /// `CallerLimits::max_resolved_data_len`). The spec sets no maximum
    /// of its own. Resolution is `resolve_string_with` with **no**
    /// target type — every value renders inline into a single string —
    /// so the length bound applies unconditionally and there are no
    /// skip/flatten semantics.
    ResolvedString { max_len: usize },
    /// An action `args` element (§5.2) under the opt-in
    /// `CallerLimits::max_resolved_arg_len` cap. The session runtime
    /// (`resolve_action_args`) resolves each element with `resolve_with`
    /// and **no** target type: `null` skips the element, a list flattens
    /// into one argv entry per element, and anything else becomes one
    /// argv entry via its display form — so the cap applies to each
    /// resulting entry, with the same certainly-a-string gating as
    /// [`Self::TextListItem`].
    ArgListItem { max_len: usize },
    /// RFC 0011 `<JobOutputDefinition>` `value`: target type `ty` made
    /// optional, since a `null` result means the output has no value. A
    /// fully static multi-segment string must convert to `ty`.
    JobOutputValue { ty: &'a ExprType },
    /// RFC 0013 loop `initial`, `next`, and loop output `value`: target
    /// type `ty`, not made optional, since a `null` result is an error. A
    /// fully static multi-segment string must convert to `ty`, as for
    /// [`Self::JobOutputValue`].
    LoopValue { ty: &'a ExprType },
    /// The wrapped constraint's target type, for a field whose resolved
    /// values are checked at a later stage (a Job Environment's
    /// `hostRequirements` with `CONTROL_FLOW`, see
    /// [`HostRequirementsStandards::values_checked`]): the field is
    /// evaluated with the target, and an error is reported only when it
    /// holds whatever the values not yet known are, as for a value job
    /// creation may not evaluate ([`validate_env_param_value_fs`]).
    Deferred(&'a ResolvedConstraint<'a>),
}

impl ResolvedConstraint<'_> {
    /// The target type the field's resolution uses, per Expression
    /// Language §1.3.2 (single whole-field expressions only —
    /// multi-segment strings concatenate regardless, exactly as in
    /// resolution): `string` for the required scalar string fields,
    /// `string? | list[string]` for list items (range elements,
    /// attribute values — `null` skips, a list flattens), `float?`
    /// for the optional amount bounds, `int?` for `timeout` and
    /// `notifyPeriodInSeconds` (§5/§5.3.2 — `null` means "not
    /// provided"), plain `int` for the required `defaultTaskCount`, and
    /// `string?` for the deferred cancelation `mode`. Job creation and
    /// the session runtime resolve with the same targets — a field's
    /// validation-time target must always equal its resolution-time
    /// target. `None` for the fields whose resolution passes no target
    /// type at all (action `command`/`args`, embedded-file `data` —
    /// see `resolve_action_args` and embedded-file materialization in
    /// `openjd-sessions`).
    fn target_type(&self) -> Option<ExprType> {
        match self {
            Self::Text { .. } | Self::CapabilityName { .. } => Some(ExprType::STRING),
            Self::TextListItem { .. } | Self::AttributeValue { .. } => {
                Some(crate::types::string_list_item_target())
            }
            Self::NumericListItem { target } => Some(target.clone()),
            Self::AttributeValueList { .. } => Some(fixed_type(ExprType::union(vec![
                fixed_type(ExprType::list(ExprType::STRING)),
                ExprType::NULLTYPE,
            ]))),
            Self::Float { .. } => Some(fixed_type(ExprType::union(vec![
                ExprType::FLOAT,
                ExprType::NULLTYPE,
            ]))),
            Self::Int { nullable, .. } => {
                if *nullable {
                    Some(fixed_type(ExprType::union(vec![
                        ExprType::INT,
                        ExprType::NULLTYPE,
                    ])))
                } else {
                    Some(ExprType::INT)
                }
            }
            Self::CancelationMode => Some(fixed_type(ExprType::union(vec![
                ExprType::STRING,
                ExprType::NULLTYPE,
            ]))),
            Self::ResolvedString { .. } | Self::ArgListItem { .. } => None,
            Self::JobOutputValue { ty } => Some(fixed_type(ExprType::union(vec![
                (*ty).clone(),
                ExprType::NULLTYPE,
            ]))),
            Self::LoopValue { ty } => Some((*ty).clone()),
            Self::Deferred(c) => c.target_type(),
        }
    }

    /// What a whole-field expression's `null` does in the field (Expression
    /// Language §1.3.2), for RFC 0011's null-discard warning: a list item
    /// skips it, an optional field (`int?`, `float?`, `string?`, or
    /// `list[string]?`) omits it, and in a required field it is an error.
    /// A `<JobOutputDefinition>` *value*'s `null` is the output's value
    /// (RFC 0011 §`<JobOutputDefinition>` item 3), not an omitted field.
    /// An action `command` or embedded-file `data` is required, but this
    /// implementation resolves it with no target type as one string
    /// (`resolve_string_with`), so its `null` becomes the empty string;
    /// those fields pass [`WholeFieldNull::BecomesEmptyString`] whether or
    /// not the caller caps their length, as `args` elements pass
    /// [`WholeFieldNull::SkipsListItem`], so the `ResolvedString` and
    /// `ArgListItem` arms here are fallbacks no call site reaches today.
    fn whole_field_null(&self) -> WholeFieldNull {
        match self {
            Self::TextListItem { .. }
            | Self::NumericListItem { .. }
            | Self::AttributeValue { .. }
            | Self::ArgListItem { .. } => WholeFieldNull::SkipsListItem,
            Self::AttributeValueList { .. } | Self::Float { .. } | Self::CancelationMode => {
                WholeFieldNull::OmitsField
            }
            Self::Int { nullable, .. } => {
                if *nullable {
                    WholeFieldNull::OmitsField
                } else {
                    WholeFieldNull::NotDiscarded
                }
            }
            Self::ResolvedString { .. } => WholeFieldNull::BecomesEmptyString,
            Self::Text { .. }
            | Self::CapabilityName { .. }
            | Self::JobOutputValue { .. }
            | Self::LoopValue { .. } => WholeFieldNull::NotDiscarded,
            Self::Deferred(c) => c.whole_field_null(),
        }
    }
}

impl ResolvedConstraint<'_> {
    /// Apply this constraint to what static evaluation determined, `sr`, of
    /// the format string `fs` at `path`. One method per variant.
    fn check(
        &self,
        sr: &openjd_expr::StaticResolution,
        fs: &FormatString,
        path: &[PathElement],
        errors: &mut ValidationErrors,
    ) {
        match self {
            Self::Text {
                max_len,
                forbid_control_chars,
                forbid_empty,
            } => check_text(
                sr,
                *max_len,
                *forbid_control_chars,
                *forbid_empty,
                path,
                errors,
            ),
            Self::TextListItem {
                max_len,
                forbid_empty,
            } => check_list_item_len(sr, *max_len, *forbid_empty, path, errors),
            // Static typing already ran with the target. See the variant doc.
            Self::NumericListItem { .. } => {}
            // `resolve_string_with` renders every value inline into one
            // string, so the display-form bound is a true lower bound on the
            // final string whatever the segment types. Exact when fully
            // static.
            Self::ResolvedString { max_len } => {
                check_min_len(sr, *max_len, path, errors);
            }
            // An argv entry has no minimum length.
            Self::ArgListItem { max_len } => check_list_item_len(sr, *max_len, false, path, errors),
            Self::AttributeValue {
                capability_name,
                standard,
            } => check_attribute_value(sr, capability_name, standard, path, errors),
            Self::AttributeValueList {
                capability_name,
                standard,
                single_valued,
            } => check_attribute_value_list(
                sr,
                capability_name,
                standard,
                *single_valued,
                path,
                errors,
            ),
            Self::CapabilityName { kind, standard } => {
                check_capability_name(sr, *kind, standard, path, errors)
            }
            Self::Int {
                min,
                min_msg,
                max,
                parse_msg,
                nullable,
            } => check_int(
                sr, fs, *min, min_msg, *max, parse_msg, *nullable, path, errors,
            ),
            Self::Float { positive, msg } => check_float(sr, fs, *positive, msg, path, errors),
            Self::CancelationMode => check_cancelation_mode(sr, path, errors),
            Self::JobOutputValue { ty } | Self::LoopValue { ty } => {
                check_converts_value(sr, ty, path, errors)
            }
            // The value is checked by the Steps that take the field.
            Self::Deferred(_) => {}
        }
    }
}

/// [`ResolvedConstraint::JobOutputValue`] and
/// [`ResolvedConstraint::LoopValue`]: a whole-field expression was already
/// resolved with the target type; a multi-segment string resolves to text,
/// which is then converted. When the text is fully static it is converted
/// here; otherwise its type must be one that a string can convert to (not
/// a list), decided on the type alone.
fn check_converts_value(
    sr: &openjd_expr::StaticResolution,
    ty: &ExprType,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    match &sr.resolved_value {
        Some(ExprValue::String(text)) => {
            if *ty != ExprType::STRING {
                check_string_converts(text, ty, path, errors);
            }
        }
        None if sr.resolved_type == ExprType::STRING => {
            if let Err(message) =
                ExprValue::unresolved(ExprType::STRING).coerce(ty, PathFormat::Posix)
            {
                errors.add(
                    path,
                    format!("resolves to text, which must convert to {ty}: {message}."),
                );
            }
        }
        _ => {}
    }
}

/// The fully static resolved text, exactly as job creation's
/// `resolve_string_with` would produce it: the display form, with a
/// whole-field `null` interpolating as unset (`None` here).
fn static_text(sr: &openjd_expr::StaticResolution) -> Option<String> {
    match &sr.resolved_value {
        None | Some(ExprValue::Null) => None,
        Some(v) => Some(v.to_display_string()),
    }
}

/// Report a resolution whose lower bound on its length exceeds `max_len`.
/// Returns whether it did.
fn check_min_len(
    sr: &openjd_expr::StaticResolution,
    max_len: usize,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) -> bool {
    let exceeds = sr.min_resolved_string_len > max_len;
    if exceeds {
        errors.add(
            path,
            format!(
                "resolves to at least {} characters, exceeding the maximum of {max_len}.",
                sr.min_resolved_string_len
            ),
        );
    }
    exceeds
}

/// [`ResolvedConstraint::Text`]. The bound is exact when the value is fully
/// static, so one check covers both the bound-only and static cases.
fn check_text(
    sr: &openjd_expr::StaticResolution,
    max_len: usize,
    forbid_control_chars: bool,
    forbid_empty: bool,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    check_min_len(sr, max_len, path, errors);
    if let Some(s) = static_text(sr) {
        // §1.1.1 minimum length 1: a fully static empty resolution can
        // never conform. (A partially unresolved string may still resolve
        // empty; job creation re-checks the resolved value.)
        if forbid_empty && s.is_empty() {
            errors.add(path, "must not resolve to an empty string.");
        }
        if forbid_control_chars && s.chars().any(char::is_control) {
            errors.add(path, "contains control characters.");
        }
    }
}

/// [`ResolvedConstraint::TextListItem`] and
/// [`ResolvedConstraint::ArgListItem`]: a list item that `null` skips and a
/// list flattens (Expression Language §1.3.2), at most `max_len` characters
/// per resulting element and, with `forbid_empty`, at least 1 (§3.4.2).
fn check_list_item_len(
    sr: &openjd_expr::StaticResolution,
    max_len: usize,
    forbid_empty: bool,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // The length bound is only sound when the resolution is certainly a
    // string: a list-valued resolution distributes its characters across
    // elements, so the display-form length says nothing about any single
    // element. Multi-segment strings are always strings, and a fully static
    // string is exact, so return rather than report the same violation
    // again per element.
    if sr.resolved_type == ExprType::STRING && check_min_len(sr, max_len, path, errors) {
        return;
    }
    // A fully static list flattens into one element per member: the limits
    // apply to each. A static `null` skips the element, which is valid here;
    // job creation re-checks that a range is non-empty after the skips.
    let Some(v) = &sr.resolved_value else { return };
    let elements = v.list_elements().unwrap_or_else(|| vec![v.clone()]);
    for (i, elem) in elements.iter().enumerate() {
        if matches!(elem, ExprValue::Null) {
            continue;
        }
        let n = elem.to_display_string().chars().count();
        let element_label = if v.is_list() {
            format!("list element {i} ")
        } else {
            String::new()
        };
        if n > max_len {
            errors.add(
                path,
                format!("{element_label}resolves to {n} characters, exceeding the maximum of {max_len}."),
            );
        } else if n == 0 && forbid_empty {
            errors.add(
                path,
                format!("{element_label}must not resolve to an empty string."),
            );
        }
    }
}

/// [`ResolvedConstraint::AttributeValue`].
fn check_attribute_value(
    sr: &openjd_expr::StaticResolution,
    capability_name: &str,
    standard: &[(&str, &[&str])],
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let lower = capability_name.to_lowercase();
    let allowed = standard
        .iter()
        .find(|(n, _)| *n == lower)
        .map(|(_, vals)| *vals);
    // Length bounds gated on a certainly-string resolution, as for a list
    // item: a list-valued resolution is checked per element below.
    if sr.resolved_type == ExprType::STRING {
        match allowed {
            // Standard capability: values come from a fixed set, so no
            // resolution longer than the longest member can conform.
            Some(vals) => {
                let longest = vals.iter().map(|v| v.chars().count()).max().unwrap_or(0);
                if sr.min_resolved_string_len > longest {
                    errors.add(
                        path,
                        format!(
                            "resolves to at least {} characters; no valid value for {} is longer than {} characters.",
                            sr.min_resolved_string_len, lower, longest
                        ),
                    );
                    return;
                }
            }
            // Identifier-like capability: §3.3.2.2 max of 100.
            None => {
                if check_min_len(sr, 100, path, errors) {
                    return;
                }
            }
        }
    }
    // Fully static: the §3.3.2.2 check runs on the value, or on each
    // element when the item flattens (Expression Language §1.3.2). A static
    // `null` skips the element; job creation re-checks non-emptiness after
    // skips.
    let Some(v) = sr
        .resolved_value
        .as_ref()
        .filter(|v| !matches!(v, ExprValue::Null))
    else {
        return;
    };
    for elem in v.list_elements().unwrap_or_else(|| vec![v.clone()]) {
        if let Err(message) = crate::capabilities::validate_attribute_capability_value(
            capability_name,
            &elem.to_display_string(),
            standard,
        ) {
            errors.add(path, message);
        }
    }
}

/// [`ResolvedConstraint::AttributeValueList`]. Only a fully static list can
/// be checked; `null` omits the field (§3.3.2), and an unknown value is
/// checked at job creation.
fn check_attribute_value_list(
    sr: &openjd_expr::StaticResolution,
    capability_name: &str,
    standard: &[(&str, &[&str])],
    single_valued: bool,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let Some(elements) = sr
        .resolved_value
        .as_ref()
        .and_then(ExprValue::list_elements)
    else {
        return;
    };
    if elements.is_empty() {
        errors.add(
            path,
            "resolves to an empty list. An empty list is not allowed; an expression \
             that resolves to null omits the field instead (Template Schemas §3.3.2).",
        );
        return;
    }
    if elements.len() > 50 {
        errors.add(
            path,
            format!(
                "resolves to a list of {} elements, exceeding the maximum of 50.",
                elements.len()
            ),
        );
    }
    if single_valued && elements.len() > 1 {
        errors.add(
            path,
            "single-valued attribute cannot have more than 1 element after resolution.",
        );
    }
    for (i, elem) in elements.iter().enumerate() {
        if let Err(message) = crate::capabilities::validate_attribute_capability_value(
            capability_name,
            &elem.to_display_string(),
            standard,
        ) {
            errors.add(path, format!("list element {i}: {message}"));
        }
    }
}

/// [`ResolvedConstraint::CapabilityName`].
fn check_capability_name(
    sr: &openjd_expr::StaticResolution,
    kind: helpers::CapabilityKind,
    standard: &[&str],
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // Fully static: run the check job creation runs on the resolved name. It
    // includes the length, so the bound below would only report the same
    // violation twice.
    if let Some(name) = static_text(sr) {
        helpers::check_capability_name(&name, kind, standard, path, errors);
        return;
    }
    // The target type is `string`, so the resolution is certainly a string
    // and the bound applies. The pattern and reserved-scope checks need the
    // whole name, so job creation applies them.
    check_min_len(sr, 100, path, errors);
}

/// [`ResolvedConstraint::Int`].
#[allow(clippy::too_many_arguments)]
fn check_int(
    sr: &openjd_expr::StaticResolution,
    fs: &FormatString,
    min: i64,
    min_msg: &str,
    max: Option<(i64, &str)>,
    parse_msg: &str,
    nullable: bool,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // Stage 1: soft character bound, not counting white space (§7.5). No
    // exact maximum exists (leading zeros), but a resolution this long
    // cannot be a reasonable integer.
    let len = min_numeric_len(sr, fs);
    if len > MAX_RESOLVED_NUMERIC_LEN {
        errors.add(
            path,
            format!(
                "resolves to at least {len} characters, which cannot be a reasonable integer value."
            ),
        );
        return;
    }
    // Stage 2: exact value check when fully static, mirroring the downstream
    // handling: a whole-field expression is already the coerced int (or
    // null); a multi-segment string resolves to text and parses with
    // surrounding white space tolerated, like Python's `int()`, as job
    // creation and the session runtime do.
    let value = match &sr.resolved_value {
        None => return,
        Some(ExprValue::Null) => {
            if !nullable {
                errors.add(path, parse_msg);
            }
            return;
        }
        Some(ExprValue::Int(v)) => *v,
        Some(other) => match other.to_display_string().trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                errors.add(path, parse_msg);
                return;
            }
        },
    };
    if value < min {
        errors.add(path, min_msg);
    } else if let Some((max_v, max_msg)) = max {
        if value > max_v {
            errors.add(path, max_msg);
        }
    }
}

/// [`ResolvedConstraint::Float`].
fn check_float(
    sr: &openjd_expr::StaticResolution,
    fs: &FormatString,
    positive: bool,
    msg: &str,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // Soft character bound, not counting white space (§7.5).
    let len = min_numeric_len(sr, fs);
    if len > MAX_RESOLVED_NUMERIC_LEN {
        errors.add(
            path,
            format!("resolves to at least {len} characters, which cannot be a reasonable number."),
        );
        return;
    }
    if let Some(s) = static_text(sr) {
        match s.trim().parse::<f64>() {
            Ok(v) if !v.is_finite() => errors.add(path, "must be a finite number."),
            Ok(v) if (positive && v <= 0.0) || (!positive && v < 0.0) => errors.add(path, msg),
            Ok(_) => {}
            Err(_) => errors.add(path, "must be a finite number."),
        }
    }
}

/// [`ResolvedConstraint::CancelationMode`]. A whole-field `null` means the
/// cancelation is not provided.
fn check_cancelation_mode(
    sr: &openjd_expr::StaticResolution,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if sr.min_resolved_string_len > MODE_MAX_LEN {
        errors.add(
            path,
            format!(
                "mode resolves to at least {} characters; valid values are TERMINATE and NOTIFY_THEN_TERMINATE.",
                sr.min_resolved_string_len
            ),
        );
        return;
    }
    if let Some(s) = static_text(sr) {
        if s != "TERMINATE" && s != "NOTIFY_THEN_TERMINATE" {
            errors.add(
                path,
                format!("mode must resolve to TERMINATE or NOTIFY_THEN_TERMINATE, got '{s}'."),
            );
        }
    }
}

/// Profile, function library and caller evaluation budgets for one validation
/// scope. Pass 8 and the job-creation re-checks both evaluate every
/// format-string expression; the budgets
/// (`CallerLimits::max_eval_memory_bytes` / `max_eval_operations`) bound
/// each of those evaluations exactly as they bound resolution at job
/// creation and run time, so a lowered budget fails at the earliest
/// stage that can detect it. Evaluation/parse errors are always
/// reported: `create_job` requires a context that enables the
/// template's declared extensions (see `create_job`'s `ctx` docs), so
/// an error at either stage is a template defect or a deterministic
/// value-dependent failure that every session would hit.
///
/// Every evaluation runs under `PathFormat::Posix`: template validation
/// and job creation happen outside host context, where the model keeps
/// all paths POSIX (only `openjd-sessions` evaluates under
/// `PathFormat::host()` — see `preprocess_job_parameters` in
/// `specs/model/job-creation.md`, which explains why paths stay POSIX
/// until template evaluation on the host). This keeps the two stages consistent
/// with each other and with the POSIX-format values `create_job` seeds
/// into its check symbol tables, and makes validation outcomes
/// independent of the OS running them.
///
/// A path built from a literal in a host-scope field is not folded in
/// POSIX: the host-scope library (`HostContext::Unresolved`) returns
/// `unresolved[path]` from `path()`, because the worker's path format
/// isn't known yet, and a TEMPLATE-scope path reaching a host-scope
/// symbol table is unresolved too ([`unresolve_template_paths`]; see
/// specs/model/validation.md § Path Format).
#[derive(Clone)]
pub(super) struct FsEval<'a> {
    /// `EXPR`: an interpolation may be any expression. Without it, each
    /// interpolation is a `<ValueReference>`, a bare dotted name
    /// (Template Schemas §7.3).
    expr: bool,
    profile: openjd_expr::ExprProfile,
    lib: std::sync::Arc<FunctionLibrary>,
    memory_limit: Option<usize>,
    operation_limit: Option<usize>,
    /// With `CONTROL_FLOW`, where the format strings this evaluates sit, so
    /// that a `Steps.*`, `Loop.*`, or `RawLoop.*` reference that is not
    /// available gets a specific message (see [`control_flow_ref_errors`])
    /// instead of EXPR's generic one. `None` without `CONTROL_FLOW`, and in
    /// the job-creation re-checks, which only see templates that passed
    /// this check.
    steps: Option<StepsRefContext<'a>>,
    /// With `CONTROL_FLOW`, the `let` bindings in scope that read a
    /// `Steps.*` value of type `T?`, for the null-discard warning (see
    /// [`check_null_discard`]). `None` where no `let` binding is in scope.
    nullable_lets: Option<&'a NullableLets>,
}

impl<'a> FsEval<'a> {
    /// The evaluator for `ctx`'s profile in `host_context`: `None` for
    /// template scope, `Unresolved` for session and task scopes, where host
    /// functions such as `apply_path_mapping` type-check.
    fn new(ctx: &ValidationContext, host_context: openjd_expr::HostContext) -> Self {
        let profile = ctx.profile.to_expr_profile(host_context);
        Self {
            expr: ctx.profile.has_extension(ModelExtension::Expr),
            lib: FunctionLibrary::for_profile(&profile),
            profile,
            memory_limit: ctx.caller_limits.max_eval_memory_bytes,
            operation_limit: ctx.caller_limits.max_eval_operations,
            steps: None,
            nullable_lets: None,
        }
    }

    /// This evaluator, checking `Steps.*` references against `steps`.
    fn with_steps(&self, steps: Option<StepsRefContext<'a>>) -> Self {
        Self {
            steps,
            ..self.clone()
        }
    }

    /// This evaluator, with `lets` as the `let` bindings in scope that read
    /// a `Steps.*` value of type `T?`.
    fn with_nullable_lets<'b>(&self, lets: Option<&'b NullableLets>) -> FsEval<'b>
    where
        'a: 'b,
    {
        FsEval {
            nullable_lets: lets,
            ..self.clone()
        }
    }

    /// Whether this evaluator checks `Steps.*` references: pass 8 with
    /// `CONTROL_FLOW`.
    pub(super) fn checks_steps(&self) -> bool {
        self.steps.is_some()
    }

    /// The `let` bindings in scope that read a `Steps.*` value of type `T?`.
    pub(super) fn nullable_lets(&self) -> Option<&'a NullableLets> {
        self.nullable_lets
    }

    /// Evaluate one parsed expression against `symtab`, with this
    /// evaluator's library and budgets, the POSIX path format, and no
    /// target type.
    pub(super) fn evaluate(
        &self,
        parsed: &ParsedExpression,
        symtab: &SymbolTable,
    ) -> Result<ExprValue, openjd_expr::ExpressionError> {
        self.budgeted(parsed.with_library(&self.lib))
            .evaluate(&[symtab])
    }

    /// The `Steps.*` errors for `symbols`, empty when no check applies.
    fn steps_errors<'s>(&self, symbols: impl IntoIterator<Item = &'s String>) -> Vec<String> {
        match &self.steps {
            Some(ctx) => control_flow_ref_errors(symbols, ctx),
            None => Vec::new(),
        }
    }

    /// Evaluation options matching how the field will later resolve,
    /// with this scope's library and the caller budgets applied.
    fn options<'b>(
        &'b self,
        target: Option<&'b openjd_expr::ExprType>,
    ) -> openjd_expr::FormatStringOptions<'b> {
        let mut opts = openjd_expr::FormatStringOptions::new()
            .with_library(&*self.lib)
            .with_path_format(PathFormat::Posix);
        if let Some(t) = target {
            opts = opts.with_target_type(t);
        }
        if let Some(m) = self.memory_limit {
            opts = opts.with_memory_limit(m);
        }
        if let Some(o) = self.operation_limit {
            opts = opts.with_operation_limit(o);
        }
        opts
    }

    /// Apply the caller budgets and the POSIX path format (see the
    /// struct docs) to a raw [`openjd_expr::EvalBuilder`] — for the
    /// evaluation sites (let bindings) that parse expressions
    /// directly rather than resolving a `FormatString`.
    fn budgeted<'b>(
        &self,
        mut builder: openjd_expr::EvalBuilder<'b>,
    ) -> openjd_expr::EvalBuilder<'b> {
        builder = builder.with_path_format(PathFormat::Posix);
        if let Some(m) = self.memory_limit {
            builder = builder.with_memory_limit(m);
        }
        if let Some(o) = self.operation_limit {
            builder = builder.with_operation_limit(o);
        }
        builder
    }
}

/// Validate a format string against a symbol table, reporting errors at the given path.
fn validate_fs(
    fs: &FormatString,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    validate_fs_with(fs, symtab, ev, path, None, errors);
}

/// Validate the format strings in an INT or CHUNK[INT] `range` at
/// `range_path`: the whole-field `<IntRangeExpr>`, or each
/// `<TaskParameterStringValue>` element of an `<IntRangeList>` (Template
/// Schemas §3.4.1.1) at `range_path[k]`. A list element is checked with
/// `item_constraint`, which carries the target `resolve_int_range` resolves
/// it with (none without EXPR). The expression has no target:
/// `resolve_int_range` evaluates it untyped and then, failing a range or
/// list result, resolves it to a string. Literal elements were checked at
/// decode.
fn validate_int_range_fs(
    range: &crate::template::IntRange,
    item_constraint: Option<&ResolvedConstraint<'_>>,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    range_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    match range {
        crate::template::IntRange::Expression(expr) => {
            validate_fs(expr, symtab, ev, range_path, errors);
        }
        crate::template::IntRange::List(items) => {
            for (k, item) in items.iter().enumerate() {
                if let crate::template::IntOrFormatString::FormatString(fs) = item {
                    validate_fs_with(
                        fs,
                        symtab,
                        ev,
                        &path_index(range_path, k),
                        item_constraint,
                        errors,
                    );
                }
            }
        }
    }
}

/// A `hostRequirements` capability name whose value template validation
/// knows: a literal, or a format string that is fully static.
struct KnownCapabilityName {
    name: String,
    /// Structure already checked a literal name, including its uniqueness
    /// against the other literal names.
    literal: bool,
}

/// The value of a capability name, when template validation knows it. `sr`
/// is what [`validate_fs_with`] returned for the name.
fn known_capability_name(
    name: &FormatString,
    sr: Option<&openjd_expr::StaticResolution>,
) -> Option<KnownCapabilityName> {
    if name.is_literal() {
        return Some(KnownCapabilityName {
            name: name.raw().to_string(),
            literal: true,
        });
    }
    match sr?.resolved_value.as_ref()? {
        ExprValue::Null => None,
        v => Some(KnownCapabilityName {
            name: v.to_display_string(),
            literal: false,
        }),
    }
}

/// Check the §3.3 constraint that no two amounts, and no two attributes,
/// have the same resolved name, for the names template validation knows.
///
/// Structure reports a literal name that repeats an earlier literal name
/// it compared (entries marked `literal`), so an entry is reported here
/// when it repeats an earlier known name and structure did not already
/// report it: each entry is reported at most once. A name that is not
/// known yet, or a requirement that may be discarded (`None` here), is
/// compared at job creation. Comparison is case-insensitive, and the
/// message matches the one for literal names.
fn check_known_names_unique(
    known: &[Option<KnownCapabilityName>],
    kind: helpers::CapabilityKind,
    list_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let mut seen: Vec<(String, bool)> = Vec::new();
    for (index, k) in known.iter().enumerate() {
        let Some(k) = k else { continue };
        let lower = k.name.to_lowercase();
        let matches = |literal: Option<bool>| {
            seen.iter()
                .any(|(name, l)| *name == lower && literal.is_none_or(|want| *l == want))
        };
        // Structure has already reported a literal name that repeats an
        // earlier literal one, so it is reported here only when it repeats
        // a name structure did not compare.
        let reported_by_structure = k.literal && matches(Some(true));
        if !reported_by_structure && matches(None) {
            errors.add(
                &path_index(list_path, index),
                format!("duplicate {} name '{}'.", kind.noun(), k.name),
            );
        }
        seen.push((lower, k.literal));
    }
}

/// Apply the standard-capability checks on an attribute's literal values
/// when its name is fully static.
///
/// Structure applies these for a literal name and cannot see a static one,
/// and the `AttributeValue` constraint skips literal values. The checks are
/// the ones job creation runs on the resolved values: membership in the
/// standard capability's allowed values, and the single-valued `allOf`
/// rule. A static name that is not a standard capability needs nothing
/// here, since structure already checked the literal values' pattern.
fn check_values_for_static_name(
    capability_name: &str,
    attr: &AttributeRequirement,
    standard: &[(&str, &[&str])],
    attr_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let lower = capability_name.to_lowercase();
    if !standard.iter().any(|(name, _)| *name == lower) {
        return;
    }
    for (field, vals) in [("anyOf", &attr.any_of), ("allOf", &attr.all_of)] {
        let items = vals
            .as_ref()
            .and_then(AttributeValues::as_list)
            .unwrap_or(&[]);
        for (k, v) in items.iter().enumerate() {
            if !v.is_literal() {
                continue;
            }
            if let Err(message) = crate::capabilities::validate_attribute_capability_value(
                capability_name,
                v.raw(),
                standard,
            ) {
                errors.add(&path_index(&path_field(attr_path, field), k), message);
            }
        }
    }
    helpers::check_single_valued_all_of(
        capability_name,
        attr.all_of.as_ref().and_then(AttributeValues::as_list),
        attr_path,
        errors,
    );
}

/// [`validate_fs`] plus a spec-mandated resolved-value constraint
/// (see the Spec-Mandated Resolved-Value Constraints section of
/// `specs/model/validation.md`), applied to the
/// [`openjd_expr::StaticResolution`] the validation already computes.
///
/// Without `EXPR`, an interpolation that is more than a bare dotted name
/// is reported first (Template Schemas §7.3). Every format string field
/// except a whole-field STRING, PATH or FLOAT `range` (which needs `EXPR`
/// whatever it holds, see `validate_parameter_space`) is checked here, so
/// this is the one place that rule is applied.
///
/// Returns that resolution, so a caller can apply checks that span more
/// than one field — such as the uniqueness of `hostRequirements` names —
/// to the values that are fully static. `None` for a literal (its raw text
/// is its value) or when the expressions fail to validate.
fn validate_fs_with(
    fs: &FormatString,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    constraint: Option<&ResolvedConstraint<'_>>,
    errors: &mut ValidationErrors,
) -> Option<openjd_expr::StaticResolution> {
    let whole = constraint.map_or(
        WholeFieldNull::NotDiscarded,
        ResolvedConstraint::whole_field_null,
    );
    validate_fs_at(fs, symtab, ev, path, constraint, whole, errors)
}

/// [`validate_fs_with`] for a field whose whole-field `null` is `whole`
/// rather than what `constraint` implies, because the field has no
/// constraint unless the caller caps its length: an action `args` element
/// (a list item), and an action `command` or embedded-file `data` (whose
/// `null` becomes the empty string). With `CONTROL_FLOW` it also explains
/// each `Steps.*`, `Loop.*`, or `RawLoop.*` reference the field may not
/// read, and applies RFC 0011's null-discard warning
/// ([`check_null_discard`]).
fn validate_fs_at(
    fs: &FormatString,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    constraint: Option<&ResolvedConstraint<'_>>,
    whole: WholeFieldNull,
    errors: &mut ValidationErrors,
) -> Option<openjd_expr::StaticResolution> {
    if fs.is_literal() {
        // Spec-mandated constraints are covered for literal fields by the
        // raw-text passes (structure/limits) — raw text and resolved value
        // coincide, so re-checking here would double-report. The opt-in
        // caps have no raw-text pass, and a literal is the one case where
        // the resolved value is known exactly: one argv entry / one data
        // blob of exactly the raw text.
        if let Some(
            ResolvedConstraint::ResolvedString { max_len }
            | ResolvedConstraint::ArgListItem { max_len },
        ) = constraint
        {
            let n = fs.raw().chars().count();
            if n > *max_len {
                errors.add(
                    path,
                    format!("is {n} characters, exceeding the maximum of {max_len}."),
                );
            }
        }
        return None;
    }
    if !ev.expr && fs.has_complex_expressions() {
        errors.add(path, COMPLEX_EXPRESSION_REQUIRES_EXPR);
    }
    // `Steps.*` references that are not available are explained one by
    // one, and the field is not evaluated: evaluating it would only add
    // EXPR's generic "Undefined variable" for the same reference.
    let steps_errors = ev.steps_errors(&fs.accessed_symbols());
    if !steps_errors.is_empty() {
        for message in steps_errors {
            errors.add(path, message);
        }
        return None;
    }
    check_null_discard(fs, symtab, ev, path, whole, errors);
    let target = constraint.and_then(ResolvedConstraint::target_type);
    let deferred = matches!(constraint, Some(ResolvedConstraint::Deferred(_)));
    match fs.validate_expressions(symtab, &ev.options(target.as_ref())) {
        Ok(sr) => {
            if let Some(c) = constraint {
                c.check(&sr, fs, path, errors);
            }
            Some(sr)
        }
        Err(e) => {
            if !deferred
                || e.expression_error
                    .as_deref()
                    .is_none_or(openjd_expr::ExpressionError::is_independent_of_values)
            {
                add_fs_validation_error(&e, path, errors);
            }
            None
        }
    }
}

/// Report a failed [`FormatString::validate_expressions`] at `path`, with
/// one diagnostic span per sub-error (or one covering the interpolation).
fn add_fs_validation_error(
    e: &openjd_expr::FormatStringValidationError,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let mut spans = Vec::new();
    if let Some(ref expr_err) = e.expression_error {
        // A compound error (e.g., if/else both branches fail): one span per
        // sub-error.
        for sub in expr_err.sub_errors() {
            if let (Some(expr), Some(col), Some(end_col)) =
                (sub.expr(), sub.col_offset(), sub.end_col_offset())
            {
                spans.push(crate::error::DiagnosticSpan {
                    summary: sub.message(),
                    source: expr.to_string(),
                    start: col,
                    end: end_col,
                    caret: sub.caret_offset().unwrap_or(0),
                });
            }
        }
    }
    // Fallback: single span covering the whole interpolation
    if spans.is_empty() {
        spans.push(crate::error::DiagnosticSpan {
            summary: e.message.clone(),
            source: e.input.clone(),
            start: e.start,
            end: e.end,
            caret: 0,
        });
    }
    let summary = if let Some(ref expr_err) = e.expression_error {
        expr_err.message()
    } else {
        e.message.clone()
    };
    let detail = crate::error::ErrorDetail { summary, spans };
    errors.add_with_detail(
        path,
        format!(
            "Failed to parse interpolation expression at [{}, {}]. {}",
            e.start, e.end, e.message
        ),
        detail,
    );
}

/// Pass-8 checks for one step script (§3.5), rooted at `script_path`:
/// script-level `let` bindings (evaluated into `task_symtab`, the Step's
/// task scope), the body ([`validate_step_script_body`]), and
/// comprehension-variable rules against the Step and script `let` names.
/// `step_lets` are the Step's `let` bindings and `step_template_symtab` its
/// template scope. The names are taken from the bindings where they are
/// needed and dropped, so they are not held while the body is checked.
///
/// Shared by the authored `script` field and the desugared SimpleAction
/// forms (§8); the latter run it into a scratch collection rooted at `[]`
/// and re-root the paths onto the sugar field via
/// [`SimpleActionKind::remap_desugared_path`].
fn validate_step_script(
    f: &FsCtx<'_>,
    script: &StepScript,
    script_path: &[PathElement],
    step_lets: Option<&[String]>,
    task_symtab: &mut SymbolTable,
    step_template_symtab: &SymbolTable,
    errors: &mut ValidationErrors,
) {
    // Script-level `let` bindings are in task scope. `Task.File.*` is in
    // it: a Session allocates the files before it evaluates `let`. The
    // enclosing names are collected only when there are bindings to check.
    if let Some(bindings) = &script.let_bindings {
        f.validate_lets(
            Some(bindings),
            &path_field(script_path, "let"),
            &let_names(step_lets),
            task_symtab,
            &f.host,
            errors,
        );
    }
    // The script's `let` bindings, and the Step's, that read a `Steps.*`
    // value of type `T?` (the null-discard warning).
    let script_lets = nullable_lets(
        script
            .let_bindings
            .as_deref()
            .filter(|_| f.expr && f.host.checks_steps()),
        &f.host.profile,
        task_symtab,
        f.host.nullable_lets(),
    );
    let f = &f.with_host_lets(&script_lets);
    validate_step_script_body(
        f,
        script,
        task_symtab,
        step_template_symtab,
        script_path,
        errors,
    );
    if !f.expr {
        return;
    }
    let action_path = path_field(&path_field(script_path, "actions"), "onRun");
    let mut all_let_names = let_names(step_lets);
    all_let_names.extend(let_names(script.let_bindings.as_deref()));
    if all_let_names.is_empty() {
        return;
    }
    let action = &script.actions.on_run;
    if let Err(e) = action.command.validate_comprehension_vars(&all_let_names) {
        errors.add(&path_field(&action_path, "command"), e.to_string());
    }
    let args_path = path_field(&action_path, "args");
    for (j, arg) in action.args.iter().flatten().enumerate() {
        if let Err(e) = arg.validate_comprehension_vars(&all_let_names) {
            errors.add(&path_index(&args_path, j), e.to_string());
        }
    }
    // Embedded-file `data` sees the same `let` names as `args` (a
    // SimpleAction's `script` desugars to it).
    let files_path = path_field(script_path, "embeddedFiles");
    for (j, file) in script.embedded_files.iter().flatten().enumerate() {
        if let Some(data) = &file.data {
            if let Err(e) = data.validate_comprehension_vars(&all_let_names) {
                errors.add(
                    &path_field(&path_index(&files_path, j), "data"),
                    e.to_string(),
                );
            }
        }
    }
}

/// The format strings of a step script's body at `script_path`: the
/// `onRun` action's `command` and `args` in `symtab`, its task scope, its
/// `timeout` and `cancelation` in `template_symtab`, the Step's template
/// scope, and each embedded file's `data` in `symtab`. Pass 8 and job
/// creation's re-check ([`check_carried_forward_step_script`]) both run it.
fn validate_step_script_body(
    f: &FsCtx<'_>,
    script: &StepScript,
    symtab: &SymbolTable,
    template_symtab: &SymbolTable,
    script_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let action_path = path_field(&path_field(script_path, "actions"), "onRun");
    let action = &script.actions.on_run;
    let max_arg_len = f.ctx.caller_limits.max_resolved_arg_len;
    validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
    // `timeout` and `notifyPeriodInSeconds` are plain `@fmtstring`, resolved
    // at job creation before any Session exists, so they are in template
    // scope: no `Session.*`, `Task.*`, `Env.File.*`, or host functions.
    validate_action_timing_fs(action, template_symtab, &f.template, &action_path, errors);
    check_embedded_files_data(
        f,
        script.embedded_files.as_deref(),
        symtab,
        script_path,
        errors,
    );
}

/// Validate an action's template-scope numeric/enum fields: `timeout`
/// against [`TIMEOUT_CONSTRAINT`], and the cancelation's deferred `mode`
/// ([`ResolvedConstraint::CancelationMode`]) and `notifyPeriodInSeconds`
/// ([`NOTIFY_PERIOD_CONSTRAINT`]) — the latter two reported at the
/// `cancelation` path. `symtab`/`ev` are the template scope (plus the
/// unresolved `WrappedAction.*` scope for an RFC 0008 wrap hook).
///
/// Shared by pass 8 and the job-creation re-check, so the constraints,
/// target types, paths, and messages cannot drift between the stages.
fn validate_action_timing_fs(
    action: &Action,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    action_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if let Some(timeout) = &action.timeout {
        validate_fs_with(
            timeout,
            symtab,
            ev,
            &path_field(action_path, "timeout"),
            Some(&TIMEOUT_CONSTRAINT),
            errors,
        );
    }
    let (mode_fs, notify_fs) = match &action.cancelation {
        Some(CancelationMode::NotifyThenTerminate {
            notify_period_in_seconds,
        }) => (None, notify_period_in_seconds.as_ref()),
        Some(CancelationMode::DeferredMode {
            mode,
            notify_period_in_seconds,
        }) => (Some(mode), notify_period_in_seconds.as_ref()),
        _ => (None, None),
    };
    if let Some(mode) = mode_fs {
        validate_fs_with(
            mode,
            symtab,
            ev,
            &path_field(action_path, "cancelation"),
            Some(&ResolvedConstraint::CancelationMode),
            errors,
        );
    }
    if let Some(notify) = notify_fs {
        validate_fs_with(
            notify,
            symtab,
            ev,
            &path_field(action_path, "cancelation"),
            Some(&NOTIFY_PERIOD_CONSTRAINT),
            errors,
        );
    }
}

/// [`validate_action_timing_fs`] for every action of an environment
/// script. On the plain lifecycle actions (`onEnter`/`onExit`) these
/// fields resolve at job creation, before any session exists, so they
/// validate against the template-scope `template_symtab`. On the RFC 0008
/// wrap hooks they resolve at run time with the `WrappedAction.*`
/// variables seeded — that is what makes round-trip forwarding
/// (`timeout: "{{WrappedAction.Timeout}}"`,
/// `mode: "{{WrappedAction.Cancelation.Mode}}"`) possible — so they see
/// that scope too, unresolved.
fn validate_env_actions_timing_fs(
    script: &EnvironmentScript,
    template_symtab: &SymbolTable,
    template_ev: &FsEval<'_>,
    actions_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let wrap_hook_names: [&str; 3] = ["onWrapEnvEnter", "onWrapTaskRun", "onWrapEnvExit"];
    for (name, action) in script.actions.iter_named() {
        let action_path = path_field(actions_path, name);
        let scoped_symtab: SymbolTable;
        let field_symtab: &SymbolTable = if wrap_hook_names.contains(&name) {
            let mut st = template_symtab.clone();
            add_wrapped_action_scope(&mut st);
            scoped_symtab = st;
            &scoped_symtab
        } else {
            template_symtab
        };
        validate_action_timing_fs(action, field_symtab, template_ev, &action_path, errors);
    }
}

/// Validate a format string in an action (command + args). When the
/// caller opted into `CallerLimits::max_resolved_arg_len`, the resolved
/// command string and each argv entry the args produce are bounded by it
/// (§5.1/§5.2 set no spec maximum — see the `ResolvedString` /
/// `ArgListItem` constraint docs).
fn validate_action_fs(
    action: &Action,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    action_path: &[PathElement],
    max_resolved_arg_len: Option<usize>,
    errors: &mut ValidationErrors,
) {
    let command_constraint =
        max_resolved_arg_len.map(|max_len| ResolvedConstraint::ResolvedString { max_len });
    let arg_constraint =
        max_resolved_arg_len.map(|max_len| ResolvedConstraint::ArgListItem { max_len });
    validate_fs_at(
        &action.command,
        symtab,
        ev,
        &path_field(action_path, "command"),
        command_constraint.as_ref(),
        WholeFieldNull::BecomesEmptyString,
        errors,
    );
    if let Some(args) = &action.args {
        let args_path = path_field(action_path, "args");
        for (j, arg) in args.iter().enumerate() {
            // An `args` element is a list item whether or not the caller
            // caps its length (Expression Language §1.3.2).
            validate_fs_at(
                arg,
                symtab,
                ev,
                &path_index(&args_path, j),
                arg_constraint.as_ref(),
                WholeFieldNull::SkipsListItem,
                errors,
            );
        }
    }
}

// ── Job-creation resolved-value checks ──────────────────────────────
//
// `create_job` carries the session/task-scope format strings — action
// `command`/`args`, environment `variables` values, embedded-file
// `data` — forward unresolved (only a worker host can bind `Session.*`
// / `Task.*` / `Env.File.*`), along with action `timeout` /
// `cancelation`, which are template scope but also resolve on the
// worker. Of the spec's three processing stages
// (Template Schemas §7.4: template validation, job creation, task
// execution on the worker host), job creation is the first at which
// `Param.*` / `RawParam.*` have real values. The functions below
// re-run exactly the resolved-value checks pass 8 applies to those
// fields (and to the `let` bindings feeding them), against symbol
// tables with the parameters bound: a violation
// pass 8 could only lower-bound becomes decidable at job creation, and
// fails at submission instead of on every worker.
//
// Both walk the *template* types (the fields are carried forward
// as-is), report at the same field paths as pass 8, and evaluate under
// the same caller budgets (`FsEval`).

/// Job-creation resolved-value checks for a step script: the body pass 8
/// checks ([`validate_step_script_body`]), in pass 8's order.
///
/// `symtab` is the task-scope check table: concrete `Param.*` /
/// `RawParam.*` / `Job.Name` / `Step.Name` / `let` bindings, with
/// `Unresolved` placeholders for `Session.*`, `Task.*`, and PATH
/// `Param.*`. `template_symtab` is the step's template-scope table
/// (concrete `Param.*` minus PATH, `RawParam.*`, `Job.Name`,
/// `Step.Name`, step-level `let` bindings) that `timeout` /
/// `cancelation` resolve against, as at pass 8.
pub(crate) fn check_carried_forward_step_script(
    script: &StepScript,
    symtab: &SymbolTable,
    template_symtab: &SymbolTable,
    ctx: &ValidationContext,
    script_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let f = FsCtx::new(ctx, None);
    validate_step_script_body(&f, script, symtab, template_symtab, script_path, errors);
}

/// Job-creation resolved-value checks for an environment (job-level or
/// step-level): the body pass 8 checks ([`validate_env_body`]), in pass 8's
/// order.
///
/// `symtab` is the session-scope check table: concrete `Param.*` /
/// `RawParam.*` / `Job.Name` (and `Step.Name` for step environments) /
/// `let` bindings, with `Unresolved` placeholders for `Session.*`,
/// `Env.File.*`, and PATH `Param.*`. `template_symtab` is the
/// template-scope table `timeout` / `cancelation` resolve against (the
/// job's table for a job environment, the step's for a step environment),
/// as at pass 8.
pub(crate) fn check_carried_forward_environment(
    env: &Environment,
    symtab: &SymbolTable,
    template_symtab: &SymbolTable,
    ctx: &ValidationContext,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let f = FsCtx::new(ctx, None);
    validate_env_body(&f, env, symtab, template_symtab, path, errors);
}

/// Each embedded file's `data` in `symtab` against the opt-in
/// `CallerLimits::max_resolved_data_len` cap (`filename` is a plain string
/// per the 2023-09 schema: no format-string check).
fn check_embedded_files_data(
    f: &FsCtx<'_>,
    files: Option<&[EmbeddedFile]>,
    symtab: &SymbolTable,
    script_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let files_path = path_field(script_path, "embeddedFiles");
    let data_constraint = f
        .ctx
        .caller_limits
        .max_resolved_data_len
        .map(|max_len| ResolvedConstraint::ResolvedString { max_len });
    for (j, file) in files.into_iter().flatten().enumerate() {
        let Some(data) = &file.data else { continue };
        let data_path = path_field(&path_index(&files_path, j), "data");
        validate_fs_at(
            data,
            symtab,
            &f.host,
            &data_path,
            data_constraint.as_ref(),
            WholeFieldNull::BecomesEmptyString,
            errors,
        );
    }
}

/// The standard capability tables a `hostRequirements` check needs
/// (§3.3.1.1, §3.3.2.1, §3.3.2.2), for the document's profile.
#[derive(Clone)]
struct HostRequirementsStandards {
    amounts: &'static [&'static str],
    attribute_names: Vec<&'static str>,
    attributes: &'static [(&'static str, &'static [&'static str])],
    /// The values the format strings resolve to here are checked: always,
    /// except for a Job Environment's in a Job Template that lists
    /// `CONTROL_FLOW` when a Step not known to be enabled may enter it and no
    /// Step known to be enabled certainly enters it
    /// ([`job_environment_value_deferred`]). RFC 0011 `<Environment>` item 3
    /// ("Before Job creation") resolves an Environment's `hostRequirements`
    /// per Step, so such values are checked here only as values job
    /// creation may not evaluate ([`ResolvedConstraint::Deferred`]).
    values_checked: bool,
}

impl HostRequirementsStandards {
    /// `c`, or [`ResolvedConstraint::Deferred`] of it when the values are
    /// not checked here.
    fn constraint<'c>(&self, c: &'c ResolvedConstraint<'c>) -> ResolvedConstraint<'c> {
        if self.values_checked {
            c.clone()
        } else {
            ResolvedConstraint::Deferred(c)
        }
    }
}

/// Whether a list item of an attribute's `anyOf` or `allOf` is known to
/// add no values to the list: its static value is `null`, which is
/// skipped, or an empty list, which flattens to nothing (§3.3.2).
fn resolves_to_no_values(sr: &openjd_expr::StaticResolution) -> bool {
    match &sr.resolved_value {
        Some(ExprValue::Null) => true,
        Some(v) => v.list_len() == Some(0),
        None => false,
    }
}

/// How many values a list item of an `anyOf` or `allOf` written as one
/// expression is known to add (§3.3.2): none for `null` or an unknown
/// value, a list's length, and one for any other value.
fn known_value_count(sr: &openjd_expr::StaticResolution) -> usize {
    match &sr.resolved_value {
        None | Some(ExprValue::Null) => 0,
        Some(v) => v.list_len().unwrap_or(1),
    }
}

/// An amount bound's value when it is known here, and whether it is
/// literal: a literal, or a static value, whose text parses as a finite
/// number, as [`check_float`] and job creation read it. A static value is
/// a `float` for a bound that is one expression, and a string for text
/// with interpolations (`'{{5}}.5'`).
fn known_amount_bound(
    fs: &FormatString,
    sr: Option<&openjd_expr::StaticResolution>,
) -> Option<(f64, bool)> {
    let (text, literal) = if fs.is_literal() {
        (fs.raw().to_string(), true)
    } else {
        (static_text(sr?)?, false)
    };
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| (v, literal))
}

/// Whether a field that resolved as `sr` is certainly present after
/// resolution, whatever the unknown values are (§7.6 rule 6): a literal
/// (`sr` is `None` for one), a fully static value that is not `null`, or
/// an expression whose static type cannot be `null`. That type is the one
/// after coercion to the field's target type (`float?` for an amount
/// bound, `list[string]?` for `anyOf`/`allOf`), which is a member of the
/// target or a union of them, so a union holds `nulltype`. Any other type
/// (`any`, an unresolved or variable type) may be `null` too, so an early
/// duplicate error is never reported on a guess.
fn certainly_present(fs: &FormatString, sr: Option<&openjd_expr::StaticResolution>) -> bool {
    use openjd_expr::TypeCode;
    fs.is_literal()
        || sr.is_some_and(|sr| match &sr.resolved_value {
            Some(v) => !matches!(v, ExprValue::Null),
            None => matches!(
                sr.resolved_type.code(),
                TypeCode::Bool
                    | TypeCode::Int
                    | TypeCode::Float
                    | TypeCode::String
                    | TypeCode::Path
                    | TypeCode::List
                    | TypeCode::RangeExpr
            ),
        })
}

/// Whether every value of static type `t` is a list that cannot be a valid
/// `anyOf` or `allOf`: its elements are numbers, whose string forms start
/// with a digit or a sign and so are never an `<AttributeCapabilityValue>`
/// (§3.3.2.2), or it is empty, which is an error too. That is a list, or a
/// choice of lists, whose element types are only `int`, `float`, and
/// `nulltype` (an empty or possibly empty list), with at least one number,
/// so `[]` alone is left to the empty-list check. A type that admits
/// `null` or any other kind of value can still resolve to something valid.
fn never_valid_attribute_list(t: &ExprType) -> bool {
    use openjd_expr::TypeCode;
    fn element_codes(t: &ExprType, out: &mut Vec<TypeCode>) {
        match t.code() {
            TypeCode::Union => t.params().iter().for_each(|p| element_codes(p, out)),
            code => out.push(code),
        }
    }
    let members: Vec<&ExprType> = if t.code() == TypeCode::Union {
        t.params().iter().collect()
    } else {
        vec![t]
    };
    let mut codes = Vec::new();
    for m in members {
        let Some(element) = m.params().first().filter(|_| m.code() == TypeCode::List) else {
            return false;
        };
        element_codes(element, &mut codes);
    }
    codes
        .iter()
        .all(|c| matches!(c, TypeCode::Int | TypeCode::Float | TypeCode::NullType))
        && codes
            .iter()
            .any(|c| matches!(c, TypeCode::Int | TypeCode::Float))
}

/// Whether no value of static type `t` can be a valid `anyOf` or `allOf`
/// written as one expression, because each is a list of lists: `t` is a
/// list whose elements are lists of scalars (`list[list[string]]`), or a
/// choice of such lists and the empty list's type `list[nulltype]`, with at
/// least one list of lists. Job creation coerces the value to
/// `list[string]?` when it resolves the field, and fails on every such
/// value: a list of lists does not coerce to a list of strings, and an
/// empty list is an empty `anyOf` or `allOf`. The type-level coercion
/// allows any list to a list, because the empty list converts to every list
/// type, so a check with the target passes it. A list item is not checked
/// this way: one that resolves to an empty list flattens to no values,
/// which job creation accepts beside other items. A deeper list is left
/// alone too: job creation stops on it with a different error, that lists
/// nest at most 2 levels deep.
fn always_list_of_lists(t: &ExprType) -> bool {
    use openjd_expr::TypeCode;
    let is_list = |m: &ExprType| m.code() == TypeCode::List;
    let element = |m: &ExprType| m.params().first().cloned();
    let is_list_of_lists = |m: &ExprType| {
        is_list(m)
            && element(m)
                .is_some_and(|e| is_list(&e) && element(&e).is_some_and(|inner| !is_list(&inner)))
    };
    let is_empty_list =
        |m: &ExprType| is_list(m) && element(m).is_some_and(|e| e.code() == TypeCode::NullType);
    let members: Vec<&ExprType> = if t.code() == TypeCode::Union {
        t.params().iter().collect()
    } else {
        vec![t]
    };
    members
        .iter()
        .all(|m| is_list_of_lists(m) || is_empty_list(m))
        && members.iter().any(|m| is_list_of_lists(m))
}

/// Report at `path` that `fs`, one `{{ }}` expression of static type
/// `own`, cannot be coerced to `target`: openjd-expr's coercion message
/// ("Cannot coerce list[list[string]] to list[string]?", built in
/// `ExprValue::coerce` and `ExprValue::coerce_unresolved`, whose wording
/// this copies), with the expression and a caret under all of it, in the form
/// of any other failed format string at template validation.
fn add_coercion_error(
    fs: &FormatString,
    own: &ExprType,
    target: &ExprType,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let raw = fs.raw();
    let (Some(start), Some(close)) = (raw.find("{{"), raw.rfind("}}")) else {
        return;
    };
    let expr = raw[start + 2..close].trim();
    let error = openjd_expr::ExpressionError::new(format!("Cannot coerce {own} to {target}"))
        .with_span(expr, 0, expr.len());
    let e = openjd_expr::FormatStringValidationError {
        message: error.to_string(),
        input: raw.to_string(),
        start,
        end: close + 2,
        expression_error: Some(Box::new(error)),
    };
    add_fs_validation_error(&e, path, errors);
}

/// Pass-8 checks of an attribute's `anyOf` or `allOf` written as one
/// expression (`ENV_PARAMS`, §3.3.2) at `field_path`: the expression's
/// static type is checked against `list[string]?`, a fully static result
/// as [`ResolvedConstraint::AttributeValueList`] describes, and, as an
/// openjd-rs choice, a list whose element type is `int` or `float`
/// ([`never_valid_attribute_list`]) is rejected here rather than at job
/// creation, as the only error for it. A list of lists, or a choice of
/// lists of lists and the empty list ([`always_list_of_lists`]), is
/// rejected with job creation's coercion message, for a Step's
/// `hostRequirements` and an Environment's alike. Job creation resolves
/// each for every Job: a Step's for the Step, and an Environment's for
/// the Steps whose Sessions enter it and the Steps for which it is
/// superseded, or, when that is no Step, once for the Job (§4
/// `<Environment>` items 5 and 7, §7.4.1 step 8, from
/// openjd-specifications#243). It fails for every value of the parameters
/// the expression reads, so §7.6 rule 6 lets template validation report
/// it. Returns the static resolution, or `None` when the expression failed
/// to validate or is such a list.
fn validate_attribute_values_expression(
    fs: &FormatString,
    hr_symtab: &SymbolTable,
    template_ev: &FsEval<'_>,
    field_path: &[PathElement],
    constraint: &ResolvedConstraint<'_>,
    errors: &mut ValidationErrors,
) -> Option<openjd_expr::StaticResolution> {
    // The target type converts `int` and `float` elements to strings, so
    // the expression's own type comes from a check without it. One that
    // fails here fails with the target too, and is reported below.
    if let Ok(own) = fs.validate_expressions(hr_symtab, &template_ev.options(None)) {
        if always_list_of_lists(&own.resolved_type) {
            if let Some(target) = constraint.target_type() {
                add_coercion_error(fs, &own.resolved_type, &target, field_path, errors);
            }
            return None;
        }
        if never_valid_attribute_list(&own.resolved_type) {
            // The one error for the cause; the per-element checks would
            // only repeat it for each element of a static list.
            errors.add(
                field_path,
                format!(
                    "resolves to a {}, whose elements can never be attribute values: a value \
                     must start with a letter or an underscore, and the string form of a number \
                     starts with a digit or a sign (Template Schemas §3.3.2.2).",
                    own.resolved_type
                ),
            );
            return None;
        }
    }
    validate_fs_with(
        fs,
        hr_symtab,
        template_ev,
        field_path,
        Some(constraint),
        errors,
    )
}

/// The name a requirement is compared under by [`check_known_names_unique`]:
/// none when it may be discarded (`kept` is false), and, when structure
/// did not compare it because its written form may be discarded
/// (`structure_skipped`) but its values here show it is kept, marked as
/// not literal so that it is compared with literal names too.
fn compared_name(
    known: Option<KnownCapabilityName>,
    kept: bool,
    structure_skipped: bool,
) -> Option<KnownCapabilityName> {
    let mut known = known.filter(|_| kept)?;
    if structure_skipped {
        known.literal = false;
    }
    Some(known)
}

/// Job creation's checks of an Environment's `hostRequirements` `hr` at
/// `hr_path` where some of the values they read are `unresolved[T]`
/// (`ENV_PARAMS`, Template Schemas §4 items 5 and 7): the pass-8 checks
/// ([`validate_host_requirements_fs`]) in `symtab`, under `ctx`, the
/// context of the Environment's document. Each concrete value is checked
/// as written, so an error is reported only where it holds whatever the
/// unresolved values are.
pub(crate) fn check_partially_resolved_host_requirements(
    ctx: &ValidationContext,
    hr: &HostRequirements,
    symtab: &SymbolTable,
    hr_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // Job creation compares the bounds and counts the attribute values
    // itself where they resolve whatever the unresolved values are
    // (`create_job::host_requirements::check_partially_resolved`), so the
    // whole-requirement checks of known values are not made here.
    validate_host_requirements_fs(
        &FsCtx::new(ctx, None),
        hr,
        symtab,
        hr_path,
        HostRequirementsRules {
            env_params: true,
            known_value_checks: false,
        },
        errors,
    );
}

/// Which rules [`validate_host_requirements_fs`] applies to one
/// `hostRequirements` object.
#[derive(Clone, Copy)]
struct HostRequirementsRules {
    /// The document lists `ENV_PARAMS`: a requirement that resolves to
    /// nothing is discarded, duplicates are counted among the rest (§3.3),
    /// `anyOf` and `allOf` may be one expression (§3.3.2), and the checks
    /// of a whole requirement's resolved values, an amount's `min` and
    /// `max` compared and an attribute's `anyOf` or `allOf` values
    /// counted, are made where the values they need are known here (§7.6
    /// rule 6).
    env_params: bool,
    /// Make the checks of known values. Job creation's check of an
    /// Environment's partially resolved `hostRequirements`
    /// ([`check_partially_resolved_host_requirements`]) makes them itself.
    known_value_checks: bool,
}

/// Pass-8 checks of one `hostRequirements` object (§3.3) at `hr_path`,
/// against `hr_symtab`, the scope its format strings resolve in: a Step's
/// (template scope, `Job.*` and `Step.Name` with `EXPR`, and the Step's
/// `let`), or an Environment's (`ENV_PARAMS` §7.3.2), under `rules`.
///
/// With [`HostRequirementsStandards::values_checked`] false, nothing that
/// depends on the resolved values is reported.
fn validate_host_requirements_fs(
    f: &FsCtx<'_>,
    hr: &HostRequirements,
    hr_symtab: &SymbolTable,
    hr_path: &[PathElement],
    rules: HostRequirementsRules,
    errors: &mut ValidationErrors,
) {
    let HostRequirementsRules {
        env_params,
        known_value_checks,
    } = rules;
    let template_ev = &f.template;
    let standards = &f.standards;
    let standard_amounts = f.standards.amounts;
    let standard_attr_names = &f.standards.attribute_names;
    let standard_attrs = f.standards.attributes;
    // The whole-requirement checks of known values, made with ENV_PARAMS,
    // and only where the resolved values are checked.
    let known_value_checks = env_params && known_value_checks && standards.values_checked;
    // §3.3.1.1 / §3.3.2.1: a capability name is `@fmtstring`, and its
    // constraints apply to the resolved name. The name's
    // expressions are checked against the symbols available when it
    // is resolved at job creation, and the `CapabilityName`
    // constraint runs the full name check when the name is fully
    // static. Structure checks literal names, and job creation
    // checks the resolved name.
    if let Some(amounts) = &hr.amounts {
        let amounts_path = path_field(hr_path, "amounts");
        let name_constraint = ResolvedConstraint::CapabilityName {
            kind: helpers::CapabilityKind::Amount,
            standard: standard_amounts,
        };
        let mut known_names = Vec::with_capacity(amounts.len());
        for (j, amt) in amounts.iter().enumerate() {
            let amt_path = path_index(&amounts_path, j);
            let sr = validate_fs_with(
                &amt.name,
                hr_symtab,
                template_ev,
                &path_field(&amt_path, "name"),
                Some(&standards.constraint(&name_constraint)),
                errors,
            );
            let mut present = false;
            // Each bound's value when it is known here, and whether it
            // is literal.
            let mut known_bounds: [Option<(f64, bool)>; 2] = [None, None];
            for (b, (field, bound, positive, msg)) in [
                ("min", &amt.min, false, "must be non-negative."),
                ("max", &amt.max, true, "must be positive."),
            ]
            .into_iter()
            .enumerate()
            {
                if let Some(bound) = bound {
                    let bound_sr = validate_fs_with(
                        bound,
                        hr_symtab,
                        template_ev,
                        &path_field(&amt_path, field),
                        Some(&standards.constraint(&ResolvedConstraint::Float { positive, msg })),
                        errors,
                    );
                    present |= certainly_present(bound, bound_sr.as_ref());
                    known_bounds[b] = known_amount_bound(bound, bound_sr.as_ref());
                }
            }
            // §3.3.1: `min` <= `max`, when both are known here. Structure
            // checks two literals.
            if let [Some((min, min_literal)), Some((max, max_literal))] = known_bounds {
                if known_value_checks && !(min_literal && max_literal) && min > max {
                    errors.add(&amt_path, format!("min ({min}) > max ({max})."));
                }
            }
            // With ENV_PARAMS an amount whose bounds may both resolve to
            // `null` may be discarded, so it is not compared here (§3.3,
            // and §7.6 rule 6); job creation compares the amounts it keeps.
            let kept = !env_params || present;
            known_names.push(compared_name(
                known_capability_name(&amt.name, sr.as_ref()),
                kept,
                env_params && amt.is_nullable(),
            ));
        }
        if standards.values_checked {
            check_known_names_unique(
                &known_names,
                helpers::CapabilityKind::Amount,
                &amounts_path,
                errors,
            );
        }
    }
    if let Some(attrs) = &hr.attributes {
        let attrs_path = path_field(hr_path, "attributes");
        let name_constraint = ResolvedConstraint::CapabilityName {
            kind: helpers::CapabilityKind::Attribute,
            standard: standard_attr_names,
        };
        let mut known_names = Vec::with_capacity(attrs.len());
        for (j, attr) in attrs.iter().enumerate() {
            let attr_path = path_index(&attrs_path, j);
            let sr = validate_fs_with(
                &attr.name,
                hr_symtab,
                template_ev,
                &path_field(&attr_path, "name"),
                Some(&standards.constraint(&name_constraint)),
                errors,
            );
            let known = known_capability_name(&attr.name, sr.as_ref());
            // The values are checked against the name when it is
            // known here, and against the resolved name at job
            // creation otherwise.
            let capability_name = known
                .as_ref()
                .filter(|_| standards.values_checked)
                .map_or("", |k| k.name.as_str());
            if let Some(k) = known.as_ref().filter(|k| !k.literal) {
                if standards.values_checked {
                    check_values_for_static_name(&k.name, attr, standard_attrs, &attr_path, errors);
                }
            }
            let attr_constraint = ResolvedConstraint::AttributeValue {
                capability_name,
                standard: standard_attrs,
            };
            let mut present = false;
            for (field, vals) in [("anyOf", &attr.any_of), ("allOf", &attr.all_of)] {
                let field_path = path_field(&attr_path, field);
                match vals {
                    None => {}
                    Some(AttributeValues::List(items)) => {
                        // A list is never omitted: one left with no
                        // values is an error, not a discard (§3.3).
                        present = true;
                        // How many values the items are known to add, and
                        // how many of those structure counted (a literal,
                        // or text with interpolations, adds one).
                        let mut known_count = 0usize;
                        let mut certain = 0usize;
                        // Whether some item may add a value: a literal
                        // does, and so may any item whose value is not
                        // known here to be `null` or `[]`.
                        let mut may_have_values = false;
                        for (k, v) in items.iter().enumerate() {
                            let sr = validate_fs_with(
                                v,
                                hr_symtab,
                                template_ev,
                                &path_index(&field_path, k),
                                Some(&standards.constraint(&attr_constraint)),
                                errors,
                            );
                            may_have_values |=
                                v.is_literal() || !sr.as_ref().is_some_and(resolves_to_no_values);
                            if helpers::is_single_value_element(v) {
                                certain += 1;
                                known_count = known_count.saturating_add(1);
                            } else {
                                known_count = known_count
                                    .saturating_add(sr.as_ref().map_or(0, known_value_count));
                            }
                        }
                        // §3.3 item 3: every item is known to resolve to
                        // `null` or `[]`, so the list resolves to no
                        // values, as job creation would report. An empty
                        // list as written is reported by structure.
                        if known_value_checks && !items.is_empty() && !may_have_values {
                            errors.add(
                                &field_path,
                                "resolves to no values: every item resolves to null or an \
                                 empty list. An empty list is not allowed (Template Schemas \
                                 §3.3.2); to have no requirement, write the field as one \
                                 expression that resolves to null.",
                            );
                        }
                        // §3.3.2: at most 50 values, counted on the values
                        // known here. Structure reports more than 50 items
                        // as written.
                        if known_value_checks && items.len() <= 50 && known_count > 50 {
                            errors.add(
                                &field_path,
                                format!(
                                    "resolves to at least {known_count} values, exceeding the \
                                     maximum of 50 (Template Schemas §3.3.2)."
                                ),
                            );
                        }
                        // §3.3.2.1: at most one value in a single-valued
                        // attribute's `allOf`, counted on the values known
                        // here; two that structure counted are reported by
                        // structure for a literal name, and by
                        // `check_values_for_static_name` for a static one.
                        if known_value_checks
                            && field == "allOf"
                            && helpers::is_single_valued_attribute(capability_name)
                            && certain <= 1
                            && known_count > 1
                        {
                            errors.add(
                                &field_path,
                                "single-valued attribute cannot have more than 1 element.",
                            );
                        }
                    }
                    // Structure reports one without ENV_PARAMS, or one
                    // that is not exactly one expression.
                    Some(AttributeValues::Expression(fs))
                        if env_params && super::structure::is_one_expression(fs) =>
                    {
                        let constraint = ResolvedConstraint::AttributeValueList {
                            capability_name,
                            standard: standard_attrs,
                            single_valued: field == "allOf"
                                && helpers::is_single_valued_attribute(capability_name),
                        };
                        let sr = validate_attribute_values_expression(
                            fs,
                            hr_symtab,
                            template_ev,
                            &field_path,
                            &standards.constraint(&constraint),
                            errors,
                        );
                        present |= certainly_present(fs, sr.as_ref());
                    }
                    Some(AttributeValues::Expression(_)) => present = true,
                }
            }
            // As for amounts: one that may be discarded is not compared.
            let kept = !env_params || present;
            known_names.push(compared_name(known, kept, env_params && attr.is_nullable()));
        }
        if standards.values_checked {
            check_known_names_unique(
                &known_names,
                helpers::CapabilityKind::Attribute,
                &attrs_path,
                errors,
            );
        }
    }
}

/// Report the unavailable `Steps.*` references of a format string that
/// pass 8 does not otherwise evaluate: a whole-field expression `range` of a
/// `STRING`, `PATH`, or `FLOAT` Task parameter. Those fields are checked only
/// when job creation resolves them, with or without `CONTROL_FLOW`; RFC
/// 0011's `Steps.*` scope rules are enforced on them here.
fn check_steps_refs_only(
    fs: &FormatString,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let steps_errors = ev.steps_errors(&fs.accessed_symbols());
    if steps_errors.is_empty() {
        // A whole-field range is required, so only an expression with text
        // around it can draw RFC 0011's null-discard warning.
        check_null_discard(fs, symtab, ev, path, WholeFieldNull::NotDiscarded, errors);
    }
    for message in steps_errors {
        errors.add(path, message);
    }
}

/// Validate a condition: a Step's or a loop's `enableIf` (RFC 0011
/// §Validation item 6), or a loop's `while` or `until` (RFC 0013
/// §Validation item 10). Each is an expression field of type `bool` (RFC
/// 0010's Template Schemas §7.6 rules 1, 2, and 4), checked against
/// `symtab`, the restricted scope its location allows, in template scope.
///
/// A boolean scalar needs no check, and any other scalar or a `null` is
/// an error. An expression must parse (a value written as a format string
/// does not), and its static type must fit `bool`: `bool?` is accepted,
/// its `null` failing the Step or loop when it is evaluated. A `Steps.*`,
/// `Loop.*`, or `RawLoop.*` reference that the field may not read is
/// explained one by one, as for a format string, and the field is not
/// evaluated.
fn validate_condition(
    f: &FsCtx<'_>,
    field: Option<&ExprField>,
    symtab: &SymbolTable,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let Some(field) = field else {
        return;
    };
    let steps_errors = f
        .template
        .steps_errors(&expr_field::accessed_symbols_with_profile(
            field,
            &f.template.profile,
        ));
    if !steps_errors.is_empty() {
        for message in steps_errors {
            errors.add(path, message);
        }
        return;
    }
    if let Err(message) = expr_field::validate(field, &ExprType::BOOL, symtab, &f.field) {
        errors.add(path, expr_field::with_source(message, field));
    }
}

/// EXPR's implicit `string` → `ty` coercion (§1.2.3) applied to the text a
/// job output or loop value resolves to, reporting a failure at `path`.
fn check_string_converts(
    text: &str,
    ty: &ExprType,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if let Err(message) = ExprValue::String(text.to_string()).coerce(ty, PathFormat::Posix) {
        errors.add(path, format!("must convert to {ty}: {message}."));
    }
}

/// Validate each `<JobOutputDefinition>` `value` (RFC 0011 §Validation item
/// 9) against the job output scope: `Param.*` (minus `PATH` types),
/// `RawParam.*`, `Job.Name`, and the TEMPLATE-scope `Steps.*` symbols of
/// every Step with an `<Identifier>` name, with no dependency required. No
/// `Step.Name`, `Task.*`, `Session.*`, or `let` names. The target type is
/// the declared type's expression type, made optional; a literal value is
/// converted to it here, as a static multi-segment string is, and checked
/// against the output's constraint properties when they are valid for its
/// type (RFC 0011 `<JobOutputDefinition>` item 5; pass 12 reports them
/// otherwise), with the message Job creation would give.
fn validate_job_output_values(f: &FsCtx<'_>, jt: &JobTemplate, errors: &mut ValidationErrors) {
    let outputs = jt.job_output_definitions_list();
    if outputs.is_empty() {
        return;
    }
    // `Job.EnvNames` with ENV_PARAMS, which CONTROL_FLOW requires (RFC
    // 0011 `<Environment>`, after item 8).
    let mut symtab = f.job_scope();
    add_job_output_steps_scope(&mut symtab, jt).expect("symtab");
    let ev = f
        .template
        .with_steps(f.steps_ref(StepsReader::JobOutput, StepsFieldScope::Template));
    let list_path = path_field(&[], "jobOutputDefinitions");
    for (i, def) in outputs.iter().enumerate() {
        let path = path_field(&path_index(&list_path, i), "value");
        let ty = def.job_param_type().expr_type();
        let value = def.value();
        if value.is_literal() {
            let before = errors.len();
            if ty != ExprType::STRING {
                check_string_converts(value.raw(), &ty, &path, errors);
            }
            let valid = def
                .definition()
                .validate_definition_with(
                    &f.limits,
                    crate::template::RangeExprLengthCheck::AsWrittenAndCanonical,
                )
                .is_ok();
            if errors.len() == before && valid {
                check_literal_job_output(def, &ty, &path, errors);
            }
            continue;
        }
        validate_fs_with(
            value,
            &symtab,
            &ev,
            &path,
            Some(&ResolvedConstraint::JobOutputValue { ty: &ty }),
            errors,
        );
    }
}

/// Check the literal `value` of job output `def`, which converts to `ty`,
/// against its constraint properties (RFC 0011 `<JobOutputDefinition>` item
/// 5), as Job creation would: a RANGE_EXPR value in the spelling it is
/// written in as well as its canonical form (Template Schemas §4.5 item 4),
/// and the message followed by a line holding the value.
fn check_literal_job_output(
    def: &JobOutputDefinition,
    ty: &ExprType,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let raw = def.value().raw();
    let written = ExprValue::String(raw.to_string());
    let checked = if *ty == ExprType::STRING || *ty == ExprType::RANGE_EXPR {
        written
    } else {
        match written.coerce(ty, PathFormat::Posix) {
            Ok(converted) => converted,
            // `check_string_converts` has reported it.
            Err(_) => return,
        }
    };
    if let Err(message) = def
        .declaration()
        .check_constraints_as(&checked, crate::job::JOB_OUTPUT_LABEL)
    {
        errors.add(
            path,
            format!("{message}\n  {}", crate::outputs::shorten(raw)),
        );
    }
}

/// RFC 0013 §`<LoopDefinition>` item 4: `maxIterations`, as a format
/// string, has type `int` and resolves to 1 to 1,000.
const MAX_ITERATIONS_CONSTRAINT: ResolvedConstraint<'static> = ResolvedConstraint::Int {
    min: 1,
    min_msg: "maxIterations must be from 1 to 1000.",
    max: Some((
        super::control_flow::MAX_ITERATIONS,
        "maxIterations must be from 1 to 1000.",
    )),
    parse_msg: "maxIterations must be an integer.",
    nullable: false,
};

/// Validate a loop's own expressions (RFC 0013 §Validation items 7, 8, 9,
/// and 10), each in the scope RFC 0013 gives it, all resolved before a
/// Session exists (TEMPLATE scope: a path-typed value only through its
/// `Raw` form):
///
/// | Field | Target type | Reads, besides `Param.*` (minus `PATH`), `RawParam.*`, and `Job.Name` |
/// |---|---|---|
/// | `enableIf` | `bool` | `Step.Name`, the loop's dependencies |
/// | `maxIterations` | `int`, 1 to 1,000 | nothing else |
/// | each `initial` | the variable's type | the loop's dependencies |
/// | `while` | `bool` | the loop's dependencies, `Loop.*` |
/// | `until` | `bool` | the loop's dependencies, its body Steps, `Loop.*` |
/// | each `next` | the variable's type | as `until` |
/// | each output `value` | the output's type, or under `APPEND` its element type | as `until` |
///
/// None of them may read `Task.*`, `Session.*`, or `let` names, and only
/// `enableIf` reads `Step.Name` (the loop's name). Each target type is not
/// made optional, so a `null` result is an error. `enableIf`, `while`, and
/// `until` are expression fields (RFC 0010's Template Schemas §7.6), checked
/// by [`validate_condition`]; the others are format strings.
fn validate_loop_expressions(
    f: &FsCtx<'_>,
    entry: usize,
    l: &StepLoop,
    errors: &mut ValidationErrors,
) {
    let entry_path = path_index(&path_field(&[], "steps"), entry);
    let loop_path = path_field(&entry_path, "loop");
    // A value is checked against its declaration's constraints only when
    // they are valid for its type; pass 12 reports them otherwise.
    let valid = |d: &crate::template::JobParameterDefinition| {
        d.validate_definition_with(
            &f.limits,
            crate::template::RangeExprLengthCheck::AsWrittenAndCanonical,
        )
        .is_ok()
    };
    let def = &l.loop_definition;
    // The symbols of `field`'s scope, with the context that explains a
    // `Steps.*` or `Loop.*` reference it may not read.
    let scope_of = |field: LoopField| {
        let reader = StepsReader::Loop { entry, field };
        let mut symtab = f.job_scope();
        if f.expr && field == LoopField::EnableIf {
            symtab
                .set("Step.Name", ExprValue::unresolved(ExprType::STRING))
                .expect("symtab");
        }
        f.seed_steps(&mut symtab, reader, StepsFieldScope::Template);
        (symtab, f.for_reader(reader, None))
    };

    let (symtab, fl) = scope_of(LoopField::EnableIf);
    validate_condition(
        &fl,
        l.enable_if.as_ref(),
        &symtab,
        &path_field(&entry_path, "enableIf"),
        errors,
    );

    if let IntOrFormatString::FormatString(fs) = &def.max_iterations {
        let (symtab, fl) = scope_of(LoopField::MaxIterations);
        validate_fs_with(
            fs,
            &symtab,
            &fl.template,
            &path_field(&loop_path, "maxIterations"),
            Some(&MAX_ITERATIONS_CONSTRAINT),
            errors,
        );
    }

    let vars_path = path_field(&loop_path, "variables");
    let (initial_symtab, initial_f) = scope_of(LoopField::Initial);
    let (next_symtab, next_f) = scope_of(LoopField::Next);
    for (k, var) in l.variables().iter().enumerate() {
        let var_path = path_index(&vars_path, k);
        let ty = var.job_param_type().expr_type();
        let decl = var.to_output_variable();
        let declared = LoopValueDecl {
            decl: &decl,
            label: "Loop variable",
            element: false,
        };
        let declared = valid(var.definition()).then_some(&declared);
        validate_loop_value(
            var.initial(),
            &ty,
            declared,
            &initial_symtab,
            &initial_f.template,
            &path_field(&var_path, "initial"),
            errors,
        );
        validate_loop_value(
            var.next(),
            &ty,
            declared,
            &next_symtab,
            &next_f.template,
            &path_field(&var_path, "next"),
            errors,
        );
    }

    for (cond, field, key) in [
        (&def.while_condition, LoopField::While, "while"),
        (&def.until_condition, LoopField::Until, "until"),
    ] {
        if cond.is_some() {
            let (symtab, fl) = scope_of(field);
            validate_condition(
                &fl,
                cond.as_ref(),
                &symtab,
                &path_field(&loop_path, key),
                errors,
            );
        }
    }

    let outputs_path = path_field(&entry_path, "outputVariables");
    let (value_symtab, value_f) = scope_of(LoopField::OutputValue);
    for (k, ov) in l.output_variables_list().iter().enumerate() {
        let declared = ov.job_param_type().expr_type();
        let append = ov.collect() == Some(crate::types::OutputCollectMode::Append);
        let decl = ov.to_output_variable();
        let constraints = LoopValueDecl {
            decl: &decl,
            label: "Loop output",
            element: append,
        };
        let ty = if append {
            // A non-list APPEND output is reported by pass 12; check its
            // value against the declared type.
            declared.list_element_type().cloned().unwrap_or(declared)
        } else {
            declared
        };
        validate_loop_value(
            ov.value(),
            &ty,
            valid(ov.definition()).then_some(&constraints),
            &value_symtab,
            &value_f.template,
            &path_field(&path_index(&outputs_path, k), "value"),
            errors,
        );
    }
}

/// The declaration a loop value is checked against once it is known.
struct LoopValueDecl<'a> {
    decl: &'a crate::job::OutputVariable,
    /// `Loop variable` or `Loop output`, for the message.
    label: &'a str,
    /// An `APPEND` output's `value` is one element of the output.
    element: bool,
}

/// Validate a loop `initial`, `next`, or output `value` against target type
/// `ty` (see [`ResolvedConstraint::LoopValue`]). A literal value is converted
/// to `ty` here, as a static multi-segment string is. A value template
/// validation can compute (its result with every value not known yet
/// unresolved is not unresolved, Template Schemas §7.6 rule 5) is also
/// checked against `declared`'s constraints, whatever the loop's `enableIf`,
/// `while`, and `until` (§3.8.5), with the message Job creation would give; a
/// RANGE_EXPR value written as text is checked in that spelling and in its
/// canonical form, as there.
fn validate_loop_value(
    fs: &FormatString,
    ty: &ExprType,
    declared: Option<&LoopValueDecl<'_>>,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let before = errors.len();
    if fs.is_literal() {
        if *ty != ExprType::STRING {
            check_string_converts(fs.raw(), ty, path, errors);
        }
    } else {
        validate_fs_with(
            fs,
            symtab,
            ev,
            path,
            Some(&ResolvedConstraint::LoopValue { ty }),
            errors,
        );
    }
    let Some(declared) = declared else {
        return;
    };
    if errors.len() > before {
        return;
    }
    // Evaluate it in the field's validation scope, where every value not
    // known yet is unresolved (Template Schemas §7.6 rule 5): a result that
    // is not unresolved is the value Job creation computes.
    let Ok(written) = fs.resolve_with(symtab, &ev.options(None)) else {
        return;
    };
    // A single expression's result is known when no part of it is
    // unresolved. Text with interpolations embeds an unresolved value's
    // placeholder in a plain string, so it is known only when every symbol
    // it reads is.
    let known = if fs.segment_count() == 1 {
        !crate::job::step_inputs_contains_unresolved(&written)
    } else {
        fs.accessed_symbols().iter().all(|s| {
            symtab
                .get_value(s)
                .is_some_and(|v| !crate::job::step_inputs_contains_unresolved(v))
        })
    };
    if !known {
        return;
    }
    let Ok(converted) = (if written.expr_type() == *ty {
        Ok(written.clone())
    } else {
        written.clone().coerce(ty, PathFormat::Posix)
    }) else {
        return;
    };
    let checked = if *ty == ExprType::RANGE_EXPR && matches!(written, ExprValue::String(_)) {
        written
    } else {
        converted
    };
    let result = if declared.element {
        declared.decl.check_element(&checked)
    } else {
        declared.decl.check_constraints(&checked)
    };
    if let Err(message) = crate::job::OutputVariable::relabel(result, declared.label) {
        // As Job creation reports it, with a line holding the expression.
        errors.add(
            path,
            format!("{message}\n  {}", crate::outputs::shorten(fs.raw())),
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
/// [`defaults_read_for_enable_if`](super::env_params::defaults_read_for_enable_if),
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

/// Pass 8 for a Job Template: its `name`; each Step's `let` bindings and
/// `hostRequirements`; each Job Environment ([`validate_environment`]); each
/// Step's other fields ([`validate_step`]); and, with `EXPR`, the
/// comprehension-variable rules of every Environment's script.
pub fn validate_format_strings(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
    job_envs: &IndexedJobEnvironments<'_>,
    errors: &mut ValidationErrors,
) {
    let f = FsCtx {
        // `create_job` takes this from the template too, since its context
        // may enable more extensions than the template declares.
        template_expr: jt.profile().has_extension(ModelExtension::Expr),
        // CONTROL_FLOW (RFC 0011): each Step's fields see the `Steps.*`
        // symbols of its direct dependencies, and a reference that is not
        // available is explained (see `steps_scope`). The job name and
        // `jobEnvironments` allow no `Steps.*` at all.
        cf: ctx
            .profile
            .has_extension(ModelExtension::ControlFlow)
            .then_some(jt),
        ..FsCtx::new(ctx, jt.parameter_definitions.as_deref())
    };
    // The fields that read no `Steps.*`.
    let f_none = f.for_reader(StepsReader::None, None);
    validate_fs_with(
        &jt.name,
        &f.template_scope(),
        &f_none.template,
        &path_field(&[], "name"),
        Some(&ResolvedConstraint::Text {
            max_len: f.limits.max_job_name_len,
            forbid_control_chars: true,
            forbid_empty: true,
        }),
        errors,
    );
    // ── Job outputs (CONTROL_FLOW): their own scope ──
    // Pass 12 rejects `jobOutputDefinitions` without the extension.
    if f.cf.is_some() {
        validate_job_output_values(&f, jt, errors);
    }
    // The step-level `let` bindings of each Step that read a `Steps.*`
    // value of type `T?`, for the null-discard warning. They are in
    // template scope, so they read the Step's template-scope `Steps.*`
    // symbols.
    let step_nullable_lets = |step: &StepTemplate, reader: StepsReader| {
        let mut steps_symtab = SymbolTable::new();
        f.seed_steps(&mut steps_symtab, reader, StepsFieldScope::Template);
        nullable_lets(
            step.let_bindings
                .as_deref()
                .filter(|_| f.expr && f.cf.is_some()),
            &f.template.profile,
            &steps_symtab,
            None,
        )
    };
    // The `let` bindings and `hostRequirements` of each Step that has
    // `hostRequirements`; the `let` errors of such a Step are reported
    // here and only here. A clean scope's bindings are kept for the Step's
    // ranges and body while all kept bindings stay within
    // `RETAINED_SCOPE_BUDGET`; past it, or when they are not clean, those
    // sites evaluate the bindings again without reporting.
    let mut retained = std::collections::VecDeque::new();
    let mut retained_bytes = RetainedBindings::DEQUE_MIN_BYTES;
    for (i, st) in jt.step_templates().enumerate() {
        let step = st.step;
        let Some(hr) = &step.host_requirements else {
            continue;
        };
        let step_path = st.path();
        let reader = StepsReader::Step(StepLocation::of(&st));
        let step_lets = step_nullable_lets(step, reader);
        let fs = f.for_reader(reader, Some(&step_lets));
        let before = errors.len();
        let scope = fs.step_let_scope_for(step, reader, &step_path, errors);
        let clean = errors.len() == before;
        let hr_path = path_field(&step_path, "hostRequirements");
        validate_host_requirements_fs(
            &fs,
            hr,
            &scope.symtab,
            &hr_path,
            HostRequirementsRules {
                env_params: f.env_params,
                known_value_checks: true,
            },
            errors,
        );
        if let Some(kept) = clean
            .then(|| RetainedBindings::from_scope(i, scope))
            .flatten()
        {
            let bytes = kept.bytes();
            if retained_bytes + bytes <= RETAINED_SCOPE_BUDGET {
                retained_bytes += bytes;
                retained.push_back(kept);
            }
        }
    }
    let job_scope = f.job_scope();
    let default_scope = f.env_default_scope();
    let envs_path = path_field(&[], "jobEnvironments");
    let (defaults_taken, defaults_read) = if f.env_params {
        (
            super::env_params::defaults_taken(jt, job_envs, known),
            super::env_params::defaults_read_for_enable_if(jt, job_envs, known),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    for (i, env) in jt.job_environments.iter().flatten().enumerate() {
        let env_path = path_index(&envs_path, i);
        // With CONTROL_FLOW a value of a Job Environment that a Step not
        // known to be enabled may take, and no Step known to be enabled is
        // known to take, is checked before Job creation only as a value Job
        // creation may not evaluate; any other is checked as ENV_PARAMS
        // checks it (RFC 0011 `<Environment>` item 3). A `default` that a
        // Step known to be enabled certainly uses for the Environment's own
        // `enableIf` is never such a value (Template Schemas §4
        // `CONTROL_FLOW` rule 3).
        let cf = f.cf.is_some();
        let deferred =
            |parameter: Option<&str>| cf && job_environment_value_deferred(jt, known, i, parameter);
        let taken = |name: &str| {
            defaults_taken.get(i).is_some_and(|t| t.contains(name))
                && (defaults_read.get(i).is_some_and(|r| r.contains(name)) || !deferred(Some(name)))
        };
        let mut fe = f_none.clone();
        fe.standards.values_checked = !deferred(None);
        validate_environment(
            &fe,
            env,
            &taken,
            &job_scope,
            &default_scope,
            &env_path,
            errors,
        );
    }
    for (i, st) in jt.step_templates().enumerate() {
        let step_path = st.path();
        let kept = match retained.front() {
            Some(kept) if kept.step == i => retained.pop_front(),
            _ => None,
        };
        let reader = StepsReader::Step(StepLocation::of(&st));
        let step_lets = step_nullable_lets(st.step, reader);
        let fs = f.for_reader(reader, Some(&step_lets));
        validate_step(
            &fs, st.step, reader, i, kept, known, job_envs, &step_path, errors,
        );
    }
    // ── Loops (CONTROL_FLOW, RFC 0013): the loop's own expressions ──
    // Pass 12 rejects `loop` without the extension.
    if f.cf.is_some() {
        for (i, entry) in jt.steps.iter().enumerate() {
            if let StepEntry::Loop(l) = entry {
                validate_loop_expressions(&f, i, l, errors);
            }
        }
    }
    if f.expr {
        let envs = jt
            .step_templates()
            .flat_map(|st| st.step.step_environments.iter().flatten());
        for env in jt.job_environments.iter().flatten().chain(envs) {
            validate_env_comprehensions(env, errors);
        }
    }
}

/// Pass-8 checks of a Job Environment or an Environment Template's
/// `environment` at `env_path`. With `ENV_PARAMS`: its `enableIf` and
/// `hostRequirements` in their scope (§7.3.2), and its parameter `default`s
/// in `default_scope`, in full where `taken` says a Step is known to take
/// them. Then its script's `let` bindings and body
/// ([`validate_env_body`]) in its session scope, its `timeout`s in
/// `job_scope`.
fn validate_environment(
    f: &FsCtx<'_>,
    env: &Environment,
    taken: &dyn Fn(&str) -> bool,
    job_scope: &SymbolTable,
    default_scope: &SymbolTable,
    env_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if f.env_params {
        let hr_scope = f.env_host_requirements_scope(env);
        validate_env_enable_if(f, env, &hr_scope, env_path, errors);
        if let Some(hr) = &env.host_requirements {
            let hr_path = path_field(env_path, "hostRequirements");
            validate_host_requirements_fs(
                f,
                hr,
                &hr_scope,
                &hr_path,
                HostRequirementsRules {
                    env_params: true,
                    known_value_checks: true,
                },
                errors,
            );
        }
        validate_env_param_defaults(env, taken, default_scope, &f.template, env_path, errors);
    }
    let mut symtab = f.session_scope(env, None);
    f.validate_lets(
        env.script.as_ref().and_then(|s| s.let_bindings.as_deref()),
        &path_field(&path_field(env_path, "script"), "let"),
        &HashSet::new(),
        &mut symtab,
        &f.host,
        errors,
    );
    validate_env_body(f, env, &symtab, job_scope, env_path, errors);
}

/// Pass-8 checks of a Step after its `hostRequirements`: its
/// `parameterSpace`, its `let` bindings, with `ENV_PARAMS` its
/// `environment:` entries' values and `enableIf`s, its script or
/// SimpleAction (§8) in its task scope, and its Step Environments. `kept`
/// holds the Step's clean `let` values from its `hostRequirements`, if
/// they were kept.
#[allow(clippy::too_many_arguments)]
fn validate_step(
    f: &FsCtx<'_>,
    step: &StepTemplate,
    reader: StepsReader,
    step_index: usize,
    kept: Option<RetainedBindings>,
    known: &KnownEnableIfs,
    job_envs: &IndexedJobEnvironments<'_>,
    step_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // The ranges and the body share one evaluation of the Step's `let`
    // bindings. Their errors are reported once: with the Step's
    // `hostRequirements` when it has them, otherwise here, after the
    // ranges, as the body's.
    // RFC 0011 <StepTemplate> enableIf: an expression field of type
    // `bool`, in a restricted scope: Param.* (minus PATH), RawParam.*,
    // Job.Name, Job.EnvNames, Step.Name, and the Steps.* of the direct
    // dependencies. No `let` names, no Task.*, no Session.*: it is
    // evaluated before anything else of the Step.
    if f.cf.is_some() {
        let mut symtab = f.step_base_scope();
        f.seed_steps(&mut symtab, reader, StepsFieldScope::Template);
        validate_condition(
            f,
            step.enable_if.as_ref(),
            &symtab,
            &path_field(step_path, "enableIf"),
            errors,
        );
    }
    let reported = step.host_requirements.is_some();
    let mut scratch = ValidationErrors::default();
    let scope = match kept {
        Some(kept) => {
            let mut base = f.step_base_scope();
            f.seed_steps(&mut base, reader, StepsFieldScope::Template);
            kept.into_scope(base)
        }
        None if reported || step.parameter_space.is_some() => {
            f.step_let_scope_for(step, reader, step_path, &mut scratch)
        }
        None => f.step_let_scope_for(step, reader, step_path, errors),
    }
    .symtab;
    let clean = scratch.is_empty();
    drop(scratch);
    if let Some(ps) = &step.parameter_space {
        let ps_path = path_field(step_path, "parameterSpace");
        validate_parameter_space(f, ps, &scope, &ps_path, errors);
    }
    let step_scope = if reported || clean || step.parameter_space.is_none() {
        scope
    } else {
        // Reported here, after the ranges, which read the scratch
        // evaluation (a failed binding is `unresolved(ANY)` there). Its
        // errors are not held through the ranges.
        drop(scope);
        f.step_let_scope_for(step, reader, step_path, errors).symtab
    };
    let step_scope = &step_scope;
    if step.let_bindings.is_some() && !f.expr {
        errors.add(
            &path_field(step_path, "let"),
            "'let' requires the EXPR extension.",
        );
    }
    if f.env_params {
        // CONTROL_FLOW (RFC 0011 `<Environment>` item 2): an entry may not
        // read `Steps.*`, `Loop.*`, or `RawLoop.*`, directly or through a
        // `let` binding, so its scope is the Step's template scope without
        // them, and the bindings that read them are not in it.
        let entry_scope = EntryScope::of(f, step, step_scope);
        validate_env_entry_values(
            f,
            job_envs,
            step,
            step_index,
            known,
            &entry_scope,
            step_path,
            errors,
        );
        // `enableIf` has the same scope (§7.3.2).
        validate_enable_if(f, step, &entry_scope, step_path, errors);
    }
    let step_lets = step.let_bindings.as_deref();
    let mut task_scope = f.task_scope(step, step_scope);
    f.seed_steps(&mut task_scope, reader, StepsFieldScope::Host);
    if let Some(script) = &step.script {
        let script_path = path_field(step_path, "script");
        validate_step_script(
            f,
            script,
            &script_path,
            step_lets,
            &mut task_scope,
            step_scope,
            errors,
        );
    } else if f.ctx.profile.has_extension(ModelExtension::FeatureBundle1) {
        // SimpleAction fields (§8, FEATURE_BUNDLE_1): validate the desugared
        // script with exactly the same code, into a scratch collection
        // rooted at the synthesized `script` node, then re-root every error
        // onto the field the author wrote (`steps[i] -> bash -> script`,
        // `-> args[k]`, `-> timeout`, ...). Each field gets its own copy of
        // the task scope so its `let` bindings do not leak into a sibling.
        // Skipped when the extension is off (pass 7 rejects the field) and
        // when the step also has `script` (pass 7 rejects the combination,
        // and the task scope's `Task.File.*` come from the authored
        // script).
        for (kind, sa) in step.simple_actions() {
            let sa_path = path_field(step_path, kind.field_name());
            let mut symtab = task_scope.clone();
            let mut scratch = ValidationErrors::default();
            let script = kind.desugar(&step.name, sa);
            validate_step_script(
                f,
                &script,
                &[],
                step_lets,
                &mut symtab,
                step_scope,
                &mut scratch,
            );
            errors.extend_remapped(scratch, |rel| {
                let mut p = sa_path.clone();
                p.extend(kind.remap_desugared_path(rel));
                p
            });
        }
    }
    let envs_path = path_field(step_path, "stepEnvironments");
    for (j, env) in step.step_environments.iter().flatten().enumerate() {
        let env_path = path_index(&envs_path, j);
        // §7.3.2: a Step Environment's `enableIf` has the Step's template
        // scope, the scope of an `environment:` entry's `enableIf`.
        if f.env_params {
            validate_env_enable_if(f, env, step_scope, &env_path, errors);
        }
        let mut symtab = f.session_scope(env, Some((step, step_scope)));
        f.seed_steps(&mut symtab, reader, StepsFieldScope::Host);
        if let Some(bindings) = env.script.as_ref().and_then(|s| s.let_bindings.as_deref()) {
            f.validate_lets(
                Some(bindings),
                &path_field(&path_field(&env_path, "script"), "let"),
                &let_names(step_lets),
                &mut symtab,
                &f.host,
                errors,
            );
        }
        // The Environment script's `let` bindings, and the Step's, that
        // read a `Steps.*` value of type `T?` (the null-discard warning).
        let env_lets = nullable_lets(
            env.script
                .as_ref()
                .and_then(|script| script.let_bindings.as_deref())
                .filter(|_| f.expr && f.cf.is_some()),
            &f.host.profile,
            &symtab,
            f.host.nullable_lets(),
        );
        let fe = f.with_host_lets(&env_lets);
        validate_env_body(&fe, env, &symtab, step_scope, &env_path, errors);
    }
}

/// Pass-8 checks of a Step's `parameterSpace` at `ps_path`: the format
/// strings of each task parameter's `range` (Template Schemas §3.4) and, for
/// CHUNK[INT], `chunks`, in `step_scope`, the Step's template scope.
fn validate_parameter_space(
    f: &FsCtx<'_>,
    ps: &StepParameterSpaceDefinition,
    step_scope: &SymbolTable,
    ps_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let tpd_path = path_field(ps_path, "taskParameterDefinitions");
    // INT, CHUNK[INT] and FLOAT elements are typed with the target job
    // creation resolves them with, which depends on whether the template
    // itself enables EXPR (see `TaskParameterType::range_list_item_target`).
    for (j, tp) in ps.task_parameter_definitions.iter().enumerate() {
        let range_path = path_field(&path_index(&tpd_path, j), "range");
        let numeric_item = tp
            .task_param_type()
            .range_list_item_target(f.template_expr)
            .map(|target| ResolvedConstraint::NumericListItem { target });
        // §3.4.2: a STRING or PATH range element is at most 1024 characters
        // once resolved. As a list item it may also resolve to `null`
        // (skipped) or a list (flattened), Expression Language §1.3.2. The
        // §3.4.2 minimum of 1 is enforced for PATH only, matching the
        // reference implementation (see the TextListItem doc).
        let string_item = |forbid_empty| ResolvedConstraint::TextListItem {
            max_len: f.limits.max_task_param_string_len,
            forbid_empty,
        };
        let check_items = |items: &[FormatString],
                           constraint: &ResolvedConstraint<'_>,
                           errors: &mut ValidationErrors| {
            for (k, item) in items.iter().enumerate() {
                let path = path_index(&range_path, k);
                validate_fs_with(
                    item,
                    step_scope,
                    &f.template,
                    &path,
                    Some(constraint),
                    errors,
                );
            }
        };
        // §3.4.1: without EXPR, a STRING, PATH or FLOAT range is a list.
        // One format string is EXPR's `<ListExpressionString>`
        // (Expression Language §1.3.12).
        let whole_field = match tp {
            TaskParameterDefinition::FLOAT(t) => {
                matches!(t.range, crate::template::FloatRange::Expression(_))
            }
            TaskParameterDefinition::STRING(t) => {
                matches!(t.range, crate::template::StringRange::Expression(_))
            }
            TaskParameterDefinition::PATH(t) => {
                matches!(t.range, crate::template::StringRange::Expression(_))
            }
            TaskParameterDefinition::INT(_) | TaskParameterDefinition::CHUNK_INT(_) => false,
        };
        if whole_field && !f.expr {
            errors.add(&range_path, RANGE_EXPRESSION_REQUIRES_EXPR);
        }
        match tp {
            TaskParameterDefinition::INT(t) => {
                validate_int_range_fs(
                    &t.range,
                    numeric_item.as_ref(),
                    step_scope,
                    &f.template,
                    &range_path,
                    errors,
                );
            }
            TaskParameterDefinition::FLOAT(t) => match &t.range {
                // §3.4.1.2: a format string element is checked with the
                // target `resolve_float_range` resolves it with. Literal
                // elements are skipped by `validate_fs_with`.
                crate::template::FloatRange::List(items) => {
                    for (k, item) in items.iter().enumerate() {
                        if let crate::template::FloatRangeItem::FormatString(fs) = item {
                            let path = path_index(&range_path, k);
                            validate_fs_with(
                                fs,
                                step_scope,
                                &f.template,
                                &path,
                                numeric_item.as_ref(),
                                errors,
                            );
                        }
                    }
                }
                // Pass 8 does not evaluate a whole-field expression range
                // (see `check_steps_refs_only`).
                crate::template::FloatRange::Expression(expr) => {
                    check_steps_refs_only(expr, step_scope, &f.template, &range_path, errors)
                }
            },
            TaskParameterDefinition::STRING(t) => match &t.range {
                crate::template::StringRange::List(items) => {
                    check_items(items, &string_item(false), errors);
                }
                crate::template::StringRange::Expression(expr) => {
                    check_steps_refs_only(expr, step_scope, &f.template, &range_path, errors)
                }
            },
            TaskParameterDefinition::PATH(t) => match &t.range {
                crate::template::StringRange::List(items) => {
                    check_items(items, &string_item(true), errors);
                }
                crate::template::StringRange::Expression(expr) => {
                    check_steps_refs_only(expr, step_scope, &f.template, &range_path, errors)
                }
            },
            TaskParameterDefinition::CHUNK_INT(t) => {
                validate_int_range_fs(
                    &t.range,
                    numeric_item.as_ref(),
                    step_scope,
                    &f.template,
                    &range_path,
                    errors,
                );
                // TASK_CHUNKING chunks fields are `<intstring>` format
                // strings resolved at job creation; their literal forms are
                // checked in the task-chunking pass, the format-string forms
                // here.
                let chunks_path = path_field(&path_index(&tpd_path, j), "chunks");
                if let crate::template::IntOrFormatString::FormatString(fs) =
                    &t.chunks.default_task_count
                {
                    validate_fs_with(
                        fs,
                        step_scope,
                        &f.template,
                        &path_field(&chunks_path, "defaultTaskCount"),
                        Some(&ResolvedConstraint::Int {
                            min: 1,
                            min_msg: "defaultTaskCount must be >= 1.",
                            max: None,
                            parse_msg: "defaultTaskCount must be an integer.",
                            nullable: false,
                        }),
                        errors,
                    );
                }
                if let Some(crate::template::IntOrFormatString::FormatString(fs)) =
                    &t.chunks.target_runtime_seconds
                {
                    validate_fs_with(
                        fs,
                        step_scope,
                        &f.template,
                        &path_field(&chunks_path, "targetRuntimeSeconds"),
                        Some(&ResolvedConstraint::Int {
                            min: 0,
                            min_msg: "targetRuntimeSeconds must be >= 0.",
                            max: None,
                            parse_msg: "targetRuntimeSeconds must be an integer.",
                            nullable: true,
                        }),
                        errors,
                    );
                }
            }
        }
    }
}

/// Format string validation for a standalone environment template.
///
/// Scope selection is the one for a Job Environment
/// ([`validate_environment`]), with the template's own
/// `parameterDefinitions` as the Job Parameters: the body is validated in
/// session scope, and action `timeout` and `notifyPeriodInSeconds` (plain
/// `@fmtstring`, resolved at job creation) in template scope with `Job.*`.
/// `Step.Name` is in neither: an environment template is not attached to a
/// step.
pub fn validate_format_strings_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    let f = FsCtx::new(ctx, et.parameter_definitions.as_deref());
    let env_path = path_field(&[], "environment");
    // No Step is known to take a `default` of an Environment Template
    // validated alone.
    validate_environment(
        &f,
        &et.environment,
        &|_| false,
        &f.job_scope(),
        &f.env_default_scope(),
        &env_path,
        errors,
    );
    if f.expr {
        validate_env_comprehensions(&et.environment, errors);
    }
}

/// The format strings of an Environment's body at `path`: its `variables`
/// values and every action's `command` and `args` in `symtab`, its session
/// scope; every action's `timeout` and `cancelation` in `template_symtab`
/// (the wrap hooks with their `WrappedAction.*` scope); each embedded
/// file's `data` in `symtab`. Pass 8 and job creation's re-check
/// ([`check_carried_forward_environment`]) both run it.
fn validate_env_body(
    f: &FsCtx<'_>,
    env: &Environment,
    symtab: &SymbolTable,
    template_symtab: &SymbolTable,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let vars_path = path_field(path, "variables");
    for (name, value) in env.variables.iter().flatten() {
        let var_path = path_field(&vars_path, name);
        // §4.4.2: an environment variable value is at most
        // `max_env_var_value_len` (2048) characters. The value is
        // `@fmtstring[host]`, so the limit describes the resolved value; the
        // raw-text pass checks literal values against the same limit.
        validate_fs_with(
            value,
            symtab,
            &f.host,
            &var_path,
            Some(&ResolvedConstraint::Text {
                max_len: f.limits.max_env_var_value_len,
                forbid_control_chars: false,
                forbid_empty: false,
            }),
            errors,
        );
    }
    let Some(script) = &env.script else { return };
    let script_path = path_field(path, "script");
    let actions_path = path_field(&script_path, "actions");
    let max_arg_len = f.ctx.caller_limits.max_resolved_arg_len;
    if let Some(action) = &script.actions.on_enter {
        let action_path = path_field(&actions_path, "onEnter");
        validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
    }
    // RFC 0008: all three wrap hooks see `WrappedAction.*`. `onWrapEnvEnter`
    // and `onWrapEnvExit` also see `WrappedEnv.Name`, and `onWrapTaskRun`
    // `WrappedStep.Name`. A reference outside the hooks that have it is an
    // undefined variable.
    for (hook_name, action_opt, extra) in script.actions.wrap_hooks() {
        if let Some(action) = action_opt {
            let mut st = symtab.clone();
            add_wrapped_action_scope(&mut st);
            match extra {
                WrapHookScope::EnvName => add_wrapped_env_name_scope(&mut st),
                WrapHookScope::StepName => add_wrapped_step_name_scope(&mut st),
            }
            let action_path = path_field(&actions_path, hook_name);
            validate_action_fs(action, &st, &f.host, &action_path, max_arg_len, errors);
        }
    }
    if let Some(action) = &script.actions.on_exit {
        let action_path = path_field(&actions_path, "onExit");
        validate_action_fs(action, symtab, &f.host, &action_path, max_arg_len, errors);
    }
    validate_env_actions_timing_fs(script, template_symtab, &f.template, &actions_path, errors);
    check_embedded_files_data(
        f,
        script.embedded_files.as_deref(),
        symtab,
        &script_path,
        errors,
    );
}

/// Augment a session-scope symtab with `WrappedAction.*`, available in
/// all three wrap hooks (RFC 0008):
///
/// - `WrappedAction.Command` — string
/// - `WrappedAction.Args` — list[string]
/// - `WrappedAction.Environment` — list[string] (entries of the form `"KEY=value"`)
/// - `WrappedAction.Timeout` — int? (seconds, or `null` when the wrapped
///   action specified no timeout)
/// - `WrappedAction.Cancelation.Mode` — string? (`"TERMINATE"`,
///   `"NOTIFY_THEN_TERMINATE"`, or `null` when the wrapped action defines
///   no `<Cancelation>`)
/// - `WrappedAction.Cancelation.NotifyPeriodInSeconds` — int? (the
///   effective grace period when the mode is `NOTIFY_THEN_TERMINATE`;
///   `null` for `TERMINATE` or when no `<Cancelation>` is defined)
///
/// The caller has already cloned the session symtab, so we mutate in place.
fn add_wrapped_action_scope(symtab: &mut SymbolTable) {
    for (name, ty) in [
        ("WrappedAction.Command", ExprType::STRING),
        (
            "WrappedAction.Args",
            fixed_type(ExprType::list(ExprType::STRING)),
        ),
        (
            "WrappedAction.Environment",
            fixed_type(ExprType::list(ExprType::STRING)),
        ),
        (
            "WrappedAction.Timeout",
            fixed_type(ExprType::union(vec![ExprType::INT, ExprType::NULLTYPE])),
        ),
        (
            "WrappedAction.Cancelation.Mode",
            fixed_type(ExprType::union(vec![ExprType::STRING, ExprType::NULLTYPE])),
        ),
        (
            "WrappedAction.Cancelation.NotifyPeriodInSeconds",
            fixed_type(ExprType::union(vec![ExprType::INT, ExprType::NULLTYPE])),
        ),
    ] {
        symtab.set(name, ExprValue::unresolved(ty)).expect("symtab");
    }
}

/// Augment with `WrappedEnv.Name`, available only in `onWrapEnvEnter` and
/// `onWrapEnvExit` (RFC 0008).
fn add_wrapped_env_name_scope(symtab: &mut SymbolTable) {
    symtab
        .set("WrappedEnv.Name", ExprValue::unresolved(ExprType::STRING))
        .expect("symtab");
}

/// Augment with `WrappedStep.Name`, available only in `onWrapTaskRun`
/// (RFC 0008).
fn add_wrapped_step_name_scope(symtab: &mut SymbolTable) {
    symtab
        .set("WrappedStep.Name", ExprValue::unresolved(ExprType::STRING))
        .expect("symtab");
}

/// The comprehension-variable rules for an Environment's script against
/// its `let` names.
fn validate_env_comprehensions(env: &Environment, errors: &mut ValidationErrors) {
    let Some(script) = &env.script else { return };
    let env_let_names = let_names(script.let_bindings.as_deref());
    if env_let_names.is_empty() {
        return;
    }
    let path: Vec<PathElement> = vec![];
    for action in script.actions.iter_actions() {
        if let Err(e) = action.command.validate_comprehension_vars(&env_let_names) {
            errors.add(&path, e.to_string());
        }
        for arg in action.args.iter().flatten() {
            if let Err(e) = arg.validate_comprehension_vars(&env_let_names) {
                errors.add(&path, e.to_string());
            }
        }
    }
}

fn validate_let_bindings(
    bindings: &[String],
    path: &[PathElement],
    enclosing_names: &HashSet<String>,
    symtab: &mut SymbolTable,
    ev: &FsEval<'_>,
    errors: &mut ValidationErrors,
) {
    if bindings.is_empty() {
        errors.add(path, "if provided, must not be empty.");
        return;
    }
    if bindings.len() > 50 {
        errors.add(path, "must not contain more than 50 bindings.");
    }
    let mut names = HashSet::new();
    for (i, binding) in bindings.iter().enumerate() {
        let b_path = path_index(path, i);
        let Some(eq_pos) = binding.find('=') else {
            errors.add(&b_path, format!("missing '=' in '{binding}'."));
            continue;
        };
        let name = binding[..eq_pos].trim();
        let expr = binding[eq_pos + 1..].trim();
        if name.is_empty() {
            errors.add(&b_path, "has empty name.");
            continue;
        }
        if expr.is_empty() {
            errors.add(
                &b_path,
                format!("binding '{name}' has no expression after '='."),
            );
            continue;
        }
        let first = name.chars().next().unwrap();
        if !first.is_ascii_lowercase() && first != '_' {
            errors.add(
                &b_path,
                format!("name '{name}' must start with lowercase letter or underscore."),
            );
        }
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            errors.add(
                &b_path,
                format!("name '{name}' contains invalid characters."),
            );
        }
        // Characters, not bytes: §3.6.1 caps characters, and the charset check
        // above does not `continue`, so a multi-byte name would otherwise draw a
        // spurious length error alongside the real one.
        if name.chars().count() > MAX_LET_IDENTIFIER_LEN {
            errors.add(
                &b_path,
                format!("name '{name}' exceeds {MAX_LET_IDENTIFIER_LEN} characters."),
            );
        }
        if !names.insert(name.to_string()) {
            errors.add(&b_path, format!("duplicate name '{name}'."));
        }
        if enclosing_names.contains(name) {
            errors.add(&b_path, format!("'{name}' shadows enclosing scope."));
        }
        evaluate_let_binding(binding, eq_pos, &b_path, true, symtab, ev, errors);
    }
}

/// Parse and evaluate one well-formed `name = expr` binding (`eq_pos` is
/// the `=`) into `symtab`, reporting a failure at `b_path` as
/// `Invalid expression in let binding '<name>': <error>` with the caret
/// aligned to the full binding string (matching Python and the run-time
/// `evaluate_let_bindings`). A failed binding is bound as
/// `Unresolved(ANY)` so later bindings and format strings in the scope
/// still evaluate instead of cascading "Undefined variable" errors.
///
/// `check_self_reference` adds pass 8's structural self-reference check
/// (the job-creation re-check leaves structure to template validation).
fn evaluate_let_binding(
    binding: &str,
    eq_pos: usize,
    b_path: &[PathElement],
    check_self_reference: bool,
    symtab: &mut SymbolTable,
    ev: &FsEval<'_>,
    errors: &mut ValidationErrors,
) {
    let name = binding[..eq_pos].trim();
    let expr = binding[eq_pos + 1..].trim();
    // The prefix is included in error messages so caret positions align with
    // the full binding string, matching Python's behavior.
    let expr_start =
        eq_pos + 1 + binding[eq_pos + 1..].len() - binding[eq_pos + 1..].trim_start().len();
    let prefix = &binding[..expr_start];
    let report = |e: &openjd_expr::ExpressionError, errors: &mut ValidationErrors| {
        errors.add(
            b_path,
            format!(
                "Invalid expression in let binding '{name}': {}",
                e.message_with_expr_prefix(prefix)
            ),
        );
    };
    match ParsedExpression::with_profile(expr, &ev.profile) {
        Ok(parsed) => {
            // Check self-reference using the parsed AST's accessed symbols
            // rather than heuristic regex matching on the raw expression string.
            if check_self_reference && parsed.accessed_symbols().contains(name) {
                errors.add(b_path, format!("'{name}' references itself."));
            }
            let steps_errors = ev.steps_errors(parsed.accessed_symbols());
            if !steps_errors.is_empty() {
                for message in steps_errors {
                    errors.add(
                        b_path,
                        format!("Invalid expression in let binding '{name}': {message}"),
                    );
                }
                let _ = symtab.set(name, ExprValue::unresolved(ExprType::ANY));
                return;
            }
            match ev
                .budgeted(parsed.with_library(&ev.lib))
                .evaluate(&[symtab as &SymbolTable])
            {
                Ok(result) => {
                    // Set the binding in the symtab with its inferred value/type
                    // so subsequent bindings and format strings see the correct type.
                    // `set` fails only when the key path collides with an existing
                    // scalar or table, as a binding named like a scope root
                    // (`Session`) does. Template validation reports the name, so
                    // the binding is dropped and the scope keeps its symbol.
                    let _ = symtab.set(name, result);
                }
                Err(e) => {
                    report(&e, errors);
                    // Still add as unresolved(ANY) so later bindings don't cascade errors
                    let _ = symtab.set(name, ExprValue::unresolved(ExprType::ANY));
                }
            }
        }
        Err(e) => {
            report(&e, errors);
            let _ = symtab.set(name, ExprValue::unresolved(ExprType::ANY));
        }
    }
}

/// Make every concrete value in `symtab` whose type contains `path`
/// unresolved, for a host-scope check made before the worker is known.
///
/// Those values come from TEMPLATE scope (step-level `let` bindings), where
/// paths are POSIX. The session converts them to the worker's path format
/// before host-scope fields use them (`SerializedSymbolTable::to_symtab`
/// with `PathFormat::host()`), so `C:\a\b` may have one component or
/// three there, and a host-scope check can no more fold them in POSIX than
/// it can a literal `path()` (specs/model/validation.md § Path Format).
pub(crate) fn unresolve_template_paths(symtab: &mut SymbolTable) {
    fn has_path(t: &ExprType) -> bool {
        t.code() == openjd_expr::TypeCode::Path || t.params().iter().any(has_path)
    }
    for name in symtab.all_paths("") {
        let ty = match symtab.get_value(&name) {
            Some(v) if !v.is_unresolved() => v.expr_type(),
            _ => continue,
        };
        if has_path(&ty) {
            symtab
                .set(&name, ExprValue::unresolved(ty))
                .expect("replacing an existing leaf value cannot conflict");
        }
    }
}

/// Job-creation evaluation of a `let` block into a check symbol table
/// (step-level bindings with `host_context = None`, script-level ones in
/// step scripts and environments with `Unresolved`): each binding is
/// parsed under the context's profile for `host_context` — the profile
/// pass 8 parsed it with — and evaluated under `PathFormat::Posix` with
/// the caller's budgets, through the same [`evaluate_let_binding`] pass 8
/// uses. A failure is reported at `let_path[j]` with pass 8's message
/// and caret, and the name is bound `Unresolved(ANY)` so the scope's
/// remaining bindings and checks still run (pass 8's continuation
/// policy).
///
/// Structural checks (names, duplicates, shadowing, count) are template
/// validation's job and are not repeated; a structurally malformed
/// binding — no `=`, empty name or expression, which decode rejects — is
/// skipped.
pub(crate) fn check_carried_forward_let_bindings(
    bindings: &[String],
    let_path: &[PathElement],
    symtab: &mut SymbolTable,
    ctx: &ValidationContext,
    host_context: openjd_expr::HostContext,
    errors: &mut ValidationErrors,
) {
    check_carried_forward_let_bindings_where(
        bindings,
        let_path,
        symtab,
        ctx,
        host_context,
        errors,
        |_| true,
    );
}

/// [`check_carried_forward_let_bindings`] for only the bindings whose index
/// `include` accepts, in declaration order, each still reported at its own
/// `let[j]`. Step input binding uses it to evaluate the bindings one
/// materialization group uses.
pub(crate) fn check_carried_forward_let_bindings_where(
    bindings: &[String],
    let_path: &[PathElement],
    symtab: &mut SymbolTable,
    ctx: &ValidationContext,
    host_context: openjd_expr::HostContext,
    errors: &mut ValidationErrors,
    include: impl Fn(usize) -> bool,
) {
    let ev = FsEval::new(ctx, host_context);
    for (j, binding) in bindings.iter().enumerate() {
        if !include(j) {
            continue;
        }
        let Some(eq_pos) = binding.find('=') else {
            continue;
        };
        if binding[..eq_pos].trim().is_empty() || binding[eq_pos + 1..].trim().is_empty() {
            continue;
        }
        evaluate_let_binding(
            binding,
            eq_pos,
            &path_index(let_path, j),
            false,
            symtab,
            &ev,
            errors,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Template validation's task scope types each task parameter's
    /// `Task.Param.*` and `Task.RawParam.*` by `TaskParameterType::expr_type`
    /// and `raw_expr_type`, as job
    /// creation's check scope does (see `create_job::instantiate`'s test).
    #[test]
    fn task_scope_types_task_parameters_by_their_type() {
        let jt = crate::template::test_support::template_with_every_task_parameter_type();
        let ctx = jt.default_validation_context();
        let f = FsCtx::new(&ctx, jt.parameter_definitions.as_deref());
        let step = jt.steps[0].as_step().unwrap();
        let symtab = f.task_scope(step, &SymbolTable::new());
        let defs = &step
            .parameter_space
            .as_ref()
            .unwrap()
            .task_parameter_definitions;
        assert_eq!(defs.len(), 5);
        for tp in defs {
            let t = tp.task_param_type();
            for (key, want) in [
                (format!("Task.Param.{}", tp.name()), t.expr_type()),
                (format!("Task.RawParam.{}", tp.name()), t.raw_expr_type()),
            ] {
                assert_eq!(
                    symtab.get_value(&key),
                    Some(&ExprValue::unresolved(want)),
                    "{key}"
                );
            }
        }
    }

    /// The charge for one kept binding covers its deque slots, its entry in
    /// the bindings vector, its name, and its value.
    #[test]
    fn retained_bindings_charge_every_allocation() {
        let mut symtab = SymbolTable::new();
        symtab.set("ab", ExprValue::String("xyz".into())).unwrap();
        let scope = StepLetScope {
            symtab,
            names: HashSet::from(["ab".to_string()]),
        };
        let kept = RetainedBindings::from_scope(0, scope).unwrap();
        assert_eq!(
            kept.bytes(),
            2 * std::mem::size_of::<RetainedBindings>()
                + std::mem::size_of::<(String, ExprValue)>()
                + 2
                + 3
        );
    }
}
