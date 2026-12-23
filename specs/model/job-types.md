# Instantiated Job Types

The `job` module contains types produced by `create_job()`. These represent a fully instantiated
job where template-scope format strings have been resolved to concrete values. Session-scope and
task-scope fields remain as `FormatString` for evaluation at runtime.

All types derive `Debug, Clone, Serialize`, most with `#[serde(rename_all = "camelCase")]`.
The exceptions: `CancelationMode`, whose serde impls are written by hand; `TaskParameter`, whose
`Serialize` is written by hand and whose `Deserialize` goes through a private wire type (see
each below); and `Document`, which is internally tagged (`{"kind": "JobTemplate"}`, with its
variant fields in camelCase).

## Resolution Scopes

The OpenJD specification defines three resolution scopes that determine when format strings
are evaluated:

| Scope | When Resolved | Examples |
|-------|--------------|----------|
| TEMPLATE | At `create_job()` time | Job name, step names, host requirement values, parameter space ranges, step-level let bindings |
| SESSION | At session start | Environment variables, environment script commands, embedded file data |
| TASK | At task execution | Step script commands/args, step embedded file data |

Template-scope fields become concrete `String`/`f64`/`i64` values in the `job::*` types.
Session and task-scope fields remain as `FormatString` because they depend on runtime context
(e.g., `Session.WorkingDirectory`, `Task.Param.*`).

One exception separates symbol scope from resolution time: action `timeout` and
`notifyPeriodInSeconds` validate in TEMPLATE scope (only job-creation-stage symbols may be
referenced — no `Session.*`/`Task.*`/`Env.File.*`/`Env.Param.*`), yet they remain `FormatString` in the
`job::*` types and resolve on the worker alongside the host-context fields.

## Type Definitions

### Job

```rust
pub struct Job {
    pub name: String,                                    // Resolved from FormatString
    pub description: Option<String>,
    pub extensions: Option<Vec<String>>,
    pub parameters: IndexMap<String, JobParameter>,      // Insertion-ordered
    pub steps: Vec<Step>,                                // top-level Steps only
    pub loops: Vec<Loop>,                                // CONTROL_FLOW loops (RFC 0013)
    pub job_environments: Option<Vec<Environment>>,
    pub job_environment_documents: Option<Vec<Document>>, // Some when attached; skipped when None
    pub outputs: Option<Vec<JobOutput>>,                 // CONTROL_FLOW job outputs
}
```

