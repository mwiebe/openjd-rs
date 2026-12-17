// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Running a loop (`CONTROL_FLOW`, RFC 0013 §Running a loop).
//!
//! A loop is bound like a Step, by [`bind_loop`], with four groups in
//! order: enablement (`enableIf`), bound (`maxIterations`), strand
//! enumeration (the `parameterSpace`, of a loop that has one), and start
//! (each `initial`, then the first `while`, for each strand). `create_job`
//! calls it for every loop with the values concrete then, and
//! [`advance_loop_binding`] with more.
//!
//! A bound loop runs one strand of iterations, or one per combination of its
//! `parameterSpace` (RFC 0013 §Strands), each named by its position. Each
//! strand runs one iteration after another. [`start_iteration`] creates
//! an instance of every body Step for one iteration, bound through the Step
//! binding core with the iteration's `Loop.*` values as one more layer of its
//! symbol table, and [`advance_body_step_binding`] advances an instance as
//! `advance_step_binding` advances a Step. When every instance has succeeded
//! or been skipped, [`evaluate_iteration_boundary`] evaluates the loop
//! outputs, `until`, `next`, `while`, and the bound, in that order, and
//! decides whether the strand continues. [`end_without_iterations`] ends a
//! strand whose first `while` is `false`. [`end_strand`] records each
//! strand's result as it ends, and [`collect_loop_outputs`] turns them into
//! the loop's outputs, lists over the strands for a loop with a
//! `parameterSpace`.
//!
//! The model never sees a Task attempt, so every error these functions return
//! for the loop is final (RFC 0013 §Failure). A caller that sees a body Task
//! fail decides whether that failure is recoverable.

use std::collections::BTreeSet;

use indexmap::IndexMap;
use openjd_expr::path_mapping::PathFormat;
use openjd_expr::symbol_table::{SymbolTable, SymbolTableError};
use openjd_expr::{ExprType, ExprValue, FormatString};

use super::binding::{
    self, evaluate_condition, job_symbol_table, located, missing, steps_symbols, BindContext,
    Built, GroupFailure, StepSite,
};
use super::instantiate;
use super::loop_memory::{self, LoopMemory};
use super::EvalBudgets;
use crate::error::{path_field, path_index, ModelError, PathElement, ValidationErrors};
use crate::job::{
    self, binding::steps_key, BindingError, BindingSubject, BoundLoop, BoundaryOutcome, GroupState,
    KnownBeforeFailure, LoopBinding, LoopCondition, LoopEnd, LoopError, LoopErrorField,
    LoopExpression, LoopIteration, LoopProgress, LoopResult, LoopStart, LoopStrandResults,
    MaterializationGroup, OutputVariable, PendingLoopBinding, StepBinding, StepInputs,
};
use crate::template::expr_field;
use crate::template::validate_v2023_09::steps_scope::StepLocation;
use crate::template::validate_v2023_09::EffectiveLimits;
use crate::template::{
    ExprField, IntOrFormatString, JobTemplate, StepEntry, StepLoop, StepTemplate,
};
use crate::types::{
    JobParameterType, JobParameterValues, OutputCollectMode, TaskParameterSet, TaskParameterType,
    ValidationContext,
};

/// The largest `maxIterations` (RFC 0013 §Limits item 1).
const MAX_ITERATIONS: i64 = 1000;

/// How a loop variable names itself in its messages.
const VARIABLE_LABEL: &str = "Loop variable";
/// How a loop output names itself in its messages.
const OUTPUT_LABEL: &str = "Loop output";

// ── Paths ─────────────────────────────────────────────────────────

fn entry_path(entry: usize) -> Vec<PathElement> {
    vec![
        PathElement::Field("steps".to_string()),
        PathElement::Index(entry),
    ]
}

fn loop_field_path(entry: usize, field: &str) -> Vec<PathElement> {
    path_field(&path_field(&entry_path(entry), "loop"), field)
}

fn variable_path(entry: usize, k: usize, field: &str) -> Vec<PathElement> {
    path_field(
        &path_index(
            &path_field(&path_field(&entry_path(entry), "loop"), "variables"),
            k,
        ),
        field,
    )
}

fn output_path(entry: usize, k: usize) -> Vec<PathElement> {
    path_index(&path_field(&entry_path(entry), "outputVariables"), k)
}

fn body_path(entry: usize, j: usize) -> Vec<PathElement> {
    path_index(&loop_field_path(entry, "steps"), j)
}

/// `message` as a one-error `ModelValidation` at `path`.
pub(super) fn error_at(path: &[PathElement], message: String) -> ModelError {
    let mut errors = ValidationErrors::default();
    errors.add(path, message);
    match errors.into_result("JobTemplate") {
        Err(e) => e,
        Ok(()) => unreachable!("one error was added"),
    }
}

fn is_path_type(ty: JobParameterType) -> bool {
    matches!(ty, JobParameterType::Path | JobParameterType::ListPath)
}

// ── The `Loop.*` layer ────────────────────────────────────────────

/// The `Loop.*` and `RawLoop.*` values of one iteration of one strand of a
/// loop, as one more layer of a body Step instance's symbol table (RFC 0013
/// §The `Loop.*` scope).
pub(super) struct LoopLayer<'a> {
    pub(super) step_loop: &'a StepLoop,
    pub(super) iteration: u32,
    pub(super) values: &'a IndexMap<String, ExprValue>,
    /// The strand's loop parameter values (empty without a
    /// `parameterSpace`).
    pub(super) params: &'a TaskParameterSet,
}

impl LoopLayer<'_> {
    /// Set `Loop.Iteration`, `Loop.<V>` and `RawLoop.<V>` for each variable,
    /// and `Loop.Param.<N>` and `RawLoop.Param.<N>` for each loop parameter,
    /// in `symtab`. A value whose type is or contains `path` gets only its
    /// `RawLoop` form: the model resolves nothing on the worker host, where
    /// the `Loop` form is derived from it.
    pub(super) fn set_symbols(&self, symtab: &mut SymbolTable) -> Result<(), SymbolTableError> {
        set_loop_symbols(symtab, self.step_loop, self.iteration, self.values)?;
        set_param_symbols(symtab, self.params)
    }

    /// Store each path-typed loop variable that bound Step `step`'s
    /// worker-resolved fields read, as `Loop.<V>` or `RawLoop.<V>`, in its
    /// `resolved_symtab` as `RawLoop.<V>`, a `string` (or list of strings) in
    /// the submission path context, and record it in
    /// [`job::Step::path_inputs`]. The Session sets `RawLoop.<V>` from it and
    /// maps `Loop.<V>` forward (RFC 0013 §`<LoopVariableDefinition>`).
    pub(super) fn store_path_values(
        &self,
        step: &mut job::Step,
        st: &StepTemplate,
    ) -> Result<(), ModelError> {
        let accessed = instantiate::collect_all_accessed_symbols(
            Some(&step.script),
            &step.step_environments,
            st.let_bindings.as_deref(),
        );
        let reads = |name: &str| {
            accessed.iter().any(|s| {
                [format!("Loop.{name}"), format!("RawLoop.{name}")]
                    .iter()
                    .any(|k| s == k || s.starts_with(&format!("{k}.")))
            })
        };
        let mut stored = Vec::new();
        for (name, v) in self.params {
            if v.param_type != TaskParameterType::Path || !reads(&format!("Param.{name}")) {
                continue;
            }
            stored.push((
                format!("RawLoop.Param.{name}"),
                ExprValue::String(v.value.to_display_string()),
                ExprType::PATH,
            ));
        }
        for var in self.step_loop.variables() {
            if !is_path_type(var.job_param_type()) || !reads(var.name()) {
                continue;
            }
            let Some(value) = self.values.get(var.name()) else {
                continue;
            };
            let Some(strings) = binding::path_as_strings(value) else {
                continue;
            };
            stored.push((
                format!("RawLoop.{}", var.name()),
                strings,
                value.expr_type(),
            ));
        }
        if stored.is_empty() {
            return Ok(());
        }
        let mut symtab = match &step.resolved_symtab {
            Some(s) => s
                .to_symtab(PathFormat::Posix)
                .map_err(ModelError::DecodeValidation)?,
            None => SymbolTable::new(),
        };
        for (symbol, strings, ty) in stored {
            symtab.set(&symbol, strings)?;
            step.path_inputs.retain(|p| p.symbol != symbol);
            step.path_inputs.push(job::PathInput { symbol, ty });
        }
        step.resolved_symtab = Some(openjd_expr::SerializedSymbolTable::from_symtab(&symtab));
        Ok(())
    }
}

/// Set `Loop.Param.<N>` and `RawLoop.Param.<N>` for each of a strand's loop
/// parameters `params`: a `PATH` parameter only as `RawLoop.Param.<N>`, a
/// `path` in the submission path context.
fn set_param_symbols(
    symtab: &mut SymbolTable,
    params: &TaskParameterSet,
) -> Result<(), SymbolTableError> {
    for (name, v) in params {
        if v.param_type == TaskParameterType::Path {
            let text = v.value.to_display_string();
            symtab.set(
                &format!("RawLoop.Param.{name}"),
                ExprValue::new_path(text, PathFormat::Posix),
            )?;
        } else {
            symtab.set(&format!("Loop.Param.{name}"), v.value.clone())?;
            symtab.set(&format!("RawLoop.Param.{name}"), v.value.clone())?;
        }
    }
    Ok(())
}

fn set_loop_symbols(
    symtab: &mut SymbolTable,
    l: &StepLoop,
    iteration: u32,
    values: &IndexMap<String, ExprValue>,
) -> Result<(), SymbolTableError> {
    symtab.set("Loop.Iteration", ExprValue::Int(i64::from(iteration)))?;
    for var in l.variables() {
        let Some(value) = values.get(var.name()) else {
            continue;
        };
        if !is_path_type(var.job_param_type()) {
            symtab.set(&format!("Loop.{}", var.name()), value.clone())?;
        }
        symtab.set(&format!("RawLoop.{}", var.name()), value.clone())?;
    }
    Ok(())
}

// ── Evaluating a declared value ───────────────────────────────────

/// Evaluate `fs` with target type `ty` (not optional, so EXPR reports a
/// `null` result as an error), and convert the result to `ty`. Errors are at `path`, prefixed
/// `subject: ` (such as `Loop variable 'N'`); one that has no caret ends
/// with a line holding the expression.
fn evaluate_typed(
    fs: &FormatString,
    ty: &ExprType,
    type_name: &str,
    subject: &str,
    symtab: &SymbolTable,
    budgets: EvalBudgets,
    path: &[PathElement],
) -> Result<Typed, ModelError> {
    let fail = |message: String| error_at(path, format!("{subject}: {message}"));
    let with_expression =
        |message: String| format!("{message}\n  {}", crate::outputs::shorten(fs.raw()));
    let value = fs
        .resolve_with(symtab, &budgets.fs_options().with_target_type(ty))
        .map_err(|e| fail(super::job_outputs::evaluation_message(&e)))?;
    // No `path` value here is a URI in `PathFormat::Uri`: the evaluator
    // makes paths in its own format, and `StepInputs` holds a reported URI
    // in that format too.
    // A float keeps its spelling up to the length a stored float may
    // (`cap_float_spellings`), so a loop holds no more than its values'
    // measured size allows (RFC 0013 §Limits item 4).
    let mut converted = if value.expr_type() == *ty {
        crate::outputs::cap_float_spellings(value)
    } else {
        value
            .clone()
            .coerce(ty, PathFormat::Posix)
            .map(crate::outputs::cap_float_spellings)
            .map_err(|e| {
                fail(with_expression(format!(
                    "value {} does not convert to {type_name}: {}",
                    crate::outputs::quote(&value.to_display_string()),
                    crate::outputs::shorten(&e)
                )))
            })?
    };
    // The loop stores the value for the rest of the iteration or longer, so
    // it keeps no spare list capacity its measure does not count.
    loop_memory::shrink_lists(&mut converted);
    Ok(Typed {
        // A RANGE_EXPR value written as text is checked in that spelling as
        // well as in its canonical form (Template Schemas §2.10 and §4.5
        // item 4, RFC 0013 `<LoopVariableDefinition>` and
        // `<LoopOutputVariableDefinition>` item 6).
        checked: super::job_outputs::range_expr_as_written(fs, ty, symtab, budgets)
            .unwrap_or_else(|| converted.clone()),
        value: converted,
    })
}

