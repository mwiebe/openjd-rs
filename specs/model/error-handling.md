# Error Handling

The `error` module defines the crate's error types and validation error infrastructure.

## Primary Error Type

```rust
#[non_exhaustive]
pub enum ModelError {
    DecodeValidation(String),
    ModelValidation(ValidationErrors),
    FormatStringError {
        message: String,
        input: Option<String>,
        start: Option<usize>,
        end: Option<usize>,
        source: Option<openjd_expr::ExpressionError>,
    },
    Expression(String),
    Compatibility(String),
    UnsupportedSchema(String),
}
```

| Variant | When Used |
|---------|----------|
| `DecodeValidation` | Structural deserialization failure: bad YAML/JSON, missing required fields, wrong types, unsupported extensions |
| `ModelValidation` | Semantic validation failure: template parsed but violates spec rules. Contains structured `ValidationErrors` with per-field paths |
| `FormatStringError` | Format string interpolation error, with optional source position for diagnostics. `source` holds the `ExpressionError` behind the failure, and `Error::source()` returns it, when `create_job` fails to resolve the job name, or a host-requirement amount or attribute name, an amount bound, or an attribute value in a Step's own `hostRequirements`, and when the error converts from a `FormatStringValidationError` that carries one; otherwise it is `None`. `chunks` field resolution failures, and an amount bound whose multi-segment text is not a valid or finite number, are reported as `Expression` with a message-only error instead. With ENV_PARAMS, the same resolution failure in an Environment's `hostRequirements` is a `ModelValidation` error at the Environment's field (see job-creation.md), with no `source` |
| `Expression` | Expression evaluation error (from `openjd-expr`) |
| `Compatibility` | Parameter merge conflicts between templates; a `create_job` context that does not cover the template; with `CONTROL_FLOW`, a caller error in step input binding (`advance_step_binding`, `StepInputs::add_producer`, `attach_step_inputs`), which says nothing about the Step, or in job output evaluation (`evaluate_job_output`), which says nothing about the Job |
| `UnsupportedSchema` | Unknown `specificationVersion` value |

Marked `#[non_exhaustive]` to allow adding variants without breaking downstream code.

### From Conversions

- `openjd_expr::SymbolTableError` → `ModelError::Expression`
- `openjd_expr::FormatStringValidationError` → `ModelError::FormatStringError`

## Validation Error Infrastructure

### PathElement

Represents a location in the template tree for structured error paths:

```rust
pub enum PathElement {
    Field(String),    // Named field: "steps", "script", "actions"
    Index(usize),     // Array index: 0, 1, 2
}
```

### ValidationError

A single validation error with its location:

```rust
pub struct ValidationError {
    pub path: Vec<PathElement>,
    pub message: String,
}
```

### ValidationErrors

Accumulator for collecting multiple validation errors:

```rust
#[derive(Default)]
pub struct ValidationErrors {
    pub errors: Vec<ValidationError>,
    // private: model_name; warnings (boxed, allocated on the first warning)
}

impl ValidationErrors {
    pub fn add(&mut self, path: &[PathElement], msg: impl Into<String>)
    pub fn is_empty(&self) -> bool
    pub fn len(&self) -> usize
    pub fn into_result(self, model_name: &str) -> Result<(), ModelError>
    pub fn format(&self, model_name: &str) -> String
    pub(crate) fn extend_remapped(&mut self, other: ValidationErrors, remap: impl Fn(&[PathElement]) -> Vec<PathElement>)
    pub(crate) fn warn(&mut self, path: &[PathElement], msg: impl Into<String>)
    pub(crate) fn take_warnings(&mut self) -> Vec<SubmissionWarning>
}
```

