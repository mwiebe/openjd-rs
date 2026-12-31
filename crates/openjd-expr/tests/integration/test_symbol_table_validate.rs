// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `SerializedSymbolTable::validate`: it accepts exactly the symbol tables
//! `to_symtab` loads, reports the entry `to_symtab` fails on, and never
//! quotes a value.

use openjd_expr::value::Float64;
use openjd_expr::{
    ExprType, ExprValue, PathFormat, SerializedSymbolTable, SerializedSymbolTableError,
    SymbolTable, SymbolTableLoadError, TransportValueProblem, MAX_SYMBOL_TABLE_ENTRIES,
};

fn table(json: &str) -> SerializedSymbolTable {
    SerializedSymbolTable::from_json_str(json).unwrap()
}

fn entry(name: &str, ty: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"name": name, "type": ty, "value": value})
}

fn one(ty: &str, value: serde_json::Value) -> SerializedSymbolTable {
    SerializedSymbolTable::from_value(serde_json::Value::Array(vec![entry("A.V", ty, value)]))
}

/// `validate` and `to_symtab` agree on `t`, in both path formats, and when
/// both refuse it they refuse the same entry.
fn assert_agrees_with_to_symtab(t: &SerializedSymbolTable) {
    let validated = t.validate();
    for format in [PathFormat::Posix, PathFormat::Windows] {
        let loaded = t.to_symtab(format);
        assert_eq!(
            validated.is_ok(),
            loaded.is_ok(),
            "{}: validate {validated:?}, to_symtab({format:?}) {loaded:?}",
            t.as_value()
        );
    }
    let (Err(e), Some(entries)) = (&validated, t.as_value().as_array()) else {
        return;
    };
    if entries.len() > MAX_SYMBOL_TABLE_ENTRIES {
        return;
    }
    // The entry `validate` names is the first one `to_symtab` cannot load:
    // the entries before it load, and with it they do not.
    let loads = |n: usize| {
        SerializedSymbolTable::from_value(serde_json::Value::Array(entries[..n].to_vec()))
            .to_symtab(PathFormat::Posix)
            .is_ok()
    };
    let first = (1..=entries.len())
        .find(|&n| !loads(n))
        .map(|n| n - 1)
        .expect("to_symtab refuses the whole symbol table, so some prefix fails");
    match e {
        SymbolTableLoadError::Structure(SerializedSymbolTableError::NoName(i)) => {
            assert_eq!(*i, first, "{}: {e}", t.as_value());
        }
        SymbolTableLoadError::Structure(
            SerializedSymbolTableError::NoType(name)
            | SerializedSymbolTableError::NoValue(name)
            | SerializedSymbolTableError::BadType { name, .. },
        )
        | SymbolTableLoadError::Value { name, .. }
        | SymbolTableLoadError::NameConflict { name, .. } => {
            assert_eq!(
                entries[first].get("name").and_then(|n| n.as_str()),
                Some(name.as_str()),
                "{}: validate names another entry than the first to_symtab fails on: {e}",
                t.as_value()
            );
        }
        other => panic!("{}: {other:?}", t.as_value()),
    }
}

/// The message of `validate`'s error for `t`.
fn message(t: &SerializedSymbolTable) -> String {
    assert_agrees_with_to_symtab(t);
    t.validate().unwrap_err().to_string()
}

fn problem(t: &SerializedSymbolTable) -> TransportValueProblem {
    assert_agrees_with_to_symtab(t);
    match t.validate() {
        Err(SymbolTableLoadError::Value { problem, name, .. }) => {
            assert_eq!(name, "A.V");
            problem
        }
        other => panic!("{}: {other:?}", t.as_value()),
    }
}

// ══════════════════════════════════════════════════════════════
// Values, type by type
// ══════════════════════════════════════════════════════════════