/// A loop value, converted to its type, with the value its constraints are
/// checked against: the same, except for a RANGE_EXPR written as text.
struct Typed {
    value: ExprValue,
    checked: ExprValue,
}

/// `message` with a line holding `fs`, for a check that has no caret.
fn with_expression(message: String, fs: &FormatString) -> String {
    format!("{message}\n  {}", crate::outputs::shorten(fs.raw()))
}

/// The element type of a list output type.
fn element_type(ty: JobParameterType) -> ExprType {
    ty.expr_type()
        .list_element_type()
        .cloned()
        .unwrap_or(ExprType::NULLTYPE)
}

// ── The size limit ────────────────────────────────────────────────

/// The bytes of `value`'s JSON serialization, as a value of a loop variable,
/// loop output, or job output is measured (RFC 0013 §Limits item 4, RFC 0011
/// §Job outputs item 7 and §Limits): no
/// whitespace; a string or path's text as a JSON string with RFC 8785's
/// escapes; a float in its ECMAScript number form (`2`, `1.5e-7`, `1e+300`),
/// whatever spelling it keeps ([`held_float_len`]);
/// an int in plain decimal; a range expression as a JSON string of its
/// canonical form; and a list as an array. Measured without building the
/// JSON, since a loop measures every value it holds at each boundary.
pub(super) fn json_len(value: &ExprValue) -> usize {
    fn array<T>(items: &[T], len: impl Fn(&T) -> usize) -> usize {
        2 + items.iter().map(len).sum::<usize>() + items.len().saturating_sub(1)
    }
    match value {
        ExprValue::Null => 4,
        ExprValue::Bool(b) => bool_len(*b),
        ExprValue::Int(i) => int_len(*i),
        ExprValue::Float(f) => held_float_len(f),
        ExprValue::String(s) => string_len(s),
        ExprValue::Path { value, .. } => string_len(value),
        ExprValue::ListBool(v) => array(v, |b| bool_len(*b)),
        ExprValue::ListInt(v) => array(v, |i| int_len(*i)),
        ExprValue::ListFloat(v) => array(v, held_float_len),
        ExprValue::ListString(v, _) | ExprValue::ListPath(v, _, _) => array(v, |s| string_len(s)),
        ExprValue::ListList(v, _, _) => array(v, json_len),
        other => string_len(&other.to_display_string()),
    }
}

/// A float's measure: its ECMAScript number form, whatever spelling it
/// keeps, as RFC 0013 §Limits item 4 and RFC 0011 §Limits measure it, so a
/// loop the RFC says every scheduler must accept (at least 1 MiB) is never
/// refused. What a loop holds in memory can be a multiple of this measure
/// (see `specs/model/job-creation.md` § Limits).
fn held_float_len(f: &openjd_expr::value::Float64) -> usize {
    float_len(f.value())
}

/// The bytes of each element of a list as JSON, with no brackets or
/// separators (an `APPEND` output, RFC 0013 §Limits item 4); `None` for a
/// value that is not a list.
fn elements_json_len(value: &ExprValue) -> Option<usize> {
    fn sum<T>(items: &[T], len: impl Fn(&T) -> usize) -> usize {
        items.iter().map(len).sum()
    }
    Some(match value {
        ExprValue::ListBool(v) => sum(v, |b| bool_len(*b)),
        ExprValue::ListInt(v) => sum(v, |i| int_len(*i)),
        ExprValue::ListFloat(v) => sum(v, held_float_len),
        ExprValue::ListString(v, _) | ExprValue::ListPath(v, _, _) => sum(v, |s| string_len(s)),
        ExprValue::ListList(v, _, _) => sum(v, json_len),
        _ => return None,
    })
}

fn bool_len(b: bool) -> usize {
    if b {
        4
    } else {
        5
    }
}

fn int_len(i: i64) -> usize {
    let digits = i
        .unsigned_abs()
        .checked_ilog10()
        .map_or(1, |d| d as usize + 1);
    digits + usize::from(i < 0)
}

