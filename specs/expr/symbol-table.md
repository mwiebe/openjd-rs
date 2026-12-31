# Symbol Table

## Overview

`SymbolTable` provides hierarchical variable bindings for expression evaluation. It
supports dotted key paths (e.g., `Param.Frame`) by nesting `HashMap`s, matching the
Python implementation's design.

Defined in `symbol_table.rs`.

## Structure

```rust
pub struct SymbolTable {
    table: HashMap<String, SymbolTableEntry>,
}

enum SymbolTableEntry {
    Value(ExprValue),
    Table(SymbolTable),
}
```

A dotted path like `Param.Frame` creates a nested structure: the key `"Param"` maps to
a child `SymbolTable` containing `"Frame"` → `ExprValue::Int(42)`.

## Construction

```rust
// Empty
let symtab = SymbolTable::new();

// From pairs — accepts any IntoIterator<Item = (&str, ExprValue)>.
// Vec, arrays, map() chains, and other iterators all work without a collect().
let symtab = SymbolTable::from_pairs(vec![
    ("Param.Frame", ExprValue::Int(42)),
    ("Param.Name", ExprValue::String("shot_01".into())),
]);
let symtab = SymbolTable::from_pairs([("X", ExprValue::Int(1))]);
let symtab = SymbolTable::from_pairs(
    params.iter().map(|(k, v)| (k.as_str(), v.clone())),
);

// Macro for concise construction
let symtab = symtab! {
    "Param.Frame" => 42,
    "Param.Name" => "shot_01",
    "Param.OutputDir" => ExprValue::new_path("/out", PathFormat::Posix),
};
```

The `symtab!` macro accepts `impl Into<ExprValue>`, so bare integers, strings, and bools
are automatically converted.

## Dotted Path Operations

```rust
symtab.set("Param.Frame", ExprValue::Int(42));
// Creates: Param → SymbolTable { Frame → Int(42) }

symtab.get("Param.Frame")        // → Some(&SymbolTableEntry::Value(Int(42)))
symtab.get("Param")              // → Some(&SymbolTableEntry::Table(...))
symtab.get_value("Param.Frame")  // → Some(&ExprValue::Int(42))
symtab.get_value("Param")        // → None  (it's a table, not a value)
symtab.get_string("Param.Name")  // → Some(&str) — also unwraps a Path's string value
symtab.get_table("Param")        // → Some(&SymbolTable)
symtab.contains("Param.Frame")   // → true
symtab.contains("Param")         // → true (table exists)
```

Accessor summary:

| Method | Returns | When to use |
|---|---|---|
| `get(key)` | `Option<&SymbolTableEntry>` | When you need to distinguish value vs. table |
| `get_value(key)` | `Option<&ExprValue>` | When you only want a value (None if table or missing) |
| `get_string(key)` | `Option<&str>` | When you only want a string/path, no type check |
| `get_table(key)` | `Option<&SymbolTable>` | For subtree iteration |
| `all_paths(prefix)` | `Vec<String>` | Collect every leaf path in lexicographic order; `prefix` is prepended to each (use `""` for top-level) |

`all_paths` sorts its output. The backing store is a `HashMap` with
per-instance-random iteration order, so sorting is what makes every
downstream consumer — most importantly serialization — deterministic.

## Path Conflict Detection

Setting a value at a path that conflicts with an existing entry returns an error:

```rust
symtab.set("A.B", ExprValue::Int(1));
symtab.set("A.B.C", ExprValue::Int(2));  // → Err: "A.B" is a value, not a table
symtab.set("A", ExprValue::Int(3));       // → Err: "A" is a table, not a value
```

This prevents ambiguous lookups where a path could be both a value and a table prefix.

## Evaluator Lookup

The evaluator receives an array of symbol table references (`&[&SymbolTable]`) and
searches them in order. This supports stacked scopes — e.g., job parameters in one
table and let-binding variables in another:

```rust
let parsed = ParsedExpression::new("Param.Frame + offset")?;
let result = parsed
    .with_path_format(PathFormat::host())
    .evaluate(&[&job_params, &let_bindings])?;
```

