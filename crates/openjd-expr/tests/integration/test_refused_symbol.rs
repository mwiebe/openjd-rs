// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! A refused symbol (`SymbolTable::set_refused`) fails an expression only
//! when the expression reads it.

use openjd_expr::symbol_table::{SerializedSymbolTable, SymbolTableEntry};
use openjd_expr::{
    ExprType, ExprValue, ExpressionErrorKind, FormatString, FormatStringOptions, ParsedExpression,
    PathFormat, SymbolTable,
};

const WHY: &str = "too large";

fn table(use_it: bool) -> SymbolTable {
    let mut st = SymbolTable::new();
    st.set("Param.Use", use_it).unwrap();
    st.set_refused("Steps.P.TaskParam.F", WHY).unwrap();
    st.set_refused("Big", WHY).unwrap();
    st
}

fn eval(expr: &str, st: &SymbolTable) -> Result<ExprValue, String> {
    ParsedExpression::new(expr)
        .and_then(|p| p.evaluate(st))
        .map_err(|e| e.to_string())
}

#[test]
fn a_branch_not_taken_does_not_read_it() {
    let st = table(false);
    for expr in [
        "Param.Use and len(Steps.P.TaskParam.F) > 0",
        "len(Steps.P.TaskParam.F) if Param.Use else 0",
        "Param.Use and len(Big) > 0",
    ] {
        let v = eval(expr, &st).unwrap_or_else(|e| panic!("{expr}: {e}"));
        assert!(
            v == ExprValue::Bool(false) || v == ExprValue::Int(0),
            "{expr}: {v:?}"
        );
    }
}

#[test]
fn a_dotted_read_fails_with_the_reason_at_the_symbol() {
    assert_eq!(
        eval("Param.Use and len(Steps.P.TaskParam.F) > 0", &table(true)).unwrap_err(),
        concat!(
            "'Steps.P.TaskParam.F' cannot be read: too large\n",
            "  Param.Use and len(Steps.P.TaskParam.F) > 0\n",
            "                    ~~~~~~~~~~~~~~~~~~^"
        )
    );
}

#[test]
fn a_bare_name_read_fails_with_the_reason_at_the_name() {
    assert_eq!(
        eval("1 + len(Big)", &table(true)).unwrap_err(),
        concat!(
            "'Big' cannot be read: too large\n",
            "  1 + len(Big)\n",
            "          ^~~"
        )
    );
}

#[test]
fn the_error_kind_names_the_symbol_and_reason() {
    let err = ParsedExpression::new("Big")
        .and_then(|p| p.evaluate(&table(true)))
        .unwrap_err();
    match err.kind() {
        ExpressionErrorKind::RefusedSymbol { name, reason } => {
            assert_eq!((name.as_str(), reason.as_str()), ("Big", WHY));
        }
        k => panic!("{k:?}"),
    }
}

/// With an unresolved test, both branches are evaluated speculatively, and
/// a value error in one is absorbed. A refused read is not: like a budget
/// exceedance, it fails whatever value the symbol would have had.
#[test]
fn an_undecidable_branch_does_not_absorb_it() {
    let mut st = table(true);
    st.set("Param.U", ExprType::BOOL).unwrap();
    assert_eq!(
        eval("len(Big) if Param.U else 0", &st).unwrap_err(),
        concat!(
            "'Big' cannot be read: too large\n",
            "  len(Big) if Param.U else 0\n",
            "      ^~~"
        )
    );
    // A value error in the same place is absorbed.
    let v = eval("int('x') if Param.U else 0", &st).unwrap();
    assert!(v.is_unresolved(), "{v:?}");
}

#[test]
fn a_format_string_interpolation_fails_only_when_it_reads_it() {
    let opts = FormatStringOptions::default();
    let fs = FormatString::new("n={{ len(Big) if Param.Use else 0 }}").unwrap();
    assert_eq!(fs.resolve_string_with(&table(false), &opts).unwrap(), "n=0");
    let err = fs.resolve_string_with(&table(true), &opts).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("'Big' cannot be read: too large\n"),
        "{err}"
    );
}

#[test]
fn the_table_reports_it_as_a_leaf_with_no_value() {
    let st = table(true);
    assert_eq!(st.refusal("Big"), Some(WHY));
    assert_eq!(st.refusal("Param.Use"), None);
    assert_eq!(st.get_value("Big"), None);
    assert!(st.contains("Big"));
    assert!(matches!(st.get("Big"), Some(SymbolTableEntry::Refused(w)) if w == WHY));
    assert_eq!(
        st.all_paths(""),
        vec!["Big", "Param.Use", "Steps.P.TaskParam.F"]
    );
}