/// The bytes of `s` as a JSON string under RFC 8785: `"` and `\` and the
/// short escapes (`\b`, `\t`, `\n`, `\f`, `\r`) take two bytes, any other
/// control character `\u00xx` six, and everything else its UTF-8 bytes.
fn string_len(s: &str) -> usize {
    // Most text has nothing to escape; this count vectorizes, so the
    // per-byte match below runs only for text that does.
    let special = s
        .bytes()
        .filter(|&b| b < 0x20 || b == b'"' || b == b'\\')
        .count();
    if special == 0 {
        return s.len() + 2;
    }
    2 + s
        .bytes()
        .map(|b| match b {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
        .sum::<usize>()
}

/// The bytes of `f` in ECMAScript's `Number::toString` form (RFC 8785 §3.2.2.3):
/// the shortest digits that round-trip, written in plain decimal when the
/// decimal exponent is from -6 to 20 and in exponent form (`1e+21`,
/// `1.5e-7`) otherwise. `-0` is `0`.
fn float_len(f: f64) -> usize {
    if f == 0.0 {
        return 1;
    }
    if !f.is_finite() {
        // A float value is finite (EXPR refuses NaN and infinity); JSON has
        // no spelling for one, so count EXPR's.
        return f.to_string().len();
    }
    // `{:e}` gives the shortest round-trip digits as `d.ddde<E>`.
    let sci = format!("{:e}", f.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let k = mantissa.bytes().filter(u8::is_ascii_digit).count();
    let e: i64 = exp.parse().unwrap_or(0);
    // The value is 0.d1..dk × 10^n.
    let n = e + 1;
    let k_i = k as i64;
    let body = if k_i <= n && n <= 21 {
        n
    } else if 0 < n && n <= 21 {
        k_i + 1
    } else if -6 < n && n <= 0 {
        2 - n + k_i
    } else {
        let exp_digits = int_len((n - 1).abs());
        k_i + i64::from(k > 1) + 2 + exp_digits as i64
    };
    body as usize + usize::from(f < 0.0)
}

/// The bytes of a loop's current output values (RFC 0013 §Limits item 4,
/// plan A21): each `LAST` output's value as JSON, or nothing while it is
/// `null` (no value yet); and each `APPEND` output's elements, each as JSON,
/// so an output with no elements yet counts nothing.
fn outputs_size(job_loop: &job::Loop, outputs: &IndexMap<String, ExprValue>) -> usize {
    job_loop
        .output_variables
        .iter()
        .filter_map(|o| outputs.get(&o.name).map(|v| (o, v)))
        .map(|(o, v)| match (o.collect, v) {
            (_, ExprValue::Null) => 0,
            (OutputCollectMode::Append, v) => elements_json_len(v).unwrap_or_else(|| json_len(v)),
            (_, v) => json_len(v),
        })
        .sum()
}

/// Check RFC 0013 §Limits item 4, `CallerLimits::max_loop_value_bytes`, on
/// `variables` and `outputs`, a strand's (labeled `strand` in a loop with a
/// `parameterSpace`): the limit applies per strand. The error is at the
/// loop's path.
/// `outputs_bytes` is [`outputs_size`] of the loop's outputs, measured once
/// by a caller that checks them with more than one set of variables.
fn check_size(
    ctx: &ValidationContext,
    job_loop: &job::Loop,
    strand: Option<&str>,
    variables: &IndexMap<String, ExprValue>,
    outputs_bytes: usize,
) -> Result<(), ModelError> {
    let Some(max) = ctx.caller_limits.max_loop_value_bytes else {
        return Ok(());
    };
    // Each variable's value as JSON.
    let total = variables.values().map(json_len).sum::<usize>() + outputs_bytes;
    if total > max {
        let bytes = |n: usize| format!("{n} byte{}", if n == 1 { "" } else { "s" });
        let whose = match strand {
            Some(s) => format!("Loop '{}' strand [{s}]: the strand's", job_loop.name),
            None => format!("Loop '{}': its", job_loop.name),
        };
        return Err(error_at(
            &entry_path(job_loop.entry_index),
            format!(
                "{whose} loop variable and loop output values total {}, over the limit of {}.",
                bytes(total),
                bytes(max)
            ),
        ));
    }
    Ok(())
}

// ── Loop binding ──────────────────────────────────────────────────

/// The `Steps.*` inputs of a loop's groups. The bound group reads none
/// (template validation guarantees it).
struct LoopGroups {
    enablement: BTreeSet<String>,
    strands: BTreeSet<String>,
    start: BTreeSet<String>,
}

impl LoopGroups {
    /// The groups of `l`, a loop of `jt`.
    fn of(jt: &JobTemplate, l: &StepLoop) -> Self {
        let profile = binding::template_expr_profile(jt);
        let enablement = l
            .enable_if
            .as_ref()
            .map(|f| steps_symbols(expr_field::accessed_symbols_with_profile(f, &profile)))
            .unwrap_or_default();
        let mut strands = BTreeSet::new();
        for tp in l
            .parameter_space
            .iter()
            .flat_map(|ps| &ps.task_parameter_definitions)
        {
            for fs in instantiate::task_parameter_format_strings(tp) {
                strands.extend(steps_symbols(fs.accessed_symbols()));
            }
        }
        let mut start = BTreeSet::new();
        for var in l.variables() {
            start.extend(steps_symbols(var.initial().accessed_symbols()));
        }
        if let Some(f) = &l.loop_definition.while_condition {
            start.extend(steps_symbols(expr_field::accessed_symbols_with_profile(
                f, &profile,
            )));
        }
        Self {
            enablement,
            strands,
            start,
        }
    }

    fn all(&self) -> impl Iterator<Item = &String> {
        self.enablement
            .iter()
            .chain(&self.strands)
            .chain(&self.start)
    }

    fn producers(&self) -> Vec<String> {
        let set: BTreeSet<String> = self
            .all()
            .filter_map(|s| s.split('.').nth(1).map(str::to_string))
            .collect();
        set.into_iter().collect()
    }
}

/// The job form of loop `l`, entry `entry` of the template's `steps`, before
/// anything of it is evaluated.
fn loop_shell(l: &StepLoop, entry: usize) -> job::Loop {
    job::Loop {
        name: l.name.clone(),
        description: l.description.as_ref().map(|d| d.0.clone()),
        entry_index: entry,
        dependencies: l
            .dependencies
            .as_ref()
            .map(|deps| {
                deps.iter()
                    .filter_map(|d| d.step())
                    .map(|name| job::StepDependency {
                        depends_on: name.to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|deps| !deps.is_empty()),
        condition: if l.loop_definition.until_condition.is_some() {
            LoopCondition::Until
        } else {
            LoopCondition::While
        },
        has_parameter_space: l.parameter_space.is_some(),
        variables: l
            .variables()
            .iter()
            .map(|v| v.to_output_variable())
            .collect(),
        output_variables: l
            .output_variables_list()
            .iter()
            .map(|o| o.to_output_variable())
            .collect(),
        body: l.body().iter().map(|s| s.name.clone()).collect(),
        binding: LoopBinding::Skipped,
        body_environment_selections: Vec::new(),
    }
}

/// The `Steps.*` values concrete at job creation for loop `l`.
pub(super) fn loop_creation_inputs(
    jt: &JobTemplate,
    l: &StepLoop,
    built: &[Option<Built>],
    cache: &mut StepInputs,
    memory: Option<usize>,
) -> Result<StepInputs, ModelError> {
    let groups = LoopGroups::of(jt, l);
    binding::creation_inputs(
        jt,
        l.dependencies.as_deref().unwrap_or(&[]),
        groups.all(),
        built,
        cache,
        memory,
    )
}

/// Bind loop `l`, entry `entry` of the template's `steps`, as far as `inputs`
/// allow (RFC 0013 §Loop binding): `PendingInputs`, `Bound`, or `Skipped`; or
/// the first group that failed. `prior` is the loop from an earlier call,
/// whose known groups are kept; `None` at job creation.
pub(super) fn bind_loop(
    cx: &BindContext<'_>,
    entry: usize,
    l: &StepLoop,
    prior: Option<&job::Loop>,
    inputs: &StepInputs,
) -> Result<job::Loop, GroupFailure> {
    use MaterializationGroup::{Enablement, LoopBound, LoopStart as Start, StrandEnumeration};
    let groups = LoopGroups::of(cx.jt, l);
    let mut job_loop = loop_shell(l, entry);
    // The body Steps' Environment selections are worked out once, by
    // `create_job`, and kept through every later binding call.
    if let Some(prior) = prior {
        job_loop
            .body_environment_selections
            .clone_from(&prior.body_environment_selections);
    }
    let prior_pending = match prior.map(|p| &p.binding) {
        Some(LoopBinding::PendingInputs(p)) => Some(p),
        _ => None,
    };
    let mut symtab = cx.symtab.clone();
    let internal = |e: SymbolTableError| GroupFailure::abort(Enablement, ModelError::from(e));
    if cx.has_expr {
        // `Step.Name` in a loop's `enableIf` is the loop's name.
        symtab
            .set("Step.Name", ExprValue::String(l.name.clone()))
            .map_err(internal)?;
    }
    for sym in groups.all() {
        inputs.put(sym, &mut symtab).map_err(internal)?;
    }

    // ── Enablement ──
    if !prior_pending.is_some_and(|p| p.enablement.is_known()) {
        let waiting = missing(&groups.enablement, inputs);
        if !waiting.is_empty() {
            job_loop.binding = LoopBinding::PendingInputs(PendingLoopBinding {
                enablement: GroupState::Waiting { on: waiting },
                bound: GroupState::Waiting { on: Vec::new() },
                strand_enumeration: if l.parameter_space.is_some() {
                    GroupState::Waiting {
                        on: missing(&groups.strands, inputs),
                    }
                } else {
                    GroupState::Known(None)
                },
                start: GroupState::Waiting {
                    on: missing(&groups.strands, inputs)
                        .into_iter()
                        .chain(missing(&groups.start, inputs))
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect(),
                },
                producers: groups.producers(),
            });
            return Ok(job_loop);
        }
        let enabled = evaluate_condition(
            cx.jt,
            l.enable_if.as_ref(),
            &symtab,
            cx.budgets,
            &path_field(&entry_path(entry), "enableIf"),
        )
        .map_err(|e| GroupFailure::abort(Enablement, e))?;
        if !enabled {
            job_loop.binding = LoopBinding::Skipped;
            return Ok(job_loop);
        }
    }

    // ── Bound ──
    let max_iterations = match prior_pending.map(|p| &p.bound) {
        Some(GroupState::Known(n)) => *n,
        _ => evaluate_max_iterations(cx, l, entry, &symtab)
            .map_err(|e| GroupFailure::abort(LoopBound, e))?,
    };
    let pending = |strand_enumeration, start| {
        LoopBinding::PendingInputs(PendingLoopBinding {
            enablement: GroupState::Known(()),
            bound: GroupState::Known(max_iterations),
            strand_enumeration,
            start,
            producers: groups.producers(),
        })
    };

    // ── Strand enumeration ──
    let space = match prior_pending.map(|p| &p.strand_enumeration) {
        Some(GroupState::Known(space)) => space.clone(),
        _ if l.parameter_space.is_none() => None,
        _ => {
            let waiting = missing(&groups.strands, inputs);
            if !waiting.is_empty() {
                // The start group's inputs include strand enumeration's
                // result, so it waits on what that group waits on too.
                let start: BTreeSet<String> = waiting
                    .iter()
                    .cloned()
                    .chain(missing(&groups.start, inputs))
                    .collect();
                job_loop.binding = pending(
                    GroupState::Waiting { on: waiting },
                    GroupState::Waiting {
                        on: start.into_iter().collect(),
                    },
                );
                return Ok(job_loop);
            }
            Some(
                enumerate_strands(cx, l, entry, &symtab)
                    .map_err(|e| GroupFailure::abort(StrandEnumeration, e))?,
            )
        }
    };

    // ── Start ──
    let waiting = missing(&groups.start, inputs);
    if !waiting.is_empty() {
        job_loop.binding = pending(
            GroupState::Known(space),
            GroupState::Waiting { on: waiting },
        );
        return Ok(job_loop);
    }
    let strands = match evaluate_start(cx, l, entry, &job_loop, space.as_ref(), &symtab) {
        Ok(strands) => strands,
        Err(e) => {
            let failure = GroupFailure::abort(Start, e);
            if space.is_none() {
                return Err(failure);
            }
            // A start group that fails once the strands are known keeps
            // them known (RFC 0013 §Loop binding): the failure carries the
            // loop as bound so far, its start group waiting.
            job_loop.binding = pending(
                GroupState::Known(space),
                GroupState::Waiting { on: waiting },
            );
            return Err(failure.keeping(KnownBeforeFailure::Loop(Box::new(job_loop))));
        }
    };
    job_loop.binding = LoopBinding::Bound(
        BoundLoop::new(max_iterations, space, strands)
            .map_err(|e| GroupFailure::abort(Start, e))?,
    );
    Ok(job_loop)
}

/// The strand enumeration group of loop `l` with a `parameterSpace`, entry
/// `entry` (RFC 0013 §Loop binding item 3): the space, resolved as a Step's
/// Task enumeration group is, with the same checks of its ranges and
/// associations, and then the strand limit: [`job::strand_charge`] of its
/// strands within the expression memory limit (RFC 0013 §Limits item 6).
/// A strand is not a Task, so the Task-count limits do not count it.
fn enumerate_strands(
    cx: &BindContext<'_>,
    l: &StepLoop,
    entry: usize,
    symtab: &SymbolTable,
) -> Result<job::StepParameterSpace, ModelError> {
    let ps_path = path_field(&entry_path(entry), "parameterSpace");
    let tpd_path = path_field(&ps_path, "taskParameterDefinitions");
    let Some(ps) = &l.parameter_space else {
        return Err(ModelError::Compatibility(format!(
            "loop '{}' has no parameterSpace.",
            l.name
        )));
    };
    let space = super::ranges::resolve_parameter_space_by_field(
        ps,
        symtab,
        cx.limits,
        cx.budgets,
        super::ranges::RangeRules {
            expr: cx.has_expr,
            control_flow: true,
        },
    )
    .map_err(|(k, e)| located(&path_field(&path_index(&tpd_path, k), e.field), &e.error))?;
    let strands = crate::step_param_space::StepParameterSpaceIterator::new(&space)
        .map_err(|e| located(&ps_path, &e))?
        .len();
    check_strand_limit(cx.ctx, l, &space, strands).map_err(|e| match e {
        StrandLimit::Over(m) => error_at(&ps_path, m),
        StrandLimit::Space(e) => located(&ps_path, &e),
    })?;
    Ok(space)
}

/// Why [`check_strand_limit`] refused a loop's strands.
enum StrandLimit {
    /// They are over the limit, with this message.
    Over(String),
    /// The space could not be walked.
    Space(ModelError),
}

/// The strand limits of RFC 0013 §Limits item 6: `strands` strands may each
/// hold item 4's floor within `CallerLimits::max_loop_memory_bytes`
/// ([`LoopMemory::floor_strand_cap`]), and `strands` strands of
/// `space`, charged [`job::strand_charge`] with `l`'s loop parameters and
/// loop outputs as the elements of each and the strands' loop parameter
/// values at their size ([`job::strand_parameter_value_bytes`]), fit the
/// expression memory limit (`CallerLimits::max_eval_memory_bytes`, EXPR's
/// default when unset). The count alone is checked first, so a space with
/// more strands than could fit is refused without being walked.
fn check_strand_limit(
    ctx: &ValidationContext,
    l: &StepLoop,
    space: &job::StepParameterSpace,
    strands: u64,
) -> Result<(), StrandLimit> {
    let values = l
        .variables()
        .len()
        .saturating_add(l.output_variables_list().len());
    if let Some(cap) = LoopMemory::floor_strand_cap(ctx, values).filter(|cap| strands > *cap) {
        return Err(StrandLimit::Over(format!(
            "Loop '{}' has {strands} strands, over this implementation's limit on strands: for every strand to hold RFC 0013 §Limits item 4's 1 MiB of loop values, at most {cap} fit its loop memory limit of {} bytes, which the caller's max_loop_memory_bytes sets (RFC 0013 §Limits item 6).",
            l.name,
            ctx.caller_limits.max_loop_memory_bytes.unwrap_or(usize::MAX),
        )));
    }
    let limit = ctx
        .caller_limits
        .max_eval_memory_bytes
        .unwrap_or(openjd_expr::DEFAULT_MEMORY_LIMIT) as u128;
    let elements = l
        .parameter_space
        .as_ref()
        .map_or(0, |ps| ps.task_parameter_definitions.len())
        .saturating_add(l.output_variables_list().len());
    let elements = u64::try_from(elements).unwrap_or(u64::MAX);
    let fixed = job::strand_charge(strands, elements, 0);
    let value_bytes = if fixed <= limit {
        job::strand_parameter_value_bytes(space).map_err(StrandLimit::Space)?
    } else {
        0
    };
    let charge = job::strand_charge(strands, elements, value_bytes);
    if charge <= limit {
        return Ok(());
    }
    let values = if value_bytes == 0 {
        String::new()
    } else {
        format!(
            ", and {} for each byte of their loop parameter values, {value_bytes} bytes together",
            job::STRAND_VALUE_COPIES
        )
    };
    Err(StrandLimit::Over(format!(
        "Loop '{}' has {strands} strands, over this implementation's limit on strands: at {} bytes a strand ({} for the strand and {} for each of its {elements} loop parameters and outputs){values}, they are charged {charge} bytes, more than the expression memory limit of {limit} bytes (RFC 0013 §Limits item 6).",
        l.name,
        job::strand_charge(1, elements, 0),
        job::STRAND_BYTES,
        job::STRAND_ELEMENT_BYTES
    )))
}

/// The bound group: `maxIterations`, an integer from 1 to 1,000.
fn evaluate_max_iterations(
    cx: &BindContext<'_>,
    l: &StepLoop,
    entry: usize,
    symtab: &SymbolTable,
) -> Result<u32, ModelError> {
    let path = loop_field_path(entry, "maxIterations");
    let n = match &l.loop_definition.max_iterations {
        IntOrFormatString::Int(n) => *n,
        IntOrFormatString::FormatString(fs) => {
            let value = fs
                .resolve_with(
                    symtab,
                    &cx.budgets.fs_options().with_target_type(&ExprType::INT),
                )
                .map_err(|e| located(&path, &ModelError::Expression(e)))?;
            match value.clone().coerce(&ExprType::INT, PathFormat::Posix) {
                Ok(ExprValue::Int(n)) => n,
                _ => {
                    return Err(error_at(
                        &path,
                        with_expression(
                            format!(
                                "maxIterations must be an integer; it is {}.",
                                crate::outputs::quote(&value.to_display_string())
                            ),
                            fs,
                        ),
                    ))
                }
            }
        }
    };
    if !(1..=MAX_ITERATIONS).contains(&n) {
        let mut message = format!("maxIterations must be from 1 to 1000; it is {n}.");
        if let IntOrFormatString::FormatString(fs) = &l.loop_definition.max_iterations {
            message = with_expression(message, fs);
        }
        return Err(error_at(&path, message));
    }
    // 1 to 1,000 fits.
    Ok(n as u32)
}

/// The start group, for each strand of `space` in parameter-space
/// iteration order (one strand, with no loop parameters, when `space` is
/// `None`): each `initial` in declaration order, with `Loop.Param.*` and
/// `RawLoop.Param.*` holding the strand's values, converted and checked
/// against its variable's constraints, then the size limit on the strand's
/// values, then the first `while` with `Loop.Iteration` 0 and the initial
/// values. `CallerLimits::max_loop_memory_bytes` counts every strand's
/// values so far. An error names the strand.
fn evaluate_start(
    cx: &BindContext<'_>,
    l: &StepLoop,
    entry: usize,
    job_loop: &job::Loop,
    space: Option<&job::StepParameterSpace>,
    symtab: &SymbolTable,
) -> Result<Vec<LoopStart>, ModelError> {
    let iter = space
        .map(crate::step_param_space::StepParameterSpaceIterator::new)
        .transpose()?;
    let count = match &iter {
        Some(it) => usize::try_from(it.len()).map_err(|_| {
            ModelError::Compatibility(format!(
                "loop '{}' has more strands than this platform can address.",
                l.name
            ))
        })?,
        None => 1,
    };
    // openjd-rs's memory limit, checked as each value is evaluated, so a loop
    // over it fails without holding more than the value it has just made.
    let memory = LoopMemory::of(cx.ctx);
    let empty_outputs = job::step_loop_empty_outputs(job_loop);
    let empty_len = memory
        .as_ref()
        .map_or(0, |_| LoopMemory::values_len(&empty_outputs));
    // The bytes the strands evaluated so far hold, counted as a strand that
    // is not running ([`LoopMemory::start_len`]); each strand's own values
    // are counted as the running strand's while it is evaluated.
    let mut others = 0usize;
    let mut strands = Vec::new();
    // One table for every strand: each strand sets the same loop parameter
    // names, replacing the previous strand's values, so the job's table is
    // copied once, not once per strand.
    let mut strand_symtab = symtab.clone();
    // And, for a `while` loop, one table for every strand's first `while`,
    // which also reads the strand's `Loop.*` values.
    let mut while_symtab = l
        .loop_definition
        .while_condition
        .as_ref()
        .map(|_| symtab.clone());
    for strand in 0..count {
        let params = match &iter {
            Some(it) => it.get(strand as u64).ok_or_else(|| {
                ModelError::Compatibility(format!(
                    "loop '{}' has no strand {strand} in its parameter space.",
                    l.name
                ))
            })?,
            None => TaskParameterSet::new(),
        };
        let label = space.map(|_| job::strand_label(&params));
        set_param_symbols(&mut strand_symtab, &params)?;
        if let Some(t) = while_symtab.as_mut() {
            set_param_symbols(t, &params)?;
        }
        let mut held = others.saturating_add(empty_len);
        let start = evaluate_strand_start(
            cx,
            l,
            entry,
            job_loop,
            label.as_deref(),
            &strand_symtab,
            while_symtab.as_mut(),
            &empty_outputs,
            memory.as_ref().map(|m| (m, &mut held)),
        )?;
        others = others.saturating_add(LoopMemory::start_len(&start.initial));
        strands.push(start);
    }
    Ok(strands)
}

/// The start group of one strand, labeled `label` in a loop with a
/// `parameterSpace`, in `symtab`, which holds its loop parameters. A `while`
/// loop's first `while` is evaluated in `while_symtab`, which also holds
/// them, with the strand's `Loop.*` values set in it (replacing those of
/// the strand before). `memory` is the memory limit with the bytes every
/// strand's values so far take.
#[allow(clippy::too_many_arguments)]
fn evaluate_strand_start(
    cx: &BindContext<'_>,
    l: &StepLoop,
    entry: usize,
    job_loop: &job::Loop,
    label: Option<&str>,
    symtab: &SymbolTable,
    while_symtab: Option<&mut SymbolTable>,
    empty_outputs: &IndexMap<String, ExprValue>,
    mut memory: Option<(&LoopMemory, &mut usize)>,
) -> Result<LoopStart, ModelError> {
    let in_strand = label
        .map(|s| format!(", in strand [{s}]"))
        .unwrap_or_default();
    let mut initial = IndexMap::new();
    for (k, (var, decl)) in l.variables().iter().zip(&job_loop.variables).enumerate() {
        let path = variable_path(entry, k, "initial");
        let subject = format!("{VARIABLE_LABEL} '{}'{in_strand}", var.name());
        let Typed { value, checked } = evaluate_typed(
            var.initial(),
            &decl.param_type.expr_type(),
            decl.param_type.as_spec_str(),
            &subject,
            symtab,
            cx.budgets,
            &path,
        )?;
        OutputVariable::relabel(decl.check_constraints(&checked), VARIABLE_LABEL).map_err(|m| {
            let m = match label {
                Some(s) => format!("{m} (strand [{s}])"),
                None => m,
            };
            error_at(&path, with_expression(m, var.initial()))
        })?;
        if let Some((memory, held)) = memory.as_mut() {
            **held = held.saturating_add(LoopMemory::value_len(&value));
            memory.check(job_loop, **held, &entry_path(entry))?;
        }
        initial.insert(var.name().to_string(), value);
    }
    check_size(
        cx.ctx,
        job_loop,
        label,
        &initial,
        outputs_size(job_loop, empty_outputs),
    )?;
    let first_while = match &l.loop_definition.while_condition {
        None => None,
        Some(condition) => {
            // A caller that keeps no table for the first `while` gets a copy.
            let mut own = None;
            let symtab = match while_symtab {
                Some(t) => t,
                None => own.insert(symtab.clone()),
            };
            set_loop_symbols(symtab, l, 0, &initial)?;
            Some(
                evaluate_condition(
                    cx.jt,
                    Some(condition),
                    symtab,
                    cx.budgets,
                    &loop_field_path(entry, "while"),
                )
                .map_err(|e| in_strand_error(e, label))?,
            )
        }
    };
    Ok(LoopStart {
        initial,
        first_while,
    })
}

/// `e` with each message of a `ModelValidation` error followed by the
/// strand it is about, `(strand [<label>])`, for a strand of a loop with a
/// `parameterSpace`; `e` as it is otherwise.
fn in_strand_error(e: ModelError, label: Option<&str>) -> ModelError {
    match (e, label) {
        (ModelError::ModelValidation(mut errors), Some(s)) => {
            for err in &mut errors.errors {
                err.message = format!("{} (strand [{s}])", err.message);
            }
            ModelError::ModelValidation(errors)
        }
        (e, _) => e,
    }
}

/// The loop at `loop_index` of `job`, with its template, or the caller error.
fn job_loop_and_template<'a>(
    job_template: &'a JobTemplate,
    job: &'a job::Job,
    loop_index: usize,
) -> Result<(&'a job::Loop, &'a StepLoop), ModelError> {
    let Some(job_loop) = job.loops.get(loop_index) else {
        let n = job.loops.len();
        return Err(ModelError::Compatibility(format!(
            "the Job has {n} loop{}, so it has no loop {loop_index}.",
            if n == 1 { "" } else { "s" }
        )));
    };
    match job_template.steps.get(job_loop.entry_index) {
        Some(StepEntry::Loop(l)) if l.name == job_loop.name => Ok((job_loop, l)),
        _ => Err(ModelError::Compatibility(format!(
            "loop {loop_index} of the Job is '{}', at entry {} of the template's steps, but the template has no such loop there; pass the template the Job was created from.",
            job_loop.name, job_loop.entry_index
        ))),
    }
}

/// A [`BindContext`] over the job symbol table `symtab`, for `job`.
macro_rules! bind_context {
    ($jt:expr, $ctx:expr, $symtab:expr, $has_expr:expr, $limits:expr) => {
        BindContext {
            jt: $jt,
            ctx: $ctx,
            symtab: $symtab,
            has_expr: $has_expr,
            limits: $limits,
            budgets: EvalBudgets::from_ctx($ctx),
        }
    };
}

/// `e` as the enablement-group error of loop `name`'s binding.
fn binding_misuse(name: &str, e: ModelError) -> BindingError {
    misuse_of(name, BindingSubject::Loop, e)
}

/// `e` as the enablement-group error of body Step instance `instance`
/// (`<Loop>[<N>].<Step>`), which is a Step.
fn instance_misuse(instance: &str, e: ModelError) -> BindingError {
    misuse_of(instance, BindingSubject::Step, e)
}

fn misuse_of(name: &str, subject: BindingSubject, e: ModelError) -> BindingError {
    BindingError {
        step: name.to_string(),
        subject,
        group: MaterializationGroup::Enablement,
        errors: vec![e],
        known_before_failure: None,
    }
}

/// Advance the binding of pending loop `loop_index` of `job` with the
/// `Steps.*` values in `inputs` (RFC 0013 §Loop binding).
///
/// Evaluates every group of the loop that has not evaluated and whose inputs
/// are now concrete, in RFC 0013's order: enablement (`enableIf`) first, and
/// nothing else until it is `true`; then the bound (`maxIterations`, which
/// must be from 1 to 1,000); then, for a loop with a `parameterSpace`, strand
/// enumeration (the space, checked as a Step's, then the strand limit); then
/// the start group, for each strand in parameter-space iteration order (each
/// variable's `initial` in declaration order, converted and checked against
/// its type and constraints, and then `CallerLimits::max_loop_memory_bytes`
/// on every strand's values so far; then `CallerLimits::max_loop_value_bytes`
/// on the strand's initial values, then the first `while` with
/// `Loop.Iteration` 0). It stops at the first group that fails and returns
/// it: the loop is `FAILED`, finally.
///
/// Returns the loop with more known, `Bound` once every group has evaluated,
/// or `Skipped` when `enableIf` is `false`. A strand whose first `while` is
/// `false` has zero iterations ([`LoopStart::has_iterations`]); call
/// [`end_without_iterations`] once its dependencies are satisfied. Called on a
/// bound or skipped loop, or with no new inputs, it returns the loop
/// unchanged. The caller swaps the result into its Job.
///
/// `inputs` holds the loop's dependencies whose state is known (see
/// [`job::Loop::input_producers`]). `job_template`, `job_parameter_values`,
/// and `ctx` are the ones `job` was created from.
///
/// Caller errors are a `BindingError` whose error is a
/// [`ModelError::Compatibility`]: a `loop_index` past the Job's loops (with
/// `step` `#<index>`), or a template that does not have the loop at its
/// entry. Every other `BindingError` fails the loop.
pub fn advance_loop_binding(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    inputs: &StepInputs,
) -> Result<job::Loop, BindingError> {
    let name = job
        .loops
        .get(loop_index)
        .map_or(format!("#{loop_index}"), |l| l.name.clone());
    // Every caller error here is the loop's.
    let misuse = |e| binding_misuse(&name, e);
    let (job_loop, l) = job_loop_and_template(job_template, job, loop_index).map_err(misuse)?;
    if !matches!(job_loop.binding, LoopBinding::PendingInputs(_)) {
        return Ok(job_loop.clone());
    }
    let (symtab, has_expr) =
        job_symbol_table(job_template, job_parameter_values, ctx, job).map_err(misuse)?;
    let limits = EffectiveLimits::from_context(ctx);
    let cx = bind_context!(job_template, ctx, &symtab, has_expr, &limits);
    bind_loop(&cx, job_loop.entry_index, l, Some(job_loop), inputs).map_err(|f| {
        f.into_binding_error(
            &name,
            BindingSubject::Loop,
            binding::has_attachments(job_template, job),
        )
    })
}

// ── Iterations ────────────────────────────────────────────────────

/// A running strand: the bound loop at a `loop_index`, its template, its
/// bound, and the strand's loop parameters and label.
struct RunningStrand<'a> {
    job_loop: &'a job::Loop,
    l: &'a StepLoop,
    bound: &'a BoundLoop,
    /// The strand's loop parameter values (empty without a
    /// `parameterSpace`).
    params: TaskParameterSet,
    /// The strand's label, in a loop with a `parameterSpace`.
    label: Option<String>,
}

/// The strand of bound loop `loop_index` that `progress` is of, checked
/// against `progress`; or the caller error.
fn running_loop<'a>(
    job_template: &'a JobTemplate,
    job: &'a job::Job,
    loop_index: usize,
    progress: &LoopProgress,
) -> Result<RunningStrand<'a>, ModelError> {
    let (job_loop, l, bound, start) = bound_strand(job_template, job, loop_index, progress.strand)?;
    if !start.has_iterations() {
        return Err(ModelError::Compatibility(format!(
            "{} has zero iterations: its first while is false; end it with end_without_iterations.",
            strand_noun(job_loop, progress.strand)
        )));
    }
    if progress.iteration >= bound.max_iterations() {
        return Err(ModelError::Compatibility(format!(
            "loop '{}' has maxIterations {}, so it has no iteration {}.",
            job_loop.name,
            bound.max_iterations(),
            progress.iteration
        )));
    }
    check_progress(job_loop, progress)?;
    let params = bound.strand_parameters(progress.strand).ok_or_else(|| {
        ModelError::Compatibility(format!(
            "loop '{}' has no strand {} in its parameter space.",
            job_loop.name, progress.strand
        ))
    })?;
    let label = bound.parameter_space().map(|_| job::strand_label(&params));
    Ok(RunningStrand {
        job_loop,
        l,
        bound,
        params,
        label,
    })
}

/// Bound loop `loop_index` of `job`, its template, and strand `strand`'s
/// start values; or the caller error.
fn bound_strand<'a>(
    job_template: &'a JobTemplate,
    job: &'a job::Job,
    loop_index: usize,
    strand: usize,
) -> Result<(&'a job::Loop, &'a StepLoop, &'a BoundLoop, &'a LoopStart), ModelError> {
    let (job_loop, l) = job_loop_and_template(job_template, job, loop_index)?;
    let LoopBinding::Bound(bound) = &job_loop.binding else {
        return Err(ModelError::Compatibility(format!(
            "loop '{}' is not bound, so it has no iterations.",
            job_loop.name
        )));
    };
    let Some(start) = bound.strands().get(strand) else {
        let n = bound.strands().len();
        return Err(ModelError::Compatibility(format!(
            "loop '{}' has {n} strand{}, so it has no strand {strand}.",
            job_loop.name,
            if n == 1 { "" } else { "s" }
        )));
    };
    Ok((job_loop, l, bound, start))
}

/// `loop 'L'`, or `strand <i> of loop 'L'` for a loop with a
/// `parameterSpace`, for a caller error's message.
fn strand_noun(job_loop: &job::Loop, strand: usize) -> String {
    if job_loop.has_parameter_space {
        format!("strand {strand} of loop '{}'", job_loop.name)
    } else {
        format!("loop '{}'", job_loop.name)
    }
}

/// Check that `progress` has the shape a loop function gave it: exactly the
/// loop's variables, each of its declared type, and exactly its outputs, a
/// `LAST` output `null` or of its type and an `APPEND` output a list of its
/// type. A value of the right type is not re-checked against its
/// constraints.
fn check_progress(job_loop: &job::Loop, progress: &LoopProgress) -> Result<(), ModelError> {
    let refuse = |what: String| {
        ModelError::Compatibility(format!(
            "the progress of loop '{}' {what}; pass the progress the loop functions returned.",
            job_loop.name
        ))
    };
    let has_type =
        |value: &ExprValue, decl: &OutputVariable| value.expr_type() == decl.param_type.expr_type();
    // A progress value is concrete, as a `StepInputs` value is. An
    // `Unresolved` nested in a list has the declared type, so it is checked
    // apart.
    let unresolved = progress
        .values
        .iter()
        .map(|(k, v)| ("variable", k, v))
        .chain(progress.outputs.iter().map(|(k, v)| ("output", k, v)))
        .find(|(_, _, v)| job::step_inputs_contains_unresolved(v));
    if let Some((what, name, _)) = unresolved {
        return Err(refuse(format!(
            "has a value for {what} '{name}' that is not concrete"
        )));
    }
    for decl in &job_loop.variables {
        match progress.values.get(&decl.name) {
            None => return Err(refuse(format!("has no value for variable '{}'", decl.name))),
            Some(v) if !has_type(v, decl) => {
                return Err(refuse(format!(
                    "has a value of type {} for variable '{}', which is {}",
                    v.expr_type(),
                    decl.name,
                    decl.param_type.as_spec_str()
                )))
            }
            Some(_) => {}
        }
    }
    if let Some(name) = progress
        .values
        .keys()
        .find(|k| !job_loop.variables.iter().any(|v| &v.name == *k))
    {
        return Err(refuse(format!(
            "has a value for '{name}', which is not a variable of the loop"
        )));
    }
    for decl in &job_loop.output_variables {
        let append = decl.collect == OutputCollectMode::Append;
        match progress.outputs.get(&decl.name) {
            None => return Err(refuse(format!("has no value for output '{}'", decl.name))),
            Some(ExprValue::Null) if !append => {}
            Some(v) if has_type(v, decl) => {}
            Some(v) => {
                return Err(refuse(format!(
                    "has a value of type {} for {} output '{}', which is {}",
                    v.expr_type(),
                    decl.collect.as_spec_str(),
                    decl.name,
                    decl.param_type.as_spec_str()
                )))
            }
        }
    }
    if let Some(name) = progress
        .outputs
        .keys()
        .find(|k| job_loop.output_variable(k).is_none())
    {
        return Err(refuse(format!(
            "has a value for '{name}', which is not an output of the loop"
        )));
    }
    Ok(())
}

/// The body Steps' indices in dependency order, ties broken by body order.
/// Validation rejects a cycle; body order is the fallback.
fn body_order(l: &StepLoop) -> Vec<usize> {
    let body = l.body();
    let index_of = |name: &str| body.iter().position(|s| s.name == name);
    let mut in_degree = vec![0usize; body.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); body.len()];
    for (j, st) in body.iter().enumerate() {
        for dep in st.dependencies.iter().flatten() {
            if let Some(d) = dep.step().and_then(index_of) {
                dependents[d].push(j);
                in_degree[j] += 1;
            }
        }
    }
    let mut ready: BTreeSet<usize> = (0..body.len()).filter(|&j| in_degree[j] == 0).collect();
    let mut order = Vec::with_capacity(body.len());
    while let Some(j) = ready.pop_first() {
        order.push(j);
        for &k in &dependents[j] {
            in_degree[k] -= 1;
            if in_degree[k] == 0 {
                ready.insert(k);
            }
        }
    }
    if order.len() == body.len() {
        order
    } else {
        (0..body.len()).collect()
    }
}

