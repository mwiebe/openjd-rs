// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Reading part of a list held in a symbol table: an index, a slice and
//! `len()` of a list symbol read the symbol table's value in place, so
//! their cost does not grow with the list's length. A format string that
//! indexes a long list parameter in every one of many arguments would
//! otherwise cost the list's length per argument.
//!
//! The cost is pinned by `peak_memory`, which counts every value an
//! evaluation materializes: a copy of the list is charged at its full
//! size, so a read that copies it has a peak that grows with the list.

use openjd_expr::{
    value::Float64, ExprProfile, ExprType, ExprValue, FunctionLibrary, HostContext,
    ParsedExpression, PathFormat, PathMappingRule, SymbolTable, DEFAULT_OPERATION_LIMIT,
};

/// `n` strings of one length, so every element costs the same.
fn string_list(n: usize) -> ExprValue {
    let items = (0..n)
        .map(|i| ExprValue::String(format!("item{i:05}")))
        .collect();
    ExprValue::make_list(items, ExprType::STRING).unwrap()
}

fn int_list(n: usize) -> ExprValue {
    ExprValue::ListInt((0..n as i64).collect())
}

/// A table holding `value` both as `Param.L` (an attribute path) and as
/// `L` (a bare name).
fn table_with(value: ExprValue) -> SymbolTable {
    let mut st = SymbolTable::new();
    st.set("Param.L", value.clone()).unwrap();
    st.set("L", value).unwrap();
    st
}

fn peak(expr: &str, st: &SymbolTable) -> usize {
    ParsedExpression::new(expr)
        .and_then(|p| {
            p.with_memory_limit(usize::MAX)
                .with_operation_limit(DEFAULT_OPERATION_LIMIT)
                .evaluate_with_metrics(&[st])
        })
        .unwrap_or_else(|e| panic!("{expr}: {e}"))
        .peak_memory
}

/// The peak of `expr` against a short and a long list symbol: equal when
/// the read does not copy the list.
fn peaks(expr: &str, list: fn(usize) -> ExprValue) -> (usize, usize) {
    (
        peak(expr, &table_with(list(4))),
        peak(expr, &table_with(list(20_000))),
    )
}

#[test]
fn index_of_a_list_symbol_does_not_copy_it() {
    for expr in [
        "Param.L[0]",
        "Param.L[-1]",
        "L[2]",
        "Param.L[len(Param.L) - 1]",
    ] {
        let (short, long) = peaks(expr, string_list);
        assert_eq!(short, long, "{expr}: peak grew with the list's length");
        let (short, long) = peaks(expr, int_list);
        assert_eq!(short, long, "{expr}: peak grew with the list's length");
    }
}

#[test]
fn slice_of_a_list_symbol_does_not_copy_it() {
    for expr in ["Param.L[1:3]", "L[:2]", "Param.L[-2:]", "Param.L[3:0:-1]"] {
        let (short, long) = peaks(expr, string_list);
        assert_eq!(short, long, "{expr}: peak grew with the list's length");
    }
}

#[test]
fn len_of_a_list_symbol_does_not_copy_it() {
    for expr in ["len(Param.L)", "len(L)"] {
        let (short, long) = peaks(expr, int_list);
        assert_eq!(short, long, "{expr}: peak grew with the list's length");
    }
}

#[test]
fn reading_the_whole_list_still_charges_it() {
    // The list itself is the result, so it is materialized and charged.
    let (short, long) = peaks("Param.L", string_list);
    assert!(long > short, "the result is the list: {short} vs {long}");
    let (short, long) = peaks("Param.L + []", int_list);
    assert!(long > short, "an operator takes a copy: {short} vs {long}");
}