`steps` holds one `Step` per top-level Step of the template, in template order. `loops`
holds one [`Loop`](#loop-control_flow-rfc-0013) per loop, in template order, and each
records its index among the template's `steps` entries, so a Job alone can list its
entries in template order. A loop's body Steps are in neither: an instance of each is
created per iteration (see [job-creation.md](job-creation.md) § Loops). `loops` has
`#[serde(default)]` and is skipped when empty, so a Job without loops serializes as
before. Code that knows only Steps reads `steps` unchanged.

`job_environments` are the Environments of the Job in its Environment order (Template Schemas
§1.1 item 7): those of the Environment Templates attached to the submission, in the scheduler's
order, then the Job Template's `jobEnvironments`. `job_environment_documents` names the document
that declares each, index for index: `EnvironmentTemplate { index, label }` for an attached one
(see [Document](#environment-parameter-values-env_params)) and `JobTemplate` for the Job
Template's own. `create_job` writes `Some` exactly when an Environment Template is attached, and
`None` with none attached, which is not serialized, so such a Job serializes without the key. It takes part in `PartialEq` and
`Hash`. A Session enters a Step's Environments by the `(document, environment)` keys
`Job::entered_job_environments` gives, which read it when the Step has no statuses.

`parameters` uses `IndexMap` (not `HashMap`) so its order is deterministic. `create_job`
lists the entries of the `JobParameterValues` it was given for the job template's
parameters in definition order, then every other entry (such as parameters an environment
template contributes) in name order, which is byte order and so case-sensitive. Equality
and hashing ignore this order (see [public-api.md](public-api.md)), but serialization and
iteration follow it.

**Divergence from the Python reference:** openjd-model-for-python 0.14's `create_job` builds
`Job.parameters` from the job template, so it holds only the job template's parameters. Here
it also holds the parameters only an environment template defines. The job template's own
parameters are in the same order in both.

`outputs` holds the template's `jobOutputDefinitions`, in order, or `None` when it has
none. It has `#[serde(default)]` and is skipped when `None`, so a Job without job outputs
serializes without it. See [JobOutput](#joboutput-control_flow) below and
[job-outputs.md](job-outputs.md).

### JobOutput (CONTROL_FLOW)

```rust
pub struct JobOutput {
    pub declaration: OutputVariable,      // name, type, unit, constraints
    pub object_type: Option<ObjectType>,  // PATH and LIST[PATH]: FILE or DIRECTORY
    pub description: Option<String>,
    pub value: FormatString,              // as written
    pub evaluated: Option<JobOutputValue>,
}

pub enum JobOutputValue { Value(ExprValue), Null }
```

`declaration` is an `OutputVariable` (see [CONTROL_FLOW fields](#control_flow-fields-rfc-0011-rfc-0012)),
so its constraint checks are the ones a Step's outputs use; its `collect` is always
`ONCE`. `object_type` carries a `PATH` or `LIST[PATH]` output's `objectType` for tools and
user interfaces; it is not checked. `evaluated` is `None` while the output is pending, `Value` with the value
converted to the declared type, or `Null` when the value evaluated to `null` (no value,
which is not an error). `create_job` fills it for the outputs whose inputs are concrete at
creation; a caller fills the rest from `evaluate_job_output`, for example with
`JobOutputValue::from`. Like `Job`, both types implement `Serialize` but not
`Deserialize`. `JobOutput`'s `Serialize` is written by hand to emit one plain struct with
the declaration's fields inline (`#[serde(flatten)]` would serialize as a map, which
`serde_wasm_bindgen` turns into a JS `Map` for openjd-for-js). A pending output with a
description serializes as
`{"name": "N", "type": "INT", "description": "...", "value": "{{Steps.P.Output.N}}"}`, with
`unit`, `constraints`, and `objectType` after `type` when declared. An evaluated one adds
`"evaluated": {"state": "VALUE", "value": {"Int": 8}}` (the `ExprValue` serde form that
`JobParameter.value` also uses), or `"evaluated": {"state": "NULL"}` when it evaluated to
`null`, so an absent `evaluated` is always a pending output. The `state` tag follows
`StepBinding`; a bare JSON `null` would read as `undefined` in openjd-for-js, the same as
an absent field.

### JobParameter

```rust
pub struct JobParameter {
    pub name: String,
    pub param_type: JobParameterType,
    pub value: ExprValue,
}
```

Stores the final typed value as an `ExprValue` (from `openjd-expr`), preserving the full
type information. PATH values are stored as `ExprValue::String` because the source path
format may differ from the host path format. During the TEMPLATE scope, `Param.X` is not
accessible for PATH types — only `RawParam.X` is available (as a string). Later, in
SESSION and TASK scope, the session applies path mapping rules and `Param.X` becomes
available as `ExprValue::Path`.

### Step

```rust
pub struct Step {
    pub name: String,                                    // Resolved
    pub description: Option<String>,
    pub script: StepScript,
    pub step_environments: Option<Vec<Environment>>,
    pub parameter_space: Option<StepParameterSpace>,
    pub host_requirements: Option<HostRequirements>,     // Combined (§3.3.3)
    pub dependencies: Option<Vec<StepDependency>>,
    pub resolved_symtab: SerializedSymbolTable,
    pub environment_parameters: Option<Vec<EnvironmentParameterValues>>, // ENV_PARAMS
    pub environment_statuses: Option<StepEnvironmentStatuses>,            // ENV_PARAMS
    pub discarded_host_requirements: Vec<DiscardedHostRequirement>,       // ENV_PARAMS
    pub output_variables: Option<Vec<OutputVariable>>,   // CONTROL_FLOW
    pub on_failure: StepFailurePolicy,                   // CONTROL_FLOW `onFailure`
    pub binding: StepBinding,                            // CONTROL_FLOW
    pub path_inputs: Vec<PathInput>,                     // CONTROL_FLOW
}
```

The four `CONTROL_FLOW` fields (RFC 0011, RFC 0012) are described in
[CONTROL_FLOW fields](#control_flow-fields-rfc-0011-rfc-0012) below.

`resolved_symtab` exists to transport symbol values across the network to the worker host
that runs the job. The worker evaluates the format strings that remain unresolved after job
creation, so `resolved_symtab` is filtered to contain exactly the symbols referenced by
those format strings. For a Step, these are: the step script's actions (command, args,
timeout, cancelation), embedded files, script-level let bindings, step-level let bindings,
and any step-scoped environments' variables, actions, embedded files, and script-level let
bindings (the same fields as an `Environment`'s, below). Most of these are
host-context (SESSION and TASK scope); timeout and notifyPeriodInSeconds are template scope
(validation rejects `Session.*`/`Task.*`/`Env.File.*`/`Env.Param.*` in them) but still resolve on the
worker, referencing only the job-creation-stage symbols carried in `resolved_symtab`.

Contents include `RawParam.*`, non-PATH `Param.*` values, `Job.Name`, `Job.EnvNames`
(ENV_PARAMS), `Step.Name`, and let bindings, and for a loop body Step instance (RFC 0013) the
`Loop.*` values it reads, with a path-typed loop variable stored only as `RawLoop.<V>` and
a `PATH` loop parameter only as `RawLoop.Param.<N>`. PATH-typed `Param.*` entries and any `apply_path_mapping` results are excluded
because path mapping rules aren't available until session time. The session layers these
plus `Session.*` and `Task.*` values on top at runtime, and builds no other job-scope symbol, so
the symbol table is required: job creation writes it for every Step, and a `Step` whose
`resolvedSymTab` is missing, `null` or not a JSON array does not deserialize (`job::Job` itself is
serialize-only).

The type is `SerializedSymbolTable` (not `SymbolTable`) — a wire-format type serialized as
`[{"name": str, "value": ..., "type": str}]` for cross-host transfer in a Python-compatible
format.

### Environment parameter values (ENV_PARAMS)

```rust
pub enum Document {                       // serde: {"kind": "JobTemplate"} or
    JobTemplate,                          //   {"kind": "EnvironmentTemplate", "index": 0, "label": ...}
    EnvironmentTemplate { index: usize, label: Option<String> },
}

pub struct EnvironmentParameterValues {
    pub document: Document,
    pub environment: String,
    pub values: SerializedSymbolTable,
}

pub struct EnvironmentRef {
    pub document: Document,
    pub environment: String,
}
```

Environment names are unique only within a document (Template Schemas §3.2.1 items 3 and 4), so
each of these keys an Environment by `(document, environment)`. `EnvironmentTemplate` names an
Environment Template attached to the submission (`create_job`'s `attached`), `index` its 0-based
attachment index and `label` the label the caller gave it; `JobTemplate` names the Job Template,
and is all `create_job` writes with nothing attached. `Display` names the document as error paths
do: `JobTemplate`, the label, or `EnvironmentTemplate[i]`.

`Step::environment_parameters` holds the Step's effective values (§3.2.2): one
`EnvironmentParameterValues` for each Environment of the Job its Sessions enter that declares
`envParameterDefinitions`, in the order a Session enters them. `values` has one entry per
parameter, keyed by the bare parameter name, with the parameter's own expression type in `type`
(`path` for PATH, `list[path]` for LIST[PATH], `int`, ...), so `environment_symbol_table` knows
which values a Session must path-map. A PATH value is the unmapped string, of any form, as resolved (§4.5 item 3); a
RANGE_EXPR value is its canonical form; a FLOAT keeps the text it was written with. A Session
binds each value as `Env.Param.<name>` (path-mapped) and `Env.RawParam.<name>` (unmapped).
The values reach a Session in the symbol table it enters the Environment with:
`EnvironmentParameterValues::environment_symbol_table(base)` writes them onto `base`, normally the
Environment's own `resolved_symtab`, by the rule the symbol table follows for Job Parameters:
`Env.RawParam.<name>` for every value, and `Env.Param.<name>` for every value that is not a PATH
or LIST[PATH]. A PATH value is a `string` and a LIST[PATH] value a `list[string]` under
`Env.RawParam` only, so every entry is a correct symbol as it stands, and the Session adds the
path-mapped `Env.Param.<name>` (see
[session.md](../sessions/session.md#enter-with-environment-parameter-values-env_params)).
`job::is_environment_parameter_symbol` names the two prefixes. Job creation does not store these
symbol tables: a Step's values and an Environment's own symbol table are both on the Job, and the caller
combines them for the Environment it enters.

The Environments of the Job a Step's Sessions enter (the attached ones, then the `jobEnvironments`
entries; the methods below name them Job Environments) are those that apply to the Step by their
`activation` and the Step's entries (§4 item 4, §3.2 item 3.2); job creation lists them in
`Job::job_environments` order. The
Step's [`environment_statuses`](#environment-statuses-env_params) are the only record of them, and
three methods read them. `Job::entered_job_environments(&self, step)` lists them as
`EnvironmentRef`s: every Environment of the Job, in order, each named by its entry of
`job_environment_documents` (`JobTemplate` when that is `None`), when the statuses are `None`, else the
statuses' `Entered` rows whose scope is not `Step`, in the statuses' order (the Job's order for
a Job from `create_job`), read as written: a decoded Step's rows are not checked against
`job_environments`. It is on `Job` because only the Job knows its Environments.
`Step::enters_job_environment(document, name)` answers whether the Step enters one Environment:
when the statuses have an `Entered` row for it whose scope is not `Step`, or, when they are
`None`, for any name, since a Step alone does not know the Job's Environments.
`Step::environment_parameters_for(document, name)` gives the Step's values for one.
`Step::enters_same_job_environments` compares two Steps' entered rows, in order; a Step with
statuses and one without compare unequal, since a Step alone cannot tell whether its rows are
every Environment of the Job. The Step's own `step_environments` are entered after the
Environments of the Job and are not listed. `activation` is not copied to `job::Environment`.

`environment_parameters` is `#[serde(default, skip_serializing_if = "Option::is_none")]`, so a
Job whose Steps have no Environment parameter values serializes without the key. It takes part
in the derived `PartialEq` and `Hash` of `Step`.

**Equality.** A Session may run Tasks of two Steps without exiting and entering Environments of
the Job between them only when they enter the same Environments of the Job
(`Step::enters_same_job_environments`) and their effective values are equal (§3.2.2; How Jobs Are
Run, Environment Parameters). `Step::environment_parameters_equal` implements the §3.2.2
equality: both Steps have values for the same `(document, environment)` keys, and for each key the
same parameter names, each with the same type and transport form. The transport form is the
§3.2.2 string form, as job creation writes it, except that a RANGE_EXPR compares by the integers
it denotes even in a deserialized Job that holds another spelling. A list that names one key twice
is not one job creation produces, and compares unequal to every list, itself included. So for a
Job from `create_job` it agrees with `==` on `environment_parameters` except for the order of the
list. `EnvironmentParameterValues::values_equal` applies the rule to one Environment's values. A
deserialized Job whose INT or BOOL values are spelled other than as job creation writes them
(`"007"`, `"yes"`) compares them by that text, which can cost an exit and enter that was not
needed, but never shares an Environment between values a Session can tell apart.

### Environment statuses (ENV_PARAMS)

```rust
pub struct StepEnvironmentStatuses {      // serde: {"environments": [...],
    pub environments: Vec<StepEnvironmentStatus>,           //   "optionalEntriesNotFound": [...]}
    pub optional_entries_not_found: Vec<OptionalEntryNotFound>, // skipped when empty
}

pub struct StepEnvironmentStatus {        // serde: {"document": {"kind": "JobTemplate"},
    pub document: Document,               //   "environment": "A", "scope": "JOB", "status": "ENTERED"}
    pub environment: String,
    pub scope: EnvironmentScope,
    pub status: EnvironmentStatus,
    pub exclusive_group: Option<String>,  // "exclusiveGroup"; skipped when None
    pub superseded_by: Option<SupersedingEnvironment>, // "supersededBy"; skipped when None
}

pub struct SupersedingEnvironment {       // serde: {"document": {"kind": "JobTemplate"},
    pub document: Document,               //   "environment": "A", "scope": "JOB"}
    pub environment: String,
    pub scope: EnvironmentScope,
}

#[non_exhaustive] pub enum EnvironmentScope { Attached, Job, Step } // serde: "ATTACHED", "JOB", "STEP"
#[non_exhaustive] pub enum EnvironmentStatus {                     // serde: "ENTERED", "DECLINED",
    Entered, Declined, Disabled, Superseded,                       //   "DISABLED", "SUPERSEDED",
    NotKnown,                                                      //   "NOT_KNOWN"
    #[serde(other, skip_serializing)] Unrecognized,                // any other variant name; not written
}

pub struct OptionalEntryNotFound {        // serde: {"stepTemplateDependencyIndex": 1, "environment": "Gpu"}
    pub step_template_dependency_index: usize,
    pub environment: String,
}
```

`Step::environment_statuses` records what job creation decided about the Step's Environments
(Template Schemas §7.4.1 steps 3, 4 and 6), so a consumer of the Job, such as a scheduler that
reports each Step's Environments, has it after the call that created the Job. `environments`
lists every Environment the Step considered, in the Job's Environment order (the attached
Environments, scope `Attached`, then `jobEnvironments`, scope `Job`, then the Step's
`stepEnvironments`, scope `Step`), each with its `document` (`EnvironmentTemplate` exactly for an
`Attached` row), with `scope` saying which, and `status` whether its
Sessions enter it (`Entered`), a disabled `environment:` entry declines it (`Declined`, a
`BY_DEFAULT` Environment), its own `enableIf` is `false` for the Step (`Disabled`), or an earlier
member of its `exclusiveGroup` remains in the Step's set (`Superseded`). An
`ON_REQUEST` Environment the Step does not request is not listed. An Environment of the Job's row carries
its `exclusiveGroup` whatever its status (`exclusive_group`; `None` for one without, and for every
Step Environment, which cannot have one), and a `Superseded` row names the member of its group
the Step's Sessions enter (`superseded_by`), by the `document`, `environment` and `scope` of that
member's own row; `superseded_by` is `None` for every other status. Both are skipped in JSON when
`None`, so a row without a group has neither key. A group that has no effect (on an `ALWAYS`
Environment, or one from a document that does not list `ENV_PARAMS`, either of which template
validation rejects) is not written, and a `jobEnvironments` entry
named like an earlier one (also a template-validation error) records the first's group, whose
decision it takes. A Step Environment is `Entered` or `Disabled`, and only the `Entered` ones
are in the Step's `step_environments`. Job creation never writes `NotKnown`:
`known_environment_statuses` gives it, before the Job is created, for an Environment whose status
is decided only then (see [job-creation.md](job-creation.md#check_environment_templates)).
`optional_entries_not_found` lists the Step's enabled `required: false` entries that named no
Environment. `step_template_dependency_index` is the entry's 0-based index in the Step
template's `dependencies` (the path `steps[i] -> dependencies[j]`); `job::Step::dependencies`
keeps only the `step:` entries, so it is not an index into that list.
[job-creation.md](job-creation.md#the-result) gives how each status is decided.

Job creation writes `Some` exactly when the Job Template or an attached Environment Template
lists `ENV_PARAMS`, even for a Step that considered no Environment (an empty `environments`).
With `CONTROL_FLOW`, which requires `ENV_PARAMS`, a Step's statuses and discarded requirements
come from its Environment selection when it is applied, so `environment_statuses` is `None`
until then, and for good for a skipped Step.
`None` means no document of the Job lists `ENV_PARAMS`: every Environment behaves as `ALWAYS` (§4
item 4), so the Step's Sessions enter every Environment of the Job and every Step Environment. The field is
`#[serde(default, skip_serializing_if = "Option::is_none")]`, so such a Job serializes as it
did before the field existed, and a Step's JSON round-trips `Some` of an empty list. It takes
part in the derived `PartialEq` and `Hash` of `Step`. The serialized names of the variants and
fields are a stored contract: a scheduler may persist them. `StepEnvironmentStatus` names the
Environment `environment`, as `EnvironmentRef` and `EnvironmentParameterValues` do, so a
Step's statuses and its values key it the same way. Both enums are `#[non_exhaustive]`, since
a later version may add a variant. `Entered` is the only status whose
Environment a Session enters: for a row of a scope other than `Step`, every other status,
including one a later version adds, means it is not entered. So a reader decodes a status it does
not know as `EnvironmentStatus::Unrecognized` and treats it as not entered, and a reader built
before a status was added still enters the right Environments of the Job: one built before `Superseded`
reads a superseded row as `Unrecognized`, so as not entered, and ignores its `exclusiveGroup` and
`supersededBy` keys, as `StepEnvironmentStatus` does not deny unknown fields. The Step Environments a
Session enters are the Step's `step_environments`; its `Step`-scope rows only record them, and
for a Job from `create_job` the `Entered` ones are exactly those, and a `Disabled` one is not in
`step_environments`. Job creation never writes
`Unrecognized`, and serializing it is an error, so a reader cannot write back a status it lost.
An unknown `scope` or `document` kind names an Environment the reader cannot identify, so it
rejects the whole Step: neither has a fallback, so a reader built before `Attached` rejects a Step
with an attached row rather than read it as a `jobEnvironments` entry's.
Job creation reports no warnings: `optional_entries_not_found` is where a consumer learns of an
optional entry that had no effect (§3.2.1 item 2). Before the Job is created,
`check_environment_templates` warns of each such entry it knows names nothing.

The Session runtime reads none of this: a caller that runs a Step enters the Environments of the Job
`Job::entered_job_environments` lists for it, in that order, then the Step's own Step
Environments.

### Discarded host requirements (ENV_PARAMS)

```rust
pub struct DiscardedHostRequirement {     // serde: {"environment": {"document": {...},
    pub environment: Option<EnvironmentRef>, //   "environment": "E"}, "kind": "AMOUNT",
    pub kind: HostRequirementKind,        //   "name": "amount.worker.gpu"}; "environment"
    pub name: String,                     //   skipped when None
}

pub enum HostRequirementKind { Amount, Attribute }  // serde: "AMOUNT", "ATTRIBUTE"
```

`Step::discarded_host_requirements` lists the host requirements that resolved to nothing for the
Step and were discarded (Template Schemas §3.3): an amount whose `min` and `max` both resolved to
`null`, and an attribute whose `anyOf` and `allOf`, each written as one expression, resolved to
`null`. Each names its kind, its resolved capability name, and the Environment of the Job whose
`hostRequirements` held it (`environment`, by `(document, environment)`), or `None` for the
Step's own. The Step's own come first, then each entered Environment of the Job's in the Job's
Environment order, each in written order with amounts first. A superseded Environment's
requirements are resolved for the Step only to report their errors, so their discards are not
listed. Only a document that lists `ENV_PARAMS` discards, so the list is empty for a Job none of
whose documents lists it. The field is `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, so a Step
with none serializes without the key, and a reader that does not know the key ignores it, as
`Step` does not deny unknown fields. It takes part in the derived `PartialEq` and `Hash` of
`Step`. A §3.3 requirement is an amount or an attribute, so `HostRequirementKind` has no other
variant to read.

### CONTROL_FLOW fields (RFC 0011, RFC 0012)

`job::Step` derives `PartialEq`, `Hash`, `Serialize`, and `Deserialize`. The
template's `JobParameterDefinition` implements none of the first three, so an output
declaration is carried on the job in its own form.

```rust
pub struct OutputVariable {
    pub name: String,
    pub param_type: JobParameterType,     // serialized as "type": the spec string, "LIST[INT]"
    pub collect: OutputCollectMode,
    pub unit: Option<String>,
    pub constraints: OutputConstraints,
}

pub struct OutputConstraints {
    pub allowed_values: Option<OutputAllowedValues>,
    pub min_value: Option<OutputBound>,
    pub max_value: Option<OutputBound>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub item: Option<Box<OutputConstraints>>,
}
pub enum OutputAllowedValues { Int(Vec<i64>), Float(Vec<Float64>), String(Vec<String>) }
pub enum OutputBound { Int(i64), Float(Float64) }

pub enum StepBinding {
    Bound,                                     // default
    PendingInputs(PendingBinding),
    Skipped,
}

pub struct PendingBinding {
    pub enablement: GroupState<()>,                       // Known(()) once enableIf is true or absent
    pub tasks: GroupState<Option<StepParameterSpace>>,    // Known(None): no parameterSpace, one Task
    pub host_requirements: GroupState<Option<HostRequirements>>,
    pub remaining: GroupState<()>,                        // Step Environments and script
    pub environment_selection: Option<EnvironmentSelection>, // until enableIf is decided
    pub environment_host_requirements: Vec<EnvironmentHostRequirements>, // for host selection
    pub wrap_layers: Vec<String>,                         // for the remaining group
    pub producers: Vec<String>,   // producers any group reads, sorted; skipped when empty
}

pub enum GroupState<T> {
    Waiting { on: Vec<String> },   // the group's own Steps.* inputs that are not concrete, sorted
    Known(T),
}

pub struct PathInput {
    pub symbol: String,
    pub ty: openjd_expr::ExprType,             // serialized as "type": "path", "list[path]", ...
}
```

Deserialization does not re-check what binding guarantees when it writes these values:
`GroupState::Waiting::on` is kept in the order given, and `PathInput.ty` may be any type
its spelling parses to.

`create_job` fills `output_variables` from the template's `outputVariables`
(`OutputVariableDefinition::to_job_output_variable`), and `on_failure` from its
`onFailure` (`FAIL` when absent). `on_failure` serializes as `"onFailure": "CONTINUE"` and
is left out when it is `FAIL`, so a Step whose `onFailure` is `FAIL` serializes with no
`onFailure` key. A scheduler reads
it to know whether a final failure of one of the Step's Tasks fails the Step (`FAIL`) or is
caught (`CONTINUE`): the Step then runs all of its Tasks, succeeds, and gives its consumers
`ProducerState::SucceededWithFailedTasks` when a Task failed (see
[job-creation.md](job-creation.md) § StepInputs). Under `CONTROL_FLOW` it binds each
Step as far as the values concrete at job creation allow, so `binding` is any of the three
states, and `advance_step_binding` moves a pending Step on (see
[job-creation.md](job-creation.md) § Step input binding). A `PendingInputs` Step keeps
`parameter_space` and `host_requirements` as `None` and `resolved_symtab` as the empty symbol
table: what is known of them waits in its `PendingBinding` and moves into the Step's fields
when it is bound. Its
script, Step Environments, dependencies, and outputs are filled in as for a bound Step. A
`Skipped` Step keeps the same three fields so for good, and has zero Tasks. `path_inputs` is
recorded by `attach_step_inputs` for `Steps.*` values, and, for a loop body Step instance,
by the model when the instance is bound, for its `RawLoop.*` values (its loop variables'
and its strand's `PATH` loop parameters).

`GroupState::Waiting::on` lists the group's own inputs (`Steps.<Step>.<Member>.<Name>`)
that are not concrete, not counting the enablement group's inputs, which every other group
also waits for: it is empty for a group that waits only for `enableIf`.

`CONTROL_FLOW` requires `ENV_PARAMS`, so each Step has an Environment selection
(`EnvironmentSelection`: the statuses of the Job's Environments it considered and its
optional entries that named nothing, as `StepEnvironmentStatuses`, its Environment parameter
values, the entered Environments' resolved host requirements as `EnvironmentHostRequirements`
and their discarded ones, their wrap-hook layers, and the `SelectionError`s found), worked out
at job creation. A Step pending its `enableIf` keeps it in
`PendingBinding::environment_selection`, and a loop keeps its body Steps' in
`Loop::body_environment_selections`. When the `enableIf` is `true` the selection is applied:
`environment_statuses`, `environment_parameters` and `discarded_host_requirements` are set on
the Step, and the host requirements and wrap layers move into `environment_host_requirements`
and `wrap_layers` until the host selection and remaining groups use them; host selection adds
the Step's own discarded requirements first, and the remaining group its Step Environments'
statuses (see
[job-creation.md](job-creation.md#environment-selection-control_flow)). A bound Step's
`environment_statuses`, `environment_parameters`, and combined `host_requirements` are as
without `CONTROL_FLOW`, so `Job::entered_job_environments` and `Step::enters_job_environment`
read its `Entered` Job Environments. Until its selection is applied, a pending Step's
`environment_statuses` and `environment_parameters` are `None`, and so are a skipped Step's
for good. `None` statuses are what a Job without `ENV_PARAMS` has, so those two read them as
every Job Environment, which for such a Step is not a decision: a caller enters a Step's
Environments only once it is bound.

**`OutputConstraints`** holds the constraint properties the definition *declared*, and
only those. A property that a job parameter of the same type implies when omitted (the
RFC's example is the 1024-character default `maxLength` of a `RANGE_EXPR` parameter) is
never added (RFC 0012 `<OutputVariableDefinition>` item 6). Floats are `Float64`, so the
struct is hashable. For a list type, `min_length`/`max_length` bound the number of
elements and `item` holds the element constraints; `LIST[LIST[INT]]` nests a second
`item`. For `STRING`, `PATH`, and `RANGE_EXPR`, the lengths count characters.

**Constraint checks.** `OutputVariable` has three checks, each returning
`Result<(), String>` with a message `Output variable '<name>': <problem>`:

| Method | Checks |
|--------|--------|
| `check_constraints(&ExprValue)` | One Task's whole value: its type, then for a scalar the value constraints, and for a list `minLength`, `maxLength`, and every element (`item[i]`, or `item[j][i]` inside `LIST[LIST[INT]]`) |
| `check_element(&ExprValue)` | One element reported under `collect: APPEND`, against the element type and `item`. An error for a scalar type |
| `check_length(len, at_exit)` | A list being collected under `APPEND`: `maxLength` always, `minLength` only when `at_exit` |

`check_element` and `check_length` exist because under `APPEND` the constraints split:
`item` applies to each element as it arrives, `maxLength` to the growing list, and
`minLength` only when the Action exits. The checks follow the job-parameter rules
(`allowedValues`, `minValue`/`maxValue`, character lengths) but report an output's name.
A string a message quotes is cut to 200 characters with its control characters escaped
(see [outputs.md](outputs.md) § Errors).
A `PATH` value may be an `ExprValue::Path` or an `ExprValue::String`, and a `LIST[PATH]`
value a `ListPath` or a `ListString`, because a `PATH` output is stored in the submission
path context and checked in that form. Conversely a `STRING` value may be a `Path` and a
`LIST[STRING]` value a `ListPath`, as for `STRING` and `LIST[STRING]` job parameter
values; the path's text is checked. A `RANGE_EXPR` value may be an
`ExprValue::RangeExpr`, whose length is that of its canonical spelling, or an
`ExprValue::String` holding a valid range expression, whose length is checked both as the
string is written and in its canonical form (as for a `RANGE_EXPR` job parameter value in
a document that lists `ENV_PARAMS`). The two can differ (`1,2,3` is the range `1-3`); the
output collector checks a reported value as written and in its canonical form, and stores
the `RangeExpr` ([outputs.md](outputs.md) § Constraints). An empty list built
without a type hint (`list[nulltype]`) satisfies every list type; a typed empty list must
have the declared type. `check_element` on a scalar type reports `INT is not a list type,
so it has no elements`, and so does `check_length` (a scalar's `minLength`/`maxLength`
count characters, not elements).

**Serde.** Every new field has `#[serde(default)]` and is skipped when it holds its
default (`None`, `Bound`, or empty), so a Step serialized without these fields
deserializes, and a Step without `CONTROL_FLOW` features serializes without them. `StepBinding` is internally tagged: `{"state": "BOUND"}`,
`{"state": "PENDING_INPUTS", "enablement": ..., "tasks": ..., "hostRequirements": ...,
"remaining": ...}`, `{"state": "SKIPPED"}`. A `GroupState` is externally tagged in
camelCase: `{"waiting": {"on": [...]}}` or `{"known": <value>}`, with `null` for `()` and
for a `None` result.

Names use the template's spellings where it has them: `OutputVariable.param_type` is
serialized as `"type"` with the spec string (`"FLOAT"`, `"LIST[STRING]"`; read
case-insensitively, and an unknown name is `unknown output variable type: 'X'`),
`collect` as `"ONCE"`/`"LAST"`/`"APPEND"`, and the constraint keys in camelCase.
`OutputAllowedValues` and `OutputBound` are externally tagged by the value kind in
lowercase, so an `allowedValues` list of strings that look like numbers cannot be read
back as numbers. `PathInput.ty` is serialized as `"type"` with the expression type's
spelling. For example, a Step with two outputs and a pending binding serializes these
fields as:

```json
"outputVariables": [
  {"name": "T", "type": "FLOAT", "unit": "s",
   "constraints": {"allowedValues": {"float": [0.0, 1.5]}, "minValue": {"float": 0.0}}},
  {"name": "K", "type": "LIST[STRING]", "collect": "APPEND",
   "constraints": {"maxLength": 9, "item": {"allowedValues": {"string": ["a"]}}}}
],
"binding": {"state": "PENDING_INPUTS", "enablement": {"known": null},
            "tasks": {"waiting": {"on": ["Steps.P.Output.N"]}},
            "hostRequirements": {"known": null}, "remaining": {"known": null},
            "producers": ["P"]}
```

and a bound Step whose script reads a path-typed output records it as:

```json
"pathInputs": [{"symbol": "Steps.P.RawOutput.Dirs", "type": "list[path]"}]
```

`OutputConstraints` is checked against the declared type only when `create_job` builds
it from the template; deserialization keeps a property of the wrong form (a `float`
bound on an `INT` output, say), which then has no effect on the checks.

`JobParameterType` derives `Deserialize` as well as `Serialize`; both use the variant
names (`"Int"`, `"ListString"`), as `job::JobParameter` already serializes them.

A Step Environment whose `enableIf` is `false` is left out of `job::Step::step_environments`,
as without `CONTROL_FLOW`; the remaining group of step input binding decides it, so a pending
Step whose remaining group is not known yet still lists every Step Environment. A Job
Environment's `enableIf` is decided per Step with the Step's Environment selection, into
`job::Step::environment_statuses`.

### StepScript, StepActions, Action

```rust
pub struct StepScript {
    pub let_bindings: Option<Vec<String>>,
    pub actions: StepActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

pub struct StepActions {
    pub on_run: Action,
}

pub struct Action {
    pub command: FormatString,                           // Task-scope, unresolved
    pub args: Option<Vec<FormatString>>,                 // Task-scope, unresolved
    pub timeout: Option<FormatString>,                   // Template-scope symbols only, unresolved
    pub cancelation: Option<CancelationMode>,
}
```

`command` and `args` remain as `FormatString` because they may reference `Task.Param.*`
variables that are only available at task execution time. `timeout` (and
`notifyPeriodInSeconds` inside `cancelation`) also travel unresolved and are resolved by
the session runtime, but validation restricts them to template-scope symbols (they are
plain `@fmtstring` in the spec — job-creation stage), so no `Session.*`, `Task.*`,
`Env.File.*`, or (ENV_PARAMS) `Env.Param.*` / `Env.RawParam.*` references can appear in them.

`timeout` and `notifyPeriodInSeconds` deserialize from a number, a boolean or a string,
like the template side; a number or boolean is kept as its `Display` text (`false` as
`"false"`), and the job types run no validation on it. Every other `FormatString` field on the job types (`command`,
`args`, environment `variables` values, embedded-file `data`) takes only a string
(see [parsing.md](parsing.md#pass-3-serde-deserialization)).

`let_bindings` deserializes from the `let` wire key, matching the template side and the
OpenJD wire format, and serializes back out as `let`. The legacy `letBindings` spelling
is accepted as an alias on input for backward compatibility. `EnvironmentScript` (below)
carries `let_bindings` with the same wire behavior. Both `StepScript` and
`EnvironmentScript` reject unknown fields on input, so a misspelled or unrecognized
script key fails loudly instead of being silently dropped.

### Environment, EnvironmentScript, EnvironmentActions

```rust
pub struct Environment {
    pub name: String,
    pub description: Option<String>,
    pub script: Option<EnvironmentScript>,
    pub variables: Option<HashMap<String, FormatString>>,  // Session-scope
    pub resolved_symtab: SerializedSymbolTable,
}

pub struct EnvironmentScript {
    pub let_bindings: Option<Vec<String>>,
    pub actions: EnvironmentActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

pub struct EnvironmentActions {
    pub on_enter: Option<Action>,
    pub on_exit: Option<Action>,
}
```

`resolved_symtab` on `Environment` serves the same purpose as on `Step`: transporting
symbol values to the worker host. It is filtered to contain only the symbols referenced
by this environment's worker-resolved format strings — its variables, script actions
(including their timeouts), embedded files, and script-level let bindings. The same `RawParam` fallback applies:
if a format string references `Param.X` for a PATH-typed parameter, `RawParam.X` is
included instead. Job creation writes it for every Environment: a Job Environment's from
the Job's scope, and a Step Environment's from its Step's scope, so a Step Environment's
holds the Step's `let` values and `Step.Name` it references. In a `CONTROL_FLOW` Job a Step
Environment's table is empty, and its symbols are in the Step's table (see
[job-creation.md](job-creation.md) § create_job). The step's `resolved_symtab`
also carries the symbols its step environments reference, collected from the same fields.
An `Environment` whose `resolvedSymTab` is missing, `null` or not a JSON array does not deserialize.

### EmbeddedFile, CancelationMode

```rust
pub struct EmbeddedFile {
    pub name: String,
    pub file_type: FileType,                             // Typed enum, not String
    pub filename: Option<String>,                        // Plain string (not @fmtstring)
    pub data: Option<FormatString>,                      // Session/task-scope
    pub runnable: Option<bool>,
    pub end_of_line: Option<EndOfLine>,                  // Typed enum, not String
}
```

`file_type` is `FileType` (an enum) and `end_of_line` is `Option<EndOfLine>` (an enum),
not raw strings.

```rust
pub enum CancelationMode {
    Terminate,
    NotifyThenTerminate {
        notify_period_in_seconds: Option<FormatString>,
    },
    DeferredMode {
        mode: FormatString,
        notify_period_in_seconds: Option<FormatString>,
    },
}
```

`CancelationMode` is an enum (same pattern as the template side — see
[template-types.md](template-types.md#cancelationmode) for the `DeferredMode`
rationale) with hand-written serde impls. The wire shape is
`{"mode": <string>, ...}`; a derived `#[serde(tag = "mode")]` representation
cannot express `DeferredMode`, whose tag position holds the raw format string
itself. Serialization omits `notifyPeriodInSeconds` when unset; deserialization
accepts an explicit `null` as unset for backward compatibility with documents
written by the previous derived impl (which always wrote
`"notifyPeriodInSeconds": null`).

### StepParameterSpace

```rust
pub struct StepParameterSpace {
    pub task_parameter_definitions: IndexMap<String, TaskParameter>,  // Insertion-ordered
    pub combination: Option<String>,
}
```

`task_parameter_definitions` uses `IndexMap` (not `HashMap`) to preserve definition order,
which matters for the default product combination.

### TaskParameter

Fully resolved task parameter with concrete range values:

```rust
pub enum TaskParameter {
    Int { range: TaskParamRange<i64> },
    Float { range: Vec<Float64> },
    String { range: Vec<String> },
    Path { range: Vec<String> },
    ChunkInt { range: TaskParamRange<i64>, chunks: ResolvedChunks },
}
```

A chunked parameter has one representation, `ChunkInt`; `Int` carries no chunk
configuration, so the iterator's chunk metadata sees every chunked parameter.

Released versions had `chunks: Option<ResolvedChunks>` on `Int`, never set, and wrote
`"chunks": null` on every `int` parameter. `TaskParameter`'s serde impls keep that wire
form, through a private `wire` module whose types have that shape. `Serialize` writes
`int` with `"chunks": null` and makes the same serializer calls as a released version's
derived impl (type name `TaskParameter`, the same variant indices and names, two fields for
`int`), so any format reads the result as it read a released version's. Deserialization
(`#[serde(from = "wire::TaskParameter")]`) accepts `"chunks": null` or no `chunks` on `int`.
Any other `chunks` value fails where it is read, with
``an `int` task parameter cannot have `chunks`; a chunked parameter is `chunkInt` (CHUNK[INT])`` and the position the format gives; the format never has to describe the value. Rejecting it, rather than dropping it,
keeps a chunk configuration from being lost silently; accepting `null`, rather than adding
`deny_unknown_fields`, keeps documents written by released versions readable. Other
unknown keys are ignored, as before. The wire type is named `TaskParameter` so that serde's
messages ("expected struct variant TaskParameter::Float") read as before.

`Int` and `ChunkInt` ranges may be either a materialized list or a `RangeExpr` (from
`openjd-expr`) for compact representation of large integer sequences. A `RangeExpr`
compares and hashes by its values, so two range-expression ranges written differently
(`"1,3,5,7,9"` and `"1-9:2"`) but holding the same values are equal, and so are the
`TaskParameter`s holding them. `Float`, `String`, and `Path` ranges are always
materialized lists because they don't have a compact representation.

### Float range elements

A `<FloatRangeList>` element is an `openjd_expr::value::Float64`, not a bare `f64`. Template
Schemas §7.5 keeps the decimal places a `<floatstring>` was written with, and `2.50_f64`
cannot carry them; `Float64` already pairs a value with an optional preserved spelling for
exactly this purpose, so the range reuses it rather than defining a parallel type.

`resolve_float_range` builds each element. A `<float>` literal, an integer member of a
whole-field range expression's list, and a list-element or range-expression value with no
spelling of its own go through `Float64::new`, which renders via `format_float`. A
`<floatstring>`, a list-element value that is an integer or a float carrying a spelling other
than its `format_float` rendering, and a range-expression float member carrying such a
spelling, go through
`Float64::with_str` after trimming, stripping redundant leading zeros (§7.5 rule 1) and
checking the text against `max_task_param_string_len`. Over that cap the element keeps only
its value, which is how it rendered before the text was carried at all. See
[job-creation.md](job-creation.md) for how list elements resolve.

`TaskParameter`'s `Hash` hashes each element's rendering as well as its value, because
`Float64::hash` takes only the value while its `PartialEq` compares both: two ranges holding
the same number but spelling it differently produce different command lines and are not the
same job.

### TaskParamRange, ResolvedChunks

```rust
pub enum TaskParamRange<T> {
    List(Vec<T>),
    RangeExpr(RangeExpr),
}

pub struct ResolvedChunks {
    // u64 rather than usize, so a value above 2^32 is kept on 32-bit
    // targets (wasm32); see parameter-space.md, "Counts Are 64-bit".
    pub default_task_count: u64,
    pub target_runtime_seconds: Option<u64>,
    pub range_constraint: RangeConstraint,
}
```

### Host Requirements (Resolved)

```rust
pub struct HostRequirements {
    pub amounts: Option<Vec<AmountRequirement>>,
    pub attributes: Option<Vec<AttributeRequirement>>,
}

pub struct AmountRequirement {
    pub name: String,
    pub min: Option<f64>,                                // Resolved from FormatString
    pub max: Option<f64>,                                // Resolved from FormatString
}

pub struct AttributeRequirement {
    pub name: String,
    pub any_of: Option<Vec<String>>,                     // Resolved from FormatString
    pub all_of: Option<Vec<String>>,                     // Resolved from FormatString
}
```

A Step's `host_requirements` are its own, resolved, unless an Environment of the Job its Sessions
enter has requirements (`ENV_PARAMS`): then they are its combined host requirements (Template Schemas
§3.3.3), its own and each such Environment's, resolved with the Step's effective values and
normalized per capability, names compared ignoring case (see
[job-creation.md](job-creation.md#step-8-combined-host-requirements)). Within one source names
are unique. In a combined set an amount names a capability once, and so does
`attr.worker.os.family` or `attr.worker.cpu.arch`; any other attribute may appear more than once,
when more than one source names it: an `allOf` entry when any source requires a value outright,
then any number of `anyOf` entries of two or more values each. A host must satisfy every entry.
The Environments' own requirements are not stored. A Step whose requirements were all discarded
(each from a document that lists `ENV_PARAMS`) has `None`.

### Loop (CONTROL_FLOW, RFC 0013)

```rust
pub struct Loop {
    pub name: String,
    pub description: Option<String>,
    pub entry_index: usize,                    // its index in the template's `steps`
    pub dependencies: Option<Vec<StepDependency>>,
    pub condition: LoopCondition,              // While or Until
    pub has_parameter_space: bool,             // one strand per combination; not serialized when false
    pub variables: Vec<OutputVariable>,        // name, type, constraints
    pub output_variables: Vec<OutputVariable>, // name, type, collect, unit, constraints
    pub body: Vec<String>,                     // body Step names, in body order
    pub binding: LoopBinding,
    pub body_environment_selections: Vec<EnvironmentSelection>, // per body Step; empty when none applies
}

pub enum LoopBinding {
    Bound(BoundLoop),
    PendingInputs(PendingLoopBinding), // { enablement, bound, strand_enumeration, start, producers }
    Skipped,
}

pub struct BoundLoop {                      // read through accessors; only loop binding builds one
    max_iterations: u32,
    parameter_space: Option<StepParameterSpace>, // the strands; None without a parameterSpace
    strands: Vec<LoopStart>,                     // one per strand, by position
    strand_index: StrandIndex,                   // the space's iterator, built with the loop
}

pub struct LoopStart {
    pub initial: IndexMap<String, ExprValue>, // each `initial`, converted
    pub first_while: Option<bool>,            // None for an `until` loop
}
```

`LoopBinding` mirrors [`StepBinding`](#control_flow-fields-rfc-0011-rfc-0012), with the
groups of RFC 0013 §Loop binding: enablement (`enableIf`), bound (`maxIterations`), strand
enumeration (the `parameterSpace`; `PendingLoopBinding::strand_enumeration` is
`Known(None)` for a loop without one), and start (each `initial`, then the first `while`, for
each strand: `PendingLoopBinding::start` is a `GroupState<Vec<LoopStart>>`). A loop without a
`parameterSpace` has one strand. A strand whose `first_while` is `Some(false)` has zero
iterations (`LoopStart::has_iterations`). `BoundLoop`'s fields are private and read with
`max_iterations()`, `parameter_space()` and `strands()`, so its iterator over the space,
built once when the loop is bound and shared by its clones, always matches the space; the
iterator is not serialized and takes no part in equality or hashing. `BoundLoop::strand_count()` and
`strand_parameters(s)` give the strands and one's loop parameter values (a random access
into that iterator), and `job::strand_label` a strand's label for display, each value
cut at 64 characters and the label at 256 (`STRAND_LABEL_VALUE_CHARS`,
`STRAND_LABEL_CHARS`), so that a label's copies in instance names, messages and the
CLI's result are bounded; two strands may share a label, and a strand is identified by
its position. And
`Loop::strands_known()` the strand enumeration result once known, bound or pending. The body Step templates
and the loop's format strings stay in the `JobTemplate`, which the loop functions take.
Each loop output's declaration is an `OutputVariable` whose `collect` is `LAST` or
`APPEND`; a loop variable's has the default `collect`, which means nothing for it.

Each loop output's consumer type is `Loop::output_expr_type`: the declared type, or for a
loop with a `parameterSpace` a list over the strands of it.

`Loop`, `LoopBinding`, `BoundLoop`, `LoopStart`, and `PendingLoopBinding` implement `Debug`,
`Clone`, `PartialEq`, `Hash`, and `Serialize` (`LoopStart`'s `Hash` is written by hand, over
its `initial` entries sorted by name), but not `Deserialize`, because the bound
values are `ExprValue`s (as for `JobOutput`). `LoopBinding` is internally tagged on
`state`, as `StepBinding` is:

```json
{"name": "L", "entryIndex": 0, "condition": "UNTIL",
 "variables": [{"name": "N", "type": "INT"}], "body": ["W"],
 "binding": {"state": "BOUND", "maxIterations": 4,
             "strands": [{"initial": {"N": {"Int": 2}}}]}}
```

A loop with a `parameterSpace` also has `"hasParameterSpace": true`, and its bound binding
its `"parameterSpace"`, serialized as a Step's is. Loop values take the `ExprValue` serde
form that `JobParameter.value` uses. The working values a caller keeps while a loop runs
(`LoopProgress`, `LoopIteration`, `BoundaryOutcome`, `LoopResult`, `LoopStrandResults`,
`LoopError`) are not parts of a Job.

### StepDependency

```rust
pub struct StepDependency {
    pub depends_on: String,
}
```

## Template → Job Type Mapping

| Template Type | Job Type | Key Differences |
|--------------|----------|----------------|
| `template::JobTemplate` | `job::Job` | `name` is `String` not `FormatString`; parameters carry resolved values; `parameters` is `IndexMap`; `jobOutputDefinitions` become `outputs` |
| `template::StepLoop` | `job::Loop` | Its groups decided into `binding`; variable and output declarations as `OutputVariable`s; body Steps named, not instantiated; the body Steps' Environment selections in `body_environment_selections` when any has something to apply |
| `template::StepTemplate` | `job::Step` | `name` resolved; `host_requirements` values resolved; carries `resolved_symtab: SerializedSymbolTable`; `environment:` dependency entries become `environment_parameters` / `environment_statuses`; `outputVariables` become `Vec<job::OutputVariable>`; `enableIf` is decided into `binding` (`Skipped` when `false`) |
| `template::OutputVariableDefinition` | `job::OutputVariable` | Declared constraints as `OutputConstraints`; no `description` or `objectType` |
| `template::JobOutputDefinition` | `job::JobOutput` | Declaration as an `OutputVariable` (`collect` always `ONCE`); keeps `objectType` and `description`; `value` stays a `FormatString`; `evaluated` filled at creation or by the caller |
| `template::StepScript` | `job::StepScript` | Structurally identical; action fields remain `FormatString` |
| `template::Environment` | `job::Environment` | `variables` values remain `FormatString` (session-scope); adds `resolved_symtab` |
| `template::HostRequirements` | `job::HostRequirements` | `min`/`max` are `f64`; `any_of`/`all_of` are `Vec<String>` |
| `template::EmbeddedFile` | `job::EmbeddedFile` | `file_type` is `FileType` enum; `end_of_line` is `Option<EndOfLine>` enum |
| `template::CancelationMode` | `job::CancelationMode` | Both are enums with `Terminate` and `NotifyThenTerminate` variants |
| `template::StepParameterSpaceDefinition` | `job::StepParameterSpace` | Ranges resolved to concrete values; definitions keyed by name in `IndexMap` |
| `template::TaskParameterDefinition` | `job::TaskParameter` | Enum with resolved ranges and optional chunks |