#[test]
fn set_refused_conflicts_as_set_does() {
    let mut st = SymbolTable::new();
    st.set("A", 1).unwrap();
    assert_eq!(
        st.set_refused("A.B", WHY).unwrap_err().to_string(),
        "Cannot set 'A.B': 'A' is not a table"
    );
    st.set("C.D", 1).unwrap();
    assert_eq!(
        st.set_refused("C", WHY).unwrap_err().to_string(),
        "Cannot set 'C': 'C' is not a table"
    );
    // A refused symbol is a leaf: nothing can be set under it.
    st.set_refused("Big", WHY).unwrap();
    assert_eq!(
        st.set("Big.X", 1).unwrap_err().to_string(),
        "Cannot set 'Big.X': 'Big' is not a table"
    );
}

#[test]
fn merge_from_copies_it() {
    let mut dest = SymbolTable::new();
    dest.set("Big", 1).unwrap();
    dest.merge_from(&table(true));
    assert_eq!(dest.refusal("Big"), Some(WHY));
    assert_eq!(dest.refusal("Steps.P.TaskParam.F"), Some(WHY));
}

#[test]
fn copy_symbol_value_copies_it() {
    let mut dest = SymbolTable::new();
    openjd_expr::format_string::copy_symbol_value(
        "Steps.P.TaskParam.F.upper",
        &table(true),
        &mut dest,
    );
    assert_eq!(dest.refusal("Steps.P.TaskParam.F"), Some(WHY));
}

#[test]
fn the_transport_format_carries_it() {
    let st = table(true);
    let ser = SerializedSymbolTable::from_symtab(&st);
    assert_eq!(
        ser.as_value(),
        &serde_json::json!([
            {"name": "Big", "refused": WHY},
            {"name": "Param.Use", "value": "true", "type": "bool"},
            {"name": "Steps.P.TaskParam.F", "refused": WHY},
        ])
    );
    let back = ser.to_symtab(PathFormat::Posix).unwrap();
    assert_eq!(back.refusal("Big"), Some(WHY));
    assert_eq!(back.refusal("Steps.P.TaskParam.F"), Some(WHY));
    assert_eq!(back.get_value("Param.Use"), Some(&ExprValue::Bool(true)));
    let de: SymbolTable = serde_json::from_value(ser.as_value().clone()).unwrap();
    assert_eq!(de.refusal("Big"), Some(WHY));
}

#[test]
fn a_transport_refusal_must_be_a_string() {
    let bad = serde_json::json!([{"name": "Big", "refused": 1}]);
    assert_eq!(
        SerializedSymbolTable::from_value(bad.clone())
            .to_symtab(PathFormat::Posix)
            .unwrap_err(),
        "SerializedSymbolTable: 'refused' must be a string"
    );
    assert_eq!(
        serde_json::from_value::<SymbolTable>(bad)
            .unwrap_err()
            .to_string(),
        "SerializedSymbolTable: 'refused' must be a string"
    );
}

/// A dotted symbol with a contextual keyword in it (`if`, which the parser
/// renames to a same-length placeholder) is named as written.
#[test]
fn a_keyword_named_symbol_is_named_as_written() {
    let mut st = SymbolTable::new();
    st.set_refused("Steps.P.TaskParam.if", WHY).unwrap();
    assert_eq!(
        eval("len(Steps.P.TaskParam.if)", &st).unwrap_err(),
        concat!(
            "'Steps.P.TaskParam.if' cannot be read: too large\n",
            "  len(Steps.P.TaskParam.if)\n",
            "      ~~~~~~~~~~~~~~~~~~^~"
        )
    );
}

/// `entries`, the reader a host uses for values it binds, does not accept a
/// refused symbol's entry: it has no `type`. Only `to_symtab` restores one.
#[test]
fn entries_reject_a_refused_entry() {
    use openjd_expr::SerializedSymbolTableError;
    let ser =
        SerializedSymbolTable::from_value(serde_json::json!([{"name": "Big", "refused": WHY}]));
    let read: Vec<_> = ser.entries().unwrap().collect();
    assert_eq!(
        read,
        [Err(SerializedSymbolTableError::NoType("Big".to_string()))]
    );
    assert_eq!(
        ser.to_symtab(PathFormat::Posix).unwrap().refusal("Big"),
        Some(WHY)
    );
}