/// Every value kind the loader reads, against the problem `validate`
/// reports for it, or none.
#[test]
fn value_problems_by_type() {
    use serde_json::json;
    use TransportValueProblem as P;
    let cases: &[(&str, serde_json::Value, Option<P>)] = &[
        // int: base-10 text within the 64-bit signed range, no white space.
        ("int", json!("42"), None),
        ("int", json!("-9223372036854775808"), None),
        ("int", json!("+9223372036854775807"), None),
        ("int", json!("9223372036854775808"), Some(P::IntOutOfRange)),
        ("int", json!("-9223372036854775809"), Some(P::IntOutOfRange)),
        (
            "int",
            json!("+99999999999999999999"),
            Some(P::IntOutOfRange),
        ),
        ("int", json!("1".repeat(5000)), Some(P::IntOutOfRange)),
        ("int", json!(" 1 "), Some(P::NotAnInt)),
        ("int", json!("1_000"), Some(P::NotAnInt)),
        ("int", json!("\u{0665}"), Some(P::NotAnInt)),
        ("int", json!("1.0"), Some(P::NotAnInt)),
        ("int", json!(""), Some(P::NotAnInt)),
        // Text that overflows before it stops being digits is not an int.
        ("int", json!("99999999999999999999x"), Some(P::NotAnInt)),
        ("int", json!("-99999999999999999999 "), Some(P::NotAnInt)),
        ("int", json!(42), Some(P::NotAString)),
        // float: Rust's f64 text, finite, no white space.
        ("float", json!("1.50"), None),
        ("float", json!("-1e300"), None),
        ("float", json!(".5"), None),
        ("float", json!("5."), None),
        ("float", json!("1e400"), Some(P::FloatNotFinite)),
        ("float", json!("inf"), Some(P::FloatNotFinite)),
        ("float", json!("NaN"), Some(P::FloatNotFinite)),
        ("float", json!(" 1.5"), Some(P::NotAFloat)),
        ("float", json!("1_0.5"), Some(P::NotAFloat)),
        ("float", json!("0x10"), Some(P::NotAFloat)),
        ("float", json!(1.5), Some(P::NotAString)),
        // bool
        ("bool", json!("true"), None),
        ("bool", json!("OFF"), None),
        ("bool", json!("maybe"), Some(P::NotABool)),
        ("bool", json!(true), Some(P::NotAString)),
        // string and path: any JSON string.
        ("string", json!(""), None),
        ("string", json!("\u{1F600}"), None),
        ("string", json!(null), Some(P::NotAString)),
        ("path", json!("C:\\x\\y"), None),
        ("path", json!("/a/b"), None),
        ("path", json!(["/a"]), Some(P::NotAString)),
        // range_expr
        ("range_expr", json!("1-10:2"), None),
        ("range_expr", json!("1-"), Some(P::NotARangeExpr)),
        // nulltype
        ("nulltype", json!("null"), None),
        ("nulltype", json!("None"), Some(P::NotNull)),
        ("list[nulltype]", json!([]), None),
        ("list[nulltype]", json!(["null"]), Some(P::NullInList)),
        (
            "list[list[nulltype]]",
            json!([["null"]]),
            Some(P::NullInList),
        ),
        ("noreturn", json!("x"), Some(P::NoTransportForm)),
        // Types with no transport form.
        ("any", json!("x"), Some(P::NoTransportForm)),
        ("int | string", json!("1"), Some(P::NoTransportForm)),
        ("any", json!(5), Some(P::NoTransportForm)),
        ("range_expr", json!(5), Some(P::NotAString)),
        ("nulltype", json!(null), Some(P::NotAString)),
        ("unresolved[list[int]]", json!([]), Some(P::NoTransportForm)),
        // Lists: a JSON array, each element by its element type.
        ("list[int]", json!(["1", "2"]), None),
        ("list[int]", json!([]), None),
        ("list[int]", json!("[1]"), Some(P::NotAList)),
        ("list[int]", json!(["1", "x"]), Some(P::NotAnInt)),
        (
            "list[float]",
            json!(["1.0", "inf"]),
            Some(P::FloatNotFinite),
        ),
        ("list[path]", json!(["/a", "b"]), None),
        ("list[path]", json!(["/a", 1]), Some(P::NotAString)),
        ("list[string]", json!([["a"]]), Some(P::NotAString)),
        ("list[list[int]]", json!([["1"], []]), None),
        (
            "list[list[int]]",
            json!([["9223372036854775808"]]),
            Some(P::IntOutOfRange),
        ),
        (
            "list[list[list[int]]]",
            json!([[["1"]]]),
            Some(P::NestedTooDeeply),
        ),
        (
            "list[range_expr]",
            json!(["1-3", "x"]),
            Some(P::NotARangeExpr),
        ),
    ];
    for (ty, value, expected) in cases {
        let t = one(ty, value.clone());
        assert_agrees_with_to_symtab(&t);
        match expected {
            None => assert_eq!(t.validate(), Ok(()), "{ty} {value}"),
            Some(p) => assert_eq!(problem(&t), *p, "{ty} {value}"),
        }
    }
}