The evaluator's `eval_name` and `eval_attribute` methods walk the symbol tables for
simple names and dotted paths respectively. For dotted attribute access like `Param.Frame`,
the evaluator first tries the full dotted path as a variable lookup, then progressively
shorter prefixes with property access on the remainder.

## Unresolved Type Entries

When an `ExprType` is set as a value, it's automatically wrapped in
`ExprValue::unresolved()`:

```rust
symtab.set("Param.Frame", ExprValue::unresolved(ExprType::INT));
// Equivalent to the Python: SymbolTable({"Param.Frame": ExprType.INT})
```

This is used during template validation to build type-only symbol tables from parameter
definitions.

## SerializedSymbolTable

`SerializedSymbolTable` is the cross-process serialization boundary between template
scope and session scope. It wraps a `serde_json::Value` and provides conversion to
a live `SymbolTable` with path format awareness.

Defined in `symbol_table.rs`.

```rust
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SerializedSymbolTable(serde_json::Value);
```

Equality and hashing are structural over the wrapped JSON value. This is
well-defined because of the canonical (lexicographically sorted) wire
format below. Note that float entries carry their preserved original
literal, so tables built from `1.0` vs `1.00` compare unequal at this
transport level even though the corresponding `ExprValue`s compare equal.

### Wire Format

A `SymbolTable` serializes as a JSON array of entries:

```json
[
  { "name": "Param.Frame", "type": "int", "value": "42" },
  { "name": "Param.Name", "type": "string", "value": "shot_01" },
  { "name": "Param.OutputDir", "type": "path", "value": "/out" }
]
```

Each entry has `name` (dotted path), `type` (`ExprType` display string), and `value`
(string representation).

Entries are emitted in **lexicographic order of `name`**. This is a canonical-form
guarantee: serializing the same logical table always produces the same bytes,
regardless of insertion order or `HashMap` iteration order. Consumers may rely on
this for content-addressing, caching, and byte-level equality comparison of
serialized tables.

Entries whose value is `Unresolved` are **skipped** during
serialization: the serialized form carries only concrete values that survive a
process boundary. If a caller needs type information to propagate, it must
re-materialize the unresolved symtab on the receiving side from parameter
definitions — the transport format is intentionally value-only.

### Deserialization with Path Format

```rust
let serialized: SerializedSymbolTable = serde_json::from_str(json)?;
let symtab = serialized.to_symtab(PathFormat::Posix)?;
```

`to_symtab(path_format)` converts the serialized form back to a live `SymbolTable`.
The `path_format` parameter determines how `PATH`-typed values are constructed —
template scope stores paths in Posix format, while session scope may need host-native
format. This is the key architectural role: it bridges the serialization boundary
between processes that may run on different operating systems.

### Checking That a Symbol Table Loads

`validate()` checks that `to_symtab` loads a symbol table, without building it,
for a process that stores a symbol table and does not load it itself, such as
a service that stores a created job's symbol tables for workers. It applies
`to_symtab`'s rules in `to_symtab`'s order, entry by entry in array order, so
the first problem it reports is in the entry `to_symtab` fails on:

