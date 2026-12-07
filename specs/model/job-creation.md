# Job Creation Pipeline

The `create_job` module transforms parsed templates into instantiated jobs. This is the core
workflow: templates + user-provided parameter values → a `job::Job` ready for session execution.

## Public API

### merge_job_parameter_definitions

```rust
pub fn merge_job_parameter_definitions(
    job_template: &JobTemplate,
    environment_templates: &[EnvironmentTemplate],
) -> Result<Vec<MergedParameterDefinition>, ModelError>
```

Merges parameter definitions from environment templates (processed in order) then the job
template (last), per §1.2.1.

Environment templates and job templates share the same parameter namespace. This allows an
environment template to accept a parameter that defines, for example, which software
installation to provide, while the job template defines that parameter's default value for
the software the job needs. The merge rules accommodate this and similar use cases where
multiple templates collaborate on the same parameters.

Returns a list of `MergedParameterDefinition` entries, each containing the merged definition
and its source template.

**Merge rules:**
- All definitions of the same parameter must have the same type
- `allowedValues`: intersection (must be non-empty after intersection)
- `minLength`/`minValue`: takes the maximum (most restrictive)
- `maxLength`/`maxValue`: takes the minimum (most restrictive)
- PATH-specific: `objectType` and `dataFlow` must be identical across definitions
- Default value: last template to define one wins
- RANGE_EXPR `minLength`/`maxLength`: each definition's lengths keep the rule of the document that
  contains it (Template Schemas §1.2.1 and §2.10). Only the definitions whose document lists
  `ENV_PARAMS` constrain the value, both as written and in canonical form; a definition in any other
  document constrains no length, as before the extension. The merge keeps a second pair of bounds,
  merged from the `ENV_PARAMS` definitions only, for these checks, and the pair merged from every
  definition for the satisfiability check. With an EXPR-only Job Template declaring `minLength: 4`
  and an `ENV_PARAMS` Environment Template supplying the `default` `1-3:2`, the default is accepted;
  with the extensions swapped, it is rejected for its canonical form `1,3`.

Conflicts produce `ModelError::Compatibility` with details about which templates conflict.

### preprocess_job_parameters

```rust
pub fn preprocess_job_parameters(
    job_template: &JobTemplate,
    input_values: &JobParameterInputValues,
    environment_templates: &[EnvironmentTemplate],
    path_options: &PathParameterOptions<'_>,
) -> Result<JobParameterValues, ModelError>
```

Validates and coerces user-provided parameter values against merged definitions.

`PathParameterOptions` consolidates path-related options:

```rust
pub struct PathParameterOptions<'a> {
    pub job_template_dir: &'a Path,
    pub current_working_dir: &'a Path,
    pub allow_template_dir_walk_up: bool,
    pub path_format: PathFormat,
    pub allow_uri_path_values: bool,
}
```

**Pipeline:**
1. Merge parameter definitions from all templates
2. Check for extra (undefined) parameters in input
3. Fill defaults for missing parameters
4. Coerce values to target types
5. Validate PATH parameters (relative path resolution, URI handling)
6. Check constraints (allowedValues, min/max, length bounds)
7. Validate merged constraints across multiple definitions
8. Error on still-missing required parameters

**PATH handling** (Template Schemas §2.2; §2.12 applies the same rules to each `LIST[PATH]` element):
- User-provided relative paths joined to `current_working_dir` and lexically normalized (`.` removed,
  `..` applied, no symlink resolution). Absolute user-provided paths are kept as written, and a
  user-provided path may walk up out of `current_working_dir`.
- Default relative paths joined to `job_template_dir` and lexically normalized. An absolute default is
  an error.
- URI paths (`s3://`, `https://`) preserved as-is when EXPR extension is enabled and
  `allow_uri_path_values` is set; rejected otherwise. URIs are never joined.
- `allow_template_dir_walk_up` controls whether paths can traverse above `job_template_dir`. When `false`, a default is rejected unless its normalized form is `job_template_dir` itself or a descendant. Containment is checked per path component, not by raw string prefix. When `true`, absolute and escaping defaults are accepted.
- `LIST[PATH]` errors name the element in the same `item[i]` form `check_constraints` uses
  (`The default value of LIST[PATH] parameter P at item[1] is an absolute path. ...`), and every bad
  element is reported, not just the first.
- Lexical normalization follows the path format: under `PathFormat::Windows` both `/` and `\` separate
  components; under POSIX only `/` does, and a backslash is an ordinary filename character.
  As in `posixpath.normpath` and `ntpath.normpath`, a `..` at the root of a rooted path is dropped,
  while a relative result keeps each `..` that has no earlier component to cancel, and a relative
  result with no components is `.`. A Windows drive-relative result (`C:x`) keeps its drive and is
  otherwise relative, so `C:a\..` gives `C:` and `C:a\..\..\x` gives `C:..\x`. For example, with a
  `current_working_dir` of `.`, the submitted values `.`, `sub/..`, `../x`, and `a/../../x` give `.`,
  `.`, `../x`, and `../x`. An empty `current_working_dir` leaves a relative submitted value as
  written.
- `allowedValues`, `minLength`, and `maxLength` (and `item.*` for `LIST[PATH]`) are checked at two
  stages (Template Schemas §2.2, §2.12). Template validation checks a default as written. Job
  creation checks the joined value, for submitted values and defaults alike, because the join is done
  by the submitting client and the job may be created elsewhere from the joined values. A relative
  default therefore passes both only if `allowedValues` contains both the default as written and its
  joined path. `preprocess_job_parameters` checks every merged parameter, including those contributed
  only by environment templates; `create_job` re-checks the job template's own parameters.

**Value coercion:**
- `coerce_from_str` — Parses string input (CLI): numeric parsing that ignores white space
  around the number (Template Schemas §7.5; see [parameters.md](parameters.md#value-coercion)),
  boolean aliases (`yes`/`no`/`on`/`off`/`1`/`0`), JSON list parsing for list types
- `coerce_to_job_parameter_type` — Validates typed input (library): type compatibility, numeric
  widening (int → float), and for `LIST[INT]`, `LIST[FLOAT]` and `LIST[LIST[INT]]` element-by-element
  coercion through the same rule as JSON text (see [parameters.md](parameters.md#value-coercion))

**Round trip:** a value `preprocess_job_parameters` returns should be a value it accepts as input.
Both its input and output types are public, so a caller can hand its output straight back to it.
`create_job` re-runs `check_constraints` over each value it is given, before anything else, which
holds for every caller. A RANGE_EXPR value reaches it as a `range_expr`, whose spelling as
submitted is gone, so the re-check tests only its canonical form, and only against the lengths of a
template that lists `ENV_PARAMS`; `preprocess_job_parameters` has already checked the value as
written and in canonical form against the same lengths. For a RANGE_EXPR Job Parameter in a template
that does not list `ENV_PARAMS`, neither pass enforces length bounds, as before the extension.

For `PATH` this holds because both passes check constraints against the same resolved value: the
first pass joins a relative default and checks the joined path, and the second pass receives that
absolute path as a submitted value, leaves it as written, and checks it again. Earlier, the first pass
skipped the check for defaults, so a relative default under a `maxLength` passed the first pass and
failed the second.

For lists it holds by construction, because **a job parameter stores a path as a string.** A path is
context-sensitive: the same value does not denote the same file on a Windows submitter and a Linux
worker, and job parameters are settled before there is a host to ask. OpenJD keeps paths POSIX until
template evaluation on the host -- every `with_path_format` call in this crate passes
`PathFormat::Posix`, and `openjd-sessions` passes `PathFormat::host()` -- and stores `PATH` and
`LIST[PATH]` parameter values as strings. `build_symbol_table` does not bind `Param.*` for those two
types at all, for the same reason.

So a `LIST[PATH]` value is an `ExprValue::ListString` at every length, and `ExprValue::ListPath`, which
carries a `PathFormat`, is not a shape a stored parameter value has. It is refused as input at any
length. An empty list is where that could drift, having no elements to infer a variant from:
`coerce_json_to_job_parameter_type` types it from a hint, and the hint must name `STRING`, the variant
the coerced elements produce, rather than the declared `PATH`. Passing `PATH` gave the empty case a
`ListPath` that `openjd-sessions::build_symbol_table` then dropped, leaving `Param.<name>` unbound at
session scope (issue #387). That was issue #389.

### build_symbol_table

```rust
pub fn build_symbol_table(
    params: &JobParameterValues,
) -> Result<SymbolTable, ModelError>
```

Builds a `SymbolTable` with `Param.*` and `RawParam.*` entries from processed parameter
values. Returns `Result` because symbol table insertion can fail.

PATH types are stored as `Unresolved(PATH)` since the source path format may differ
from the host path format — the value must be preserved exactly as a string until path
mapping is applied at session time. `RawParam.*` for PATH types is forced to STRING.

### create_job

```rust
pub fn create_job(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
) -> Result<job::Job, ModelError>

