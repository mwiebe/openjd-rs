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
| SERVICE EXECUTION (RFC 0009) | When a Service is started on its host | Service `variables`, Service script actions and embedded files, `<ServiceScript>.let` |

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
    pub extensions: Option<Vec<ModelExtension>>,
    pub parameters: IndexMap<String, JobParameter>,      // Insertion-ordered
    pub steps: Vec<Step>,
    pub job_environments: Option<Vec<Environment>>,
    pub job_environment_documents: Option<Vec<Document>>, // Some when attached; skipped when None
    pub services: Option<Vec<Service>>,                  // SERVICE (RFC 0009); omitted from JSON when None
    pub external_services: Option<Vec<ServiceRequirement>>,  // SERVICE (RFC 0009); omitted from JSON when None
    pub requirement_bindings: Vec<RequirementBinding>,   // SERVICE (RFC 0009); "requirementBindings", omitted when empty
}

impl Job {
    pub fn has_extension(&self, extension: ModelExtension) -> bool;  // `extensions` contains it
    pub fn service_active(&self) -> bool;                            // has_extension(ModelExtension::Service)
}
```

`job_environments` are the Environments of the Job in its Environment order (Template Schemas
§1.1 item 7): those of the Environment Templates attached to the submission, in the scheduler's
order, then the Job Template's `jobEnvironments`. `job_environment_documents` names the document
that declares each, index for index: `EnvironmentTemplate { index, label }` for an attached one
(see [Document](#environment-parameter-values-env_params)) and `JobTemplate` for the Job
Template's own. `create_job` writes `Some` exactly when an attached Environment Template defines
an Environment, and `None` otherwise (with none attached, or, with `SERVICE`, when every
attachment defines only `services`), which is not serialized, so such a Job serializes without the key. It takes part in `PartialEq` and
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

`services` is the instantiated `services` list in declaration order, each entry carrying
its computed scope (see [Service](#service-rfc-0009-service-extension)); the attached
external Services precede the Job Template's own.
`external_services` is the instantiated `externalServices` list. Both serialize only when
present, so a job without Services has the same wire shape as a Job of a template without `SERVICE`.
`requirement_bindings` is, in requirement order, the attached Service each `externalServices`
entry was matched to (`RequirementBinding { requirement, document, service }`, §1.2.2 item 2);
`create_job` matches none, so it is empty there, and it is left out of the JSON when empty.

`service_active` is true for a Job created from a template declaring `SERVICE` — the only Job
whose `dependencies` entries may use the `service` key and which may have `services` or
`external_services`.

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
}
```