1. `entries()` reads the entry: the transport value is an array within the
   [cap](#defensive-caps), and the entry has a string `name`, a string `type`
   that parses, and a `value`;
2. the value decodes to the type (`SerializedSymbolTableEntry::decode`);
3. `SymbolTable::set` accepts the name beside the earlier names
   ([Path Conflict Detection](#path-conflict-detection)). A repeated name is
   accepted, as `to_symtab` keeps the last value.

No value's decoding depends on the path format (a `path` value is any
string), so a symbol table `validate` accepts loads in every format, and one it
refuses loads in none. It decodes each value and drops it, and keeps only the
names, in a `SymbolTable` of `null` placeholders, so that rule 3 is
`SymbolTable::set`'s own.

The error, `SymbolTableLoadError`, names the entry (its index when it has no
`name`) and the problem, and neither it nor its message quotes a value: a
`Value` error carries a `TransportValueProblem`, such as `IntOutOfRange` or
`FloatNotFinite`, rather than the decoder's message, which does. The message
is one line of bounded length: it shows the text it takes from the transport
value (an entry's name, its `type` as written, why that does not parse, its
parsed type, and a conflicting path component) escaped by `char::escape_debug` and cut to the
first 128 characters of each, with `(first 128 of N characters)` after a cut
one. The error's fields keep the text in full. A name is template text, such
as a Job Parameter's name, so a caller whose logs must not hold template
text logs the variant rather than the message. The tests in
`tests/integration/test_symbol_table_validate.rs` compare `validate` with
`to_symtab` over each type and value kind.

`validate` does not normalize. The transport form of a number is the text
`to_json_transport` writes, which `to_symtab` reads back, so a value such as
the `int` text `" 1_000 "`, which `to_json_transport` never writes, is refused
rather than rewritten. Every symbol table job creation writes for the model
crate's `tests/fixtures/env_params` templates, the CLI's `tests/templates`
and `tests/templates/env_params`, and, when `OPENJD_CONFORMANCE_TESTS` names them, the specification's
conformance cases validates and is in canonical form
(`crates/openjd-model/tests/integration/test_written_symbol_tables_validate.rs`).
One value `to_json_transport` writes does not read back: an empty `range_expr`
is written as `""`, which `to_symtab` refuses and so does `validate` (the fuzz
crate's known issue `expr-empty-range-transport`).

An Environment's symbol table also carries `Env.Param.*` and `Env.RawParam.*`
entries, which a Session reads by further rules of its own
([session.md](../sessions/session.md#enter-with-environment-parameter-values-env_params)).
`validate` checks only `to_symtab`'s.

### Defensive Caps

Both transport-deserialization paths —
[`SerializedSymbolTable::entries`](../../crates/openjd-expr/src/symbol_table.rs),
which `to_symtab` reads entries with, and the `serde::Deserialize` impl on
`SymbolTable` — enforce a hard cap on the number of entries in the incoming
JSON array, before any entry is read:

| Constant | Value | Check |
|---|---|---|
| [`MAX_SYMBOL_TABLE_ENTRIES`](../../crates/openjd-expr/src/symbol_table.rs) | 100,000 | Entry count in transport JSON array |

Real symbol tables carry a handful of job parameters plus a handful of
session variables — well under 1,000 entries in aggregate. A 100,000-entry
cap is two orders of magnitude above any realistic use and rejects
transport blobs whose sole purpose is to inflate worker memory before
evaluation begins.

The cap applies only to transport deserialization. Direct in-process
`SymbolTable::set` and `set_table` calls are trusted (host code), so
callers that legitimately need larger in-memory tables (e.g., a test
builder) are not affected.

`SerializedSymbolTable::entries` is also the reader openjd-sessions uses to
bind `Env.Param.*` values.

Exceeding the cap produces a `Deserialize` error for `SymbolTable`, or
`SerializedSymbolTableError::TooManyEntries` from `entries` (which `to_symtab` reports as
its `String` error, and `validate` as `SymbolTableLoadError::Structure`); both name the
violated limit.

### JSON Transport for Values

Individual `ExprValue` instances also support JSON transport via `to_json_transport()`
and `from_json_transport()`:

```json
{ "type": "int", "value": "42" }
{ "type": "string", "value": "hello" }
{ "type": "list[int]", "value": ["1", "2", "3"] }
{ "type": "path", "value": "/tmp/out" }
```

This uses the same `{"type", "value"}` encoding as the symbol table entries (minus the
`"name"` field). Both share the underlying `transport_value()` / `from_transport_value()`
methods, so the serialization format is always consistent. See the "Shared Format with
SerializedSymbolTable" subsection in values.md for details.

## Divergence from Python

The Python `SymbolTable` accepts raw Python values and `ExprType` objects in its
constructor, auto-converting them. The Rust version requires `ExprValue` (or types
convertible via `Into<ExprValue>`), making the conversion explicit. The `symtab!` macro
provides equivalent ergonomics.