#[allow(clippy::too_many_arguments)]
fn body_site<'a>(
    l: &'a StepLoop,
    entry: usize,
    j: usize,
    iteration: u32,
    values: &'a IndexMap<String, ExprValue>,
    params: &'a TaskParameterSet,
    label: Option<&str>,
    selection: Option<&'a job::EnvironmentSelection>,
) -> StepSite<'a> {
    StepSite {
        selection,
        st: &l.body()[j],
        loc: StepLocation {
            entry,
            body: Some(j),
        },
        path: body_path(entry, j),
        name: job::step_loop_instance_name(&l.name, label, iteration, &l.body()[j].name),
        loop_layer: Some(LoopLayer {
            step_loop: l,
            iteration,
            values,
            params,
        }),
    }
}

/// Start iteration `progress.iteration` of bound loop `loop_index` of `job`
/// (RFC 0013 §Iterations): create an instance of every body Step, with every
/// `Loop.*` and `RawLoop.*` symbol concrete for the iteration, and evaluate
/// each instance's groups whose inputs are concrete now, as `create_job` does
/// for a top-level Step, including the carried-forward checks of its script
/// and Step Environments.
///
/// Instances are bound in body dependency order, so an instance skipped by
/// its `enableIf`, or whose Tasks are known, makes its symbols concrete for
/// the instances that read them. An instance all of whose groups evaluate is
/// `Bound`, one whose `enableIf` is `false` is `Skipped`, and any other is
/// `PendingInputs`, for [`advance_body_step_binding`]. A bound instance whose
/// script reads a path-typed loop variable has it in its `resolved_symtab` as
/// `RawLoop.<V>`, recorded in [`job::Step::path_inputs`]. A bound instance
/// that reads `Steps.*` in its script or Step Environments needs
/// [`attach_step_inputs`](super::attach_step_inputs) before its Tasks run.
///
/// `inputs` holds the loop's dependencies (each that has succeeded or been
/// skipped). `committed_task_count` is the number of Tasks of every Step and
/// earlier instance whose Tasks are known, for `CallerLimits::max_task_count`;
/// each instance's Tasks are added to it as they become known.
/// `CallerLimits::max_loop_memory_bytes` is checked as each instance is
/// built, with `progress`'s values and the instances' symbol tables so far.
///
/// An error from an instance's group fails the instance, and so the loop,
/// finally (RFC 0013 §Failure), as does the memory limit, in the instance's
/// remaining group. Its `BindingError::step` is the instance's
/// name, `<Loop>[<N>].<Step>`, and its `known_before_failure` is `None`: the
/// iteration is not created, so there is no instance to keep. Caller errors
/// are a `BindingError` whose error is a [`ModelError::Compatibility`]: a
/// loop that is not bound or has zero
/// iterations, an iteration at or past `maxIterations`, a `progress` whose
/// variables or outputs are not the loop's or not of their declared types,
/// and the errors of [`advance_loop_binding`].
#[allow(clippy::too_many_arguments)]
pub fn start_iteration(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    progress: &LoopProgress,
    inputs: &StepInputs,
    committed_task_count: u64,
) -> Result<LoopIteration, BindingError> {
    let name = job
        .loops
        .get(loop_index)
        .map_or(format!("#{loop_index}"), |l| l.name.clone());
    // A caller error before the body Steps are built is the loop's.
    let misuse = |e| binding_misuse(&name, e);
    let strand = running_loop(job_template, job, loop_index, progress).map_err(misuse)?;
    let (job_loop, l) = (strand.job_loop, strand.l);
    let label = strand.label.as_deref();
    let (symtab, has_expr) =
        job_symbol_table(job_template, job_parameter_values, ctx, job).map_err(misuse)?;
    let limits = EffectiveLimits::from_context(ctx);
    let cx = bind_context!(job_template, ctx, &symtab, has_expr, &limits);
    let entry = job_loop.entry_index;
    let n = progress.iteration;
    let mut built: Vec<Option<job::Step>> = vec![None; l.body().len()];
    let mut committed = u128::from(committed_task_count);
    // `inputs` plus the iteration's instances that are skipped or whose
    // Tasks are known, made once and grown as instances are built (each
    // body Step's groups read only its own dependencies), and each
    // instance's `TaskParam` lists, built once for all of its consumers.
    let mut iteration_inputs: Option<StepInputs> = None;
    let mut task_params = StepInputs::new();
    // openjd-rs's memory limit, checked as each instance is built: the
    // iteration's values and the instances' symbol tables so far.
    let memory = LoopMemory::of(ctx);
    let values = memory.as_ref().map_or(0, |_| progress_len(progress));
    let mut tables = loop_memory::Tables::default();
    for j in body_order(l) {
        let site = body_site(
            l,
            entry,
            j,
            n,
            &progress.values,
            &strand.params,
            label,
            job_loop.body_environment_selections.get(j),
        );
        let instance = job::step_loop_instance_name(&l.name, label, n, &site.st.name);
        add_body_producers(
            job_template,
            site.st,
            l,
            inputs,
            &built,
            &mut iteration_inputs,
            &mut task_params,
            ctx.caller_limits.max_eval_memory_bytes,
        )
        .map_err(|e| instance_misuse(&instance, e))?;
        let step_inputs = iteration_inputs.as_ref().unwrap_or(inputs);
        let step = binding::bind_step(&cx, &site, None, step_inputs, committed).map_err(|f| {
            BindingError {
                // The iteration is not created, so the instance is not kept.
                known_before_failure: None,
                ..f.into_binding_error(
                    &instance,
                    BindingSubject::Step,
                    binding::has_attachments(job_template, job),
                )
            }
        })?;
        if let Some(tasks) = step.tasks_known() {
            committed += u128::from(tasks);
        }
        if let Some(memory) = &memory {
            tables.add(&step);
            memory
                .check_iteration(
                    job_loop,
                    n,
                    values.saturating_add(tables.len()),
                    &body_path(entry, j),
                )
                .map_err(|e| memory_failure(job_template, job, &instance, e))?;
        }
        built[j] = Some(step);
    }
    let steps = built.into_iter().flatten().collect();
    Ok(LoopIteration {
        loop_name: l.name.clone(),
        strand: progress.strand,
        strand_label: strand.label.clone(),
        index: n,
        steps,
    })
}

