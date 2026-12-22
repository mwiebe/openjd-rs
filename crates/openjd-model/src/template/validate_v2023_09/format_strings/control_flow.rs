// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `CONTROL_FLOW`'s pass 8 checks of the fields it adds: a Step's or a
//! loop's `enableIf`, a loop's `while` and `until` and its other
//! expressions, and the Job Template's job output values (RFC 0011, RFC
//! 0013).

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::symbol_table::SymbolTable;
use openjd_expr::types::ExprType;
use openjd_expr::value::ExprValue;
use openjd_expr::FormatString;

use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::expr_field;
use crate::template::*;

use super::super::steps_scope::{
    add_job_output_steps_scope, LoopField, StepsFieldScope, StepsReader,
};
use super::constraints::{check_string_converts, ResolvedConstraint, MAX_ITERATIONS_CONSTRAINT};
use super::eval::{validate_fs_with, FsEval};
use super::scope::FsCtx;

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
pub(super) fn validate_condition(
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
pub(super) fn validate_job_output_values(
    f: &FsCtx<'_>,
    jt: &JobTemplate,
    errors: &mut ValidationErrors,
) {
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

/// Validate a loop's own expressions (RFC 0013 §Validation items 7, 8, 9,
/// and 10), each in the scope RFC 0013 gives it, all resolved before a
/// Session exists (TEMPLATE scope: a path-typed value only through its
/// `Raw` form):
///
/// | Field | Target type | Reads, besides `Param.*` (minus `PATH`), `RawParam.*`, and `Job.Name` |
/// |---|---|---|
/// | `enableIf` | `bool` | `Step.Name`, the loop's dependencies |
/// | `parameterSpace` ranges | as a Step's | `Step.Name`, the loop's dependencies |
/// | `maxIterations` | `int`, 1 to 1,000 | nothing else |
/// | each `initial` | the variable's type | the loop's dependencies, and with a `parameterSpace` `Loop.Param.*` and `RawLoop.Param.*` |
/// | `while` | `bool` | the loop's dependencies, `Loop.*` |
/// | `until` | `bool` | the loop's dependencies, its body Steps, `Loop.*` |
/// | each `next` | the variable's type | as `until` |
/// | each output `value` | the output's type, or under `APPEND` its element type | as `until` |
///
/// None of them may read `Task.*`, `Session.*`, or `let` names, and only
/// `enableIf` and the `parameterSpace` read `Step.Name` (the loop's name).
/// With a `parameterSpace`, every field that reads `Loop.*` also reads
/// `Loop.Param.*` and `RawLoop.Param.*`. Each target type is not
/// made optional, so a `null` result is an error. `enableIf`, `while`, and
/// `until` are expression fields (RFC 0010's Template Schemas §7.6), checked
/// by [`validate_condition`]; the others are format strings.
pub(super) fn validate_loop_expressions(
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
        if f.expr && matches!(field, LoopField::EnableIf | LoopField::ParameterSpace) {
            symtab
                .set("Step.Name", ExprValue::unresolved(ExprType::STRING))
                .expect("symtab");
        }
        f.seed_steps(&mut symtab, reader, StepsFieldScope::Template);
        (symtab, f.for_reader(reader, None))
    };

    // As every `enableIf`, it goes unchecked where
    // `job_creation_fields_skipped`.
    if !f.job_creation_fields_skipped {
        let (symtab, fl) = scope_of(LoopField::EnableIf);
        validate_condition(
            &fl,
            l.enable_if.as_ref(),
            &symtab,
            &path_field(&entry_path, "enableIf"),
            errors,
        );
    }

    // The strand enumeration group (RFC 0013 §`<StepLoop>` item 5), checked
    // as a Step's parameterSpace is, in its own scope.
    if let Some(ps) = &l.parameter_space {
        let (symtab, fl) = scope_of(LoopField::ParameterSpace);
        super::validate_parameter_space(
            &fl,
            ps,
            &symtab,
            &path_field(&entry_path, "parameterSpace"),
            errors,
        );
    }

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