A Step carries no separate Service list. The Services it depends on are the `service: <name>`
entries of its `dependencies` (see [StepDependency](#stepdependency)); the Services whose scope
includes it are those of `Job::services` whose `scope` contains its name — the ones it lists,
those a Service it lists depends on, transitively, and those listed by a Job Environment its
Sessions enter.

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
(ENV_PARAMS), `Step.Name`, and let bindings. PATH-typed `Param.*` entries and any `apply_path_mapping` results are excluded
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
keeps only the `step:` entries, so it is not an index into that list. In a Service's statuses
(`SERVICE`) it is, despite the name, the entry's index in that Service template's `dependencies`
(the path `services[k] -> dependencies[j]`).
[job-creation.md](job-creation.md#the-result) gives how each status is decided. With `SERVICE`, each
[`Service`](#service-rfc-0009-service-extension) carries the same `environment_statuses` and
`discarded_host_requirements` for its own Sessions, by the same rules, and
`Job::service_entered_job_environments` and `Service::enters_job_environment` read them as their
Step forms do; `SERVICE` requires `ENV_PARAMS`, so a Service of a Job from `create_job` always has
`Some` statuses.

Job creation writes `Some` exactly when the Job Template or an attached Environment Template
lists `ENV_PARAMS`, even for a Step that considered no Environment (an empty `environments`).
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
    pub dependencies: Option<Vec<StepDependency>>,         // SERVICE (RFC 0009); the Services it lists, as written
    pub script: Option<EnvironmentScript>,
    pub variables: Option<HashMap<String, FormatString>>,  // Session-scope
    pub ports: Option<Vec<EnvironmentDaemonPort>>,          // ENV_DAEMON (RFC 0014), as written
    pub health_check: Option<template::ServiceHealthCheck>, // ENV_DAEMON, as written; numbers unresolved
    pub restart_policy: Option<EnvironmentDaemonRestartPolicy>, // ENV_DAEMON, as written
    pub resolved_symtab: SerializedSymbolTable,
}

impl Environment {
    pub fn depends_on_services(&self) -> impl Iterator<Item = &str>; // the `service` entries' names, list order
    pub fn depends_on_service(&self, name: &str) -> bool;
    /// The script defines `onDaemonRun` (RFC 0014).
    pub fn defines_daemon(&self) -> bool;
    /// The daemon's numeric format strings: each given `healthCheck` field
    /// with its schema name, then `("maxRestarts", ..)`.
    pub fn daemon_numeric_fields(&self) -> impl Iterator<Item = (&'static str, &FormatString)> + '_;
}

pub struct EnvironmentScript {
    pub let_bindings: Option<Vec<String>>,
    pub actions: EnvironmentActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

pub struct EnvironmentActions {
    pub on_enter: Option<Action>,
    pub on_wrap_env_enter: Option<Action>,                 // WRAP_ACTIONS (RFC 0008)
    pub on_wrap_task_run: Option<Action>,
    pub on_wrap_env_exit: Option<Action>,
    pub on_wrap_service_enter: Option<Action>,             // WRAP_ACTIONS + SERVICE (RFC 0009)
    pub on_wrap_service_run: Option<Action>,
    pub on_wrap_service_health_check: Option<Action>,
    pub on_wrap_service_exit: Option<Action>,
    pub on_exit: Option<Action>,
    pub on_daemon_run: Option<Action>,                     // ENV_DAEMON (RFC 0014)
    pub on_daemon_health_check: Option<Action>,
    pub on_wrap_daemon_run: Option<Action>,                // WRAP_ACTIONS + ENV_DAEMON (RFC 0014)
    pub on_wrap_daemon_health_check: Option<Action>,
}

impl EnvironmentActions {
    // Generated by `impl_environment_actions_helpers!`, with the same thirteen slots and nine
    // wrap hooks as the template side:
    pub fn named_slots(&self) -> [(&'static str, &Option<Action>); 13];
    pub fn iter_named(&self) -> impl Iterator<Item = (&'static str, &Action)>;
    pub fn iter_actions(&self) -> impl Iterator<Item = &Action>;
    pub fn wrap_hooks(&self) -> [(&'static str, &Option<Action>, WrapHookScope); 9];
    pub fn has_any_action(&self) -> bool;
    pub fn has_any_wrap_hook(&self) -> bool;
    pub fn service_wrap_hooks(&self) -> [(&'static str, &Option<Action>); 4];
    pub fn has_any_service_wrap_hook(&self) -> bool;
}
```

A `job::Environment` records nothing about which Sessions enter it: there is no `runScope`
(RFC 0009 removed it). Each Step records the Job Environments its Sessions enter in its
`environment_statuses`, and each Service in its own (see
[Service](#service-rfc-0009-service-extension)), so a runtime reads entrance off the entity, through
`Job::entered_job_environments` or `Job::service_entered_job_environments`, not off the
Environment. `dependencies` (Template Schemas §4 item 8) is carried as written,
like a Step's or a Service's: it is present only on a `jobEnvironments` entry or an attached
Environment Template's `environment` (a Step Environment never has one), every entry is
`service: <name>` naming a Service of the Environment's own document or, in the Job Template, a
required one, and `depends_on_services` is the list a runtime seeds the Environment's
`Service.<name>.<port>.*` symbols from — exactly the Services its format strings may reference.
No Service of a created Job enters an Environment that lists it: a Service whose Sessions would
enter one, by its `activation` or through its own `environment:` entry, is a cycle, which
template validation or job creation rejects.
The wrap hooks and `dependencies` use
`#[serde(default, skip_serializing_if = "Option::is_none")]`, so a job without them has the
pre-RFC wire shape and older documents deserialize.

`resolved_symtab` on `Environment` serves the same purpose as on `Step`: transporting
symbol values to the worker host. It is filtered to contain only the symbols referenced
by this environment's worker-resolved format strings — its variables, script actions
(including their timeouts), embedded files, and script-level let bindings. The same `RawParam` fallback applies:
if a format string references `Param.X` for a PATH-typed parameter, `RawParam.X` is
included instead. Job creation writes it for every Environment: a Job Environment's from
the Job's scope, and a Step Environment's from its Step's scope, so a Step Environment's
holds the Step's `let` values and `Step.Name` it references. The step's `resolved_symtab`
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
`attr.worker.os.family`, `attr.worker.cpu.arch` or `attr.worker.preemptible`; any other attribute may appear more than once,
when more than one source names it: an `allOf` entry when any source requires a value outright,
then any number of `anyOf` entries of two or more values each. A host must satisfy every entry.
The Environments' own requirements are not stored. A Step whose requirements were all discarded
(each from a document that lists `ENV_PARAMS`) has `None`.

### StepDependency

```rust
pub struct StepDependency {                                // Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize
    pub depends_on: Option<String>,                        // `dependsOn`: the Step named; omitted from JSON when None
    pub service: Option<String>,                           // `service`: the Service named (SERVICE); omitted when None
}

impl StepDependency {
    pub fn on_step(name: impl Into<String>) -> Self;
    pub fn on_service(name: impl Into<String>) -> Self;
    pub fn target(&self) -> Option<DependencyTarget<'_>>;  // None for both keys or neither (validation rejects)
    pub fn step(&self) -> Option<&str>;
    pub fn service(&self) -> Option<&str>;
}
impl From<&template::StepDependency> for StepDependency;

pub use template::DependencyTarget;                        // re-exported; see template-types.md
```

One entry of a Step's, a Service's, or a Job Environment's `dependencies` (Template Schemas
§3.2, §4 item 8, §9 item 4): `dependsOn: <StepName>`, satisfied when that Step has completed, or
`service: <ServiceName>` (SERVICE extension), satisfied when that Service is READY. Template
validation has rejected an entry giving both keys or neither, so exactly one is `Some` in a Job.
The entry is kept as written, so a created Job serializes its `dependencies` exactly as the
template did. `StepDependencyGraph::new` builds its Step-to-Step graph from the `dependsOn`
entries only: `service` entries are skipped, since the Services a Step waits for gate its Tasks
on READY rather than ordering it among Steps.

### Service (RFC 0009, `SERVICE` extension)

```rust
pub struct Service {
    pub name: String,
    pub description: Option<String>,
    pub document: Document,                                // §1.2.2 item 3; omitted from JSON when JobTemplate
    pub placement: ServicePlacement,                       // COLOCATED_SERVICE §9.10; omitted from JSON when AnyHost
    pub scope: ServiceScope,                               // §9.1, computed; {"kind":"allSteps"} | {"kind":"steps","steps":[..]}
    pub dependencies: Option<Vec<StepDependency>>,         // §9 item 4: dependsOn Steps and service Services; omitted from JSON when None
    pub host_requirements: Option<HostRequirements>,       // Resolved; combined with entered Environments' (§3.3.3)
    pub environment_parameters: Option<Vec<EnvironmentParameterValues>>, // ENV_PARAMS; omitted from JSON when None
    pub environment_statuses: Option<StepEnvironmentStatuses>, // ENV_PARAMS, as a Step's; "environmentStatuses"; the only record of what its Sessions enter
    pub discarded_host_requirements: Vec<DiscardedHostRequirement>, // as a Step's; "discardedHostRequirements", omitted when empty
    pub ports: Vec<ServicePort>,                           // Declaration order
    pub health_check: ServiceHealthCheck,                  // §9.4 defaults applied
    pub restart_policy: ServiceRestartPolicy,              // §9.5 maxRestarts resolved; completedTasks as given
    pub variables: Option<HashMap<String, FormatString>>,  // Service-execution scope, unresolved
    pub script: ServiceScript,                             // Service-execution scope, unresolved
    pub resolved_symtab: SerializedSymbolTable,            // "resolvedSymTab", required, as a Step's
}

impl Service {
    pub fn enters_job_environment(&self, document: &Document, name: &str) -> bool; // statuses None, or an Entered row of a scope other than Step for (document, name)
    pub fn port_names(&self) -> impl Iterator<Item = &str>;
    pub fn depends_on_steps(&self) -> impl Iterator<Item = &str>;     // Step entries of `dependencies`, list order
    pub fn depends_on_services(&self) -> impl Iterator<Item = &str>;  // `service` entries' names, list order
    pub fn depends_on_service(&self, name: &str) -> bool;             // depends_on_services() contains `name`
    pub fn port(&self, name: &str) -> Option<&ServicePort>;
}

pub use template::ServiceScope;                            // re-exported; see template-types.md "Service scope"

pub struct ServiceRequirement {                            // §9.8, instantiated externalServices entry
    pub name: String,
    pub ports: Vec<ServiceRequirementPort>,
}
impl ServiceRequirement { pub fn port_names(&self) -> impl Iterator<Item = &str>; }

pub struct ServiceRequirementPort {                        // §9.8.1
    pub name: String,
    #[serde(default, skip_serializing_if = "ServicePortProtocol::is_default")]
    pub protocol: ServicePortProtocol,
}


pub struct ServicePort {
    pub name: String,
    pub port: Option<u16>,                                 // None = runtime allocates (in `protocol`'s space)
    #[serde(default, skip_serializing_if = "ServicePortProtocol::is_default")]
    pub protocol: ServicePortProtocol,                     // §9.3 item 3: TCP (default, omitted from JSON) | UDP
}

pub use template::ServicePortProtocol;                     // re-exported; see template-types.md

#[serde(tag = "type")]
pub enum ServiceHealthCheck {
    TcpConnect {                                   // "TCP_CONNECT"
        ports: Vec<String>,                        // every declared TCP port when the template named none
        readiness_interval_seconds: u64,           // default 1
        readiness_timeout_seconds: u64,                // default 300
        health_interval_seconds: u64,              // default 30
        failure_threshold: u64,                    // default 3
    },
    Command {                                      // "COMMAND"
        readiness_interval_seconds: u64,           // default 5
        readiness_timeout_seconds: u64,
        health_interval_seconds: u64,
        failure_threshold: u64,
    },
    Stdout {                                       // "STDOUT"
        readiness_timeout_seconds: u64,
        health_interval_seconds: Option<u64>,      // None = no heartbeat (omitted from JSON)
        failure_threshold: u64,                    // default 3; meaningful only with the interval
    },
}

impl ServiceHealthCheck {
    pub fn type_name(&self) -> &'static str;
    pub fn readiness_interval_seconds(&self) -> Option<u64>;  // None for STDOUT
    pub fn readiness_timeout_seconds(&self) -> u64;
    pub fn health_interval_seconds(&self) -> Option<u64>;     // None only for STDOUT without a heartbeat
    pub fn failure_threshold(&self) -> u64;
    pub fn monitors_health(&self) -> bool;                    // health_interval_seconds().is_some()
}

pub struct ServiceRestartPolicy {
    pub max_restarts: u64,
    pub completed_tasks: Option<CompletedTasksPolicy>,     // Some whenever max_restarts > 0; omitted from JSON when None
}

impl ServiceRestartPolicy {
    pub fn completed_tasks_on_relaunch(&self) -> Option<CompletedTasksPolicy>;        // None only with max_restarts 0
    pub fn completed_tasks_on_dependent_restart(&self) -> CompletedTasksPolicy;        // the value, or Rerun when None
    pub fn may_be_suspended(&self) -> bool;                                             // == Some(Keep)
}

pub struct ServiceScript {
    pub let_bindings: Option<Vec<String>>,                 // "let" wire key (alias "letBindings"); <ServiceScript>.let
    pub actions: ServiceActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

pub struct ServiceActions {
    pub on_enter: Option<Action>,
    pub on_run: Action,
    pub on_health_check: Option<Action>,
    pub on_exit: Option<Action>,
}

impl ServiceActions {
    pub fn named_slots(&self) -> [(&'static str, Option<&Action>); 4];
    pub fn iter_named(&self) -> impl Iterator<Item = (&'static str, &Action)>;
    pub fn iter_actions(&self) -> impl Iterator<Item = &Action>;
}
```

The job-creation-stage fields are resolved: `<Service>.let` (evaluated into the Service's
job-creation symbol table and transported in `resolved_symtab`), the numeric `@fmtstring`
fields (`port`, the four `<ServiceHealthCheck>` fields, `maxRestarts` — resolved with target
`int?`, range-checked, and defaulted per §9 when absent or `null`), and `hostRequirements`.
`completedTasks` has no default (§9.5 item 2): job creation requires it when the resolved
`maxRestarts` is greater than 0 (a literal one was checked at template validation), so
`completed_tasks` is `Some` for every Service that can be relaunched. It may be `None` only when
`max_restarts` is 0, in which case no relaunch happens and the value matters in three cases
(Template Schemas §9.5 item 2): when a Service it depends on begins a new Service Session, and when a
`RERUN` returns a Step that it, or a Service it depends on, lists, where in both
`completed_tasks_on_dependent_restart` reads an omitted value as `RERUN` (How Jobs Are Run "Service
failure and restart" steps 7 and 8); and for suspension, where `may_be_suspended` is true only for
an explicit `KEEP` (constraint 9). `variables` and the whole `script` are `@fmtstring[host]` and stay
`FormatString`s, exactly as an Environment's do: they reference `Session.*`, `Service.File.*`,
and in-scope `Service.<name>.<port>.*` endpoints that only the Service Session can bind. Action
`timeout` and cancelation fields travel unresolved too, restricted to job-creation-stage symbols
as on a Step. `<Service>.let` itself is not carried (its values are), while
`<ServiceScript>.let` is, for the host to evaluate.

`scope` is the set of Steps whose Tasks depend on the Service (Template Schemas §9.1), computed
by `create_job` from the template's `dependencies` lists, with every `enableIf` decided: the
Steps that list it (rule 1); every Step in the scope of a Service that depends on it — lists it,
or whose Sessions enter a Job Environment that lists it — transitively (rule 2); and every Step
whose Sessions enter a Job Environment that lists it (rule 3: every Step for an `ALWAYS`
Environment, every Step that does not decline it for a `BY_DEFAULT` one, the requesting Steps for
an `ON_REQUEST` one, less any for which `enableIf` is `false`), which is `AllSteps` when that is every Step. `Steps { .. }` is never empty for a Job
created from a decoded template, because a Job Template Service with no Step in its scope is
unused and rejected (rule 4) — at template validation, or at job creation when an `enableIf`
expression decided it. An external Service's scope is
computed over the combined Job by the same rules in `create_job`; it is `Steps {}` when no Step
is in its scope, and such a Service is never started. It has no Sessions, so job creation decides
none of its Environments beyond the `BY_DEFAULT` ones it declines (Template Schemas §1.2.2): its
`environment_statuses` hold only those `Declined` rows (and its `optional_entries_not_found`),
and its `environment_parameters` are `None`.

The Service's `environment_statuses` record the Job Environments its Sessions enter (Template Schemas §4 item 8),
in `Job::job_environments` order over the combined Job, attached Environments included, chosen
exactly as a Step's are: every `activation: ALWAYS` Environment and every `BY_DEFAULT` one the
Service does not decline with a disabled `environment:` entry, plus every `ON_REQUEST` Environment
an enabled `environment:` entry of the Service's own `dependencies` requests, less any whose
`enableIf` is `false` for the Service or that an earlier one of its `exclusiveGroup` supersedes. A
Service of an Environment Template chooses only among those of its own document and of the
Environment Templates attached before it, so it has no row for a later document's Environment.
They are read as a Step's are: `Job::service_entered_job_environments(&self, service)` lists the
`Entered` rows whose scope is not `Step`, in order (every Job Environment when the statuses are
`None`, which only a decoded or hand-built Service can have), and
`Service::enters_job_environment(document, name)` answers for one. `environment_parameters` holds the
Service's effective values (Template Schemas §3.2.2 applied to the Service, §9 item 4) — one entry
for each entered Environment that declares `envParameterDefinitions`, in entry order, `None` when
there is none — with the same `EnvironmentParameterValues` shape as `Step::environment_parameters`.
A Service Session enters each Environment with these values (the CLI passes them as the sessions
crate's `ServiceSessionConfig::environment_parameters`); there is no Job-wide default set.
`host_requirements` are the Service's **combined** host requirements (Template Schemas §9 item 5,
§3.3.3): its own and those of every Environment its Sessions enter, each resolved with the Service's
effective values and normalized per capability as for a Step; a conflict rejects the submission
naming the Service. A scheduler places the Service only on a host that satisfies them. An attached
Service whose scope is empty is never started and takes no part in §7.4.1 steps 5 to 8 (Template
Schemas §1.2.2): its `host_requirements` are `None` and its `discarded_host_requirements` empty,
whatever it declares.

`dependencies` are the Steps and Services the Service depends on, as written (§9 item 4); its
`environment:` entries are not kept here (they become `environment_statuses` and
`environment_parameters`).
`depends_on_steps()` yields its Step entries — the Steps that must complete before it starts;
`depends_on_services()` yields the names of its `service` entries — the Services that must be
READY before it starts and that it is stopped before. A `service` name resolves within the
Service's own `document`: another Service of that document or, for a Job Template Service, a
required external Service (resolved through `Job::requirement_bindings`).
A scheduler therefore reads the lifecycle of every Service off the Job without
re-deriving it: start before the first Task of any Step in `scope`, once every Step of
`depends_on_steps()` has completed and every Service of `depends_on_services()` is READY; stop
once no Step in `scope` has a Task left, before any Service of `depends_on_services()`. `scope`
deserializes as `AllSteps` when absent.

`document` is the document of the submission that declares the Service (Template Schemas
§1.2.2 item 3, RFC 0009 "Service names are per document"): `Document::JobTemplate` for
every `services` entry of the Job Template, and the attached Environment Template (by 0-based
attachment index, with the caller's label when it gave one) for an external Service, stamped by
`create_job`. Service names are unique within the list that declares them and
nothing more — an external Service may be named like a Service of the Job Template or of another
attachment (an error only when an `externalServices` entry names it) — so two Services of a
combined Job are the same Service iff `(document, name)` agree; a scheduler keys on that pair. A
`Service.*` reference resolves within the referencing entity's own document, except that the Job
Template's references to a required Service resolve to the attached Service the requirement was
bound to (`Job::requirement_bindings`). `Document` is `Ord` so it can
key a `BTreeMap`/`BTreeSet`; `Display` names the document as the submission-time error paths
do. The field is omitted from JSON for the Job Template's own Services (the default on
deserialization), so a Job without attachments has no `document` fields.

`resolved_symtab` is filtered like an Environment's: the symbols referenced by `variables`,
every script action (command, args, timeout, cancelation), embedded-file `data`, and
`<ServiceScript>.let` — which is how the `<Service>.let` values reach the host — with the
`RawParam.*` fallback for PATH parameters. A Service Session layers `Session.*`,
`Service.File.*`, and the `Service.*` endpoints from
`job::service_symbols::build_service_symbol_table` on top, passing as `in_scope` the Services of `depends_on_services()` — plus every required
external Service for a Job Template Service — and the Service itself as `declaring`. Validation
rejects a `Service.<name>.*` reference to any other Service, so a scheduler needs no walk of the
format strings to know which endpoints to bind.

`Service` implements `PartialEq` and `Hash` with the module's invariant; `variables` hashes as
key-sorted entries. It also implements `Deserialize`, so a created job's Services round-trip
through the wire format.

## Template → Job Type Mapping

| Template Type | Job Type | Key Differences |
|--------------|----------|----------------|
| `template::JobTemplate` | `job::Job` | `name` is `String` not `FormatString`; parameters carry resolved values; `parameters` is `IndexMap` |
| `template::StepTemplate` | `job::Step` | `name` resolved; `host_requirements` values resolved; carries `resolved_symtab: SerializedSymbolTable`; `environment:` dependency entries become `environment_parameters` / `environment_statuses` |
| `template::StepScript` | `job::StepScript` | Structurally identical; action fields remain `FormatString` |
| `template::Environment` | `job::Environment` | `variables` values remain `FormatString` (session-scope); `dependencies` carried as written; adds `resolved_symtab` |
| `template::Service` | `job::Service` | `let` evaluated into `resolved_symtab`; `port`, the `healthCheck` numeric fields, and `maxRestarts` are integers with defaults applied; `health_check`/`restart_policy` are non-optional with defaults applied; `host_requirements` resolved (with ENV_PARAMS, discarding as for a Step) and combined with the entered Environments' (§3.3.3); `environment:` dependency entries become `environment_statuses` / `environment_parameters` (ENV_PARAMS); `variables`/`script` remain `FormatString`; adds the computed `scope` and `document`; Step and Service `dependencies` entries kept as written |
| `template::ServiceRequirement` | `job::ServiceRequirement` | Structurally identical |
| `template::HostRequirements` | `job::HostRequirements` | `min`/`max` are `f64`; `any_of`/`all_of` are `Vec<String>` |
| `template::EmbeddedFile` | `job::EmbeddedFile` | `file_type` is `FileType` enum; `end_of_line` is `Option<EndOfLine>` enum |
| `template::CancelationMode` | `job::CancelationMode` | Both are enums with `Terminate` and `NotifyThenTerminate` variants |
| `template::StepParameterSpaceDefinition` | `job::StepParameterSpace` | Ranges resolved to concrete values; definitions keyed by name in `IndexMap` |
| `template::TaskParameterDefinition` | `job::TaskParameter` | Enum with resolved ranges and optional chunks |