/// The memory `progress` takes for `CallerLimits::max_loop_memory_bytes`:
/// its values and outputs, and what the loop's other strands hold.
fn progress_len(progress: &LoopProgress) -> usize {
    LoopMemory::values_len(&progress.values)
        .saturating_add(LoopMemory::values_len(&progress.outputs))
        .saturating_add(progress.other_strands_bytes)
}

/// Add to `out` (a copy of `inputs`, the loop's dependencies, made the first
/// time one is needed) the body Steps `st` depends on, that are already
/// instantiated, and that its groups read ([`binding::GroupReads`]): a
/// skipped instance's `null`s and, when the groups read them, the
/// `TaskParam`s of one whose Tasks are known, those from `cache`. Nothing is copied while no
/// body Step has a body producer to add: a loop's inputs can be large, and
/// every body Step of every iteration starts here.
#[allow(clippy::too_many_arguments)]
fn add_body_producers(
    jt: &JobTemplate,
    st: &StepTemplate,
    l: &StepLoop,
    inputs: &StepInputs,
    built: &[Option<job::Step>],
    out: &mut Option<StepInputs>,
    cache: &mut StepInputs,
    memory: Option<usize>,
) -> Result<(), ModelError> {
    // As at Job creation, only the body producers the instance's groups read.
    let groups = binding::StepGroups::of(jt, st);
    let binding::GroupReads {
        read,
        reads_task_params,
    } = binding::GroupReads::of(groups.all());
    for dep in st.dependencies.iter().flatten() {
        let Some(name) = dep.step().filter(|name| read.contains(*name)) else {
            continue;
        };
        let Some(producer) = l
            .body()
            .iter()
            .position(|s| s.name == name)
            .and_then(|k| built[k].as_ref())
        else {
            continue;
        };
        if matches!(producer.binding, StepBinding::Skipped) {
            out.get_or_insert_with(|| inputs.clone())
                .add_producer(producer, job::ProducerState::Skipped)?;
        } else if producer.tasks_known().is_some() && reads_task_params.contains(name) {
            out.get_or_insert_with(|| inputs.clone())
                .add_tasks_known_cached(producer, cache, memory)?;
        }
    }
    Ok(())
}