pub fn create_job_with_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
) -> Result<job::Job, ModelError>
```

Full template instantiation pipeline. `create_job` is
`create_job_with_environment_templates` with no attached Environment Templates; both return
the Job, report no warnings, and run every stage below, including [the §7.4.1
steps](#environments-and-their-values-env_params). A loop (`CONTROL_FLOW`, RFC 0013) becomes a
`job::Loop` in `job::Job::loops`, bound with the Steps in dependency order, and its body Steps
are not evaluated (see [Loops](#loops-control_flow-rfc-0013) below); the rest of this section
is about the top-level Steps. Environment templates should already be
merged into `job_parameter_values` via `preprocess_job_parameters` before calling this
function. `ctx` carries the model profile and the `CallerLimits` that apply to this job
instance (it has no path policy: every TEMPLATE-scope field evaluates with POSIX semantics,
Expression Language §1.2.1). Its revision must match the template's and its extensions must cover every extension the
template declares — enforced with a `Compatibility` error, since a
context enabling fewer extensions would make every downstream
evaluation ambiguous (template defect vs context artifact). Enabling
more extensions is allowed, as is layering caller policy on top (e.g.
stricter queue-level limits via `with_caller_limits`). The Job's `extensions` are left as the
Job Template declared them, whatever `ctx` or the attachments list: an extension applies to the
document that lists it (Template Schemas §1.2 item 3).

Every expression evaluation this stage performs — the job name, host
requirement values, parameter-space ranges, `let` bindings, and the
carried-forward checks below — runs under the caller's evaluation budgets
(`CallerLimits::max_eval_memory_bytes` / `max_eval_operations`,
defaults: the Expression Language spec's 100 MB / 10 M), the same
budgets template validation and the session runtime apply.

Before any Step, job creation checks the context and the Job Parameter values, resolves the
Job name, builds the symbol tables, and runs the Job Environments' carried-forward checks. Then
each Step in turn is instantiated, its Environments are decided by §7.4.1 steps 2–7 (see
[Environments and their values](#environments-and-their-values-env_params)), and it is
finished, which drops its template scope before the next Step's is built.

1. Build symbol table from parameter values
2. Resolve template-scope fields:
   - Job name (evaluate FormatString). The resolved name is checked against §1.1.1:
     length vs `max_job_name_len`, non-empty, and no Cc control characters. Decode
     already rejects an empty literal name, control characters in the name's literal
     text (verbatim in every resolution), and a fully static name resolving to an
     empty or control-character-bearing value — what remains only knowable here is
     an emptiness or control character *introduced by an interpolated value*.
   - Step names
   - Host requirement names. Each amount and attribute `name` is `@fmtstring`
     (§3.3.1 / §3.3.2) and resolves with target type `string`
     (`resolve_capability_name`). The resolved name is checked against
     §3.3.1.1 / §3.3.2.1 — at most 100 characters, the capability name pattern,
     and the reserved scopes — through `helpers::check_capability_name`, the check
     decode applies to a literal name and pass 8 to a fully static one, so the
     wording matches. The resolved names are then checked for uniqueness within
     `amounts` and within `attributes`, case-insensitively
     (`check_resolved_names_unique`, §3.3), and the resolved name is what the
     standard-capability value checks below and the job use. Decode can only
     check a name it knows — a literal, or one that is fully static — so a name
     depending on a job parameter is first checked here.
   - Host requirement values (amounts min/max, attribute values). Resolved amount bounds
     must be finite `f64` values; non-numeric, NaN, and infinite results are rejected.
     White space around the number is ignored (Template Schemas §7.5), in a whole-field
     expression's `float?` coercion and in a multi-segment string alike.
     Resolved `attributes[].anyOf` / `.allOf` elements are re-checked against
     `<AttributeCapabilityValue>` (§3.3.2.2) via
     `capabilities::validate_attribute_capability_value`, because decode skips that check
     when the element is a format string. Errors are reported at
     `steps[i] -> hostRequirements -> attributes[j] -> anyOf[k]` so they read like the
     decode-time error for a literal value; for an `anyOf` written as one expression
     (ENV_PARAMS), which has no elements in the template, at `... -> anyOf` with a
     `list element k:` prefix, as template validation reports a static result. Only the first failing `anyOf`/`allOf` group on
     the first failing attribute is reported; decode accumulates every violation instead.
     The amount bound constraints (`min` non-negative, `max` positive, `min <= max`) are
     re-applied on the resolved value by `check_resolved_amount_bounds`, and the
     `chunks.defaultTaskCount` / `targetRuntimeSeconds` minimums are re-applied by
     `resolve_parameter_space` — see [validation.md](validation.md). Chunks fields
     resolve single whole-field expressions with the target type Expression Language
     §1.3.2 derives from the schema: `int` for the required `defaultTaskCount`
     (so `{{ 4.0 }}` coerces to 4) and `int?` for the optional
     `targetRuntimeSeconds` (a whole-field `null` means the field is omitted);
     multi-segment strings concatenate and parse with surrounding whitespace
     tolerated. Both forms ignore the same white space, since string-to-`int`
     coercion trims it too (see `specs/expr/values.md` § from_str_coerce).
   - Parameter space ranges (evaluate range expressions, resolve FormatString ranges).
     A format string element of a range list resolves through one helper
     (`resolve_list_item`) for every task parameter type, with the target from
     `TaskParameterType::range_list_item_target`. Template validation types the
     element with the same target (for STRING and PATH through
     `string_list_item_target`, which that function returns for them).

     STRING and PATH elements are always list items (Expression Language §1.3.2),
     with the target `string? | list[string]`. INT, CHUNK[INT] and FLOAT elements are
     list items when the template enables EXPR, with `int? | list[int]` and
     `float? | int | list[float]`. Whether EXPR is enabled is read from the template,
     as template validation reads it, not from the `create_job` context, which may
     enable extensions the template does not declare. A whole-field list-item expression drops the
     element when it is `null`, and flattens a list inline, one range element per
     member, mixable with literal elements. A range emptied by drops is rejected
     (`Task parameter '<name>' range has no elements after resolution`), since the
     ≥1-element rule was checked on the list as written, at decode. For the same
     reason the 1024-element limit is checked again on the resolved list, so a list
     that flattens past it fails (`Task parameter '<name>' range exceeds 1024
     elements (<n> elements)`). Resolution stops at the first element that takes the
     list past the limit, before a flattened element's members are copied, so `<n>`
     counts the elements resolved up to and including that one, not the whole list.
     The work for a single element is bounded by the evaluation budgets, and a
     `range_expr` that coerces to `list[int]` by the expression engine's cap of 10
     million members. A `range_expr` past that cap fails with the generic coercion
     error (`Cannot coerce range_expr to int | list[int] | nulltype`): coercion to a
     union target reports no member's own diagnostic (see `ExprValue::coerce`), so
     the cap's message is not shown. Attribute `anyOf`/`allOf` values get the same
     list-item treatment, with their §3.3.2 maximum of 50 values
     applied the same way to the list form: resolution stops at the element that
     takes the list past 50 ("attribute 'X' of Step 'S' has more than 50 anyOf values
     after resolution, exceeding the maximum of 50 (Template Schemas §3.3.2)"). The
     expression form (ENV_PARAMS) resolves as one value and is checked after, with
     the count ("... has 51 anyOf values after resolution ..."). An empty list is
     "attribute 'X' of Step 'S' has no anyOf values after resolution. An empty list is
     not allowed (Template Schemas §3.3.2)", followed, when the requirements' document
     lists ENV_PARAMS, by a hint that an expression resolving to `null` has no
     requirement.

     With `CONTROL_FLOW` two of these rules are relaxed, both decided in
     `ranges::RangeRules`. A list literal emptied by drops or empty lists is not an
     error: the result follows the rules for a format-string range and may be empty
     (RFC 0011 §Empty parameter spaces). The 1024-element limit applies only to a
     list literal's items as written, which the structure pass checks, and not to
     resolved values (RFC 0011 §Range length), so neither a flattened list nor a
     whole-field list expression is capped.

     Without EXPR an INT, CHUNK[INT] or FLOAT element is the base 2023-09
     `<TaskParameterStringValue>` and resolves to a string. A base format string
     only interpolates value references, so it cannot produce `null` or a list, and
     the string form ignores white space around the number, as an `<intstring>` or
     `<floatstring>` does (Template Schemas §7.5). The same is true with EXPR of any
     format string that is not a single whole-field `{{...}}`: literal text around
     its expressions, two or more expressions (`{{ Param.A }}{{ Param.B }}`), or no
     expressions (a literal FLOAT string such as `"02.50"`). A string is interpreted
     for the element type. In these messages and the ones below, `<k>` is the
     element's index in the list as written. (The STRING and PATH per-element length
     and empty-value checks in `resolve_string_range` count the resolved list
     instead, after flattening.)
     - INT and CHUNK[INT]: trimmed, then parsed as an `i64` (Rust's integer syntax:
       an optional sign and ASCII digits). Otherwise job creation fails with `Task
       parameter '<name>' range[<k>]: value '<resolved>' is not an integer`, or `...
       is out of range for a 64-bit integer` for an integer that does not fit.
     - FLOAT: trimmed, and must parse as a finite `f64`, or job creation fails with
       `Task parameter '<name>' range[<k>]: value '<resolved>' is not a number` or
       `... is not finite`. The text is kept as the `<floatstring>` spelling (§7.5).

     For a whole-field list-item expression the target's coercion applies
     (Expression Language §1.2.3), as for the chunks fields above: `{{ 3.0 }}` is 3
     in an INT range, a STRING job parameter `"7"` or `" 7 "` is 7 (coercion ignores
     white space around the number, so the element gives the value it gives without
     EXPR), and a value that cannot coerce, such as a STRING `"abc"` or `"\u200b7"`
     (U+200B is not white space), or a `list[string]` with a
     non-numeric member (`["a"]`; `["1", "2"]` coerces member by member to `[1, 2]`),
     fails with the coercion error, for example `Task parameter '<name>' range[<k>]: Cannot
     coerce string to int | list[int] | nulltype`, followed by the expression and
     its caret. Evaluation errors in INT, CHUNK[INT] and FLOAT elements are reported
     the same way. CHUNK[INT] then applies its value bound to the resolved list.

     A FLOAT element's target accepts `int` so that an integer renders as written:
     an INT job parameter `10` gives the task parameter value `10`, as the
     `<floatstring>` `"10"` would, not `10.0`. A float keeps the spelling it carries,
     alone or as a list member, when that spelling differs from what `format_float`
     gives (an equal one renders the same, and is not stored): a FLOAT job parameter
     given as `2.50` renders `2.50`, and so does `{{ [Param.F] }}` as an element. The
     float members of a whole-field range expression's list go through the same rule
     (`float_range_value`), so `"{{ [Param.F] }}"` also renders `2.50` and
     `"{{ Param.Floats }}"` gives the same tasks as `["{{ Param.Floats }}"]` (Expression
     Language §1.3.4); its integer members are converted to float, as a list member's
     are. A spelling that is not a number, which only an API caller's `Float64` can
     carry, fails in both forms: `Task parameter '<name>' range[<k>]: value '<text>' is
     not a number` for a list element, and `Task parameter '<name>' range expression
     element <i>: ...` for the whole-field form, where `<i>` is the member's index in
     the evaluated list. A float with no spelling, such as a computed one or an
     integer list member converted to float, renders through `format_float`:
     `{{ Param.Ints }}` with `[3, 4]` gives `3.0` and `4.0`. A STRING value that is an integer coerces to `int`
     first (Expression Language §1.2.3 prefers `int` for a string), so it renders as
     that integer: `"+5"` renders `5`, where the same text as a `<floatstring>`, or
     as the element without EXPR, keeps its sign and renders `+5`. A decimal string
     keeps its spelling either way (`"+2.5"` renders `+2.5`).

     The §3.4.2 limit of 1024 characters after resolution is not applied to INT or
     FLOAT elements, only to STRING and PATH ones. An INT element only has to parse,
     and a FLOAT element longer than the limit keeps its value but not its text
     (see `float_range_value`). The reference implementation applies no limit to
     an element that parses as a number either. It does apply the limit to one that
     does not, which openjd-rs rejects at any length.

     **Divergence from the Python reference:** openjd-model-for-python 0.14 does
     not apply §1.3.2 to range list elements of any type, with or without EXPR. It
     resolves each element to a string, so a `null` becomes an empty element and a
     list becomes its display text (`["b", "c"]`) instead of being dropped or
     flattened, and there is no coercion: with EXPR, Python renders a STRING
     value `"+5"` in a FLOAT element as `+5` where openjd-rs renders `5`. It converts a
     resolved INT or CHUNK[INT] element with Python's `int()`, which accepts
     underscores (`1_10` is 110), non-ASCII decimal digits (`١٠` and fullwidth
     `７`), and integers of any size, all of which openjd-rs rejects. The same
     applies to a literal `<intstring>` element, which openjd-rs rejects at decode
     with `Cannot parse '1_10' as integer`. When `int()` fails, Python keeps the
     text, if at most 1024 characters, as the value of an INT or CHUNK[INT] task
     parameter (`abc`, `2.5`); iterating a CHUNK[INT] parameter space then raises an
     uncaught `ValueError`. §3.4.1.1 requires a base-10
     integer, so openjd-rs rejects a resolved value like these at job creation and
     a literal one at decode. Python reads a FLOAT element with `float()`, which
     likewise accepts underscores (`1_0.5`) and non-ASCII digits, as well as `inf`,
     `nan` and `1e999`, which Python keeps as task parameter values (with EXPR, the
     task then fails when it references the value). §3.4.1.2 requires a base-10
     floating point value, and openjd-rs requires a finite one (as Expression
     Language §1.3.4 does with EXPR), so it rejects such a FLOAT element, literal or
     resolved, at job creation (a literal `<floatstring>` is not parsed at decode). Python's template validation also does no static
     typing of these elements (see [validation.md](validation.md)).
   - **Empty and discarded host requirements (ENV_PARAMS, Template Schemas §3.3).** When
     the requirements' document lists ENV_PARAMS (for a Step's own, the Job Template;
     an Environment's always does), a requirement that resolves to nothing is discarded
     instead of rejected: an amount whose `min` and `max` both resolve to `null`, and an
     attribute whose `anyOf` and `allOf` both resolve to `null`, which only the expression
     form can. That form resolves with the target type `list[string]?`, and a list result is
     checked as the list form is (§3.3.2, §3.3.2.1), so `[]` is an error. A list form whose
     items all resolve to `null` is left empty, which is an error, not a discard. An `anyOf` or `allOf` (either form) that fails to resolve on a Step's own
     requirements is a `FormatStringError` whose message starts with the field's path
     (`steps[i] -> hostRequirements -> attributes[j] -> anyOf: ...`); an Environment's is
     reported at that path. The capability names are resolved and checked first, so a discarded
     requirement's name must still be valid; the duplicate-name check then applies to the
     requirements left. Empty `amounts` and `attributes` lists become `None`, and a
     `hostRequirements` with nothing left becomes `None` on `job::Step`, which means no
     requirements (§3.3 item 4). Each discarded requirement is returned as a
     `DiscardedHostRequirement` in `job::Step::discarded_host_requirements`, the Step's own
     first. Without ENV_PARAMS nothing is discarded: an amount with no bound left is
     "must have at least one of min or max after resolution.", and the shape of the
     result is unchanged.
   - Step-level let bindings (template scope; a failure is reported at
     `steps[i] -> let[j]` — see the carried-forward checks below)
3. With EXPR extension: inject `Job.Name` (before step instantiation) and `Step.Name` (per
   step) into the symbol table, and with ENV_PARAMS `Job.EnvNames`. `Job.EnvNames` (Template
   Schemas §7.3.1) is a `list[string]` of the names of the Environments of the Job, in the
   Job's Environment order, whatever their `activation`; a shared name repeats, and Step
   Environments are not listed. The attachments are known before anything else (§7.4.1), so it
   is concrete before any TEMPLATE-scope expression, including a Step's `let`. A Job
   Environment's carried-forward checks (item 5) are given it only when the Environment's
   fields read it, so the checks of Environments that do not read it cost the same however many
   Job Environments there are. Each Environment that reads it is checked with, and keeps in its
   `resolved_symtab`, the whole list. It is not in the scope of the Job name or of an
   Environment parameter `default`.
4. Carry forward session/task-scope fields as FormatString (plus action
   `timeout`/`notifyPeriodInSeconds`, which validate in template scope but
   resolve on the worker). A SimpleAction step (§8) is desugared here via
   `StepTemplate::resolve_syntax_sugar` — infallible, since the sugar's
   `script` is already a parsed `FormatString` — so the job's `Step` always
   carries a full `StepScript`.
5. Run the resolved-value checks on the carried-forward fields
   (next section) — job environments first, then each step as it is
   instantiated, then each attached Environment — accumulating every
   failure into one collection that is reported once, with the errors
   of the §7.4.1 steps (see [Error order](#error-order))
6. Convert environments from template to job types
7. Build step dependency list from the template's Step entries only: `dependsOn`, and its
   ENV_PARAMS synonym `step` (§3.2 item 2), each a `job::StepDependency` with `dependsOn`.
   An `environment:` entry (ENV_PARAMS) does not delay scheduling (§3.2
   item 3), so it is dropped, and a list left empty by the filter becomes
   `None`.
8. After the step's `let` bindings, take §7.4.1 steps 2–7 for the Step (step 7 without its
   single-layer rule), over the attachments and the Job Environments alike (see [Environments and their
   values](#environments-and-their-values-env_params)). Errors are filed by §7.4.1 step (see
   [Error order](#error-order))
9. Attach the resolved symbol table to the step, after step 6
10. Once every Step is decided, check the single-layer rule of §7.4.1 step 7, take step 8, and
    build the combined Job (see [The
    result](#the-result)), with the attached Environment Templates (possibly none)
11. With `CONTROL_FLOW` (RFC 0011, RFC 0012): copy each Step's `outputVariables` onto
   `job::Step::output_variables` as `job::OutputVariable` values, work out each
   Step's Environment selection (steps 8 and 10, for every Step whatever its
   `enableIf`), and bind each Step as far as the values concrete at job creation
   allow, in dependency order. This replaces the per-Step parts of steps 2, 5, 8 and 9
   above (host requirements, ranges, step `let`, each Step's checks, and its symbol
   table); the job name and the Job Environments are resolved and checked as without
   `CONTROL_FLOW`.
   See [Environment selection](#environment-selection-control_flow) and
   [Step input binding](#step-input-binding-control_flow) below.
12. With `CONTROL_FLOW`, after the Steps: store each `jobOutputDefinitions` entry in
    `job::Job::outputs`, and evaluate each one whose `Steps.*` inputs are concrete given
    the Steps just built (none; a skipped Step's `null`s; `TaskParam` of a Step whose
    Tasks are known, bound or not). A job output that fails fails `create_job`, every
    such failure reported together in template order. The rest stay pending. See
    [job-outputs.md](job-outputs.md).

#### Resolved-value checks on carried-forward fields

Of the spec's three processing stages (Template Schemas §7.4: template
validation, job creation, task execution on the worker host), job
creation is the first at which job parameters have real values. The
session/task-scope format strings it carries forward unresolved —
action `command`/`args`, environment `variables` values, embedded-file
`data` — and the template-scope action fields that also resolve on the
worker — `timeout`, cancelation `notifyPeriodInSeconds` and deferred
`mode` — are statically evaluated against a **check symbol table**,
and exactly the resolved-value checks pass 8 applies to those fields
re-run on the result:

| Field | Constraint |
|---|---|
| environment `variables` values | resolved-length bound vs 2048 (§4.4.2, spec-mandated, always on) |
| action `command`, each `args[*]` entry | bound vs `CallerLimits::max_resolved_arg_len`, if set |
| embedded file `data` | bound vs `CallerLimits::max_resolved_data_len`, if set |
| action `timeout` (FB1) | coerced integer > 0; `null` = unset (spec-mandated) |
| cancelation `notifyPeriodInSeconds` (FB1) | coerced integer > 0, ≤ 600; `null` = unset (spec-mandated) |
| deferred cancelation `mode` (FB1) | `TERMINATE` / `NOTIFY_THEN_TERMINATE`; `null` = unset (spec-mandated) |

The last three rows run through the same helper pass 8 uses
(`validate_action_timing_fs`, with `TIMEOUT_CONSTRAINT`,
`NOTIFY_PERIOD_CONSTRAINT`, and `ResolvedConstraint::CancelationMode`),
so `timeout: "{{ Param.T }}"` submitted with `T = 0` fails here with
pass 8's `timeout must be > 0.` instead of on the worker. They evaluate
against the **template-scope** table pass 8 uses for them, with real
values: concrete non-PATH `Param.*`, `RawParam.*`, `Job.Name`, and — for
a step script or step environment — `Step.Name` and the step-level
`let` bindings. On the RFC 0008 wrap hooks the `WrappedAction.*` scope
is seeded unresolved on top, exactly as at pass 8, so round-trip
forwarding (`timeout: "{{ WrappedAction.Timeout }}"`) passes. Every
action is covered: step `onRun`, and environment `onEnter`/`onExit`
plus the three wrap hooks.

At template validation every `Param.*` is unresolved and contributes 0
to the lower bound; here the parameters are bound to real values, so a
violation that depends only on parameter values —
`args: ["{{ 'A' * Param.N }}"]` submitted with a huge `N` — becomes
decidable and fails at submission instead of on every worker (task
execution remains the enforcement boundary). The
walk covers step scripts (`onRun` + embedded files), step environments,
job environments, and the Environment of each attached Environment
Template — including the RFC 0008 wrap hooks, with their
`WrappedAction.*` scopes seeded unresolved, exactly as in pass 8.

An attached Environment is checked as a Job Environment is, under its
own document's context: its Environment Template's profile, so the
extensions that document lists (Template Schemas §1.2 item 3), with the
caller's limits. Template Schemas §7.4 lists every document of the
submission and the Job Parameter values as known at job creation, so a
check that reads only those is made there (§7.6 rule 6), whatever
extensions the Job Template lists: `timeout: "{{ Param.Wait }}"` in an
attachment that lists `FEATURE_BUNDLE_1`, submitted with `Wait = 0`,
fails with `<document> -> environment -> script -> actions -> onEnter ->
timeout:` / `timeout must be > 0.`, where `<document>` is the
attachment's label or `EnvironmentTemplate[i]`. Its base table is
the merged Job Parameters and `Job.Name`, with `Job.EnvNames` only when
a field it checks reads it, as for a Job Environment; its `let`
bindings are evaluated when its own document lists `EXPR`. Before the
Job is created, `check_environment_templates` makes none of these
checks: no Job Parameter value is known, and an error that some value
would avoid must not be reported then (§7.6 rule 6). Template
validation of the Environment Template makes pass 8's checks, with
every `Param.*` unresolved, so it does not report a value that fails
only for the values a parameter's own constraints allow, such as a
`timeout` from an INT parameter whose `allowedValues` is `[0]`, which
§7.6 rule 6 permits (it says an implementation should, not must,
report such an error); job creation reports it.

The check symbol tables mirror what the session runtime binds at run
time, with everything only a session can know left `Unresolved`:

- **Task scope** (step scripts): concrete `Param.*` / `RawParam.*` /
  `Job.Name` / `Step.Name` / step-level `let` bindings; `Unresolved`
  `Session.*`, PATH `Param.*`, `Task.Param.*` / `Task.RawParam.*`
  (typed by `TaskParameterType::expr_type` / `raw_expr_type`, as in
  template validation's task scope), `Task.File.*`. Script-level `let` bindings are evaluated into the
  table (this subsumes the type check job creation has always run on
  them: a binding that fails with the real parameter values fails
  here, deterministically, rather than in every session).
- **Session scope** (job and step environments): as above minus
  `Task.*`, plus this environment's `Env.File.*` and (ENV_PARAMS) its
  `Env.Param.*` / `Env.RawParam.*` (all `Unresolved`, since a Session
  binds them when it enters the environment), and its script-level `let`
  bindings evaluated in.
  An environment `let` binding that fails to evaluate fails job
  creation, under the same error policy as every other evaluation this
  stage performs (see below): the bindings only evaluate when the
  context profile enables EXPR, their expressions already type-checked
  at pass 8 with everything unresolved, so a failure here comes from
  the real parameter values and would deterministically recur in every
  session that enters the environment.
- **`Steps.*`** (`CONTROL_FLOW` only; RFC 0011): both tables of a Step,
  and those of its Step Environments, also hold the `Steps.*` symbols of
  the Step's direct dependencies: the concrete value for each symbol its
  materialization groups read that is concrete, and an `Unresolved` value
  of its RFC type for every other, seeded by `add_control_flow_scope`
  exactly as pass 8 seeds them (see `specs/model/validation.md` § The
  `Steps.*` scope; it keeps a key the table already holds). For a body Step
  instance (RFC 0013), the tables also hold the iteration's concrete
  `Loop.*` values, and, in the host-scope tables, an `Unresolved` path for a
  path-typed `Loop.<V>`, whose concrete form is `RawLoop.<V>`. Without
  them, every script that reads `Steps.*` would fail here with `Undefined
  variable`, so a template that passes `openjd check` would fail
  `create_job`. The template-scope table that the carried-forward
  `timeout` / `cancelation` fields resolve against gets the same symbols
  with path types only in their `Raw` forms, as at pass 8. Job
  Environments get none. The placeholders are added to clones of the
  Step's symbol table, and no `Steps.*` value goes into `resolved_symtab`:
  `attach_step_inputs` adds the ones a Step's Tasks read.

**`let` bindings.** Every `let` block job creation evaluates —
step-level (template scope, `HostContext::None`), step-script and
environment script-level (`HostContext::Unresolved`) — goes through
`check_carried_forward_let_bindings`, which calls the same per-binding
evaluation helper pass 8 uses (`evaluate_let_binding`). Each binding is
**parsed under the context's profile** — the same profile pass 8
parsed it with, never the latest profile, so syntax the profile does
not enable is refused here exactly as at template validation (and a
crate upgrade cannot make job creation accept what pass 8 refused, or
vice versa) — then evaluated under `PathFormat::Posix` with the
caller's budgets (in the host-scope blocks, whose library is
`HostContext::Unresolved`, `path()` on a literal is `unresolved[path]`
instead, and step-level bindings holding a path are bound unresolved; see
[validation.md § Path Format](validation.md#path-format)). A failure is a check failure like any other: reported
at the binding's path — `steps[i] -> let[j]`,
`steps[i] -> script -> let[j]`,
`steps[i] -> stepEnvironments[k] -> script -> let[j]`,
`jobEnvironments[k] -> script -> let[j]`,
`<document> -> environment -> script -> let[j]` for an attached
Environment, or for a SimpleAction
`steps[i] -> <kind> -> let[j]` — with pass 8's message
`Invalid expression in let binding '<name>': <error>` and the caret
aligned to the full `name = expr` binding string, as pass 8 and the
run-time path align it. **Continuation:** as at pass 8, the failed name
is bound `Unresolved(ANY)` and the scope's remaining bindings and
checks still run — a later binding or format string referencing it
evaluates to `Unresolved` instead of cascading `Undefined variable`
errors, and the scope's unrelated violations are still reported. A
failed **step-level** binding additionally makes the step
uninstantiable (host requirements and the parameter space are resolved
for real and need its value), so those two are skipped for that step —
its carried-forward checks, and every later step's, still run, and job
creation fails with the aggregate. Structural checks (names,
duplicates, shadowing, self-reference, count) are template
validation's job and are not repeated; structurally malformed bindings
— no `=`, empty name, empty expression — are skipped rather than
reported: pass 8 rejects all three at decode, so they cannot reach a
template that came through `decode_job_template`, and a hand-built
`JobTemplate` that bypassed decode still fails on them at run time.
The public `evaluate_let_bindings` (below) is the run-time entry point
used by `openjd-sessions` and `openjd-for-js`; the check symtabs do not
use it.

Failures are `ModelError::ModelValidation` at the same field paths
pass 8 uses, e.g.
`steps[0] -> script -> actions -> onRun -> args[0]:` /
`resolves to at least 100000 characters, exceeding the maximum of 1024.`
For a SimpleAction step (§8) the checks run on the desugared
`StepScript` — the same form pass 8 validated — and the paths are
re-rooted onto the field the author wrote through the same
`SimpleActionKind::remap_desugared_path` table pass 8 uses
(`steps[0] -> bash -> script`, `steps[0] -> cmd -> args[1]`,
`steps[0] -> bash -> timeout`, `steps[0] -> bash -> let[0]`, …; see
`specs/model/validation.md` § Reporting on desugared forms). No
diagnostic from this stage names a synthesized node.

**Aggregation.** Like pass 8, job creation reports every check failure
in the template at once: one `ValidationErrors` collection is threaded
through the job environments, every step and the attached Environments and converted to a single
`ModelError::ModelValidation`
once, together with the errors of the §7.4.1 steps and before them, as the
Validation key of [Error order](#error-order) says; the caller-limit
task-count and size checks come after them. The order is pass 8's order — deterministic
except within one environment's `variables`, which is a `HashMap` and
iterates in arbitrary order (shared with pass 8): `jobEnvironments` in template order, then each step in template
order — its step-level `let`, its script (`let`, `onRun`
`command`/`args`, `timeout`/`cancelation`, embedded-file `data`), then
its `stepEnvironments` in order (`let`, `variables`, every action's
`command`/`args`, every action's `timeout`/`cancelation`, embedded-file
`data`), then each attached Environment, in the scheduler's order, as a
Job Environment. **Non-check failures are reported alone.** The job name and
parameter constraints are checked before any check failure is
collected, and the caller task-count / size caps are reported only when
no error at all was found, after every §7.4.1 step, so a cap is never
reported together with a check failure. (This paragraph describes a
template without `CONTROL_FLOW`. With it, the per-Step task-count cap is checked
in each Step's Task enumeration group and aborts alone, discarding check
failures collected from Steps bound earlier, and the size caps are checked
after binding; see [Step input binding](#step-input-binding-control_flow).) Resolving a step's host
requirements or parameter space for real (a value that cannot coerce,
a duplicate resolved capability name, an association length mismatch,
…) aborts immediately, discarding any check failures collected from
earlier scopes. These leave the job unconstructible
rather than describing a defect in a carried-forward field, and they
are reported with their own (pre-existing) error kinds and formats.

**Task-count limit.** With `CallerLimits::max_task_count` set, each
step's task count is `StepParameterSpaceIterator::len` with a chunk
override of 1 (so a `CHUNK[INT]` parameter counts values, not chunks),
and a step without a parameter space counts 1. Each count is an exact
`u64` on every target, including wasm32, where a `usize` could not
count `"1-5000000000"`. The counts are summed in `u128`, so the total
cannot overflow, and a total above the limit fails with
`Total task count (<total>) exceeds caller limit of <limit>.`

**Error policy.** Evaluation/parse errors are reported exactly as in
pass 8. `create_job` requires a context whose revision matches the
template's and whose extensions cover everything the template declares
(a `Compatibility` error otherwise — see `create_job`'s docs), so an
evaluation error at this stage cannot be a context artifact: it is
either a template defect pass 8 missed or a deterministic
value-dependent failure that every session resolving the field would
hit. Both are worth failing at submission. That disjunction being
exhaustive additionally depends on the evaluator propagating
`Unresolved` without error through every operator — this stage
evaluates under a symbol state no other stage sees (`Param.*` concrete,
`Task.*`/`Session.*` unresolved), so an operator that hard-errors on a
partially-resolved input turns a valid template into a submission
failure (as `eval_listcomp`'s concrete-iterable filter path once did —
see ListComp in `specs/expr/evaluator.md`). Budget exceedances
(`MemoryLimitExceeded` / `OperationLimitExceeded`) are reported like
any other error; the evaluator guarantees they propagate out of every
construct that absorbs errors under an unresolved operand — an
unresolved-test conditional whose other branch succeeds, and `and`/`or`
operands past an unresolved one that may pass evaluation on (a value error
there is absorbed — run time may select the other branch or short-circuit —
but the budget was spent in this evaluation regardless; operands after an
unresolved one that always decides, such as `Task.Param.I or …`, are not
evaluated, as at run time; see IfExp and BoolOp in
`specs/expr/evaluator.md`). One coarseness caveat:
for an unresolved-test conditional the evaluator charges both branches
against the budget, while a run-time evaluation with the test resolved
charges one, so a budget within a branch-cost of the limit can fail
here and pass there. Callers lowering the budgets accept that
granularity. Resolved-value constraint violations (the table above)
are always reported.

Cost note: the pass does work proportional to what a single worker would
do anyway, once at submission rather than per task per worker.

### Environments and their values (ENV_PARAMS)

Job creation takes the steps of Template Schemas §7.4.1 over the Job Template and the attached
Environment Templates together, in one pass, for every Job Template, whether or not it lists
`ENV_PARAMS` (see [Without ENV_PARAMS](#without-env_params)). The scheduler attaches zero or
more Environment Templates, in its order, and `preprocess_job_parameters` merged their Job
Parameters with the same templates. The **Environments of the Job**, in the Job's Environment
order (§1.1 item 7), are the attached Environments in attachment order, then `jobEnvironments`
in written order; a Step's `stepEnvironments` follow them. Each is read under its own
document's profile (`EnvironmentTemplate::profile()` for an attachment), since an extension
applies to the document that lists it (§1.2 item 3): an attachment that lists `ENV_PARAMS`
lists `EXPR` too, so its `default`s may use `EXPR` when the Job Template lists neither. An
attachment whose Environment Template does not list `ENV_PARAMS` behaves as `activation:
ALWAYS` with no `enableIf` (§4 item 4). Job Environments are taken as written: a Job Template
that does not list `ENV_PARAMS` has no entries and no `enableIf`, so every Session enters its
Environments whichever `activation` they are read as.

The sections below follow §7.4.1: what is done before any Step, then steps 2–7 for each Step
in turn, after its `let` bindings (except step 7's single-layer rule, checked once every Step is
decided), then step 8, then the result. A Step with an error from steps 1–4 is **stopped**:
steps 5–8 are not taken for it, and it counts as entering no Environment ([Error
order](#error-order)); its Step Environments' `enableIf`s are evaluated once for the Job instead
([Evaluated for the Job](#evaluated-for-the-job)). Paths are written as they are without attachments (`steps[i]`); with
attachments every path starts with its document (`JobTemplate -> steps[i]`,
`EnvironmentTemplate[i]`, or the attachment's label).

Every list of names in these messages (parameters, Environments, attachments, Steps) is capped
as template validation caps them ([validation.md](validation.md#name-lists)): at most 50 names
and 512 bytes of text, the first name always listed, then "and N more". Only an entry's first undeclared key lists the declared names. So
the error output is linear in the number of Steps and entries, whatever the name and label
lengths.

#### Before any Step

- **Symbol tables.** Three are built once: the Job Template's TEMPLATE scope
  ([create_job](#create_job) item 3); the table a `default` resolves in, the merged Job
  Parameters and `Job.Name` without `Job.EnvNames` (§4.5 item 1, §7.3.2); and that table with
  `Job.EnvNames`. Every Environment's `hostRequirements` (step 8) and an attached Environment's
  own `enableIf` (step 6) resolve in the third table with the Environment's `Env.*` symbols
  added, and a Job Environment's own `enableIf` in the TEMPLATE scope with them added. An
  attachment that lists `EXPR` is converted with the third table (see [The result](#the-result)).
- **Literal `default`s.** Every literal `default` of every Environment of the Job is checked
  (§4.5 item 2), the Job Environments' with their carried-forward checks and the
  attachments' after every Step's, so one that fails is an error even when every Step supplies
  the parameter, whatever any `enableIf` decides. A literal is checked with the
  template-validation function, so the message matches pass 11's.
- **Unreachable attachments.** No enabled entry can reach an attachment named like a Job
  Environment (§3.2.1 item 4), since an entry with that name refers to the Job Environment, or
  one of two or more attachments with one name (§3.2.1 item 3). An attachment named like a Job
  Environment gets a warning from `check_environment_templates` when the Job Template lists
  `ENV_PARAMS` (job creation reports none); a Job Template without the extension has no
  entries, so it gets none. An unreachable attachment with `activation:
  ALWAYS` or `BY_DEFAULT` and parameters without a `default` applies to every Step that does not
  decline it, whatever its own `enableIf` or `exclusiveGroup` (§3.2 constraint 7), and no entry
  can supply them, so each such attachment gets one error at `<attachment> -> environment ->
  envParameterDefinitions`, saying which of the two cases it is; the parameters are not
  reported again per Step. The error is reported when the attachment applies to some Step that
  is not stopped, or, with `CONTROL_FLOW`, to any Step (RFC 0011 `<Environment>` item 3, "What
  stays at Job creation"), and filed under step 5 after every Step's step 5 errors. One with
  `activation: ON_REQUEST` never applies, so it is no error. Attachments that share a name with
  each other and with a Job Environment are the first case. With `CONTROL_FLOW`, the second case
  is instead a constraint 7 error of each Step the attachment applies to, at the Step's path
  ("Environment 'X' (<attachment>) applies to this Step, and it is defined by N attached
  Environment Templates (...) ... It has parameters without a default that the Step cannot
  supply: ...", with, for a `BY_DEFAULT` one, "A disabled 'environment:' dependency of the
  Step can decline it."), filed under the Step's step 5. So it is part of the Step's
  Environment selection: a skipped Step, or one whose selection is made at step input binding
  or in a loop iteration, does not report it at Job creation (RFC 0011 `<Environment>` item 3,
  "A `SKIPPED` Step"). The first case stays at Job creation. `Attachments::ambiguous_required` finds them.

#### Step 2: entry enableIf

Each `environment:` entry's `enableIf` (§3.2 item 3.2) is resolved as an expression field of
type `bool` (see [template-types.md](template-types.md#expression-fields-76)) in the scope §7.3.2
gives an entry, the Step's template scope, with the profile and library pass 8 checked it with,
the caller's evaluation budgets, and POSIX paths (§7.6). Job creation evaluates the Step's `let`
bindings once, with POSIX semantics, and the Step's script, its entries' values and every
`enableIf` read the same values. A boolean scalar is its value. A `null` result
("resolved to null, which does not fit type bool (Template Schemas §7.6)."), another type
("resolved to a value of type T, which does not fit type bool …"), or an evaluation failure
("could not be evaluated: <error>") is an error at `steps[i] -> dependencies[j] -> enableIf`,
and the entry supplies nothing. A scalar or `null` that template validation rejects is
rejected here with its message too, for a template built in code, and so is a second entry of
one Step for the same Environment (§3.2 constraint 3), so neither entry's values are silently
dropped. A **disabled** entry requests and supplies nothing; step 4 decides what else it
means.

#### Step 3: resolving entries

Every entry's name, enabled or disabled, is resolved (§3.2.1): against `jobEnvironments`
first, and, for one that names none, against the attached Environments by `environment.name`.
A disabled entry is resolved to learn the `activation` that decides what it means (§3.2 item
3.2).

- **One match:** the entry refers to it, whatever `required` says (§3.2.1 item 1). An enabled
  entry's `parameters` are checked at step 5 whatever `required` says, so one that supplies
  parameters to an attachment that declares none, such as one whose Environment Template does not
  list `ENV_PARAMS`, is a constraint 5 error.
- **No match:** for an enabled entry with `required` true or absent, an error at `steps[i] ->
  dependencies[j] -> environment` naming the Environment and the attached documents (or saying
  that none is attached); with `required: false`, the entry is ignored (§3.2.1 item 2): job
  creation records it in the Step's statuses (`optional_entries_not_found`), and
  `check_environment_templates` adds a warning at the same path. A disabled entry that names
  nothing has no effect and is neither recorded nor warned about, whatever `required` says.
- **Two or more attachments:** an error naming them for an enabled entry (§3.2.1 item 3); a
  disabled entry refers to each of them, with step 4's effect on each.

An attachment named like one of a Step's `stepEnvironments` is unreachable from that Step only,
because template validation rejects an entry naming a Step Environment (constraint 2); other
Steps reach it (§3.2.1 item 5). If it has `activation: ALWAYS` or `BY_DEFAULT` and parameters
without a `default`, that Step gets an error at `steps[i]`, under step 5, saying it cannot reach
the attachment, in place of constraint 7's message.

#### Step 4: the Step's Environment set

Each Environment of the Job applies to the Step, or not, by its `activation` and the Step's
entries (§4 item 4):

| `activation` | Applies to the Step | A disabled entry naming it |
|---|---|---|
| `ALWAYS`, and an attachment whose template does not list `ENV_PARAMS` | always | an error, below; for such an attachment, no effect |
| `BY_DEFAULT` (the default) | unless a disabled entry declines it | declines it (`Declined`) |
| `ON_REQUEST` | when an enabled entry refers to it | no effect |

A declined Environment is not entered, exactly as an `ON_REQUEST` one the Step does not request:
its own `enableIf` is not evaluated for the Step, and neither the value checks, nor constraint
7, nor its `hostRequirements` apply to the Step (one that no Step evaluates or resolves is
evaluated once for the Job, [Evaluated for the Job](#evaluated-for-the-job)). A disabled entry naming an `ALWAYS`
Environment is an error at `steps[i] -> dependencies[j] -> enableIf`, "is false, so Step 'S'
would decline Environment 'E', whose activation is ALWAYS: no Step can leave out an ALWAYS
Environment (Template Schemas §3.2 item 3.2).", once for each such Environment it names.
Template validation reports it for an entry known there to be disabled (§7.6 rule 5) that names
a Job Environment.

The Environments that apply, then the Step's `stepEnvironments`, are the set its Sessions
would enter; step 6 takes out the ones an `enableIf` disables or a group supersedes. An enabled
entry that names attachments ambiguously stops the Step (step 3), so the one mistake is not
also reported by steps 5–8.

#### Step 5: effective values

For each Environment that applies to the Step and declares `envParameterDefinitions`, every
parameter's **effective value** (§3.2.2) is the value the Step's enabled entry for that
Environment supplies, else the parameter's resolved `default`. So a Step gets values for every
`ALWAYS` Environment that declares parameters and every `BY_DEFAULT` one it does not decline,
whether or not it names them, and for each `ON_REQUEST` one it requests. An Environment that
does not apply to the Step has no values for it, and its parameters without a `default` need
no value from it.

- **Literal values** (no `{{`) are checked with the template-validation function (the Job
  Parameter `default` decoder of the type, list elements that are not format strings, the
  definition's constraints), so the messages match pass 11's, then converted.
- **Format-string values** are TEMPLATE-scope fields (§7.3.2, §7.4), so they resolve with POSIX
  semantics on every host (Expression Language §1.2.1) under the caller's budgets:
  `path(RawParam.Dir) / 'sub'` joins with `/` and reads `\` as a filename character. An entry
  value's scope is step 2's; a `default`'s is the `default` table above. A single `{{ }}`
  expression evaluates with the parameter's expression type as its target type, and the result is
  coerced to the parameter's type (a `path` result becomes its string). For PATH and LIST[PATH] a
  `string` (or `list[string]`) result becomes a POSIX `path`, which keeps its text:
  `{{RawParam.Dir}}` with `C:\x` is `C:\x`, as the literal `C:\x` and `{{RawParam.Dir}}{{ '' }}`
  are. Any other format string resolves to a string and is converted as a submitted Job Parameter
  value would be, with no directory join. A list-typed value that is not a single expression is an
  error (template validation already rejects it for a Job Environment).
- **PATH values**, and each LIST[PATH] element, are used as given (§4.5 item 3): never joined
  with a directory, and not checked against any form. A relative path, `C:dir`, `\dir`, an empty
  string and a URI are values like any other, and a relative literal `default` is no error. The
  value is stored as resolved: a literal or a multi-segment format string as written, a single
  expression as the string of its result.
- **Constraints** (constraint 6; §4.5 items 2, 4 and 5) are checked against the stored value,
  and a RANGE_EXPR's `minLength` and `maxLength` also against the value as written (§4.5 item
  4), a single expression's string result being read by evaluating it again with no target
  type; a single
  expression whose result is a `range_expr` has only its canonical form, which must be a valid
  `<IntRangeExpr>` (`{{ Param.R[1:] }}` with `R` `5` is an error at the value).
- **RANGE_EXPR** values are stored as their `range_expr`, whose transport form is its canonical
  form, so two values that denote the same integers are equal (§3.2.2): `1-3` and `1,2,3` are one
  value for `Step::environment_parameters_equal`, for `openjd run`'s choice of Environments to
  re-enter, and for the shared resolutions of step 6 and step 8.
- **Constraint 5:** a key that the Environment does not declare, including any key of an entry
  for an Environment that declares no parameters, is an error at the entry, whatever the entry's
  `required` says, reported whatever the Environment's own `enableIf` or group. An Environment that
  declares none gets one error at `steps[i] -> dependencies[j] -> parameters`, the message
  template validation gives ([validation.md](validation.md)), naming the Environment by its label
  and the supplied keys.
- **Constraint 7:** a parameter with neither a supplied value nor a `default`, of an
  Environment that applies to the Step, superseded or disabled included, is reported at
  `steps[i]`, before any Environment's `enableIf` is evaluated, in at most two errors per Step,
  one for the attachments and one for the Job Environments: "Step '<step>' does not supply
  required parameter(s) <list>. In an 'environment:' dependency, a Step must supply every
  parameter without a default of each Environment that applies to it (<why>), whatever that
  Environment's own enableIf is.", where "parameter(s)" is "parameter" for one and "parameters"
  for more, `<list>` gives each Environment's missing parameters followed by its label, as in
  [validation.md](validation.md#constraint-7), and `<why>` says which attached Environments or
  `jobEnvironments` entries apply. Each is filed under the first Environment it lists. Template
  validation already rejects the Job Environments' case where the Step's entries for them are
  known (§7.6 rule 5).
- **A non-literal `default`** is resolved the first time a Step takes it, and kept, since its
  value does not depend on the Step. A failure is reported once, at `jobEnvironments[k] ->
  envParameterDefinitions[m] -> default`, prefixed `for Step '<name>', which does not supply
  this parameter:`, naming the first Step that takes it and for which the Environment is
  neither disabled nor superseded (step 6); a Step for which it is does not report it (§3.2.2).
  One that no Step takes is never evaluated.

A supplied value that fails is reported at `steps[i] -> dependencies[j] -> parameters ->
<name>`. Each value's conversion and checks, and a `default` that fails, wait for step 6: they
are reported in step 7 only for an Environment that step 6 neither disables nor supersedes.
For step 6, each parameter has its effective value when that converts to the parameter's type,
whether or not it meets the other constraints, and otherwise (missing, failing to resolve, or not
converting) none.

#### Step 6: Environment enableIf and exclusive groups

An Environment's own `enableIf` (§4 item 6) is an expression field of type `bool`, and its
`exclusiveGroup` (§4 item 7) keeps the first member left in a Step's set. Both are decided for
each Step in the Job's Environment order, the attachments first, so a group that spans the Job
Template and an attachment has the same first member whichever documents its members come
from. One map of taken groups, each to the Environment that took it, is kept per Step:

- an Environment whose group is taken is **superseded** (`Superseded`, its `superseded_by`
  naming the one that took it). Its `enableIf` is still evaluated for the Step, only so that an
  error is reported (§4 item 7), and its result does not change the Step's set (see
  [Superseded](#superseded));
- any other has its `enableIf` decided: `false` **disables** it (`Disabled`); otherwise (`true`,
  absent, not evaluated, or failed) it is entered, and it takes its group.

Template validation rejects an `ALWAYS` Environment with a group (§4 item 7). Where an Environment
is disabled or superseded for a Step, that Step's Sessions do not enter it: it is not entered or
exited, sets no `variables`, gets no values, and adds no host requirements; its values for the
Step are not checked (§3.2.2 item 3), the single-layer rule does not count it, and
`Job::entered_job_environments` and `environment_parameters` leave it out. It still applies to the Step,
so constraint 7 holds for it (step 5), and so does constraint 5 for the Step's entry for it.
`Job.EnvNames` lists every Environment of the Job whatever its `enableIf` (§7.3.1).

- **A Step Environment** reads no effective values (§7.3.2). Its `enableIf` resolves in step
  2's scope and policy. A disabled one is dropped from `job::Step::step_environments` (`None`
  when none remain). A failure (the step 2 messages) is an error at `steps[i] ->
  stepEnvironments[j] -> enableIf`, filed after the Step's Job Environments, and the Step
  Environment is kept.
- **A Job Environment or an attached Environment** reads its own effective values. Its
  `enableIf` is evaluated with concrete values only (§3.2.2 item 2): one that reads (references,
  whether or not evaluation reaches the reference) an `Env.Param.<name>` or
  `Env.RawParam.<name>` whose value is none (step 5) is not evaluated, the Environment is not
  disabled, and that value's error is reported. Any other is evaluated under its document's
  template-scope profile, the caller's budgets and POSIX paths, in its `hostRequirements` scope:
  the merged Job Parameters, `Job.Name`, `Job.EnvNames`, and each `Env.RawParam.<name>` (a path
  as its unmapped string) and non-PATH `Env.Param.<name>` it reads, bound to its value; a value it
  does not read is not bound and need not convert. Steps with equal values (§3.2.2) of the
  parameters it reads share one evaluation, a RANGE_EXPR compared by its canonical form. A
  failure (or a `null`, or a value that does not fit `bool`) is reported once for those Steps, at
  `<environment path> -> enableIf` with "Evaluated for Step 'A'." (or "Steps 'A' and 'B'")
  appended, and filed under the first Step it names. Job creation fails either way; openjd-rs
  then checks the Environment for those Steps as if it is not disabled, so their other mistakes
  for it (a value that breaks a constraint, a `default` that does not convert, a second wrapping
  layer, its host requirements) are reported in the same run.
- <a id="superseded"></a>**A superseded Environment** (§4 item 7). Its `enableIf` is evaluated
  as above, with the Step's effective values used as they are, unchecked (§3.2.2 item 3): a
  value that fails to resolve or does not convert is bound as `unresolved[T]` of its parameter's
  type (both `Env.Param.<name>` and `Env.RawParam.<name>`), so an error that depends on it is not
  reported; one that is missing still stops the evaluation (constraint 7). Steps share an
  evaluation, entering and superseded alike, when the values it reads are equal and the same
  ones are unresolved, and a failure is reported once for them, as above. Unless the result is
  `false`, or a value is missing, the Environment's `hostRequirements` are resolved for the Step
  at step 8, and not combined. An unresolved result is not `false`.
- **An `ALWAYS` Environment** cannot be disabled (§4 item 4, §3.2.2 item 6). The Steps its
  `enableIf` is `false` for are treated as entering it, so it is checked as entered for them,
  and one error at `<environment path> -> enableIf` names them all: "Environment 'Lic' has
  activation ALWAYS, so it cannot be disabled, but its enableIf is false for Step 'B' (Template
  Schemas §4 item 4)." (or "for Steps 'B' and 'C'"). A `false` known at template validation, a
  constant expression such as `"false"` included (§7.6 rule 5), is rejected there.

#### Step 7: value checks and the single-layer rule

For each Environment the Step enters after step 6, the checks step 5 kept are reported, by the
Environment's place in the Job's Environment order. Once every Step is decided, the `WRAP_ACTIONS`
single-layer rule (RFC 0008) is checked over each Step's final set: the Job and attached
Environments it enters and its Step Environments. More than one Environment that defines wrap
hooks is an error at `steps[i]` naming them, the attached ones with their document. Steps with the
same list of layers get one error, at the first one's path and filed under it, naming them ("the
Sessions of Steps 'A' and 'B' would enter …"), as template validation reports it. Template
validation checks the Job Template's layers that are certainly entered (§7.6 rule 5; see
[validation.md](validation.md)); this check also covers an `enableIf` known only at job creation,
on an entry or an Environment, and the attachments.

#### Step 8: combined host requirements

Once every Step is decided, each Step gets its combined host requirements (§7.3.2, §3.3.3), the
last stage of §7.4, over the combined Job, so the Job Template's Environments and the attached
ones are handled alike.

- **Resolution.** Each Environment with `hostRequirements` is resolved for the Steps that enter
  it. Steps whose effective values for it are equal (§3.2.2, the equality
  `EnvironmentParameterValues::values_equal` uses) share one resolution, so an error is reported
  once, naming them; FLOAT `1.0` and `1.00` are different values, whose text an expression can
  read, so they resolve separately. A Step whose values for an Environment that declares
  parameters were rejected (a failed or missing value, already reported) is skipped for it, so it
  gets no extra "Undefined variable" error. The table is the merged Job Parameters, `Job.Name`,
  `Job.EnvNames`, and the Environment's `Env.RawParam.*` of any type and non-PATH `Env.Param.*`
  from the Step's effective values. Resolution and its checks are those of a Step's own
  requirements ([create_job](#create_job) item 2). A failure is an error at the Environment's
  field (for example `jobEnvironments[0] -> hostRequirements -> amounts[0] -> min`) with "Resolved
  for Step 'A'." (or "Steps 'A' and 'B'") appended to its first line. A requirement that resolves
  to nothing for a Step is discarded (§3.3) and recorded for that Step; an Environment left with
  no requirements for a Step takes no part in its combination.
- **Combination.** The sources are the Step's own requirements, then each entered Environment's
  in Job order, and the requirements on one capability combine to the forms of §3.3.3 items 1,
  2.1 and 2.2. Where §3.3.3 leaves the presentation open, the combined set keeps first
  appearance: an entry has the name spelling of the first source that names the capability,
  capabilities keep the order they first appear in, and attribute values keep the order and
  spelling of their first appearance (a source's `anyOf` before its `allOf`); an item 2.2
  `anyOf` that is kept is kept as written, in source order, and equal ones are each kept. A
  capability only one source names is kept as written, so a lone `anyOf [a]` stays an `anyOf`,
  and a requirement with both `anyOf` and `allOf` stays one entry. A capability's own minimum
  (1 for `amount.worker.vcpu`) is not checked against a `max`, as for a Step's own
  requirements.
- **Conflicts.** The conflicts of items 1 and 2.1 are errors at `steps[i]` naming the Step, the
  capability, and the sources: for an amount, the first with the greatest `min` and the first
  with the least `max`; for an attribute, every source that names it, each as its `... ->
  hostRequirements` path with the Environment's name. The §3.3 list-length and duplicate-name
  limits are not applied to the combined set, and the number of its capabilities is not
  limited.
- **Superseded.** An Environment superseded for a Step whose `enableIf` is not `false` for it,
  and that has no missing value (step 6), is resolved for that Step too, only so that an error is reported (§4 item 7): with
  every value converting, in the same resolution as the entering Steps with equal values; with
  some value that fails to resolve or does not convert, that value is `unresolved[T]` and the
  requirements are checked as template validation checks them (pass 8,
  `check_partially_resolved_host_requirements`), less pass 8's whole-requirement checks of known values
  (bounds compared, values counted), so an error is reported only where it holds
  whatever that value is, with the same note, and in place of those an amount's `min` and `max` are compared where
  both resolve, and a list-form `anyOf` or `allOf` whose elements all evaluate is held to the
  count rules of a full resolution (no values, more than 50, and more than one in the `allOf` of
  a single-valued attribute whose name resolves, unless pass 8 reports it), counting a single-expression
  element whose value is not known as any number of values unless its type is `string` (one
  value), and a multi-segment element as one value, so a rule is reported only where it holds
  whatever the unknown values are, in its wording and naming the attribute by its resolved name where that
  resolves, those errors after pass 8's (so more errors may be reported
  than a full resolution, which stops at the first). Pass 8 words an evaluation error "Failed
  to parse interpolation expression at [s, e]. ..."; here it reads as a full resolution words
  it, "Format string error: " and, for an amount's bound or a capability name, the field
  ("hostRequirements amount min: "), then the error, at pass 8's path (a list element's, such as
  `anyOf[0]`). The result is not combined, and the requirements it discards are not recorded.
- **Result.** The combined set replaces `job::Step::host_requirements`, in the same shape. A Step
  none of whose entered Environments has requirements left keeps its own unchanged (`None` when
  it has none).

#### Evaluated for the Job

An Environment's own `enableIf` that no Step evaluated at step 6, and its `hostRequirements`
that no Step resolved at step 8, whatever the reason (an `ON_REQUEST` one no Step requests, a
`BY_DEFAULT` one every Step declines, one every Step disables or reads a missing value for, or
one whose only Steps are stopped), are evaluated once for the Job (§4 items 5 and 6, §7.4.1
steps 6 and 8), only so that an error is reported. Their scope is the one they have for a Step
(the merged Job Parameters, `Job.Name` and `Job.EnvNames`, all concrete) with every
`Env.Param.<name>` and `Env.RawParam.<name>` of the Environment bound as `unresolved[T]` of its
parameter's type, the `default`s unused. The `enableIf` is evaluated as at step 6, and an error
(an evaluation failure, a `null`, or a value or unresolved type that does not fit `bool`) is
reported at `<environment path> -> enableIf`, filed after every Step's step 6 errors, with
"Evaluated once for the Job, since no Step evaluated it, with every Env.Param.* and
Env.RawParam.* unresolved." appended. The `hostRequirements` are checked as template validation
checks them (pass 8), with the amount bounds and attribute list counts checked as for a
superseded Environment above, and each error is
reported at its field, filed after every Step's step 8
errors, with "Resolved once for the Job, since no Step resolved them, with every Env.Param.* and
Env.RawParam.* unresolved." appended. So `1 / 0`, an undefined name, and `Param.X // Param.Y`
with `Y` of `0` are errors, and `10 // Env.Param.N` is not. The results are discarded. A Job
Environment named like an earlier one (a template-validation error), which no Step reaches, is
evaluated for the Job the same way.

A stopped Step's Step Environments (which read no `Env.*` values) have their `enableIf`s
evaluated once for the Job the same way, in the Step's template scope with `Step.Name` concrete
and each of the Step's `let` bindings as `unresolved[T]` of the type of its value, each error at
`steps[i] -> stepEnvironments[j] -> enableIf`, filed after every Step's step 6 errors and the
Environments evaluated for the Job, by Step, then by `j`, with
"Evaluated once for the Job, since the Step has an earlier error, with the Step's let bindings
unresolved." appended. `check_environment_templates` evaluates nothing for the Job.

#### The result

Job creation returns the combined Job, and reports no warnings
(`check_environment_templates` reports them):

- The combined Job. Its `job_environments` are the attachments, then the Job Template's
  own. Each attachment is converted with `convert_environment_with_symtab`, from a table that
  always holds the merged Job Parameters and `Job.Name` and, only when the attachment's
  Environment Template lists `EXPR` and a field of the Environment names `EnvNames`,
  `Job.EnvNames` (an Environment's own `enableIf` and `hostRequirements` get the list on the same
  condition, as a Job Environment's carried-forward checks do); its `resolved_symtab` keeps the symbols it
  references. Job creation runs the carried-forward resolved-value checks on each
  attachment's Environment as on a Job Environment (see [Resolved-value checks on
  carried-forward fields](#resolved-value-checks-on-carried-forward-fields)). Each
  Step's `environment_parameters` are its values in that order, and its `host_requirements`
  are step 8's. `Job::entered_job_environments(step)` lists the Environments of the Job it
  enters after step 6, from its statuses (see [job-types.md](job-types.md#step)). The Job's `extensions` are the Job Template's.
- `Job::job_environment_documents` gives the document of each of `job_environments`, index
  for index, or is `None` when nothing is attached (every one is the Job Template's).
- `Step::environment_statuses`, when the Job Template or an attachment lists `ENV_PARAMS`
  (else `None`), gives every Environment it considered, in the Job's
  Environment order (attached, `jobEnvironments`, then its `stepEnvironments`), with its status,
  its `exclusive_group` (`None` for a Step Environment, which may not have one) and, for a
  superseded one, `superseded_by`, the name, document and scope of the member that took the
  group, which is always one the Step enters:

  | Environment | Status |
  | --- | --- |
  | applies (step 4) and is not taken out by step 6 | `Entered` |
  | `BY_DEFAULT`, declined by a disabled entry (step 4) | `Declined` |
  | `ON_REQUEST`, not requested | not listed |
  | an earlier member of its `exclusiveGroup` remains (step 6) | `Superseded` |
  | its own `enableIf` is `false` (step 6) | `Disabled` |

  It also lists in `optional_entries_not_found` each enabled `required: false` entry that named
  no Environment (step 3), which has no effect; its `step_template_dependency_index` indexes the
  Step template's `dependencies`. The statuses are built from the same decisions steps 7 and 8
  read, so the Environments they mark `Entered` are the ones those steps count. A Step that is
  stopped fails job creation, so no status of it is returned.
- `Step::discarded_host_requirements` gives the requirements that resolved to nothing and
  were discarded (`DiscardedHostRequirement`, §3.3): the Step's own first, then each entered
  Environment's in Job order.
- With `CONTROL_FLOW`, a Step's `environment_statuses`, `entered_job_environments` and
  `discarded_host_requirements` are set when its Environment selection is applied, at creation
  or later, and its Step Environments' statuses when its remaining group decides them (see
  [Environment selection](#environment-selection-control_flow)).

#### Error order

Every error is filed under a key: the §7.4.1 step, then the Step's index, then a position within
the Step. The errors are reported in key order, and in the order they were filed within a key,
so the order across keys does not depend on the order the checks run in. Template Schemas
§7.4.1 leaves the order of reported errors unspecified; this is openjd-rs's.

| Key | Errors | Position |
|-----|--------|----------|
| Validation | the template-validation-style checks job creation makes: the Job Environments' carried-forward resolved-value checks, then their literal `default`s, then each Step's carried-forward checks and their `let` bindings, then the attachments' literal `default`s, then each attached Environment's carried-forward checks, in the scheduler's order | the order they are made |
| Step 2 | an entry's `enableIf` that fails; a duplicate entry | the entry's index |
| Step 3 | an entry that names no Environment while required, or names several | the entry's index |
| Step 4 | a disabled entry for an `ALWAYS` Environment | the entry's index |
| Step 5 | an entry's undeclared key (constraint 5); constraint 7, for every Environment that applies to the Step, superseded or disabled included (by the first Environment the message names); an unreachable attachment's parameters | the Environment's place in the Job's Environment order (from step 5 on, an error is about an Environment, so it is ordered by the Environment, not by the entry that names it); an unreachable attachment's error, about no Step, by the attachment |
| Step 6 | an Environment's own `enableIf` that fails (superseded included), or an `ALWAYS` one's that is `false`; a Step Environment's `enableIf` that fails; an `enableIf` evaluated for the Job | as for step 5, Step Environments after every Job Environment; one evaluated for the Job after every Step's |
| Step 7 | the value checks (constraint 6); the single-layer rule | as for step 5; the single-layer rule after the Step's Environments |
| Step 8 | an Environment's resolved `hostRequirements` (superseded included); a combination's conflict; `hostRequirements` resolved for the Job | as for step 5; the conflict after the Step's Environments; one resolved for the Job after every Step's |

An error that names several Steps (a failed `enableIf` or `hostRequirements` resolution, shared
by Steps with equal values; the single-layer rule for one list of layers) is filed under the first
of them. One about no single Step (an unreachable attachment) is filed after every Step's errors
of its step.

A stopped Step's errors under steps 5–8 are dropped, so its value and constraint 7 errors appear
once its step 1–4 errors are fixed; the other Steps are checked in full. A Step-level `let`
binding that fails leaves its Step uninstantiable. The other Steps are still instantiated, but
only the Validation errors and step 2's are reported for them, and the attachments are not
applied, so neither an attachment's `default` nor its Environment's carried-forward checks are
reported; the errors keep the order and shape below. With `CONTROL_FLOW` the binding fails only
its Step's Environment selection, and both are reported (see [Environment
selection](#environment-selection-control_flow)).
These abort job creation at once and keep their own forms, which the shape rule below does not
cover:

- resolving a Step's own host requirements or parameter space (a value that cannot coerce, a
  duplicate resolved capability name, an association length mismatch, …);
- a caller limit (task count, script and Environment sizes, measured on the Job Template's own
  Environments and Steps), checked only when no other error was found, so any other error is
  reported in its place; a limit's error is for `Template`.

The error is shaped by the inputs. Without attached Environment Templates it is for
`JobTemplate`, and its paths are relative to the Job Template, as every other job-creation error
is. With them it is for `Submission`, and every path starts with its document. Each path is
built with its document from the start, and the template-validation checks job creation re-runs
are given those paths. One `ModelValidation` error is used either way: the two documents' errors
are interleaved in step order, so they cannot be split into a Job Template error and a
Submission error that each read in order, and the shape then depends only on the inputs, never on
which errors occurred. `check_environment_templates`'s warnings have the same paths.

With `CONTROL_FLOW` the same shape holds for an error found after Job creation, so it does
not depend on when a group was evaluated: a job output that fails at creation, and every
`ModelValidation` error of `advance_step_binding`, `advance_loop_binding`,
`start_iteration`, `advance_body_step_binding`, `evaluate_iteration_boundary` and
`evaluate_job_output`. Those functions take no attachments, so they tell from the Job: a Job
created with attachments has more Job Environments than its template declares (the
attached ones come first). `end_without_iterations` takes the template too, so its
`minLength` error is shaped the same way. A caller error (`ModelError::Compatibility`) is not
shaped.

For example, take a Job Template `lic.yaml` that lists `ENV_PARAMS`, with a BOOL Job Parameter
`UseLic`, the Job Environment `Lic`, whose `enableIf` is `Param.UseLic`, with the INT parameter
`Seats` without a `default`, and a Step `S` with the entry `{environment: Lic, enableIf:
"Param.UseLic"}`, which supplies none, and the entry `{environment: Missing}`, required by default,
which no Environment defines. The `Missing` entry (step 3) stops `S`, so constraint 7 for `Lic`
(step 5) is not reported, and `openjd run lic.yaml -p UseLic=true` reports only (after its
`ERROR: ` prefix):

```
Model validation error: 1 validation error for JobTemplate
steps[0] -> dependencies[1] -> environment:
	names Environment 'Missing', which is not a jobEnvironments entry of the Job Template, and no Environment Template is attached. The entry is required; set 'required: false' if the Step can run without the Environment (Template Schemas §3.2.1 item 2).
```

With the `Missing` entry removed, it reports the `Seats` error at `steps[0]`. With `--environment`
naming an Environment Template, the error is for `Submission`, at `JobTemplate -> steps[0] ->
dependencies[1] -> environment`, and says that none of the attached Environment Templates defines
`Missing`. If the `Missing` entry is moved to a second Step that also has the `Lic` entry, both
Steps' errors are reported, the step 3 error first. (With the entry `{environment: Lic}`, `Lic`
applies to `S` whatever its own `enableIf`, so template validation rejects the template for the
missing `Seats`, §3.2 constraint 7.)

##### Without ENV_PARAMS

A Job Template that does not list `ENV_PARAMS` follows the same rule. One that template
validation accepts has no `environment:` entries and no Environment `enableIf`,
`exclusiveGroup` or `hostRequirements` of its own, so steps 1–5 file nothing for it, and no Step
is stopped. (A template built or edited in code can still carry entries; they are checked, and a
Step with a step 1–4 error is stopped, as with `ENV_PARAMS`.) What does apply is filed under the
same keys: the template-validation-style re-checks (Validation), and, from the attached
Environment Templates, their literal `default`s (Validation), an attachment's constraint 7 and
an unreachable attachment's parameters (Step 5), its own `enableIf` (Step 6), its values and
the single-layer rule over each Step's set (Step 7), and its resolved `hostRequirements`
(Step 8). So without attachments, a template that template validation accepts gets the errors
of its own checks, for `JobTemplate`, in the order they were found, and a caller limit only when
there are none. With attachments, the Job Template's errors and the attachments' are reported
together, for `Submission`, in §7.4.1 order, and a caller limit only when there are none.

For example, take a Job Template `w1.yaml` that lists `EXPR`, `WRAP_ACTIONS` and
`FEATURE_BUNDLE_1` but not `ENV_PARAMS`, whose Job Environment `W1` defines wrap hooks and whose
Step `S` has the `timeout` `"{{Param.T}}"`, and an Environment Template `w2.yaml` that lists
`EXPR` and `WRAP_ACTIONS`, whose Environment `W2` also defines wrap hooks. `openjd run w1.yaml -p T=0 --environment w2.yaml` reports (after its `ERROR: `
prefix; the command labels an attachment with the path it was given):

```
Model validation error: 2 validation errors for Submission
JobTemplate -> steps[0] -> script -> actions -> onRun -> timeout:
	timeout must be > 0.
JobTemplate -> steps[0]:
	its Sessions would enter 2 Environments that define wrap hooks (onWrapEnvEnter, onWrapTaskRun, onWrapEnvExit): 'W2' (w2.yaml), 'W1'. A Session may have at most one Environment defining wrap hooks (RFC 0008).
```

### check_environment_templates

```rust
pub fn check_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Result<Vec<SubmissionWarning>, ModelError>

pub fn known_environment_statuses(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Vec<StepEnvironmentStatuses>
```

The checks of [create_job](#create_job) that need no Job Parameter values, run on a decoded Job
Template with its attachments (Template Schemas §3.2 last paragraph: a validator given the
Environment Templates can check constraints 5–7 early); `openjd check --environment` calls it.
It takes the same steps as [job creation](#environments-and-their-values-env_params), under the
Job Template's own context with `ctx`'s caller limits, reading what is known before the Job is
created (§7.6 rule 5) in place of the values: the Job Template's `enableIf`s as template
validation knows them, and each attachment's own as its Environment Template's validation
knows it. With `CONTROL_FLOW`, the per-Step checks below are made only for a Step known to be
enabled (see [validation.md](validation.md#known-to-be-enabled-control_flow)); the
attachment-level errors are reported for every Step, except an ambiguous attachment's
parameters that no Step can supply, which are reported, in their per-Step form, for each Step
known to be enabled that the attachment applies to. An enabled entry's ambiguous name is a
per-Step check too, since Template Schemas §3.2.1 item 3 makes it an error only for an enabled
entry. Each Step's states are computed once, and every later check reads them:

- before any Step, and step 3: as at job creation; only an entry known to be enabled is reported
  at step 3;
- step 2: an entry is enabled, disabled, or not known;
- step 4: an Environment that an entry not known to be enabled or disabled may name is
  `NotKnown`, unless it is `ALWAYS`. An enabled entry whose name two or more attachments
  define requests none of them. A disabled entry for an `ALWAYS` Environment is reported;
- step 5: a literal value is converted and checked, a format string only against the
  single-expression rule, and no `default` is resolved. An Environment whose values are not
  known (one an entry not known to be enabled may name, or one an entry names ambiguously) gets
  no values and no constraint 7 check for the Step;
- step 6: an `enableIf` is `true` for an `ALWAYS` Environment, and for one that reads a value of
  the Step's that is missing or a literal that does not convert, which is not evaluated (§3.2.2
  item 2); otherwise it is what is known, except that one that reads a format-string value, which
  may fail to resolve, is known only to be `true`. The group fold is job creation's, in Job
  order, with one more state: an Environment is `Entered`, `Disabled` or `Superseded` only when
  that is certain, and `NotKnown` otherwise. One is superseded when an earlier member of its
  group is entered by its own state (it certainly applies to the Step and its `enableIf` is
  certainly not `false`), whatever precedes that member; `superseded_by` names the winner
  only when the group's first member that may take it certainly does. One is `Disabled` or
  `Entered` only when no earlier member may take its group;
- step 7: the value checks are reported for each Environment certainly `Entered`, and the
  single-layer rule counts the Environments and Step Environments certainly entered, including
  one entered because its `enableIf` is not evaluated, as job creation counts it, although that
  error goes away once its values are fixed and the `enableIf` disables it;
- step 8: the literal requirements of the Step and of each Environment certainly entered are
  combined, leaving out those job creation skips: one whose `enableIf` is not evaluated, and one
  with parameters that gets no values (an attachment an entry not known to be disabled names
  ambiguously, and a Job Environment whose name an earlier one has, unless that one is entered
  with parameters and its `enableIf` evaluated).

A Step with an error from steps 2–4 is stopped, as at job creation, and the errors are
reported in job creation's order. Every Environment a stopped Step considers is `NotKnown`
in its statuses, since the Step has no fixed set. A single-layer or host-requirement error names
only what is certain, so job creation can count or name more (and group the Steps of a
single-layer error differently, at another Step's path), and a constraint 7 error leaves out the
Environments the Step's values are not known for, so job creation's can list more. An
Environment whose values fail is still combined at step 8, while job creation skips it, so
`check` can report one more conflict; and a conflict among the Job Template's own literal
requirements is reported here,
though template validation leaves it to job creation. `known_environment_statuses` returns the
same pass's statuses, one per Step template in `step_templates()` order (a loop's body Steps
included), and reports nothing; an `ON_REQUEST` Environment is listed for a
Step that may request it. With no attachments it describes a Job with none. A submission that
passes `check_environment_templates` can still be rejected at job creation, for a format-string
value, a non-literal `default` or host requirement, or an `enableIf` that is not known before
then.

### Step input binding (`CONTROL_FLOW`)

RFC 0011 §Step input binding. A Step's materialization expressions — its
format strings resolved before a Session exists, plus `enableIf`, an expression
field — fall into
four groups, evaluated separately (`MaterializationGroup`), and in this order
when more than one can be:

| Group | Fields | Result |
|---|---|---|
| Enablement | the Step's `enableIf`, then applying its Environment selection | `true` (or absent): the selection is applied, and its errors fail the group; `false`: `StepBinding::Skipped` |
| Task enumeration | each Task parameter's `range` (whole field or list items) and `chunks` fields | the materialized `StepParameterSpace`: the Step's Tasks are known |
| Host selection | every `hostRequirements` format string | the evaluated `HostRequirements` |
| Remaining | each Step Environment's `enableIf` and TEMPLATE-scope fields (action `timeout`, cancelation `notifyPeriodInSeconds` and format-string `mode`), and the script's | the Step Environments whose `enableIf` is `true`, in `step_environments`, and the carried-forward checks of the script and of every enabled Step Environment |

There is no Task graph group: `TASK_DEPENDENCIES` is not implemented.

**Group inputs** come from static analysis (`binding::StepGroups`), not from
evaluating with `Unresolved` values: a group's inputs are the `Steps.*`
symbols its fields reference, as `Steps.<Step>.<Member>.<Name>` (a read such
as `Steps.P.Output.X.name` counts as `Steps.P.Output.X`), including in a branch
that is never taken. A field that reads a step `let` name also reads that
binding's symbols, transitively, and the group *uses* the binding. The
remaining group uses every step `let` binding. `enableIf` may not read `let`.

**The core** (`binding::bind_step`) serves both `create_job` and
`advance_step_binding`. Given the Step, its earlier `PendingBinding` (none at
creation), and a `StepInputs`:

1. It builds the Step's table: the job table, `Step.Name`, and every concrete
   `Steps.*` value its groups read.
2. Enablement first. If its inputs are not all concrete, the Step is
   `PendingInputs` with every group `Waiting` and nothing else evaluated, so a
   failing range in a Step whose `enableIf` is undecided is not reported. Each
   group's `on` still lists its own inputs that are not concrete (not counting
   the enablement group's), so a report shows what is missing. `enableIf` is
   an expression field of type `bool` (RFC 0010's Template Schemas §7.6),
   evaluated by `expr_field::resolve` under the template's profile with no
   host context (`binding::evaluate_condition`). An evaluation error is
   reported at `steps[i] -> enableIf` as `could not be evaluated: <error>`
   with the expression and a caret, and a `null` result, which a `bool?`
   expression can produce, as `resolved to null, which does not fit type bool
   (Template Schemas §7.6).` followed by the expression, so the message names
   the field and the expression (RFC 0011 §How a Step is bound item 3). `false` makes the Step `Skipped`: nothing else of it
   is evaluated, including its `let` bindings and carried-forward checks, so a
   skipped Step's `let` may assume that the Step runs, and its Environment
   selection is not applied. `true` (or no `enableIf`) applies the Step's
   Environment selection (see [Environment selection](#environment-selection-control_flow)):
   its errors fail the Step in this group, and otherwise its statuses become
   `job::Step::environment_statuses` (an empty list when it has none), whose `Entered` Job
   Environments are `entered_job_environments` (the helper `create_job` uses), its values
   `environment_parameters`, its Environments' discarded requirements
   `discarded_host_requirements`, and its host requirements and wrap layers go into the
   `PendingBinding` for the host selection and remaining groups. Host selection puts the
   Step's own discarded requirements before the Environments', and the remaining group adds
   each Step Environment to the statuses, `Entered` or `Disabled`, once it decides its
   `enableIf`. A later call copies these fields from the Step it is given.
3. Then each other group that has not evaluated and whose inputs are concrete,
   in the order above. A group first evaluates the `let` bindings it uses that
   this call has not evaluated yet, in declaration order. A known group is
   kept as it is and never evaluated again. The first group that fails stops
   the Step.
   * Task enumeration resolves the parameter space with the `CONTROL_FLOW`
     range rules, validates its combination (associated ranges must have
     equal lengths, so an empty range associated with a non-empty one is an
     error and associated empty ranges give an empty space), checks that a
     `CHUNK[INT]` range in a Step that declares `outputVariables` has distinct
     values (`must have distinct values in a Step with outputVariables, so that
     each value names one Task; value 1 appears more than once.`), and checks
     the Task-count limits (below). Every error is located at its field, as RFC
     0011 §How a Step is bound item 3 asks ("the failure message names the
     field and the expression"). An error raised while an expression evaluates
     also quotes the expression with a caret, and so does a range string that
     fails to parse after its expressions are evaluated. A value that
     evaluates but then fails a field's own check names the field and the
     problem, not the expression, in the same words as at Job creation
     without `CONTROL_FLOW` (`chunks.defaultTaskCount: resolved to 0, but must
     be >= 1`, a host requirement's `must be non-negative.`, an action's
     `timeout must be > 0.`); this is a known gap against item 3. A range
     string names both, and each symbol it reads that is `null`:
     `'1-{{Steps.P.Output.V}}' resolved to '1-' ('Steps.P.Output.V' is null),
     which is not a range expression: Unexpected end of expression: '1-'`.
     A list item of the wrong type is reported with the coercion error of its
     list-item target, its type and caret (see the parameter space ranges
     above), as without `CONTROL_FLOW`. The paths: a range or `chunks` error at
     `steps[i] -> parameterSpace -> taskParameterDefinitions[k] -> range` (or
     `-> chunks`), with the expression and caret where evaluating one failed;
     a combination error at `steps[i] -> parameterSpace`; a Task-count limit
     at `steps[i]`. A whole-field range expression that resolves to `null` (a
     conditional producer's `T?` output, say) is `Task parameter 'X' range
     must not resolve to null`; without `CONTROL_FLOW` the earlier messages
     are kept.
   * Host selection resolves `hostRequirements` with the discard rules of
     Template Schemas §3.3 (`host_requirements::resolve_host_requirements`), and
     combines them with the entered Environments' resolved requirements from the
     Step's Environment selection (§3.3.3); a resolution or post-resolution
     error is a `JobTemplate` validation error at the field's own path, such as
     `steps[i] -> hostRequirements -> amounts[0] -> min` (`hostRequirements
     amount min: Division by zero`, with the expression and caret) or
     `... -> attributes[0] -> allOf` (`single-valued attribute cannot have more
     than 1 element after resolution`). Without `CONTROL_FLOW` a resolution error
     is the bare format-string error, with no path, and a post-resolution error is
     a `DecodeValidation` text that names the path. A conflict with an
     Environment's requirements is reported as without `CONTROL_FLOW`.
   * The remaining group evaluates every `let` binding, then the script's
     carried-forward checks, then each Step Environment: its `enableIf`, an
     expression field of type `bool` evaluated as the Step's is (an error is
     reported at `steps[i] -> stepEnvironments[j] -> enableIf`), and its
     carried-forward checks if it is enabled. A disabled Step Environment is left
     out of `job::Step::step_environments`, as without `CONTROL_FLOW`, so it is never
     entered and its fields are not checked. Last, the group checks the
     `WRAP_ACTIONS` single-wrap-layer rule over the Step's set (RFC 0011
     `<Environment>` item 6): the wrap layers of the Job Environments in its
     Environment selection and those of its enabled Step Environments
     (`external::step_wrap_layers_error`). Item 6 asks for the check as soon as its
     outcome is determined, so while the remaining group still waits on inputs, each
     call also checks it over what is already certain
     (`binding::early_wrap_layers_error`): the selection's wrap layers and each
     wrapping Step Environment whose `enableIf` is known to be `true` by Template
     Schemas §7.6 rule 5, with the waiting `Steps.*` symbols, and the `let` bindings
     that read them, unresolved. More than one layer fails the remaining group then,
     at Job creation for a Step whose `enableIf` is decided there.
4. When every group is known, the parameter space and host requirements move
   into the Step's own fields, `resolved_symtab` is built from the Step's
   table (every `let` binding evaluated, no `Steps.*` value), and the Step is
   `Bound`. Otherwise it is `PendingInputs` with the groups' states; a pending
   Step keeps `parameter_space`, `host_requirements`, and `resolved_symtab`
   as `None`, so a caller that reads those fields never sees a partial Step.

Step `let` bindings are re-evaluated in each call rather than cached in
`PendingBinding`; a binding whose inputs are concrete always gives the same
value, so this is observably RFC 0011's "evaluated once"
(§Materialization groups).

**At job creation**
(`instantiate_steps_with_binding`), Steps are bound in dependency order
(`validate_v2023_09::step_dependency_order`: Kahn's algorithm with ties broken by
template index), and stored in template order. Each Step's
`StepInputs` come from the Steps processed before it, for the producers its groups read: a
skipped producer contributes `null`s, and a producer whose Tasks are known (bound, or
pending with `tasks: Known`) its `TaskParam`s when the groups read its `TaskParam` or
`TaskRawParam`. Nothing else is added, because building a producer's `TaskParam` lists
walks its whole parameter space. `Output` is never concrete at creation
except as a skipped producer's `null`. A group failure is reported by the
error it holds:

* A step `let` error (whichever group's evaluation raised it) and the
  remaining group's check errors are collected per Step and reported
  together with the other Steps' and the Job Environments' errors, in
  template order, as one `ModelValidation` error. So
  `violations_across_steps_and_environments_are_reported_together` keeps
  its errors.
* A Step's `enableIf` error, a range or host requirement error, a repeated `CHUNK[INT]` value, and a Task-count limit
  abort `create_job` with that error alone (a Step Environment's `enableIf`
  belongs to the remaining group, so its error is collected), as an invalid parameter does — also for a Step that would
  stay pending. Because Steps are bound in dependency order, the error
  reported is the first in that order. It is reported with every error found before it:
  the Job Environments' and the earlier Steps' collected errors, and the selection errors
  of the Steps whose selections were applied before it (as `ENV_PARAMS` reports every
  Step's), filed with its own Step's selection errors. The aborting Step's own selection is
  not reported when its `enableIf` failed, since it was never made. The collected errors
  are listed before the staged ones, as without an abort; the order is not specified
  (Template Schemas §7.4.1).
* A Step whose Environment selection is applied with errors fails its enablement group
  with them and evaluates nothing else; at Job creation they are reported with the other
  selection errors, in §7.4.1 order (`Failure::Selection`).

Whether this path is taken, and whether the `CONTROL_FLOW` range rules apply, is decided
by the template's own `extensions`, not by the context, which may enable more: a template
that does not list `CONTROL_FLOW` behaves exactly as without the extension (RFC 0011 Technical
Requirement 1). A template that lists `CONTROL_FLOW` but uses none of its features takes
this path too, so its *errors* can differ from the same template without the extension:
a Step stops at its first failing group, so after a step `let` error its script and Step
Environment checks are not reported, and the abort reported is the first in dependency
order. The Job fails either way. This is a prototype choice; RFC TR1 does not say whether
error reporting counts as behavior (compare plan ambiguity A3). Without `CONTROL_FLOW`, `instantiate_step` keeps today's behavior: Steps in
template order; a failed step `let` still lets that Step's carried-forward
checks run; host requirements resolve before the parameter space; and the
job-total Task-count limit is checked once, after every Step.

**Task-count limits** (RFC 0011 §Limits item 1) are checked in the Task
enumeration group, when a Step's Tasks become known: `max_step_task_count`
against the Step's Tasks (`Step 'S' has 5 Tasks, which exceeds the caller
limit of 4 Tasks per Step.`), and `max_task_count` against the Step's Tasks
plus the committed count of the other Steps whose Tasks are known (`Total
task count (11) exceeds caller limit of 10: Step 'C' has 9 Tasks, and the
Steps whose Tasks are known before it have 2.`). In `create_job` the
committed count is the running total over the Steps processed before it
whose Tasks are known (bound, or pending with `tasks: Known`); for
`advance_step_binding` the caller passes it. The total is summed in `u128`,
as without `CONTROL_FLOW`, so it is compared and reported exactly: two Steps of
18446744073709551614 Tasks each exceed a limit of `u64::MAX` with `Total task
count (36893488147419103228) ...`. Without `CONTROL_FLOW`,
`max_step_task_count` is checked for every Step after it is instantiated.

#### Environment selection (`CONTROL_FLOW`)

RFC 0011 `<Environment>` items 1–8. `CONTROL_FLOW` requires `ENV_PARAMS`, so every Step has
an **Environment selection** (`job::EnvironmentSelection`): the part of RFC 0010's job
creation for one Step whose outcome depends on whether the Step runs, made once its
`enableIf` is `true` (Template Schemas §7.4.1 steps 2 and 4–8, less the Step Environments' `enableIf`, the checks over the whole
set, and the Step's own host requirements). It is the Job Environments the Step's Sessions
enter, with its effective Environment parameter values for them, the entered
Environments' host requirements resolved with those values
(`job::EnvironmentHostRequirements`), their wrap-hook layers, and any errors found.

Its inputs are concrete at job creation: an `environment:` entry's values and `enableIf`,
and the `let` bindings they read, may not read `Steps.*`, `Loop.*`, or `RawLoop.*`
(template validation pass 8, RFC 0011 `<Environment>` item 2). So `create_job` works out
the selection of every Step, top-level and loop body, whatever its `enableIf`:

1. For each Step template it evaluates the Step's entries (§7.4.1 step 2) in a table
   holding the Step's `let` bindings that read no run-time symbol
   (`binding::creation_scope_symtab`), and leaves the Step Environments' `enableIf`
   undecided, since that belongs to the Step's remaining group.
2. It takes §7.4.1 steps 3–7 for the Step over those entries, as `ENV_PARAMS` job creation
   does (see [Environments and their values](#environments-and-their-values-env_params)):
   external Environment resolution against the attached Environment Templates, the Step's
   Environment set, its effective values with constraint 7, each Job Environment's
   `enableIf` and `exclusiveGroup`, and the checks of the values. Its errors are filed per
   Step, including an enabled entry's ambiguous Environment name, which Template Schemas
   §3.2.1 item 3 makes an error only for an enabled entry, so a skipped Step never reports it
   (RFC 0011 `<Environment>` item 3). `StagedErrors::errors_by_step` takes each Step's errors
   for its selection.
3. `combine_step_host_requirements` resolves each entered Environment's host requirements
   for the Step, and keeps them per source rather than combining them with the Step's own.

An error that holds for several Steps, such as an Environment's `enableIf` that fails, or is
`false` for an `ALWAYS` Environment, its `hostRequirements` failing to resolve, or a
non-literal parameter `default` that fails its definition, is filed once per Step, naming
only that Step ("Evaluated for Step 'A'." on an `enableIf`, "Resolved for Step 'A'." on
`hostRequirements`, "for Step 'T', which does not supply this parameter"), since each Step's
selection is applied or never made on its own. Without `CONTROL_FLOW` it is filed once,
naming every Step it holds for (a failed `default`, the first). A Step's selection errors keep
the paths and order `create_job` reports them in (`JobTemplate ->` first when Environment Templates are attached).

The Steps are then bound (see [Step input binding](#step-input-binding-control_flow)) with
their selections. A selection is applied when its Step's `enableIf` is decided `true`, at
creation or later, and its errors then fail the Step's enablement group. A top-level Step
whose `enableIf` is decided at creation has its selection applied there, and its errors are
reported with the others of `create_job`. A Step still pending its `enableIf` keeps its
selection in `PendingBinding::environment_selection`; one with nothing to apply is not
stored (`EnvironmentSelection::is_empty`). A loop's body Steps' selections are kept in
`job::Loop::body_environment_selections`, body order, when any has something to apply, and
each body Step instance applies its Step's. A skipped Step never applies its selection, so
its errors are not reported. A selection holds what job creation decided about the Job's
Environments for the Step (`environment_statuses`, without the Step Environments, `None`
when empty or when the selection has errors) and the entered Environments' discarded host
requirements (none when it has errors), and applying it keeps them on the Step, as above: at creation, at a later
binding call, and for each body Step instance. Until then a Step's `environment_statuses` is
`None`, and a skipped Step's stays `None`. Its Step Environments are listed once its remaining
group decides them; until then they are left out of `environment_statuses`. Job creation and
the later binding calls report no warnings. An enabled `required: false` entry that names
nothing (Template Schemas §3.2.1 item 2) is recorded in the selection's and then the Step's
`optional_entries_not_found`, and `check_environment_templates` warns about it only for a Step
known to be enabled; an attachment named like a Job Environment (item 4) only
`check_environment_templates` reports, whatever the Steps' `enableIf`. A `let` binding that an entry reads and that fails at
Job creation (`10 // Param.D` with D 0) fails the Step's selection with the binding's error at
`steps[i] -> let[j]`, as it stops an `ENV_PARAMS` Step before its entries are resolved
(`binding::creation_scope_symtab`); its entries are then not evaluated, and a skipped Step
reports nothing.

Each attached Environment's carried-forward resolved-value checks (see [Resolved-value checks
on carried-forward fields](#resolved-value-checks-on-carried-forward-fields)) are made once,
at job creation, as without `CONTROL_FLOW` and through the same code
(`Submission::check_attached_environments_carried_forward`), whichever Steps enter the
Environment and whenever their selections are applied: at creation, at a later binding call,
for a loop's body Step instances, or never, for a skipped Step. They read only the Job
Parameters, `Job.Name` and `Job.EnvNames`, so no Step's selection repeats them. A Step's
failed `let` binding fails only that Step's selection, so it does not stop them or the
attachments' literal `default`s: they are reported with it when the Step's selection is
applied at creation, and on their own, with the binding's error kept in the selection, when it
is applied later. Without `CONTROL_FLOW` the binding leaves the attachments unapplied and
neither is reported (see [Error order](#error-order)).

The checks that depend on whether a Step runs are made before job creation only for a Step
known to be enabled (see [validation.md](validation.md#known-to-be-enabled-control_flow)):
the error for a disabled entry of an `ALWAYS` Environment, constraints 5–7, the
single-wrap-layer rule, and literal combined host requirements. Job creation makes them for
every Step whose selection is applied.

After the selections and groups it makes, job creation makes ENV_PARAMS's evaluation once for
the Job (see [Evaluated for the Job](#evaluated-for-the-job)) whatever any Step's `enableIf`
(Template Schemas §4 `CONTROL_FLOW` rule 3, RFC 0011 `<Environment>` item 3). The
selections it works out for Steps whose selection it does not apply do not count, so
`env_params::evaluate_enable_ifs_for_job_with_control_flow` and
`host_requirements::requirements_once_for_job` make it:

- for each Job Environment and attached Environment whose `enableIf` no Step whose selection is
  applied at creation evaluated (`DeclaringEnvironment::evaluate_enable_if_for_job_unless`), with
  "Evaluated once for the Job, since no Step whose Environment selection is made at Job
  creation evaluated it, with every Env.Param.* and Env.RawParam.* unresolved." appended to
  an error;
- for each one whose `hostRequirements` no such Step resolved (`combine_step_host_requirements`
  returns the Steps it resolved each one for), with "Resolved once for the Job, since no Step
  whose Environment selection is made at Job creation resolved them, with every Env.Param.*
  and Env.RawParam.* unresolved." appended;
- for the Step Environments of each Step whose remaining group is not evaluated at creation: a
  Step whose remaining group waits for step input binding, a skipped Step, a Step whose earlier
  group or selection failed, a Step job creation does not reach because an earlier Step or loop
  aborted it, and every Step of a loop's body. A remaining group that is
  evaluated and fails counts as evaluated; the single-layer rule's error found before the
  group's inputs are concrete (`GroupFailure::evaluated`) does not. The `enableIf` is evaluated in the Job's template
  scope with the Step's `Step.Name` concrete (a body Step's too), every `Steps.*`, `Loop.*`
  and `RawLoop.*` value the Step may read as `unresolved[T]` of its type, and each of the
  Step's `let` bindings, evaluated there, as `unresolved[T]` of the type of its value (a
  binding that fails is `unresolved[any]`, and its error is left to the group that evaluates
  it). An error gets "Evaluated once for the Job, since the Step's stepEnvironments and script
  fields are not evaluated at Job creation, with the Step's let bindings and its Steps.*,
  Loop.* and RawLoop.* values unresolved." appended. This replaces the evaluation for a stopped
  Step of [Evaluated for the Job](#evaluated-for-the-job), which a stopped Step gets as a Step
  whose remaining group is not evaluated.

Each is filed as without `CONTROL_FLOW`, after every Step's step 6 or step 8 errors (a Step
Environment's by Step, in template order, then by entry), and is not
dropped with a skipped Step's errors. It decides nothing for any Step: a Step whose selection or
remaining group comes later evaluates these fields with its own values.

#### advance_step_binding

```rust
pub fn advance_step_binding(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    step_index: usize,
    inputs: &StepInputs,
    committed_task_count: u64,
) -> Result<job::Step, BindingError>
```

The public wrapper over the core for a pending Step of an existing Job. It
rebuilds the job table from the parameter values, `job.name` and, as job
creation binds it only for a Job Template that lists ENV_PARAMS, `Job.EnvNames`
from the names of `job.job_environments` (the attached Environments first, as
at Job creation), and the limits and budgets from `ctx`. It returns a new Step for the caller to swap
in: more known, `Bound`, or `Skipped`; a `Bound` or `Skipped` Step, or a
call with no new inputs, comes back unchanged. On every call, `inputs` must
hold each producer in the Step's `input_producers()` whose state is known
(Tasks known, succeeded, or skipped), including producers whose values
`create_job` used and those of groups already known, because the Step's table
and its `let` bindings are rebuilt from `inputs`. A known group whose input
is missing from `inputs` is a caller error. On the first failing group it
returns `BindingError { step, subject, group, errors }` (`subject` is
`BindingSubject::Step`): the Step is `FAILED` at once.
`errors` holds the group's `ModelError`, a `ModelValidation` error with a
path per field (see each group above); where evaluating an expression
failed, the message quotes it with a caret. Its `Display` is `Step '<name>' failed in its
<group> group:` followed by each error. A caller error says nothing about the
Step and does not fail it: its error is a `ModelError::Compatibility`,
`BindingError::is_caller_error()` is `true`, and its `Display` begins
`Binding Step '<name>' was refused in its <group> group:`. These
are a Step index past the Job's (with `step` `#<index>`), a template whose
Step there has another name (both in the enablement group), and a known
group's input missing from `inputs` (in that group: `the remaining group of
Step 'C' was evaluated with 'Steps.P.Output.Gpu', which the given inputs do
not hold; on each call, pass every producer in the Step's input_producers() whose Tasks are known or that has succeeded or been skipped.`).

#### StepInputs and add_producer

`StepInputs` holds the concrete `Steps.*` values a binding reads, per
producer. `add_producer(producer, state)` fills them, typed as RFC 0011 §The
`Steps.*` scope table types them:

* `ProducerState::Succeeded { task_outputs }` (a bound producer):
  `Output.<V>` and `RawOutput.<V>` for each declared output — the Task's
  value for a producer without a `parameterSpace`, otherwise a list with one
  element per Task in iteration order (chunking disabled), typed by the
  declared type, so zero Tasks give a typed `[]`. Each value is converted to
  the declared type with EXPR coercion. Plus its `TaskParam`s.
* `ProducerState::TasksKnown` (bound, or pending with `tasks: Known`):
  `TaskParam.<N>` and `TaskRawParam.<N>` for each Task parameter, a list
  with one element per Task from `StepParameterSpaceIterator::
  new_with_chunk_override(space, Some(1))`; a `CHUNK[INT]` parameter's
  one-value range becomes its `int`. A pending producer's parameter space is
  read from `PendingBinding.tasks`, so a consumer's Tasks can become known
  before its producer is bound.
* `ProducerState::Given { task_outputs }` (a bound producer): as
  `Succeeded`, for a caller that simulates the producer with only some of its
  outputs (`openjd run --step-inputs`). A declared output absent from every
  Task's map stays unknown (not concrete), so a binding that reads it still
  waits on it; one present in some Tasks' maps but not others is refused. A
  producer with zero Tasks gives every output, a typed `[]`.
* `ProducerState::Skipped` (a skipped producer): every symbol is `null`.

A type that is or contains `path` gets a value only in its `Raw` form (the
submission-context form, as a `path` value in the Posix format the model
evaluates in, with its text unchanged, since the EXPR evaluator refuses a
`path` value in another format than its own ("Path format mismatch"). A
reported URI output carries `PathFormat::Uri`; EXPR recognizes a URI by its
text, so nothing else changes. A path stored through a reverse rule whose
source format is WINDOWS (a Windows submitter, RFC 0012 §Path values) carries
`PathFormat::Windows`. It is relabelled too, so a group, a `null` check, and a
job output read it, with its text exact, as a Windows submitter's `PATH` job
parameter is used. This is a prototype choice: a path operation such as `.name`
parses such a value as a POSIX path, the format the model evaluates in, as for
a `PATH` job parameter from a Windows submitter (`P:\shot\out.exr` has no
`/`, so its `.name` is the whole text). Path operations in the value's own
format would need the EXPR evaluator to accept other formats. A `PATH` Task
parameter's values are `path` values in the Posix format); its `Output` or `TaskParam`
is concrete (`is_concrete`) but has no value (`get` returns `None`), because
it is derived on the worker host. `add_producer` replaces a producer added
before. `TasksKnown` on a skipped producer is the same as `Skipped`, since its
`TaskParam` is concrete as `null` (and `tasks_known()` is `Some(0)`). It
refuses, as a `ModelError::Compatibility`, a state that does not match the
producer's binding, a `task_outputs` without one map per Task, a Task that
lacks a declared output (under `Given`, one another Task has), a value for a name the
Step does not declare, an `ExprValue::Unresolved`
value at any depth of a list (an output value is concrete), and a value that does not convert. It does not check that the producer is a
dependency of anything, because job outputs read any Step.

A producer's `TaskParam` lists hold one value per Task, so adding them (`TasksKnown`, and
`create_job`, `advance_step_binding` and `start_iteration` for a Step whose groups read
`Steps.P.TaskParam.*` or `TaskRawParam.*`) costs memory linear in the producer's Task count,
before any expression reads them (`openjd run` peaked at 0.67 GB for one `INT` list of
12,000,000 Tasks, just within the default limit below: the list is held as its `i64`s, in a
`TaskParam` and a `TaskRawParam` copy, and copied into each reader's inputs and symbol table). An expression that reads such a list, even one element
of it, counts the whole list toward EXPR's memory limit (`CallerLimits::max_eval_memory_bytes`,
EXPR's default 100,000,000 bytes when unset; RFC 0011 §Limits item 2): 64 bytes and, per
value, 8 for an `int`, 24 for a `float` (not counting its spelling), and a string's size and
length. So
`StepInputs::add_tasks_known_within`, which `create_job`, `start_iteration` and `openjd run`
use, does not build a producer's lists when they need more than that limit together, counted
as EXPR counts them (`task_param_list_bytes`): for each Task parameter, 64 bytes and, per Task,
8 for an `INT` or `CHUNK[INT]` value, a `Float64`'s size and the length of a `FLOAT`'s
spelling, if it keeps one, or a `String`'s size and the length of a `STRING` or `PATH` value:
what the lists hold. A `FLOAT` element keeps its range spelling (at most 1,024 characters), as
EXPR passes a copied float through (Expression Language §1.3.4), so
`{{Steps.P.TaskParam.F}}` renders a range written `1.50` as `1.50`. EXPR's own count of a
`float` list leaves its spellings out, so for spelled floats the bound is stricter than EXPR's
limit (an openjd-rs limit, in the safe direction). When every
parameter's values have one size the count is arithmetic; otherwise the space is walked
without building anything, and the walk stops once the count passes the limit, so it costs no
more than building the lists would. A producer added for several consumers is counted
once (`add_tasks_known_cached` reuses the count). Counting their sum, not each list, bounds what is built
whatever the number of parameters and the length of their values; the lists are built in one
walk of the space, an `INT` or `CHUNK[INT]` column as its `i64`s. One `StepInputs` also holds at most that limit of such lists in all:
a producer whose lists fit alone but would take the lists the `StepInputs` already holds from
other producers over the limit is refused too. The bound applies to every way a producer's
lists are added: `add_tasks_known_within` (`TasksKnown`), and `add_producer_within` for any
state, including `Succeeded` and `Given`, whose outputs are added either way; only
`add_producer` itself builds them unbounded. `create_job` and `start_iteration` keep one
`StepInputs` that builds each producer once for every consumer and counts the lists of the
inputs it is given (an iteration's instance starts from its loop's inputs), a job output
evaluation builds one, and `openjd run` keeps one for the run and adds succeeded producers
and `--step-inputs` with `add_producer_within`, so each of these holds at most the limit,
however many producers a template has. **This total is an openjd-rs limit that the RFCs do not
state**: a template whose consumers each read a different producer that fits the limit can
fail here when a scheduler with more memory would run it, and which producer is refused
depends on the order the producers are added in (template order at Job creation). It fails
in the safe direction, never with a wrong value. Such a producer's `TaskParam` and
`TaskRawParam` symbols are concrete with no value, and `StepInputs::refusal` gives `Step 'P'
has <n> Tasks, so its Steps.P.TaskParam lists need more than the expression memory limit of
<m> bytes together; they are not built, and no expression can read them.`, or, for the total,
`Step 'P' has <n> Tasks, so its Steps.P.TaskParam lists need <b> bytes together, and with the
<h> bytes of other Steps' TaskParam lists already built that is more than the expression
memory limit of <m> bytes; they are not built, and no expression can read them.` Each reader puts such a symbol in its symbol table
as a refused symbol (`SymbolTable::set_refused`, through the crate-private `StepInputs::put`),
so an expression fails only when it reads it, as EXPR's memory limit would fail it if the
list were there: `'<symbol>' cannot be read: <that message>`, with the expression line and a
caret under the symbol, at the field of the expression and the stage that evaluates it
(Template Schemas §3). An expression that only mentions it, in a branch it does not take
(`Param.Use and len(Steps.P.TaskParam.F) > 0` with `Use` false), does not fail. So a group of a
Step or loop fails as that group's failure at the field that reads it (`enableIf`, a task
parameter's `range`, a loop variable's `initial`), and a skipped reader never fails, one that
runs from the start fails Job creation, and a pending one fails at binding; an iteration
boundary fails at the field that reads it; and a job output at its `value`. A script or Step
Environment's expressions are resolved on the worker, so `attach_step_inputs` stores the
refused symbol in the Step's `resolved_symtab`, whose transport format carries it, and the
session fails the action whose expression reads it. The message is not shortened as an
evaluation message holding a value is (`StepInputs` writes it from the template's names and a
count). A caller that adds such a producer with plain
`add_producer(TasksKnown)` builds its lists. Each producer's lists
are built once per `create_job` call and once per iteration start, however many consumers
read them.

#### attach_step_inputs

```rust
pub fn attach_step_inputs(step: &job::Step, inputs: &StepInputs) -> Result<job::Step, ModelError>
```

A bound Step that reads `Steps.*` in its script or Step Environments (its
host-scope fields) needs those values in `resolved_symtab` before its Tasks
run; `create_job` and `advance_step_binding` put none there.
`attach_step_inputs` finds the symbols those fields read
(`collect_all_accessed_symbols`) and copies each value from `inputs`. For a
path-typed `Steps.P.Output.X` or `TaskParam.N`, `inputs` holds only the `Raw`
twin, so the twin is stored instead, as `include_raw_param_fallbacks` does
for `PATH` `Param.*`. Every path-typed `Raw` value it stores is stored as a
`string` (or list of strings, or list of lists of strings) and recorded in
`job::Step::path_inputs` with its type (`path`, `list[path]`, or
`list[list[path]]`), which the session uses to build the `path` values and
map `Output` and `TaskParam` forward. A skipped producer's `null`s are
stored as they are and are not recorded. A symbol whose value `inputs` refused
(`StepInputs::refusal`) is stored as a refused symbol, which fails the action whose expression
reads it on the worker. Every `Steps.*` value in
`resolved_symtab` and every `path_inputs` record comes from this call's
`inputs`, so attaching again replaces an earlier call's (calling it again with
the same inputs gives the same Step). It errors, as a `ModelError::Compatibility`,
on a Step that is not bound and on a symbol that is not concrete in `inputs`,
naming it.

#### Reporting

`job::Step::tasks_known()` is the Task count once Tasks are known (`Some(0)`
for a skipped Step). `job::Step::binding_report()` is, for a pending Step,
each group's `GroupReport`: `Known`, or `Waiting { on, for_enablement }`
with its missing `Steps.*` symbols and whether it also waits for the
undecided `enableIf`. `job::Step::input_producers()` lists the producers
whose `Steps.*` symbols the Step reads: those its host-scope fields read (for
`attach_step_inputs`) and, for a pending Step, those any of its groups read,
known or not (`PendingBinding::producers`, which `create_job` and
`advance_step_binding` record). It is what a caller passes on each call; none
for a skipped Step. `job::Step::input_symbols()` lists the
`Steps.<Step>.<Member>.<Name>` symbols themselves: those its host-scope fields
read (what `attach_step_inputs` needs concrete) and, for a pending Step, those
its groups still wait on (a known group's inputs are not listed); none for a
skipped Step.

### Loops (`CONTROL_FLOW`, RFC 0013)

A loop is a node of the step graph, bound like a Step (RFC 0013 §Loop binding). Its body
Steps run once per iteration: each iteration has an instance of every body Step, which is
a `job::Step` bound by the same core as a top-level Step (`bind_step`, over a `StepSite`
that names the Step's template, its location, its error path, and for an instance its
iteration's `Loop.*` values). The caller keeps the loop's progress between iterations,
as it keeps a Step's state. The functions are in `create_job/loops.rs`.

#### Loop binding

`create_job` and `advance_loop_binding` bind a loop with three groups, in order:

1. **Enablement** (`MaterializationGroup::Enablement`): `enableIf`, an expression field
   of type `bool` evaluated as a Step's is (see Step input binding), with `Step.Name` the
   loop's name. While its `Steps.*` inputs are not concrete, the loop is `PendingInputs`
   and nothing else of it is evaluated. `false` makes it `Skipped`.
2. **Bound** (`LoopBound`): `maxIterations`, a literal or a format string of type `int`,
   from 1 to 1,000 (`maxIterations must be from 1 to 1000; it is <n>.`, with the
   expression on a line after it for a format string). It reads no `Steps.*` symbol, so it
   is evaluated as soon as `enableIf` is `true`.
3. **Start** (`LoopStart`): each variable's `initial`, in declaration order, with its
   type as the target type, converted with EXPR's implicit coercion and checked against
   its constraints (messages prefixed `Loop variable '<V>': `), a RANGE_EXPR value's
   lengths in its canonical form and as written, as a job output's are
   ([job-outputs.md](job-outputs.md) step 3), which also holds for `next` and for a loop
   output's `value`; then
   `CallerLimits::max_loop_memory_bytes` after each of them, then
   `CallerLimits::max_loop_value_bytes` on the initial values (see Limits); then, for a
   `while` loop, the first `while` with `Loop.Iteration` 0 and the initial values. Its
   inputs are the `Steps.*` symbols of the `initial`s and the `while`. `while` and
   `until` are expression fields of type `bool`, evaluated and reported as an `enableIf`
   is (at `steps[i] -> loop -> while` or `-> until`); `maxIterations`, `initial`, `next`,
   and the output `value`s are format strings.

A group whose inputs are concrete at Job creation is evaluated then, and a failure in any
of the three fails `create_job` (it is reported alone, as an `enableIf` error is). Later,
`advance_loop_binding(job_template, job_parameter_values, ctx, job, loop_index, inputs)`
evaluates the rest as the loop's dependencies (`job::Loop::input_producers()`) become
known, and returns the loop `PendingInputs` with more known, `Bound`, or `Skipped`, or a
`BindingError` (step: the loop's name) that fails the loop finally. Called on a bound or
skipped loop it returns it unchanged. `create_job` evaluates nothing of a body Step,
including the carried-forward checks it runs for every other Step: those are evaluation,
found when iteration 0 starts (RFC 0013 Open Question 6). A body Step's Tasks are not
counted in `max_task_count` at creation, and the `minLength` of a loop's `APPEND` outputs
is never checked there.

A bound loop whose first `while` is `false` has zero iterations
(`BoundLoop::has_iterations`): once its dependencies are satisfied, the caller calls
`end_without_iterations(job_template, job, loop_index)`, which checks each `APPEND` output's `minLength`
against `[]` and gives a `LoopResult` with zero iterations, each `LAST` output `null`, and
each `APPEND` output `[]`.

`job::Loop::tasks_known()` is `Some(0)` for a skipped loop and `None` otherwise, since a
loop's Tasks are not known until it ends. `job::Loop::binding_report()` reports the three
groups as `job::Step::binding_report()` does a Step's.

#### Iterations

`LoopProgress::new(&job_loop)` gives iteration 0 with the `initial` values and no outputs.
Every loop function that takes a `LoopProgress` checks its shape: exactly the loop's
variables, each of its declared type, and exactly its outputs (`LAST` `null` or of its
type, `APPEND` a list of its type); anything else is a caller error, so a progress
restored from a scheduler's records cannot be mistaken for a loop failure.
`start_iteration(.., loop_index, &progress, inputs, committed_task_count)` creates an
instance of every body Step for `progress.iteration`, in body dependency order, each bound
as `create_job` binds a top-level Step: every group whose inputs are concrete then is
evaluated (RFC 0013 §Iterations item 3), including the carried-forward checks of its
script and Step Environments. `inputs` holds the loop's dependencies; an instance skipped
by its `enableIf`, or whose Tasks are known, makes its symbols concrete for the instances
of the same iteration that read them. The result is a `LoopIteration` with one instance
per body Step, in body order.

- An instance is named by its body Step's name, unique in the template, so
  `StepInputs::add_producer`, `attach_step_inputs`, and `Step::input_producers()` work
  on it unchanged, and `Steps.<Body>.*` within the iteration needs no new symbol form.
  `Step.Name` in an instance is the body Step's name (plan A20).
  `LoopIteration::instance_name(j)` is `<Loop>[<N>].<Step>`, and a `BindingError` from
  an instance names it so.
- Its symbol table is the job table, `Step.Name`, the iteration's `Loop.Iteration`,
  `Loop.<V>`, and `RawLoop.<V>`, and the concrete `Steps.*` values its groups read. A
  variable whose type is or contains `path` has only `RawLoop.<V>` there, in the
  submission path context. When the instance is bound, a path-typed variable that its
  worker-resolved fields read, as `Loop.<V>` or `RawLoop.<V>`, is stored in its
  `resolved_symtab` as `RawLoop.<V>`, a `string` or list of strings, and recorded in
  `job::Step::path_inputs`; the Session derives `Loop.<V>` from it (see
  [../sessions/session.md](../sessions/session.md)). `attach_step_inputs` keeps these
  records and replaces only the `Steps.*` ones.
- Task-count limits apply per instance as its Tasks become known:
  `max_step_task_count`, and `max_task_count` with `committed_task_count`, which counts
  the Tasks of every Step and earlier instance whose Tasks are known; `start_iteration`
  adds each instance's Tasks to it as it goes (plan A19). An instance over a limit fails,
  and the message names it as `<Loop>[<N>].<Step>`.
- `CallerLimits::max_loop_memory_bytes` is checked as each instance is bound, with the
  iteration's values and the symbol tables of its instances so far (see Limits); an
  instance that takes the loop over it fails in its remaining group.

`advance_body_step_binding(.., loop_index, &progress, &iteration, body_index, inputs,
committed_task_count)` is `advance_step_binding` for a pending instance: `inputs` holds the
loop's dependencies and the instances of the same iteration in the instance's
`input_producers()` whose state is known. The caller swaps the result into
`iteration.steps`. Every instance group error is a `BindingError` that fails the
instance, and so the loop, finally (RFC 0013 §Failure); so does going over
`max_loop_memory_bytes` with the bound instance's tables in place of the pending one's.

#### The iteration boundary

When every instance of the iteration has succeeded or been skipped, the caller calls
`evaluate_iteration_boundary(.., loop_index, &progress, inputs)`, with `inputs` holding
the loop's dependencies and every instance of the iteration (`add_producer`, succeeded or
skipped). With `Loop.*` holding the iteration's values, it evaluates, in RFC 0013's
order:

1. Each loop output's `value`, with its type (under `APPEND` its element type) as the
   target type, converted, and checked: under `LAST` every constraint property, under
   `APPEND` the `item` constraints on the new element (`check_element`) and `maxLength`
   on the grown list, then `max_loop_memory_bytes` with it in place of the output's value
   (see Limits). It becomes the iteration's value. Then the size limit.
2. `until`, if present: `true` ends the loop, with no `next`, and it succeeds with `N + 1`
   iterations once each `APPEND` output's `minLength` holds.
3. Every variable's `next`, each reading iteration `N`'s values, converted and checked
   against its constraints, then `max_loop_memory_bytes` with it in place of the
   variable's value. Then the size limit on the new values and the outputs so far
   (plan A21).
4. `while`, if present, with the new values and `Loop.Iteration` `N + 1`: `false` ends the
   loop as in step 2.
5. The bound: if `N + 1` is `maxIterations`, the loop fails (`Loop '<L>' has run
   maxIterations (<n>) iterations without ending, so it fails.`, followed by a line holding
   the expression when `maxIterations` is a format string).

It returns `BoundaryOutcome::Continue(LoopProgress)` for iteration `N + 1`, or
`Succeeded(LoopResult { iterations, ended_by, outputs })`. The first error stops it and
fails the loop finally: a `LoopError` with the loop's name, the iteration, the field
(`LoopErrorField`), and the error, a `ModelValidation` at the field's path
(`steps[i] -> outputVariables[k] -> value`, `steps[i] -> loop -> until`,
`steps[i] -> loop -> variables[k] -> next`, `steps[i] -> loop -> while`,
`steps[i] -> loop -> maxIterations`, `steps[i] -> outputVariables[k] -> minLength`, or
`steps[i]` for either size limit). An evaluation error quotes the expression with a caret;
a conversion or constraint error ends with a line holding the expression. A symbol a
boundary expression reads that is not concrete in `inputs` is a caller error.

A loop's outputs reach its consumers like a Step's:
`StepInputs::add_loop_producer(&job_loop, LoopProducerState::Succeeded { outputs })` (or
`Skipped`) sets `Output.<V>` and `RawOutput.<V>` to each value itself, with no per-Task
list; a path-typed output is held only in its `Raw` form and derived on the worker, unless
it is `null`. `LoopProducerState::Given { outputs }` is the same for only the outputs
`outputs` holds; the others stay unknown (`openjd run --step-inputs`). As `add_producer`,
it refuses an `ExprValue::Unresolved` value and a name the loop does not declare as a
`ModelError::Compatibility`, and under
`Succeeded` it refuses a `null` `LAST` output of an `until` loop, which ran at least one
iteration (RFC 0013 §`Steps.*` in and around a loop); `Given` accepts one, for the `T?`
type an `enableIf` gives it. `create_job` uses a skipped loop's `null`s for the Steps and job outputs
that read it.

#### Failure, recovery, and consumption

Every error the loop functions return for a loop is final (RFC 0013 §Failure): a loop
group, an instance group, a Task-count limit, the boundary, `minLength`, the size limit,
and the bound. The model never sees a Task attempt, so the one recoverable failure, of
the Tasks of an instance of the iteration in progress, is the caller's to handle; the CLI
has no retries. `BindingError::is_caller_error()` and `LoopError::is_caller_error()` tell
a caller error, which says nothing about the loop, from a failure. A loop's own
`BindingError` has `subject` `BindingSubject::Loop` and names the loop as one (`Loop 'L'
failed in its start group:`, or `Binding loop 'L' was refused in its enablement group:`
for a caller error, whose group is always `Enablement`). A body Step instance's has
`BindingSubject::Step` (`Step 'L[0].B' failed in its Task enumeration group:`).

`job::Loop::expression_inputs(job_template, &LoopExpression)` lists the `Steps.*` symbols
that one of the loop's expressions (`enableIf`, an `initial`, `while`, `until`, a `next`,
or an output `value`) references, by symbol collection, so a scheduler that allows
re-runs can mark them consumed when it evaluates the field (RFC 0013 §Retries and
re-runs, RFC 0012 rule 3).

#### Limits

`CallerLimits::max_loop_value_bytes` (RFC 0013 §Limits item 4) bounds the total of a
loop's variable and output values, each measured as its JSON serialization (numbers,
strings, booleans, and arrays; a string or path as a JSON string with its quotes and RFC 8785
escapes; a float as its number, whatever spelling it keeps): each variable's value; each `LAST`
output's value, or nothing while it is `null`; and the sum of each `APPEND` output's
elements, so an `APPEND` output with no elements counts nothing (its brackets and commas
are not counted). It is checked
after the `initial` values, and at each boundary after step 1 and after step 3. `None`
is no limit; the CLI sets 100,000,000 bytes (`specs/cli/check.md` § Caller-Limits Policy).
This is RFC 0013's measure, so a loop the RFC says every scheduler must accept (at least
1 MiB by it) is never refused. It does not bound what a loop holds in memory, which is a
multiple of it: a list element measured as 2 bytes (`1,`) is held as an `ExprValue` slot or a
typed element of 8 to 64 bytes, a float with its spelling of up to 1,024 characters (see
`outputs.md`), and each value is held in several copies.

The measure is computed without building the JSON (`loops::json_len`), and follows RFC
8785 rather than `serde_json`, whose number forms differ (`serde_json` writes the float
`2.0` as `2.0`, RFC 8785 as `2`): a float in ECMAScript's `Number::toString` form, an int
in plain decimal (RFC 0011 §Limits), and a string with RFC 8785's escapes, which are
`serde_json`'s too. The float form was checked against Node's `JSON.stringify` on about
20,000 floats from `5e-324` to `1.8e308`, with no difference; the unit test
`loop_value_size_uses_rfc_8785_forms` pins the forms at their boundaries. A `PATH` output's
stored-form size (RFC 0012 §Limits item 2) is a JSON string, which `serde_json`
serializes as RFC 8785 does. The same measure bounds a Job's job output values
(`CallerLimits::max_job_output_bytes`, [job-outputs.md](job-outputs.md)).

`CallerLimits::max_loop_memory_bytes` bounds that memory. **It is an openjd-rs limit that the
RFCs do not state** (`job/create_job/loop_memory.rs`). It measures what the process holds for
a loop:

- **One copy** of a value (`held_len`) is a 64-byte slot (at least an `ExprValue`, a
  `serde_json::Value`, a `Float64` and a `String`), plus each of its heap allocations: a
  string or path's buffer (its capacity, which can be more than its text), a float's kept
  spelling (`Float64::kept_spelling_len`), and a list's buffer of a 64-byte slot per element
  (an upper bound for every form a list takes: its typed elements of 1 to 24 bytes, the
  `ExprValue` buffer EXPR builds a typed list from (EXPR-1), and the `serde_json::Value`
  elements of a resolved symbol table), with each element's own allocations. The loop
  shrinks each list buffer of a value it evaluates to the list's length before it stores
  the value (`loop_memory::shrink_lists`), since a list EXPR builds by `+` keeps a buffer
  of about twice its length; a `LIST[BOOL]`'s 1-byte elements never reuse EXPR's
  `ExprValue` buffer, so its own is left as it is. An `APPEND` output grows by one slot. A
  `RANGE_EXPR` value held in its own form counts its heap as EXPR's `memory_size` does:
  both of its buffers as one block, which leaves out up to 16 bytes of the second block's
  header and rounding. An allocation
  of `n` bytes counts as glibc lays out its block: `n + 8` rounded up to 16, and at least 32.
  A `null` `LAST` output counts its slot. One copy of a resolved symbol table (`table_len`)
  is measured the same way over its JSON: a slot per JSON value, a string's block, an
  array's buffer of a slot per element, and an object's B-tree (`serde_json::Map` is a
  `BTreeMap`): one 736-byte node for up to 11 entries, and past 11 one node per 5 entries
  in all, with each key's block.
- **The loop's values.** Each loop variable and loop output value counts 12 times
  (`loop_memory::COPIES`): the Job's start values (in iteration 0; later they are the
  `initial` values, which were checked when the loop was bound), the loop's progress, the simulator's
  record of the iteration, the `Loop.<V>` and `RawLoop.<V>` symbols of each table a body
  Step instance is bound and checked with, the boundary's table and its new values, and
  the transient copies the log line and the CLI's iteration-0 probe for `--step-inputs`
  build.
- **The body Step instances' tables.** A body Step instance's resolved symbol table holds
  every value its fields read, its Step Environments' included (they have no table of
  their own): `Loop.*` and `RawLoop.*` values (each key its own copy), `Param.*` values,
  and the values of its step-level `let` bindings, however they were computed. Each
  instance's table counts once. The instance whose Task runs holds more: `RUNNING_COPIES`
  (7) more copies of its table (a caller's copy of the instance, the Session's table built
  from it, and the copies binding it took), and 2 more (`ENVIRONMENT_COPIES`) for each of
  its Step Environments (a Session keeps a table built from the Step's for each Environment
  it has entered, and maps a path value forward). Since `openjd run` runs one Task at a
  time, only the largest instance's counts; a caller that runs several instances' Tasks at
  once holds more.

The numbers were measured: over `openjd run` of loops of large `LIST[FLOAT]`, `LIST[INT]`,
`LIST[BOOL]`, `LIST[STRING]`, `LIST[PATH]` and `STRING` values (`until` and `while` loops,
`LAST` and `APPEND` outputs, floats of 1,024-character spellings, body Steps with up to 40
Step Environments, `let` bindings that copy or build large values, and a pending instance
bound at run time), the peak heap, counted with an allocator that counts each block as glibc
lays it out, was at most 80% of this measure, with one exception: the iteration's log line
prints its values with JSON's escapes, so a string of control characters takes up to 6 times
its bytes there, and the line is built in several full copies. A run of such a `STRING`
value reached 1.54 times the measure (about 100 MB more, at the CLI's 100 MB RFC limit), and
one of a `LIST[STRING]` of such strings 2.62 times (about 300 MB more), so the excess is a
few times the RFC limit at most. The ended iterations `openjd run` keeps for its
result are not counted here; they have their own budget (`specs/cli/run.md`, the
**Limits** paragraph of "CONTROL_FLOW: loops").
The boundary's check counts only the loop's values: `openjd run` drops the instances' tables
once they have all ended, before it evaluates the boundary. A caller that keeps them holds
more.

It is checked as each value is evaluated, so a loop over it fails without taking more than
the value or table it has just made:

- after each `initial`, so a loop over it fails before it evaluates the rest;
- at each boundary, after each output's `value` and each `next`, with the new value counted
  in place of the one it replaces;
- as each body Step instance is bound, by `start_iteration` and by
  `advance_body_step_binding`, with the iteration's values and the tables of its instances
  so far. The instance's table is built before it is measured, so this check fails a loop
  that already holds it.

Exceeding it fails the loop, or Job creation. After an `initial` or at a boundary the message
is `Loop 'L': its loop variable and loop output values take <n> bytes of memory, counting
each copy this implementation holds, over its limit of <m> bytes.`, at `steps[i]`; at a
boundary the loop error names the size of its values (`LoopErrorField::ValueSize`), as for
`max_loop_value_bytes`. As an instance is bound it is `Loop 'L': the loop variable and loop
output values of iteration <N>, with the symbol tables of its body Step instances so far,
take <n> bytes of memory, counting each copy this implementation holds, over its limit of
<m> bytes.`, at the body Step's path (`steps[i] -> loop -> steps[j]`), as a failure of the
instance's remaining group, the group whose evaluation builds its tables. When the values
evaluated so far are over both limits, the memory limit's error comes first: the RFC
measure's check after the loop outputs comes before `next` is evaluated, so a loop whose
outputs are over only the RFC limit fails with its error. `None` is no limit. The CLI sets 16
GiB (`specs/cli/check.md` § Caller-Limits Policy).

**Not counted.** Three kinds of memory a run holds for a loop are not in this measure, because
they are another Step's values, or are made only as a Session runs an action, and the same
holds for any Step:

- the `Steps.*` values `attach_step_inputs` adds to an instance's table before its Tasks
  run: other instances' `TaskParam` lists, which may be built from `Loop.*` values, and
  Task outputs. They are bounded as for any Step: one set of Step inputs holds at most
  EXPR's memory limit of `TaskParam` lists (`max_eval_memory_bytes`, 100 MB by default),
  and a Task's outputs RFC 0012's limit. The same holds for the `Steps.*` values the
  iteration boundary copies into its table for its own expressions;
- values a Session computes for an action: script-level `let` bindings (a Step's script's,
  and each Step Environment's), which may copy `Loop.*` values, and resolved arguments.
  Each is one expression's result, bounded by EXPR's per-expression memory limit, and a
  script has at most 50 `let` bindings;
- the growth of a path value that the host's path mapping rules map to a longer one.

Each loop is measured on its own: the limit is per loop, not per Job. The Job holds every
bound loop's start values from Job creation, whether it has run yet or not, so a Job of
many large loops can hold many times the limit. After a loop ends, the Job still holds its
start values and the run its outputs, and the Steps and job outputs that read them hold
their own copies, as they would of any Step's outputs.

**Loops within RFC 0013's floor.** The most memory per JSON byte is a float list element
written `0,` that keeps a 1,024-character spelling: 1,104 bytes held for 2 JSON bytes. One
copy of 524,287 such elements, 1,048,575 bytes as JSON, is 578,812,928 bytes, and 16 GiB
(17,179,869,184 bytes) holds 29 of them. The loop's values count 12. A body Step instance's
table counts one for each copy it holds (a `Loop.<V>` or `RawLoop.<V>` key, or a step-level
`let` binding whose value is the variable's), and the running instance's counts 7 more times,
and 2 more for each of its Step Environments. So with `r` copies in the running instance's
table, `E` Step Environments of it, and `o` copies in the other tables, such a loop is
refused when 12 + r × (8 + 2E) + o > 29, or sooner when the tables also hold other large
values (`Param.*` values the Steps read, or other `let` values). For example, a body Step
whose table holds `Loop.V` and `RawLoop.V` (r = 2: 28) fits, and one that also has
`let: ['y = Loop.V']` and reads `{{y}}` (r = 3: 36) is refused (a table keeps only the
symbols the Step's fields read, so a `let` nothing reads adds nothing). A scalar float, or an `APPEND` element written
`0`, is 1,104 bytes for 1 JSON byte; a loop has at most 32 variables and 32 outputs and runs at
most 1,000 iterations, so it has at most 32,032 of these, and a loop at the floor that has
them all fits one copy fewer (28). For floats that keep spellings of at most 24 bytes, a list
element is 96 bytes held for 2 JSON bytes (no other element is more), and the sum may be up
to 341, or 331 with 32,032 such scalars and `APPEND` elements (96 bytes for 1 JSON byte). So
the limit can refuse a loop within the floor whose values are small, but only when the sum
is hundreds: when its body Step instances' tables hold hundreds of copies of them, or the
running instance has many Step Environments. Step Environments alone can do it, since each
counts every copy in the running instance's table twice more: one body Step whose table
holds only `Loop.V` (r = 1) is refused with 5 Step Environments at 1,024-character spellings
(12 + 18 = 30), and with 161 at short ones (12 + 330 = 342). Either way it departs from §Limits
item 4's MUST in those templates.

### convert_environment

```rust
pub fn convert_environment(env: &template::Environment) -> job::Environment
```

Converts a template environment to a resolved job environment. Takes 1 argument and is
infallible. Environment variables and script fields remain as FormatString (session-scope).

A separate `convert_environment_with_symtab` function accepts an optional `&SymbolTable`
to filter the symbol table to only symbols referenced by the environment's format strings.

### evaluate_let_bindings

```rust
pub fn evaluate_let_bindings(
    bindings: &[String],
    symtab: &SymbolTable,
    library: Option<&FunctionLibrary>,
    path_format: PathFormat,
    memory_limit: Option<usize>,
    operation_limit: Option<usize>,
) -> Result<SymbolTable, ModelError>
```

Evaluates `"name = expression"` bindings sequentially. Each binding sees the results of
all prior bindings in the same block. Returns a new symbol table with the binding results
added.

The `library` parameter is optional (pass `None` for template-scope bindings that don't
need host functions). `path_format` controls path construction behavior.
`memory_limit` / `operation_limit` bound each binding's evaluation
(`CallerLimits::max_eval_memory_bytes` / `max_eval_operations`); `None`
uses the spec-recommended defaults.

## Design Decisions

### Explicit Instantiation (vs Generic Traversal)

The Python library uses `instantiate_model()` which generically traverses Pydantic models
via metadata to find and resolve FormatString fields. The Rust crate uses explicit conversion
methods on each type instead. This is more verbose but:

- Makes template-scope vs session-scope distinction explicit and compiler-verified
- Avoids runtime reflection or trait object overhead
- Makes it clear which fields are resolved at which phase
- Allows different resolution strategies per field (e.g., host requirements resolve
  FormatStrings to f64, while step names resolve to String)

### Merged Constraint Validation

When multiple templates define the same parameter, constraints are merged (intersection for
allowedValues, most restrictive for ranges). The merged constraints are validated for
consistency — e.g., if the intersection of allowedValues is empty, or if the merged
min > merged max, that's an error. This catches conflicts that individual template
validation wouldn't find.

### Path Normalization Without Filesystem Access

`normalize_path_str` performs pure path normalization (resolving `.` and `..` components)
without filesystem access. This is important because:
- Templates may reference paths that don't exist yet
- The crate should be usable in environments without filesystem access
- Path mapping (for cross-platform execution) happens at session time, not job creation time