/// A lone surrogate cannot reach a symbol table: the JSON reader refuses its
/// escape, so no string value of a `SerializedSymbolTable` is invalid UTF-8.
#[test]
fn lone_surrogate_does_not_parse() {
    for escape in [r"\ud800", r"\udc00", r"\ud800x", r"\ud800\u0041"] {
        let json = format!(r#"[{{"name":"A","type":"string","value":"{escape}"}}]"#);
        assert!(
            SerializedSymbolTable::from_json_str(&json).is_err(),
            "{json}"
        );
    }
}

// ══════════════════════════════════════════════════════════════
// Structure, names and the entry cap
// ══════════════════════════════════════════════════════════════

#[test]
fn structure_messages() {
    let cases: &[(&str, &str)] = &[
        (r#"{}"#, "the symbol table is not a JSON array"),
        (r#""x""#, "the symbol table is not a JSON array"),
        (
            r#"[{"name":"A","type":"int","value":"1"},{"type":"int","value":"1"}]"#,
            "entry 1 of the symbol table has no string 'name'",
        ),
        (
            r#"[{"name":5,"type":"int","value":"1"}]"#,
            "entry 0 of the symbol table has no string 'name'",
        ),
        (
            r#"[{"name":"A","value":"1"}]"#,
            "symbol 'A' has no string 'type'",
        ),
        (
            r#"[{"name":"A","type":"int"}]"#,
            "symbol 'A' has no 'value'",
        ),
        (
            r#"[{"name":"A","type":"integer","value":"1"}]"#,
            "symbol 'A' has the type 'integer', which is not a type: ",
        ),
    ];
    for (json, expected) in cases {
        let got = message(&table(json));
        assert!(got.starts_with(expected), "{json}: {got}");
    }
}

#[test]
fn value_messages_name_symbol_type_and_problem() {
    let cases: &[(&str, serde_json::Value, &str)] = &[
        (
            "int",
            serde_json::json!("9223372036854775808"),
            "symbol 'A.V' of type int has a value that does not load: an int value must be within the 64-bit signed integer range",
        ),
        (
            "float",
            serde_json::json!("1e400"),
            "symbol 'A.V' of type float has a value that does not load: a float value must be a finite number",
        ),
        (
            "list[int]",
            serde_json::json!(["1", "two"]),
            "symbol 'A.V' of type list[int] has a value that does not load: an int value must be a base-10 integer",
        ),
    ];
    for (ty, value, expected) in cases {
        assert_eq!(message(&one(ty, value.clone())), *expected);
    }
}

/// Every problem's message, each through `validate`'s error.
#[test]
fn every_problem_message() {
    use serde_json::json;
    let cases: &[(&str, serde_json::Value, &str)] = &[
        ("list[int]", json!("1"), "a list value must be a JSON array"),
        (
            "int",
            json!(1),
            "a value that is not a list must be a JSON string",
        ),
        ("int", json!("x"), "an int value must be a base-10 integer"),
        (
            "int",
            json!("9223372036854775808"),
            "an int value must be within the 64-bit signed integer range",
        ),
        (
            "float",
            json!("x"),
            "a float value must be a decimal number",
        ),
        (
            "float",
            json!("inf"),
            "a float value must be a finite number",
        ),
        (
            "bool",
            json!("x"),
            "a bool value must be true, false, yes, no, on, off, 1 or 0",
        ),
        (
            "range_expr",
            json!("x"),
            "a range_expr value must be a range expression",
        ),
        ("nulltype", json!("x"), "a nulltype value must be null"),
        ("any", json!("x"), "the type has no transport form"),
        (
            "list[list[list[int]]]",
            json!([[["1"]]]),
            "the value is nested too deeply",
        ),
        (
            "list[nulltype]",
            json!(["null"]),
            "a list value must not hold null",
        ),
    ];
    for (ty, value, problem) in cases {
        assert_eq!(
            message(&one(ty, value.clone())),
            format!("symbol 'A.V' of type {ty} has a value that does not load: {problem}")
        );
    }
}

/// No message quotes the value, whatever is wrong with it.
#[test]
fn messages_never_quote_the_value() {
    let secret = "SECRET-7f3a";
    let values = [
        serde_json::json!(secret),
        serde_json::json!([secret]),
        serde_json::json!([[secret]]),
        serde_json::json!({ "k": secret }),
    ];
    for ty in [
        "int",
        "float",
        "bool",
        "range_expr",
        "nulltype",
        "any",
        "list[int]",
        "list[list[float]]",
        "string",
        "list[path]",
    ] {
        for value in &values {
            let t = one(ty, value.clone());
            assert_agrees_with_to_symtab(&t);
            if let Err(e) = t.validate() {
                let text = format!("{e} {e:?}");
                assert!(!text.contains(secret), "{ty} {value}: {text}");
            }
        }
    }
}

/// `text` as a message shows it: each of its first 128 characters escaped
/// by `char::escape_debug`, in single quotes when `quoted`, then
/// ` (first 128 of N characters)` when it has more, N counting characters.
fn shown(text: &str, quoted: bool) -> String {
    let q = if quoted { "'" } else { "" };
    let head: String = text
        .chars()
        .take(128)
        .flat_map(char::escape_debug)
        .collect();
    let count = text.chars().count();
    let tail = if count > 128 {
        format!(" (first 128 of {count} characters)")
    } else {
        String::new()
    };
    format!("{q}{head}{q}{tail}")
}

/// Every piece of text a message takes from the symbol table, crossed with
/// every kind of text: each is shown as [`shown`] gives it, and the
/// message is one line of bounded length. The pieces are an entry's name
/// in each variant that names it, the `type` as written and the parser's
/// reason in `BadType`, the parsed type in `Value`, and the conflicting
/// path component in `NameConflict`.
#[test]
fn every_shown_text_is_escaped_and_cut() {
    let kinds: [(&str, String); 5] = [
        ("plain", "Ab_1".to_string()),
        (
            "needs escaping",
            "A'\"\\\n\r\t\u{0}\u{202E}\u{2028}é".to_string(),
        ),
        ("128 characters", "é".repeat(128)),
        ("200 ASCII characters", "x".repeat(200)),
        ("200 two-byte characters", "é".repeat(200)),
    ];
    // Each path: how to build a symbol table from the text, and the parts of
    // its message, in order, with the shown text in between.
    type Build = fn(&str) -> (serde_json::Value, Vec<String>);
    let paths: [(&str, Build); 6] = [
        ("NoType name", |s| {
            (
                serde_json::json!([{"name": s, "value": "1"}]),
                vec![format!("symbol {} has no string 'type'", shown(s, true))],
            )
        }),
        ("NoValue name", |s| {
            (
                serde_json::json!([{"name": s, "type": "int"}]),
                vec![format!("symbol {} has no 'value'", shown(s, true))],
            )
        }),
        ("BadType name, type text and reason", |s| {
            // The text as the name, and inside the type text, whose parse
            // error then quotes it in turn.
            let type_str = format!("list[{s}]");
            let reason = openjd_expr::ExprType::parse(&type_str).unwrap_err();
            (
                serde_json::json!([{"name": s, "type": type_str, "value": "1"}]),
                vec![format!(
                    "symbol {} has the type {}, which is not a type: {}",
                    shown(s, true),
                    shown(&type_str, true),
                    shown(&reason, false)
                )],
            )
        }),
        ("Value name", |s| {
            (
                serde_json::json!([{"name": s, "type": "int", "value": "x"}]),
                vec![format!(
                    "symbol {} of type int has a value that does not load: an int value must be a base-10 integer",
                    shown(s, true)
                )],
            )
        }),
        ("NameConflict name and component", |s| {
            let name = format!("{s}.B");
            (
                serde_json::json!([
                    {"name": s, "type": "int", "value": "1"},
                    {"name": name, "type": "int", "value": "1"}
                ]),
                vec![format!(
                    "symbol {} conflicts with an earlier entry: {} is both a symbol and a symbol table",
                    shown(&name, true),
                    shown(s, true)
                )],
            )
        }),
        ("NameConflict component in a long name", |s| {
            let name = format!("{s}.{}", "y".repeat(200));
            (
                serde_json::json!([
                    {"name": s, "type": "int", "value": "1"},
                    {"name": name, "type": "int", "value": "1"}
                ]),
                vec![format!(
                    "symbol {} conflicts with an earlier entry: {} is both a symbol and a symbol table",
                    shown(&name, true),
                    shown(s, true)
                )],
            )
        }),
    ];
    for (path, build) in paths {
        for (kind, text) in &kinds {
            let (json, expected) = build(text);
            let t = SerializedSymbolTable::from_value(json);
            let got = message(&t);
            assert_eq!(got, expected.concat(), "{path}, {kind}");
            assert!(
                !got.contains(['\n', '\r', '\0', '\u{2028}']),
                "{path}, {kind}: {got:?}"
            );
            // At most 128 characters of at most three texts, each escaped
            // to at most 10 bytes, plus at most 40 bytes of count each and
            // the fixed words.
            assert!(
                got.len() <= 3 * (128 * 10 + 40) + 120,
                "{path}, {kind}: {} bytes",
                got.len()
            );
        }
    }

    // The parsed type of a `Value` error: a signature type parses at any
    // width, so its text is cut as well.
    for params in [1usize, 30, 100_000] {
        let type_str = format!("({}) -> int", vec!["int"; params].join(", "));
        let ty = openjd_expr::ExprType::parse(&type_str).unwrap();
        let t = SerializedSymbolTable::from_value(serde_json::json!([
            {"name": "A", "type": type_str, "value": "1"}
        ]));
        let Err(SymbolTableLoadError::Value {
            ty: held, problem, ..
        }) = t.validate()
        else {
            panic!("{params} parameters: not a Value error");
        };
        assert_eq!(held, ty, "the field keeps the type");
        let got = message(&t);
        assert_eq!(
            got,
            format!(
                "symbol 'A' of type {} has a value that does not load: {problem}",
                shown(&ty.to_string(), false)
            ),
            "{params} parameters"
        );
        assert!(got.len() < 400, "{params} parameters: {} bytes", got.len());
    }
}

/// The exact text of messages that show a name, a `type` as written and a
/// conflicting component escaped by `char::escape_debug` and cut to their
/// first 128 characters, and that the error's fields keep the text in full;
/// `every_shown_text_is_escaped_and_cut` covers every piece of shown text.
#[test]
fn messages_escape_and_bound_transport_text() {
    let long = "x".repeat(200);
    let cut = "x".repeat(128);
    let cases: Vec<(serde_json::Value, String)> = vec![
        // A quote, a backslash, a line break, a carriage return, a tab and a
        // right-to-left override are escaped; other characters are kept.
        (
            serde_json::json!([{"name": "A'\\\n\r\t\u{202E}é😀", "type": "int"}]),
            r"symbol 'A\'\\\n\r\t\u{202e}é😀' has no 'value'".to_string(),
        ),
        (
            serde_json::json!([{"name": "A\"B", "value": "1"}]),
            r#"symbol 'A\"B' has no string 'type'"#.to_string(),
        ),
        // 128 characters are shown in full, with no count.
        (
            serde_json::json!([{"name": cut, "type": "int"}]),
            format!("symbol '{cut}' has no 'value'"),
        ),
        (
            serde_json::json!([{"name": long, "type": "int"}]),
            format!("symbol '{cut}' (first 128 of 200 characters) has no 'value'"),
        ),
        (
            serde_json::json!([{"name": long, "type": "int", "value": "x"}]),
            format!(
                "symbol '{cut}' (first 128 of 200 characters) of type int has a value that does not load: an int value must be a base-10 integer"
            ),
        ),
        (
            serde_json::json!([
                {"name": format!("{long}.a"), "type": "int", "value": "1"},
                {"name": format!("{long}.a.b"), "type": "int", "value": "1"}
            ]),
            format!(
                "symbol '{cut}' (first 128 of 204 characters) conflicts with an earlier entry: 'a' is both a symbol and a symbol table"
            ),
        ),
    ];
    for (json, expected) in &cases {
        let t = SerializedSymbolTable::from_value(json.clone());
        assert_agrees_with_to_symtab(&t);
        assert_eq!(&message(&t), expected, "{json}");
    }

    // The type text and the parser's reason are each cut, and the message
    // stays one line, however long and however written the type is.
    for type_str in [
        format!("int\n{}", "y".repeat(100_000)),
        format!("list[{}]", "\u{0}".repeat(100_000)),
    ] {
        let t = SerializedSymbolTable::from_value(serde_json::json!([
            {"name": "A", "type": type_str, "value": "1"}
        ]));
        assert_agrees_with_to_symtab(&t);
        let Err(SymbolTableLoadError::Structure(SerializedSymbolTableError::BadType {
            type_str: held,
            ..
        })) = t.validate()
        else {
            panic!("{type_str:?}: not a BadType");
        };
        assert_eq!(held, type_str, "the field keeps the text in full");
        let text = message(&t);
        let count = type_str.chars().count();
        assert!(
            text.starts_with("symbol 'A' has the type '")
                && text.contains(&format!(
                    "' (first 128 of {count} characters), which is not a type: "
                )),
            "{text}"
        );
        assert!(!text.contains(['\n', '\0']), "{text:?}");
        // At most 128 characters of each of three texts, each escaped to at
        // most 10 bytes (`\u{10ffff}`), plus the fixed words.
        assert!(text.len() < 3 * 128 * 10 + 200, "{} bytes", text.len());
    }
}

#[test]
fn repeated_names_load() {
    let t = table(
        r#"[{"name":"A.B","type":"int","value":"1"},{"name":"A.B","type":"string","value":"x"}]"#,
    );
    assert_agrees_with_to_symtab(&t);
    assert_eq!(t.validate(), Ok(()));
}

#[test]
fn name_conflicts() {
    for (json, name, conflict) in [
        (
            r#"[{"name":"A.B","type":"int","value":"1"},{"name":"A.B.C","type":"int","value":"1"}]"#,
            "A.B.C",
            "B",
        ),
        (
            r#"[{"name":"A.B.C","type":"int","value":"1"},{"name":"A.B","type":"int","value":"1"}]"#,
            "A.B",
            "B",
        ),
        (
            r#"[{"name":"A","type":"int","value":"1"},{"name":"A.B","type":"int","value":"1"}]"#,
            "A.B",
            "A",
        ),
    ] {
        let t = table(json);
        assert_agrees_with_to_symtab(&t);
        assert_eq!(
            t.validate(),
            Err(SymbolTableLoadError::NameConflict {
                name: name.to_string(),
                conflict: conflict.to_string()
            }),
            "{json}"
        );
    }
    assert_eq!(
        message(&table(
            r#"[{"name":"A","type":"int","value":"1"},{"name":"A.B","type":"int","value":"1"}]"#
        )),
        "symbol 'A.B' conflicts with an earlier entry: 'A' is both a symbol and a symbol table"
    );
}

/// The first problem in array order is reported, as `to_symtab` stops on it.
#[test]
fn first_problem_in_array_order() {
    let t = table(
        r#"[{"name":"B","type":"int","value":"1"},{"name":"A","type":"int","value":"x"},{"name":"C"}]"#,
    );
    assert_agrees_with_to_symtab(&t);
    assert!(matches!(
        t.validate(),
        Err(SymbolTableLoadError::Value { name, .. }) if name == "A"
    ));
}

#[test]
fn entry_cap() {
    let at: Vec<_> = (0..MAX_SYMBOL_TABLE_ENTRIES)
        .map(|i| entry(&format!("S.N{i}"), "int", serde_json::json!("1")))
        .collect();
    let mut over = at.clone();
    over.push(entry("S.Last", "int", serde_json::json!("1")));
    let at = SerializedSymbolTable::from_value(serde_json::Value::Array(at));
    assert_eq!(at.validate(), Ok(()));
    let over = SerializedSymbolTable::from_value(serde_json::Value::Array(over));
    assert_eq!(
        over.validate(),
        Err(SymbolTableLoadError::Structure(
            SerializedSymbolTableError::TooManyEntries(MAX_SYMBOL_TABLE_ENTRIES + 1)
        ))
    );
    assert!(over.to_symtab(PathFormat::Posix).is_err());
    assert_eq!(
        over.validate().unwrap_err().to_string(),
        "the symbol table has too many entries (100001); maximum is 100000"
    );
}

// ══════════════════════════════════════════════════════════════
// What openjd-expr writes validates
// ══════════════════════════════════════════════════════════════

/// `from_symtab` writes a symbol table `validate` accepts, for every kind of
/// value but an empty `range_expr` (`""`, which `to_symtab` refuses too: the
/// fuzz crate's known issue `expr-empty-range-transport`).
#[test]
fn written_symbol_tables_validate() {
    let mut st = SymbolTable::new();
    st.set("Param.I", i64::MIN).unwrap();
    st.set(
        "Param.F",
        ExprValue::Float(Float64::with_str(1.5, "1.50".into()).unwrap()),
    )
    .unwrap();
    st.set("Param.G", ExprValue::Float(Float64::new(1e300).unwrap()))
        .unwrap();
    st.set("Param.B", true).unwrap();
    st.set("Param.S", "s \u{1F600}").unwrap();
    st.set("Param.P", ExprValue::new_path("C:\\x", PathFormat::Windows))
        .unwrap();
    st.set("Param.R", ExprValue::RangeExpr("1-9:4".parse().unwrap()))
        .unwrap();
    st.set(
        "Param.L",
        ExprValue::make_list(
            vec![
                ExprValue::make_list(vec![ExprValue::Int(1)], ExprType::INT).unwrap(),
                ExprValue::make_list(vec![], ExprType::INT).unwrap(),
            ],
            ExprType::list(ExprType::INT).unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    st.set(
        "Param.LP",
        ExprValue::make_list(
            vec![ExprValue::new_path("/a", PathFormat::Posix)],
            ExprType::PATH,
        )
        .unwrap(),
    )
    .unwrap();
    st.set("Param.N", ExprValue::Null).unwrap();
    let t = SerializedSymbolTable::from_symtab(&st);
    assert_agrees_with_to_symtab(&t);
    assert_eq!(t.validate(), Ok(()), "{}", t.as_value());
}

/// Every pairing of a type with a value text from a small set, alone and
/// after another entry, agrees with `to_symtab`.
#[test]
fn agrees_with_to_symtab_over_type_and_value_pairs() {
    let types = [
        "int",
        "float",
        "bool",
        "string",
        "path",
        "range_expr",
        "nulltype",
        "any",
        "list[int]",
        "list[float]",
        "list[path]",
        "list[list[string]]",
        "list[list[list[int]]]",
        "int | string",
        "unresolved[int]",
    ];
    let values = [
        serde_json::json!("1"),
        serde_json::json!("-0"),
        serde_json::json!("1.5"),
        serde_json::json!("1e999"),
        serde_json::json!("true"),
        serde_json::json!("null"),
        serde_json::json!("1-3"),
        serde_json::json!(""),
        serde_json::json!(1),
        serde_json::json!(null),
        serde_json::json!([]),
        serde_json::json!(["1"]),
        serde_json::json!([["1"]]),
        serde_json::json!([[["1"]]]),
        serde_json::json!({}),
    ];
    for ty in types {
        for value in &values {
            assert_agrees_with_to_symtab(&one(ty, value.clone()));
            let two = SerializedSymbolTable::from_value(serde_json::json!([
                entry("A", "int", serde_json::json!("1")),
                entry("A.V", ty, value.clone()),
            ]));
            assert_agrees_with_to_symtab(&two);
        }
    }
}

/// Where the decoder's nesting cap sits: the type parser refuses a list type
/// 11 deep, so the deepest value that reaches the decoder is 10 lists deep,
/// one level inside the cap, and the 2-level list rule refuses it.
#[test]
fn nesting_cap_is_beyond_the_deepest_type() {
    let nested = |levels: usize| {
        let mut ty = "int".to_string();
        let mut value = serde_json::json!("1");
        for _ in 0..levels {
            ty = format!("list[{ty}]");
            value = serde_json::json!([value]);
        }
        one(&ty, value)
    };
    let ten = nested(10);
    assert_eq!(problem(&ten), TransportValueProblem::NestedTooDeeply);
    let e = ten.to_symtab(PathFormat::Posix).unwrap_err();
    assert!(
        e.contains("Lists may be nested at most 2 levels deep"),
        "{e}"
    );
    assert!(matches!(
        nested(11).validate(),
        Err(SymbolTableLoadError::Structure(
            SerializedSymbolTableError::BadType { .. }
        ))
    ));
}