/// Advance the binding of pending body Step instance `body_index` of
/// `iteration` (RFC 0013 §Iterations item 2), as
/// [`advance_step_binding`](super::advance_step_binding) advances a Step: the
/// same groups, in the same order, with the iteration's `Loop.*` values.
/// Returns the instance with more known, `Bound`, or `Skipped`; unchanged when
/// it is not pending. The caller swaps the result into `iteration.steps`.
///
/// `inputs` holds, on every call, the loop's dependencies and each instance
/// of the same iteration in the instance's
/// [`input_producers()`](job::Step::input_producers) whose state is known.
/// `progress` is the loop's progress for the iteration, as given to
/// [`start_iteration`]. `committed_task_count` is as for `start_iteration`.
///
/// An error fails the instance, and so the loop, finally, as does
/// `CallerLimits::max_loop_memory_bytes` checked with the bound instance's
/// symbol tables in place of the pending one's; its
/// `BindingError::step` is `<Loop>[<N>].<Step>`. A group that fails after the
/// instance's Tasks are known keeps them, as for
/// [`advance_step_binding`](super::advance_step_binding): the caller swaps
/// `known_before_failure` into `iteration.steps`. It is `None` for the memory
/// limit. Caller errors are as for
/// `start_iteration`, and a `body_index` past the body or an `iteration` that
/// is not `progress.iteration` of this loop, all with
/// [`BindingSubject::Loop`] and the loop's name; and an instance in
/// `iteration` whose name is not the template's body Step at `body_index`,
/// with [`BindingSubject::Step`] and the instance's name.
#[allow(clippy::too_many_arguments)]
pub fn advance_body_step_binding(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    progress: &LoopProgress,
    iteration: &LoopIteration,
    body_index: usize,
    inputs: &StepInputs,
    committed_task_count: u64,
) -> Result<job::Step, BindingError> {
    let name = job
        .loops
        .get(loop_index)
        .map_or(format!("#{loop_index}"), |l| l.name.clone());
    // A caller error about the loop or the iteration is the loop's, and one
    // about the instance is the instance's, a Step's.
    let misuse = |e| binding_misuse(&name, e);
    let strand = running_loop(job_template, job, loop_index, progress).map_err(misuse)?;
    let (job_loop, l) = (strand.job_loop, strand.l);
    let label = strand.label.as_deref();
    if iteration.loop_name != job_loop.name
        || iteration.index != progress.iteration
        || iteration.strand != progress.strand
    {
        let message = if job_loop.has_parameter_space {
            format!(
                "the iteration is iteration {} of strand {} of loop '{}', but the progress is of iteration {} of strand {} of loop '{}'.",
                iteration.index,
                iteration.strand,
                iteration.loop_name,
                progress.iteration,
                progress.strand,
                job_loop.name
            )
        } else {
            format!(
                "the iteration is {}[{}], but the progress is of loop '{}' at iteration {}.",
                iteration.loop_name, iteration.index, job_loop.name, progress.iteration
            )
        };
        return Err(misuse(ModelError::Compatibility(message)));
    }
    let (Some(step), Some(st)) = (iteration.steps.get(body_index), l.body().get(body_index)) else {
        return Err(misuse(ModelError::Compatibility(format!(
            "loop '{}' has {} body Steps, so it has no body Step {body_index}.",
            job_loop.name,
            l.body().len()
        ))));
    };
    let instance = job::step_loop_instance_name(&l.name, label, iteration.index, &st.name);
    let instance_err = |e| instance_misuse(&instance, e);
    if step.name != st.name {
        return Err(instance_err(ModelError::Compatibility(format!(
            "instance {body_index} of the iteration is '{}', but the template's body Step is '{}'.",
            step.name, st.name
        ))));
    }
    if !matches!(step.binding, StepBinding::PendingInputs(_)) {
        return Ok(step.clone());
    }
    let (symtab, has_expr) =
        job_symbol_table(job_template, job_parameter_values, ctx, job).map_err(instance_err)?;
    let limits = EffectiveLimits::from_context(ctx);
    let cx = bind_context!(job_template, ctx, &symtab, has_expr, &limits);
    // A pending instance keeps its selection in its binding.
    let site = body_site(
        l,
        job_loop.entry_index,
        body_index,
        iteration.index,
        &progress.values,
        &strand.params,
        label,
        None,
    );
    let bound = binding::bind_step(
        &cx,
        &site,
        Some(step),
        inputs,
        u128::from(committed_task_count),
    )
    .map_err(|f| {
        f.into_binding_error(
            &instance,
            BindingSubject::Step,
            binding::has_attachments(job_template, job),
        )
    })?;
    if let Some(memory) = LoopMemory::of(ctx) {
        // The iteration's values, and every instance's symbol tables with
        // this one's as it now is.
        let mut tables = loop_memory::Tables::default();
        for (i, s) in iteration.steps.iter().enumerate() {
            tables.add(if i == body_index { &bound } else { s });
        }
        let held = progress_len(progress).saturating_add(tables.len());
        memory
            .check_iteration(
                job_loop,
                iteration.index,
                held,
                &body_path(job_loop.entry_index, body_index),
            )
            .map_err(|e| memory_failure(job_template, job, &instance, e))?;
    }
    Ok(bound)
}

/// The failure of body Step instance `instance` when the memory limit is
/// exceeded as it is bound: in its remaining group, whose evaluation builds
/// its symbol tables.
fn memory_failure(
    jt: &JobTemplate,
    job: &job::Job,
    instance: &str,
    error: ModelError,
) -> BindingError {
    BindingError {
        step: instance.to_string(),
        subject: BindingSubject::Step,
        group: MaterializationGroup::Remaining,
        errors: vec![binding::for_submission(
            error,
            binding::has_attachments(jt, job),
        )],
        known_before_failure: None,
    }
}

// ── The iteration boundary ────────────────────────────────────────

/// The `Steps.*` symbols (as [`steps_key`] gives them) that a loop's
/// boundary reads: those of each output's `value`, `until`, each `next`, and
/// `while`.
fn boundary_steps_symbols(jt: &JobTemplate, l: &StepLoop) -> BTreeSet<String> {
    let profile = binding::template_expr_profile(jt);
    let mut symbols: Vec<String> = Vec::new();
    for fs in l.output_variables_list().iter().map(|o| o.value()) {
        symbols.extend(fs.accessed_symbols());
    }
    if let Some(f) = &l.loop_definition.until_condition {
        symbols.extend(expr_field::accessed_symbols_with_profile(f, &profile));
    }
    for v in l.variables() {
        symbols.extend(v.next().accessed_symbols());
    }
    if let Some(f) = &l.loop_definition.while_condition {
        symbols.extend(expr_field::accessed_symbols_with_profile(f, &profile));
    }
    symbols.iter().filter_map(|s| steps_key(s)).collect()
}

/// The `Steps.<Step>.<Member>.<Name>` symbols of Steps and loops outside
/// loop `loop_index` (in the order of `Job::loops`) that the loop reads,
/// from the template: its groups (`enableIf`, `maxIterations`, each
/// `initial`, the first `while`), its iteration boundary, and its body
/// Steps' groups, scripts and Step Environments, sorted and without
/// repeats. A caller that adds a loop's dependencies to its `StepInputs`
/// can tell from this which producers' `TaskParam` lists it must build.
/// Empty for a `loop_index` past the template's loops.
pub fn loop_inputs(job_template: &JobTemplate, loop_index: usize) -> Vec<String> {
    let Some(l) = job_template
        .steps
        .iter()
        .filter_map(StepEntry::as_loop)
        .nth(loop_index)
    else {
        return Vec::new();
    };
    let mut symbols: BTreeSet<String> = LoopGroups::of(job_template, l).all().cloned().collect();
    symbols.extend(boundary_steps_symbols(job_template, l));
    for st in l.body() {
        symbols.extend(binding::StepGroups::of(job_template, st).all().cloned());
        if let Ok(shell) = instantiate::step_shell(st) {
            symbols.extend(
                binding::host_scope_symbols(&shell)
                    .iter()
                    .filter_map(|s| steps_key(s)),
            );
        }
    }
    let body: BTreeSet<&str> = l.body().iter().map(|s| s.name.as_str()).collect();
    symbols
        .into_iter()
        .filter(|s| {
            s.strip_prefix("Steps.")
                .and_then(|r| r.split('.').next())
                .is_some_and(|p| !body.contains(p))
        })
        .collect()
}

/// Evaluate `condition` (`until` or `while`) of a loop of `jt` as a `bool`
/// at `path`.
fn evaluate_loop_condition(
    jt: &JobTemplate,
    condition: &ExprField,
    symtab: &SymbolTable,
    budgets: EvalBudgets,
    path: &[PathElement],
) -> Result<bool, ModelError> {
    evaluate_condition(jt, Some(condition), symtab, budgets, path)
}