The collector also carries template validation's warnings (RFC 0011's
null-discard warning; see [validation.md](validation.md#the-null-discard-warning-control_flow-rfc-0011)).
`warn` adds one, unless an equal one (path and message) is already there.
Warnings count toward neither `is_empty` nor `len`, and `into_result` and
`format` ignore them; the validation entry point removes them with
`take_warnings` and returns them for a valid template. `extend_remapped`
re-roots a scratch collection's warnings as it re-roots its errors.

There is no `new()` constructor; use `ValidationErrors::default()` instead.

`into_result` converts the accumulated errors into `Ok(())` if empty, or
`Err(ModelError::ModelValidation(self))` preserving the structured errors in the
enum variant. The `Display` impl on `ValidationErrors` produces the same formatted
output as before.

### Error Path Helpers

```rust
pub fn path_field(base: &[PathElement], field: &str) -> Vec<PathElement>
pub fn path_index(base: &[PathElement], index: usize) -> Vec<PathElement>
```

These build error paths incrementally as validation descends into the template tree.

## Error Formatting

Errors are formatted to match Pydantic's output format for consistency with the Python
implementation:

```
N validation error(s) for ModelName
steps[0] -> script -> actions -> onRun -> command:
	Format string references undefined variable 'Param.Foo'
```

The count line uses singular "error" when N=1 and plural "errors" otherwise, matching
Python Pydantic's behavior.

The path is rendered as `field[index] -> field -> field`, where `PathElement::Index`
attaches to the preceding field (e.g., `steps[0]` rather than `steps -> [0]`). The
message is indented below with a tab character. This format is important because:

1. Users familiar with the Python library see consistent error messages
2. Tooling that parses error output works with both implementations
3. The path format is human-readable and maps directly to the template structure

## Design Decisions

### Error Accumulation (vs Fail-Fast)

The validation pipeline accumulates all errors rather than failing on the first one.
This is a deliberate choice matching the Python library's behavior — users see all
problems at once rather than fixing one error only to discover the next.

The `ValidationErrors` collector makes this pattern ergonomic: each validation check
calls `errors.add(path, message)` and continues. At the end, `errors.into_result()`
converts to the appropriate Result.

### Pydantic-Compatible Paths

Despite not using Pydantic, the error path format matches Pydantic's output. This was
a deliberate choice for cross-implementation consistency. The `PathElement` enum and
formatting logic are simpler than Pydantic's internal representation but produce
identical output for the cases that matter.

### Non-Exhaustive Error Enum

`ModelError` is `#[non_exhaustive]` because new error variants may be needed as the
spec evolves (new extensions, new validation rules). Downstream code must use wildcard
matches, which is the correct default for error handling — most callers just display
the error message rather than matching on specific variants.

### FormatStringError Position Info

The `FormatStringError` variant carries optional `input`, `start`, and `end` fields
for source position information. This enables rich diagnostics that can point to the
exact location in a format string where an error occurred. The fields are optional
because not all format string errors have position information (e.g., type mismatches
discovered during evaluation).

### FormatStringError Source

`FormatStringError` also carries the `ExpressionError` behind the failure in its
`source` field, so a caller can match on the error kind (for example division by
zero) instead of parsing `message`. The field holds the error unboxed, as
`ModelError::Expression` does, so `Error::source()` downcasts directly to
`ExpressionError`. `message` still includes the expression error's text, so the
`Display` output stays the same with or without the field.

## Diagnostic Spans

`ValidationError` carries an optional `detail` field with structured diagnostic
data for programmatic consumers. The `message` field continues to contain the full
CLI-formatted text (including source pointers) for backwards compatibility.

### ErrorDetail

```rust
pub struct ValidationError {
    pub path: Vec<PathElement>,
    pub message: String,                // full formatted text (CLI-compatible)
    pub detail: Option<ErrorDetail>,    // structured diagnostic data
}

pub struct ErrorDetail {
    /// Clean error summary without source pointers.
    pub summary: String,
    /// Individual diagnostic spans within the source text.
    pub spans: Vec<DiagnosticSpan>,
}

pub struct DiagnosticSpan {
    /// The source text containing the error.
    pub source: String,
    /// Byte offset of the error start within source.
    pub start: usize,
    /// Byte offset of the error end within source.
    pub end: usize,
    /// Position of the caret (most relevant character) relative to start.
    pub caret: usize,
    /// Label for this span.
    pub label: String,
}
```

`detail` is `None` when structured diagnostic data is not available for the error.
`DiagnosticSpan` is used for format string errors, expression evaluation errors,
and let binding errors.

### Example

For the expression `X + 'a' if cond else Y * 'b'` where both branches fail:

```rust
ValidationError {
    path: vec![Field("steps"), Index(0), Field("script"), ...],
    message: "Both branches fail in the if/else:\n \
              if-branch: Cannot use '+' operator with int and string\n \
              X + 'a' if cond else Y * 'b'\n \
              ~~^~~~~\n \
              else-branch: ...",
    detail: Some(ErrorDetail {
        summary: "Both branches fail in the if/else",
        spans: vec![
            DiagnosticSpan {
                source: "X + 'a' if cond else Y * 'b'",
                start: 0, end: 7, caret: 2,
                label: "if-branch: Cannot use '+' operator with int and string",
            },
            DiagnosticSpan {
                source: "X + 'a' if cond else Y * 'b'",
                start: 21, end: 28, caret: 23,
                label: "else-branch: Cannot use '*' operator with path and string",
            },
        ],
    }),
}
```

### Construction

The validation pipeline populates `detail` from the structured fields already
present in `ExpressionError` and `FormatStringValidationError`:

```
ExpressionError { kind, expr, col_offset, end_col_offset, caret_offset }
  ↓ validation pipeline
ValidationError {
    message: e.to_string(),              // CLI pointer text
    detail: ErrorDetail::from(&e),       // structured spans from fields
}
```

### Consumer Usage

| Consumer | Uses `message` | Uses `detail` |
|----------|---------------|---------------|
| CLI (`openjd check`) | ✓ | — |
| openjd-for-js / tree viewer | — | `summary` for display, `spans` for inline highlights |
| LSP plugin | — | `spans` mapped to source locations |
| Test assertions | ✓ | — |
