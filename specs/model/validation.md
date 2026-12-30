# Validation Pipeline

The `template::validate_v2023_09` module implements a multi-pass validation pipeline that
runs after serde deserialization. It validates semantic constraints that serde can't express.
The module lives inside `template/` because validation is a template concern, and is
version-scoped to `v2023_09` because validation rules are specific to a spec revision.

## Entry Points

```rust
pub(crate) fn validate_job_template(
    jt: &JobTemplate,
    ctx: &ValidationContext,
) -> Result<Vec<SubmissionWarning>, ModelError>

pub(crate) fn validate_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
) -> Result<(), ModelError>
```

Both functions are crate-private — external callers use `decode_job_template`,
`decode_job_template_with_warnings`, and `decode_environment_template`, which call these
internally.

Both functions compute `EffectiveLimits` and `EffectiveRules` from the context, run all
applicable passes, and return accumulated errors as `ModelError::ModelValidation`. A valid
Job Template also returns its warnings, in the order the passes found them: today only the
[null-discard warning](#the-null-discard-warning-control_flow-rfc-0011) of pass 8. A
warning never makes a template invalid, and an invalid template returns only its errors.
The passes add warnings to the same `ValidationErrors` collector as errors
(`ValidationErrors::warn`, which drops an exact repeat), so the scratch collections that
re-root desugared SimpleAction paths (`extend_remapped`) re-root warnings too.
`decode_job_template_with_warnings` returns them; `decode_job_template` drops them.

## Pass Architecture

The validation pipeline is passes 5–12 of the overall decode pipeline (passes 1–4 are in
the `parse` module — see [parsing.md](parsing.md)). Passes run sequentially. Each pass
receives the template and the computed limits/rules, and appends errors (and, in pass 8,
warnings) to a shared `ValidationErrors` collector. All passes run regardless of earlier
errors (no short-circuiting), so users see all problems at once. The one exception comes
first: once it has decoded (passes 1–4), a document that lists `ENV_PARAMS` without `EXPR`
gets only that error (Template Schemas §1.1 item 3, §1.2 item 3), with `WRAP_ACTIONS`' own
prerequisite error when it lists that too, and no pass runs, since every `ENV_PARAMS` rule
assumes `EXPR`. A decode error, such as an unknown `activation` value, is reported instead,
as for any other document.

| Pass | File | Purpose |
|------|------|---------|
| 5 | `limits.rs` | Enforce numeric limits (name lengths, counts), and every rule of an Environment's name; FEATURE_BUNDLE_1 raises many limits |
| 6 | `structure.rs` | Structural validation (uniqueness, required fields, dependencies) |
| 7 | `feature_bundle_1.rs` | Gate FEATURE_BUNDLE_1 features (simple actions, endOfLine) |
| 8 | `format_strings/` | Validate format string variable references; adapts scopes and expression complexity based on EXPR; with CONTROL_FLOW, seeds and checks the `Steps.*` and `Loop.*` scopes, checks `enableIf`, `while`, and `until` as expression fields of type `bool`, checks a loop's own expressions (RFC 0013), and emits RFC 0011's null-discard warning |
| 9 | `task_chunking.rs` | Gate TASK_CHUNKING features (ChunkInt parameters) |
| 10 | `wrap_actions.rs` | Gate WRAP_ACTIONS features (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit) and enforce the single-wrap-layer-per-session rule (RFC 0008) |
| 11 | `env_params.rs` | Gate ENV_PARAMS features (RFC 0010) and check their structure: see [Pass 11](#pass-11-env_params-gating) |
| 12 | `control_flow.rs` | Gate CONTROL_FLOW features (Step `enableIf`, `outputVariables`, `jobOutputDefinitions`, loops), require `ENV_PARAMS` and `EXPR` with it, and enforce their structural rules (RFC 0011, RFC 0012, RFC 0013) |

### Environment template pipeline

`validate_environment_template` runs the same passes with job-template-only checks
omitted (there are no steps, so passes 9's ChunkInt checks and pass 6's step/dependency
checks have nothing to walk). The checks run in this order, so errors are listed in it:

- **Parameter definitions** — `parameterDefinitions` through `validate_parameter_definitions`
  (see [Shared Helpers](#utility-functions)) with its own cap,
  `max_env_template_param_count`. With `ENV_PARAMS`, each parameter definition is also
  checked by the rules a Job Template's are, since an Environment Template's
  `parameterDefinitions` are `<JobParameterDefinition>`s (Template Schemas §1.2 item 4, §2):
  pass 6's per-definition checks (`validate_job_parameter_definition`: the name length, the
  allowed types, `validate_definition`, and the PATH and LIST[PATH] default check), with the
  same messages and paths. Without `ENV_PARAMS` only the count, the uniqueness, the name
  length (`validate_parameter_name_length`, as for a Job Template) and the default's type are
  checked, so, for example, `minLength` greater than `maxLength`, a `default` that breaks its
  own constraints, or a RANGE_EXPR parameter in a document without `EXPR` passes there.
- **Pass 5** — `enforce_environment_template_limits`: the Environment's name
  (`validate_environment_name`), then its embedded file names and filenames, at
  `environment`, as for a Job or Step Environment.
- **Structure** — `validate_single_environment` for the env body, as for a Job or Step
  Environment: it reports an environment with neither `script` nor `variables` once, and
  with ENV_PARAMS checks its `hostRequirements`.
- **Pass 7** — `validate_feature_bundle_1_environment_template`: `endOfLine` on the
  environment's embedded files requires FEATURE_BUNDLE_1.
- **Pass 8** — `validate_format_strings_environment_template`: the environment body
  (`variables`, action `command`/`args`, embedded files — all `@fmtstring[host]`) is
  validated in **session scope** exactly like an environment inside a job template.
  `Param.*`/`RawParam.*` come from the template's own `parameterDefinitions`;
  `Session.*` and `Env.File.*` are available; with EXPR, `Job.Name` is also in scope
  (the environment runs inside some job's session at runtime) but `Step.Name` is NOT
  (an environment template is not attached to a step). Action `timeout` and
  `notifyPeriodInSeconds` are plain `@fmtstring` (job-creation stage) and validate in
  **template scope** instead — no `Session.*`/`Env.File.*`. `let` bindings require
  EXPR; with EXPR they are validated and type-checked into the symbol table. Complex
  expressions (anything beyond a bare `{{Name.Path}}` reference) require EXPR in
  every format string (see [Format String Grammar Without
  EXPR](#format-string-grammar-without-expr)). Embedded-file
  `filename` is a plain string (not `@fmtstring`) — brace syntax in it is
  literal text and no format-string validation applies.
- With ENV_PARAMS, pass 6's host requirement checks and pass 8's checks of the
  environment's own ENV_PARAMS fields (see
  [Environment parameter scopes](#environment-parameter-scopes-env_params)) apply as for a
  `jobEnvironments` entry.
- **Pass 10** — WRAP_ACTIONS gating (see below).
- **Pass 11** — ENV_PARAMS gating and the structure of the environment's ENV_PARAMS fields
  (see below). With ENV_PARAMS, its `hostRequirements` gets pass 6's host-requirement checks.
- **Pass 12** — `CONTROL_FLOW` applies to Job Templates only: listing it in an
  Environment Template is an error whatever the extensions. An Environment Template's
  `enableIf` is RFC 0010's, gated by `ENV_PARAMS` in pass 11.

## Pass 5: Limits Enforcement

Walks the template tree checking every name length, list count, and string length against
`EffectiveLimits`, with no extension branching. A Job Template's `parameterDefinitions`
count and name lengths are checked with their other rules in pass 6.

Checks include:
- Job name length vs `max_job_name_len`
- Step name lengths vs `max_step_name_len`, for every top-level Step, loop, and body Step
  (RFC 0013)
- Each Environment's name, through `validate_environment_name`: non-empty, at most
  `max_env_name_len` characters, no control characters
- Embedded file name/filename lengths
- Task parameter name lengths

An Environment's name is checked only here, for Job, Step and Environment Template
Environments alike, and before its embedded files, so its errors come first, as in the
Python reference. So an over-long name gets one error, which
`env_name_too_long_is_reported_once` in `test_error_messages.rs` pins.

## Pass 6: Structural Validation

The largest pass. Validates template structure using `EffectiveRules`. Key checks:

**Template level:**
- At least one step required (a loop counts)
- Caller limit `max_step_count` on the number of Steps, counting every top-level Step, loop,
  and body Step once (RFC 0013 §Limits item 3; the plan's A18): `steps: exceeds caller
  limit of N steps (M steps).`
- Job name non-empty, no control characters
- Extensions list non-empty if present (enforced early in pass 4)

**Parameter definitions** (through `validate_parameter_definitions`):
- Non-empty if present, at most `max_param_count` (`check_list_length`, which also checks
  `jobOutputDefinitions` against the same limit; see [Pass 12](#pass-12-control_flow-gating-and-structure))
- No duplicate names (case-sensitive)
- Per definition, `validate_job_parameter_definition`, which an Environment Template with
  `ENV_PARAMS` shares (see [Environment template pipeline](#environment-template-pipeline)):
  - Name length vs `max_identifier_len` (`validate_parameter_name_length`)
  - Parameter type in `rules.allowed_job_param_types`
  - Type-specific validation via `validate_definition(limits)`, and in a document that lists
    `ENV_PARAMS` the canonical-form length check of a RANGE_EXPR `default` (§2.10; see
    [parameters.md](parameters.md#constraint-checking-vs-definition-validation))
  - In a document that lists `ENV_PARAMS`, a PATH `default` and each element of a LIST[PATH]
    `default` follow the default rules of §2.2 with both POSIX and Windows paths (§2.2,
    §2.12): `path_default_errors_in_both_path_formats` runs job creation's `PathResolver::resolve`
    with stand-in template directories, walk-up not permitted and URIs exempt, and reports one
    error per bad element (see [parameters.md](parameters.md#path-parameter-handling) item 5).
    Without `ENV_PARAMS`, template validation does not check them.

**Environment uniqueness:**
- Names unique within `jobEnvironments`
- Names unique within each step's `stepEnvironments`
- A `stepEnvironments` name must not match any `jobEnvironments` name
- Different steps may reuse a `stepEnvironments` name (only one step's environments are active in a session at a time)

**Step validation** runs on every entry in template order, and on each loop's body Steps
right after the loop, so a body Step gets every check below at its own path
(`steps[i] -> loop -> steps[j]`):
- No duplicate step names among all top-level Steps, loops, and body Steps (RFC 0013 §Job
  Template constraint 1): `name: duplicate step name: 'X'`, at the later one
- Step and loop name non-empty, no control characters, no format string; a loop's
  `description` as a Step's
- Must have `script` or exactly one simple action field (mutually exclusive)
- Dependencies: each entry has exactly one of `dependsOn`, `step` and `environment`, and
  `required`, `enableIf` and `parameters` only with `environment` (Template Schemas §3.2
  constraint 1). Without ENV_PARAMS an entry with none of the keys is reported as "must
  have 'dependsOn'.", an entry with two names only those two, and a `required`, `enableIf`
  or `parameters` key adds "which requires the ENV_PARAMS extension."; pass 11 rejects the
  `step` and `environment` forms themselves. The Step rules (no self-dependency, target
  must exist, no duplicates) apply to `dependsOn` and `step` entries alike (§3.2 item 2),
  through `StepDependency::step()`, so a `step` and a `dependsOn` entry naming one Step are
  duplicates, and only those entries are edges for cycle detection, in the top-level graph
  and in each loop body's. An `environment:` entry is not a Step dependency (§3.2 item 3).
  With loops (RFC 0013 §Job Template constraint 2, §`<LoopDefinition>` item 5.3), a
  top-level Step or loop may depend only on top-level entries, and a body Step only on Steps
  of its own body:

  | Case | Message (at `... -> dependencies[k]`) |
  |---|---|
  | A top-level Step or loop names a body Step | `dependency 'W' is a body Step of loop 'L'; a top-level Step or loop may depend only on top-level Steps and loops. Depend on loop 'L' and read its outputs instead.` |
  | A body Step names a top-level Step | `dependency 'S' is not a Step of loop 'L's body; a body Step may depend only on Steps of the same body. Add 'dependsOn: S' to loop 'L' instead: every body Step reads the Steps its loop depends on.` |
  | A body Step names its own loop | `a body Step cannot depend on its own loop 'L'.` |
  | A body Step names another loop's body Step | `dependency 'W' is a body Step of loop 'M'; a body Step may depend only on Steps of the same body.` |
- A loop's body is not empty: `steps[i] -> loop -> steps: must contain at least one
  element.` (A body entry with a `loop` key fails to parse; see
  [template-types.md](template-types.md) § StepLoop and LoopDefinition.)
- Caller limit `CallerLimits::max_step_environment_entries` (opt-in, §3 item 4): the number of
  entries with an `environment` key in one Step's `dependencies`, counted as written, so a
  disabled entry and a `required: false` entry that names no Environment count. The error is
  at `steps[i] -> dependencies`: "exceeds caller limit of N 'environment' entries (M
  entries).". Only this pass checks it, so a caller sets it in the limits passed to decoding;
  job creation does not, even when its context sets it. Entries are counted with or without
  ENV_PARAMS. The limit accepts any value, including one below the 50 entries that §3 item 4
  requires an implementation to accept.
- Host requirements: a Step's, and with ENV_PARAMS a `jobEnvironments` entry's or an Environment
  Template's (§4 item 5), each checked on its own (§3.3.3): amounts/attributes validation,
  capability name patterns, reserved scope checks (reserved scopes: `worker`, `job`, `step`, `task`),
  standard capability value validation. Expression-free amount `min`/`max` values must
  parse as finite numbers; validation of values containing expressions is deferred until
  job creation.

  A capability `name` is `@fmtstring` (§3.3.1 / §3.3.2), and its §3.3.1.1 / §3.3.2.1
  constraints — at most 100 characters, the capability name pattern, and the reserved
  scopes — apply to the resolved name. `helpers::check_capability_name` applies them in
  three places, so the wording matches: here for a literal name, in pass 8 for a name
  that is fully static (see the resolved-value table below), and at job creation for
  the resolved name. Uniqueness within `amounts` and within `attributes` is checked
  here between literal names, in pass 8 for any pair that includes a fully static name,
  and at job creation between the resolved names. Pass 8 does not report a literal name
  again that structure already reported, so each entry gets at most one error. The standard-capability value checks
  and the single-valued rule below key off the name, so they run for a literal name
  here, for a fully static name in pass 8, and for every other name at job creation.

  Two deferrals behave differently, so they are worth stating separately. An
  `attributes[].anyOf` / `.allOf` element that is a format string skips the
  `<AttributeCapabilityValue>` pattern, length and standard-value checks here, and job
  creation resumes all three (see [job-creation.md](job-creation.md)). The single-valued
  standard-attribute rule (`attr.worker.os.family` / `attr.worker.cpu.arch` `allOf` may
  have at most one element, Template Schemas §3.3.2.1) fires at decode when the list has **more than one element
  that certainly contributes exactly one resolved element**: literals, and multi-segment
  format strings, which always concatenate to a single string (Expression Language
  §1.3.2). Only a whole-field single-expression element can null-skip or list-flatten,
  making its resolved count unknowable here. Two or more certain elements violate the
  rule under every possible resolution; lists with at most one defer the count to job
  creation, which re-checks after resolution. An
  amount `min`/`max`
  that is a format string skips the non-negative, positive and `min <= max` bound checks
  here, and job creation re-applies all three on the resolved value
  (`check_resolved_amount_bounds`). With ENV_PARAMS, pass 8 makes the count rules and the
  `min <= max` check earlier where what they need is known, a bound's value or an item's
  count, which an item of type `string` has whatever its value (see "Host requirement
  checks over values known in pass 8" below). The same holds for `chunks.defaultTaskCount` and
  `chunks.targetRuntimeSeconds`: decode reads `as_i64()`, which is `None` for a format
  string, and job creation rejects a resolved value below the §3.4.1.5 minimum rather than
  clamping it.

  Only the first failing group is reported on the job-creation path, for both attributes and
  amounts, because the caller collects through `?`. Decode accumulates every violation.

  **Empty and discarded requirements (ENV_PARAMS).** In a document that lists ENV_PARAMS,
  §3.3 constraint 1 does not apply, so `hostRequirements: {}` and empty `amounts` and
  `attributes` lists are valid. An amount with neither `min` nor `max` ("must have at least
  one of min or max.") and a literal `anyOf: []` or `allOf: []` ("must not be empty.") stay
  errors. Since job creation discards a requirement that resolves to nothing and applies
  constraints 3 and 4 to the requirements left (§3.3), the duplicate-name check here skips a requirement that may be discarded, judged from its text: an amount whose every
  bound is a format string with expressions, or an attribute whose every field is written as
  one expression. Pass 8 also compares such a requirement when one of those fields is
  certainly present: fully static and not `null`, or of a static type, after coercion to the
  field's target type, with no `nulltype` member (`{{Param.F}}` for a FLOAT `F`). Job creation
  compares the rest after discarding. So a duplicate is reported early exactly when it holds
  whatever the unknown values are (§7.6 rule 6). Without ENV_PARAMS nothing is discarded, and
  every literal duplicate is reported.

  **`anyOf` / `allOf` as one expression (ENV_PARAMS, §3.3.2).** A string in place of the list
  (`AttributeValues::Expression`) is rejected without ENV_PARAMS ("must be a list of values,
  not a string. ..."), and with it unless it is exactly one `{{ }}` expression with no other
  text ("... A list has no string form, so the expression cannot be joined with other
  text ..."). Pass 8 checks the expression (see the resolved-value table). The list-form
  checks above apply only to the list form.
- Parameter space: ≤16 task parameters, no duplicate names, type allowed,
  range validation per type, combination expression validation
- Script actions: command non-empty (no length limit, §5.1), no control
  characters, `Task.File.*` references must match embedded file names
- Embedded files: no duplicate names, type must be `TEXT`, valid identifier names,
  data required; `filename` must be a single safe path component — non-empty, no
  path separators (`/` or `\`), no null characters, and not `.` or `..`
- SimpleAction fields (`bash`/`python`/`cmd`/`powershell`/`node`, §8; only
  when FEATURE_BUNDLE_1 is enabled — otherwise pass 7 rejects the field):
  the field is desugared (`SimpleActionKind::desugar`) and the resulting
  `StepScript` runs through the *same* script-action and embedded-file
  checks above, so the sugar and its expansion can never disagree on
  what is valid. Plus one check the desugared form cannot express: an
  authored `args: []` is rejected (the desugared list always holds the
  generated file reference). See
  [Reporting on desugared forms](#reporting-on-desugared-forms) for how
  the paths are reported.

**Cycle detection:**
- Kahn's algorithm on the name-keyed dependency graph of the top-level entries (Steps and
  loops), reported at the root (`step dependencies contain a cycle.`), and on each loop
  body's graph, reported at `steps[i] -> loop -> steps` (`the loop body's step
  dependencies contain a cycle.`)

**Combination expression validation:**
- Character allowlist, balanced parentheses, tokenization
- All referenced parameters must exist and appear exactly once
- All defined parameters must appear in the expression

## Pass 7: FEATURE_BUNDLE_1 Gating

Validates or rejects features gated behind `FEATURE_BUNDLE_1`:

- **SimpleAction fields** (bash, python, cmd, powershell, node): Rejected without extension;
  mutually exclusive with `script` when enabled. This pass only gates the
  field's presence — its contents are validated by passes 6 and 8 on the
  desugared form (see Pass 8 § Step Scripts and SimpleActions).
- **`endOfLine` on embedded files**: Rejected without extension; must be `LF`, `CRLF`, or
  `AUTO` when enabled

## Pass 8: Format String Validation

The most complex pass. Validates that all format string references resolve to defined
variables by building scope-appropriate symbol tables.

### Format String Grammar Without EXPR

Without EXPR, each interpolation is a `<ValueReference>`, a bare dotted name such as
`{{ Param.Name }}` (Template Schemas §7.3). `validate_fs_with`, which checks every format
string field in every scope except a whole-field STRING, PATH or FLOAT `range` (see below),
reports an interpolation that is more than a bare dotted name
(`FormatString::has_complex_expressions`): an operator, a call or method call, a
subscript, a literal, a name in parentheses, or a name with a comment or line continuation
in it. White space that the expression parser
accepts between the tokens of a name is allowed, as in the reference implementation. This
applies to the template-scope fields (`name`, the `parameterSpace` range elements, the INT
and CHUNK[INT] range string, the `chunks` counts, `hostRequirements`, action `timeout`,
`notifyPeriodInSeconds` and cancelation `mode`) as to the host-resolved ones (`variables`,
action `command` and `args`, embedded-file `data`, and the SimpleAction fields through
their desugared script). The message is `complex expressions require the EXPR extension.`
at the field's path; for `notifyPeriodInSeconds` and `mode`, at the `cancelation` path,
where their other errors are reported too. The
format string is still evaluated against its scope, so an undefined name in the same
interpolation is also reported. The reference implementation also rejects these templates,
with its own messages: mostly a parse error (`Failed to parse interpolation expression ...
Unexpected ...`), and an undefined variable for `{{ True }}` or `{{ None }}`. Its result for
these two depends on the extensions the caller supports, not on the ones the template
declares: with EXPR supported but not declared, it accepts them. This implementation
reports both as a complex expression whatever the caller supports.

A STRING, PATH or FLOAT `range` written as one format string, instead of a list, is the
`<ListExpressionString>` form of Expression Language §1.3.12, so without EXPR it is
reported at the `range` path as `A range expression (format string) requires the EXPR
extension.`, the reference implementation's message. That is the only error reported for
the range: its format string is not evaluated, so an undefined name in it is not reported,
while the reference implementation reports one too. With EXPR, pass 8 reports such a name
(see [Whole-field Range Expressions](#whole-field-range-expressions)). An INT or CHUNK[INT] `range` string
is an `<IntRangeExpr>` (Template Schemas §3.4.1.1.1), which needs no extension.

### Whole-field Range Expressions

Pass 8 does not type-check a whole-field expression `range` of a `STRING`, `PATH`, or
`FLOAT` Task parameter (the `<ListExpressionString>` form, Expression Language §1.3.12):
job creation evaluates it and reports its errors, with or without `CONTROL_FLOW`.
`check_whole_field_range` reports only the errors that do not depend on the values job
creation gives it:

1. With `CONTROL_FLOW`, each `Steps.*` reference the range may not read, from the
   reference scan, so the `Steps.*` scope rules hold there. Nothing else is then
   reported for the range.
2. Otherwise, with `CONTROL_FLOW`, the null-discard warning (see below).
3. With EXPR, an evaluation in the Step's template-scope table that fails on a name that
   resolves nowhere (`names_resolve_nowhere`): an undefined symbol, an unknown function,
   or a member no type has. An undefined symbol includes a `PATH` or `LIST[PATH]` Job Parameter's
   `Param.<name>`, which no template-scope field may read (Template Schemas §7.3.1), so
   `range: "{{[Param.P]}}"` fails `openjd check`. The message is job creation's
   (`job::create_job::range_expression_error`), `String range expression: <error>` or
   `Float range expression: <error>` followed by the expression and a caret, at the
   range's path. A loop's `parameterSpace` and a loop body Step's are checked the same
   way.

As in every other field, a name in a part of the expression that a run may skip, such as
an arm of a conditional whose condition is unresolved, is reported too. Every other
evaluation error is left to job creation: a type error (a
`range: "{{[1] + RawParam.P}}"` passes `openjd check`), an exceeded budget, and a type
deeper than `MAX_TYPE_DEPTH`. The reference implementation also
reports an undefined name here, with its own message (`Variable Param.P does not exist at
this location.`).

### Symbol Table Construction

Pass 8 checks, in order, the Job Template's `name`, the `let` bindings and `hostRequirements`
of each Step that has `hostRequirements`, each `jobEnvironments` entry, each Step's other fields, and,
with EXPR, the comprehension-variable rules of every Environment's script. It builds these
symbol tables, all from the document's own `parameterDefinitions`. `Param.<name>` has the
parameter type's expression type, and `RawParam.<name>` the same except `string` for PATH and
`list[string]` for LIST[PATH]. A Job Parameter name defined twice is set by each definition in
turn, so the last one that the scope includes gives its type: in the template scope, which has
no PATH `Param.*`, a PATH definition adds no `Param.<name>`.

1. **Template scope** — `RawParam.*` and the non-PATH `Param.*`. The Job Template's `name`.
2. **Job scope** — the template scope and, with EXPR, `Job.Name` (and `Job.EnvNames`, below).
   The action timing fields of a `jobEnvironments` entry or an Environment Template.
3. **Step template scope** — the job scope and, with EXPR, `Step.Name` and the Step's `let`
   bindings, whose errors are reported once (see [Let Binding Validation](#let-binding-validation)).
   The Step's `hostRequirements`, `parameterSpace` and action timing fields, the ENV_PARAMS
   fields of its `environment:` entries, and its Step Environments' timing fields and
   `enableIf`.
4. **Session scope** — every `Param.*` and `RawParam.*`, `Session.*`, with EXPR `Job.Name` (and
   with ENV_PARAMS `Job.EnvNames`), the environment's `Env.File.*` and its own `Env.Param.*` /
   `Env.RawParam.*` (see [Environment parameter scopes](#environment-parameter-scopes-env_params)),
   and in a Step Environment, with EXPR, `Step.Name` and the Step's `let` values from its Step
   template scope (its script's and SimpleActions' `let` bindings, and a Step `let` with no
   expression, are not in it); then the environment script's `let` bindings. An environment's
   script body, for environments inside a Job Template and for Environment Templates (which
   never get `Step.Name`).
5. **Task scope** — every `Param.*` and `RawParam.*`, `Session.*`, with EXPR `Job.Name` (and
   with ENV_PARAMS `Job.EnvNames`) and `Step.Name`, `Task.Param.*`, `Task.RawParam.*`,
   `Task.File.*` and, with EXPR, the Step's `let` values; then the script's `let` bindings. A
   step script. `Env.File.*` is not in it. A task parameter's two symbols are typed by
   `TaskParameterType::expr_type` and `raw_expr_type` (`string` for PATH's `Task.RawParam.*`),
   which job creation also uses, and the session binds values of those types.

The Step's `let` values are copied into the session and task scopes after the scope's other
symbols, so a binding with a name the naming rule rejects can replace a symbol (a dotted name)
or be dropped (`Session`).

A name that fails its naming rule never makes the scope builders panic.
`Task.File.<name>` and `Env.File.<name>` are bound for every embedded file.
Names that pass `helpers::is_embedded_file_name` (the check pass 6 reports
with) are bound first, and a later binding that conflicts with an earlier one
is dropped. So with files `x` and `x.y`, in either order, `x`
is bound, and a lone `x.y` is bound too, so a reference to it draws no
"Undefined variable" error. A reference to a dropped name (`x.y` beside `x`)
is reported at the reference. A `let` binding is dropped when its name
conflicts with an entry already in the symtab: a scope root (`Session`), a
dotted name under a value (`Session.WorkingDirectory.x`), or an earlier
binding (`a` after `a.b`); each such conflict involves a name the
`<UserIdentifier>` rule reports. The RFC 0008 wrap hook scopes
(`WrappedAction.*`, `WrappedEnv.Name`, `WrappedStep.Name`) are added after the
bindings and merged over them, so in a hook they replace a binding named
`WrappedAction`, `WrappedEnv` or `WrappedStep`, and the hook's references to
the scope resolve.

Scope selection follows the spec's `@fmtstring` stage annotations, not the
container: `timeout` and `notifyPeriodInSeconds` are plain `@fmtstring`
(resolved at job creation, before any session exists), so they validate in
the job scope or the Step template scope — with `Job.Name`/`Step.Name`/step
`let` bindings where applicable, but no `Session.*`, no `Env.File.*`, no `Task.*`, and the
template function library (no `apply_path_mapping`) — even though they sit
on actions whose `command`/`args` are `@fmtstring[host]` and validate in
session/task scope. One helper (`validate_action_timing_fs`, wrapped per
environment by `validate_env_actions_timing_fs`, which adds the
unresolved `WrappedAction.*` scope on the RFC 0008 wrap hooks) applies
the `timeout` / `notifyPeriodInSeconds` / deferred `mode` constraints for
every action; job creation calls the same helpers with the parameters
bound, so a parameter-dependent violation (`timeout: "{{ Param.T }}"`
with `T = 0`) fails at submission at the same path with the same
message (see `specs/model/job-creation.md`).

**`Job.EnvNames`** (ENV_PARAMS, §7.3.1) is `unresolved[list[string]]` in every table that
has `Job.Name` when the document lists ENV_PARAMS, except an Environment parameter `default`'s.
It is not in the Job Template `name`'s table either, so a reference in either place is
"Undefined variable" (§7.3.1); in a `default`, whose table has `Job.Name`, the message suggests
`Job.Name`.

### Environment parameter scopes (ENV_PARAMS)

When the document lists ENV_PARAMS, pass 8 checks each ENV_PARAMS format string and
expression field against the table §7.3.2 gives it. Without the extension pass 11 rejects
those fields and pass 8 does not check them.

| Field | Table |
|---|---|
| `envParameterDefinitions[k] -> default` | the template scope and `Job.Name` |
| an `environment:` entry's `parameters` values and `enableIf` | the Step template scope |
| a Step Environment's `enableIf` | the Step template scope |
| `hostRequirements`, and `enableIf`, of a `jobEnvironments` entry or an Environment Template | the template scope, `Job.Name`, `Job.EnvNames`, and the environment's own `Env.RawParam.*` of every type and `Env.Param.*` of types other than PATH and LIST[PATH] |

A name outside the field's table is "Undefined variable". An Environment Template's tables use
its own `parameterDefinitions`. A Step's own `hostRequirements` keep the Step template scope,
which has no `Env.*`.

`Env.Param.<name>` and `Env.RawParam.<name>` (§4.5, §7.3.1) have the types of `Param.*` and
`RawParam.*` for the same parameter type. Besides the `hostRequirements` and `enableIf` table
above, they are in the environment's session scope, for its own definitions only, so its
`variables`, script `let`, action `command`/`args` (wrap hooks included) and embedded-file
`data` see them, and a Step, another environment or an action timing field does not. A
parameter name defined twice is typed by its first definition. They are added to the session
scope whether or not the document lists ENV_PARAMS, so without it pass 11's error on
`envParameterDefinitions` is not followed by "Undefined variable" errors for the environment's
references.

Both `enableIf` fields are checked with the expression-field checker and its messages (see
[template-types.md](template-types.md#expression-fields-76)), the entry's only on a
well-formed `environment:` entry (pass 6 reports the others). An Environment whose `enableIf`
is known to be `false` is still checked against every scope, and its parameter values get the
checks below, as for any Environment that may be disabled for the Step.

**Target type of a value.** A `default` or entry value that is a single `{{ }}` expression is
checked with the parameter's expression type as its target type (§3.2, §4.5 item 1), so where
it is checked in full, a static type that cannot convert (`{{ [1] }}` for an INT) is an error,
as is a constant that cannot (`{{ 'abc' }}` for an INT), since static evaluation folds constants
as it does for any EXPR-typed field. A value check that depends on what the expression reads is not
made. A `default` has its target type, and so does an entry value for a `jobEnvironments`
entry's parameter. An entry value for an external Environment has none, since that
Environment's definitions are not known before the Job is created.

**Wording of a value's error.** A value with a target type that fails reads as job creation
reports the same failure: "could not be resolved as a value of type INT: Index 5 out of bounds
for list of length 1", followed by the expression and its caret, in place of pass 8's usual
"Failed to parse interpolation expression at [0, 12]. ...". So one failing value, such as
`{{ [1][5] }}` here and `{{ [1][Param.I] }}` with `I` of `5` at job creation, reads alike at both
stages. A name that resolves nowhere (an undefined symbol, an unknown function or a member no
type has) keeps pass 8's wording, since a template with one never reaches job creation, and so
does a value without a target type.

**A value that may not be evaluated** (Template Schemas §7.4.2, as the RFC 0011 change to the
specification proposes it). Job creation may never evaluate a value, or may not
report its failures, and a check before then reports an error only when it holds whatever
the unknown values are (§7.6 rule 6). Such a value is checked as the Expression Language
checks a part of an expression that a run may skip: only a name that resolves nowhere and an
exceeded budget are reported (`ExpressionError::is_independent_of_values`), along with
the parse errors that decode reports for every format string. That is:

- an entry value, unless job creation certainly resolves it: the entry names a `jobEnvironments`
  entry that the Step certainly enters with the entry's values (the entry is absent or
  known to be enabled, the Environment applies to the Step and has no `exclusiveGroup`, and it
  is `ALWAYS` or its `enableIf` is known not to disable it for the Step, see [Known enableIf
  values](#known-enableif-values-env_params)), or the Environment's own `enableIf`
  reads the parameter, the entry is known to be enabled, the Environment applies to the Step, and it has
  no `exclusiveGroup`, since that `enableIf` is then evaluated for the Step with the value
  (§3.2.2 item 2). So an
  entry that is disabled or whose `enableIf` is not known, an entry for an external
  Environment, and an entry for an Environment that may be disabled for the Step (§3.2.2
  item 3) get only these checks;
- a format-string `default`, unless some Step is known to take it (§4.5 item 2): a Step whose
  entry does not supply the parameter, or that has none, and for which job creation certainly
  resolves the value in the same sense, with no entry if it has none. A Step's first entry
  for the Environment is the one that counts. No Step is known to take a `default` of an
  Environment Template validated alone, or of a `jobEnvironments` entry whose name an earlier
  entry already has.

So with an INT parameter, `{{ abs('5') }}` is accepted everywhere, `{{ nosuchfn(1) }}` and
`{{ Param.Typo }}` are rejected everywhere, and `{{ 1 // 0 }}`, `{{ int('x') }}` and
`{{ 'abc' }}` are rejected only in a value that is checked in full. Evaluation stops at the first
failing `{{ }}` part, as it does when the Job is created, so a name in a later part of a value
whose earlier part always fails (`{{ 1 // 0 }}{{ nosuchfn(1) }}`) is not reached and not
reported: no run evaluates it.

### Known enableIf values (ENV_PARAMS)

Every check before job creation that depends on whether an entry is enabled or an Environment
is disabled reads one value per `enableIf`, so they agree. The values are computed once per
Job Template, after pass 7, and read by passes 8, 10 and 11; an Environment Template's own is
computed the same way. Each `enableIf` is evaluated in its table above as §7.6 rule 5
describes: absent is `true`, and an expression is known when it gives `true` or `false` with
every value not known at template validation bound to `unresolved[T]` of its type. The Step's
`let` bindings are evaluated as the Step template scope evaluates them, and one that fails is
`unresolved`. An expression that fails to parse or evaluate is not known; pass 8 reports its
error. These values decide only which errors template validation reports.

An `ALWAYS` Environment cannot be disabled (§4 item 4, §3.2.2 item 6). Pass 11 reports one
whose own `enableIf` is known to be `false`, on a `jobEnvironments` entry or an Environment Template,
at its `enableIf`: "Environment 'Lic' has activation ALWAYS, so it cannot be disabled, but its
enableIf is false for every Step (Template Schemas §4 item 4)." An `enableIf` that is not
known is not reported. Every check that depends on
whether a Step enters an `ALWAYS` Environment treats it as entered (§4 item 4;
`EnvironmentActivation::applies`, `Environment::step_status`).

What a `jobEnvironments` entry's own `enableIf` is known to be for one Step is what job creation would
decide (`known_enable_if_for_step`). Job creation does not evaluate an `enableIf` that reads a
value of the Step's that is missing, fails to resolve or does not convert, and the Environment is
then not disabled (§3.2.2 item 2). So for a Step whose value it reads, supplied or the `default`,
is missing (a constraint 7 error) or a literal that does not convert, it is known not to disable
the Environment; for a Step whose value it reads is a format string, which may fail to resolve,
a known `false` is not known; otherwise it is the known value above. The value checks of the
Step's entry and the single-layer rule both read this.

### Step Scripts and SimpleActions

One helper (`validate_step_script`) validates a `StepScript`
in full — script-level `let` bindings (into the task symtab), the `onRun` action's
`command`/`args` in task scope with the opt-in `max_resolved_arg_len`
bound, `timeout`/`cancelation` in the Step template scope, each embedded file's
`data` in task scope with the opt-in `max_resolved_data_len` bound, and
the comprehension-variable rules (against the step's and the script's
`let` names) on `command`, `args`, and embedded `data`.

An authored `script` runs through it once. Each SimpleAction field the
step sets (§8; only when FEATURE_BUNDLE_1 is enabled and the step has no
`script` — pass 7 rejects both other cases, and validating sugar against
a task symtab whose `Task.File.*` came from an authored `script` would
report the generated file reference as undefined) is desugared and runs
through the **same helper**, so a `bash:` step is validated exactly as
its `script:` equivalent would be — the design goal that job creation
"re-runs exactly the checks pass 8 applies" holds for sugar too. Each
field gets a clone of the task symtab, so its `let` bindings do not leak
into a sibling field. Consequences worth naming: a SimpleAction `let`
without EXPR is rejected, not ignored; undefined
references in `script`/`args`/`timeout`/`notifyPeriodInSeconds` are
checked at decode; a static `script` over an opted-in
`max_resolved_data_len` fails `check`, not only `create_job`; and the
pass-6 structural checks reach the sugar —
`script: ""`, `args: []`, control characters in `args[k]`, literal
`timeout: 0` / `notifyPeriodInSeconds: 700`, and a dangling
`{{Task.File.Other}}` in `args`.

#### Reporting on desugared forms

Every diagnostic must name a node that exists in the template the author
wrote — never `steps[0] -> script -> embeddedFiles[0] -> data` for a step
that has no `script`. Validation of a desugared SimpleAction therefore runs
into a scratch `ValidationErrors` rooted at the synthesized `script` node
(path `[]`), and `ValidationErrors::extend_remapped` re-roots each error
through `SimpleActionKind::remap_desugared_path` before it joins the real
collection (messages and structured detail are carried unchanged):

| Desugared path (relative to `script`)          | Reported path (relative to `steps[i] -> <kind>`) |
|------------------------------------------------|--------------------------------------------------|
| `let[j]`                                       | `let[j]`                                         |
| `actions -> onRun -> args`                     | `args`                                           |
| `actions -> onRun -> args[k]`, `k ≥ offset`    | `args[k − offset]`                               |
| `actions -> onRun -> timeout`                  | `timeout`                                        |
| `actions -> onRun -> cancelation`              | `cancelation`                                    |
| `embeddedFiles[0] -> data`                     | `script`                                         |
| anything synthesized — `command`, the `onRun` node itself, `args[k]` for `k < offset`, the generated file's `name`/`filename` | the `<kind>` field itself |

`offset` is `SimpleActionKind::synthetic_arg_count()`: the interpreter
prefix (`/C` for `cmd`, `-File` for `powershell`, none otherwise) plus the
generated `{{Task.File.<name>}}` reference — `1` for `bash`/`python`/`node`,
`2` for `cmd`/`powershell`. Pass 6 and job creation use the same remap, so
a violation is reported at the same authored path whichever stage finds
it (a dangling `Task.File.*` reference is still reported by both pass 6 —
at the field, as the script node — and pass 8 — at the arg — exactly as
for an authored `script`).

`SimpleAction.script` is a `FormatString` (the spec types it `<DataString>`,
`@fmtstring[host]`), so malformed `{{ ... }}` syntax fails at parse time
like every other format-string field, not at job creation.

### The `Steps.*` Scope and `enableIf` (CONTROL_FLOW, RFC 0011)

With `CONTROL_FLOW`, pass 8 implements items 2 to 6 of RFC 0011 §Validation, "At
template validation", and the scope and typing part of item 9 (see § Job output values
below). The shared code is `validate_v2023_09/steps_scope.rs`, which job
creation also uses (see `specs/model/job-creation.md`).

**Seeding.** `add_control_flow_scope(symtab, jt, reader, scope)` seeds the symbols a field
read by `reader` may see (`StepsReader`: a Step at a `StepLocation`, one of a loop's own
fields, a job output, or nothing); job creation calls it with the Step's `StepLocation`,
for a top-level Step or a body Step instance. For a top-level Step `S` it adds, for each Step or loop `P` that
`S` lists in its `dependencies`, that is not `S`, and whose name is an
`<Identifier>`, the symbols `Steps.P.Output.<V>` and `Steps.P.RawOutput.<V>` for each of
`P`'s output variables, when `P` has a `parameterSpace`, `Steps.P.TaskParam.<N>` and
`Steps.P.TaskRawParam.<N>` for each Task parameter, and, when `P`'s `onFailure` is
`CONTINUE`, `Steps.P.TaskFailed`. Each is `ExprValue::unresolved(T)`, typed by the table of
RFC 0011 §The `Steps.*` scope:

| Producer `P` | `Output.<V>` | `TaskParam.<N>` | `TaskFailed` (`onFailure: CONTINUE`) |
|---|---|---|---|
| no `parameterSpace`, no `enableIf` | `T` (`T?` with `onFailure: CONTINUE`) | not seeded | `bool` |
| no `parameterSpace`, `enableIf` | `T?` | not seeded | `bool?` |
| `parameterSpace`, no `enableIf` | `list[T]` (`list[T]?` with `onFailure: CONTINUE`) | `list[U]` | `list[bool]` |
| `parameterSpace`, `enableIf` | `list[T]?` | `list[U]?` | `list[bool]?` |

A Step whose `onFailure` is `FAIL`, or that has none, has no `TaskFailed`, and neither has a
loop (RFC 0011 Design Choice 14); a reference to either is an error (below). With
`onFailure: CONTINUE`, `Output` and `RawOutput` are optional because they are `null` once a
Task has failed finally, so the null-discard warning (below) covers them as it covers a
skipped Step's.

`T` is the output type's expression type (`LIST[INT]` gives `list[int]`, so a multi-Task
producer's `LIST[INT]` output is `list[list[int]]`). `U` is `int`, `float`, `string`, or
`path` for an `INT`, `FLOAT`, `STRING`, or `PATH` Task parameter, and `int` for
`CHUNK[INT]`, one element per Task. Any `enableIf`, including a literal `true`, makes the
type optional, because RFC 0011's table is keyed on the field being present. The `Raw`
forms have the same types. In a TEMPLATE-scope field, an `Output` or `TaskParam` whose
type is or contains `path` (`PATH`, `LIST[PATH]` outputs; `PATH` Task parameters) is not
seeded; its `Raw` form is.

**Where each field family is seeded.** A Step's fields are seeded with its own direct
dependencies' symbols:

| Field | Scope |
|---|---|
| `enableIf` | TEMPLATE |
| step `let` | TEMPLATE |
| `hostRequirements` (names, `min`/`max`, `anyOf`/`allOf`) | TEMPLATE |
| `parameterSpace` Task parameter `range`s and `chunks` fields | TEMPLATE |
| Step Environment `enableIf`, `timeout`, `notifyPeriodInSeconds`, deferred `mode` | TEMPLATE |
| Step Environment `variables`, script `let`, action `command`/`args`, embedded `data` | host |
| script `timeout`, `notifyPeriodInSeconds`, deferred `mode`, and a SimpleAction's `timeout` / `cancelation` | TEMPLATE |
| script `let`, `onRun` `command`/`args`, embedded `data`, and a SimpleAction's `script` / `args` / `let` | host |

The job name and every field of `jobEnvironments` (including their `enableIf`) are never
seeded. Environment Templates are not either; pass 12 rejects `CONTROL_FLOW` in them.

**Reference messages.** Before a field is evaluated, `control_flow_ref_errors` scans the
symbols it reads (`FormatString::accessed_symbols`, or a `let` binding's
`ParsedExpression::accessed_symbols`) for the `Steps`, `Loop`, and `RawLoop` roots (the
last two are covered in § Loops below), and gives each unavailable
reference its own message instead of EXPR's `Undefined variable`. A field with any such
reference is reported with those messages only and is not evaluated. Because the scan is
static, a reference in a branch that is never taken is caught too. In a `let` binding the
message is prefixed `Invalid expression in let binding '<name>': ` and the binding is
bound `unresolved(ANY)`, so later uses of it are not reported as undefined variables
(as for any failed binding, an attribute read from it still fails, as `Cannot access
attribute 'foo' on any`). The checks, in order, with
the first that applies reported:

| Case | Message |
|---|---|
| A field that allows no `Steps.*` (job name, `jobEnvironments` other than an Environment parameter `default`, which reports an undefined variable because its table has no `Steps.*` or `Loop.*`) | `'<sym>': Steps.* symbols are not available in this field. Only a Step's enableIf, let, hostRequirements, parameterSpace, stepEnvironments, and script, a loop's enableIf, while, until, initial, next, and output values, and a job output's value, may read them.` |
| Fewer than four parts (`Steps.P.Output`), other than `Steps.P.TaskFailed` | `'<sym>' is not a complete Steps.* reference; expected Steps.<StepName>.Output.<Name>, .RawOutput.<Name>, .TaskParam.<Name>, .TaskRawParam.<Name>, or .TaskFailed.` |
| No such Step | `'<sym>': there is no Step named 'P'.` |
| The Step's name is not an `<Identifier>` | `'<sym>': Step 'P' cannot be referenced through Steps.*, because its name is not an <Identifier>.` |
| Self-reference (a Step's field only) | `'<sym>': a Step cannot read its own Steps.* symbols.` |
| Not a direct dependency (a transitive one is not enough; a Step's field only) | `'<sym>': Step 'P' is not a direct dependency of Step 'S'. Add 'dependsOn: P' to its dependencies to read Steps.P.*.` |
| The reader may not read `P` for a loop reason (RFC 0013; see § Loops) | one of the loop messages in § Loops |
| Unknown member | `'<sym>': 'X' is not a member of Steps.P; expected Output, RawOutput, TaskParam, TaskRawParam, TaskFailed.` |
| `TaskFailed` of a loop | `'<sym>': 'P' is a loop, which has no onFailure, so it has no TaskFailed. Read a loop output, or the TaskFailed of a Step of its body from within the loop, instead.` |
| `TaskFailed` of a Step whose `onFailure` is not `CONTINUE` | `'<sym>': Step 'P' has no onFailure, so it has no TaskFailed: only a Step whose onFailure is CONTINUE has one. Add 'onFailure: CONTINUE' to Step 'P' to read Steps.P.TaskFailed.` (`has onFailure: FAIL` when it is written out) |
| No such output | `'<sym>': Step 'P' has no output variable 'V'.` (`loop 'P'` for a loop) |
| `TaskParam` or `TaskRawParam` of a loop | for a loop without a `parameterSpace` or a parameter it does not have, one of the loop messages in § Loops |
| `TaskParam` of a Step without a `parameterSpace` | `'<sym>': Step 'P' has no parameterSpace, so it has no Task parameters.` |
| No such Task parameter | `'<sym>': Step 'P' has no Task parameter 'N'.` |
| Path-typed `Output`/`TaskParam` in a TEMPLATE-scope field | `'Steps.P.Output.V' has a path type, so it is available only in fields resolved on the worker host. Use Steps.P.RawOutput.V here.` (or `TaskParam` and `TaskRawParam`) |

`<sym>` is the symbol as the expression reads it, which may include a property after the
name (`Steps.P.RawOutput.F.name`); the path-type message names only the four-part symbol. Several references in one field are reported in sorted
symbol order. Without `CONTROL_FLOW` none of this applies, and a `Steps.*` reference is an
ordinary `Undefined variable`.

A format-string item of an `INT`, `CHUNK[INT]` or `FLOAT` range list (a string
containing `{{`, `template::IntOrFormatString::FormatString` or
`template::FloatRangeItem::FormatString`) is checked at `range[k]` with its list-item
target (the "task param INT/CHUNK[INT]/FLOAT range list elements" row of the table in
[Spec-Mandated Resolved-Value Constraints](#spec-mandated-resolved-value-constraints)),
and with the same `Steps.*` scope as the Step's other TEMPLATE-scope fields.

**`enableIf`.** A Step's `enableIf` is checked against a table of its own: `Param.*`
(minus `PATH` types), `RawParam.*`, `Job.Name`, `Step.Name`, and the TEMPLATE-scope
`Steps.*` of the Step's direct dependencies, with no `let` names, `Task.*`, or
`Session.*`. A Step Environment's `enableIf` uses the Step's template-scope table, `let`
names included (RFC 0011 `<Environment>` item 1), with those `Steps.*` symbols; a Job
Environment's is RFC 0010's (see [Environment enableIf](#environment-enableif-env_params)),
with the reference scan rejecting any `Steps.*`. Without `CONTROL_FLOW` pass 8 does not look
at a Step's `enableIf`; pass 12 rejects the field.

A Step's `enableIf` (and a loop's `enableIf`, `while`, and `until`, below) is an
expression field of target type `bool` (RFC 0010's Template Schemas §7.6;
`validate_condition` calls `expr_field::validate` under the template-scope profile). The
reference scan runs first, as for a format string, so a `Steps.*`, `Loop.*`, or
`RawLoop.*` reference the field may not read gets the messages of the tables above and
the field is not evaluated. Then:

| Value | Result |
|---|---|
| `true` or `false` | accepted, with no check |
| another scalar (`1`, `1.5`) | `the integer scalar 1 does not fit type bool: an expression field of type bool takes a boolean scalar or a string holding one expression (Template Schemas §7.6).` (`the float scalar 1.5 ...`) |
| `null` | `must not be null: an expression field of type bool takes a boolean scalar or a string holding one expression (Template Schemas §7.6).` |
| a string that does not parse | `Invalid expression: <parse error>` with the expression and a caret. When the value contains `{{`, the summary is followed by `An expression field takes an expression without '{{ }}' (Template Schemas §7.6).`, so `'{{Param.Run}}'` reads `Invalid expression: Set literals are not supported. An expression field takes an expression without '{{ }}' (Template Schemas §7.6).` |
| a name that is not available | `Invalid expression: Undefined variable: 'run'.` with the expression and a caret |
| static type `bool`, `bool?`, or `unresolved[bool]` | accepted; a `bool?`'s `null` fails when it is evaluated |
| static type `nulltype` (`'null'`) | `has type nulltype, which does not fit type bool (Template Schemas §7.6).` |
| any other static type | `has type string, which does not fit type bool; an expression field converts no type except int to float (Template Schemas §7.6).` (or `int`, and so on) |

A type message is followed by the expression on a line of its own
(`expr_field::with_source`). No string converts to `bool`: `'Param.Mode'` for a STRING
parameter is a type error whatever its value, so a condition over a string is written as
a comparison (`"Param.Mode == 'on'"`), and the string `'true'` is the expression `true`,
which is accepted.

An Environment's `enableIf` is RFC 0010's expression field (see [Environment
enableIf](#environment-enableif-env_params)); RFC 0011 leaves it to `ENV_PARAMS`.

**Entry scope.** An `environment:` entry's values and `enableIf` (RFC 0011
`<Environment>` item 2) may not read `Steps.*`, `Loop.*`, or `RawLoop.*`, directly or
through a step `let` binding, so a Step's Environment selection can be worked out at job
creation (`EntryScope` in `format_strings/env_params.rs`). Each such read is reported at the
field, before any other check of it: `'Steps.P.Output.N': an environment entry may not read Steps.*,
Loop.*, or RawLoop.* (RFC 0011 <Environment> item 2): which Environments a Step's Sessions
enter, and its Environment parameter values, depend only on values known when the Job is
created.`, or, for a binding that reads one, `'B' is a let binding that reads Steps.*,
Loop.*, or RawLoop.*, which an environment entry may not read, directly or through a let
binding (RFC 0011 <Environment> item 2).` A binding read through a property (`B.name`)
is read, and named, by its own name. Each symbol and each binding is reported once, the
symbols first, each in sorted order.

**Job output values.** Each `jobOutputDefinitions[k] -> value` is checked against a table
of its own (`validate_job_output_values`): `Param.*` (minus `PATH` and `LIST[PATH]`
types), `RawParam.*`, `Job.Name`, `Job.EnvNames` (with `ENV_PARAMS`), and, through
`add_job_output_steps_scope`, the
TEMPLATE-scope `Steps.*` symbols of every Step whose name is an `<Identifier>`, with no
dependency required. So a `PATH` or `LIST[PATH]` `Output` or `TaskParam` is available only
through `RawOutput` or `TaskRawParam`, and gets the path-type message above. The
reference scan runs with the job output reader, which skips the self-reference and
direct-dependency checks. `Step.Name`, `Task.*`, `Session.*`, and `let` names are not in
the table, so EXPR reports them as undefined variables (a `PATH` `Param.*` often with a
`Did you mean: RawParam.X` hint, EXPR's closest-name suggestion, which can name another
symbol instead). The target type is the declared type's expression type
made optional (`INT` gives `int?`), because a `null` result means the output has no value:
a static non-`null` value of another type fails EXPR's coercion (`Cannot coerce list[int]
to int?`), and an unresolved `T?`, such as a conditional producer's output, is accepted.
A value with text around an expression resolves to a string, which is converted to the
declared type when it is evaluated; a literal value, or one that is fully static, is
converted here, and fails with `must convert to int: Cannot convert 'abc' to int: invalid
digit found in string.`. One that is not static is checked on its type alone: a string
converts to `int`, `float`, `bool`, `path`, `range_expr`, and `string`, so for a
`LIST[...]` type it fails with `resolves to text, which must convert to list[int]: Cannot
coerce string to list[int].`. A `STRING` value needs no conversion.

A literal value (no `{{ }}`) that converts is also checked against the output's
constraint properties (RFC 0011 `<JobOutputDefinition>` item 5 and §Validation item 9),
with the message Job creation would give, including its value line (`Job output
'Checked': value 10 exceeds maximum 5` followed by `\n  10`); a RANGE_EXPR literal's
length is checked as written and in canonical form. It is skipped when the declaration's
own constraints are invalid, which pass 12 reports. Only a literal is checked here: a
value with `{{ }}` is checked when it is evaluated, even one template validation could
compute, such as `{{10}}` (RFC 0010's §7.6 rule 6 recommends reporting that early, and
does not require it).

### The null-discard warning (CONTROL_FLOW, RFC 0011)

RFC 0011 §Modifications to the Expression Language and §Validation item 7 (and Template
Schemas §7.4) require a warning, not an error, for every interpolated expression in a
position where the Expression Language discards a `null` silently (Expression Language
§1.3.2), whose static type includes `nulltype`, and that reads, directly or through a
`let` binding, a `Steps.*` value of type `T?`. With `CONTROL_FLOW`, pass 8 checks each
format string it validates (`null_discard::check_null_discard`, called from
`validate_fs_at` and, for a whole-field `range` expression that pass 8 does not type-check,
`check_whole_field_range`), before evaluating it, unless one of its `Steps.*` references is
unavailable (that is an error, reported instead).

**Positions.** A format string with more than one segment interpolates each expression
into text, so every one of its expressions is in a discarding position, whatever the field
(`command`, `args`, an Environment variable, embedded-file `data`, a range element, a loop
variable's `next`, a loop output or job output `value`, ...). A format string that is one
expression and nothing else is in one only where its field drops or omits a `null`, or
turns it into the empty string (`ResolvedConstraint::whole_field_null`, and
`validate_fs_at` for `args`, `command`, and `data`, which pass theirs whatever the caller's
caps):

| Whole-field `null` | Fields |
|---|---|
| drops the list item | an action `args` element (with or without the caller's argument cap), a STRING, PATH, INT, CHUNK[INT], or FLOAT range list element, an attribute `anyOf`/`allOf` list item |
| omits the field | action `timeout`, `cancelation` `mode` (a `null` drops the whole `cancelation`) and `notifyPeriodInSeconds`, an amount's `min`/`max`, an attribute `anyOf`/`allOf` written as one expression (`ENV_PARAMS`), CHUNK[INT] `targetRuntimeSeconds` |
| becomes the empty string | an action `command` and an embedded-file `data` (with or without the caller's caps). Both are required, so Expression Language §1.3.2 makes their target `string` and a `null` an error, but this implementation resolves them with no target type as one string (`resolve_string_with` in `openjd-sessions`), so a `null` becomes `""`: an empty file, or a command `''` that fails to start |
| not discarded | every other field: a required one, whose `null` is an error (a whole-field Environment variable value, `defaultTaskCount`, a capability `name`, a whole-field `range` expression, ...), a `<JobOutputDefinition>` *value*, whose `null` is the output's value (RFC 0011 `<JobOutputDefinition>` item 3), and a loop variable's `initial`/`next` and a loop output `value` (a `null` is an error) |

Expression fields (`enableIf`, a loop's `while` and `until`) are not format strings and are
never checked: they interpolate nothing, and their `bool` target makes a `null` an error.

**Which values.** A `Steps.*` symbol is of type `T?` exactly when the scope pass 8 seeds
types it so (see [The `Steps.*` Scope](#the-steps-scope-and-enableif-control_flow-rfc-0011)):
every `Steps.*` value of a Step or loop with an `enableIf`, including `TaskParam`,
`TaskRawParam`, `Output`, `RawOutput`, and `TaskFailed`; the `Output` and `RawOutput` of a
Step whose `onFailure` is `CONTINUE`; and a `LAST` output of a loop with `while`. So
the check reads the symbol's seeded type rather than the producer's definition, and reads
through the `unresolved[T]` placeholder. A body Step with an `enableIf` read by a sibling
body Step, or by its loop's `next` or output `value`, counts too (its loop's `until` reads
it typed `T?` as well, but `until` is an expression field and never warns).

**Through `let`.** `null_discard::nullable_lets` walks each `let` block of the scope in
order: a binding that reads a `T?` `Steps.*` value, or an earlier binding that does, is
recorded with the symbol it reads, whatever its own type (the rule is on what the
expression references; the expression's own type decides). So with `v = Steps.P.Output.X
or 0`, `{{v}}` draws no warning (its type is `int`) and `{{v if Param.Run else null}}`
does. A Step's `let` bindings apply to all its fields, and a
Step script's or Step Environment script's add to them. `FsEval::with_nullable_lets` carries
the bindings in scope to the check.

**Static type.** Each expression is evaluated on its own against the field's symbol table,
with no target type, and warns when its value's type includes `nulltype`. With no target
type, a type that includes `nulltype` keeps it: a target that admits `null` does not remove
it, and a position whose target does not admit it is "not discarded" above. So
`{{Steps.P.Output.X or 0}}` and `{{'frames only' if x == null else string(x)}}` draw no
warning, while `{{x if x != null else fail('...')}}`, `{{x if x != null else 0}}` and
`{{'none' if x == null else x}}` do, because the Expression Language does not narrow a type
by a comparison: the branch that reads `x` keeps the type `int?`, and so does the whole
expression. The message therefore suggests an `or` default first, and a conditional whose
branches have no `nulltype`. For a value whose type includes `bool`, an `or` default would
also replace a real `false` (`false or true` is `true`), so the message suggests a
comparison instead (`x == true`, or `x != false` to default to `true`), whose type is
`bool`. An
expression that fails to evaluate draws no warning, since pass 8 reports its error.

**Message.** The warning's path is the field's, relative to the Job Template (for
`cancelation` `mode` and `notifyPeriodInSeconds`, `... -> cancelation`, the path its errors
use), and a SimpleAction's (`bash`, ...) is re-rooted onto the field written, as its errors
are:

```
steps[1] -> script -> actions -> onRun -> args[0]: Expression 'Steps.P.Output.X' can be null and reads Steps.P.Output.X, which can be null; here a null becomes the empty string. Handle the null with an 'or' default, such as 'Steps.P.Output.X or <default>', or a conditional expression whose branches cannot be null.
```

Through a binding it says `reads Steps.P.Output.X through let binding 'size'`; for a list
item, `here a null drops the list item`; for an optional field, `here a null omits the
field`. For a BOOL value the suggestion is `Handle the null with a comparison, such as
'Steps.P.Output.B == true' or 'Steps.P.Output.B != false', or a conditional expression whose
branches cannot be null.` When an expression reads several `T?` values, the message names one: a direct read
before a read through a binding, and of several, the first in name order. One warning is
given per expression, and an exact repeat (same path and message, such as the same
expression twice in one field) once; `ValidationErrors` keeps a set of the warnings' keys,
so the check is constant time per warning. Warnings come in the order the passes find them,
which is not document order (job outputs, then host requirements, then each Step's other
fields, then loops). The tests are in `tests/integration/test_control_flow_null_discard.rs`.

### Loops (CONTROL_FLOW, RFC 0013)

Pass 8 implements items 7 (the format-string form), 8, 9, and 10 of RFC 0013 §Validation,
"At template validation". Every body Step's fields are validated exactly as a top-level
Step's, with the reader `StepsReader::Step` at its `StepLocation`, so the scope rules and
seeding below follow from `add_control_flow_scope`.

**`Steps.*` in and around a loop** (RFC 0013 §`Steps.*` in and around a loop). The
producers a reader sees:

| Reader | Sees `Steps.*` of |
|---|---|
| A top-level Step | the top-level Steps and loops it depends on |
| A body Step of loop `L` | the body Steps it depends on (same iteration), and the entries `L` depends on |
| `L`'s `enableIf`, `parameterSpace` ranges, `while`, each `initial` | the entries `L` depends on |
| `L`'s `until`, each `next`, each output `value` | the entries `L` depends on, and every body Step of `L` |
| `L`'s `maxIterations` | nothing |
| A job output | every top-level Step and loop, with no dependency required |

A loop's symbols are `Steps.L.Output.<V>` and `Steps.L.RawOutput.<V>` for each loop
output, typed by RFC 0013's tables. Without a `parameterSpace` there is no per-Task
list:

| Loop `L` | `LAST` output | `APPEND` output |
|---|---|---|
| `until`, no `enableIf` | `T` | `list[E]` |
| `while`, no `enableIf` | `T?` | `list[E]` |
| `enableIf` | `T?` | `list[E]?` |

With a `parameterSpace` each output is a list over the strands, and the loop also has
`Steps.L.TaskParam.<N>` and `Steps.L.TaskRawParam.<N>` for each of its loop parameters,
`list[U]` where `U` is the parameter's type (`int`, `float`, `string`, or `path`):

| Loop `L` with a `parameterSpace` | `LAST` output | `APPEND` output | `TaskParam.<N>` |
|---|---|---|---|
| no `enableIf` | `list[T]` | `list[list[E]]` | `list[U]` |
| `enableIf` | `list[T]?` | `list[list[E]]?` | `list[U]?` |

(A `LAST` output of a `while` loop with a `parameterSpace`, which pass 12 rejects, is typed
`list[T]`.) A loop output whose `collect` is missing or `ONCE` (pass 12 rejects both) is
typed as `LAST`. In a TEMPLATE-scope field a path-typed loop `Output` or `TaskParam` is not
seeded, only its `Raw` form, as for a Step. The messages for a reference a loop rule
forbids:

| Case | Message |
|---|---|
| A body Step read outside its loop (top-level Step, job output, another loop or its body) | `'<sym>': Step 'A' is a body Step of loop 'L', and is available only within that loop. Read a loop output instead, as Steps.L.Output.<Name>.` |
| A body Step reads a top-level entry its loop does not depend on | `'<sym>': Step 'P' is not a dependency of loop 'L'. A body Step reads the Steps its loop depends on: add 'dependsOn: P' to the dependencies of loop 'L' to read Steps.P.*.` |
| A body Step reads its own loop | `'<sym>': Step 'B' is in the body of loop 'L', which cannot read the loop's own outputs: they are available only after the loop ends.` (for a `TaskParam` or `TaskRawParam` symbol: `... which cannot read the loop's own Steps.* symbols: a body Step reads its strand's loop parameters as Loop.Param.* and RawLoop.Param.*.`) |
| A loop's field reads the loop itself | `'<sym>': a loop cannot read its own Steps.* symbols; they are available only after the loop ends.` |
| A loop's field reads a top-level entry it does not depend on | `'<sym>': Step 'P' is not a direct dependency of loop 'L'. Add 'dependsOn: P' to its dependencies to read Steps.P.*.` |
| `enableIf`, `parameterSpace`, `while`, or `initial` reads a body Step | `'<sym>': Step 'A' is a body Step of loop 'L', which the loop's <field> cannot read: it is evaluated before an iteration runs. The loop's until, next, and output values may read its body Steps.` |
| `TaskParam` or `TaskRawParam` of a loop without a `parameterSpace` | `'<sym>': 'L' is a loop without a parameterSpace, so it has no loop parameters. Declare a loop output and read Steps.L.Output.<Name> instead.` |
| `TaskParam` or `TaskRawParam` that is not a loop parameter | `'<sym>': loop 'L' has no loop parameter 'N' in its parameterSpace.` |
| `maxIterations` reads `Steps.*` | `'<sym>': Steps.* symbols are not available in a loop's maxIterations, which is known at Job creation: it may read only Param.*, RawParam.*, Job.Name, and Job.EnvNames.` |

**The `Loop.*` scope** (RFC 0013 §The `Loop.*` scope). For a body Step of loop `L`
(every field it has: `enableIf`, `let`, `hostRequirements`, `parameterSpace` ranges and
`chunks`, `stepEnvironments`, and `script`), and for `L`'s `while`, `until`, `next`, and
output `value`s, `add_control_flow_scope` seeds `Loop.Iteration` (`int`) and, for each
variable `V` of `L`, `Loop.V` and `RawLoop.V`, both of the variable's expression type
(`PATH` is `path`, as for `RawOutput`). For a loop with a `parameterSpace` it also seeds
`Loop.Param.N` and `RawLoop.Param.N` for each loop parameter `N`, of the parameter's type,
there and in each of `L`'s `initial`s, which see only these of the `Loop.*` symbols. In a
TEMPLATE-scope field a path-typed `Loop.V` or `Loop.Param.N` is not seeded, only its
`RawLoop` form; every one of `L`'s own expressions is TEMPLATE scope. A variable named
`Iteration` or `Param` (pass 12 rejects both) is not seeded. The reference messages:

| Case | Message |
|---|---|
| Outside any loop's body and conditions | `'<sym>': Loop.* and RawLoop.* symbols are available only in the body Steps of a loop and in the loop's while, until, next, and output values, and Loop.Param.* and RawLoop.Param.* also in the initials of a loop with a parameterSpace.` |
| `L`'s `enableIf`, or an `initial` of a loop without a `parameterSpace` (other than a `Loop.Param.*` or `RawLoop.Param.*` there, below) | `'<sym>': Loop.* and RawLoop.* symbols are not available in a loop's <field>, which is evaluated before the loop's first iteration.` |
| `L`'s `parameterSpace` | `'<sym>': Loop.* and RawLoop.* symbols are not available in a loop's parameterSpace, which is evaluated before the loop's strands exist.` |
| An `initial` of a loop with a `parameterSpace` reads anything but a loop parameter | `'<sym>': in a loop with a parameterSpace, an initial may read only the strand's Loop.Param.* and RawLoop.Param.* of the Loop.* and RawLoop.* symbols: it is evaluated before the loop's first iteration.` |
| `L`'s `maxIterations` | `'<sym>': Loop.* and RawLoop.* symbols are not available in a loop's maxIterations, which is known at Job creation: it may read only Param.*, RawParam.*, Job.Name, and Job.EnvNames.` |
| `Loop` or `RawLoop` alone | `'<sym>' is not a complete reference; expected Loop.<VarName>, RawLoop.<VarName>, Loop.Iteration, Loop.Param.<ParamName>, or RawLoop.Param.<ParamName>.` |
| `Loop.Param` or `RawLoop.Param` alone | `'<sym>' is not a complete reference; expected Loop.Param.<ParamName>.` (`RawLoop.Param.<ParamName>` for `RawLoop.Param`) |
| `Loop.Param.N` or `RawLoop.Param.N` in a loop without a `parameterSpace`, where `Loop.*` is available or in an `initial` | `'<sym>': loop 'L' has no parameterSpace, so it has no loop parameters to read as Loop.Param.* or RawLoop.Param.*.` |
| `N` is not a parameter of `L`'s `parameterSpace` | `'<sym>': loop 'L' has no loop parameter 'N' in its parameterSpace.` |
| A `PATH` `Loop.Param.N` in a TEMPLATE-scope field | `'Loop.Param.N' has a path type, so it is available only in fields resolved on the worker host. Use RawLoop.Param.N here.` |
| `RawLoop.Iteration` | `'<sym>': Loop.Iteration has no RawLoop form; use Loop.Iteration.` |
| Not a variable of `L` | `'<sym>': loop 'L' has no variable 'V'.`, followed by ` 'V' is a variable of loop 'M', which is available only in that loop.` when another loop declares it |
| A path-typed `Loop.V` in a TEMPLATE-scope field | `'Loop.V' has a path type, so it is available only in fields resolved on the worker host. Use RawLoop.V here.` |

**A loop's own expressions** (`validate_loop_expressions`), each with its own table of
`Param.*` (minus `PATH` types), `RawParam.*`, and `Job.Name`, plus:

| Field | Path | Also reads | Target type |
|---|---|---|---|
| `enableIf` | `steps[i] -> enableIf` | `Step.Name` (the loop's name), the loop's dependencies | `bool`, an expression field, as a Step's `enableIf` |
| `parameterSpace` ranges | `steps[i] -> parameterSpace -> taskParameterDefinitions[k] -> range` | `Step.Name`, the loop's dependencies | as a Step's (`validate_parameter_space`) |
| `maxIterations` (a format string) | `steps[i] -> loop -> maxIterations` | nothing | `int`, 1 to 1,000 when static (`maxIterations must be from 1 to 1000.`) |
| each `initial` | `steps[i] -> loop -> variables[k] -> initial` | the loop's dependencies; with a `parameterSpace`, `Loop.Param.*` and `RawLoop.Param.*` | the variable's type |
| `while` | `steps[i] -> loop -> while` | the loop's dependencies, `Loop.*` | `bool`, an expression field |
| `until` | `steps[i] -> loop -> until` | the loop's dependencies, its body Steps, `Loop.*` | `bool`, an expression field |
| each `next` | `steps[i] -> loop -> variables[k] -> next` | as `until` | the variable's type |
| each output `value` | `steps[i] -> outputVariables[k] -> value` | as `until` | the output's type, or under `APPEND` its element type |

None of them reads `let` names, `Task.*`, or `Session.*`. `enableIf`, `while`, and `until`
are checked as a Step's `enableIf` is (above), and `maxIterations`, `initial`, `next`, and
the output `value`s are format strings. The variable and output targets
are not made optional (`ResolvedConstraint::LoopValue`), because a `null` result is an
error: a static `null` fails with `Cannot coerce nulltype to int`. As everywhere in
EXPR, an unresolved `T?`, such as a conditional body Step's output, is accepted where `T`
is required and checked when concrete (RFC 0011 Design Choice 5). A literal `initial`,
`next`, or `value`, or one that is fully static, is converted here as a job output's is
(`must convert to int: Cannot convert 'abc' to int: invalid digit found in string.`). One whose
result is known at template validation (evaluated in the field's validation scope, every
value not known yet unresolved, the result has no unresolved part; Template Schemas §7.6
rule 5) is also checked against its declaration's constraints, whatever the loop's
`enableIf`, `while`, and `until` (§3.8.5), with the message Job creation would give, including its
expression line (`Loop variable 'V': value 5 exceeds maximum 1`; an
`APPEND` output's `value` against its element constraints, a RANGE_EXPR written as text in
that spelling and in canonical form). It is skipped when the declaration's own constraints
are invalid, which pass 12 reports. A job output's literal value is checked the same way,
but one that is only fully static is checked at Job creation (§ Job output values above).

A loop's `parameterSpace` gets a Step's structural checks in pass 6, its name-length
checks in pass 5, and the loop strand rules of pass 12 (§ Pass 12: CONTROL_FLOW Gating and Structure, Loops). The strand
enumeration group's runtime checks (ranges, associations, and the strand limit) are made
when it is evaluated ([job-creation.md](job-creation.md) § Loops, Strands).

`TASK_DEPENDENCIES` is not an extension openjd-rs supports, so RFC 0013's rules for it
(§Composition with other extensions) are not checked.

### Let Binding Validation

Let bindings are validated with these rules:
- Non-empty if present, ≤50 bindings
- Each binding has `=` separator
- Name: non-empty, starts with lowercase/underscore, alphanumeric+underscore
- No duplicate names
- No shadowing of enclosing scope names
- No self-references (the names the parsed expression reads)
- Expression parsed and type-checked; result type added to symtab for subsequent bindings
- On error, the binding is added as `unresolved(ANY)` to the symbol table to prevent
  cascading type errors in subsequent bindings that reference it. (The `unresolved(ANY)`
  type is from the `openjd-expr` type system — see `specs/expr/type-system.md`.)
- An expression error is reported at `<scope> -> let[j]` as
  `Invalid expression in let binding '<name>': <error>`, the caret aligned to the
  full `name = expr` binding string.

The per-binding parse/evaluate/report step (`evaluate_let_binding`) is shared
with job creation, which re-evaluates every `let` block with the parameters
bound (`check_carried_forward_let_bindings`, without the structural rules
above) — so a value-dependent failure reads identically at both stages,
including the `unresolved(ANY)` continuation. See
`specs/model/job-creation.md`.

A Step's `let` block is read by three sites in pass 8: its host
requirements, its parameterSpace ranges, and its body. Its errors are
reported once, at `steps[i] -> let[j]`: with the host requirements when the
Step has them, otherwise with the body, after the ranges; so are the errors
about the block as a whole, at `steps[i] -> let` (an empty block, more than
50 bindings). A site that does not report evaluates the block into a scratch
collection, so a range reads a failed binding as `unresolved(ANY)`, as the
body does, and an `Undefined variable` error's suggestions there include the
failed binding's name. When evaluating it
reports nothing, the sites share one evaluation. Host requirements run for
every Step before the `jobEnvironments` entries, so sharing with them keeps the
evaluated values until the Step's ranges and body run. Pass 8 keeps at most
`RETAINED_SCOPE_BUDGET` (4 MiB, counted as requested allocation bytes) of
them at once, and only scalar values whose size it can measure; past that
the later sites evaluate again. Apart from the kept values, one Step's
evaluation is alive at a time.

### Function Libraries

Two evaluators, each a profile, its function library and the caller's evaluation budgets,
control the functions available in expressions:
- **Template scope** — built from a profile with `HostContext::None` (no host functions
  registered at all). Expression fields (`enableIf`) use the same profile.
- **Task and session scopes** — built from a profile with `HostContext::Unresolved` so
  `apply_path_mapping` type-checks against its signature (a stub returning
  `Unresolved(path)`) without real rules being available at validation time. In this
  library `path()` and `with_number(string, int)` also return `unresolved[T]` for literal
  arguments, because the worker's path format isn't known either (see Path Format below).

Both evaluators' libraries are obtained from
`openjd_expr::FunctionLibrary::for_profile(&profile)`. The model's
`ModelProfile::to_expr_profile(host_context)` helper produces the
right `ExprProfile` from a model profile.

### Path Format

Every evaluation this pass performs — format-string expressions and
`let` bindings alike — runs under `PathFormat::Posix`. Template
validation happens outside host context, where the model keeps all
paths POSIX (see `preprocess_job_parameters` in
`specs/model/job-creation.md`, which explains why paths stay POSIX
until template evaluation on the host); only `openjd-sessions`
evaluates under
`PathFormat::host()`. This keeps pass 8 consistent with job creation's
re-checks (which read POSIX-format values out of their check symbol
tables) and makes validation outcomes independent of the OS running
them — a template accepted by `check` on Linux is accepted on Windows
and vice versa.

The POSIX format never applies to a path built from a literal in a
host-scope field (step and environment script actions, embedded files,
environment variables, and script-level `let` bindings): `host_lib`
returns `unresolved[path]` from `path()` there, so the path, and everything
computed from it, is checked by type only, as a `PATH` job parameter is.
The same holds for a path that a TEMPLATE-scope step-level `let` binding
computed: the session converts it to the worker's format before host-scope
fields use it (`SerializedSymbolTable::to_symtab(PathFormat::host())`, see
specs/sessions/session.md), so when the step-level bindings are copied into
the task scope and a step environment's session scope (`copy_step_lets`),
`unresolve_template_paths` replaces every value whose type contains `path`
with `unresolved[T]`. Job creation does the same for its host-scope check
tables (`build_task_check_symtab`, `build_env_check_symtab`).
Whether `C:\a\b` has one component or three is decided by the worker's
format when the session runs it (Expression Language "Path Format"). This
is what keeps validation from rejecting an expression that a worker runs:
`int(path('C:\\a\\5').name)` folded under POSIX fails, but a Windows
worker gives `5`. A value error that every worker hits, such as
`path('/a').relative_to(path('/b'))`, is reported by the session instead.
Type errors the function signatures show, such as
`path('/a').startswith('/')`, are still reported at validation.
TEMPLATE-scope expressions (`template_lib`) still build concrete POSIX
paths.

### Spec-Mandated Resolved-Value Constraints

Pass 8 uses the values that static evaluation can resolve: for fields
whose spec constraints apply to the *resolved* value — "after the format
string has been resolved" in the spec's wording — the
`openjd_expr::StaticResolution` returned by `validate_expressions` is
checked against a per-field `ResolvedConstraint`. This makes template
validation the earliest of the spec's three processing stages (Template
Schemas §7.4: template validation, job creation, task execution on the
worker host) to catch a violation that is already knowable, instead of
deferring it to job submission or the worker. Two stages of checking:

1. **Lower bound** — `min_resolved_string_len` holds for every possible
   run-time resolution (unresolved segments contribute 0), so a bound
   past the field's limit is a certain violation and fails `check`
   without knowing the unresolved parts.
2. **Full value check** — when `resolved_value` is present the field is
   fully static, and the same check job creation or the worker would run
   on the resolved value runs here, with matching error messages.

| Field | Target type | Bound | Fully-static check |
|---|---|---|---|
| job `name` (Template Schemas §1.1.1) | `string` | ≤ `max_job_name_len` (128, 512 with FB1) | non-empty (§1.1.1 min 1); no Cc control characters |
| attribute `anyOf`/`allOf` written as one expression (ENV_PARAMS, Template Schemas §3.3.2) | `list[string]?` | — | `null` omits the field; a list must have 1 to 50 elements, each passing `validate_attribute_capability_value` (an error is prefixed "list element i: "), and at most one for the `allOf` of a single-valued standard attribute (§3.3.2.1); a list of more than 50 elements gets only the count error. A static type that is a list of numbers is rejected whether or not the value is static (see below) |
| attribute `anyOf`/`allOf` values (Template Schemas §3.3.2.2) | `string? \| list[string]` | when certainly a string: ≤ 100; for a standard capability, ≤ longest allowed value | `validate_attribute_capability_value` (charset / allowed set) on the value, or on each element when a list flattens; `null` skips the element |
| amount / attribute `name` (Template Schemas §3.3.1.1 / §3.3.2.1) | `string` | ≤ 100 | `helpers::check_capability_name` (length, pattern, reserved scope); then, across the requirements, uniqueness of the known names, and for a standard attribute name the standard-value and single-valued `allOf` checks on literal values |
| task param STRING/PATH range elements (Template Schemas §3.4.2) | `string? \| list[string]` | when certainly a string: ≤ 1024 | ≤ 1024 chars per element (a list flattens); PATH elements additionally must be non-empty (see below); `null` skips the element |
| task param INT/CHUNK[INT]/FLOAT range list elements (Template Schemas §3.4.1.1, §3.4.1.2) | with EXPR `int? \| list[int]`, FLOAT `float? \| int \| list[float]`; without EXPR none, the element resolves to a string (`TaskParameterType::range_list_item_target`) | none | none beyond static typing against the target, which rejects a value that can never coerce (a `bool`, a `list[string]` with a non-numeric member such as `["a"]`). There is no fully-static value check: with EXPR, an element that resolves to a string that does not parse as a number, such as `"a{{ 1 }}"`, passes `check` and fails at job creation even when `check` could know it (without EXPR, `{{ 1 }}` is not a bare reference, see [Format String Grammar Without EXPR](#format-string-grammar-without-expr)). `null` skips the element. The reference implementation does no static typing here, so its `check` accepts these templates and they fail when the job runs |
| environment variable values (Template Schemas §4.4.2) | `string` | ≤ `max_env_var_value_len` (2048) | (length is the whole constraint) |
| action `timeout` (FB1 `<posintstring>`, Template Schemas §5) | `int?` | soft cap: 100 chars, not counting white space | coerced integer > 0; `null` = unset |
| `notifyPeriodInSeconds` (Template Schemas §5.3.2, FB1) | `int?` | soft cap: 100 chars, not counting white space | coerced integer > 0, ≤ 600; `null` = unset |
| cancelation `mode` (FB1 deferred, Template Schemas §5.3) | `string?` | ≤ 21 chars (longest valid value) | `TERMINATE` / `NOTIFY_THEN_TERMINATE`; `null` = cancelation unset |
| chunks `defaultTaskCount` (TASK_CHUNKING, Template Schemas §3.4.1.5) | `int` | soft cap: 100 chars, not counting white space | coerced integer ≥ 1 |
| chunks `targetRuntimeSeconds` (TASK_CHUNKING, Template Schemas §3.4.1.5) | `int?` | soft cap: 100 chars, not counting white space | coerced integer ≥ 0; `null` = unset |
| amount `min` / `max` (FB1 float strings, Template Schemas §3.3.1) | `float?` | soft cap: 100 chars, not counting white space | finite float, ≥ 0 / > 0; `null` = unset |
| action `command` (Template Schemas §5.1) — **opt-in** `CallerLimits::max_resolved_arg_len` | none (resolution is `resolve_string_with`) | ≤ cap, unconditionally (everything renders inline into one string) | (length is the whole constraint) |
| action `args[*]` (Template Schemas §5.2) — **opt-in** `CallerLimits::max_resolved_arg_len` | none (resolution is `resolve_with` with no target) | when certainly a string: ≤ cap | ≤ cap per final argv entry (a list flattens into one entry per element; `null` skips) |
| embedded file `data` (Template Schemas §6.1.2) — **opt-in** `CallerLimits::max_resolved_data_len` | none (resolution is `resolve_string_with`) | ≤ cap, unconditionally | (length is the whole constraint) |

The three opt-in rows are **caller policy, not spec constraints**: §5.1,
§5.2 and §6.1.2 deliberately set no maximum (the OS imposes its own on
process arguments), so the caps default to `None` and impose nothing.
When a caller sets one, this pass fails early on the lower bound — and,
unlike the spec-mandated rows (whose literal cases the raw-text passes
cover), also checks a purely-literal field's exact raw length, since no
other pass length-checks args or data. Job creation re-runs the same
checks with the job parameters bound to real values (see the
Resolved-Value Checks on Carried-Forward Fields section of
`specs/model/job-creation.md`), and the
session runtime enforces the cap on the final resolved values. The
`openjd` CLI sets `max_resolved_arg_len` to an opinionated 32K-character
default on every platform (see `specs/cli/`).

Separately from per-field constraints, pass 8 evaluates every
format-string expression — and every `let` binding, which is the same
expression machinery — under the caller's **evaluation budgets**
(`CallerLimits::max_eval_memory_bytes` / `max_eval_operations`, defaults:
the Expression Language spec's 100 MB / 10 M). These bound each segment's
evaluation here and — when the caller mirrors them into `SessionLimits` —
at run time; they are the spec's own lever against expression blowups
like `'A' * 10000000`. A lowered budget fails at this pass first, as an
ordinary `Failed to parse interpolation expression` error at the field
path. Job creation applies the same budgets to every evaluation it
performs (see `specs/model/job-creation.md`).

Numeric fields have no exact length maximum — leading zeros are legal —
so they use a soft 100-character cap (`MAX_RESOLVED_NUMERIC_LEN`): no
reasonable numeric value is longer, and an i64 needs at most 20
characters. White space around a numeric string is ignored (Template
Schemas §7.5), so the cap does not count it: a format string padded with
white space passes exactly when the same padded literal does. When the
resolved value is known it is measured after trimming; otherwise (a segment
is unresolved, or the value is over `MAX_STATIC_RESOLVED_VALUE_LEN`) the
lower bound subtracts the white space in the literal segments. White space a concrete
expression segment evaluates to (`{{ ' ' * 200 }}{{ Param.X }}`) still
counts, because the static resolution reports only the total length.

#### Target types: the general rule

Expression Language **§1.3.2 "Evaluation Within Template Schemas"** gives
every format-string field a target type for its whole-field expressions,
derived from the schema context:

- a required field of type `T` targets `T`;
- an optional field targets `T?` — a `null` result means "field omitted";
- a list item targets `T? | list[T]` — `null` skips the item, a list
  flattens inline (the spec's worked example is `args`; task parameter
  range list elements and attribute values are list items under the
  same rule, except that INT, CHUNK[INT] and FLOAT range elements of a
  template without EXPR resolve to strings, see
  `specs/model/job-creation.md`);
- a format string with surrounding text always concatenates to a string,
  with each expression evaluated unconstrained.

Every constrained field follows the rule (for
`timeout`/`notifyPeriodInSeconds`/`mode` the Template Schemas doc also
mandates the target explicitly), and **the later processing stages
resolve each field with the same target validation checks it with** —
job name and range elements in `create_job`, attribute values and amounts
in `instantiate`, environment variable values and the action numeric
fields in `openjd-sessions`. A field's validation-time target must
always equal its resolution-time target, or validation rejects values
resolution accepts (or vice versa).

Consequences of the target types worth naming:

- For the scalar `string` fields, there is no `list[T] → string` or
  `null → string` conversion, so a whole-field list or `null` is an
  error. The job name additionally may not resolve to an empty string
  (§1.1.1 minimum length 1; checked statically here, and on the resolved
  value at job creation) and may not contain Cc control characters.
  The control-character rule is enforced three ways: the raw-text pass
  rejects a control character in the name's *literal* text (literal
  runs appear verbatim in every resolution — expression source text is
  exempt, since it never appears in a resolved value); this pass checks
  the resolved value when the name is fully static; and job creation
  re-checks the resolved name, catching a control character introduced
  by an interpolated value. Environment variable values have **no**
  minimum — §4.4.2's minimum length is 0 characters, so an empty
  resolution is legal. Null (and lists) *inside* surrounding text remain
  ordinary interpolation and render their display form.
- For the list-item fields (range elements, attribute values), a
  whole-field `null` skips the element and a list flattens inline —
  `range: ["first", "{{ RawParam.Paths }}", "last"]` yields one element
  per path between the literals. The per-element constraints apply to
  each flattened element. Because null-skips can empty a list whose
  non-emptiness was checked on field presence at decode, job creation
  re-checks after resolution ("... has no anyOf values after resolution", naming the
  attribute and the Step or Environment, with ENV_PARAMS; "has no elements after resolution"
  without it, and for a range). A
  range that is entirely one expression can also, with EXPR, use the whole-field
  `<ListExpressionString>` form (Expression Language §1.3.12 "Task
  Parameter Range Field Extensions").
- **Implementation choice: a list of numbers is rejected at template validation.** An
  `anyOf` or `allOf` written as one expression whose static type, before coercion to the
  target, is a list, or a choice of lists, whose element types are only `int`, `float` and
  `nulltype` with at least one number (`list[int]`, `list[float] | list[int]`, `list[int?]`),
  is rejected with one error for the field: "resolves to a list[int], whose elements can never
  be attribute values: ...". The target type would convert each number to a string that
  starts with a digit or a sign, which is never an `<AttributeCapabilityValue>` (§3.3.2.2),
  and an empty list is an error too, so no value of that type is valid. The specification
  checks the elements at job creation; §7.6 rule 6 allows reporting it earlier. A type that
  may be `null` (`list[int]?`) is accepted, since `null` omits the field, and so is a list of
  `bool`, whose string forms are identifiers. A static `[]` gets the empty-list message.
- **A list of lists in an `anyOf` or `allOf` (`ENV_PARAMS`).** In a document that lists
  `ENV_PARAMS`, an attribute `anyOf` or `allOf` written as one expression, in the
  `hostRequirements` of a Step, a `jobEnvironments` entry or an Environment Template, whose static type
  before coercion is a list of lists of scalars (`list[list[string]]`), or a choice of such
  lists and the empty list's type `list[nulltype]` with at least one list of lists, is
  rejected. The error carries job creation's coercion sentence, "Cannot coerce
  list[list[string]] to list[string]?", in template validation's usual form for a failed format
  string ("Failed to parse interpolation expression at [0, 15]. ..."), followed by the
  expression with a caret under all of it. Job creation gives the same sentence after its own
  "Format string error: <path>: " prefix; where the expression has branches, its caret is under
  the branch it evaluated and its sentence names that branch's type, so the two can differ
  there. The type-level coercion accepts every list for a list target, because the empty list
  converts to any list type, so the check with the target passes it. Job creation resolves
  every Step's `hostRequirements`, and every Environment's: for each Step whose Sessions enter
  the Environment and each Step for which it is superseded, and, when it resolves them for no
  Step (for example when the Environment's `enableIf` is false for every Step), once for the
  Job, where it reports an error that holds whatever the unresolved values are (§4
  `<Environment>` items 5 and 7, §7.4.1 step 8, from openjd-specifications#243). It fails for
  every value of the parameters the expression reads, with this error or, when the list is
  empty, as an empty list, so §7.6 rule 6 lets template validation report it for all three.
  With `CONTROL_FLOW`, job creation resolves an Environment's `hostRequirements` for a Step, or
  once for the Job, whatever any Step's `enableIf` (Template Schemas §4 `CONTROL_FLOW` rule 3).
  A skipped Step's `hostRequirements` are not resolved, nor those of a loop body Step whose
  loop runs no iteration, and RFC 0011 §Validation item 10 reports the error whatever the Step's
  `enableIf` and, for a body Step, its loop's `enableIf` and `while`. A
  type that may be `null`, or another kind of value, is accepted. A deeper list
  (`list[list[list[string]]]`) is left to job creation, which stops on it because lists nest at
  most 2 levels deep. A list item of the list form is not checked this way either: one that
  resolves to an empty list of lists flattens to no values, which job creation accepts beside
  other items, so a list item that is a list of lists, with or without `ENV_PARAMS`, passes
  template validation and fails at job creation only when it is not empty. Action `args` are
  not checked: they resolve with no target type, so a list of lists becomes one argument per
  inner list, in its display form. Job creation's check of an Environment's partially resolved
  requirements (`check_partially_resolved_host_requirements`) runs pass 8, so it reports such an
  expression too where it resolves the requirements for a superseded Step or once for the Job.
- **Host requirement checks over values known in pass 8.** Template Schemas §7.6 rule 6
  says an implementation should report an error before the Job is created once it can show
  that Job creation fails with it for every input, and with `CONTROL_FLOW`, RFC 0011
  §Validation item 10 reports such an error in a Step's own `hostRequirements` whatever any
  `enableIf`. With `ENV_PARAMS`, pass 8
  (`validate_host_requirements_fs`) adds four checks that job creation also makes, on a
  Step's and on an Environment's `hostRequirements`, each when what it needs is known here (a
  bound's value, literal or static; an item's count, which an item of type `string` has even
  when its value is not known) and structure has not already made it:
  - `min` greater than `max`, unless both are literals: "min (5) > max (2)." at the amount.
    A bound is known when its text, literal or static, parses as a finite number
    (`known_amount_bound`), as job creation reads it, so `'{{5}}.5'` is 5.5;
  - an `allOf` of a single-valued attribute (`attr.worker.os.family`,
    `attr.worker.cpu.arch`) written as a list whose items add more than one value
    (`helpers::list_item_value_count`, which job creation counts with too: a literal or
    text with interpolations adds one, `null` none, a list its length, and an item whose
    value is not known one when its type is `string`, such as `{{Env.Param.S}}` for a
    STRING `S`, or none here when it may be `null` or a list), unless two or more items
    are literals or text with
    interpolations, which structure reports for a literal name and pass 8's
    `check_values_for_static_name` for a static one: "single-valued attribute cannot have
    more than 1 element.";
  - an `anyOf` or `allOf` written as a list of at most 50 items whose items add more
    than 50 values, counted the same way: "resolves to at least 61 values, exceeding the
    maximum of 50 (Template Schemas §3.3.2)." Structure reports a list of more than 50
    items as written ("exceeds 50 elements.");
  - an `anyOf` or `allOf` written as a non-empty list whose items are each known to
    resolve to `null` or an empty list (`resolves_to_no_values`): "resolves to no values:
    every item resolves to null or an empty list. An empty list is not allowed (Template
    Schemas §3.3.2); to have no requirement, write the field as one expression that
    resolves to null." (Template Schemas §3.3 item 3). A list written as `[]` is reported
    by structure ("must not be empty.").

  A bound whose value is not known, or an item whose count may vary, such as
  `{{Env.Param.P if Env.Param.P != 'x' else null}}`, leaves the check to job creation. Job creation's check of an
  Environment's partially resolved requirements (`check_partially_resolved_host_requirements`)
  runs pass 8 without these four checks and makes them itself (see job-creation.md, "Step 8:
  combined host requirements"). Without `ENV_PARAMS` job creation alone makes them.
- **A Job Environment's values that may not be evaluated (CONTROL_FLOW).** In a Job
  Template that lists `CONTROL_FLOW`, pass 8 checks a non-literal Environment parameter
  `default` of `jobEnvironments[k]` (Template Schemas §4.5 item 2) as a value that may not be
  evaluated, described below, exactly when a Step not known to be enabled may take it and no
  Step known to be enabled certainly takes it (`job_environment_value_deferred` in
  `format_strings/env_params.rs`, RFC 0011 `<Environment>` item 3 "Before Job creation",
  Template Schemas §4 `CONTROL_FLOW` rule 3). Otherwise it checks it as `ENV_PARAMS` checks it,
  in full only where `defaults_taken` says a Step known to be enabled takes it.
  - A Step certainly takes it (`job_environment_taken`, `Environment::step_status(..).certainly_entered()`)
    when it certainly enters the Environment by its `activation` and the Step's
    `environment:` entry for it, with the Environment's `enableIf` absent or known to be
    `true`, and the entry gives no value for the parameter. An `ALWAYS` one counts whatever
    its `enableIf`: the Step's values for it are resolved before that `enableIf` is
    evaluated, and a `false` result rejects the Job (Template Schemas §3.2.2 item 6, §7.4.2
    case 4). An entry's name is literal, whatever it contains (Template Schemas §4.1). An
    Environment with an `exclusiveGroup` is never certainly entered, since an attached
    Environment, first in the Job's Environment order, may supersede it (Template Schemas §4
    after item 10), and `ENV_PARAMS` checks none of its non-literal `default`s in full before
    Job creation, only as values that may not be evaluated.
  - A Step may take it when it may enter the Environment (`step_may_enter_job_environment`,
    `Environment::may_be_entered`), unless its Sessions are known not to: the Environment's
    `enableIf` is known to be `false`, the Step's entry for a `BY_DEFAULT` or `ON_REQUEST`
    one is known to be disabled, or an `ON_REQUEST` one has no entry; and none of its
    entries for it both gives the parameter a value and is known to be enabled. The
    `exclusiveGroup` bullet is not read, since no Step certainly takes a grouped
    Environment's `default`.
  - The Step's own `enableIf`, and a body Step's loop's `enableIf` and `while`, count for
    neither.

  A `default` that a Step known to be enabled certainly uses for the Environment's own
  `enableIf` (`defaults_read_for_enable_if`: the `enableIf` reads the parameter and is
  evaluated for the Step, Template Schemas §7.4.2) is never deferred, since the Step's
  Environment selection resolves it whatever any `enableIf` gives. A value that is deferred
  is a [value that may not be evaluated](#environment-parameter-scopes-env_params): only the
  errors the Expression Language reports in a part of an expression that a run may skip
  (`ExpressionError::is_independent_of_values`: a name that resolves nowhere and an
  exceeded budget), and the parse errors decode reports, are reported, with the field's
  target type as at Job creation. The same check is made for an `environment:` entry's values
  for a Step not known to be enabled, whose resolution and conversion are part of its
  Environment selection. Each Step that takes the value checks it in its Environment
  selection. Literal text is checked by structure whatever.

  An Environment's `hostRequirements` and `enableIf` are never such a value: job creation
  resolves them for a Step, or once for the Job, whatever any Step's `enableIf` (Template
  Schemas §4 `CONTROL_FLOW` rule 3). So pass 8 checks a Job Environment's `hostRequirements`
  in full whatever any Step's `enableIf`, as without `CONTROL_FLOW`: `min: '{{[1]}}'` in an
  `ON_REQUEST` Job Environment that only a Step with `enableIf: Param.Run` requests is
  reported before Job creation, as it is when no Step requests it.
- The length bound for list-item fields only applies when the resolution
  is certainly a string (`StaticResolution::resolved_type` is `string`):
  a list-valued resolution distributes its characters across elements,
  so the display-form length says nothing about any single element.
- **Empty range elements are rejected for PATH only.** §3.4.2 sets a
  minimum length of 1 on `<TaskParameterStringValue>` (which the range
  lists of every type share; an empty INT or FLOAT element fails anyway,
  because it does not parse as a number), but the reference
  implementation enforces it only for PATH — its rationale being that an empty string is not a valid
  path on any OS — and accepts empty STRING elements end to end
  (`TaskParameterStringValueAsJob` is explicitly `min_length=0`). We
  match that for compatibility. PATH elements are rejected at every
  stage where they become knowable: a literal `""` at raw-text
  validation (structure), a static resolution here, and an interpolated
  value at job creation (`resolve_string_range`). STRING elements are
  never rejected for emptiness.

One further deliberate exclusion: **literals**. `validate_fs` skips
literal format strings; the raw-text passes (structure/limits) already
check those, and for a literal the raw text and resolved value coincide.

## Pass 9: TASK_CHUNKING Gating

Validates or rejects features gated behind `TASK_CHUNKING`:

- `ChunkInt` task parameters rejected without extension
- With extension: `defaultTaskCount` ≥ 1, `targetRuntimeSeconds` ≥ 0
- Only one `ChunkInt` parameter per step
- `ChunkInt` parameter must not appear inside parentheses in the combination expression
  (must not be in an associative combination)

## Pass 10: WRAP_ACTIONS Gating

Validates or rejects features gated behind `WRAP_ACTIONS` (RFC 0008):

- **Wrap hooks** (`onWrapEnvEnter`, `onWrapTaskRun`, `onWrapEnvExit`): Rejected on any
  environment when the extension is not declared.
- **EXPR prerequisite**: `WRAP_ACTIONS` requires `EXPR` to also be declared (the wrap
  mechanism forwards inner-action bytes through the EXPR function library). Declaring
  `WRAP_ACTIONS` without `EXPR` is an error.
- **All-or-nothing rule**: an environment that defines any one wrap hook must define all
  three. Defining a partial set is an error.
- **Single-wrap-layer rule**: at most one environment reachable in a session may define
  wrap hooks. A session's environment stack is the job's `jobEnvironments` its Sessions enter
  plus exactly one step's `stepEnvironments`, so this is enforced per step: a step's layers
  are the `jobEnvironments` and its own `stepEnvironments` that define a wrap hook, and two or
  more is an error at `steps[i]`, naming them in the order a session enters them, with
  `(stepEnvironments)` after a step environment's name: `its Sessions would enter 2
  Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit):
  'A', 'B'. A Session may have at most one Environment defining wrap hooks (RFC 0008).`
  Steps with the same layers get one error between them, at the first, which names them
  (`the Sessions of Steps 'S1', 'S2', 'S3' would enter ...`); the names are capped as
  `helpers::capped_name_list` caps them (at most 50 names and 512 bytes, then
  `and N more`). The rule needs a Step: a template with no Steps gets only the error for
  having none.

  In a document that lists ENV_PARAMS, a step's layers are the wrapping environments its
  Sessions certainly enter (§4, the bullets after item 10; see
  [Known enableIf values](#known-enableif-values-env_params)):
  - a `jobEnvironments` entry whose `activation` is `ALWAYS`;
  - a `BY_DEFAULT` one for which the step has no entry or an entry known to be enabled, and an
    `ON_REQUEST` one that the step requests with an entry known to be enabled, each only when
    its own `enableIf` is known not to disable it for the step (see [Known enableIf
    values](#known-enableif-values-env_params));
  - but no `jobEnvironments` entry with an `exclusiveGroup`, which an attached Environment of its
    group may supersede (§4 item 7), though one is known to be superseded, so not entered,
    where an earlier one of its group would be known to be entered by the bullets above;
  - and each `stepEnvironments` entry whose `enableIf` is known to be `true`.

  Those layers depend on the step, so none are named once for every step. An environment
  whose entry or `enableIf` is not known here is not counted. Two `ON_REQUEST`
  wrapping environments requested by different steps are valid. Pass 10 decides each
  environment's status for the step with `decide_job_environments`, the rule job creation's
  §7.4.1 steps 4 and 6 decide with, passing that the documents before the Job Template's own
  (the Environment Templates to be attached) are not known, and builds the step's layers from
  those statuses with `wrap_layers`, the function job creation's single-layer check, and
  `check_environment_templates`', build them with, so wherever a status is known here job creation
  decides the same one
  ([job-creation.md](job-creation.md#step-7-value-checks-and-the-single-layer-rule)). So two
  wrapping environments of one group are valid here, and job creation counts only the one it
  enters.

The single-layer rule runs only in the job-template path. An environment template defines
one environment, so the rule is trivially satisfied for an isolated env template; if
separately-validated env templates are composed into a session at assembly time
(worker-side), the cross-layer constraint must be enforced there.

## Pass 11: ENV_PARAMS Gating

Validates or rejects the features of RFC 0010 (`ENV_PARAMS`) that do not involve format
strings; pass 8 checks their format strings and expression fields.

### Without the extension

Each use is an error at its path: `envParameterDefinitions`, `activation`,
`hostRequirements`, `enableIf` or `exclusiveGroup` on any environment ("<field> on an
Environment requires the ENV_PARAMS extension."), an `environment:` entry ("the 'environment'
form of a dependency requires the ENV_PARAMS extension.") and a `step:` entry ("the 'step' form
of a dependency requires the ENV_PARAMS extension."; pass 6's Step checks still run on it). A
key present with `null` never reaches this pass: decode reports it at the key ("invalid type:
null, expected ..."), except `enableIf`, whose `null` is kept as `ExprField::Null`.

### Environments

With the extension, on a `stepEnvironments` entry (§4, after item 10), `activation` and
`exclusiveGroup` get "is not permitted on a stepEnvironments entry, which only its own Step's
Sessions enter.", `hostRequirements` "… whose Step has hostRequirements of its own.", and
`envParameterDefinitions` "…; only a jobEnvironments entry or an Environment Template's
environment may declare parameters.". `enableIf` is permitted there. On a `jobEnvironments` entry or an
Environment Template's environment:

- `activation` (§4 item 4) is checked at decode: another value, another case included, is a
  decode error naming the three values. An `ALWAYS` Environment whose `enableIf` is known to be
  `false` is an error (see [Known enableIf values](#known-enableif-values-env_params)).
- `exclusiveGroup` (§4 item 7) that is not an `<Identifier>` of at most `max_identifier_len`
  characters gets "'Software Provider' is not a valid exclusiveGroup: it must match
  [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1).", and one on an
  `ALWAYS` Environment "Environment 'A' has activation ALWAYS, which cannot be disabled, so it
  must not have an exclusiveGroup (Template Schemas §4 item 7 constraint 1)."; a value can get
  both.
- `hostRequirements` get passes 6 and 8's checks (pass 6's in `validate_single_environment`,
  which skips a `stepEnvironments` entry).
- `envParameterDefinitions` (§4 item 3, §4.5), through `validate_parameter_definitions`: 1 to
  50 definitions, a fixed cap that
  FEATURE_BUNDLE_1 does not raise; unique names ("duplicate parameter name: 'X'"), each at
  most `max_identifier_len` characters. Every type decodes and is allowed, since EXPR is
  listed. `JobParameterDefinition::validate_definition` runs on the definition, which has no
  `default`. A literal `default` is checked as a literal value (below), even when every Step
  supplies the parameter or its Environment's `enableIf` is known to be `false` (§4.5 item 2).
  A format-string `default` of a list type must be a single `{{ }}` expression (§4.5 item 1).

**A literal value**, a `default` or an entry value, is decoded with the decoder of the `default`
field of the Job Parameter of the same type, so a STRING value must be a string and an INT one
an integer or `<intstring>` (`" 3 "` is accepted, trimmed). The decoded value is converted to
the type and checked against the definition's constraints, a RANGE_EXPR also in canonical form
(§4.5 item 4), and against the 1024-character limit of §4.5 item 5. An object or `null` at any
depth is rejected, and so is a list element that contains `{{` (list elements are literals). A
PATH value is used as given (§4.5 item 3).

### `environment:` entries

For each Step's `environment:` entries (§3.2), with constraint 1 checked in pass 6:

- The name is an `<EnvironmentName>` (§4.1), with the messages for an Environment's `name`.
  This is checked for every entry with an `environment` key, a malformed one included.
- Constraints 2, 3, 4 and 8, for every well-formed entry. Constraint 3 counts entries as
  written, enabled or not.
- Each `parameters` key must be an `<Identifier>` of at most `max_identifier_len`
  characters, and each literal value must have a form some parameter type accepts: no object
  or `null` at any depth, no list that mixes lists and other values, no list nested deeper
  than `LIST[LIST[INT]]`, and no inner element that the `LIST[LIST[INT]]` decoder rejects.
- An entry whose `enableIf` is known to be `false` and that names an `ALWAYS` `jobEnvironments` entry
  is an error at its `enableIf` (§3.2 item 3.2): "is false, so Step 'S' would decline
  Environment 'E', whose activation is ALWAYS: no Step can leave out an ALWAYS Environment
  (Template Schemas §3.2 item 3.2)."
- For an entry that names a `jobEnvironments` entry and whose `enableIf` is known to be `true`
  (the paragraphs after §3.2's constraints):
  - Constraint 5. Each message opens with the Step that supplies the parameters and the
    Environment it supplies them to. An Environment that declares no parameters gets one error
    at `parameters`: "Step 'S' supplies parameters A, B to Environment 'E', which declares no
    parameters, so this entry must not supply any." Otherwise each undeclared key gets "Step
    'S' supplies parameter 'K' to Environment 'E', which declares no such parameter.", and the
    entry's first one adds " Declared: P, Q.".
  - Constraint 6 against literal values, as a literal value above, and the rule that a
    format-string value for a list type is a single `{{ }}` expression, for every value of an
    entry for which the Environment is certainly not disabled for the Step
    (`IndexedJobEnvironment::checks_values`, §3.2.2): it has no `exclusiveGroup`, and it is
    certainly entered (`Environment::step_status`: `ALWAYS`, or its `enableIf` known not to
    disable it for the Step, see [Known enableIf values](#known-enableif-values-env_params)).
    An `enableIf` reads every `Env.Param.*` or `Env.RawParam.*` it references, reached or not.
    So a literal that
    converts but breaks a constraint, read by an `enableIf` that may be `false`, is left to job
    creation, which checks it only for a Step the Environment is not disabled for. Pass 8 checks
    an entry's format-string values in full where job creation certainly resolves them
    (`IndexedJobEnvironment::certainly_resolved`): every value under the same condition, and
    otherwise each value the Environment's own `enableIf` reads, which evaluating it needs (see
    [Environment parameter scopes](#environment-parameter-scopes-env_params)).

The other checks of an entry depend on values known only when the Job is created.

### Constraint 7

Every Step must supply every parameter without a `default` of each `jobEnvironments` entry that
applies to it (§3.2 constraint 7): by `activation`, an `ALWAYS` one; a `BY_DEFAULT` one unless
the Step declines it with an entry known to be disabled; and an `ON_REQUEST` one the Step
requests with an entry known to be enabled. An Environment's own `enableIf` and
`exclusiveGroup` do not matter. An entry whose `enableIf` is not known leaves a `BY_DEFAULT` or
`ON_REQUEST` Environment to job creation. For an `ALWAYS` one, a parameter that such an entry
does not supply is missing whether the entry turns out enabled or disabled (a disabled entry
supplies nothing), so it is reported here. An entry counts when its `environment` key names
the Environment, even if pass 6 reports the entry as malformed.

Each Step gets at most one error, at the Step's path (`steps[i]`, or `steps[i] -> loop -> steps[j]`
for a loop body Step with `CONTROL_FLOW`). It opens with what is wrong, the Step and the
parameters it does not supply ("parameter" for one, "parameters" for more), then gives the rule:

> Step 'S' does not supply required parameters 'X' of Environment 'A'; 'P' of Environment 'B'.
> In an 'environment:' dependency, a Step must supply every parameter without a default of each
> Environment that applies to it (every jobEnvironments entry with activation ALWAYS, each one
> with activation BY_DEFAULT that the Step does not decline, and each one with activation
> ON_REQUEST that the Step requests; Template Schemas §3.2 constraint 7), whatever that
> Environment's own enableIf is.

An Environment whose entry is disabled is followed by "(the Step's 'environment:' dependency
for it is disabled by its enableIf, so it supplies nothing; Template Schemas §3.2 item 3.2)",
which arises only for an `ALWAYS` one.
A duplicated `jobEnvironments` entry or parameter name is checked once.

### Name lists

Every ENV_PARAMS message that lists names (declared parameters, supplied keys, missing
parameters, Steps, wrapping environments) lists at most 50 names and 512 bytes of text,
counting quotes, separators and the " of Environment …" suffixes, then "and N more". The first
name is always listed, however long.

## Pass 12: CONTROL_FLOW Gating and Structure

Validates or rejects the fields `CONTROL_FLOW` (RFC 0011, RFC 0012, RFC 0013) adds. It implements
item 1, the Environment Template part of item 5, and the structural part of item 9 of
RFC 0011 §Validation, "At template validation", and item 1 of RFC 0012 §Validation.
RFC 0011 items 2 to 6 (the `Steps.*` scope and `enableIf`) and the scope and typing of a
job output's `value` (the rest of RFC 0011 item 9) are in pass 8.

**Without the extension**, each field is an error at its own path, with the message
`<field> requires the CONTROL_FLOW extension.`:

- `jobOutputDefinitions`
- `steps[i] -> enableIf`
- `steps[i] -> onFailure`
- `steps[i] -> outputVariables`
- a loop (RFC 0013), at `steps[i] -> loop`: `loop requires the CONTROL_FLOW extension (RFC
  0013).` Its body Steps still get every other pass's checks at their own paths, and pass 8,
  which seeds no `Loop.*` without the extension, reports a `Loop.*` reference as an
  undefined variable.

Each per-Step rule here applies to body Steps too, at `steps[i] -> loop -> steps[j]`.

A `Steps.*` reference fails in pass 8 as an
undefined variable, because without the extension nothing seeds the `Steps` root. Pass 8
checks `enableIf` and the `Steps.*` scope only with the extension (see § The `Steps.*`
Scope and `enableIf`).

An Environment's `enableIf` is RFC 0010's (`ENV_PARAMS`): pass 11 gates it, and pass 8
checks it (see [Environment enableIf](#environment-enableif-env_params)).

**Prerequisites.** `CONTROL_FLOW` builds on `ENV_PARAMS` (RFC 0011 §Extension), which in turn
requires `EXPR`, so a template that lists `CONTROL_FLOW` must list both
(`control_flow::check_prerequisites`). Each missing one is an error at `extensions`:
`CONTROL_FLOW requires EXPR; both must be listed in the template's `extensions` (RFC
0011).` (through `helpers::check_expr_prerequisite`, which pass 10 shares for
`WRAP_ACTIONS`) and `CONTROL_FLOW requires ENV_PARAMS; both must be listed in the
template's `extensions` (RFC 0011).` A template that lists neither gets both, and the
`ENV_PARAMS` prerequisite's own error for `EXPR` too only when it lists `ENV_PARAMS`. The
check also runs on the early-return path taken when the `ENV_PARAMS` prerequisite fails (see
[Entry Points](#entry-points)), so the error is not lost.

**With the extension**, each Step's `outputVariables` must satisfy:

| Rule | Path | Message |
|------|------|---------|
| At least one element | `outputVariables` | `if provided, must contain at least one element.` |
| At most 32 elements | `outputVariables` | `must not contain more than 32 elements.` |
| Name length within the identifier limit (64, or 512 with `FEATURE_BUNDLE_1`) | `outputVariables[k]` | `name exceeds N characters.` (a name over 512 characters already fails deserialization: `Identifier length must be 1..=512, got N`) |
| Unique names within the Step | `outputVariables[k]` (each repeat) | `duplicate output variable name: 'X'` |
| No `default`, `userInterface`, or (on `PATH` and `LIST[PATH]`) `dataFlow` | `outputVariables[k] -> <property>` | `is not allowed in an output variable definition.` |
| Constraint properties valid for the type | `outputVariables[k]` | the job parameter definition's message, relabeled `Output variable 'X': ...` |
| `collect: APPEND` only with a `LIST[...]` type | `outputVariables[k] -> collect` | `APPEND requires a LIST[...] type; 'INT' is not a list type.` |
| `unit` of 1 to 32 characters, none in Unicode Cc | `outputVariables[k] -> unit` | `must not be empty.`, `exceeds 32 characters.`, `contains control characters.` |
| No `LIST[LIST[INT]]` on a Step with a `parameterSpace` | `outputVariables[k] -> type` | `LIST[LIST[INT]] is not allowed in a Step with a parameterSpace: ...` |
| In a Step with outputs, a literal-list `CHUNK[INT]` `range` has distinct values (checked only with `TASK_CHUNKING`; without it pass 9 rejects the parameter itself) | `parameterSpace -> taskParameterDefinitions[k] -> range` | `must have distinct values in a Step with outputVariables, so that each value names one Task; value 2 appears more than once.` |

With the extension, `jobOutputDefinitions` must satisfy the same rules, through the same
helpers, with these differences:

| Rule | Path | Message |
|------|------|---------|
| 1 to 50 elements, or 200 with `FEATURE_BUNDLE_1`: the job parameter limit, `max_param_count`, through `EffectiveLimits::max_job_output_count` and `check_list_length`, the helper `validate_parameter_definitions` uses (Template Schemas §1.1 items 6 and 7) | `jobOutputDefinitions` | `if provided, must contain at least one element.`, `must not contain more than 50 elements.` (`200` with `FEATURE_BUNDLE_1`) |
| Unique names among the job outputs (a job parameter of the same name is fine: separate namespaces) | `jobOutputDefinitions[k]` | `duplicate job output name: 'X'` |
| No `collect`, `default`, `userInterface`, or (on `PATH` and `LIST[PATH]`) `dataFlow` | `jobOutputDefinitions[k] -> <property>` | `is not allowed in a job output definition.` |
| Constraint properties valid for the type | `jobOutputDefinitions[k]` | relabeled `Job output 'X': ...` |
| `unit` | `jobOutputDefinitions[k] -> unit` | as for an output variable |

There is no `collect: APPEND` rule (there is no `collect`), and `LIST[LIST[INT]]` is
allowed, because a job output has no `parameterSpace` to nest it in. The name length rule
is the output variable's. The deserialization rules below apply too, with `job output`
in the messages, `value` and `unit` as the extra fields an unknown-field message lists,
and a missing or `null` `value` reported as `missing 'value' field in job output
definition`. Each definition's errors are reported in the order of the table rows, and an
output variable's `collect` error comes before its `unit` error.

Outputs on a Step with a `CHUNK[INT]` Task parameter are allowed. Pass 12 checks the
distinct-values rule on the integer items of a `range` written as a YAML list. A range
string such as `"1-10"` cannot repeat a value, because its sub-ranges may not overlap. A
computed range, and a YAML list with format-string items, is checked when it is
materialized (RFC 0012 §Chunked Steps item 1), in the Task enumeration group at job
creation or at step input binding (see [job-creation.md](job-creation.md) § Step input
binding).

Constraint validity reuses `JobParameterDefinition::validate_definition` on the wrapped
definition, so the rules are exactly those of the job parameter of the same type (for
example, `minValue` may not exceed `maxValue`, and `allowedValues` must respect
`minLength`/`maxLength`). Its messages start with `Parameter 'X': `, which pass 12
replaces with `Output variable 'X': `. A constraint property that the type does not have
(such as `minValue` on a `STRING`, or `allowedValues` on a `BOOL`) is an unknown field of
that job parameter definition and fails deserialization.

Some rules are enforced while the definition is deserialized, so they report the serde
message without a path, as other schema errors do. An unknown field in an output
variable's own mapping is reported with an output variable's fields
(`unknown field `minValue`, expected one of `name`, `description`, `allowedValues`,
`minLength`, `maxLength`, `collect`, `unit``), not the wrapped job parameter
definition's, which would list `default` and `userInterface`:

- an unknown type (`unknown output variable type: 'DICT'`), a missing one, or one that
  is not a string (`'type' must be a string, got a number`);
- a `collect` that is not `ONCE`, `LAST`, or `APPEND` (case-sensitive);
- a `unit` that is not a string;
- a `name` that is not an `<Identifier>`;
- a Step's or a loop's `enableIf`, or a loop's `while` or `until`, that is a list or a
  mapping (`enableIf must be a boolean, integer, float, or string (an expression field,
  Template Schemas §7.6)`), or an integer above `i64::MAX`;
An explicit `null` for `outputVariables`,
`jobOutputDefinitions`, or an output's `collect`, `unit`, `default`, `userInterface`, or
`dataFlow` means the field is omitted, as for the template's other optional fields, so it
is neither gated nor reported. A `null` for a Step's or a loop's `enableIf`, or a loop's
`while` or `until`, is not: an expression field's `null` is an error (§7.6), reported by
pass 8 with the extension and gated by pass 12 without it. A `while: null` beside an `until`, or the reverse, counts
as present, so it gets both pass 8's `must not be null` and pass 12's `not both`.

**Loops** (RFC 0013 §Validation items 1, 5, 6, and the literal form of 7), with the
extension:

| Rule | Path | Message |
|------|------|---------|
| Exactly one of `while` and `until` | `steps[i] -> loop` | `must have exactly one of 'while' and 'until', not both.` or `must have exactly one of 'while' and 'until'.` |
| A literal `maxIterations` from 1 to 1,000 | `steps[i] -> loop -> maxIterations` | `maxIterations must be from 1 to 1000; it is N.` (the message a computed value gets at loop binding) |
| `variables`: 1 to 32 elements | `steps[i] -> loop -> variables` | as for `outputVariables` |
| A variable is not named `Iteration` | `... -> variables[k] -> name` | `'Iteration' is reserved: Loop.Iteration is the index of the current iteration.` |
| A variable is not named `Param`, in any loop | `... -> variables[k] -> name` | `'Param' is reserved, in any loop: Loop.Param.<Name> is a strand's loop parameter.` |
| Unique variable names, name length, constraint properties | `... -> variables[k]` | `duplicate loop variable name: 'V'`; relabeled `Loop variable 'V': ...` |
| No `collect`, `unit`, `default`, `userInterface`, or (on path types) `dataFlow` on a variable | `... -> variables[k] -> <property>` | `is not allowed in a loop variable definition.` |
| Loop `outputVariables`: 1 to 32 elements, unique names | `steps[i] -> outputVariables`, `[k]` | as for a Step's; `duplicate loop output name: 'X'` |
| `collect` is present | `... -> outputVariables[k] -> collect` | `is required in a loop output definition: LAST or APPEND.` |
| `collect` is not `ONCE` | same | `ONCE is not allowed for a loop output, whose value is evaluated at every iteration boundary; use LAST or APPEND.` |
| `APPEND` only with a `LIST[...]` type | same | `APPEND requires a LIST[...] type; 'INT' is not a list type.` |
| No `default`, `userInterface`, `dataFlow`; `unit` | `... -> outputVariables[k] -> <property>` | `is not allowed in a loop output definition.`; as for an output variable |
| No `CHUNK[INT]` in a loop's `parameterSpace` | `steps[i] -> parameterSpace -> taskParameterDefinitions[k]` | `a loop's parameterSpace may not have a CHUNK[INT] Task parameter: a strand runs no Action, so there is nothing to group into chunks (RFC 0013).` |
| No `LIST[LIST[INT]]` output with a `parameterSpace` | `steps[i] -> outputVariables[k] -> type` | `LIST[LIST[INT]] is not allowed for an output of a loop with a parameterSpace: each loop output is collected into a list over the strands, and EXPR allows two levels of list nesting (RFC 0013).` |
| No `LAST` output of a `while` loop with a `parameterSpace` | `steps[i] -> outputVariables[k] -> collect` | `LAST is not allowed for an output of a while loop with a parameterSpace: a strand whose first while is false has no LAST value, and a list over the strands cannot hold null. Use APPEND, or write the loop with until (RFC 0013).` |

`LIST[LIST[INT]]` is allowed for a loop variable, which is per strand, and for a loop
output of a loop without a `parameterSpace`. Missing `initial`,
`next`, or `value`, an unknown field (listing `initial` and `next`, or `collect`, `value`,
and `unit`), and an unknown type fail deserialization, as for an output variable, with
`loop variable` or `loop output` in the message. Names, dependencies, the body's shape, and
cycles are pass 6's, and the expressions pass 8's.

**A loop's `dependencies`** may not have an `environment:` entry, since a loop has no
Sessions (RFC 0011 `<Environment>`, after item 8; RFC 0013 `<StepLoop>`): `a loop's dependencies may not have an
'environment' entry: a loop has no Sessions. Put the entry on the body Steps that need the
Environment (RFC 0011).`, at `steps[i] -> dependencies[k]`. Its `dependsOn` and `step`
entries are allowed.

**Environment Templates.** `CONTROL_FLOW` applies to Job Templates only. Listing it in an
Environment Template is an error at `extensions`: `CONTROL_FLOW is not allowed in an
Environment Template; it applies to Job Templates only (RFC 0011).` The template's
environment's `enableIf` is RFC 0010's.

### Known to be enabled (`CONTROL_FLOW`)

RFC 0011 `<Environment>` item 3 has a Step's Environment selection applied only once the
Step's `enableIf` is `true`, so a check that would fail a Step for its Environments fails a
Step that runs. Before job creation, such a check is made only for a Step **known to be
enabled**: Template Schemas §7.6 rule 5 applied to the Step's `enableIf`, with the
`CONTROL_FLOW` scope (`Steps.*`, `Loop.*`, `RawLoop.*`) unknown; for a body Step, its loop's
`enableIf` must also be known to be `true`, and so must its `while` (the first iteration's,
with `Loop.*` unknown) if it has one: an `until` loop runs its first iteration. A Step without an `enableIf`, outside a loop, is known to be enabled.
`KnownEnableIfs::step_known_enabled` holds the answer for every Step template, in
`JobTemplate::step_templates()` order (body Steps included), and every check below reads it:

- pass 11: the error for a disabled entry that names an `ALWAYS` Environment, constraints 5
  and 6 for an entry's values, and constraint 7 (`check_required_parameters_supplied`);
- pass 8: the full check of an entry's values. For a Step not known to be enabled each value
  is a [value that may not be evaluated](#environment-parameter-scopes-env_params), since
  resolving and converting it is part of the Step's selection (RFC 0011 `<Environment>` item
  3, "Before Job creation");
- pass 8: whether a Job Environment's non-literal `default`s are deferred ("A Job
  Environment's values that may not be evaluated (CONTROL_FLOW)" above);
- pass 10: the single-wrap-layer rule;
- `check_environment_templates`: an entry that names nothing, a missing `required`
  Environment or an ambiguous name, the values, constraint 7, and the `ALWAYS` error;
- the combined host requirements as known before job creation (`host_requirements::check_known_combined_host_requirements`).

For any other Step these checks are left to job creation, which makes them when the Step's
selection is applied (see
[job-creation.md](job-creation.md#environment-selection-control_flow)). Without
`CONTROL_FLOW` every Step is known to be enabled, so nothing changes.

### Known gaps inherited from job parameters

Constraint validity is exactly the job parameter rule, including its gaps: the EXPR-type
job parameter definitions (`RANGE_EXPR` and the `LIST[...]` types) check `minLength`
against `maxLength`, `item` bounds, and `RANGE_EXPR` `minLength >= 1` only through their
`default`, so an output (or a job parameter) declaring `minLength: 5, maxLength: 1`
passes. Fixing that belongs in `expr_parameters.rs`, for both.

## Error Infrastructure

See [error-handling.md](error-handling.md) for details on `ValidationErrors`, `PathElement`,
and error formatting.

## Shared Helpers

### Regex Patterns

| Pattern | Purpose |
|---------|--------|
| `AMOUNT_CAP_RE` | Amount capability name: `[scope:]amount.name[.sub]` |
| `ATTR_CAP_RE` | Attribute capability name: `[scope:]attr.name[.sub]` |
| `ATTR_VALUE_RE` | Attribute value: `[A-Za-z_][A-Za-z0-9_-]*` |

### Constants

| Constant | Values |
|----------|--------|
| `STANDARD_AMOUNT_CAPABILITIES` | `amount.worker.vcpu`, `amount.worker.memory`, `amount.worker.gpu`, `amount.worker.gpu.memory`, `amount.worker.disk.scratch` |
| `STANDARD_ATTRIBUTE_CAPABILITIES` | `attr.worker.os.family`, `attr.worker.cpu.arch` |
| `RESERVED_SCOPES` | `worker`, `job`, `step`, `task` |

Note: Standard capability names include their `amount.` or `attr.` prefix.

### Utility Functions

- `check_capability_reserved_scope(name, standard, path, errors)` — Errors if non-standard
  capability uses a reserved scope
- `validate_env_var_name(name, path, errors)` — Non-empty, ≤256 chars, no leading digit,
  alphanumeric+underscore only
- `validate_environment_name(name, path, limits, errors)` — §4.1 `<EnvironmentName>`:
  non-empty, at most `max_env_name_len` characters, no control characters. Used for an
  Environment's `name` (pass 5) and the name an `environment:` entry gives (pass 11), so the
  messages match.
- `validate_parameter_name_length(name, path, limits, errors)` — a parameter definition's
  name of at most `max_identifier_len` characters: "name exceeds N characters." at the
  definition, where N is `max_identifier_len`. Used for a Job Template's
  `parameterDefinitions` (pass 6), an Environment Template's, with or without `ENV_PARAMS`,
  and an Environment's `envParameterDefinitions` (pass 11).
- `validate_identifier(value, what, path, limits, errors)` — §7.1 `<Identifier>` of at most
  `max_identifier_len` characters, for an Environment's `exclusiveGroup` and the keys of an
  `environment:` entry's `parameters` (pass 11): "'1x' is not a valid parameter name: it must
  match [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters (Template Schemas §7.1)."
- `check_list_length(len, max, path, errors)` — a list that, if provided, has 1 to `max`
  elements: "if provided, must contain at least one element." and "must not contain more
  than N elements." at the list, where N is `max`. Used by
  `validate_parameter_definitions` and for the `CONTROL_FLOW` lists of pass 12: a Step's
  `outputVariables`, `jobOutputDefinitions` (at most `max_job_output_count()`, the job
  parameter limit), and a loop's `variables` and `outputVariables`.
- `validate_parameter_definitions(defs, path, max, name, check, errors)` — a list of
  parameter definitions: at least one element, at most `max` (`check_list_length`), unique names ("duplicate
  parameter name: 'X'" at the definition), then `check` on each definition. Used for a Job
  Template's `parameterDefinitions` (pass 6), an Environment Template's
  `parameterDefinitions`, and an Environment's `envParameterDefinitions` (pass 11).