/// Evaluate the iteration boundary of iteration `progress.iteration` of bound
/// loop `loop_index` of `job` (RFC 0013 §The iteration boundary). Call it
/// when every body Step instance of the iteration has succeeded or been
/// skipped.
///
/// With `Loop.*` holding the iteration's values, it evaluates, in order:
///
/// 1. each loop output's `value`, converted to its type (under `APPEND` its
///    element type) and checked: under `LAST` every constraint property,
///    under `APPEND` the `item` constraints on the new element and
///    `maxLength` on the grown list, then `CallerLimits::max_loop_memory_bytes`
///    with it in place of the output's value; then
///    `CallerLimits::max_loop_value_bytes`;
/// 2. `until`, if the loop has it: when `true` the loop ends here, no `next`
///    is evaluated, and it succeeds once each `APPEND` output's `minLength`
///    holds;
/// 3. every variable's `next`, each reading the iteration's values, converted
///    and checked against its constraints, then `max_loop_memory_bytes` with
///    it in place of the variable's value; then the size limit on the new
///    values and the outputs so far;
/// 4. `while`, if the loop has it, with the new values and `Loop.Iteration`
///    one more: when `false` the loop ends as in step 2;
/// 5. the bound: if the next iteration would be the `maxIterations`-th plus
///    one, the loop fails, with a message that names `maxIterations` and its
///    value.
///
/// Returns [`BoundaryOutcome::Continue`] with the next iteration's progress,
/// or [`BoundaryOutcome::Succeeded`] with the committed outputs. The first
/// error stops the evaluation and fails the loop, finally: a `fail(...)`
/// call, a `null` result, a value that does not convert, a violated
/// constraint, `minLength`, either size limit, or the bound. Its message names
/// the field (by its path), the expression, and the problem, and the
/// [`LoopError`] names the iteration.
///
/// `inputs` holds the loop's dependencies and every body Step instance of
/// the iteration, each added with
/// [`StepInputs::add_producer`](job::StepInputs::add_producer) as succeeded
/// or skipped. Caller errors are a `LoopError` whose error is a
/// [`ModelError::Compatibility`]: those of [`start_iteration`], and a symbol
/// a boundary expression reads that is not concrete in `inputs`.
pub fn evaluate_iteration_boundary(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    progress: &LoopProgress,
    inputs: &StepInputs,
) -> Result<BoundaryOutcome, LoopError> {
    let n = progress.iteration;
    let name = job
        .loops
        .get(loop_index)
        .map_or(format!("#{loop_index}"), |l| l.name.clone());
    let attached = binding::has_attachments(job_template, job);
    let mut strand_label: Option<String> = None;
    let fail = |label: &Option<String>, field: LoopErrorField, e: ModelError| LoopError {
        loop_name: name.clone(),
        strand: label.clone(),
        iteration: Some(n),
        field,
        errors: vec![binding::for_submission(e, attached)],
    };
    let strand = running_loop(job_template, job, loop_index, progress)
        .map_err(|e| fail(&strand_label, LoopErrorField::Inputs, e))?;
    strand_label.clone_from(&strand.label);
    let fail = |field: LoopErrorField, e: ModelError| fail(&strand_label, field, e);
    let (job_loop, l, bound) = (strand.job_loop, strand.l, strand.bound);
    let entry = job_loop.entry_index;
    let budgets = EvalBudgets::from_ctx(ctx);

    // The job table and every `Steps.*` symbol the boundary reads.
    let (mut base, _) = job_symbol_table(job_template, job_parameter_values, ctx, job)
        .map_err(|e| fail(LoopErrorField::Inputs, e))?;
    let read = boundary_steps_symbols(job_template, l);
    for sym in &read {
        match inputs.get(sym) {
            Some(v) => base
                .set(sym, v.clone())
                .map_err(|e| fail(LoopErrorField::Inputs, e.into()))?,
            None if inputs.is_concrete(sym) => inputs
                .put(sym, &mut base)
                .map_err(|e| fail(LoopErrorField::Inputs, e.into()))?,
            None => {
                return Err(fail(
                    LoopErrorField::Inputs,
                    ModelError::Compatibility(format!(
                        "loop '{}' reads '{sym}' at its iteration boundary, which is not concrete in the given inputs.",
                        l.name
                    )),
                ))
            }
        }
    }
    set_param_symbols(&mut base, &strand.params)
        .map_err(|e| fail(LoopErrorField::Inputs, e.into()))?;
    let mut symtab = base.clone();
    set_loop_symbols(&mut symtab, l, n, &progress.values)
        .map_err(|e| fail(LoopErrorField::Inputs, e.into()))?;

    // openjd-rs's memory limit, checked as each value is evaluated, each new
    // value counted in place of the one it replaces.
    let memory = LoopMemory::of(ctx);
    let mut held = memory.as_ref().map_or(0, |_| progress_len(progress));

    // 1. Loop outputs.
    let mut outputs = progress.outputs.clone();
    for (k, (ov, decl)) in l
        .output_variables_list()
        .iter()
        .zip(&job_loop.output_variables)
        .enumerate()
    {
        let field = LoopErrorField::OutputValue(ov.name().to_string());
        let path = path_field(&output_path(entry, k), "value");
        let subject = format!("{OUTPUT_LABEL} '{}'", ov.name());
        let append = decl.collect == OutputCollectMode::Append;
        let (ty, type_name) = if append {
            let elem = element_type(decl.param_type);
            let name = elem.to_string();
            (elem, name)
        } else {
            (
                decl.param_type.expr_type(),
                decl.param_type.as_spec_str().to_string(),
            )
        };
        let Typed { value, checked } = evaluate_typed(
            ov.value(),
            &ty,
            &type_name,
            &subject,
            &symtab,
            budgets,
            &path,
        )
        .map_err(|e| fail(field.clone(), e))?;
        let check = |r: Result<(), String>| {
            OutputVariable::relabel(r, OUTPUT_LABEL).map_err(|m| {
                fail(
                    field.clone(),
                    error_at(&path, with_expression(m, ov.value())),
                )
            })
        };
        let new = if append {
            check(decl.check_element(&checked))?;
            let mut elements = outputs
                .get(ov.name())
                .and_then(ExprValue::list_elements)
                .unwrap_or_default();
            // One more slot, not the doubled buffer `push` would allocate,
            // which the grown list would keep for every later iteration.
            elements.reserve_exact(1);
            elements.push(value);
            check(decl.check_length(elements.len(), false))?;
            ExprValue::make_list(elements, ty)
                .map_err(|e| fail(field.clone(), ModelError::Expression(e)))?
        } else {
            check(decl.check_constraints(&checked))?;
            value
        };
        if let Some(memory) = &memory {
            let old = outputs.get(ov.name()).map_or(0, LoopMemory::value_len);
            held = held
                .saturating_sub(old)
                .saturating_add(LoopMemory::value_len(&new));
            memory
                .check(job_loop, held, &entry_path(entry))
                .map_err(|e| fail(LoopErrorField::ValueSize, e))?;
        }
        outputs.insert(ov.name().to_string(), new);
    }
    let outputs_bytes = if ctx.caller_limits.max_loop_value_bytes.is_some() {
        outputs_size(job_loop, &outputs)
    } else {
        0
    };
    check_size(
        ctx,
        job_loop,
        strand_label.as_deref(),
        &progress.values,
        outputs_bytes,
    )
    .map_err(|e| fail(LoopErrorField::ValueSize, e))?;

    let succeed = |outputs: IndexMap<String, ExprValue>, ended_by: LoopEnd| {
        check_min_lengths(job_loop, entry, strand_label.as_deref(), &outputs)
            .map_err(|(f, e)| fail(f, e))?;
        Ok(BoundaryOutcome::Succeeded(LoopResult {
            iterations: n + 1,
            ended_by,
            outputs,
        }))
    };

    // 2. until.
    if let Some(until) = &l.loop_definition.until_condition {
        let done = evaluate_loop_condition(
            job_template,
            until,
            &symtab,
            budgets,
            &loop_field_path(entry, "until"),
        )
        .map_err(|e| fail(LoopErrorField::Until, e))?;
        if done {
            return succeed(outputs, LoopEnd::Until);
        }
    }

    // 3. next, each reading iteration N's values.
    let mut values = IndexMap::new();
    for (k, (var, decl)) in l.variables().iter().zip(&job_loop.variables).enumerate() {
        let field = LoopErrorField::Next(var.name().to_string());
        let path = variable_path(entry, k, "next");
        let subject = format!("{VARIABLE_LABEL} '{}'", var.name());
        let Typed { value, checked } = evaluate_typed(
            var.next(),
            &decl.param_type.expr_type(),
            decl.param_type.as_spec_str(),
            &subject,
            &symtab,
            budgets,
            &path,
        )
        .map_err(|e| fail(field.clone(), e))?;
        OutputVariable::relabel(decl.check_constraints(&checked), VARIABLE_LABEL).map_err(|m| {
            fail(
                field.clone(),
                error_at(&path, with_expression(m, var.next())),
            )
        })?;
        if let Some(memory) = &memory {
            let old = progress
                .values
                .get(var.name())
                .map_or(0, LoopMemory::value_len);
            held = held
                .saturating_sub(old)
                .saturating_add(LoopMemory::value_len(&value));
            memory
                .check(job_loop, held, &entry_path(entry))
                .map_err(|e| fail(LoopErrorField::ValueSize, e))?;
        }
        values.insert(var.name().to_string(), value);
    }
    check_size(
        ctx,
        job_loop,
        strand_label.as_deref(),
        &values,
        outputs_bytes,
    )
    .map_err(|e| fail(LoopErrorField::ValueSize, e))?;

    // Iteration N's table is not read again, and holds two copies of each of
    // its values.
    drop(symtab);

    // 4. while, with the new values and Loop.Iteration N + 1.
    if let Some(condition) = &l.loop_definition.while_condition {
        let mut next_symtab = base;
        set_loop_symbols(&mut next_symtab, l, n + 1, &values)
            .map_err(|e| fail(LoopErrorField::While, e.into()))?;
        let again = evaluate_loop_condition(
            job_template,
            condition,
            &next_symtab,
            budgets,
            &loop_field_path(entry, "while"),
        )
        .map_err(|e| fail(LoopErrorField::While, e))?;
        if !again {
            return succeed(outputs, LoopEnd::While);
        }
    }

    // 5. The bound.
    if n + 1 >= bound.max_iterations() {
        let whose = match &strand_label {
            Some(label) => format!("Loop '{}' strand [{label}]", l.name),
            None => format!("Loop '{}'", l.name),
        };
        let mut message = format!(
            "{whose} has run maxIterations ({}) iterations without ending, so it fails.",
            bound.max_iterations()
        );
        if let IntOrFormatString::FormatString(fs) = &l.loop_definition.max_iterations {
            message = with_expression(message, fs);
        }
        return Err(fail(
            LoopErrorField::MaxIterations,
            error_at(&loop_field_path(entry, "maxIterations"), message),
        ));
    }
    Ok(BoundaryOutcome::Continue(LoopProgress {
        strand: progress.strand,
        other_strands_bytes: progress.other_strands_bytes,
        iteration: n + 1,
        values,
        outputs,
    }))
}

/// The `minLength` of each `APPEND` loop output, checked when the loop ends
/// (RFC 0013 §`<LoopOutputVariableDefinition>` item 6).
fn check_min_lengths(
    job_loop: &job::Loop,
    entry: usize,
    strand: Option<&str>,
    outputs: &IndexMap<String, ExprValue>,
) -> Result<(), (LoopErrorField, ModelError)> {
    for (k, decl) in job_loop.output_variables.iter().enumerate() {
        if decl.collect != OutputCollectMode::Append {
            continue;
        }
        let len = outputs
            .get(&decl.name)
            .and_then(ExprValue::list_elements)
            .map_or(0, |e| e.len());
        OutputVariable::relabel(decl.check_length(len, true), OUTPUT_LABEL).map_err(|m| {
            let m = match strand {
                Some(s) => format!("{m} (strand [{s}])"),
                None => m,
            };
            (
                LoopErrorField::MinLength(decl.name.clone()),
                error_at(&path_field(&output_path(entry, k), "minLength"), m),
            )
        })?;
    }
    Ok(())
}

