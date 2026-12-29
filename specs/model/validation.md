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
) -> Result<(), ModelError>

pub(crate) fn validate_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
) -> Result<(), ModelError>
```

Both functions are crate-private — external callers use `decode_job_template` and
`decode_environment_template`, which call these internally.

Both functions compute `EffectiveLimits` and `EffectiveRules` from the context, run all
applicable passes, and return accumulated errors as `ModelError::ModelValidation`.

## Pass Architecture

The validation pipeline is passes 5–11 of the overall decode pipeline (passes 1–4 are in
the `parse` module — see [parsing.md](parsing.md)). Passes run sequentially. Each pass
receives the template and the computed limits/rules, and appends errors to a shared
`ValidationErrors` collector. All passes run regardless of earlier errors (no
short-circuiting), so users see all problems at once. The exceptions come first: once
it has decoded (passes 1–4), a document that lists `ENV_PARAMS` without `EXPR` gets only
that error (Template Schemas §1.1 item 3, §1.2 item 3), with `WRAP_ACTIONS`' own
prerequisite error when it lists that too, and no pass runs, since every `ENV_PARAMS` rule
assumes `EXPR`. Next, a document that lists `SERVICE` must also list `EXPR` and
`ENV_PARAMS` (Template Schemas §9; §1.2 item 3 for an Environment Template):
`service::check_prerequisites` reports one that does not at `extensions`, naming the missing
ones — "SERVICE requires EXPR and ENV_PARAMS; ENV_PARAMS must also be listed in the
template's `extensions` (RFC 0009)." (`EXPR and ENV_PARAMS must also be listed …` when both
are missing) — with pass 10's `WRAP_ACTIONS` prerequisite error when it applies, and no pass
runs. (A document that also breaks the `ENV_PARAMS` prerequisite gets both messages.) Every
SERVICE rule in the passes below and at job creation therefore takes `EXPR` and `ENV_PARAMS`
as listed wherever `SERVICE` is. Then a document that lists `ENV_DAEMON` must also list `EXPR` (Template Schemas §4.6
constraint 1): `env_daemon::check_expr_prerequisite` reports one that does not at `extensions`,
"ENV_DAEMON requires EXPR; both must be listed in the template's `extensions` (Template Schemas
§4.6 constraint 1, RFC 0014).", with pass 10's `WRAP_ACTIONS` prerequisite error when it applies,
and no pass runs. Then a document that lists `COLOCATED_SERVICE` must also list `SERVICE`
(Template Schemas §1.1 item 3, §9.10): `colocated_service::check_prerequisite` reports one that
does not at `extensions`, "COLOCATED_SERVICE requires SERVICE, and so EXPR and ENV_PARAMS; SERVICE
must also be listed in the template's `extensions` (Template Schemas §1.1 item 3, §9.10, RFC
0014).", with pass 10's `WRAP_ACTIONS` prerequisite error when it applies, and no pass runs;
`SERVICE`'s own prerequisite is checked before it. A decode error, such as an unknown `activation` value, is
reported instead, as for any other document.

| Pass | File | Purpose |
|------|------|---------|
| — | `service.rs` (`gate_services_*`) | **SERVICE gating, first** (RFC 0009): in a template that does not declare `SERVICE`, report `services`, `externalServices`, the `service` key of every Step's `dependencies` entries, and every Environment's `dependencies` (`<field> requires the SERVICE extension.`) without examining their contents, whatever value of the key's shape is written, `null` included (a value of another shape fails decoding first; pass 10 gates the `onWrapService*` hooks the same way). Runs ahead of every other pass so these errors lead the list; an `Undefined variable: 'Service.X.*'` (pass 8) that follows from the missing extension is then a consequence and is left unreported (see pass 8) |
| 5 | `limits.rs` | Enforce numeric limits (name lengths, counts), and every rule of an Environment's name; FEATURE_BUNDLE_1 raises many limits |
| 6 | `structure.rs` | Structural validation (uniqueness, required fields, Step dependencies: each entry exactly one of `dependsOn` / `service`, no self or duplicate entries, `dependsOn` names a Step — with SERVICE, `service` entries and cycles are left to pass 12, and a `dependsOn` that names no Step but a Service of that name gets a `did you mean 'service: <name>'?` hint) |
| 7 | `feature_bundle_1.rs` | Gate FEATURE_BUNDLE_1 features (simple actions, endOfLine) |
| 8 | `format_strings/`, then `service_diagnostics.rs` | Validate format string variable references; adapts scopes and expression complexity based on EXPR; with SERVICE, the `Service.*` / `Service.File.*` / `WrappedService.*` scopes and every `<Service>`'s format strings and `let` bindings (RFC 0009). `service_diagnostics.rs` then rewrites the generic undefined-variable message of each out-of-scope `Service.*` / `Task.*` / `Step.*` reference whose Service the document declares or requires into the scope rule it breaks, and, without `SERVICE`, drops references to a Service the (gated) `services` / `externalServices` lists name |
| 9 | `task_chunking.rs` | Gate TASK_CHUNKING features (ChunkInt parameters) |
| 10 | `wrap_actions.rs` | Gate WRAP_ACTIONS features (the three RFC 0008 hooks, with SERVICE the four `onWrapService*` hooks, and with ENV_DAEMON the two `onWrapDaemon*` hooks), enforce the all-or-nothing rule (without SERVICE and ENV_DAEMON) or Template Schemas §4.3 WRAP_ACTIONS constraint 6 (with either), that the two daemon hooks are defined together (§4.6 constraint 7), and the single-wrap-layer-per-session rule (RFC 0008, RFC 0009) |
| 11 | `env_params.rs` | Gate ENV_PARAMS features (RFC 0010) and check their structure, with SERVICE also for the `environment:` entries of a Job Template Service's `dependencies` (Template Schemas §3.2, the paragraph before constraint 10): see [Pass 11](#pass-11-env_params-gating) |
| 12 | `service.rs` | With SERVICE declared: validate every `<Service>` and `<ServiceRequirement>` structurally (including that a literal `maxRestarts` greater than 0 comes with `completedTasks`), resolve every `service` dependency and each Service's and each Environment's `dependencies` (with the wrong-key hints), and check the combined Step/Service/Job-Environment dependency graph for cycles and every Service's computed scope (`template::service_scope`) (RFC 0009, Template Schemas §4 item 8, §9). The prerequisites are checked before pass 5 (see [Pass Architecture](#pass-architecture)); the gated fields of a template without SERVICE are the gating step's, above |
| 13 | `env_daemon.rs` | Gate ENV_DAEMON features (RFC 0014) and check Template Schemas §4.6 constraints 2 to 5 on every Environment, then §4.6.3 for the Sessions known to enter a wrapper and a daemon's Environment after it; see [Pass 13](#pass-13-env_daemon-rfc-0014) |
| 14 | `colocated_service.rs` | With SERVICE declared: gate COLOCATED_SERVICE's `placement` (RFC 0014) and check Template Schemas §9.10 constraints 3 and 1, the latter over the dependency edges known here; see [Pass 14](#pass-14-colocated_service-rfc-0014) |

### Environment template pipeline

`validate_environment_template` runs the same passes with job-template-only checks
omitted (there are no steps, so passes 9's ChunkInt checks and pass 6's step/dependency
checks have nothing to walk). The checks run in this order, so errors are listed in it:

- **Root shape (§1.2)** — in a document that lists `SERVICE`, `EnvironmentTemplate: must
  define at least one of 'environment' or 'services'.` when both are absent (RFC 0009 lets
  such a document leave out `environment`). In any other document `environment` is required
  unless the document writes a `services` key, which Pass 12 rejects for the missing extension
  when it is a list or `null`, with no error for the missing `environment` (a value of another
  shape fails decoding first, see Pass 12). A
  document that writes neither, and has no other problem, gets the decode error the base
  specification gives such a document, which `decode_environment_template` reports before
  validation: ``'environment-2023-09' failed checks: missing field `environment` `` when it is
  absent, and ``environment: invalid type: null, expected struct Environment`` when it is `null`.
  A document that also fails to decode for another reason, such as an unknown key, gets that
  decode error instead, which need not be the base's first error for the same document (for
  `environment: null` beside an unknown key `zzz`, the base reports the `null` `environment`,
  and its unknown-key message lists no `services`). `$schema` is accepted and ignored.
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
  `environment`, as for a Job or Step Environment, when the document has one (a document that
  lists `SERVICE` may define only `services`).
- **Structure** — `validate_single_environment` for the env body when there is one, as for a
  Job or Step Environment: it reports an environment with neither `script` nor `variables`
  once, and with ENV_PARAMS checks its `hostRequirements`.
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
  With SERVICE (Template Schemas §1.2.2), the document's `services` are walked first — each
  in Job scope, seeing the Services of the document it lists with the `service` key in its
  `dependencies` — and the environment sees the `port` / `connectAddress` of the Services of
  the document it lists in its own `dependencies` (see "Service scopes" under pass 8). A
  services-only document has no environment body, so only the Services are walked. A
  Service's `environment:` entry values and `enableIf`s are checked as a Job Template
  Service's are (`validate_env_entry_values`, `validate_enable_if`), with the document's own
  `environment` in the place of the Job Environments (§1.2 item 6 constraint 5;
  `env_params::own_environment_index`): a value for one of its parameters has that
  parameter's type, and one for any other Environment none. A `default` of the environment is
  checked in full where one of its Services is known to take it (`env_params::defaults_taken`).
  Each `enableIf` is known as `known_environment_template_enable_ifs` gives it, which passes 11
  and 12 read too.
- With ENV_PARAMS, pass 6's host requirement checks and pass 8's checks of the
  environment's own ENV_PARAMS fields (see
  [Environment parameter scopes](#environment-parameter-scopes-env_params)) apply as for a
  `jobEnvironments` entry.
- **Pass 10** — WRAP_ACTIONS gating (see below), on the environment when there is one.
- **Pass 11** — ENV_PARAMS gating and the structure of the environment's ENV_PARAMS fields
  (see below). With ENV_PARAMS, its `hostRequirements` gets pass 6's host-requirement checks.
  With SERVICE, each Service's `environment:` entries are checked by the same
  `check_requester_entries` and `check_required_parameters_supplied` as a Job Template
  Service's, with the document's own `environment` in the place of the `jobEnvironments`
  entries (§1.2 item 6 constraint 5): constraints 2–6 and 8 and item 3.2 for an entry that
  names it, and constraint 7 for it, as for a `jobEnvironments` entry (see
  [Pass 11](#pass-11-env_params-gating)). The constraint 8 message names it as `this
  document's environment`, and the constraint 7 reason is `the document's environment when its
  activation is ALWAYS, …`. An entry that names any other Environment is resolved and checked
  at job creation.
- **Pass 12** — SERVICE: the `services` list, gated
  (`services requires the SERVICE extension.`) and otherwise validated by the same
  `validate_service_list` as a Job Template's, with paths rooted at `services[i]`, plus
  `validate_environment_template_dependencies` (each Service's `dependencies` may name only
  another Service of this document, with the `service` key, since the document has no Steps, or
  an Environment, with `environment:`, whose rules pass 11 checks; an enabled one that does not
  name the document's own `environment` must give `required: false` (§1.2 item 6 constraint 5;
  see "Dependencies, environment template" below)); the environment's `dependencies` (each entry
  `service: <name>` naming a Service of this document's `services`, see "Pass 12" below); and, last,
  `environment_template_service_cycle` (§1.2 item 6 constraint 4): the graph of the Services' own
  `service` entries plus an edge from each Service whose Sessions enter the document's environment
  (by its `activation` and the Service's first entry for it, as known (§7.6 rule 5): `ALWAYS`,
  `BY_DEFAULT` and not declined by an entry known to be disabled, or `ON_REQUEST` and requested
  by one known to be enabled; with its own `enableIf` known to be `true` unless it is `ALWAYS`,
  and no `exclusiveGroup`) to each Service the environment lists
  must be acyclic, reported at `services`. There is no exception for an environment that lists the
  Service. `externalServices` is not a property of this document and is rejected at decode.

## Pass 5: Limits Enforcement

Walks the template tree checking every name length, list count, and string length against
`EffectiveLimits`, with no extension branching. A Job Template's `parameterDefinitions`
count and name lengths are checked with their other rules in pass 6.

Checks include:
- Job name length vs `max_job_name_len`
- Step name lengths vs `max_step_name_len`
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
- At least one step required
- Job name non-empty, no control characters
- Extensions list non-empty if present (enforced early in pass 4)

**Parameter definitions** (through `validate_parameter_definitions`):
- Non-empty if present, at most `max_param_count`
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

**Step validation:**
- No duplicate step names
- Step name non-empty, no control characters
- Must have `script` or exactly one simple action field (mutually exclusive)
- Dependencies: each entry has exactly one of `dependsOn`, `step` and `environment` (with
  SERVICE, also `service`), and `required`, `enableIf` and `parameters` only with
  `environment` (Template Schemas §3.2 constraint 1). With ENV_PARAMS an entry with none of
  the keys gets "must have exactly one of 'dependsOn', 'step', or 'environment'." (with
  SERVICE, "… 'dependsOn', 'step', 'service', or 'environment'."). Without ENV_PARAMS an entry
  with none of the keys is reported as "must have 'dependsOn'.", an entry with two names only
  those two, and a `required`, `enableIf` or `parameters` key adds "which requires the
  ENV_PARAMS extension."; pass 11 rejects the `step` and `environment` forms themselves.
  Without ENV_PARAMS (so without SERVICE, which requires it), an entry with `dependsOn` and a
  `service` key, which the SERVICE gate also reports, gets `a dependency names a Step with
  dependsOn or a Service with service, not both: {dependsOn: A, service: X} (Template Schemas
  §3.2).`, and one with neither `a dependency must name a Step with dependsOn or a Service with
  service; this entry gives neither (Template Schemas §3.2).`; such an entry is no dependency
  (not an edge and not a listing). The Step rules (no self-dependency, target must exist, no
  duplicates) apply to `dependsOn` and `step` entries alike (§3.2 item 2), through
  `StepDependency::step()`, so a `step` and a `dependsOn` entry naming one Step are
  duplicates, and only those entries are edges for cycle detection; a repeated `service` entry
  is `duplicate dependency 'service: X'.`, with the set keyed on `DependencyTarget`, and pass
  12 resolves a `service` entry. An `environment:` entry is not a Step dependency (§3.2 item
  3).
  - **The wrong-key hint** (`helpers::dependency_kind_hint`, Template Schemas §3.2): when a
    `dependsOn` (or `step`) names no Step but a declared or required Service of that name
    exists, the message is `dependency 'Svc' names no Step; did you mean 'service: Svc'?`; the
    mirror, from pass 12, when a `service` entry names no Service but a Step of that name
    exists: `dependency 'Prep' names no Service; did you mean 'dependsOn: Prep'?`. The same two
    hints apply to a Service's `dependencies`, and the `service` form to an Environment's or an
    Environment Template Service's `dependsOn` entry. No match, no hint (`dependency 'Y' not
    found.`). An `environment:` entry gets none.
- Caller limit `CallerLimits::max_step_environment_entries` (opt-in, §3 item 4): the number of
  entries with an `environment` key in one Step's `dependencies`, counted as written, so a
  disabled entry and a `required: false` entry that names no Environment count. The error is
  at `steps[i] -> dependencies`: "exceeds caller limit of N 'environment' entries (M
  entries).". Only this pass checks it, so a caller sets it in the limits passed to decoding;
  job creation does not, even when its context sets it. Entries are counted with or without
  ENV_PARAMS. The limit accepts any value, including one below the 50 entries that §3 item 4
  requires an implementation to accept. With `SERVICE`, pass 12 applies the same limit, with
  the same message, to each Service's `dependencies`, of a Job Template and of an Environment
  Template, at `services[k] -> dependencies` (Template Schemas §3.2, the paragraph before
  constraint 10); `service` entries do not count.
- Host requirements: a Step's, and with ENV_PARAMS a `jobEnvironments` entry's or an Environment
  Template's (§4 item 5), each checked on its own (§3.3.3): amounts/attributes validation,
  capability name patterns, reserved scope checks (reserved scopes: `worker`, `job`, `step`, `task`),
  standard capability value validation (a literal value of a standard attribute must be in
  that attribute's allowed set from `capabilities::standard_attribute_capabilities`:
  `attr.worker.os.family`, `attr.worker.cpu.arch`, and RFC 0009's `attr.worker.preemptible`
  with values `true`/`false`). A Service's own `hostRequirements` get the same checks
  (`validate_host_requirements_in_context`, shared with `<Service>`). Expression-free amount `min`/`max` values must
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
  standard-attribute rule (`attr.worker.os.family` / `attr.worker.cpu.arch` /
  `attr.worker.preemptible` `allOf` may have at most one element, Template Schemas
  §3.3.2.1; `helpers::is_single_valued_attribute`) fires at decode when the list has **more than one element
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
  §3.3 constraint 1 does not apply, for a Step, a Service (RFC 0009), a Job
  Environment and an Environment Template alike,, so `hostRequirements: {}` and empty `amounts` and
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

**Cycle detection** (without SERVICE only):
- Iterative DFS with tri-state marking (Unvisited/Started/Completed) on the step
  dependency graph; a cycle reports `step dependencies contain a cycle.` at the root. With
  SERVICE the Steps', Services' and Job Environments' `dependencies` form one graph, which pass
  11 checks and whose error names the cycle, so this check is skipped.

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
while the reference implementation reports one too. An INT or CHUNK[INT] `range` string
is an `<IntRangeExpr>` (Template Schemas §3.4.1.1.1), which needs no extension.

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
   with ENV_PARAMS `Job.EnvNames`), the environment's `Env.File.*`, its own `Env.Param.*` /
   `Env.RawParam.*` (see [Environment parameter scopes](#environment-parameter-scopes-env_params)),
   and, with ENV_DAEMON, `Env.Port.<name>` (`unresolved[int]`) for each of its own `ports` whose name is an identifier
   (`format_strings::add_unresolved_daemon_ports`, which job creation's check table also uses),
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
`Task.File.<name>`, `Env.File.<name>` and, with `SERVICE`, `Service.File.<name>` are bound
for every embedded file. Names that pass `helpers::is_embedded_file_name` (the check pass 6
reports with) are bound first, and a later binding that conflicts with an earlier one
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
the scope resolve; with `SERVICE` so does `WrappedService.*` in the `onWrapService*` hooks. The
`Service.<name>.<port>.*` endpoints of the Services and `externalServices` entries a scope may
see (`job::service_symbols::seed_unresolved_service_symbols`) are seeded the same way: the
Services and requirements whose names pass the `<Identifier>` rule first, then the others, and
within each, its ports whose names pass first, with a key that conflicts with one already set
dropped (ports `p` and `p.port`, Services `X` and `X.p`, or a Service named `File` beside the
declaring Service's `Service.File.*` files, which are seeded first). Job creation seeds them the
same way, and reports each such name at its path itself, since its template may have been edited
after it was decoded (`specs/model/job-creation.md`, "A name that breaks the `<Identifier>`
rule").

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
message (see `specs/model/job-creation.md`). With ENV_DAEMON, the numbers of
an environment's `healthCheck` (each `> 0`) and its `restartPolicy`'s
`maxRestarts` (`>= 0`) validate the same way, in the scope of its action
`timeout`s, so `Env.Port.*` is undefined there (`validate_daemon_numbers_fs`,
called from `validate_env_body`). The daemon's `onDaemonRun` and
`onDaemonHealthCheck` take the session scope.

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

With `SERVICE` (RFC 0009), the session and task scopes additionally carry the
`Service.<name>.<port>.*` endpoints in scope where the field is defined, and a
`<Service>` has two scopes of its own; see "Service scopes" below.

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

### Service scopes (RFC 0009; Template Schemas §7.3.1 `Service.*` rows, §9 scope list, §9.8, §9 job-creation exclusion, §3.6.2, §4 item 8.2, §4.3.1)

Everything a Service endpoint resolves to is `@fmtstring[host]` — unknown until the scheduler
places the Service — so pass 8 seeds the `Service.*` keys as `Unresolved` placeholders
(`port` as `unresolved[int]`, `bindAddress` and `connectAddress` as `unresolved[string]`,
`Service.File.<name>` as `unresolved[path]`) through the `pub(crate)` seeders in
`job::service_symbols`, which spell the keys exactly as the runtime-facing
`build_service_symbol_table` does. Scope — *which* Services and which values a given field
may see — is decided per call site, and a reference outside its scope is detected as the
crate's ordinary undefined-variable error, exactly as an out-of-scope `WrappedStep.Name` is
under RFC 0008. The same mechanism rejects a reference to a Service or port name that is
neither declared nor required (§9 visibility rule). Nothing about `Service.*` is examined unless the
template declares `SERVICE`; without it pass 12 rejects the lists and pass 8 never walks them.

Visibility follows the declared dependencies (§9 scope list, §9.8 item 2), one rule with no
exceptions: a Step's `script` and its `stepEnvironments` see a Service's `port` /
`connectAddress` — inline or required — only when the Step lists `service: <name>` in its
`dependencies`; a Service sees another only when it lists it the same way; a Job Environment
sees only the inline and required Services it lists in its own `dependencies` (§4 item 8); and
an Environment Template's `environment` sees only the Services of its document it lists. The
seeders take the `listed_services(dependencies, services)` and
`listed_requirements(dependencies, requirements)` sets at every site (from the document's lists
indexed once, `FsCtx::services.listed(..)`; see `template-types.md`), over the Step's list
for a Step's sites and over the Environment's own list for a Job Environment. Listing a required
Service makes its values visible and puts the lister in the matched Service's scope; an entry
that nothing lists is rejected in pass 12 like an unused inline Service. Pass 8 does not decide a Service's *scope*
(the Steps whose Tasks depend on it, §9.1): `template::service_scope::compute_service_scopes`
computes it from the `dependencies` lists — the Steps', the Services' (rule 2, transitive,
including the Services a Service depends on through a Job Environment its Sessions enter), and
the Job Environments' (rule 3: an Environment listing `X` puts in `X`'s scope every Step whose
Sessions enter it) — for pass 12 (cycles, unused Services, a job-wide Service listing a
Step) and job creation; see [template-types.md](template-types.md), "Service scope".

#### Scope-rule diagnostics (`service_diagnostics.rs`)

The symbol-table mechanism finds every violation but explains none of them: the author sees
`Undefined variable: 'Service.Counter.api.connectAddress'.` — and, when another Service's name
is one edit away, a `Did you mean: Service.Cache.main.port` pointing at the wrong Service
(exploratory report stumbles S2–S4, S7, `w05`). After pass 8 has walked a document,
`service_diagnostics::refine_job_template` / `refine_environment_template` revisit the errors
it added (those from the index `errors.errors` had before the pass) whose message contains
`Undefined variable: '<name>'.` and, when `<name>` is `Service.<svc>.…` with `<svc>` **declared
in the document's `services` or required by its `externalServices`** (or `Task.*` / `Step.*`
inside a Service — its body or its job-creation fields, `let` and `hostRequirements`), replace
that sentence — and the
`Did you mean` suggestion on the same line — with the rule the reference breaks. The path, the
`Failed to parse interpolation expression at [s, e]. ` / `Invalid expression in let binding
'x': ` prefix, and the expression-source and caret lines that follow are untouched, and the
structured `ErrorDetail` summary and span summaries are updated in step. The reference site is
classified from the error path (`Site`: a Step's `script`, a Service body, a Job Environment,
a Step Environment, an Environment Template's
`environment`, or a job-creation field — `hostRequirements`, a `let` outside a `script` (a
`<StepTemplate>`'s or `<Service>`'s; a `<StepScript>`, `<ServiceScript>` or
`<EnvironmentScript>` `let` is a session-scope site), a `parameterSpace` range, `timeout` /
`notifyPeriodInSeconds`, a Service's `port` / `maxRestarts` / the four `<ServiceHealthCheck>`
numeric fields — the path segment after `variables` or `let` is a name the author chose
and never a field, so a variable named `timeout` is a variable); the declarations are the
document's `services`, and a
Job Template's `externalServices` count as known with their declared ports. Rules, in the
order tried:

| Condition | Message |
|---|---|
| `Task.*` / `Step.*` anywhere under `services[k]` | `Task.* is not available within a Service.` / `Step.* is not available within a Service.` (neither is in the §9 list of scopes available within a `<Service>`) |
| job-creation field (§9 job-creation exclusion: every field resolved at job creation, before any Service is placed) | `Service.* is not available in <field>: it is resolved at job creation, before any Service has an endpoint.` (`<field>` is `hostRequirements`, `a let binding` — a `<StepTemplate>`'s or `<Service>`'s, not a script's —, `a parameterSpace range`, `timeout`, `a cancelation method's mode or notifyPeriodInSeconds` (both reported on the `cancelation` path), `notifyPeriodInSeconds`, `port`, `readinessIntervalSeconds`, `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`, or `maxRestarts`). Pass 8 never seeds `Service.*` into these fields' symbol tables (`FsCtx::template_scope`, `validate_action_timing_fs`, the numeric `@fmtstring` checks), so the reference is undefined there whatever the scope; this rule only names the field |
| a declared or required Service referenced from a Step's `script`, one of its `stepEnvironments`, another Service, a Job Environment, or an Environment Template's `environment`, whose `dependencies` (the Step's, for a Step Environment) do not list `service: <svc>` (§9 scope rules 2–5, §9.8 item 2) | `Step 'Render' references Service.Cache.main.port but does not list service: Cache in dependencies.` — from a Step Environment, `Step 'Render' references Service.Cache.main.port in stepEnvironments 'Tools' but does not list service: Cache in dependencies.` — from a Service, `Service 'Front' references Service.Back.main.port but does not list service: Back in dependencies.` — from a Job Environment or an Environment Template's `environment`, `Environment 'CacheClient' references Service.Cache.main.port but does not list service: Cache in dependencies.` |
| the port is not declared | `Service 'Store' has no port 'mian'; declared ports: main.` — or, for a required Service, `required Service 'Cache' has no port 'admin'; declared ports: main.`; when the list is empty (itself reported, `must not be empty.`), `…has no port 'main'; it declares no ports.` |
| `bindAddress` of a required Service | `bindAddress of required Service 'Cache' is not available; use connectAddress to reach it.` |
| `bindAddress` outside the declaring Service | `Service.Proxy.main.bindAddress is available only within the Service 'Proxy' itself; use connectAddress to reach it from elsewhere.` |

When the document does **not** declare `SERVICE`, `refine` instead drops every `Undefined
variable: 'Service.<svc>…'` whose `<svc>` the document's (gated, unexamined) `services` or
`externalServices` names: the gating step's `services requires the SERVICE extension.` is the
finding, and the reference is its consequence (exploratory report S10). A `Service.*` name the
lists do not declare keeps the generic message — nothing else explains it.

Everything else keeps the generic message with its suggestion: a Service name declared nowhere
(a typo is then the likeliest cause — `Undefined variable: 'Service.Cash.main.connectAddress'.
Did you mean: Service.Cache.main.connectAddress`), an unknown value name after a declared port,
`Service.File.*`, or a reference with too few components. The dependency is the author's
statement that the entity needs the Service; a reference alone is not taken as one, whether the
Service is inline or required and whether the entity is a Step, a Service, or an Environment.
The conformance `.invalid` fixtures check only pass/fail and are unaffected;
`tests/integration/test_service_scope.rs`, `test_service_scope_rules.rs` and
`test_service_requirements.rs` pin the exact messages.

Who sees which Services (the `in_scope` iterator at each site):

| Field | Services whose `port` / `connectAddress` are in scope | `bindAddress` |
|---|---|---|
| step `script` (actions, embedded files, `<StepScript>.let`, `<SimpleAction>.let`) — `FsCtx::task_scope` | the `services` entries and the `externalServices` entries the Step lists with the `service` key in `dependencies` (`listed_services`, `listed_requirements`; a requirement's declared ports) | never |
| `jobEnvironments[i]` (variables, actions, embedded files, `<EnvironmentScript>.let`) — `FsCtx::session_scope` | the `services` entries and the `externalServices` entries the Environment itself lists with the `service` key in its `dependencies` (`listed_services`, `listed_requirements` over `env.dependencies`; listing an inline Service puts every Step whose Sessions enter the Environment in its scope, §9.1 rule 3), whatever kind of Session enters it: every Step and Service whose Sessions enter it depends on each Service it lists, so the endpoint is known before it is entered (§4 *dependencies*) | never |
| `steps[i].stepEnvironments[j]` | the `services` and `externalServices` entries its Step lists in `dependencies` (a Step Environment has no list of its own) — a Step Environment is entered only by the Task Sessions of its Step | never |
| `services[k]` body (variables, every action, embedded files, `<ServiceScript>.let`) — `validate_service_format_strings` | the other `services` entries and the `externalServices` entries it lists with the `service` key in `dependencies` (any order; pass 12 rejects a cycle), plus itself | its own only |
| environment template `services[k]` body | the other `services` entries it lists in `dependencies`, plus itself | its own only |
| environment template `environment` | the `services` entries it lists in its own `dependencies` (`listed_services`) | never |
| any `hostRequirements` (Step's or Service's), `<StepTemplate>.let`, `<Service>.let`, parameter-space ranges, every `<Action>`'s `timeout`, a cancelation method's `mode` / `notifyPeriodInSeconds`, the numeric `@fmtstring` fields of `<ServicePort>`, `<ServiceHealthCheck>` and `<ServiceRestartPolicy>` | **none** — job-creation stage; `service_diagnostics` names the field | never |

Consequences the tests pin: list order carries no meaning (a Service may list and reference a
later Service), a reference to an inline or required Service without the matching `service`
dependency is an error naming the fix (from a Step, a Service, or an Environment alike), an
`externalServices` entry nothing lists is a pass 12 error, a dependency cycle is a pass 12 error — including a
Service whose Sessions enter a Job Environment that lists it (`X → X`) — a required Service's `bindAddress` and undeclared ports are errors, and
`Task.*` / `Step.*` are never seeded for a Service (the §9 list of format string scopes available
within a `<Service>` does not include them). There is no Environment that sees a Service's `bindAddress`: a
`<Service>` has no `serviceEnvironments` property (the RFC's Rejected Ideas), so the only
Environments a Service Session enters are the Job's: every `activation: ALWAYS` one and every
`BY_DEFAULT` one it does not decline with a disabled `environment:` entry, plus the `ON_REQUEST`
ones it requests with an `environment:` entry in its own `dependencies`, less any whose `enableIf`
is false for it, exactly as for a Step (Template Schemas §4 item 8; `template::Entrances`).

`Service.File.<name>` is seeded for the declaring Service only, from its script's
`embeddedFiles`, into the service-execution scope (and so into `<ServiceScript>.let`, like
`Task.File.*` for `<StepScript>.let`).

**Within a `<Service>`** (`validate_service_format_strings`), two scopes follow the
`@fmtstring` stage annotations:

- *Job-creation scope* — the document's template-scope table (`Param.*` without PATH,
  `RawParam.*`, `Job.Name`, and with ENV_PARAMS `Job.EnvNames`) plus the `<Service>.let`
  bindings, validated with
  `validate_let_bindings` against the template library (no host functions). Used for
  `<Service>.let` itself, `hostRequirements` (through the shared
  `validate_host_requirements_fs`, so the Step and Service checks are one code path with the
  owner's path prefixed), the numeric `@fmtstring` fields, and every action's `timeout` /
  cancelation `mode` / `notifyPeriodInSeconds` (`validate_action_timing_fs`), and — for a Job
  Template's Service — the `parameters` values and `enableIf` of its `environment:`
  dependencies (`validate_env_entry_values`, `validate_enable_if`: the same checks as a Step's,
  against the Service's table, which has no `Step.Name`; Template Schemas §9 item 4). Never
  `Session.*`, `Service.*`, PATH `Param.*`, `Step.*`, or `Task.*` (§9 item 3 for `let`; the §9 scope
  list has no `Task.*` or `Step.*`).
- *Service-execution scope* — `Param.*` including PATH, `RawParam.*`, `Session.*`, every
  job-creation-stage symbol above (copied over, `Param`/`RawParam` excepted), this Service's
  `Service.File.*`, its own three endpoint values, the `port` / `connectAddress` of every
  other Service of the document it lists with the `service` key in its `dependencies` — inline,
  or a required Service's declared ports — and the
  `<ServiceScript>.let` bindings (host library; the service-level names are the enclosing
  scope). Used for `variables` (with the §4.4.2
  `max_env_var_value_len` constraint, as for an Environment), every action's `command` /
  `args`, and embedded-file `data`. Without EXPR, complex expressions in any of these are
  rejected with `complex expressions require the EXPR extension.`; `let` in either position
  is rejected with `'let' requires the EXPR extension.`; comprehension loop variables may not
  shadow any `let` name in scope.

**The `WrappedService.*` group** (§4.3.1) is added to the wrap-hook symbol table for exactly the
four `onWrapService*` hooks (`WrapHookScope::Service` → `add_wrapped_service_scope`):
`WrappedService.Name` (`string`), `WrappedService.PortNames` (`list[string]`),
`WrappedService.Ports` (`list[int]`), `WrappedService.BindAddresses` (`list[string]`),
`WrappedService.Protocols` (`list[string]`, each `TCP` or `UDP`). It is
not available in `onWrapEnvEnter` / `onWrapTaskRun` / `onWrapEnvExit`, and `WrappedEnv.Name` /
`WrappedStep.Name` are not available in the Service hooks.

**Numeric `@fmtstring` fields** (§9.5.1; `SERVICE_PORT_CONSTRAINT`,
`SERVICE_SECONDS_CONSTRAINT`, `SERVICE_MAX_RESTARTS_CONSTRAINT`) join the resolved-value
constraint table below with target type `int?`: `port` 1–65535 (`must be between 1 and
65535.`), the four `<ServiceHealthCheck>` numeric fields > 0 (`must be > 0.`), `maxRestarts` ≥
0 (`must be >= 0.`), non-integers `must be an integer.`, a whole-field `null` accepted as "not
provided" (for a `STDOUT` check's `healthIntervalSeconds`: no heartbeat). The health-check
fields and `maxRestarts` have `i64::MAX` as their maximum, with `must be at most
9223372036854775807.`, and all three constraints set `beyond_i64_out_of_range`, so a static
integer too large or too small for `i64` gets the maximum or minimum message (`port`'s range
message). The messages match pass 12's checks on the literal forms and job creation's on the
resolved values. A whole-field expression is coerced to `int?` by the expression language, so
one whose value is a string that is not an `i64`, `'99999999999999999999'` included, is a
resolution error there (`Cannot coerce string to int?`), as any string that is not an integer
is.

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
environment variables, and script-level `let` bindings, and with `SERVICE` a
Service's actions, `variables`, embedded files and `<ServiceScript>.let`,
which run on the service host, Template Schemas §7.4): `host_lib`
returns `unresolved[path]` from `path()` there, so the path, and everything
computed from it, is checked by type only, as a `PATH` job parameter is.
The same holds for a path that a TEMPLATE-scope step-level `let` binding
computed: the session converts it to the worker's format before host-scope
fields use it (`SerializedSymbolTable::to_symtab(PathFormat::host())`, see
specs/sessions/session.md), so when the step-level bindings are copied into
the task scope and a step environment's session scope (`copy_step_lets`),
`unresolve_template_paths` replaces every value whose type contains `path`
with `unresolved[T]`. A Service's `<Service>.let` bindings are TEMPLATE scope
in the same way, and the Service Session converts them the same way
(`ServiceSession` builds its table with `Session::build_symbol_table`), so
`FsCtx::service_scope` applies `unresolve_template_paths` when it copies them
into the service-execution scope. Job creation does the same for its
host-scope check tables (`build_task_check_symtab`, `build_env_check_symtab`,
and `build_service_check_symtab`).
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
| Service `port` (SERVICE, Template Schemas §9.3) | `int?` | soft cap: 100 chars | coerced integer in 1–65535; `null` = runtime allocates |
| Service `readinessIntervalSeconds` / `readinessTimeoutSeconds` / `healthIntervalSeconds` / `failureThreshold` (SERVICE, §9.4) | `int?` | soft cap: 100 chars | coerced integer > 0; `null` = §9.4 default (STDOUT `healthIntervalSeconds`: no heartbeat) |
| Service `maxRestarts` (SERVICE, §9.5) | `int?` | soft cap: 100 chars | coerced integer ≥ 0; `null` = 0 |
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
  `hostRequirements` of a Step, a `jobEnvironments` entry, an Environment Template or (RFC
  0009) a Service, whose static type before coercion is a list of lists of scalars
  (`list[list[string]]`), or a choice of such lists and the empty list's type
  `list[nulltype]` with at least one list of lists, is
  rejected. The error carries job creation's coercion sentence, "Cannot coerce
  list[list[string]] to list[string]?", in template validation's usual form for a failed format
  string ("Failed to parse interpolation expression at [0, 15]. ..."), followed by the
  expression with a caret under all of it. Job creation gives the same sentence after its own
  "Format string error: <path>: " prefix; where the expression has branches, its caret is under
  the branch it evaluated and its sentence names that branch's type, so the two can differ
  there. The type-level coercion accepts every list for a list target, because the empty list
  converts to any list type, so the check with the target passes it. Job creation resolves
  every Step's `hostRequirements`, every Service's own (of a Job Template or an Environment
  Template, `instantiate_service`), and every Environment's: for each Step or Service whose
  Sessions enter the Environment and each one for which it is superseded, and, when it resolves
  them for none (for example when the Environment's `enableIf` is false for every Step and
  Service), once for the Job, where it reports an error that holds whatever the unresolved
  values are (§4 `<Environment>` items 5 and 7, §7.4.1 step 8, from openjd-specifications#243).
  It fails for every value of the parameters the expression reads, with this error or, when the
  list is empty, as an empty list, so §7.6 rule 6 lets template validation report it for all
  four. A type that may be `null`, or another kind of value, is accepted. A deeper list
  (`list[list[list[string]]]`) is left to job creation, which stops on it because lists nest at
  most 2 levels deep. A list item of the list form is not checked this way either: one that
  resolves to an empty list of lists flattens to no values, which job creation accepts beside
  other items, so a list item that is a list of lists, with or without `ENV_PARAMS`, passes
  template validation and fails at job creation only when it is not empty. Action `args` are
  not checked: they resolve with no target type, so a list of lists becomes one argument per
  inner list, in its display form. Job creation's check of an Environment's partially resolved
  requirements (`check_partially_resolved_host_requirements`) runs pass 8, so it reports such an
  expression too where it resolves the requirements for a superseded Step or Service or once
  for the Job.
- **Host requirement checks over values known in pass 8.** Template Schemas §7.6 rule 6
  says an implementation should report an error before the Job is created once it can show
  that Job creation fails with it for every input. With `ENV_PARAMS`, pass 8
  (`validate_host_requirements_fs`) adds four checks that job creation also makes, on a
  Step's, an Environment's and a Service's (RFC 0009, Template Schemas §9 item 5)
  `hostRequirements`, each when what it needs is known here (a bound's value, literal or
  static; an item's count, which an item of type `string` has even when its value is not
  known) and structure has not already made it:
  - `min` greater than `max`, unless both are literals: "min (5) > max (2)." at the amount.
    A bound is known when its text, literal or static, parses as a finite number
    (`known_amount_bound`), as job creation reads it, so `'{{5}}.5'` is 5.5;
  - an `allOf` of a single-valued attribute (`attr.worker.os.family`,
    `attr.worker.cpu.arch`, `attr.worker.preemptible`; `helpers::is_single_valued_attribute`)
    written as a list whose items add more than one value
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

Validates or rejects features gated behind `WRAP_ACTIONS` (RFC 0008), including the RFC 0009
Service hooks (Template Schemas §4.3 "WRAP_ACTIONS extension constraints"):

- **Wrap hooks** (`onWrapEnvEnter`, `onWrapTaskRun`, `onWrapEnvExit`): Rejected on any
  environment when the extension is not declared: `<hook> requires the WRAP_ACTIONS
  extension.` on the hook's path.
- **Service hooks** (`onWrapServiceEnter`, `onWrapServiceRun`, `onWrapServiceHealthCheck`,
  `onWrapServiceExit`; RFC 0009): require both `WRAP_ACTIONS` and `SERVICE`. The message on
  the hook's path names what is missing: `<hook> requires the WRAP_ACTIONS extension.`,
  `<hook> requires the SERVICE extension.`, or `<hook> requires the WRAP_ACTIONS and SERVICE
  extensions.` Without `SERVICE` a hook written as `null` gets the same message (see Pass 12,
  "Gating").
- **Daemon hooks** (`onWrapDaemonRun`, `onWrapDaemonHealthCheck`; RFC 0014): require both
  `WRAP_ACTIONS` and `ENV_DAEMON`, with the messages of the Service hooks naming
  `ENV_DAEMON` (`<hook> requires the WRAP_ACTIONS and ENV_DAEMON extensions.`). With both
  declared, an environment that defines one must define the other (Template Schemas §4.6
  constraint 7): `an environment that defines either of onWrapDaemonRun or
  onWrapDaemonHealthCheck must define both (Template Schemas §4.6 constraint 7).` at the
  `actions` path. Their wrap-hook scope is `WrapHookScope::Daemon`, which adds
  `WrappedEnv.Name`.
- **EXPR prerequisite**: `WRAP_ACTIONS` requires `EXPR` to also be declared (the wrap
  mechanism forwards inner-action bytes through the EXPR function library). Declaring
  `WRAP_ACTIONS` without `EXPR` is an error.
- **All-or-nothing rule** (constraint 1; `WRAP_ACTIONS` without `SERVICE` or `ENV_DAEMON`): an environment that
  defines any one of the three RFC 0008 wrap hooks must define all three. Defining a partial
  set is an error at the `actions` path: `an environment that defines any of onWrapEnvEnter,
  onWrapTaskRun, or onWrapEnvExit must define all three (RFC 0008).` The Service hooks do not
  take part in this count, nor do the daemon hooks (each has already been rejected for lacking
  its extension).
- **Template Schemas §4.3 WRAP_ACTIONS constraint 6** (`WRAP_ACTIONS` with `SERVICE` or `ENV_DAEMON`, replacing the
  all-or-nothing rule): a *wrapping* environment — one that defines any wrap hook
  (`has_any_wrap_hook`) — must define the hook for every kind of action a kind of Session entering
  it runs inside it: `onWrapEnvEnter`, `onWrapTaskRun`, and `onWrapEnvExit` if any Task Session
  enters it, and `onWrapEnvEnter`, `onWrapEnvExit`, and the four `onWrapService*` hooks if any
  Service Session enters it (`wrap_actions::missing_wrap_hooks`). A hook for a kind of action that
  never runs inside it is permitted, so a `stepEnvironments` wrapper — entered only by its Step's
  Task Sessions — needs the three Task hooks and may also define the Service hooks. The rule is
  checked per kind of Session, here only for a kind known to enter the wrapper: for a Job
  Environment, the first Step and the first Service that `template::Entrances::of` reports as
  certainly entering it (`Entrance::Enters`: `ALWAYS`, `BY_DEFAULT` with `enableIf` known to be
  `true` (§7.6 rule 5) and no entry of the entity or an enabled one (a disabled entry declines it),
  or `ON_REQUEST` requested by an entry whose `enableIf` is known to be `true`, in each case with no
  `exclusiveGroup`; the same rule for Steps and Services, so a Service entering one that lists it is
  also the cycle `X → X` pass 12 reports); for a Step Environment, its Step when the Environment's
  `enableIf` is known to be `true`. Each kind with missing hooks is one error at the `actions` path:
  `the Sessions of Step 'Render' enter this wrapping environment, which therefore must define
  onWrapEnvEnter, onWrapTaskRun, and onWrapEnvExit; missing: onWrapTaskRun (Template Schemas §4.3
  WRAP_ACTIONS constraint 6).` (`the Sessions of Service 'Cache' …` with the six Service-Session
  hooks). A wrapper no Session is yet known to enter — including an Environment Template's
  `environment`, which is never rejected here for lacking Service hooks — is checked at job creation
  over the Sessions that enter it in the combined Job (see "Submission-time checks" below).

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
  Sessions certainly enter (§4, the bullets after item 11; see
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

  A Service Session's stack is the Job Environments it enters (Template Schemas §4 item 8), so
  with `SERVICE` the rule is checked per Service too, after every Step's, over the Environments
  `Entrances` reports it certainly enters, reported at `services[k]` with "its Sessions would enter
  2 Environments that define wrap hooks (onWrapEnvEnter, onWrapEnvExit, onWrapService*): …"; job
  creation checks each used Service's final set (`job::Service::environment_statuses`). Without `SERVICE`
  a `services` list is the gating error, and no Service gets this error. With `SERVICE`, the
  Services' errors are reported after every gating, constraint 6 and Step single-layer error.

The single-layer rule runs only in the job-template path. An environment template defines
at most one environment, so the rule is trivially satisfied for an isolated env template; if
separately-validated env templates are composed into a session at assembly time
(worker-side), the cross-layer constraint must be enforced there.

Likewise the §1.2.2 item 4
rule — a wrapping Environment that a Service with a non-empty scope enters defines the
`onWrapService*` hooks — relates documents only the scheduler sees
together and is not a template-validation check: it is one of the submission-time checks
`create_job` runs on the combined Job (see
"Submission-time checks" below
and [job-creation.md](job-creation.md)).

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

With the extension, on a `stepEnvironments` entry (§4, after item 11), `activation` and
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

Each Step gets at most one error, at `steps[i]`. It opens with what is wrong, the Step and the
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

With `SERVICE` (Template Schemas §3.2, the paragraph before constraint 10, §9 item 4), each
`<Service>` of a Job Template's `services` requests Environments as a Step does: its
`environment:` entries get every check above (`check_requester_entries`, at `services[k] ->
dependencies[j]`), except constraint 2, since a Service has no `stepEnvironments`; their values
and `enableIf` are checked in pass 8 against the Service's job-creation scope (no `Step.Name`).
Constraint 7 holds for every Environment a Service's Sessions enter: every `ALWAYS`
`jobEnvironments` entry and every `BY_DEFAULT` one the Service does not decline, and every
`ON_REQUEST` one it requests; the missing parameters are reported once per Service, at
`services[k]`, with the reason "every jobEnvironments entry with activation ALWAYS, each one
with activation BY_DEFAULT that the Service does not decline, and each one with activation
ON_REQUEST that the Service requests; Template Schemas §3.2 constraint 7, §9 item 4" and the
disabled-entry note naming "the Service's 'environment:' dependency". Its constraint 5 and 7
messages name it as a Step's name the Step: "Service 'X' supplies ...", "Service 'X' does not
supply required parameter(s) ... In an 'environment:' dependency, a Service must supply ...". A
Service whose Sessions
enter an Environment that lists it is the cycle `X -> X` (pass 12). No
`<Environment>.dependencies` list may hold an `environment:` entry.

An Environment Template's Services (§1.2 item 6 constraint 5) get the same checks, with the
document's own `environment` in the place of the one Job Environment
(`validate_env_params_environment_template`, `own_environment_index`): an entry that names it
is checked as a Job Template Service's entry for a Job Environment is, its constraint 8 message
saying `'<name>' is this document's environment, which is always present (Template Schemas
§1.2 item 6 constraint 5).`, and constraint 7 holds for it with the reason "the document's
environment when its activation is ALWAYS, when it is BY_DEFAULT and the Service does not
decline it, and when it is ON_REQUEST and the Service requests it; Template Schemas §3.2
constraint 7, §1.2 item 6 constraint 5". An entry that names any other Environment gets only
the checks of its form here; pass 12 adds the `required: false` rule.

## Pass 12: SERVICE Gating and Structure

Validates or rejects features gated behind `SERVICE` (RFC 0009, Template Schemas §1.1 items
8–9, §1.2, §4 item 8, §9–§9.8). Error paths are `services[i] -> …`, `externalServices[i] ->
…`, and, in an environment template, `services[i] -> …`.

**Gating (extension not declared)** — `gate_services_job_template` /
`gate_services_environment_template`, run **before pass 5** so these errors lead the list
(exploratory report S10):
- Each gated key is reported when it is written as `null` or as a value of the key's shape (a
  list, an `<Action>`, a string name): a key written as `null`, which serde would decode as
  absent, decodes as a value of its shape in a document that does not list `SERVICE` (see
  parsing.md, Pass 3), so `externalServices: null`, an Environment's `dependencies: null`,
  `service: null` in a Step dependency and `onWrapServiceEnter: null` get the same error at the
  same path as any other value of that shape. A value of another shape fails decoding first,
  with the decode type error at the key's path and no gating error, as EXPR's `let: 5` does:
  `services: 5` gets `` services: invalid type: integer `5`, expected a sequence `` and
  `onWrapServiceRun: 3` gets `` … -> onWrapServiceRun: invalid type: integer `3`, expected
  struct Action ``. A document of the base specification cannot write these keys at all.
- `services` → `services requires the SERVICE extension.` (job and environment templates);
  `externalServices` → `externalServices requires the SERVICE extension.` The list's contents
  are not examined.
- `dependencies` on any `<Environment>` (`jobEnvironments[i]`, `steps[i] -> stepEnvironments[j]`,
  or the environment template's `environment`) → `dependencies requires
  the SERVICE extension.` on the `dependencies` path. The list's contents are not examined,
  and neither is the Step Environment prohibition below (one error, not two).
- The `service` key of a Step's `dependencies` entry (§3.2 item 4) → `service requires the
  SERVICE extension.` on `steps[i] -> dependencies[j] -> service`. The name is not resolved
  (conformance `3.2--service-key-without-service-extension.invalid`). A plain template keeps
  `dependsOn` only.
- The four `onWrapService*` hooks of an `<EnvironmentActions>` are gated by pass 10
  (`<hook> requires the SERVICE extension.`, or `… the WRAP_ACTIONS and SERVICE extensions.`
  when `WRAP_ACTIONS` is not listed either), with the same rule for a `null` hook.

What follows from the missing extension is a consequence, not a finding, and is left
unreported: `service_diagnostics` drops every `Undefined variable: 'Service.<svc>…'` whose
`<svc>` one of the gated lists names. A template with `services:` and a Step listing `service:
Cache` and referencing `Service.Cache.*`, but no `extensions:`, therefore reports exactly the
`services` and `service` gating errors (plus anything unrelated, such as an undefined `Param.*`).

The pre-RFC-0009 keys `jobServices` (job template root) and `stepServices` (`<StepTemplate>`)
are not properties and are rejected at decode as unknown fields — with their model path and a
rename hint, see [parsing.md](parsing.md) "Pass 3" — as is `externalServices` on an environment
template (§9.1 rule 4). So is `runScope` on any `<Environment>`, with or without `SERVICE`:
RFC 0009 removed it, and the decode error carries the hint `'runScope' is not a property; …`
(see [parsing.md](parsing.md)).

**Prerequisites:** `SERVICE` requires `EXPR` and `ENV_PARAMS`, checked before pass 5 (see
[Entry Points](#entry-points)); a document that breaks the rule gets no other error.

**With the extension declared:**
- **Lists** (§1.1 items 8–9, §1.2): each `services` / `externalServices` list `must not be
  empty.` and `must not contain more than 10 elements.`
- **An Environment's `dependencies`** (§4 item 8 constraint 2;
  `validate_environment_dependencies`), on every `<Environment>` of either template kind:
  - On a `stepEnvironments` entry the list is rejected whole, whatever it names, at
    `steps[i] -> stepEnvironments[j] -> dependencies`: `a Step Environment follows its Step's
    dependencies and must not give a dependencies list of its own (Template Schemas §4 item 8
    constraint 4).` Nothing inside is examined.
  - On a `jobEnvironments` entry or an Environment Template's `environment`: `dependencies`
    `must not be empty.`; on `dependencies[j]`, a malformed entry (both keys or neither) is
    reported as in pass 6, a `dependsOn` entry reports `dependency 'dependsOn: Prepare' names a
    Step, but an Environment is entered by Sessions, not scheduled; an Environment may depend
    only on a Service, as 'service: <name>'.` (with `; did you mean 'service: Prepare'?` in
    place of the period when a Service of that name exists), an unknown `service` name reports
    `dependency 'service: Nope' not found: no Service of that name in services or
    externalServices.` (Job Template) or `… in this document's services.` (Environment
    Template, whose `environment` may list only a Service of the same document — so a document
    with no `services` can list nothing), and a repeat reports `duplicate dependency 'service:
    X'.` (an unknown duplicate gets both). An `environment:` entry reports `dependency
    'environment: <name>' names an Environment; an Environment does not request another
    Environment (Template Schemas §3.2, the paragraph before constraint 10).`, and its
    `required` / `enableIf` / `parameters` keys are part of the same error.
  - A Job Environment's entries join the dependency graph as an edge from each Step and each
    Service whose Sessions enter it to each Service listed (§3.2 constraint 12, §9.1 rule 3);
    see "Dependencies" below.
- **Name uniqueness** : `duplicate service name: '<name>'` on the offending
  `services` element for a repeat within the list (job creation and
  `check_environment_templates` report it the same way for a template edited after it was
  decoded; see [job-creation.md](job-creation.md)); `duplicate service requirement name:
  '<name>'` on the offending `externalServices` element. Of each list, the first ten repeats
  are reported and the rest counted in one error at the list (`and 4 more duplicate Service
  names.`, `and 4 more duplicate requirement names.`, with `CappedReports`), as job creation
  reports them; and, on `externalServices[i] ->
  name`, `'<name>' is also declared in services; a Service is either declared or required, not
  both.`
- **`<ServiceName>`, requirement names, and port names** (§9.2, §9.3 item 1, §9.8): on the `name` field, `'<name>' is not a valid identifier.`, `exceeds
  <max_identifier_len> characters.` (64, or 512 with FEATURE_BUNDLE_1), and `must not be
  'File'; it is reserved for Service.File.* references.`
- **Dependencies** (§3.2 constraints 10–12, §9 item 4, §9.1, §3.2 constraint 12;
  `validate_job_template_dependencies`), job template:
  - A Step's `service` entries (the one-of rule, its `dependsOn` entries, self-dependency and
    duplicates are pass 6's): on `steps[i] -> dependencies[j]`, an unknown name reports
    `dependency 'service: Nope' not found: no Service of that name in services or
    externalServices.` — or, when a Step of that name exists, `dependency 'Prep' names no
    Service; did you mean 'dependsOn: Prep'?`
  - A Service's `dependencies`, checked wholly here: `services[k] -> dependencies` `must not be
    empty.`; on `services[k] -> dependencies[j]`, a malformed entry as in pass 6, `dependency
    '<step>' not found.` for an unknown Step (`dependency 'Back' names no Step; did you mean
    'service: Back'?` when a Service of that name exists), `cannot depend on itself.` for
    `service: <own name>`, the unknown-Service message above for an unknown `service` name, and
    `duplicate dependency '…'.` Its `environment:` entries are permitted (Template Schemas §3.2,
    the paragraph before constraint 10) and are pass 11's, which also reports a repeated one. A
    `required`, `enableIf` or `parameters` key on any other entry (`dependsOn`, `step` or
    `service`) is reported at its own key with a Step's message, `'enableIf' is permitted only
    with 'environment'.` (§3.2 constraint 1; `structure::check_environment_only_keys`).
  - The combined graph (Step→Step, Step→Service, Service→Step, Service→Service edges, plus an
    edge from each Step and each Service whose Sessions enter a Job Environment to each Service
    that Environment lists; `compute_service_scopes`) must be acyclic. The first cycle is
    reported at the root path, each node spelled `Step X` or `Service X`: `dependencies contain
    a cycle: Step Use -> Service Indexer -> Step Use.`; when entering a Job Environment closed
    it, the message names the entrance: `dependencies contain a cycle: Step Prep -> Service X ->
    Step Prep (the Sessions of Step Prep enter Job Environment 'Client', which lists Service 'X',
    so Step Prep depends on it; Template Schemas §3.2 constraint 12).` A Service whose
    Sessions enter an Environment that lists it, by its `activation` or through its own
    `environment:` entry, is the cycle `X → X`; there is no exception for it: `dependencies
    contain a cycle: Service X -> Service X (the Sessions of Service X enter Job Environment 'E',
    which lists Service 'X', so it would wait for itself to be READY. There is no exception for
    an Environment that lists the Service: keep the Service's Sessions out of it: drop any
    'environment:' dependency of the Service that requests it, and decline a BY_DEFAULT one
    with a disabled 'environment:' dependency of the Service, or make it ON_REQUEST and
    request it only from the Steps that need it; Template Schemas §3.2 constraint
    12).` A cycle is reported here only when every edge on it is known — every `enableIf` it
    depends on is known (§7.6 rule 5: absent, a boolean scalar, or an expression whose value
    is known) and no Environment on it has an `exclusiveGroup` (`template::Entrance::Enters`);
    one that an `enableIf` not known or a group may close is
    checked at job creation over the resolved sets
    (`job::create_job::composition`), as is a cycle through an attached Environment Template.
    A `service` entry naming a required Service is not an edge. When there is a cycle the
    scopes are undefined and the check below is skipped. List order carries no meaning.
  - An unused Service — empty computed scope (§9.1 rule 4: "a Service in whose scope no Step
    falls"; a Service listed only by Services that are themselves unused is unused) — reports
    on `services[k]` (`unused_service_message`): when nothing lists it, `Service 'Cache' is
    unused: no Step, Service, or Job Environment lists it.`; when only other — unused —
    Services list it, they are named: `Service 'Backend' is unused: no Step is in its scope
    (Service 'Proxy' lists it, but no Step is in Proxy's scope either).` / `… (Services 'Side'
    and 'Car' list it, but no Step is in their scope either).` (exploratory report S4: the
    earlier wording claimed nothing listed it). A Service listed only by Job Environments no
    Step's Sessions enter (an `ON_REQUEST` one no Step requests, or one every Step's `enableIf`
    excludes) reports `Service 'X' is unused: no Step is in its scope (Job Environment 'E' lists
    it, but no Step's Sessions enter it).` (`…, and no Step is in the scope of Service 'P'` when
    unused Services list it too). Where the scope depends on an `enableIf` not known (§7.6 rule 5), only a
    Service no Step can be in the scope of is rejected here
    (`ComputedServiceScope::possibly_used`); job creation decides the rest. A Job Environment
    that *references* the Service without listing it does not keep it used (and is itself a
    pass 8 error). Of each list, the first ten unused Services, and the first ten unused
    `externalServices` entries, are reported and the rest counted at the list (`and 5 more unused
    Services.`, `and 5 more unused requirements.`, with `CappedReports`).
- **Dependencies, environment template** (§1.2 item 6, §3.2 constraint 1, §9 item 4;
  `validate_environment_template_dependencies`): `services[k] -> dependencies` `must not be
  empty.`; on `services[k] -> dependencies[j]`, a malformed entry as in pass 6, a `dependsOn`
  entry reports `dependency 'dependsOn: Prepare' names a Step, but an Environment Template has
  no Steps; a Service here may depend only on a Service of the same document, as 'service:
  <name>'.` (with the `did you mean 'service: Prepare'?` hint when a Service of that name
  exists), an unknown name `dependency 'service: Nope' not found: no Service of that name in
  this document's services.`, plus `cannot depend on itself.` and `duplicate dependency
  '…'.`, and, as in a Job Template, `'<key>' is permitted only with 'environment'.` at the
  `required`, `enableIf` or `parameters` key of any other entry. An `environment:` entry follows a Step's rules (§1.2 item 6 constraint 5), which pass
  11 checks (a repeated one included, `duplicate environment dependency '<name>'.`), with the
  document's own `environment` in the place of a Job Environment: an entry that names it is
  checked against it (an unknown key, a value of the wrong type, `required: false`, which
  reports `must not be false: 'Tools' is this document's environment, which is always present
  (Template Schemas §1.2 item 6 constraint 5).`, and a decline of an `ALWAYS` one, which
  reports at `-> enableIf` the same "no Service can leave out an ALWAYS Environment" error as a
  Job Template's Service), and the Service must supply the parameters without a `default` of
  it when it applies to the Service (constraint 7). A disabled entry may carry `parameters`,
  which are not checked, and an entry may have an `enableIf` expression. The one rule
  constraint 5 adds is checked here: an entry known to be enabled (§7.6 rule 5) that does not
  name the document's own `environment` reports at the entry `must give 'required: false':
  dependency 'environment: <name>' of a Service in an Environment Template does not name this
  document's environment, so it can name only an Environment of an Environment Template
  attached before this one, which the Service cannot rely on being attached (Template Schemas
  §1.2 item 6 constraint 5).` (`service::other_document_request_message`; job creation reports
  it, at the same path, for an entry whose `enableIf` is known only then). Any other name is
  resolved at job creation and by `check`: among the Environments of the Environment Templates
  attached before this one, as a Step's entry is among the attached ones (see
  [job-creation.md](job-creation.md), "An Environment Template's Service"): a name that two or
  more define refers to each of them, a decline of an `ALWAYS` match is an error (except one
  from a document without `ENV_PARAMS`, on which the entry has no effect), and no match has
  no effect (an enabled entry, which gives `required: false`, gets a warning). A cycle among the `service` entries and the edges the document's `environment`
  adds (`environment_template_service_cycle`, see the environment-template pipeline above)
  reports `dependencies contain a cycle: Service A -> Service B -> Service A.` at `services`.
  Scope is not checked here: an attached Service's scope is computed over the combined Job at
  submission, and one nothing lists is never started rather than rejected.
- **Requirement ports** (§9.8 item 2): `externalServices[i] -> ports` `must not be empty.` /
  `must not contain more than 10 elements.`; `duplicate port name '<name>'.` on the element
  (see "Bounded `ports` errors" below); the identifier rules above on `ports[j] -> name`. `protocol` is the same serde enum as a
  `<ServicePort>`'s.
- **Ports** (§9 item 6): `ports` `must not be empty.` / `must not contain more than 10
  elements.`; `duplicate port name '<name>'.` on the element (see "Bounded `ports` errors"
  below).
- **Port numbers per protocol** (§9 item 6.4): on `ports[i] -> port` of the later
  port, `<TCP|UDP> port <n> is also used by port '<earlier>'; two ports with the same protocol
  must not have the same port number.` Only literal numbers are compared here (one that
  carries an expression is compared at job creation, once resolved — see
  [job-creation.md](job-creation.md)). The same number on a TCP port and a UDP port is
  allowed. Each port is looked up once in a map of the earlier ones, and the errors are bounded
  as below. `protocol` itself (`TCP` | `UDP`, default `TCP`) is a serde enum, so `udp`, `SCTP`,
  or a format string is `unknown variant`.
- **Numeric `@fmtstring` fields**, checked on the field path when the value carries no
  expression (a format string is type-checked and, when static, range-checked by pass 8, and
  resolved and range-checked at job creation, like `<Action>.timeout`):
  `port` `must be between 1 and 65535.`; each of `healthCheck.readinessIntervalSeconds`,
  `healthCheck.readinessTimeoutSeconds`, `healthCheck.healthIntervalSeconds`, and
  `healthCheck.failureThreshold` `must be > 0.`; `restartPolicy.maxRestarts` `must be >= 0.`;
  any of them `must be an integer.` when the text is not an integer
  (`service::int_in_range`, which job creation uses for the resolved value too). An integer
  too large or too small for `i64` is outside the field's range: `port` gives its range
  message, and a field whose range reaches `i64::MAX` gives `must be at most
  9223372036854775807.` above it (the spec sets no maximum; it is this implementation's limit)
  and its range message below 0. Pass 8 reads a static multi-segment value the same way (see
  "Numeric `@fmtstring` fields" above). In the other integer fields a format string known at
  template validation that is an integer beyond `i64` gets the field's parse message: an
  action's `timeout` and `notifyPeriodInSeconds`, as their literal forms do, and the
  `TASK_CHUNKING` chunks fields `defaultTaskCount` and `targetRuntimeSeconds` (whose literal
  string forms are reported at the task parameter, `Cannot parse '<text>' as integer`).
- **`completedTasks` required** (§9.5 item 2): a literal `maxRestarts` greater
  than 0 without `completedTasks` reports, on `restartPolicy`, `completedTasks must be provided
  when maxRestarts is greater than 0 (maxRestarts is 2): a template that allows relaunch must
  say what a relaunch means for completed Tasks, KEEP or RERUN (Template Schemas §9.5 item 2).`
  (`service::completed_tasks_required_message`). `maxRestarts` 0, explicit or defaulted, needs
  none; a format-string `maxRestarts` is checked with the same message when it is resolved at
  job creation (see [job-creation.md](job-creation.md)).
- **Health-check consistency** (§9.4 items 3 and 6, §9.7 item 3):
  `script -> actions`: `onHealthCheck must be defined when healthCheck.type is COMMAND.`;
  `script -> actions -> onHealthCheck`: `onHealthCheck must not be defined when
  healthCheck.type is <TCP_CONNECT|STDOUT>.` (the default type is `TCP_CONNECT`). A
  `TCP_CONNECT` `ports` list `if provided, must not be empty.`, `must not contain more than
  10 elements.` (§9.4 item 2, as a Service's own `ports`), and an entry that repeats an
  earlier one reports `duplicate port name '<name>'.` on `healthCheck -> ports[k]` (and is not
  checked again). Each other entry that is not a declared port reports `references undeclared
  port '<name>'; declared ports: main, metrics.` on `healthCheck -> ports[k]` (`no ports are
  declared` in place of the list when the Service declares none). The declared names are
  listed once per check with `capped_name_list` (50 names or 512 bytes, then `, and N more`).
  These checks are in `service::check_declared_health_check`.
  A `STDOUT` check that gives `failureThreshold` without `healthIntervalSeconds` reports, on
  `healthCheck -> failureThreshold`, `a STDOUT health check gives failureThreshold only
  together with healthIntervalSeconds; without a heartbeat interval there is no probe for it to
  count.` (a format-string `failureThreshold` counts as given). Job creation reports the same
  error at the same path when a format-string `healthIntervalSeconds` resolves to `null`,
  which §9.5.1 treats as not provided, beside a `failureThreshold` that resolves to a number;
  a `failureThreshold` that also resolves to `null` is not provided either
  (`instantiate_service`). A `STDOUT` check that gives
  `readinessIntervalSeconds` is rejected at decode as an unknown field, since the `STDOUT` form
  has no such property (as `ports` is on the other two forms).
- **Health check and port protocols** (§9 item 7, §9.4 item 2): a `TCP_CONNECT`
  `ports` entry naming a UDP port reports, on `healthCheck -> ports[k]`, `port '<name>' has
  protocol UDP and cannot be probed by a TCP_CONNECT health check; only TCP ports may be
  named.` A Service none of whose ports is TCP whose effective check is `TCP_CONNECT` reports,
  on `healthCheck`, `the default TCP_CONNECT health check has no TCP port to probe: none of
  the Service's ports has protocol TCP, so a healthCheck of type STDOUT or COMMAND is
  required.` when `healthCheck` is omitted, or `a TCP_CONNECT health check has no TCP port to
  probe: …` (same tail) when one of type `TCP_CONNECT` is given. (Not reported when `ports` is
  empty, which is already an error.) A Service with at least one TCP port may omit the check
  whatever else it declares: the default probes its TCP ports only.
- **Bounded `ports` errors** (Q14): a `ports` list with more than 10 entries is reported as
  such, and every entry is still checked, with one map lookup each. So that an oversized list
  cannot make the output grow with it, each kind of per-entry error of one list (a repeated
  name in a Service's, a requirement's, or a `TCP_CONNECT` check's `ports`; a reused port
  number; a check entry that does not name a declared TCP port, undeclared or UDP) is reported
  at most ten times, and the rest are counted in one error on the list: `and N more duplicate
  port names.`, `and N more ports that reuse a port number.`, `and N more entries that do not
  name a declared TCP port.` (`service::CappedReports`). An empty list and a repeated name are
  reported with `service::EMPTY_PORTS_MESSAGE` and `service::repeated_names` /
  `duplicate_port_name`, which job creation reuses for a template edited after decoding.
- **Echoed names:** a template being decoded, or one edited after decoding, may give a name of any
  length, and one message can be repeated for each entry that reaches the name. So a SERVICE
  message of template validation, `check_environment_templates` or job creation shortens every
  name it quotes to 64 characters and `...` (`service::shortened_name`), and a list of names in
  such a message is also capped (`helpers::capped_name_list`). The cases, smallest first:
  1. A Service's, a port's or a requirement's name, in every SERVICE message: the `Service 'X'`
     labels, `service: X` in a dependency, and the unused, duplicate, identifier,
     requirement-matching and port-reference messages.
  2. A Step's or an Environment's name in a message only SERVICE has: an Environment's or a
     Service's dependency that names a Step or an Environment, a Service's unknown or repeated
     `dependsOn` (`service::EchoedName::Shortened`), the `did you mean` hint
     (`helpers::dependency_kind_hint`), a `Service.*` reference that is not listed, an unused
     Service's listing Environments, §4.3 WRAP_ACTIONS constraint 6 (`the Sessions of Step 'X'
     enter wrapping Environment 'E'`), an attached Service's entries (§1.2 item 6 constraint 5,
     §3.2.1 items 2 to 4), and a Service's wrap layers (`service_wrap_layers_of_documents`; its
     Services are grouped by the Environments, not by the names shown).
  3. An Environment's name in an openjd-rs message that SERVICE reports for a Service: a
     Service's `environment:` entry (§3.2 constraints 3, 5, 7 and 8, item 3.2, §3.2.1 items 2 and
     3) and its combined host requirements (§3.3.3). The message names the Environment as
     `RequesterKind::shown_name` says: shortened for a Service, and whole for a Step, as openjd-rs
     names it.
  4. Not shortened: a Step's or an Environment's name in openjd-rs's own messages about a Step,
     such as a Step's `dependsOn` (`service::EchoedName::Whole`), `Resolved for Step 'A'`, and
     `helpers::validate_identifier`; in openjd-rs's messages reported once per Environment, even
     where SERVICE makes them say `Step or Service`, such as an attached Environment that no
     entry can reach and whose parameters no Step or Service can supply (§3.2.1 items 3 and 4),
     which repeat no name per entry; and every name in a dependency-cycle message, which names
     each node by its graph label (an open item). The graph keeps each Environment's label once
     (`DependencyGraph::environment`), not on each edge entering it adds, so its size does not
     grow with the label's length times those edges.

  RFC 0014 adds two messages to case 2, each repeated per dependency or per daemon:
  - the COLOCATED_SERVICE §9.10 constraint 1 messages (below), which name each Service
    (`DependencyGraph::shown_label`) and the Environment an edge enters
    (`DependencyGraph::environment_label` with `EchoedName::Shortened`) shortened;
  - the ENV_DAEMON §4.6.3 hooks and `TCP_CONNECT` messages (below), which name the Step or
    Service, the wrapper and the daemon's Environment shortened (`env_daemon::WrappedDaemonCheck`,
    at template validation and through `check_wrapped_daemons` at job creation).

  `tests/integration/test_service_long_names_corpus.rs` checks the rule: it gives every Step and
  Environment of every SERVICE template in the repository (the CLI's test templates and
  `tests/fixtures/rfc0009`) a 100-character name, runs the three stages, and finds no message
  that shows one whole outside case 4; a table covers the cases no template reaches, and the two
  RFC 0014 messages, whose templates are not in the repository.
- **Reused validators:** `variables`
  (`validate_variables`, shared with `<Environment>`), `hostRequirements`
  (`validate_host_requirements_in_context`, shared with `<StepTemplate>`), every defined
  action (`validate_action`), and `script.embeddedFiles` (`must not be empty.` plus
  `validate_embedded_files` and the identifier/filename length limits).

The discriminator of `healthCheck` and the `completedTasks` enum are enforced by serde
(`unknown variant`), as is the presence of `ports`, `script`, and `onRun`. `healthCheck` is
decoded by hand (`template::service::HealthCheckVisitor`) with serde's messages rather than as
an internally tagged enum, whose buffered values are reported at `healthCheck`. Its errors come
in this order, whatever the order of the keys: an unknown `type` at `healthCheck -> type`; a
missing `type` at `healthCheck`; the first field in key order that the `type` does not have, at
`healthCheck`, with its rename hint (see `decode_errors.rs`); then the first value in key order
that is not valid, such as `readinessTimeoutSeconds: [1, 2]`, at `healthCheck ->
readinessTimeoutSeconds`, or for `ports` the first entry that is not a string, at
`healthCheck -> ports[i]`. A field given twice is an error as soon as it is read. The visitor
keeps every value before it decides, with only the one level of list that `ports` can hold
(`FieldSeed`, `ShallowSeed`; a deeper list or any mapping is kept empty, which gives the same
message, and a float a `serde_json::Value` cannot hold is kept as a float), so keeping it costs
no recursion that grows with the value's depth. It raises a value error at
`healthCheck` as `<field>: <message>` (`ports[i]: <message>` for an entry;
`service::health_check_field_error`), and `decode_errors::located_message` moves the field, and
the index, into the path. The pre-revision
spellings — `readinessCheck`, `onReadinessCheck`, `timeoutSeconds`, `intervalSeconds` — are
unknown fields (conformance fixtures `9.4--health-old-readiness-check-key.invalid` and
`9.4--health-old-timeout-seconds-key.invalid`).

Not in this pass: `Service.*` scope rules (§9 job-creation exclusion; pass 8, "Service scopes"), the
wrap hooks the Sessions entering an Environment call for (§4.3 WRAP_ACTIONS constraint 6; pass 10),
the `environment:` entries of a Service's `dependencies` (pass 11), `let` bindings and format
strings inside a Service (pass 8), job creation of Services (see
[job-creation.md](job-creation.md)), and the submission-time checks (next section).

## Pass 13: ENV_DAEMON (RFC 0014)

`env_daemon.rs` validates or rejects an Environment's daemon (Template Schemas §4.6) on every
Job Environment, Step Environment and Environment Template `environment`:

- **Without `ENV_DAEMON`** each written `ports`, `healthCheck`, `restartPolicy`, `onDaemonRun`
  and `onDaemonHealthCheck` is an error at its path, `<field> requires the ENV_DAEMON
  extension.` (§4 items 12 to 14, §4.3 items 7 and 8; an Environment Template that defines a
  daemon must list the extension itself, §1.2 item 3). Each of these keys decodes with
  `deserialize_present`, so one written as `null` is a decode error at the key rather than an
  absent field. Inside them, as for a Service, a numeric field (`maxRestarts`, a health check
  number) and a `TCP_CONNECT` check's `ports` written as `null` are not provided. `Env.Port.*` of a declared port is still in pass 8's scope, so the gating error
  is not followed by an undefined variable.
- **Constraint 2.** On an Environment whose script does not define `onDaemonRun`, each of those
  fields is `<field> is permitted only on an Environment whose script defines onDaemonRun
  (Template Schemas §4.6 constraint 2).`, and nothing else is checked. With `onDaemonRun`,
  `healthCheck` is required (`must be provided on an Environment whose script defines
  onDaemonRun; a daemon's health check has no default …` at `healthCheck`), in
  `env_daemon::daemon_health_check_errors`, which job creation also calls for a template edited
  after decoding (job-creation.md "A daemon `ports` list or health check").
- **Constraint 3.** `ports` has 1 to 10 elements with distinct names, each an identifier
  (`if provided, must not be empty.`, since a daemon's `ports` is optional, `duplicate port name
  '<name>'.` on the repeat, with the name shortened to 64 characters, through the Service rule's
  `service::repeated_names` and `service::duplicate_port_name`, `'1x' is not a valid port name:
  …`), in `env_daemon::check_daemon_ports`, which job creation also calls for a
  template edited after decoding. A list over 10 gets only the count error, and its elements are
  not checked one by one, so the errors stay bounded. A `port` key, or a
  `protocol` other than `TCP` or `UDP`, is a decode error.
- **Constraint 4.** A `TCP_CONNECT` check needs a TCP port (`a TCP_CONNECT health check has no
  TCP port to probe: …`, a message of the daemon's own, since its `ports` may be omitted and its
  check has no default); the other checks of a declared health check are a Service's
  (`service::check_declared_health_check`, one home for both): literal numbers `> 0`, a
  `TCP_CONNECT` check's `ports` not empty, at most 10 entries (`must not contain more than 10
  elements.`, the Environment's own limit), no name twice (`duplicate port name '<name>'.` on
  the repeat), and naming only declared TCP ports, and a `STDOUT` check's `failureThreshold`
  only with `healthIntervalSeconds` (as written here; job creation also rejects one beside an
  interval that resolves to `null`, as for a Service: job-creation.md "Resolved-value checks on
  carried-forward fields"). The messages, and the bounds on them, are a Service's (see
  "Health-check consistency" and "Bounded `ports` errors" in pass 12): each echoed name is
  shortened to 64 characters, the declared ports are listed once with
  `helpers::capped_name_list` (or "no ports are declared"), and after ten errors of one kind the
  rest are counted in one at `healthCheck -> ports`. A decode error inside the check is moved
  to its field (`healthCheck -> readinessTimeoutSeconds`, `healthCheck -> ports[i]`) and a
  pre-revision field name gets its rename hint, as for a Service's
  (`decode_errors::within_health_check_owner` admits `jobEnvironments[k]`,
  `stepEnvironments[k]` and an Environment Template's `environment` as owners).
  `onDaemonHealthCheck` is defined exactly when the type is `COMMAND`
  (`env_daemon::daemon_probe_action_errors`). Job creation rechecks all of constraint 4 for a
  template edited after decoding, through the same two functions,
  `env_daemon::daemon_health_check_errors` and `env_daemon::daemon_probe_action_errors`.
- **Constraint 5.** A literal `maxRestarts` is `>= 0`; a format string is checked at job
  creation. `completedTasks` is a decode error.
- **§4.6.3 (constraint 8).** `env_daemon::WrappedDaemonCheck` is the one implementation, here
  and at job creation. Here it is fed, for the Sessions of each Step and each Service, the
  Environments of the Job Template they are known to enter, in order: the Job Environments
  `Entrances::from_known_enable_ifs` reports as `Enters`, then the Step's Step Environments
  whose `enableIf` is known to be `true`. Wherever a wrapping Environment comes before one that
  defines `onDaemonRun`, the wrapper must define both daemon hooks (`the Sessions of Step 'S'
  enter wrapping Environment 'W', defined by the Job Template, and then the Environment 'D'
  (stepEnvironments of Step 'S'), which defines onDaemonRun, so the wrapper must define
  onWrapDaemonRun and onWrapDaemonHealthCheck; missing: … (Template Schemas §4.3 WRAP_ACTIONS
  constraint 6, §4.6.3).` at the wrapper's `actions`), and the daemon's health check is not
  `TCP_CONNECT` (`… enter the wrapping Environment 'W', defined by the Job Template, before the
  Environment 'D' …, so its daemon is wrapped and may not have a TCP_CONNECT health check …` at
  its `healthCheck`). Each error names the first Step or Service whose Sessions enter both, with
  its name shortened to 64 characters (pass 12's "Echoed names" case 2, as for constraint 6), and
  is reported once for each pair of Environments. Of one wrapper's hooks errors the first ten are
  reported and the rest counted in one at its `actions` (`and N more Environments that define
  onDaemonRun and are entered after wrapping Environment 'W', defined by the Job Template.`), and
  each label names its Environment shortened to 64 characters, so a wrapper entered before many
  daemons gives a bounded output. A wrapper's own daemon and one entered before
  it are not wrapped. Only a Session with exactly one wrapping Environment is checked: with more,
  the single-layer rule is its error. A Session whose Environments were already checked is not
  checked again, so the pairs are examined once for each distinct sequence of Environments;
  listing each entity's Environments still costs Steps times Environments, as building the
  `Entrances` table does. What is not
  known here, and every attached Environment, is checked at job creation (see "Submission-time
  checks").

The `Env.Port.*` scope (constraint 6) is pass 8's: `Env.Port.<name>` is only in the declaring
Environment's session scope, so a reference from another Environment, a Step or Service, a
`timeout`, a `cancelation`, an `enableIf`, `hostRequirements`, or a daemon number is an
undefined variable. With `ENV_DAEMON`, the rule that an environment script defines an action
counts `onDaemonRun`, and its message names it (`must define at least one of onEnter or onExit,
or onDaemonRun.`).

## Pass 14: COLOCATED_SERVICE (RFC 0014)

`colocated_service.rs` validates or rejects a Service's `placement` (Template Schemas §9 item 11,
§9.10) on every Service of a Job Template's or an Environment Template's `services`. It runs
only when the document lists `SERVICE`; without it `services` itself is the error.

- **Decode.** `placement` is `ANY_HOST` or `WITH_CONSUMERS` (`ServicePlacement`),
  case-sensitive; any other value is a decode error at `services[k] -> placement` (`unknown
  variant `with_consumers`, expected `ANY_HOST` or `WITH_CONSUMERS``). An absent one is
  `ANY_HOST` (`Service::placement`).
- **Without `COLOCATED_SERVICE`** each written `placement`, whatever its value, is an error at
  its path, `placement requires the COLOCATED_SERVICE extension.`
- **Constraint 3.** Each `port` of a `WITH_CONSUMERS` Service's `ports`, literal or format
  string, is an error at `services[k] -> ports[i] -> port`: `a Service whose placement is
  WITH_CONSUMERS must not provide a port number, as a literal or a format string; the scheduler
  allocates every number of its host instances (Template Schemas §9.10 constraint 3).` After
  ten of them, on an oversized `ports` list, the rest are counted in one at `services[k] ->
  ports`: `and N more ports that provide a port number.` (`service::CappedReports`, as for
  pass 12's port errors).
- **Constraint 1.** Over the dependency graph that pass 12's cycle check uses
  (`service_scope::known_job_template_graph`; for an Environment Template,
  `service_scope::environment_template_graph`), each edge from an `ANY_HOST` Service to a
  `WITH_CONSUMERS` one is an error at the depending Service's `services[k]`
  (`service_scope::any_host_on_with_consumers`, the one home of the rule, which job creation also
  uses): `Service Central, whose placement is ANY_HOST, lists Service Local, whose placement is
  WITH_CONSUMERS, in its dependencies: the host the scheduler chooses for an ANY_HOST Service
  need run no instance of a WITH_CONSUMERS Service (Template Schemas §9.10 constraint 1).`, or,
  for an edge entering an Environment adds, `… depends on Service Local, whose placement is
  WITH_CONSUMERS, because its Sessions enter Job Environment 'Client', which lists it: …`. Each
  Service, and the Environment an edge enters, is named by its graph label with its name
  shortened as pass 12's "Echoed names" shorten a Service's (`DependencyGraph::shown_label`, and
  `DependencyGraph::environment_label` with `EchoedName::Shortened`: `Service <64 characters>...`
  or `Job Environment '<64 characters>...'`, then ` (<document>)` for an attached one), because the
  message is repeated for each dependency, so a long name stays bounded. Cycle messages keep the
  whole labels. The
  graph's edges are the ones known here: each `service:` entry naming a Service of the document,
  and an Environment the Service's Sessions are known to enter (`Entrances`, as for the cycles).
  An edge decided by an `enableIf` that is not known, by an `exclusiveGroup`, or by an attached
  Environment, and a `service:` entry naming an `externalServices` requirement, are checked at
  job creation (see [job-creation.md](job-creation.md#placement-colocated_service)). The check
  runs whether or not pass 12 found a cycle, since each edge it reports is an error either way.
  The shared helper counts a Service's dependencies past ten in one error, but a document has at
  most ten Services (`MAX_SERVICES`), so template validation cannot reach that cap; only job
  creation and `check_environment_templates`, over the combined Job, can (see
  [job-creation.md](job-creation.md#placement-colocated_service)).

## Submission-time checks (RFC 0009, Template Schemas §1.2.2 items 2–4, §9.9 last two rows)

Some of the SERVICE extension's rules relate documents that only the scheduler sees together
— a Job Template and the Environment Templates attached to a submission — and so cannot run
when a template is validated on its own (the cycles through an attached Environment or
Service, or an `enableIf` not known (§7.6 rule 5) or an `exclusiveGroup`, are among them; see
[job-creation.md](job-creation.md#services-service)). `create_job`
(`job/create_job/services.rs`) makes them against the combined Job. Requirement matching runs
once every Step and Job Template Service has taken §7.4.1's steps and before any external Service
is instantiated, also for a submission with no attachment, which has no Service to match, and a
violation is reported alone, in one `ModelValidation` error whose model name is `Submission` and
whose paths are rooted at the document (`JobTemplate`, `EnvironmentTemplate[i]` by attachment
index, or the label the caller gave the attachment), or, with no attachment, for `JobTemplate`
at the Job Template's own paths:

- **Requirement matching (§1.2.2 item 2).** Each entry of the Job Template's
  `externalServices` must match exactly one attached Service with the same `name`, which must
  declare every listed port with the same `protocol`. Reported at `JobTemplate ->
  externalServices[i]` as `required Service '<r>' is not provided: no Environment Template is
  attached …` / `… none of the attached Environment Templates (<docs>) defines a Service named
  '<r>' …`, `required Service '<r>' is ambiguous: <n> attached Environment Templates define a
  Service with that name (<docs>); a requirement must match exactly one …`, `required Service
  '<r>' is provided by <doc>, which is missing port '<p>'; its ports: <names> …`, or
  `required Service '<r>' is provided by <doc>, whose port '<p>' has protocol <P> but the
  requirement declares <Q> …`, each ending `(Template Schemas §1.2.2 item 2).` Matching uses
  the requirement alone; a match is recorded as a `RequirementBinding`.
- **Service names are per document (§1.2.2 item 3) — not a check.** An external
  Service's `name` may equal that of another external Service or of a Service in the Job
  Template's `services`; the submission is not rejected for it unless a requirement names the
  duplicated external name (the ambiguity above). The Job Template's `Service.*` references
  resolve to its own Services first (pass 8 seeds the document's own Services and its
  requirements), and the merge keeps same-named Services distinct by stamping each with its
  `job::Document` (see [job-creation.md](job-creation.md#services-service)).
  Within one document the §9.2 / §1.1 item 9.4 uniqueness check (pass 12) applies unchanged.
- **Template Schemas §4.3 WRAP_ACTIONS constraint 6 over the combined Job (§1.2.2 item 4;
  `check_wrap_hooks`).** Once every entity's Environments are known, a wrapping Environment of
  the combined `jobEnvironments` (inline or attached) that the Sessions of a Service with a
  non-empty scope enter (`job::Service::enters_job_environment`) must define `onWrapEnvEnter`,
  `onWrapEnvExit`, and the four `onWrapService*` hooks; and one from a document that declares
  `SERVICE` that a Task Session enters — or a `stepEnvironments` wrapper whose `enableIf` was
  not a literal `true` — must define `onWrapEnvEnter`, `onWrapTaskRun`, and `onWrapEnvExit`
  (without `SERVICE`, RFC 0008's all-three rule was checked at template validation). Reported
  at `<doc> -> environment -> script -> actions` or `JobTemplate -> jobEnvironments[i] ->
  script -> actions`: `the Sessions of Service 'Cache' enter wrapping Environment 'Wrap',
  defined by <doc>, which therefore must define onWrapEnvEnter, onWrapEnvExit,
  onWrapServiceEnter, onWrapServiceRun, onWrapServiceHealthCheck, and onWrapServiceExit;
  missing: <hooks> (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §1.2.2 item 4).` (an
  attached Service is named `Service 'Cache' (<doc>)`; the Task form names `Step 'S'` and ends
  `(Template Schemas §4.3 WRAP_ACTIONS constraint 6).`). When the defining document does not
  declare `SERVICE`, so cannot define the hooks, the message adds: `Its document, <doc>, does
  not declare the SERVICE extension, so it cannot define the onWrapService* hooks: declare
  SERVICE and define them, or declare ENV_PARAMS and make the Environment ON_REQUEST …` or, for
  a document that lists `ENV_PARAMS`, the remedies of making it `ON_REQUEST` or declining a
  `BY_DEFAULT` one (`<doc>` is `the Job Template` or the attachment's name, as written.) An
  Environment Template on its own is never rejected for lacking Service hooks; it is rejected
  here only when a Service with a non-empty scope enters it. The Service Sessions' single-layer
  rule is checked here too, over each used Service's final Environment set, reported at the
  Service (`JobTemplate -> services[i]` or `<doc> -> services[i]`) as `its Sessions would enter
  2 Environments that define wrap hooks (onWrapEnvEnter, onWrapEnvExit, onWrapService*): …`,
  Services with the same layers sharing one error at the first.

- **Template Schemas §4.6.3 over the combined Job (RFC 0014; `check_wrapped_daemons`, through
  `env_daemon::WrappedDaemonCheck`, as at template validation).** For each Step that is not
  stopped and each used Service, the Environments its Sessions enter, in order (the Environments
  of the Job, inline or attached, then a Step's Step Environments that it enters). Wherever a
  wrapping Environment comes before one that defines `onDaemonRun`, the wrapper must define both
  daemon hooks, whatever its document declares, and the daemon must not have a `TCP_CONNECT`
  check: `the Sessions of Step 'S' enter wrapping Environment 'W', defined
  by <doc>, and then the Environment 'D' (stepEnvironments of Step 'S'), which defines
  onDaemonRun, so the wrapper must define onWrapDaemonRun and onWrapDaemonHealthCheck; missing:
  … (Template Schemas §4.3 WRAP_ACTIONS constraint 6, §4.6.3).`, adding, for a wrapper from a
  document that does not declare `ENV_DAEMON`, `Its document does not declare the ENV_DAEMON
  extension, so it cannot define them: …` with the remedies §4.6.3 gives. Filed under §7.4.1
  step 7 after `check_wrap_hooks`'s errors, once for each pair. With `ENV_DAEMON` declared by a
  wrapper's document, `check_wrap_hooks` also applies the Task-Session form of constraint 6 to
  it, as with `SERVICE`.
- **Template Schemas §9.10 constraints 1 and 2, and §9.10's combined attribute check
  (RFC 0014, `COLOCATED_SERVICE`; the attribute check is made at job creation only).** See [job-creation.md](job-creation.md#placement-colocated_service).

The 10-element cap on `services` (pass 12) is per document; the combined list is not capped.
Everything else in §9.9 is checked per document by the passes above.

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
| `STANDARD_ATTRIBUTE_CAPABILITIES_V2023_09` | `attr.worker.os.family`, `attr.worker.cpu.arch`, `attr.worker.preemptible` (RFC 0009) |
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
- `validate_parameter_definitions(defs, path, max, name, check, errors)` — a list of
  parameter definitions: at least one element, at most `max`, unique names ("duplicate
  parameter name: 'X'" at the definition), then `check` on each definition. Used for a Job
  Template's `parameterDefinitions` (pass 6), an Environment Template's
  `parameterDefinitions`, and an Environment's `envParameterDefinitions` (pass 11).
