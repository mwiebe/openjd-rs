// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! RFC 0011's null-discard warning (§Modifications to the Expression
//! Language, §Validation item 7; Template Schemas §7.4).
//!
//! The Expression Language discards a `null` silently in three positions
//! (Expression Language §1.3.2): an interpolation with text around it
//! becomes the empty string, a whole-field list item is dropped, and a
//! whole-field optional field is omitted. With `CONTROL_FLOW`, template
//! validation warns for every `{{ }}` expression in one of those positions
//! whose static type includes `nulltype` and that reads, directly or
//! through a `let` binding, a `Steps.*` value whose type is `T?`: a value
//! of a Step (or loop) with an `enableIf`, an `Output` or `RawOutput` of a
//! Step whose `onFailure` is `CONTINUE`, or a `LAST` output of a loop with
//! `while`. Pass 8 calls [`check_null_discard`] for each format string
//! it checks.

use std::collections::BTreeMap;

use openjd_expr::eval::ParsedExpression;
use openjd_expr::symbol_table::{SymbolTable, SymbolTableEntry};
use openjd_expr::types::{ExprType, TypeCode};
use openjd_expr::FormatString;

use crate::error::{PathElement, ValidationErrors};

use super::format_strings::FsEval;

/// What a whole-field `{{ }}` expression's `null` does in a field
/// (Expression Language §1.3.2). A format string with text or another
/// expression around an expression always interpolates it into a string,
/// whatever the field, so this only matters for a format string that is
/// one expression and nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WholeFieldNull {
    /// A `null` is not discarded: the field is required, so a `null` is an
    /// error, or it is a `<JobOutputDefinition>` *value*, whose `null` is the
    /// output's value.
    NotDiscarded,
    /// A list item (an `args` entry, a range list element, an attribute
    /// value): a `null` drops the item.
    SkipsListItem,
    /// An optional field: a `null` omits it.
    OmitsField,
    /// A field this implementation resolves with no target type as one
    /// string (an action `command`, embedded-file `data`): a `null` becomes
    /// the empty string, as with text around it.
    BecomesEmptyString,
}

/// The `let` bindings of a scope that read a `Steps.*` value whose type
/// is `T?`, directly or through an earlier binding: each name maps to the
/// `Steps.*` symbol it reads.
pub(super) type NullableLets = BTreeMap<String, String>;

/// Whether static type `t` includes `nulltype`, reading through an
/// `unresolved[T]` placeholder to `T`. `any` and type variables do not
/// count: only a type that names `nulltype` does.
fn includes_nulltype(t: &ExprType) -> bool {
    match t.code() {
        TypeCode::NullType => true,
        TypeCode::Union | TypeCode::Unresolved => t.params().iter().any(includes_nulltype),
        _ => false,
    }
}

/// The `Steps.*` symbol that `sym`, an accessed symbol of an expression,
/// reads, when that symbol's value in `symtab` has a type that includes
/// `nulltype`. `sym` may carry a property or method access after the
/// symbol (`Steps.P.Output.X.upper`), so the dotted path is walked until
/// it reaches a value.
fn nullable_steps_symbol(sym: &str, symtab: &SymbolTable) -> Option<String> {
    nullable_steps_value(sym, symtab).map(|(key, _)| key)
}

/// [`nullable_steps_symbol`], with the symbol's type.
fn nullable_steps_value(sym: &str, symtab: &SymbolTable) -> Option<(String, ExprType)> {
    if !sym.starts_with("Steps.") {
        return None;
    }
    let parts: Vec<&str> = sym.split('.').collect();
    for end in 2..=parts.len() {
        let key = parts[..end].join(".");
        match symtab.get(&key)? {
            SymbolTableEntry::Table(_) => continue,
            SymbolTableEntry::Value(v) => {
                let t = v.expr_type();
                return includes_nulltype(&t).then_some((key, t));
            }
            SymbolTableEntry::Refused(_) => return None,
        }
    }
    None
}

/// The `Steps.*` symbol of type `T?` that `parsed` reads, and the `let`
/// binding it reads it through, if any. A direct read is preferred, and of
/// several, the first in name order, so the warning is deterministic.
fn nullable_read(
    parsed: &ParsedExpression,
    symtab: &SymbolTable,
    lets: Option<&NullableLets>,
) -> Option<(String, Option<String>)> {
    let mut symbols: Vec<&String> = parsed.accessed_symbols().iter().collect();
    symbols.sort();
    if let Some(sym) = symbols
        .iter()
        .find_map(|s| nullable_steps_symbol(s, symtab))
    {
        return Some((sym, None));
    }
    let lets = lets?;
    symbols.iter().find_map(|s| {
        let name = s.split('.').next().unwrap_or(s);
        lets.get(name)
            .map(|sym| (sym.clone(), Some(name.to_string())))
    })
}

/// [`NullableLets`] for the `let` bindings of one scope, in order, added
/// to `inherited`, the enclosing scope's. `symtab` holds the scope's
/// `Steps.*` symbols with their types, and `profile` is the one the
/// bindings are parsed with. A binding counts when it reads a `T?`
/// `Steps.*` value, or an earlier binding that does, whatever its own
/// type: the rule is on what an expression references (RFC 0011
/// §Validation item 7), and the expression that reads the binding must
/// itself have a type that includes `nulltype` to draw the warning. A
/// binding that does not parse is skipped: pass 8 reports it.
pub(super) fn nullable_lets(
    bindings: Option<&[String]>,
    profile: &openjd_expr::ExprProfile,
    symtab: &SymbolTable,
    inherited: Option<&NullableLets>,
) -> NullableLets {
    let mut lets = inherited.cloned().unwrap_or_default();
    for binding in bindings.unwrap_or_default() {
        let Some(eq) = binding.find('=') else {
            continue;
        };
        let name = binding[..eq].trim();
        let Ok(parsed) = ParsedExpression::with_profile(binding[eq + 1..].trim(), profile) else {
            continue;
        };
        if let Some((sym, _)) = nullable_read(&parsed, symtab, Some(&lets)) {
            lets.insert(name.to_string(), sym);
        }
    }
    lets
}