/// End strand `strand` of bound loop `loop_index` of `job` (strand 0, the
/// only one, of a loop without a `parameterSpace`), whose first `while` is
/// `false`, once the loop's dependencies are satisfied (RFC 0013 §Loop
/// binding, §Strands item 3): check each `APPEND` output's `minLength`
/// against `[]`, and end it with zero iterations, each `LAST` output `null`
/// and each `APPEND` output `[]`.
///
/// A violated `minLength` fails the loop, finally; it is shaped as the
/// other loop functions' errors are (for `Submission` when `job` was created
/// with Environment Templates attached), so `job_template` is the template
/// `job` was created from. This check is not a materialization group, and
/// is never part of `create_job`. Caller errors, a [`LoopError`] whose error
/// is a [`ModelError::Compatibility`]: a `loop_index` past the Job's loops,
/// a loop that is not bound, a strand past its strands, or a strand whose
/// first `while` is not `false`.
pub fn end_without_iterations(
    job_template: &JobTemplate,
    job: &job::Job,
    loop_index: usize,
    strand: usize,
) -> Result<LoopResult, LoopError> {
    let name = job
        .loops
        .get(loop_index)
        .map_or(format!("#{loop_index}"), |l| l.name.clone());
    let misuse = |message: String| LoopError {
        loop_name: name.clone(),
        strand: None,
        iteration: None,
        field: LoopErrorField::Inputs,
        errors: vec![ModelError::Compatibility(message)],
    };
    let Some(job_loop) = job.loops.get(loop_index) else {
        let n = job.loops.len();
        return Err(misuse(format!(
            "the Job has {n} loop{}, so it has no loop {loop_index}.",
            if n == 1 { "" } else { "s" }
        )));
    };
    let bound = match &job_loop.binding {
        LoopBinding::Bound(b) if b.strands().get(strand).is_some_and(|s| !s.has_iterations()) => b,
        _ => {
            return Err(misuse(if job_loop.has_parameter_space {
                format!(
                    "{} is not a bound strand whose first while is false.",
                    strand_noun(job_loop, strand)
                )
            } else {
                format!(
                    "loop '{}' is not a bound loop whose first while is false.",
                    job_loop.name
                )
            }))
        }
    };
    let label = bound
        .parameter_space()
        .and_then(|_| bound.strand_parameters(strand))
        .map(|p| job::strand_label(&p));
    let outputs = job::step_loop_empty_outputs(job_loop);
    let attached = binding::has_attachments(job_template, job);
    check_min_lengths(job_loop, job_loop.entry_index, label.as_deref(), &outputs).map_err(
        |(field, e)| LoopError {
            loop_name: name.clone(),
            strand: label.clone(),
            iteration: None,
            field,
            errors: vec![binding::for_submission(e, attached)],
        },
    )?;
    Ok(LoopResult {
        iterations: 0,
        ended_by: LoopEnd::ZeroIterations,
        outputs,
    })
}

/// The strand results of bound loop `loop_index` of `job` before any strand
/// has ended, for [`end_strand`] and [`collect_loop_outputs`]: one slot per
/// strand, and every strand's start values counted for
/// `CallerLimits::max_loop_memory_bytes`, since the bound loop holds them
/// while any strand runs. Caller errors, each a
/// [`ModelError::Compatibility`]: a `loop_index` past the Job's loops, or a
/// loop that is not bound.
pub fn loop_strand_results(
    job: &job::Job,
    loop_index: usize,
) -> Result<LoopStrandResults, ModelError> {
    let Some(job_loop) = job.loops.get(loop_index) else {
        let n = job.loops.len();
        return Err(ModelError::Compatibility(format!(
            "the Job has {n} loop{}, so it has no loop {loop_index}.",
            if n == 1 { "" } else { "s" }
        )));
    };
    let LoopBinding::Bound(bound) = &job_loop.binding else {
        return Err(ModelError::Compatibility(format!(
            "loop '{}' is not bound, so it has no strands.",
            job_loop.name
        )));
    };
    let held_bytes = bound
        .strands()
        .iter()
        .map(|s| LoopMemory::start_len(&s.initial))
        .fold(0, usize::saturating_add);
    Ok(LoopStrandResults {
        outputs: vec![None; bound.strands().len()],
        held_bytes,
        ended: 0,
    })
}

/// Record that strand `strand` of bound loop `loop_index` of `job` ended
/// with `result` (from [`evaluate_iteration_boundary`] or
/// [`end_without_iterations`]), in `results`, the loop's strand results
/// from [`loop_strand_results`]. Strands may end in any order.
///
/// `CallerLimits::max_loop_memory_bytes` is checked with the strand's
/// outputs added to what `results` holds: over it, the loop fails, finally,
/// in [`LoopErrorField::ValueSize`], and `results` is left as it was.
/// Caller errors, a [`LoopError`] whose error is a
/// [`ModelError::Compatibility`]: a `loop_index` past the Job's loops, a
/// loop that is not bound, `results` with another number of strands, a
/// strand past them or already ended, or outputs that are not the loop's.
pub fn end_strand(
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    results: &mut LoopStrandResults,
    strand: usize,
    result: LoopResult,
) -> Result<(), LoopError> {
    let name = job
        .loops
        .get(loop_index)
        .map_or(format!("#{loop_index}"), |l| l.name.clone());
    let misuse = |message: String| LoopError {
        loop_name: name.clone(),
        strand: None,
        iteration: None,
        field: LoopErrorField::Inputs,
        errors: vec![ModelError::Compatibility(message)],
    };
    let Some(job_loop) = job.loops.get(loop_index) else {
        return Err(misuse(format!("the Job has no loop {loop_index}.")));
    };
    let LoopBinding::Bound(bound) = &job_loop.binding else {
        return Err(misuse(format!("loop '{name}' is not bound.")));
    };
    if results.outputs.len() != bound.strands().len() {
        return Err(misuse(format!(
            "the strand results are for {} strands, but loop '{name}' has {}.",
            results.outputs.len(),
            bound.strands().len()
        )));
    }
    match results.outputs.get(strand) {
        None => return Err(misuse(format!("loop '{name}' has no strand {strand}."))),
        Some(Some(_)) => {
            return Err(misuse(format!(
                "{} has already ended.",
                strand_noun(job_loop, strand)
            )))
        }
        Some(None) => {}
    }
    if result.outputs.len() != job_loop.output_variables.len()
        || job_loop
            .output_variables
            .iter()
            .any(|o| !result.outputs.contains_key(&o.name))
    {
        return Err(misuse(format!(
            "the result of {} does not have exactly the loop's outputs.",
            strand_noun(job_loop, strand)
        )));
    }
    if let Some(memory) = LoopMemory::of(ctx) {
        let held = results
            .held_bytes
            .saturating_add(LoopMemory::ended_outputs_len(&result.outputs));
        let label = bound
            .parameter_space()
            .and_then(|_| bound.strand_parameters(strand))
            .map(|p| job::strand_label(&p));
        memory
            .check(job_loop, held, &entry_path(job_loop.entry_index))
            .map_err(|e| LoopError {
                loop_name: name.clone(),
                strand: label,
                iteration: result.iterations.checked_sub(1),
                field: LoopErrorField::ValueSize,
                errors: vec![e],
            })?;
        results.held_bytes = held;
    }
    results.outputs[strand] = Some(result.outputs);
    results.ended += 1;
    Ok(())
}

/// The outputs of bound loop `loop_index` of `job` once every strand has
/// ended, from `results` ([`end_strand`]), for
/// [`StepInputs::add_loop_producer`](job::StepInputs::add_loop_producer)
/// (RFC 0013 §Loop outputs): for a loop without a `parameterSpace`, its one
/// strand's outputs; for a loop with one, each output the list of the
/// strands' values in parameter-space iteration order (`[]` for zero
/// strands), so an `APPEND` output is a list of each strand's list.
///
/// Caller errors, a [`LoopError`] whose error is a
/// [`ModelError::Compatibility`]: a `loop_index` past the Job's loops, a
/// loop that is not bound, `results` with another number of strands, or a
/// strand that has not ended.
pub fn collect_loop_outputs(
    job: &job::Job,
    loop_index: usize,
    results: LoopStrandResults,
) -> Result<IndexMap<String, ExprValue>, LoopError> {
    let name = job
        .loops
        .get(loop_index)
        .map_or(format!("#{loop_index}"), |l| l.name.clone());
    let misuse = |message: String| LoopError {
        loop_name: name.clone(),
        strand: None,
        iteration: None,
        field: LoopErrorField::Inputs,
        errors: vec![ModelError::Compatibility(message)],
    };
    let Some(job_loop) = job.loops.get(loop_index) else {
        return Err(misuse(format!("the Job has no loop {loop_index}.")));
    };
    let LoopBinding::Bound(bound) = &job_loop.binding else {
        return Err(misuse(format!("loop '{name}' is not bound.")));
    };
    if results.outputs.len() != bound.strands().len() {
        return Err(misuse(format!(
            "the strand results are for {} strands, but loop '{name}' has {}.",
            results.outputs.len(),
            bound.strands().len()
        )));
    }
    if let Some(strand) = results.outputs.iter().position(Option::is_none) {
        return Err(misuse(format!(
            "{} has not ended.",
            strand_noun(job_loop, strand)
        )));
    }
    let mut strands: Vec<IndexMap<String, ExprValue>> =
        results.outputs.into_iter().flatten().collect();
    if !job_loop.has_parameter_space {
        return strands
            .pop()
            .ok_or_else(|| misuse(format!("loop '{name}' has no strand.")));
    }
    let mut collected = IndexMap::new();
    for decl in &job_loop.output_variables {
        let element = decl.param_type.expr_type();
        let mut values = Vec::with_capacity(strands.len());
        for outputs in &mut strands {
            values.push(outputs.shift_remove(&decl.name).unwrap_or(ExprValue::Null));
        }
        let list = ExprValue::make_list(values, element).map_err(|e| {
            misuse(format!(
                "the list of loop output '{}' over the strands of loop '{name}' cannot be built: {e}",
                decl.name
            ))
        })?;
        collected.insert(decl.name.clone(), list);
    }
    Ok(collected)
}

// ── Consumption ───────────────────────────────────────────────────

impl job::Loop {
    /// The `Steps.*` symbols (`Steps.<Step>.<Member>.<Name>`, sorted) that
    /// one of the loop's own expressions references, found by symbol
    /// collection, whether or not a branch reading them is taken.
    ///
    /// RFC 0013 §Retries and re-runs counts `while`, `until`, each `next`,
    /// each `initial`, and each loop output `value` as consumers of every
    /// `Steps.*` output they reference, once evaluated; a scheduler that
    /// allows re-runs marks these consumed when it evaluates the field, so it
    /// can apply RFC 0012 §Retries and re-runs rule 3. `enableIf` and the
    /// `parameterSpace` are materialization expressions, consumed as a
    /// Step's are.
    ///
    /// `job_template` is the one the Job was created from. Errors, each a
    /// [`ModelError::Compatibility`], when it does not have the loop at its
    /// entry, or the loop has no such variable or output.
    pub fn expression_inputs(
        &self,
        job_template: &JobTemplate,
        expression: &LoopExpression,
    ) -> Result<Vec<String>, ModelError> {
        let l = match job_template.steps.get(self.entry_index) {
            Some(StepEntry::Loop(l)) if l.name == self.name => l,
            _ => {
                return Err(ModelError::Compatibility(format!(
                    "the template has no loop '{}' at entry {} of its steps; pass the template the Job was created from.",
                    self.name, self.entry_index
                )))
            }
        };
        let unknown = |what: &str, n: &str| {
            ModelError::Compatibility(format!("loop '{}' has no {what} '{n}'.", self.name))
        };
        let profile = binding::template_expr_profile(job_template);
        let condition = |c: &Option<ExprField>| {
            c.as_ref()
                .map(|f| expr_field::accessed_symbols_with_profile(f, &profile))
                .unwrap_or_default()
        };
        let symbols: std::collections::HashSet<String> = match expression {
            LoopExpression::EnableIf => condition(&l.enable_if),
            LoopExpression::ParameterSpace => l
                .parameter_space
                .iter()
                .flat_map(|ps| &ps.task_parameter_definitions)
                .flat_map(instantiate::task_parameter_format_strings)
                .flat_map(|fs| fs.accessed_symbols())
                .collect(),
            LoopExpression::While => condition(&l.loop_definition.while_condition),
            LoopExpression::Until => condition(&l.loop_definition.until_condition),
            LoopExpression::Initial(n) | LoopExpression::Next(n) => {
                let var = l
                    .variables()
                    .iter()
                    .find(|v| v.name() == n)
                    .ok_or_else(|| unknown("variable", n))?;
                let fs = if matches!(expression, LoopExpression::Initial(_)) {
                    var.initial()
                } else {
                    var.next()
                };
                fs.accessed_symbols()
            }
            LoopExpression::OutputValue(n) => l
                .output_variables_list()
                .iter()
                .find(|o| o.name() == n)
                .ok_or_else(|| unknown("output", n))?
                .value()
                .accessed_symbols(),
        };
        let set: BTreeSet<String> = symbols.iter().filter_map(|s| steps_key(s)).collect();
        Ok(set.into_iter().collect())
    }
}