#[test]
fn reads_in_place_with_each_profile_library() {
    // Template validation, job creation and a session each evaluate with
    // a library from `for_profile` (no host context, unresolved host
    // functions, and path mapping rules); each keeps the default
    // overloads and reads in place.
    let profiles = [
        ExprProfile::current(),
        ExprProfile::current().with_host_context(HostContext::Unresolved),
        ExprProfile::current()
            .with_host_context(HostContext::with_rules(Vec::<PathMappingRule>::new()).unwrap()),
    ];
    for profile in profiles {
        let lib = FunctionLibrary::for_profile(&profile);
        let peak_with = |st: &SymbolTable, expr: &str| {
            ParsedExpression::new(expr)
                .and_then(|p| p.with_library(&lib).evaluate_with_metrics(&[st]))
                .unwrap_or_else(|e| panic!("{expr}: {e}"))
                .peak_memory
        };
        for expr in ["Param.L[0]", "len(Param.L)", "Param.L[1:2]"] {
            let short = peak_with(&table_with(string_list(4)), expr);
            let long = peak_with(&table_with(string_list(20_000)), expr);
            assert_eq!(short, long, "{expr}: peak grew with the list's length");
        }
    }
}

#[test]
fn the_result_of_a_read_in_place_is_charged() {
    // A chained comparison holds two elements at once: they are charged,
    // so two 1,000,000-byte elements exceed a 1,500,000-byte limit.
    let items = (0..4)
        .map(|i| ExprValue::String(format!("{i}").repeat(1_000_000)))
        .collect();
    let st = table_with(ExprValue::make_list(items, ExprType::STRING).unwrap());
    let err = ParsedExpression::new("Param.L[0] < Param.L[1] < Param.L[2]")
        .and_then(|p| p.with_memory_limit(1_500_000).evaluate(&[&st]))
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("Expression memory usage (2000128 bytes) exceeded limit (1500000 bytes)"),
        "{err}"
    );
    // So is the result of `len()` read in place: three held at once
    // exceed a 100-byte limit.
    let st3 = table_with(int_list(1000));
    let err = ParsedExpression::new("len(Param.L) < len(Param.L) < len(Param.L)")
        .and_then(|p| p.with_memory_limit(100).evaluate(&[&st3]))
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("Expression memory usage (128 bytes) exceeded limit (100 bytes)"),
        "{err}"
    );
    // The stand-in an unresolved index dispatches with is charged too, as
    // its result is (64 bytes each, like the unresolved index): the peak
    // of one read is the stand-in and the index; of three, two held
    // results and the third read's stand-in and index.
    let mut st = table_with(int_list(100));
    st.set("Task.U", ExprValue::Unresolved(ExprType::INT))
        .unwrap();
    assert_eq!(peak("Param.L[Task.U]", &st), 128);
    assert_eq!(
        peak("[Param.L[Task.U], Param.L[Task.U], Param.L[Task.U]]", &st),
        256
    );
}

#[test]
fn index_of_a_list_symbol_larger_than_the_memory_limit() {
    // A list read in place is never materialized, so it does not count
    // against the limit; the list itself as the result does.
    let st = table_with(string_list(20_000));
    let eval = |expr: &str| {
        ParsedExpression::new(expr).and_then(|p| p.with_memory_limit(10_000).evaluate(&[&st]))
    };
    assert_eq!(
        eval("Param.L[7]").unwrap(),
        ExprValue::String("item00007".into())
    );
    assert_eq!(eval("len(L[100:102])").unwrap(), ExprValue::Int(2));
    let err = eval("Param.L").unwrap_err().to_string();
    assert!(err.contains("memory usage"), "{err}");
}

/// The default library, rebuilt so that no overload list is shared with
/// it: an evaluator using it reads every symbol by copying, through the
/// library's dispatch.
fn copying_library() -> FunctionLibrary {
    FunctionLibrary::new().merge((*FunctionLibrary::for_profile(&ExprProfile::current())).clone())
}

/// Evaluate `expr` once reading symbols in place and once through the
/// copying library: the value, or the error text, must be the same.
fn assert_same_as_copying(expr: &str, st: &SymbolTable) {
    let parsed = ParsedExpression::new(expr).unwrap();
    let lib = copying_library();
    let in_place = parsed
        .with_path_format(PathFormat::Posix)
        .evaluate(&[st])
        .map_err(|e| e.to_string());
    let copied = parsed
        .with_library(&lib)
        .with_path_format(PathFormat::Posix)
        .evaluate(&[st])
        .map_err(|e| e.to_string());
    assert_eq!(in_place, copied, "{expr}");
}