/// Warn at `path` for each expression of `fs` that RFC 0011's null-discard
/// warning applies to. `whole` is what a `null` does when `fs` is one
/// expression and nothing else. Only pass 8 with `CONTROL_FLOW` warns (an
/// `ev` with no `Steps.*` context does not). An expression is evaluated
/// against `symtab` for its static type with no target type, which is
/// enough here: a target that admits `null` keeps it, and a position whose
/// target does not is [`WholeFieldNull::NotDiscarded`]. One that fails to
/// evaluate draws no warning, as pass 8 reports its error.
pub(super) fn check_null_discard(
    fs: &FormatString,
    symtab: &SymbolTable,
    ev: &FsEval<'_>,
    path: &[PathElement],
    whole: WholeFieldNull,
    errors: &mut ValidationErrors,
) {
    if !ev.checks_steps() || fs.is_literal() {
        return;
    }
    let consequence = if fs.segment_count() > 1 {
        "here a null becomes the empty string"
    } else {
        match whole {
            WholeFieldNull::NotDiscarded => return,
            WholeFieldNull::SkipsListItem => "here a null drops the list item",
            WholeFieldNull::OmitsField => "here a null omits the field",
            WholeFieldNull::BecomesEmptyString => "here a null becomes the empty string",
        }
    };
    for parsed in fs.expressions() {
        let Some((sym, via)) = nullable_read(parsed, symtab, ev.nullable_lets()) else {
            continue;
        };
        let Ok(value) = ev.evaluate(parsed, symtab) else {
            continue;
        };
        if !includes_nulltype(&value.expr_type()) {
            continue;
        }
        let via = match via {
            None => String::new(),
            Some(name) => format!(" through let binding '{name}'"),
        };
        errors.warn(
            path,
            format!(
                "Expression '{}' can be null and reads {sym}{via}, which can be null; \
                 {consequence}. {}",
                parsed.expression(),
                suggestion(&sym, symtab)
            ),
        );
    }
}

/// How to handle the `null` of `sym`. An `or` default keeps every value
/// but `null` and `false`, so for a `bool?` value it would replace a real
/// `false`: there the suggestion is a comparison, whose type is `bool`.
fn suggestion(sym: &str, symtab: &SymbolTable) -> String {
    let is_bool = nullable_steps_value(sym, symtab).is_some_and(|(_, t)| includes_bool(&t));
    if is_bool {
        format!(
            "Handle the null with a comparison, such as '{sym} == true' or '{sym} != false', \
             or a conditional expression whose branches cannot be null."
        )
    } else {
        format!(
            "Handle the null with an 'or' default, such as '{sym} or <default>', or a \
             conditional expression whose branches cannot be null."
        )
    }
}

/// Whether static type `t` includes `bool`, reading through unions and an
/// `unresolved[T]` placeholder.
fn includes_bool(t: &ExprType) -> bool {
    match t.code() {
        TypeCode::Bool => true,
        TypeCode::Union | TypeCode::Unresolved => t.params().iter().any(includes_bool),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openjd_expr::value::ExprValue;

    fn opt(t: ExprType) -> ExprType {
        crate::types::fixed_type(ExprType::union(vec![t, ExprType::NULLTYPE]))
    }

    #[test]
    fn includes_nulltype_reads_through_unresolved_and_unions_only() {
        assert!(includes_nulltype(&ExprType::NULLTYPE));
        assert!(includes_nulltype(&opt(ExprType::INT)));
        assert!(includes_nulltype(
            &ExprValue::unresolved(opt(ExprType::STRING)).expr_type()
        ));
        assert!(!includes_nulltype(&ExprType::INT));
        assert!(!includes_nulltype(&crate::types::fixed_type(
            ExprType::list(ExprType::INT)
        )));
        assert!(!includes_nulltype(&ExprType::ANY));
        assert!(!includes_nulltype(
            &ExprValue::unresolved(ExprType::STRING).expr_type()
        ));
    }

    #[test]
    fn nullable_steps_symbol_walks_to_the_value() {
        let mut st = SymbolTable::new();
        st.set(
            "Steps.P.Output.X",
            ExprValue::unresolved(opt(ExprType::INT)),
        )
        .unwrap();
        st.set("Steps.Q.Output.Y", ExprValue::unresolved(ExprType::INT))
            .unwrap();
        st.set("Param.Z", ExprValue::unresolved(opt(ExprType::INT)))
            .unwrap();
        assert_eq!(
            nullable_steps_symbol("Steps.P.Output.X", &st).as_deref(),
            Some("Steps.P.Output.X")
        );
        assert_eq!(
            nullable_steps_symbol("Steps.P.Output.X.upper", &st).as_deref(),
            Some("Steps.P.Output.X")
        );
        assert_eq!(nullable_steps_symbol("Steps.Q.Output.Y", &st), None);
        assert_eq!(nullable_steps_symbol("Steps.P.Output", &st), None);
        assert_eq!(nullable_steps_symbol("Steps.R.Output.X", &st), None);
        assert_eq!(nullable_steps_symbol("Param.Z", &st), None);
    }
}