#[test]
fn reads_in_place_give_what_the_copying_dispatch_gives() {
    let mut st = table_with(string_list(5));
    st.set("Param.I", int_list(3)).unwrap();
    st.set("Param.E", ExprValue::ListInt(Vec::new())).unwrap();
    st.set(
        "Param.P",
        ExprValue::ListPath(vec!["/a/b".into(), "/c".into()], PathFormat::Posix, 0),
    )
    .unwrap();
    st.set(
        "Param.LL",
        ExprValue::make_list(
            vec![int_list(2), int_list(3)],
            ExprType::list(ExprType::INT).unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    st.set("Param.S", ExprValue::String("hello".into()))
        .unwrap();
    st.set("Param.N", ExprValue::Int(2)).unwrap();
    st.set("Param.B", ExprValue::ListBool(vec![false, true]))
        .unwrap();
    st.set(
        "Param.F",
        ExprValue::make_list(
            vec![
                ExprValue::Float(Float64::new(1.5).unwrap()),
                ExprValue::Float(Float64::new(-2.25).unwrap()),
            ],
            ExprType::FLOAT,
        )
        .unwrap(),
    )
    .unwrap();
    // The empty list of `list[nulltype]`.
    st.set(
        "Param.Z",
        ExprValue::make_list(Vec::new(), ExprType::NULLTYPE).unwrap(),
    )
    .unwrap();
    // A Windows list read by a POSIX evaluation fails its path-format
    // check, in place as when copied.
    st.set(
        "Param.W",
        ExprValue::ListPath(vec!["C:\\a".into()], PathFormat::Windows, 0),
    )
    .unwrap();
    // The same, as a bare name (a comprehension variable reaches the
    // in-place read this way).
    st.set(
        "W",
        ExprValue::ListPath(vec!["C:\\a".into()], PathFormat::Windows, 0),
    )
    .unwrap();
    // `true`, `false` and `null` parse as names, which a table can hold;
    // they still read as the literals.
    st.set("true", int_list(2)).unwrap();
    st.set("false", int_list(2)).unwrap();
    st.set("null", int_list(2)).unwrap();
    st.set("Task.S", ExprValue::Unresolved(ExprType::STRING))
        .unwrap();
    st.set("Task.U", ExprValue::Unresolved(ExprType::INT))
        .unwrap();
    for expr in [
        // index
        "Param.L[0]",
        "Param.L[4]",
        "Param.L[-5]",
        "Param.L[5]",
        "Param.L[-6]",
        "L[Param.N]",
        "Param.I[True]",
        "Param.I[1.0]",
        "Param.I['a']",
        "Param.I[Task.U]",
        "Param.E[0]",
        "Param.P[0]",
        "Param.P[1].name",
        "Param.LL[1]",
        "Param.LL[1][2]",
        "Param.S[1]",
        "Param.I[-9223372036854775808]",
        "Param.I[9223372036854775807]",
        "Param.B[1]",
        "Param.F[-1]",
        "Param.Z[0]",
        "Param.W[0]",
        "W[0]",
        "[x[0] for x in [W]][0]",
        "true[0]",
        "false[0]",
        "null[1]",
        // an unresolved index
        "Param.L[Task.U]",
        "Param.L[Task.S]",
        "Param.LL[Task.U]",
        "Param.P[Task.U]",
        "Param.E[Task.U]",
        "Param.Z[Task.U]",
        "Param.B[Task.U]",
        // slice
        "Param.L[1:3]",
        "Param.L[::-1]",
        "Param.L[::2]",
        "Param.L[10:20]",
        "Param.L[-100:2]",
        "Param.L[::0]",
        "Param.L[Param.N:]",
        "Param.L[:Task.U]",
        "Param.L['a':]",
        "Param.L[1.0:]",
        "Param.E[:]",
        "Param.P[1:]",
        "Param.LL[:1]",
        "Param.I[-9223372036854775808:9223372036854775807:9223372036854775807]",
        "Param.B[1:]",
        "Param.F[::-1]",
        "Param.Z[:]",
        "Param.W[0:]",
        "W[:1]",
        "null[0:1]",
        "false[:1]",
        // a bool bound
        "Param.L[True:]",
        "Param.L[::True]",
        "Param.L[:False]",
        // an unresolved bound
        "Param.L[Task.U:Task.U]",
        "Param.L[:Task.U:2]",
        "Param.L[Task.S:]",
        "Param.P[Task.U:]",
        "Param.Z[Task.U:]",
        // len
        "len(Param.L)",
        "len(Param.E)",
        "len(Param.P)",
        "len(Param.LL)",
        "len(Param.S)",
        "len(Task.U)",
        "len(Param.B)",
        "len(Param.F)",
        "len(Param.Z)",
        "len(Param.W)",
        "len(W)",
        "len(true)",
        "len(false)",
        // `len` as a method takes the receiver as its first argument
        "Param.S.len(Param.L)",
        "Param.L.len()",
        "len(Param.L, Param.L)",
        "len(Param.N)",
        // a name that is not in the table
        "Param.Missing[0]",
        "len(Param.Missing)",
        "Missing[0:1]",
    ] {
        assert_same_as_copying(expr, &st);
    }
    // Around the evaluation depth limit, where the receiver's own depth
    // decides. Deeper nesting is refused at parse time.
    let mut too_deep = 0;
    for k in 55..70 {
        for inner in ["len(L)", "len(L[0])", "len(L[0:1])"] {
            let expr = format!("{}{inner}{}", "-(".repeat(k), ")".repeat(k));
            let Ok(parsed) = ParsedExpression::new(&expr) else {
                continue;
            };
            assert_same_as_copying(&expr, &st);
            if let Err(e) = parsed.evaluate(&st) {
                assert!(e.to_string().contains("nesting depth"), "{expr}: {e}");
                too_deep += 1;
            }
        }
    }
    assert!(too_deep > 0, "no case reached the evaluation depth limit");
}

#[test]
fn an_unresolved_index_or_bound_does_not_copy_the_list() {
    // Template validation and job creation index a list parameter by a
    // task parameter: the result is typed from the list's type alone.
    let with_task = |list: ExprValue| {
        let mut st = table_with(list);
        st.set("Task.U", ExprValue::Unresolved(ExprType::INT))
            .unwrap();
        st
    };
    for expr in [
        "Param.L[Task.U]",
        "L[Task.U:]",
        "Param.L[:Task.U]",
        "Param.L[0:Task.U:2]",
    ] {
        let short = peak(expr, &with_task(string_list(4)));
        let long = peak(expr, &with_task(string_list(20_000)));
        assert_eq!(short, long, "{expr}: peak grew with the list's length");
    }
}

#[test]
fn an_unresolved_slice_of_a_list_read_in_place_releases_only_its_bounds() {
    // The list read in place was never charged, so only the bounds are
    // released. The peak comes after the slice, with both `Param.J` values
    // live and no copy of `Param.L` in either evaluation, so it is the
    // same in place as copied; releasing the list too would lower it.
    let mut st = table_with(int_list(10_000));
    st.set("Param.J", int_list(20_000)).unwrap();
    st.set("Task.U", ExprValue::Unresolved(ExprType::INT))
        .unwrap();
    let lib = copying_library();
    let expr = "[Param.J, Param.L[Task.U:], Param.J]";
    let parsed = ParsedExpression::new(expr).unwrap();
    let in_place = parsed.evaluate_with_metrics(&[&st]).unwrap();
    let copied = parsed
        .with_library(&lib)
        .evaluate_with_metrics(&[&st])
        .unwrap();
    assert_eq!(in_place.value, copied.value);
    assert_eq!(in_place.peak_memory, copied.peak_memory, "{expr}");
    assert_eq!(
        in_place.peak_memory,
        2 * int_list(20_000).memory_size() + 64
    );
}

#[test]
fn the_last_symbol_table_wins() {
    // Tables are searched last to first, for a read in place as for a
    // copy: a comprehension's variable shadows a table symbol of its name.
    let outer = table_with(int_list(3));
    let mut inner = SymbolTable::new();
    inner.set("L", ExprValue::ListInt(vec![9])).unwrap();
    for (expr, want) in [("L[0]", 9), ("len(L)", 1), ("len(L[0:])", 1)] {
        let got = ParsedExpression::new(expr)
            .and_then(|p| p.with_memory_limit(10_000).evaluate(&[&outer, &inner]))
            .unwrap();
        assert_eq!(got, ExprValue::Int(want), "{expr}");
    }
    let mut st = SymbolTable::new();
    st.set("x", int_list(3)).unwrap();
    let got = ParsedExpression::new("[x[0] for x in [[9]]]")
        .and_then(|p| p.evaluate(&st))
        .unwrap();
    assert_eq!(got, ExprValue::ListInt(vec![9]));
}

#[test]
fn an_unresolved_bound_that_cannot_be_an_int_does_not_copy_the_list() {
    // The dispatch refuses the slice on its types, with the stand-in in
    // the list's place: the list is not copied, so a list over the memory
    // limit gets the type error.
    let mut st = table_with(int_list(5000));
    st.set("Task.S", ExprValue::Unresolved(ExprType::STRING))
        .unwrap();
    let err = ParsedExpression::new("Param.L[Task.S:]")
        .and_then(|p| p.with_memory_limit(10_000).evaluate(&[&st]))
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "Cannot subscript type list[int] with slice bounds of type string, nulltype, nulltype\n  Param.L[Task.S:]\n  ~~~~~~~^~~~~~~~~"
    );
}

#[test]
fn a_regex_compiled_in_an_index_sees_the_smaller_footprint() {
    // A regex is cached only when its charge fits the memory budget at the
    // time it is compiled. A list read in place is not charged, so a regex
    // compiled while a subscript's index is evaluated can be cached where
    // a copying read would have compiled it uncached; later steps then see
    // the cache's charge and its hits (specs/expr/evaluator.md, "Reading a
    // symbol in place").
    let items = (0..10_000)
        .map(|i| ExprValue::String(format!("{i:020}")))
        .collect();
    let st = table_with(ExprValue::make_list(items, ExprType::STRING).unwrap());
    let lib = copying_library();
    let expr = "len(Param.L[len(re_findall('a', 'a'))]) + len(re_findall('a', 'a'))";
    let parsed = ParsedExpression::new(expr).unwrap();
    let in_place = parsed
        .with_memory_limit(1_300_000)
        .evaluate_with_metrics(&[&st])
        .unwrap();
    let copied = parsed
        .with_library(&lib)
        .with_memory_limit(1_300_000)
        .evaluate_with_metrics(&[&st])
        .unwrap();
    assert_eq!(in_place.value, copied.value);
    // The second `re_findall` hits the cache in place, so it skips its
    // compile's one operation.
    assert_eq!(in_place.operation_count + 1, copied.operation_count);
}

#[test]
fn a_concrete_index_of_another_type_copies_the_list() {
    // An index or bound that is neither an int nor omitted (nor
    // unresolved) goes to the dispatch with a copy of the list, tracked on
    // the receiver: a list over the memory limit fails there, before the
    // dispatch's type error. Each figure is the copy (64 + 5,000 × 8 =
    // 40,064 bytes) and the evaluated index or bounds.
    let st = table_with(int_list(5000));
    for (expr, figure, caret) in [
        ("Param.L['a']", 40136, "  ~~~~~~^"),
        ("Param.L[True]", 40128, "  ~~~~~~^"),
        ("L[1.0:]", 40259, "  ^"),
        ("Param.L[None:2.5]", 40259, "  ~~~~~~^"),
    ] {
        let err = ParsedExpression::new(expr)
            .and_then(|p| p.with_memory_limit(1000).evaluate(&[&st]))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "Expression memory usage ({figure} bytes) exceeded limit (1000 bytes)\n  {expr}\n{caret}"
            ),
            "{expr}"
        );
    }
}

#[test]
fn reads_in_place_charge_everything_but_the_list() {
    // In place, every operand is still tracked and released as the
    // dispatch does it: the peak is the copying peak less the list, also
    // when one expression reads the list several times.
    let list = int_list(1000);
    let st = table_with(list.clone());
    let lib = copying_library();
    for expr in [
        "Param.L[0] + Param.L[1] + Param.L[2] + Param.L[3]",
        "Param.L[0:1] + Param.L[1:2] + Param.L[2:3]",
        "L[-1:] + L[:1] + L[::999]",
    ] {
        let parsed = ParsedExpression::new(expr).unwrap();
        let in_place = parsed.evaluate_with_metrics(&[&st]).unwrap();
        let copied = parsed
            .with_library(&lib)
            .evaluate_with_metrics(&[&st])
            .unwrap();
        assert_eq!(
            copied.peak_memory - in_place.peak_memory,
            list.memory_size(),
            "{expr}"
        );
    }
}

#[test]
fn a_library_overriding_getitem_is_called() {
    // A host overload more specific than the default one wins dispatch;
    // an in-place read must not bypass it.
    let mut lib = (*FunctionLibrary::for_profile(&ExprProfile::current())).clone();
    lib.register_sig("__getitem__", "(list[string], int) -> string", |_, _| {
        Ok(ExprValue::String("host".into()))
    })
    .unwrap();
    lib.register_sig(
        "__getitem__",
        "(list[string], int | nulltype, int | nulltype, int | nulltype) -> list[string]",
        |_, _| ExprValue::make_list(Vec::new(), ExprType::STRING),
    )
    .unwrap();
    lib.register_sig("len", "(list[string]) -> int", |_, _| {
        Ok(ExprValue::Int(-1))
    })
    .unwrap();
    let st = table_with(string_list(3));
    let eval = |expr: &str| {
        ParsedExpression::new(expr)
            .and_then(|p| p.with_library(&lib).evaluate(&[&st]))
            .unwrap()
    };
    assert_eq!(eval("Param.L[0]"), ExprValue::String("host".into()));
    assert_eq!(eval("len(Param.L[0:2])"), ExprValue::Int(-1));
    assert_eq!(eval("len(L)"), ExprValue::Int(-1));
}

#[test]
fn a_library_overriding_only_len_is_called() {
    // Each function is checked on its own: a library that replaces `len`
    // and keeps the default `__getitem__` still gets its `len`, while
    // indexing reads in place.
    let mut lib = (*FunctionLibrary::for_profile(&ExprProfile::current())).clone();
    lib.register_sig("len", "(list[int]) -> int", |_, _| Ok(ExprValue::Int(-1)))
        .unwrap();
    let st = table_with(int_list(1000));
    let eval = |expr: &str| {
        ParsedExpression::new(expr)
            .and_then(|p| p.with_library(&lib).evaluate(&[&st]))
            .unwrap()
    };
    assert_eq!(eval("len(Param.L)"), ExprValue::Int(-1));
    assert_eq!(eval("Param.L[999]"), ExprValue::Int(999));
}

#[test]
fn a_keyword_named_list_is_read_in_place() {
    // `Param.if` parses through a keyword rename; the renamed path is the
    // one looked up, in place as when copied.
    let reads = ["Param.if[0]", "len(Param.if)", "Param.if[1:2]"];
    let peaks_for = |n: usize| {
        let mut st = SymbolTable::new();
        st.set("Param.if", string_list(n)).unwrap();
        reads.map(|expr| peak(expr, &st))
    };
    assert_eq!(peaks_for(4), peaks_for(20_000));
}

#[test]
fn a_library_without_getitem_refuses_the_subscript() {
    let lib = FunctionLibrary::new();
    let st = table_with(int_list(3));
    for (expr, caret) in [("Param.L[0]", "~~~~~~~^~~"), ("L[0:1]", "~^~~~~")] {
        let err = ParsedExpression::new(expr)
            .and_then(|p| p.with_library(&lib).evaluate(&[&st]))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!("Cannot subscript type list[int]\n  {expr}\n  {caret}"),
            "{expr}"
        );
    }
}

#[test]
fn reads_in_place_count_the_same_operations() {
    let st = table_with(string_list(50));
    let lib = copying_library();
    for expr in [
        "Param.L[3]",
        "L[3]",
        "Param.L[1:40:3]",
        "len(Param.L)",
        "Param.L[len(L) - 1]",
    ] {
        let parsed = ParsedExpression::new(expr).unwrap();
        let in_place = parsed.evaluate_with_metrics(&[&st]).unwrap();
        let copied = parsed
            .with_library(&lib)
            .evaluate_with_metrics(&[&st])
            .unwrap();
        assert_eq!(in_place.value, copied.value, "{expr}");
        assert_eq!(
            in_place.operation_count, copied.operation_count,
            "{expr}: operation count"
        );
        assert!(
            in_place.peak_memory <= copied.peak_memory,
            "{expr}: {} > {}",
            in_place.peak_memory,
            copied.peak_memory
        );
    }
}
