# Public API

[README](README.md) · Public API

This document is the reference for the `openjd-model` crate's public API. It
describes the public types, functions, and re-exports and their signatures,
organized by where they are visible from. The generated, CI-checked
[`public-api.txt`](public-api.txt) is the complete list of public items and the
authority on their exact signatures. Where the two disagree, this document is
wrong.

The crate implements the [2023-09 Template Schemas][spec-2023-09] specification,
a data-interchange format for describing renderable jobs in a
worker-host-agnostic way. An `openjd-model` caller's typical flow is:

1. Read a YAML or JSON template document.
2. Call [`decode_job_template`] or [`decode_environment_template`] to parse
   and validate it against the schema + declared extensions.
3. Build a [`ModelProfile`] and a [`JobParameterInputValues`] from user input.
4. Call [`preprocess_job_parameters`] to coerce inputs against the
   merged parameter definitions.
5. Call [`create_job`] with the Environment Templates the scheduler
   attaches, if any, the preprocessed values and the [`ValidationContext`].
   The result is
   an owned [`job::Job`] ready for the session runtime, with each Step's
   Environment statuses on it (ENV_PARAMS). Before any Job Parameter value
   is known, [`check_environment_templates`] checks a Job Template against
   the Environment Templates it would be submitted with.
   With `SERVICE` (Template Schemas §1.2.2), `create_job` also runs the
   submission-time checks (requirement matching and the wrapping-Environment
   rule), instantiates the attached templates' Services as external Services
   ahead of the Job Template's own, and keeps the requirement bindings on the
   Job ([`job::Job::requirement_bindings`]).

Beyond that core flow, the crate exposes low-level building blocks —
symbol-table construction, step dependency graphs, lazy parameter-space
iteration, capability lookup, and the full template/job type hierarchy —
so applications (submitters, validators, schedulers) can compose exactly
what they need without re-implementing the schema.

[spec-2023-09]: https://github.com/OpenJobDescription/openjd-specifications/wiki/2023-09-Template-Schemas

## Module Structure

```
openjd_model              — crate root re-exports, the main public surface
├── capabilities          — standard capability names + name validators
├── error                 — ModelError + structured validation errors
├── format_string         — re-exported from openjd_expr
├── job                   — instantiated (resolved) job types
│   ├── create_job        — pipeline functions + MergedParameterDefinition
│   ├── service_symbols   — Service.* / WrappedService.* symbol-table builders (RFC 0009)
│   ├── step_param_space  — StepParameterSpaceIterator
│   └── step_dependency_graph — StepDependencyGraph + friends
├── symbol_table          — re-exported from openjd_expr
├── template              — unresolved/parsed template types (public module)
│   └── parse             — decode_*_template + DocumentType + DecodedTemplate
└── types                 — enums, profile, validation context, parameter values
```

The decode entry points
(`decode_job_template`/`decode_environment_template`/`decode_template`/
`DecodedTemplate`/`DocumentType`) are also re-exported at the crate
root for convenience — they're the primary API and consistent with
the flat re-exports of `error::*` and `types::*`.

The structural template types — `template::JobTemplate`,
`template::EnvironmentTemplate`, `template::StepTemplate`,
`template::Environment`, `template::EnvironmentActivation`, `template::EnvironmentScript`,
`template::EnvironmentDaemonPort`, `template::EnvironmentDaemonRestartPolicy`,
`template::EnvironmentActions`, `template::WrapHookScope`, `template::Action`,
`template::EmbeddedFile`, `template::StepScript`,
`template::Service`, `template::ServicePlacement`, `template::ServicePort`,
`template::ServicePortProtocol`,
`template::ServiceHealthCheck`, `template::SERVICE_HEALTH_CHECK_NUMERIC_FIELDS`,
`template::ServiceRestartPolicy`,
`template::CompletedTasksPolicy`, `template::ServiceScript`,
`template::ServiceActions`,
`template::StepActions`, `template::CancelationMode`,
`template::HostRequirements`, `template::AmountRequirement`,
`template::AttributeRequirement`, `template::AttributeValues` (an
attribute's `anyOf` or `allOf`: `List` of format strings, or, with
ENV_PARAMS, one `Expression`; see [template-types.md](template-types.md)),
`template::StepDependency`,
`template::SimpleAction`, `template::SimpleActionKind`, `template::Description`,
`template::ExtensionName`, `template::TaskParameterDefinition`
and its 5 per-variant inner struct types
(`IntTaskParameterDefinition`, `FloatTaskParameterDefinition`,
`StringTaskParameterDefinition`, `PathTaskParameterDefinition`,
`ChunkIntTaskParameterDefinition`),
`template::JobParameterDefinition` and its 12 per-variant inner
struct types (`JobStringParameterDefinition`, …,
`JobListListIntParameterDefinition`), `template::RangeConstraint`,
`template::IntRange`, `template::FloatRange`, `template::StringRange`,
`template::FloatRangeItem`, `template::IntOrFormatString`,
`template::ChunksDefinition`, `template::FlexInt`, `template::FlexFloat`,
the 11 `*UserInterface` struct types (`StringUserInterface`,
`IntUserInterface`, `FloatUserInterface`, `PathUserInterface`,
`BoolUserInterface`, `RangeExprUserInterface`,
`ListSimpleUserInterface`, `ListPathUserInterface`,
`ListIntUserInterface`, `ListFloatUserInterface`,
`HiddenOnlyUserInterface`), `template::FileFilter`,
`template::StepParameterSpaceDefinition`, and the ENV_PARAMS types
`template::EnvironmentActivation`, `template::EnvironmentParameterDefinition`,
`template::EnvironmentParameterValue`, `template::EnvironmentParameterValueMap`
and `template::ExprField` (see [template-types.md](template-types.md)) — are all reachable as
`openjd_model::template::*`. Callers can read fields, write
function signatures that take `&template::StepTemplate`, and
pattern-match on `template::JobParameterDefinition` variants to
access per-variant fields.

The resolved `job::*` types are what most consumers need (format
strings evaluated, parameters bound). The `template::*` types are
useful for callers that want to inspect a template before
instantiation — for example, the `openjd-python` bindings expose
typed `template::*` pyclasses so Python tools can introspect job
templates.

`template::StepTemplate` additionally exposes the SimpleAction (§8,
FEATURE_BUNDLE_1) surface:

```rust
impl StepTemplate {
    /// Each SimpleAction field the step sets, with its kind, in
    /// `SimpleActionKind::ALL` order.
    pub fn simple_actions(&self) -> impl Iterator<Item = (SimpleActionKind, &SimpleAction)>;
    pub fn simple_action(&self, kind: SimpleActionKind) -> Option<&SimpleAction>;
    /// `script.clone()` when present, otherwise the first SimpleAction
    /// desugared; `None` when the step has neither. Infallible —
    /// `SimpleAction.script` is already a parsed `FormatString`.
    pub fn resolve_syntax_sugar(&self) -> Option<StepScript>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SimpleActionKind { Python, Bash, Cmd, Powershell, Node }

impl SimpleActionKind {
    pub const ALL: [SimpleActionKind; 5];
    pub fn field_name(self) -> &'static str;
    pub fn file_extension(self) -> &'static str;
    pub fn arg_prefix(self) -> &'static [&'static str];
    pub fn synthetic_arg_count(self) -> usize;
    pub fn desugar(self, step_name: &str, sa: &SimpleAction) -> StepScript;
    /// Map a validation-error path on the desugared `StepScript` (relative
    /// to its `script` node) back onto the authored sugar field.
    pub fn remap_desugared_path(self, rel: &[PathElement]) -> Vec<PathElement>;
}
```

See `specs/model/template-types.md` § SimpleAction for the desugaring
rules and `specs/model/validation.md` § Reporting on desugared forms for
the path table.

## Entry Points at the Crate Root

### Parsing + Validation

```rust
pub fn decode_job_template(
    template: serde_json::Value,
    supported_extensions: Option<&[&str]>,
    caller_limits: &CallerLimits,
) -> Result<JobTemplate, ModelError>;

pub fn decode_environment_template(
    template: serde_json::Value,
    supported_extensions: Option<&[&str]>,
    caller_limits: &CallerLimits,
) -> Result<EnvironmentTemplate, ModelError>;

pub fn decode_template(
    template: serde_json::Value,
    supported_extensions: Option<&[&str]>,
    caller_limits: &CallerLimits,
) -> Result<DecodedTemplate, ModelError>;
```

Each function takes a generic JSON value (typically produced from YAML by
[`parse::document_string_to_object`]) and returns the parsed template struct
on success. `supported_extensions` is an allowlist of extension names the
application is willing to honor — template extensions not in this list are
rejected. `caller_limits` layers per-deployment policy on top of the
spec-defined limits: document/segment size caps, the opt-in resolved-value
caps (`max_resolved_arg_len`/`max_resolved_data_len`), and the expression
evaluation budgets. None of it is defined by the spec, and none of it can
loosen a spec limit.

[`decode_template`] auto-detects the template kind from
`specificationVersion` and dispatches to the matching decoder.

A document that does not deserialize into the template types is a
`ModelError::DecodeValidation` whose message names where the failure is, as
model validation errors write paths (see
[parsing.md](parsing.md#pass-3-serde-deserialization)).

A format-string field takes only a string. A number or boolean in one, such
as `name: 123` or `args: [5]`, fails with `ModelError::DecodeValidation`
(``'jobtemplate-2023-09' failed checks: name: invalid type: integer
`123`, expected a string``). The fields whose schema is a number or a numeric
format string (action and SimpleAction `timeout`, `notifyPeriodInSeconds`,
and amount `min` and `max`) take a number, a boolean or a string, a number
or boolean as its text, which template validation then checks (a boolean
fails it). The job types' `Deserialize` impls apply the same rule, where the numeric fields are
`timeout` and `notifyPeriodInSeconds` (a `job::AmountRequirement` holds
resolved `f64` bounds). See
[parsing.md](parsing.md#pass-3-serde-deserialization).

### Job Instantiation

```rust
pub fn create_job(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
) -> Result<job::Job, ModelError>;

#[derive(Debug, Clone, Copy)]
pub struct AttachedEnvironmentTemplate<'a> {
    pub template: &'a EnvironmentTemplate,
    pub label: Option<&'a str>,           // names the document in messages
}

impl<'a> AttachedEnvironmentTemplate<'a> {
    pub const MAX_LABEL_LEN: usize = 1024;                                // bytes
    #[must_use] pub fn new(template: &'a EnvironmentTemplate) -> Self;     // no label
    #[must_use] pub fn with_label(self, label: &'a str) -> Self;
    /// Whether job creation accepts `label` on its own: every label rule
    /// except a repeat of another attachment's label and another
    /// unlabeled attachment's positional name.
    #[must_use] pub fn is_valid_label(label: &str) -> bool;
}

impl<'a> From<&'a EnvironmentTemplate> for AttachedEnvironmentTemplate<'a>; // `new`

pub fn check_environment_templates(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Result<Vec<SubmissionWarning>, ModelError>;

#[must_use]
pub fn known_environment_statuses(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Vec<job::StepEnvironmentStatuses>;

#[must_use]
pub fn known_service_environment_statuses(   // SERVICE (RFC 0009)
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
    ctx: &ValidationContext,
) -> Vec<job::StepEnvironmentStatuses>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmissionWarning {
    pub path: Vec<PathElement>,           // starts with its document when attached
    pub message: String,
}

impl std::fmt::Display for SubmissionWarning; // "path: message"

pub fn preprocess_job_parameters(
    job_template: &JobTemplate,
    input_values: &JobParameterInputValues,
    attached: &[AttachedEnvironmentTemplate<'_>],
    path_options: &PathParameterOptions<'_>,
) -> Result<JobParameterValues, ModelError>;

pub fn merge_job_parameter_definitions(
    job_template: &JobTemplate,
    attached: &[AttachedEnvironmentTemplate<'_>],
) -> Result<Vec<MergedParameterDefinition>, ModelError>;

pub fn build_symbol_table(
    params: &JobParameterValues,
) -> Result<SymbolTable, ModelError>;

pub fn evaluate_let_bindings(
    bindings: &[String],
    base: &SymbolTable,
    library: Option<&openjd_expr::FunctionLibrary>,
    path_format: openjd_expr::path_mapping::PathFormat,
    memory_limit: Option<usize>,
    operation_limit: Option<usize>,
) -> Result<SymbolTable, ModelError>;

pub fn convert_environment(env: &template::Environment) -> job::Environment;

pub fn convert_environment_with_symtab(
    env: &template::Environment,
    symtab: Option<&SymbolTable>,
) -> job::Environment;
```

[`create_job`] is the high-level entry point: it resolves the job name
(template scope), instantiates every Service (RFC 0009: `<Service>.let`,
the numeric `@fmtstring` fields, `hostRequirements` — see "Services" in
[job-creation.md](job-creation.md)) and every step, runs the resolved-value
checks on the carried-forward session/task-scope fields
(action `command`/`args`/`timeout`/`cancelation`, environment and
Service `variables`, embedded-file `data`, and the `let` bindings feeding
them — see the Resolved-Value Checks on Carried-Forward Fields section of
[job-creation.md](job-creation.md); every such failure across the
template's job environments, Services — including their numeric
`@fmtstring` fields — and steps is reported together in one
`ModelError::ModelValidation`), runs the final task-count
limit from [`CallerLimits`], and returns the complete [`job::Job`]. It reports no warnings. The
`ctx` it takes is a full [`ValidationContext`] — i.e. revision +
extensions + caller limits — and callers commonly get one from
[`JobTemplate::default_validation_context`]. The context's revision
must match the template's and its extensions must cover every
extension the template declares (enabling more is allowed);
`create_job` returns a `Compatibility` error otherwise. An application
that does not support an extension rejects such templates at decode
via `supported_extensions` instead. Every expression
evaluation it performs runs under the caller's evaluation budgets
(`CallerLimits::max_eval_memory_bytes` / `max_eval_operations`).

It takes the Template Schemas §7.4.1 steps for every Job Template, whether
or not it lists `ENV_PARAMS`, and records on each Step what they decided
about its Environments: when a document of the Job lists `ENV_PARAMS`,
`job::Step::environment_statuses`,
which `job::Job::entered_job_environments` reads (see
[job-types.md](job-types.md#environment-statuses-env_params)), and
`job::Step::discarded_host_requirements`; and each Step's `host_requirements`
are its combined host requirements when an Environment of the Job it enters
has requirements (§3.3.3). An enabled `environment:` entry that names no
Environment of the Job is an error unless it has `required: false`, when it has no
effect and the Step's statuses record it. The check failures are reported
together in one `ModelError::ModelValidation`, in §7.4.1 order; an abort
stops job creation at once with one error. Every `ModelValidation` is for
`JobTemplate` or `Submission`, with paths starting with its document when
Environment Templates are attached, and relative to the Job Template
otherwise, except a caller limit's, which is for `Template` with no path;
every other abort is its check's own error, which is not `ModelValidation`.
Without an attachment the model is `JobTemplate`. The aborts, in order with the form of each, are in
[job-creation.md](job-creation.md#error-order), "Error order"; the steps and
their checks in
[job-creation.md](job-creation.md#environments-and-their-values-env_params).

`attached` lists the Environment Templates the scheduler attaches to the
submission, in the scheduler's order (Template Schemas §7.4, §3.2.1);
`&[]` creates the Job from the Job Template alone. Each attachment is an
[`AttachedEnvironmentTemplate`]: the decoded template and an optional
label that names its document in messages, typically the path it was read
from (without one it is `EnvironmentTemplate[i]`, its 0-based position;
`new` and `From` give none, `with_label` sets one;
`is_valid_label` says whether job creation accepts a label on its own,
leaving the caller to check it does not repeat another attachment's label
or name an unlabeled one by position). `job_parameter_values` should come
from [`preprocess_job_parameters`] with the same templates.

Each attachment's `environment` is an Environment of the Job, before the
Job Template's `jobEnvironments` (§1.1 item 7): the Job's `job_environments`
list the attached ones first, `job::Job::job_environment_documents` names
each one's document, and `Job.EnvNames` lists them all. An `environment:`
entry names a `jobEnvironments` entry first, then an attachment (§3.2.1): a
required entry that names neither, and an enabled entry naming an
Environment two or more attachments define, are errors; an optional entry
that names nothing is recorded in the Step's statuses. Each attachment is
checked and evaluated under its own profile (one that does not list
`ENV_PARAMS` behaves as `activation: ALWAYS` with no `enableIf`, §4 item 4)
with the caller limits of `ctx`, which also apply to its size. A Step's
`environment_statuses` are `Some` when the Job Template or any attachment
lists `ENV_PARAMS`, with an `Attached` row for each attached Environment the
Step considers. A label must name its document unambiguously (at most
`AttachedEnvironmentTemplate::MAX_LABEL_LEN` bytes, non-empty, with every
character printable by `openjd_expr::is_printable`, so without control,
format, private-use, unassigned or separator characters other than U+0020,
not starting or ending with a space or `->`, without ` -> `, not
`JobTemplate`, and naming one document; labels are caller-trusted queue
configuration, so look-alike characters, such as confusables and
`Default_Ignorable_Code_Point` fillers, are accepted), and each Job
Parameter value is checked against the definitions of every document,
merged. With attachments the model of a `ModelValidation` is `Submission`, and
every path starts with its document (`JobTemplate -> steps[0] -> ...`,
`conda.yaml -> environment -> ...`). The aborts, in order with the form of
each, are in [job-creation.md](job-creation.md#error-order), "Error order".
It reports no warnings; [`check_environment_templates`] does. See
[job-creation.md](job-creation.md#attached-environment-templates).

With `SERVICE` (RFC 0009) every Service of the combined Job selects
Environments exactly as a Step does (Template Schemas §4 item 8, with no
exception for an Environment that lists it): the Job Environments its
Sessions enter (`job::Job::service_entered_job_environments`), its effective values
(`job::Service::environment_parameters`), its Environment statuses
(`job::Service::environment_statuses`), and its combined host
requirements (`job::Service::host_requirements`, its discards in
`job::Service::discarded_host_requirements`; an attached Service whose scope
is empty has neither, Template Schemas §1.2.2). A Job Template's Service
chooses among every Environment of the combined Job; an Environment
Template's, by the same rules, among its own document's and the earlier
attachments' only, and an enabled entry of it for an earlier attachment's
Environment must give `required: false` (§1.2 item 6 constraint 5). The attached Services come first
in `job.services`, each stamped with its attachment as
[`job::Service::document`] (§1.2.2 item 3), and each Service gets its scope
over the combined Job. Before that, the Job Template's `externalServices` are
matched to the attached Services (§1.2.2 item 2), and a failure is reported
alone; the matches are kept on the Job as [`job::Job::requirement_bindings`].
In each §7.4.1 step a Service's errors come after every Step's: the Job
Template's Services, then the attached ones. With no attachment there is no
Service to match, so each `externalServices` entry is then an error. See
[job-creation.md](job-creation.md#services-service).

[`check_environment_templates`] runs the checks of
`create_job` that need no Job Parameter values,
before any are known (Template Schemas §3.2, last paragraph): the same
§7.4.1 steps, with what is known then in place of the values
(`Job.EnvNames`, the combined Job's, `Step.Name`, and Step `let` bindings
of them; any other `enableIf` as template validation knows it, §7.6 rule
5), each field that reads only those evaluated by job creation's own
resolvers. It rejects only a submission job creation rejects for every Job
Parameter value, unless `ctx`'s evaluation budgets are exceeded only because
an evaluation with a value unresolved counts both branches of an
`if`/`else`. Beyond that it is best effort: its errors are job
creation's, with its messages and paths, where it can know them, and it
may report fewer, name fewer Steps, or miss a check job creation makes.
Its known gap, where it reports errors job creation does not for some Job
Parameter values, is given in
[job-creation.md](job-creation.md#check_environment_templates). Its error is
of the form job creation's is: one `ModelValidation`, for `JobTemplate`
without an attachment and `Submission` with one, or the label check's
`DecodeValidation`, or, for Job Parameter definitions that do not merge, the
same `Compatibility` error as job creation's. On success it returns the
[`SubmissionWarning`]s, which job creation does not report: the conditions
§3.2.1 says an implementation should warn of, an attachment named like a
`jobEnvironments` entry (item 4) or like a `stepEnvironments` entry of a
Step (item 5), and an enabled `required: false` entry that names nothing
(item 2, which says only that it is ignored). A warning displays as
`path: message`, as an error does. `ctx` gives the caller limits; the Job
Template is checked under its own profile, each attachment under its own.
[`known_environment_statuses`] returns, per Step, what the same pass knows
of the Step's Environments, with `EnvironmentStatus::NotKnown` where it is
decided only when the Job is created, and reports nothing. With `SERVICE`
it also matches the `externalServices` first, reporting a failure alone,
takes the steps for each Job Template Service as for a Step and for each
attached Service among its own Environments, reports a cycle of the
combined dependency graph made of edges that are certain, and checks the
Services known to be used (§4.3 WRAP_ACTIONS constraint 6, the
single-layer rule, constraint 7, the combined host requirements);
[`known_service_environment_statuses`] returns the same per Service, in
the order of `job.services`. A submission that passes can still be
rejected at job creation. See
[job-creation.md](job-creation.md#check_environment_templates).

[`preprocess_job_parameters`] implements the parameter coercion and
default-value pipeline from spec §2: type coercion, constraint checks,
PATH resolution relative to the template directory and the current
working directory, merging of env-template parameters per §1.2.1.
It takes the attachments [`create_job`] takes for the same submission,
checks their labels first with the same rule and error, and names each
document in a conflict as job creation does (`JobTemplate`, the label,
or `EnvironmentTemplate[i]`).

[`merge_job_parameter_definitions`] exposes just the merge step —
useful for UIs that need to display the merged constraints before
collecting user input. It takes the same attachments, checks their
labels the same way, and each `MergedParameterDefinition::source` names
the document that last defined the parameter.

[`build_symbol_table`] and [`evaluate_let_bindings`] let callers
assemble symbol tables outside the `create_job` flow — for example,
to resolve a single format string during template editing.

[`convert_environment`] maps a template-time [`template::Environment`]
to its resolved [`job::Environment`] counterpart, with an empty
`resolved_symtab`, without running the full `create_job` pipeline. This is used by the session runtime when
it needs a resolved environment shape for an environment template
that's being entered directly without a parent job.

[`convert_environment_with_symtab`] is the same conversion but freezes
a filtered copy of the given symbol table into the returned
environment's `resolved_symtab` — only the symbols the environment's
own format strings reference are retained (plus `RawParam.*` fallbacks
for PATH-typed parameters). The CLI uses this for `--environment`
templates so the environment's own `parameterDefinitions` resolve
inside its actions and RFC 0008 wrap hooks. Also available via the
`create_job::` module path.

### Requirement bindings (SERVICE)

```rust
// job::Job::requirement_bindings: Vec<job::RequirementBinding> // skipped when empty

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct job::RequirementBinding {
    /// The requirement's `name` (also the bound Service's).
    pub requirement: String,
    /// The attached Environment Template declaring the bound Service.
    pub document: Document,
    pub service: String,
}
```
## Template Types (Unresolved)

These types represent a *parsed, validated* template where format strings
are still unevaluated. They're the output of `decode_*_template` and the
input to [`create_job`] / [`preprocess_job_parameters`].

```rust
pub struct JobTemplate {
    pub specification_version: String,
    pub schema: Option<String>,
    pub extensions: Option<Vec<ExtensionName>>,
    pub name: FormatString,
    pub description: Option<Description>,
    pub parameter_definitions: Option<Vec<JobParameterDefinition>>,
    pub job_environments: Option<Vec<template::Environment>>,
    /// Template Schemas §1.1 item 8 — requires the `SERVICE` extension.
    pub services: Option<Vec<template::Service>>,
    /// Template Schemas §1.1 item 9 — requires the `SERVICE` extension.
    pub external_services: Option<Vec<template::ServiceRequirement>>,
    pub steps: Vec<template::StepTemplate>,
}
```

Methods on `JobTemplate`:

```rust
impl JobTemplate {
    pub fn name(&self) -> &FormatString;
    pub fn description(&self) -> Option<&str>;
    pub fn parameter_definitions_list(&self) -> &[JobParameterDefinition];
    /// Empty when `services` is absent.
    pub fn services(&self) -> &[template::Service];
    /// Empty when `externalServices` is absent.
    pub fn external_services(&self) -> &[template::ServiceRequirement];

    /// Build a ModelProfile from the template's declared
    /// specificationVersion + extensions. Entries in `extensions` that
    /// don't name a known `ModelExtension` are silently skipped. A
    /// template deserialized directly, without `decode_*`, is not
    /// validated and keeps every known extension it lists, so
    /// `create_job` needs a context that enables them.
    pub fn profile(&self) -> ModelProfile;

    /// Convenience: `ValidationContext::from_profile(self.profile())`.
    /// The context callers want when they just want to `create_job`
    /// whatever the template says.
    pub fn default_validation_context(&self) -> ValidationContext;
}
```

```rust
pub struct EnvironmentTemplate {
    pub specification_version: String,
    pub schema: Option<String>,                 // "$schema", accepted and ignored
    pub extensions: Option<Vec<ExtensionName>>,
    pub parameter_definitions: Option<Vec<JobParameterDefinition>>,
    /// Required unless the document lists `SERVICE` (RFC 0009): without
    /// it, a missing or `null` `environment` is a decode error (unless
    /// `services` is given, which validation rejects); with it,
    /// at least one of `environment` or `services` must be present
    /// (enforced by validation).
    pub environment: Option<template::Environment>,
    /// RFC 0009 — requires the `SERVICE` extension; same list
    /// constraints as a Job Template's `services`. Their `dependencies`
    /// name only Services of this document and, with `environment:`,
    /// this document's `environment` or one of an Environment Template
    /// attached before it (§1.2 item 6 constraints 4–5).
    pub services: Option<Vec<template::Service>>,
}

impl EnvironmentTemplate {
    pub fn environment(&self) -> Option<&template::Environment>;
    /// Empty when `services` is absent.
    pub fn services(&self) -> &[template::Service];
    /// This document's revision + `extensions` — the profile its own
    /// Environment and Services are evaluated under at submission
    /// (§1.2 item 3: an extension applies to the document that lists
    /// it). Counterpart of `JobTemplate::profile`.
    pub fn profile(&self) -> ModelProfile;
    /// `ValidationContext::from_profile(self.profile())`.
    pub fn default_validation_context(&self) -> ValidationContext;
}
```

### Environments

```rust
pub struct template::Environment {
    pub name: String,
    pub description: Option<Description>,
    /// RFC 0009 `dependencies` (§4 item 8) — requires the `SERVICE`
    /// extension. The Services this Environment lists with the `service`
    /// key, as written; permitted on a `jobEnvironments` entry and an
    /// Environment Template's `environment`, never on a `stepEnvironments`
    /// entry.
    pub dependencies: Option<Vec<StepDependency>>,
    pub script: Option<template::EnvironmentScript>,
    pub variables: Option<HashMap<String, FormatString>>,
    /// RFC 0014 (`ENV_DAEMON`, §4 items 12 to 14) — the Environment's
    /// daemon's named ports, its required health check, and its restart
    /// policy. Permitted only with `onDaemonRun`.
    pub ports: Option<Vec<template::EnvironmentDaemonPort>>,
    pub health_check: Option<template::ServiceHealthCheck>,
    pub restart_policy: Option<template::EnvironmentDaemonRestartPolicy>,
}

impl template::Environment {
    /// The Service names `dependencies` lists with the `service` key, list order.
    pub fn listed_services(&self) -> impl Iterator<Item = &str> + '_;
    /// `dependencies` lists at least one Service.
    pub fn depends_on_service(&self) -> bool;
    /// Any format string references a `Service.*` value.
    pub fn references_service(&self) -> bool;
    /// The script defines `onDaemonRun` (RFC 0014).
    pub fn defines_daemon(&self) -> bool;
    /// The TCP `ports`' names, in order.
    pub fn daemon_tcp_port_names(&self) -> impl Iterator<Item = &str>;
}

/// §4.6.1 — one daemon port; the runtime allocates its number on 127.0.0.1.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub struct template::EnvironmentDaemonPort {
    pub name: String,
    pub protocol: ServicePortProtocol,   // default TCP
}

/// §4.6.2 — a daemon's restart policy; only `maxRestarts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub struct template::EnvironmentDaemonRestartPolicy {
    pub max_restarts: Option<FormatString>,  // >= 0; format string resolved at job creation
}
impl template::EnvironmentDaemonRestartPolicy {
    pub const DEFAULT_MAX_RESTARTS: i64 = 0;   // as ServiceRestartPolicy's
}

pub struct template::EnvironmentScript {
    pub let_bindings: Option<Vec<String>>,
    pub actions: template::EnvironmentActions,
    pub embedded_files: Option<Vec<template::EmbeddedFile>>,
}

pub struct template::EnvironmentActions {
    pub on_enter: Option<template::Action>,
    /// RFC 0008 — require `WRAP_ACTIONS`.
    pub on_wrap_env_enter: Option<template::Action>,
    pub on_wrap_task_run: Option<template::Action>,
    pub on_wrap_env_exit: Option<template::Action>,
    /// RFC 0009 — require both `WRAP_ACTIONS` and `SERVICE`.
    pub on_wrap_service_enter: Option<template::Action>,
    pub on_wrap_service_run: Option<template::Action>,
    pub on_wrap_service_health_check: Option<template::Action>,
    pub on_wrap_service_exit: Option<template::Action>,
    pub on_exit: Option<template::Action>,
    /// RFC 0014 — require `ENV_DAEMON`; the two hooks also `WRAP_ACTIONS`.
    pub on_daemon_run: Option<template::Action>,
    pub on_daemon_health_check: Option<template::Action>,
    pub on_wrap_daemon_run: Option<template::Action>,
    pub on_wrap_daemon_health_check: Option<template::Action>,
}

impl template::EnvironmentActions {
    pub const ON_EXIT_DEFAULT_TIMEOUT_SECONDS: u64 = 300;
    pub const ON_WRAP_SERVICE_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS: u64 = 30;
    pub const ON_DAEMON_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS: u64 = 30;
    /// onExit/onWrapEnvExit/onWrapServiceExit → Some(300);
    /// onWrapServiceHealthCheck, onDaemonHealthCheck, onWrapDaemonHealthCheck
    /// → Some(30); anything else → None.
    pub fn default_timeout_seconds(action_name: &str) -> Option<u64>;
    /// The four RFC 0009 hooks, in lifecycle order.
    pub fn service_wrap_hooks(&self) -> [(&'static str, &Option<template::Action>); 4];
    pub fn has_any_service_wrap_hook(&self) -> bool;
    /// The two RFC 0014 hooks.
    pub fn daemon_wrap_hooks(&self) -> [(&'static str, &Option<template::Action>); 2];
    // Shared helpers (also on job::EnvironmentActions, with the same 13 slots / 9 hooks):
    pub fn named_slots(&self) -> [(&'static str, &Option<template::Action>); 13];
    pub fn iter_named(&self) -> impl Iterator<Item = (&'static str, &template::Action)>;
    pub fn iter_actions(&self) -> impl Iterator<Item = &template::Action>;
    pub fn wrap_hooks(&self) -> [(&'static str, &Option<template::Action>, WrapHookScope); 9];
    pub fn has_any_action(&self) -> bool;
    pub fn has_any_wrap_hook(&self) -> bool;
}

/// The companion template variables a wrap hook exposes beside `WrappedAction.*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum template::WrapHookScope {
    EnvName,   // `WrappedEnv.Name`  — onWrapEnvEnter, onWrapEnvExit
    StepName,  // `WrappedStep.Name` — onWrapTaskRun
    Service,   // `WrappedService.*` — the onWrapService* hooks (RFC 0009)
    Daemon,    // `WrappedEnv.Name`  — the onWrapDaemon* hooks (RFC 0014)
}
```

`template::Environment` also has the ENV_PARAMS fields of §4 items 3–7
(see [template-types.md](template-types.md)).

### `<StepDependency>` with `SERVICE`

`StepDependency` has a `service: Option<String>` key (SERVICE, RFC 0009)
beside `depends_on`, `step` and `environment`, and these methods:

```rust
impl StepDependency {
    /// A `service: name` entry (SERVICE).
    pub fn on_service(name: impl Into<String>) -> Self;
    /// An `environment: name` entry with no `required`, `enableIf`, or
    /// `parameters`.
    pub fn on_environment(name: impl Into<String>) -> Self;
    /// The form of the entry; `None` when it has more than one of
    /// `dependsOn`, `step`, `service`, and `environment`, or none
    /// (rejected by template validation).
    pub fn target(&self) -> Option<DependencyTarget<'_>>;
    pub fn service(&self) -> Option<&str>;
    /// `target().is_some()`.
    pub fn is_well_formed(&self) -> bool;
    /// The entry as written, for messages: "dependsOn: X" | "step: X" |
    /// "service: X" | "environment: X", or every naming key of a
    /// malformed entry ("dependsOn: X, service: Y"), or "{}".
    pub fn describe(&self) -> String;
    /// The `enableIf` as written when it is a literal: `Some(true)` when
    /// absent or `true`, `Some(false)` for `false`, `None` for an expression.
    pub fn literal_enabled(&self) -> Option<bool>;
}



Job creation keeps the Step entries and the `service` entries in
`job::Step::dependencies` (a `step: X` entry becomes `dependsOn: X`), so
`job::StepDependency` has the keys `dependsOn` and `service`.
`ExtensionName` and `Description` are constrained string newtypes
defined in the `template::constrained_strings` submodule (which is
crate-private as a path) but re-exported as `template::ExtensionName`
and `template::Description`. They reach the public surface as field
types on these structs and are nameable directly through the
`template::*` path.

`Description::new(&str) -> Result<Self, ModelError>` checks Template
Schemas §7.2: 1 to 2048 characters, with no Cc control character other than
newline, carriage return, and horizontal tab. It returns
`ModelError::DecodeValidation` otherwise. Deserializing a `Description`
calls it, so decoding a template checks every `<Description>` field. The
field `.0` is public, so a `Description` built as `Description(s)` is not
checked.

`template::is_identifier(s: &str) -> bool` tests the `<Identifier>` pattern
of Template Schemas §7.1, `[A-Za-z_][A-Za-z0-9_]*` (ASCII only), with no
length limit. openjd-sessions uses it to check the Environment parameter
names in the symbol table given to `Session::enter_environment` and `Session::enter_environment_with_output`.

### Services (`SERVICE` extension, RFC 0009)

A Job Template declares its Services in one `services` list. A Step or a Service depends on a
Service by listing `service: <name>` in its `dependencies` (Template Schemas §3.2); each
Service's scope is computed from those lists (`template::service_scope`, below). A
`<StepTemplate>` has no separate Service list.

`template::StepDependency` and `template::DependencyTarget` are above (the
`service` key and `DependencyTarget::Service`); without `SERVICE` the
`service` key is gated, and validation reports an entry with more than one
key or none at the entry.

```rust
/// Helpers over a `dependencies` list (a malformed entry yields nothing).
pub fn template::lists_service(dependencies: Option<&[StepDependency]>, name: &str) -> bool;
pub fn template::listed_service_names(dependencies: Option<&[StepDependency]>) -> impl Iterator<Item = &str>;   // list order
pub fn template::listed_step_names(dependencies: Option<&[StepDependency]>) -> impl Iterator<Item = &str>;      // list order; dependsOn and step
```

The `<Service>` types (Template Schemas §9) are:

```rust
pub struct template::Service {
    pub name: String,
    pub description: Option<Description>,
    pub let_bindings: Option<Vec<String>>,
    /// §9 item 4: the Steps (`dependsOn`) that complete before the Service
    /// starts and the Services (`service`; of the same document, or required)
    /// that are READY before it starts and are stopped after it; and, in a
    /// Job Template's `services` only (ENV_PARAMS), `environment:` entries
    /// requesting Job Environments and supplying their parameters (§3.2,
    /// Template Schemas §9 item 4; `Step.Name` is not in their scope).
    pub dependencies: Option<Vec<template::StepDependency>>,
    pub host_requirements: Option<template::HostRequirements>,
    pub ports: Vec<template::ServicePort>,
    pub health_check: Option<template::ServiceHealthCheck>,
    pub restart_policy: Option<template::ServiceRestartPolicy>,
    pub variables: Option<HashMap<String, FormatString>>,
    pub script: template::ServiceScript,
    /// COLOCATED_SERVICE (RFC 0014, §9 item 11, §9.10), as written; `None`
    /// is `ANY_HOST`. Rejected by template validation without the extension.
    pub placement: Option<template::ServicePlacement>,
}

impl template::Service {
    /// Declared, or the §9.10 default `ANY_HOST`.
    pub fn placement(&self) -> template::ServicePlacement;
    /// Declared, or the §9 default `{ type: TCP_CONNECT }` on every TCP port.
    pub fn health_check(&self) -> ServiceHealthCheck;
    /// Declared, or the §9 default `{ maxRestarts: 0 }` (no `completedTasks`).
    pub fn restart_policy(&self) -> ServiceRestartPolicy;
    pub fn port_names(&self) -> impl Iterator<Item = &str>;
    /// The ports whose `protocol` is TCP — a defaulted TCP_CONNECT's probe set.
    pub fn tcp_port_names(&self) -> impl Iterator<Item = &str>;
}

pub struct template::ServicePort {
    pub name: String,
    /// `<posinteger> | <posintstring>`, modeled like `<Action>.timeout`.
    pub port: Option<FormatString>,
    /// §9.3 item 3; default `TCP`. A literal, not a format string.
    #[serde(default)]
    pub protocol: template::ServicePortProtocol,
}

/// §9.8 — one `externalServices` entry.
pub struct template::ServiceRequirement {
    pub name: String,
    pub ports: Vec<template::ServiceRequirementPort>,
}
impl template::ServiceRequirement {
    pub fn port_names(&self) -> impl Iterator<Item = &str>;
}

/// §9.8.1
pub struct template::ServiceRequirementPort {
    pub name: String,
    #[serde(default)]
    pub protocol: template::ServicePortProtocol,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum template::ServicePortProtocol {
    #[default]
    Tcp,
    Udp,
}

impl template::ServicePortProtocol {
    pub fn as_str(&self) -> &'static str;   // "TCP" | "UDP"
    pub fn is_default(&self) -> bool;       // `== Tcp`, for skip_serializing_if
}
impl Display for template::ServicePortProtocol;  // as_str()

/// §9.10 `<ServicePlacement>` (COLOCATED_SERVICE, RFC 0014). Case-sensitive;
/// any other value is a decode error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum template::ServicePlacement {
    #[default]
    AnyHost,         // one instance on a host the scheduler chooses (RFC 0009)
    WithConsumers,   // a host instance on each Worker Host that runs Tasks of the scope
}

impl template::ServicePlacement {
    pub fn as_str(&self) -> &'static str;   // "ANY_HOST" | "WITH_CONSUMERS"
    pub fn is_default(&self) -> bool;       // `== AnyHost`, for skip_serializing_if
}
impl Display for template::ServicePlacement;  // as_str()

/// Discriminated on `type`; the numeric fields are `@fmtstring`. STDOUT has
/// no `readiness_interval_seconds` (rejected as an unknown field). Also an
/// Environment daemon's `healthCheck` (RFC 0014). Derives `Serialize`,
/// `PartialEq`, `Eq` and `Hash` too, omitting absent fields, so that
/// `job::Environment` carries it.
pub enum template::ServiceHealthCheck {
    TcpConnect {
        ports: Option<Vec<String>>,
        readiness_interval_seconds: Option<FormatString>,
        readiness_timeout_seconds: Option<FormatString>,
        health_interval_seconds: Option<FormatString>,
        failure_threshold: Option<FormatString>,
    },
    Command {
        readiness_interval_seconds: Option<FormatString>,
        readiness_timeout_seconds: Option<FormatString>,
        health_interval_seconds: Option<FormatString>,
        failure_threshold: Option<FormatString>,
    },
    Stdout {
        readiness_timeout_seconds: Option<FormatString>,
        health_interval_seconds: Option<FormatString>,
        failure_threshold: Option<FormatString>,
    },
}

/// `["readinessIntervalSeconds", "readinessTimeoutSeconds", "healthIntervalSeconds", "failureThreshold"]`
pub const template::SERVICE_HEALTH_CHECK_NUMERIC_FIELDS: [&str; 4];

impl template::ServiceHealthCheck {
    pub const DEFAULT_TCP_CONNECT_READINESS_INTERVAL_SECONDS: u64 = 1;
    pub const DEFAULT_COMMAND_READINESS_INTERVAL_SECONDS: u64 = 5;
    pub const DEFAULT_READY_TIMEOUT_SECONDS: u64 = 300;
    pub const DEFAULT_HEALTH_INTERVAL_SECONDS: u64 = 30;
    pub const DEFAULT_FAILURE_THRESHOLD: u64 = 3;
    pub fn type_name(&self) -> &'static str;
    pub fn readiness_interval_seconds(&self) -> Option<&FormatString>;  // None for STDOUT
    pub fn readiness_timeout_seconds(&self) -> Option<&FormatString>;
    pub fn health_interval_seconds(&self) -> Option<&FormatString>;
    pub fn failure_threshold(&self) -> Option<&FormatString>;
    /// The four fields, named, in SERVICE_HEALTH_CHECK_NUMERIC_FIELDS order.
    pub fn numeric_fields(&self) -> [(&'static str, Option<&FormatString>); 4];
}
impl Default for template::ServiceHealthCheck;  // TcpConnect with every field None
/// Hand-written, with serde's messages. An unknown `type` is raised at
/// `type`; a field's value error at the health check as `<field>: <message>`
/// (`ports[i]: <message>` for an entry), which the template decoders place
/// at the field (`healthCheck -> readinessTimeoutSeconds`).
impl<'de> Deserialize<'de> for template::ServiceHealthCheck;

#[derive(Default)]
pub struct template::ServiceRestartPolicy {
    pub max_restarts: Option<FormatString>,
    pub completed_tasks: Option<CompletedTasksPolicy>,
}

impl template::ServiceRestartPolicy {
    pub const DEFAULT_MAX_RESTARTS: i64 = 0;
    // `completed_tasks` has no default: required when `maxRestarts` > 0 (§9.5 item 2).
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum template::CompletedTasksPolicy {
    Keep,
    Rerun,
}

impl template::CompletedTasksPolicy {
    pub fn as_str(&self) -> &'static str;
}

pub struct template::ServiceScript {
    pub let_bindings: Option<Vec<String>>,
    pub actions: template::ServiceActions,
    pub embedded_files: Option<Vec<template::EmbeddedFile>>,
}

pub struct template::ServiceActions {
    pub on_enter: Option<template::Action>,
    pub on_run: template::Action,
    pub on_health_check: Option<template::Action>,
    pub on_exit: Option<template::Action>,
}

impl template::ServiceActions {
    pub const ON_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS: u64 = 30;
    pub const ON_EXIT_DEFAULT_TIMEOUT_SECONDS: u64 = 300;
    /// onEnter/onRun → None; onHealthCheck → Some(30); onExit → Some(300).
    pub fn default_timeout_seconds(action_name: &str) -> Option<u64>;
    pub fn named_slots(&self) -> [(&'static str, Option<&template::Action>); 4];
    pub fn iter_named(&self) -> impl Iterator<Item = (&'static str, &template::Action)>;
    pub fn iter_actions(&self) -> impl Iterator<Item = &template::Action>;
}
```

All derive `Debug, Clone, Deserialize` with `#[serde(rename_all = "camelCase",
deny_unknown_fields)]`. The `job::*` counterparts are described under "Job Types".

#### Service scope (`template::service_scope`, Template Schemas §9.1)

```rust
pub mod template::service_scope;   // every item below except the reference-extraction functions is also re-exported from `template`

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ServiceScope {
    AllSteps,                              // {"kind":"allSteps"}
    Steps { steps: BTreeSet<String> },     // {"kind":"steps","steps":["A","B"]}
}
impl ServiceScope {
    pub fn steps<I, S>(names: I) -> Self where I: IntoIterator<Item = S>, S: Into<String>;
    pub fn all_steps_default() -> Self;    // the serde default
    pub fn is_all_steps(&self) -> bool;
    pub fn contains(&self, step: &str) -> bool;
    pub fn step_names(&self) -> Option<&BTreeSet<String>>;
}
impl Display for ServiceScope;             // "every Step" | "Step A" | "Steps A, B" | "no Step" (empty)

/// Whether an entity's Sessions enter a Job Environment, as known at template
/// validation (Template Schemas §4 item 8, §7.6 rule 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Entrance {
    Enters,         // every enableIf it depends on is known to be `true` (§7.6 rule 5), and the
                    // Environment has no exclusiveGroup
    DoesNotEnter,
    NotKnown,       // an enableIf it depends on is not known, or the Environment has an
                    // exclusiveGroup (an attached member may supersede it): decided at job creation
}
impl Entrance {
    pub fn may_enter(self) -> bool;            // != DoesNotEnter
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entrances {
    pub steps: Vec<Vec<Entrance>>,     // steps[i][e]: Step i, jobEnvironments entry e
    pub services: Vec<Vec<Entrance>>,  // services[k][e]: Service k of jt.services, entry e
}
/// Every entrance of a Job Template, as template validation knows it in the
/// document's own context: from each Environment's `activation`, what its own
/// `enableIf` is known to be, and what the entity's `environment:` entry for
/// it is known to be (§7.6 rule 5), then the `exclusiveGroup` rule. Steps and
/// Services get the same rule. A grouped Environment is never `Enters`, since
/// an attached Environment of its group may come first and supersede it.
impl Entrances {
    pub fn of(jt: &JobTemplate) -> Self;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedServiceScope {
    pub name: String,
    pub scope: ServiceScope,                   // Steps known at template validation; job creation computes the final scope where an enableIf not known (§7.6 rule 5) decides more
    pub possibly_used: bool,                   // false when no Step can be in the scope, whatever every enableIf resolves to (rule 4)
    pub depends_on_services: BTreeSet<String>, // inline Services it lists with `service`; sorted; excludes itself, required and undeclared names
    pub depends_on_steps: Vec<String>,         // Steps it lists, list order; undeclared names kept
    pub dependent_steps: Vec<String>,          // Steps listing it (rule 1), template order
    pub dependent_services: Vec<String>,       // Services listing it (rule 2), template order
    pub listing_environments: Vec<String>,     // jobEnvironments entries listing it (rule 3), template order
    pub listed_by_job_environment: bool,       // a jobEnvironments entry every Step is known to enter lists it (rule 3)
}
impl ComputedServiceScope {
    pub fn is_unused(&self) -> bool;           // !possibly_used (rule 4)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServiceScopes { /* by name, plus each externalServices entry's scope */ }
impl ServiceScopes {
    pub fn get(&self, name: &str) -> Option<&ComputedServiceScope>;
    pub fn iter(&self) -> impl Iterator<Item = &ComputedServiceScope>;
    pub fn scope_of(&self, name: &str) -> ServiceScope;   // empty `Steps {}` for an undeclared name
    /// The scope each `externalServices` entry confers on the attached
    /// Service it is matched to, by the §9.1 rules applied to the required
    /// name (rules 1–3, rule 3 over the Steps whose Sessions enter a listing
    /// Job Environment), as known at template validation; an entry nothing
    /// lists has an empty scope, which validation rejects (rule 4).
    pub fn required_service_scopes(&self) -> BTreeMap<String, ServiceScope>;
    /// Some Step can be in the scope of the `externalServices` entry `name`.
    pub fn requirement_possibly_used(&self, name: &str) -> bool;
}

/// How entering an Environment closed a cycle: the Sessions of `from`
/// (`Step X` / `Service X`) enter `environment`, which lists `service`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleViaEnvironment {
    pub from: String,
    pub environment: String,   // `Job Environment 'E'`, or `Environment 'E'` in an Environment Template
    pub service: String,
}

/// A cycle in the Step/Service dependency graph (§3.2 constraint 12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDependencyCycle {
    pub path: Vec<String>,                          // ["Step Use", "Service Indexer", "Step Use"]
    pub via_environment: Option<CycleViaEnvironment>, // the first edge that entering an Environment added
}
impl Display for ServiceDependencyCycle;   // "dependencies contain a cycle: Step Use -> Service Indexer -> Step Use." (+ the Environment clause; for `X -> X`, that the Service would wait for itself, with the remedies); the fields and the message name each Service by its whole name

/// Scopes of every inline Service (rules 1–3), or the first known cycle among
/// the `dependsOn`/`step`/`service` edges plus an edge from each Step and each
/// Service whose Sessions enter a Job Environment to each Service it lists (a
/// Service whose Sessions enter an Environment that lists it, by its
/// `activation` or through its own `environment:` entry, is the edge `X -> X`).
/// An edge that depends on an `enableIf` not known (§7.6 rule 5) or an `exclusiveGroup` is
/// left to job creation. `service` entries naming an `externalServices` entry
/// are not edges.
pub fn compute_service_scopes(jt: &JobTemplate) -> Result<ServiceScopes, ServiceDependencyCycle>;
/// A cycle among an Environment Template's Services: their `service` entries
/// plus an edge from each Service known to enter the document's `environment`
/// (by its `activation` and the Service's entry for it, as a Step's) to each
/// Service it lists.
pub fn environment_template_service_cycle(et: &EnvironmentTemplate) -> Option<ServiceDependencyCycle>;
/// The Services of `services` that `dependencies` lists with the `service` key,
/// in declaration order — those whose `Service.<name>.<port>.port` /
/// `.connectAddress` the listing Step, Service, or Environment may reference.
pub fn listed_services<'a>(
    dependencies: Option<&'a [StepDependency]>,
    services: &'a [template::Service],
) -> impl Iterator<Item = &'a template::Service> + Clone + 'a;
/// The `externalServices` entries that `dependencies` lists with the `service` key,
/// in declaration order — the required Services whose `port` / `connectAddress`
/// the listing Step, Service, or Job Environment may reference (§9.8 item 2).
/// Listing one makes its values visible and puts the lister in the matched
/// Service's scope, as for an inline Service (`ServiceScopes::required_service_scopes`).
pub fn listed_requirements<'a>(
    dependencies: Option<&'a [StepDependency]>,
    requirements: &'a [template::ServiceRequirement],
) -> impl Iterator<Item = &'a template::ServiceRequirement> + Clone + 'a;
/// Reference extraction: not dependency edges. Used for the diagnostic naming
/// the missing `service: <name>` entry. Reachable only through
/// `template::service_scope::*`.
pub fn step_references(step: &template::StepTemplate) -> BTreeSet<String>;
pub fn environment_references(env: &template::Environment) -> BTreeSet<String>;
pub fn environment_references_service(env: &template::Environment) -> bool;
pub fn service_references(svc: &template::Service) -> BTreeSet<String>;
```

`template::Environment` gains `listed_services()`, `depends_on_service()` and
`references_service()`. It has no `runScope`: that property is unknown (a decode error
whose hint points at `activation`, `enableIf` and `environment:` entries), and which
Sessions enter a Job Environment is known at template validation from `Entrances::of`
(one rule for Task and Service Sessions, Template Schemas §4 item 8). A Step
Environment is entered only by its Step's Task Sessions.

### Job Parameter Definitions

```rust
/// Discriminated enum over every parameter type the spec allows. The
/// variants in CamelCase upper case reflect the spec's
/// UPPER_SNAKE_CASE `type` discriminator verbatim.
pub enum JobParameterDefinition {
    STRING(JobStringParameterDefinition),
    INT(JobIntParameterDefinition),
    FLOAT(JobFloatParameterDefinition),
    PATH(JobPathParameterDefinition),
    BOOL(JobBoolParameterDefinition),           // EXPR extension
    RANGE_EXPR(JobRangeExprParameterDefinition), // EXPR extension
    LIST_STRING(JobListStringParameterDefinition), // EXPR extension
    LIST_PATH(JobListPathParameterDefinition),   // EXPR extension
    LIST_INT(JobListIntParameterDefinition),     // EXPR extension
    LIST_FLOAT(JobListFloatParameterDefinition), // EXPR extension
    LIST_BOOL(JobListBoolParameterDefinition),   // EXPR extension
    LIST_LIST_INT(JobListListIntParameterDefinition), // EXPR extension
}
```

The inner struct types are reachable via the `template::*` path
(e.g. `openjd_model::template::JobStringParameterDefinition`).
Callers can pattern-match on the enum variants to read
per-variant fields directly:

```rust
use openjd_model::template::JobParameterDefinition;
match def {
    JobParameterDefinition::INT(p) => {
        let _name: &str = p.name.as_str();
        let _default: Option<i64> = p.default.as_ref().map(|f| f.0);
        let _min: Option<i64> = p.min_value.as_ref().map(|f| f.0);
    }
    _ => {}
}
```

Convenience accessors on the enum itself (used by the resolver
and by callers that don't need per-variant fields):

```rust
impl JobParameterDefinition {
    pub fn job_param_type(&self) -> JobParameterType;
    pub fn name(&self) -> &str;
    pub fn description(&self) -> Option<&str>;
    pub fn type_name(&self) -> &str;
    pub fn path_properties(&self) -> (Option<ObjectType>, Option<DataFlow>);
    /// The default as text job creation parses: the value for a scalar, JSON for a list.
    /// A LIST[FLOAT] item written as a numeric string is a JSON string holding its
    /// spelling (`[1.5,"2.50"]`), a number item a JSON number. Also what
    /// `MergedParameterDefinition::default` holds.
    pub fn default_value(&self) -> Option<String>;

    // Numeric constraints — None if not set on this definition or not
    // applicable to the parameter type.
    pub fn min_value_i64(&self) -> Option<i64>;
    pub fn max_value_i64(&self) -> Option<i64>;
    pub fn min_value_f64(&self) -> Option<f64>;
    pub fn max_value_f64(&self) -> Option<f64>;

    // Length constraints (STRING / LIST_*).
    pub fn min_length(&self) -> Option<usize>;
    pub fn max_length(&self) -> Option<usize>;

    // Allowed-values (STRING / INT / FLOAT).
    pub fn allowed_values_i64(&self) -> Option<Vec<i64>>;
    pub fn allowed_values_f64(&self) -> Option<Vec<f64>>;
    pub fn allowed_values_strings(&self) -> Option<Vec<String>>;

    /// Validate an ExprValue against this definition's own constraints.
    /// `preprocess_job_parameters` and `create_job` do not call it: they check
    /// the merged definition (`MergedParameterDefinition::check_constraints`).
    /// For INT and FLOAT a `String` value is parsed as an `<intstring>` or
    /// `<floatstring>`, ignoring white space around the number (Template
    /// Schemas §7.5).
    pub fn check_constraints(&self, value: &openjd_expr::ExprValue) -> Result<(), String>;
}
```

### Task Parameter Definitions

```rust
/// Discriminated enum on `type`. Again, variant names mirror the spec's
/// UPPER_SNAKE_CASE strings verbatim.
pub enum TaskParameterDefinition {
    INT(IntTaskParameterDefinition),
    FLOAT(FloatTaskParameterDefinition),
    STRING(StringTaskParameterDefinition),
    PATH(PathTaskParameterDefinition),
    CHUNK_INT(ChunkIntTaskParameterDefinition), // TASK_CHUNKING extension
}

impl TaskParameterDefinition {
    pub fn task_param_type(&self) -> TaskParameterType;
    pub fn name(&self) -> &str;
}
```

### Per-variant `TaskParameterDefinition` types

Each `TaskParameterDefinition` variant wraps a struct with a `name`
and a typed `range` (and, for `CHUNK_INT`, a `chunks` payload):

```rust
pub struct IntTaskParameterDefinition {
    pub name: Identifier,
    pub range: IntRange,
}
pub struct FloatTaskParameterDefinition {
    pub name: Identifier,
    pub range: FloatRange,
}
pub struct StringTaskParameterDefinition {
    pub name: Identifier,
    pub range: StringRange,
}
pub struct PathTaskParameterDefinition {
    pub name: Identifier,
    pub range: StringRange,
}
pub struct ChunkIntTaskParameterDefinition {
    pub name: Identifier,
    pub range: IntRange,
    pub chunks: ChunksDefinition,
}
```

### Range + Parameter-Space Shape Types

These appear as fields on the `TaskParameterDefinition::*` variants:

```rust
pub enum IntRange {
    List(Vec<IntOrFormatString>), // an <IntRangeList>: integers and format strings
    Expression(FormatString),     // a range expression string to evaluate
}

pub enum StringRange {
    List(Vec<FormatString>),
    Expression(FormatString),
}

pub enum FloatRange {
    List(Vec<FloatRangeItem>),
    Expression(FormatString),
}

pub enum FloatRangeItem {
    Float(f64),
    FormatString(FormatString),
}

pub enum IntOrFormatString {
    Int(i64),
    FormatString(FormatString),
}

pub struct ChunksDefinition {
    pub default_task_count: IntOrFormatString,
    pub target_runtime_seconds: Option<IntOrFormatString>,
    pub range_constraint: RangeConstraint,
}

pub enum RangeConstraint {
    Contiguous,
    Noncontiguous,
}

pub struct StepParameterSpaceDefinition {
    pub task_parameter_definitions: Vec<TaskParameterDefinition>,
    pub combination: Option<String>,
}
```

The `Expression` form of `StringRange` and `FloatRange` is the whole-field
`<ListExpressionString>` of Expression Language §1.3.12. A template that
does not declare EXPR and uses it fails to decode, with `A range expression
(format string) requires the EXPR extension.` at the `range` path.

`IntOrFormatString` is an integer or a format string. It is the element
type of `IntRange::List` (Template Schemas §3.4.1.1 `<IntRangeList>`, used
by both `INT` and `CHUNK[INT]`) and the type of the two `ChunksDefinition`
count fields. A JSON integer, an integer-valued float, or a string that
parses as a base-10 integer (surrounding whitespace allowed) decodes to
`Int`, when the number is inside the 64-bit signed range; one outside it
fails to decode, in both forms, rather than being saturated (`Cannot convert
'9223372036854775808' to int: number too large to fit in target type`; see
[parameters.md](parameters.md#integers-are-64-bit)). A string containing `{{` decodes to `FormatString`, which is
resolved at job creation, or fails to decode when it is not a valid
format string. Decoding also fails for any other string, a non-integral
float, a boolean, `null`, an array or an object. `as_i64()` returns the integer of
an `Int`, or `None` for a `FormatString`.

`FlexInt` and `FlexFloat` are coercion-permissive newtypes around
`i64` and `f64` respectively — they accept either a JSON number or
a JSON string that parses as a number. `FlexInt` reads a number the way
`IntOrFormatString` does: an integer-valued float is accepted, and a number
or numeric string outside the 64-bit signed range fails to decode. Each has a `.0` field
holding the inner primitive value:

```rust
pub struct FlexInt(pub i64);
pub struct FlexFloat(pub f64);
```

### `userInterface` types

Each `JobParameterDefinition` variant exposes an optional
`user_interface` field carrying a typed UI hint struct. All variants
share three common fields (`control: Option<String>`,
`label: Option<String>`, `group_label: Option<String>`); some
variants add type-specific extras:

```rust
pub struct StringUserInterface {       /* common only */ }
pub struct IntUserInterface {          /* + single_step_delta: Option<FlexInt> */ }
pub struct FloatUserInterface {        /* + decimals: Option<FlexInt>, single_step_delta: Option<FlexFloat> */ }
pub struct PathUserInterface {         /* + file_filters: Option<Vec<FileFilter>>, file_filter_default: Option<FileFilter> */ }
pub struct BoolUserInterface {         /* common only */ }
pub struct RangeExprUserInterface {    /* common only */ }
pub struct ListSimpleUserInterface {   /* common only — used by LIST[STRING], LIST[BOOL] */ }
pub struct ListPathUserInterface {     /* + file_filters, file_filter_default (same as PathUserInterface) */ }
pub struct ListIntUserInterface {      /* + single_step_delta: Option<FlexInt> */ }
pub struct ListFloatUserInterface {    /* + decimals, single_step_delta (same as FloatUserInterface) */ }
pub struct HiddenOnlyUserInterface {   /* common only — used by LIST[LIST[INT]] */ }

pub struct FileFilter {
    pub label: String,
    pub patterns: Vec<String>,
}
```

The `control` field, when present, is one of `LINE_EDIT`,
`MULTILINE_EDIT`, `DROPDOWN_LIST`, `CHECK_BOX`, `HIDDEN`, or other
string values per the spec; the model preserves it as a free-form
`Option<String>` and leaves enforcement to consumers.

## Instantiated Job Types

These types, re-exported via the `job::` path, are the output of
[`create_job`]. They have no `FormatString` fields at the template-scope
level — all template-scope strings have been resolved to concrete values.
Session- and task-scope strings (in `script.actions`, `variables`,
embedded file contents, etc.) remain as [`FormatString`] for the session
runtime to resolve when worker state is available.

All types below implement `Debug`, `Clone`, `PartialEq`, and `Hash`
with the invariant `a == b ⇒ hash(a) == hash(b)`. Equality is
structural on the *created job*, not the source template: derived
state such as `resolved_symtab` participates, and since its transport
format preserves original float literals, jobs created from `1.0` vs
`1.00` parameter values compare unequal. Map-typed fields (`IndexMap`,
`HashMap`) compare order-insensitively and hash as key-sorted entries.
`f64` fields hash via `to_bits()` after normalizing `-0.0` to `0.0`,
consistent with `-0.0 == 0.0`. Types whose (transitive) fields include
`f64` — `Job`, `Step`, `Service`, `StepParameterSpace`, `TaskParameter`,
`HostRequirements`, `AmountRequirement` — implement `PartialEq` but
not `Eq`; the rest also implement `Eq`. `Job` implements `Serialize`;
every other type here implements `Serialize` and `Deserialize`.

```rust
pub use template::{
    CompletedTasksPolicy, DependencyTarget, EnvironmentDaemonPort, EnvironmentDaemonRestartPolicy,
    ServicePlacement, ServicePortProtocol, ServiceScope, StepKey,
};   // re-exported as job::*

pub struct job::Job {
    pub name: String,
    pub description: Option<String>,
    pub extensions: Option<Vec<ModelExtension>>,
    pub parameters: IndexMap<String, JobParameter>,
    pub steps: Vec<Step>,
    pub job_environments: Option<Vec<Environment>>,
    /// The document declaring each `job_environments` entry, index for
    /// index: `None` with no Environment Template attached (every entry is
    /// the Job Template's). Serde: skipped when `None`.
    pub job_environment_documents: Option<Vec<Document>>,
    /// RFC 0009 `services`, each with its computed scope; external Services
    /// first in the combined Job. Omitted from JSON when `None`.
    pub services: Option<Vec<Service>>,
    /// RFC 0009 `externalServices`. Omitted from JSON when `None`.
    pub external_services: Option<Vec<ServiceRequirement>>,
}

impl job::Job {
    /// True when `extensions` contains `extension`.
    pub fn has_extension(&self, extension: ModelExtension) -> bool;
    /// `has_extension(ModelExtension::Service)`: only such a Job has
    /// `service` dependency entries, `services` or `external_services`.
    pub fn service_active(&self) -> bool;
}

// `parameters` order: the entries `create_job` was given for the job
// template's parameters, in definition order, then any other entry (such
// as one an environment template contributes) in byte-wise name order.

impl job::Job {
    /// The Job Environments (the Environments of the Job: the attached ones,
    /// then the `jobEnvironments` entries) `step` (one of `steps`) enters: every one, in
    /// `job_environments` order, each named by its entry of
    /// `job_environment_documents` (the Job Template when that is `None`),
    /// when its `environment_statuses` is `None`, else its `Entered` rows of a scope other than `Step`, in the
    /// statuses' order (which is `job_environments` order for a created
    /// Job), read as written.
    #[must_use] pub fn entered_job_environments(&self, step: &job::Step) -> Vec<EnvironmentRef>;
    /// The Job Environments `service` (one of `services`) enters, read from
    /// its `environment_statuses` as `entered_job_environments` reads a
    /// Step's (RFC 0009). A created Service always has statuses.
    #[must_use] pub fn service_entered_job_environments(&self, service: &job::Service) -> Vec<EnvironmentRef>;
}

pub struct job::JobParameter {
    pub name: String,
    pub param_type: JobParameterType,
    pub value: openjd_expr::ExprValue,
}

pub struct job::Step {
    pub name: String,
    pub description: Option<String>,
    pub script: StepScript,
    /// The Step Environments its Sessions enter: one whose own `enableIf` is
    /// `false` for the Step is left out, and `None` when none remain.
    pub step_environments: Option<Vec<Environment>>,
    pub parameter_space: Option<StepParameterSpace>,
    /// Its own resolved requirements, or, when an Environment of the Job it
    /// enters has requirements (from a document that lists `ENV_PARAMS`), its
    /// combined host requirements (§3.3.3); `None` when every one was
    /// discarded (each from a document that lists `ENV_PARAMS`).
    pub host_requirements: Option<HostRequirements>,
    pub dependencies: Option<Vec<StepDependency>>,
    /// The step-scope symbols (non-PATH `Param.*`, `RawParam.*`, `Job.Name`,
    /// `Job.EnvNames`, `Step.Name`, step-level `let` bindings) that the `let` bindings and
    /// host-side format strings of the Step, its script and its Step Environments reference,
    /// plus `RawParam.X` for each referenced PATH `Param.X`, in JSON transport format. The
    /// session deserializes this with `PathFormat::host()` and layers Session.* and Task.*
    /// values on top at runtime; it is the full symbol table of every Task of the Step.
    /// Serde: required, a JSON array.
    pub resolved_symtab: SerializedSymbolTable,
    /// The Step's effective values (§3.2.2), one entry per entered
    /// Environment of the Job that declares parameters. Serde: default, skipped when
    /// `None`.
    pub environment_parameters: Option<Vec<EnvironmentParameterValues>>,
    /// What job creation decided about each Environment the Step
    /// considered; `Some` exactly when the Job Template or an attached
    /// Environment Template lists `ENV_PARAMS`.
    /// The only record of the Environments of the Job the Step enters. Serde:
    /// `environmentStatuses`, default, skipped when `None`.
    pub environment_statuses: Option<StepEnvironmentStatuses>,
    /// The host requirements that resolved to nothing and were discarded
    /// (§3.3): the Step's own, then each entered Environment of the Job's. Serde:
    /// `discardedHostRequirements`, default, skipped when empty.
    pub discarded_host_requirements: Vec<DiscardedHostRequirement>,
}

impl job::Step {
    /// Whether the Step's Sessions enter the Job Environment (Environment of
    /// the Job) `name` of `document`: always when `environment_statuses` is `None`, else when
    /// it has an `Entered` row for it of a scope other than `Step`.
    #[must_use] pub fn enters_job_environment(&self, document: &Document, name: &str) -> bool;
    /// The Step's `environment_parameters` entry for that Environment, if any.
    #[must_use] pub fn environment_parameters_for(&self, document: &Document, name: &str)
        -> Option<&EnvironmentParameterValues>;
    /// Both Steps' `environment_statuses` are `None`, or both are `Some`
    /// with equal `Entered` rows of a scope other than `Step`, in order.
    #[must_use] pub fn enters_same_job_environments(&self, other: &job::Step) -> bool;
    /// §3.2.2 equality of the two Steps' effective values, matched by
    /// (document, environment).
    #[must_use] pub fn environment_parameters_equal(&self, other: &job::Step) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum job::Document {
    #[default]
    JobTemplate,
    EnvironmentTemplate { index: usize, label: Option<String> }, // label skipped when None
}
impl std::fmt::Display for job::Document; // JobTemplate | <label> | EnvironmentTemplate[i]

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::EnvironmentParameterValues {
    pub document: Document,
    pub environment: String,
    pub values: SerializedSymbolTable, // one entry per parameter, keyed by name
}
impl job::EnvironmentParameterValues {
    /// §3.2.2 equality of `values`, ignoring `document` and `environment`.
    #[must_use] pub fn values_equal(&self, other: &job::EnvironmentParameterValues) -> bool;
    /// The symbol table a Session enters the Environment with (§4.5): `base`
    /// (normally the Environment's `resolved_symtab`, which carries its
    /// other symbols; the Session builds none of them) without its
    /// `Env.Param.*` / `Env.RawParam.*` entries, plus `Env.RawParam.<name>`
    /// for every value and `Env.Param.<name>` for every value that is not
    /// a PATH or LIST[PATH], in name order. A PATH value is a `string` and
    /// a LIST[PATH] value a `list[string]`, under `Env.RawParam` only; the
    /// Session binds their `Env.Param`, path-mapped. Errors when `values`
    /// does not read (`SerializedSymbolTable::entries`), `base` is not an
    /// array, or the result has more than `MAX_SYMBOL_TABLE_ENTRIES` entries
    /// (base's kept entries counted before any is copied, each added entry
    /// as it is added). Writes, in transport form,
    /// what `bind_environment_parameter` binds with no `map_path`.
    pub fn environment_symbol_table(&self, base: &SerializedSymbolTable)
        -> Result<SerializedSymbolTable, SerializedSymbolTableError>;
}
/// Whether `name` starts `Env.Param.` or `Env.RawParam.`: the names
/// `environment_symbol_table` writes and a Session takes an Environment's values from.
#[must_use] pub fn job::is_environment_parameter_symbol(name: &str) -> bool;

/// Bind one Environment parameter's value as `Env.RawParam.<name>` and
/// `Env.Param.<name>` (§7.3.1). Job creation binds an Environment's own
/// `enableIf` values with it, and a Session that binds a Step's effective
/// values should use it too. A `path` or `list[path]` value is bound raw as
/// its unmapped string (or list of strings) and, when `map_path` is given,
/// as `Env.Param` with each path mapped (`map_path` must return a `path`); with `map_path` `None` no
/// `Env.Param` is bound. Any other value is bound unchanged under both
/// names, with the types template validation gives them. A symbol that
/// cannot be set is reported through `error` as `cannot bind '<key>': ...`;
/// an error of `map_path` is returned as it is. On an error,
/// `Env.RawParam.<name>` may already be bound.
pub fn job::bind_environment_parameter<E>(
    symtab: &mut SymbolTable,
    name: &str,
    value: &ExprValue,
    map_path: Option<job::MapPath<'_, E>>,
    error: impl Fn(String) -> E,
) -> Result<(), E>;
/// Maps one unmapped path string to its mapped `path` value.
pub type job::MapPath<'a, E> = &'a mut dyn FnMut(&str) -> Result<ExprValue, E>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::EnvironmentRef {
    pub document: Document,
    pub environment: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::StepEnvironmentStatuses {
    /// The Environments the Step considered; job creation lists them in the
    /// Job's Environment order, and a decoded Step's are read as written.
    pub environments: Vec<StepEnvironmentStatus>,
    /// The Step's enabled `required: false` entries that named no
    /// Environment, in the Step template's `dependencies` order; each has
    /// no effect.
    /// Serde: default, skipped when empty.
    pub optional_entries_not_found: Vec<OptionalEntryNotFound>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::StepEnvironmentStatus {
    pub document: Document,
    pub environment: String,
    pub scope: EnvironmentScope,
    pub status: EnvironmentStatus,
    /// The Environment's `exclusiveGroup`, whatever its status (none for an
    /// `ALWAYS` one or one from a document that does not list `ENV_PARAMS`,
    /// whose group has no effect; the first's for an entry named like an
    /// earlier one).
    /// Serde: default, skipped when `None`.
    pub exclusive_group: Option<String>,
    /// For a `Superseded` row, the member of its group the Step enters.
    /// Serde: default, skipped when `None`.
    pub superseded_by: Option<SupersedingEnvironment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::SupersedingEnvironment {
    pub document: Document,
    pub environment: String,
    pub scope: EnvironmentScope,                // job creation writes `Attached` or `Job`
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum job::EnvironmentScope { Attached, Job, Step } // "ATTACHED", "JOB", "STEP"; no fallback

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum job::EnvironmentStatus {
    Entered,                                     // "ENTERED"
    Declined,                                    // "DECLINED"
    Disabled,                                    // "DISABLED"
    Superseded,                                  // "SUPERSEDED"
    NotKnown,                                    // "NOT_KNOWN"; only before job creation
    #[serde(other, skip_serializing)]
    Unrecognized,                                // any other variant name; serializing fails
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::OptionalEntryNotFound {
    pub step_template_dependency_index: usize, // 0-based, in the Step (or, for a Service, the Service) template's `dependencies`
    pub environment: String,                   // the name the entry gives
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::DiscardedHostRequirement {
    /// The Environment of the Job whose `hostRequirements` held it; `None`
    /// for the Step's own. Serde: default, skipped when `None`.
    pub environment: Option<EnvironmentRef>,
    pub kind: HostRequirementKind,
    pub name: String,                          // its resolved capability name
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum job::HostRequirementKind { Amount, Attribute } // "AMOUNT", "ATTRIBUTE"

```

A Step *considers* every `ALWAYS` and `BY_DEFAULT` Environment of the Job,
every `ON_REQUEST` one an enabled entry of the Step requests, and each of its
Step Environments. Job creation lists them in
`StepEnvironmentStatuses::environments` with `scope` `Attached` (an attached
Environment Template's, whose `document` is `EnvironmentTemplate`), then
`Job`, then `Step`, each with one status:

| `EnvironmentStatus` | Meaning |
|---|---|
| `Entered` | Job creation decided the Step's Sessions enter it. For a row of a scope other than `Step`, the only status whose Environment is entered. |
| `Declined` | A `BY_DEFAULT` Environment that a disabled entry of the Step declines (§3.2 item 3.2). |
| `Disabled` | Its own `enableIf` is `false` for the Step (§4 item 6). A Step Environment with it is not in `job::Step::step_environments`. |
| `Superseded` | An earlier Environment of its `exclusiveGroup`, attached or a `jobEnvironments` entry, remains in the Step's set (§4 item 7); `superseded_by` names it. |
| `NotKnown` | Only from `known_environment_statuses` and `known_service_environment_statuses`, never from job creation: decided when the Job is created, by an `enableIf` not known before then, or the Step or Service has an error from §7.4.1 steps 2–4. |
| `Unrecognized` | A status this version does not know, read from JSON a later version wrote; for a row of a scope other than `Step`, the Environment is not entered. Job creation never writes it. |

`Entered` is the only status whose Environment is entered. The `Entered`
items of a scope other than `Step` are the Environments of the Job
`job::Job::entered_job_environments` lists. The Step Environments a Session
enters are `job::Step::step_environments`; job creation gives each a `Step`
row that is `Entered`, and a Step Environment it disabled a `Disabled` row. An unknown `scope` or `document` kind rejects the
Step, so a reader that does not know `ATTACHED` rejects a Step with attached
rows. A Job none of whose documents lists `ENV_PARAMS` gets `None`: every
Environment behaves as `ALWAYS`, and a disabled entry in a template built in
code has no effect (§4 item 4). `known_environment_statuses` gives the same
rows for every Step whatever the documents list, including an `ON_REQUEST`
Environment a Step may request, and `superseded_by` only where the winner is
certain.

The ENV_PARAMS fields of `job::Step`, `job::Document`, the value transport
form, and §3.2.2 equality are described in
[job-types.md](job-types.md#environment-parameter-values-env_params),
[job-types.md](job-types.md#environment-statuses-env_params) and
[job-types.md](job-types.md#discarded-host-requirements-env_params), and how job
creation decides them in [job-creation.md](job-creation.md#the-result).

```rust
pub struct job::StepScript {
    pub let_bindings: Option<Vec<String>>,
    pub actions: StepActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

pub struct job::StepActions {
    pub on_run: Action,
}

pub struct job::Action {
    pub command: FormatString,
    pub args: Option<Vec<FormatString>>,
    pub timeout: Option<FormatString>,
    pub cancelation: Option<CancelationMode>,
}

pub struct job::Environment {
    pub name: String,
    pub description: Option<String>,
    /// RFC 0009 `dependencies`: the Services this Environment lists with the
    /// `service` key, as written (a Job Environment's or an attached
    /// Environment Template's `environment`'s; never a Step Environment's).
    /// Omitted from JSON when `None`.
    pub dependencies: Option<Vec<StepDependency>>,
    pub script: Option<EnvironmentScript>,
    pub variables: Option<HashMap<String, FormatString>>,
    /// RFC 0014 — the daemon's fields, as written; omitted from JSON when
    /// `None`. A runtime resolves the numbers with `resolved_symtab`.
    pub ports: Option<Vec<EnvironmentDaemonPort>>,
    pub health_check: Option<template::ServiceHealthCheck>,
    pub restart_policy: Option<EnvironmentDaemonRestartPolicy>,
    /// Filtered symbol table with only the symbols this environment references,
    /// which job creation writes for every Environment, a Step Environment's
    /// from its Step's scope. Serde: required, a JSON array.
    pub resolved_symtab: SerializedSymbolTable,
}

/// Which Sessions enter a Job Environment is recorded on the entities, not
/// here: `job::Step::environment_statuses` and `job::Service::environment_statuses`, read through
/// `Job::entered_job_environments` and `Job::service_entered_job_environments`.
impl job::Environment {
    /// The Services listed in `dependencies` with the `service` key.
    pub fn depends_on_services(&self) -> impl Iterator<Item = &str>;
    /// `dependencies` lists `service: <name>`.
    pub fn depends_on_service(&self, name: &str) -> bool;
    /// The script defines `onDaemonRun` (RFC 0014).
    pub fn defines_daemon(&self) -> bool;
    /// The daemon's numeric format strings, each with its schema name.
    pub fn daemon_numeric_fields(&self) -> impl Iterator<Item = (&'static str, &FormatString)> + '_;
}

pub struct job::EnvironmentScript {
    pub let_bindings: Option<Vec<String>>,
    pub actions: EnvironmentActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

pub struct job::EnvironmentActions {
    pub on_enter: Option<Action>,
    /// RFC 0008 — wraps inner environments' `onEnter` actions. Requires
    /// the `WRAP_ACTIONS` extension at template-validation time.
    pub on_wrap_env_enter: Option<Action>,
    /// RFC 0008 — wraps tasks' `onRun` actions. Requires the
    /// `WRAP_ACTIONS` extension at template-validation time.
    pub on_wrap_task_run: Option<Action>,
    /// RFC 0008 — wraps inner environments' `onExit` actions. Requires
    /// the `WRAP_ACTIONS` extension at template-validation time.
    pub on_wrap_env_exit: Option<Action>,
    /// RFC 0009 — in a Service Session, wrap the Service's `onEnter`,
    /// `onRun`, `onHealthCheck`, and `onExit`. Require `WRAP_ACTIONS` and
    /// `SERVICE` at template-validation time. Omitted from JSON when `None`.
    pub on_wrap_service_enter: Option<Action>,
    pub on_wrap_service_run: Option<Action>,
    pub on_wrap_service_health_check: Option<Action>,
    pub on_wrap_service_exit: Option<Action>,
    pub on_exit: Option<Action>,
    /// RFC 0014 — the daemon's actions and hooks. Omitted from JSON when `None`.
    pub on_daemon_run: Option<Action>,
    pub on_daemon_health_check: Option<Action>,
    pub on_wrap_daemon_run: Option<Action>,
    pub on_wrap_daemon_health_check: Option<Action>,
}

impl job::EnvironmentActions {
    // Same shape as template::EnvironmentActions (13 slots, 9 wrap hooks):
    pub fn named_slots(&self) -> [(&'static str, &Option<Action>); 13];
    pub fn iter_named(&self) -> impl Iterator<Item = (&'static str, &Action)>;
    pub fn iter_actions(&self) -> impl Iterator<Item = &Action>;
    pub fn wrap_hooks(&self) -> [(&'static str, &Option<Action>, template::WrapHookScope); 9];
    pub fn has_any_action(&self) -> bool;
    pub fn has_any_wrap_hook(&self) -> bool;
    pub fn service_wrap_hooks(&self) -> [(&'static str, &Option<Action>); 4];
    pub fn has_any_service_wrap_hook(&self) -> bool;
}

pub struct job::EmbeddedFile {
    pub name: String,
    pub file_type: FileType,
    pub filename: Option<String>,
    pub data: Option<FormatString>,
    pub runnable: Option<bool>,
    pub end_of_line: Option<EndOfLine>,
}

pub enum job::CancelationMode {
    Terminate,
    NotifyThenTerminate { notify_period_in_seconds: Option<FormatString> },
}
```

### Parameter Space (Resolved)

```rust
pub struct job::StepParameterSpace {
    pub task_parameter_definitions: IndexMap<String, TaskParameter>,
    pub combination: Option<String>,
}

pub enum job::TaskParameter {
    Int { range: TaskParamRange<i64> },
    Float { range: Vec<Float64> },
    String { range: Vec<String> },
    Path { range: Vec<String> },
    ChunkInt { range: TaskParamRange<i64>, chunks: ResolvedChunks },
}

pub enum job::TaskParamRange<T> {
    List(Vec<T>),
    RangeExpr(RangeExpr),
}

pub struct job::ResolvedChunks {
    /// u64, not usize, so a size above 2^32 is kept on 32-bit targets
    /// (wasm32) rather than truncated.
    pub default_task_count: u64,
    pub target_runtime_seconds: Option<u64>,
    pub range_constraint: RangeConstraint,
}
```

A chunked parameter is `ChunkInt` and nothing else; `Int` has no chunk
configuration. The serialized form is unchanged: `int` is still written
with `"chunks": null`, with the same serializer calls as when `Int` had a
`chunks` field. Deserializing an `int` parameter accepts `"chunks": null`
or no `chunks`, and rejects any other value with
``an `int` task parameter cannot have `chunks`; a chunked parameter is `chunkInt` (CHUNK[INT])``
(see job-types.md "TaskParameter").

### Host Requirements (Resolved)

Host requirements in the resolved form have their `min`/`max` format
strings evaluated to concrete `f64`s:

```rust
pub struct job::HostRequirements {
    pub amounts: Option<Vec<AmountRequirement>>,
    pub attributes: Option<Vec<AttributeRequirement>>,
}

pub struct job::AmountRequirement {
    pub name: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

pub struct job::AttributeRequirement {
    pub name: String,
    pub any_of: Option<Vec<String>>,
    pub all_of: Option<Vec<String>>,
}

/// One entry of a Step's, a Service's, or a Job Environment's `dependencies`,
/// as written: `dependsOn: <StepName>` or `service: <ServiceName>`. Exactly
/// one key is `Some` (validation rejected both or neither).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct job::StepDependency {
    pub depends_on: Option<String>,   // omitted from JSON when None
    pub service: Option<String>,      // omitted from JSON when None
}
impl job::StepDependency {
    pub fn on_step(name: impl Into<String>) -> Self;
    pub fn on_service(name: impl Into<String>) -> Self;
    pub fn target(&self) -> Option<DependencyTarget<'_>>;
    pub fn step(&self) -> Option<&str>;
    pub fn service(&self) -> Option<&str>;
}
impl From<&template::StepDependency> for job::StepDependency;
```

### Services (Resolved; `SERVICE` extension, RFC 0009)

The instantiated form of a `services` entry (see `specs/model/job-types.md` for the
resolution rules):

```rust
pub struct job::Service {
    pub name: String,
    pub description: Option<String>,
    /// The document that declares this Service (Template Schemas §1.2.2 item
    /// 3): `JobTemplate` (the default; omitted from JSON) or the attached
    /// Environment Template, set by job creation. Two
    /// Services are the same Service iff `(document, name)` agree.
    pub document: Document,
    /// COLOCATED_SERVICE (§9 item 11, §9.10): the template's `placement`, or
    /// `AnyHost`, also for a document without the extension. Omitted from JSON
    /// when `AnyHost`. `openjd run` runs no `WithConsumers` Service.
    pub placement: ServicePlacement,
    /// §9.1: the Steps whose Tasks depend on the Service, computed from the
    /// template's `dependencies` lists and Job Environments; for an external
    /// Service, computed over the combined Job at submission (empty when
    /// nothing lists it). Defaults to `AllSteps` when absent from JSON.
    pub scope: ServiceScope,
    /// §9 item 4, as written: `dependsOn` Steps and `service` entries naming a
    /// Service of the same document or a required one. Omitted from JSON when `None`.
    pub dependencies: Option<Vec<StepDependency>>,
    /// Its own resolved `hostRequirements`; when an Environment its Sessions
    /// enter has `hostRequirements`, its combined host requirements (Template
    /// Schemas §9 item 5, §3.3.3): its own and every entered Environment's,
    /// each resolved with this Service's effective values, normalized per
    /// capability as for a Step. A conflict rejects the submission, naming the
    /// Service.
    pub host_requirements: Option<HostRequirements>,
    /// ENV_PARAMS effective values of this Service (§3.2.2 applied to the
    /// Service, Template Schemas §9 item 4): one entry per entered
    /// Environment that declares parameters, in entry order. A Service Session
    /// enters each Environment with these values (the CLI passes them as
    /// `ServiceSessionConfig::environment_parameters`). Serde: default,
    /// skipped when `None`.
    pub environment_parameters: Option<Vec<EnvironmentParameterValues>>,
    pub ports: Vec<ServicePort>,
    pub health_check: ServiceHealthCheck,
    pub restart_policy: ServiceRestartPolicy,
    pub variables: Option<HashMap<String, FormatString>>,
    pub script: ServiceScript,
    /// Filtered symbol table with only the symbols this Service's
    /// host-resolved format strings reference (incl. `<Service>.let` values).
    /// Job creation always writes it; a Service whose `resolvedSymTab` key is
    /// missing, `null` or not a JSON array does not deserialize, as for a
    /// `Step`.
    pub resolved_symtab: SerializedSymbolTable,
}

impl job::Service {
    /// Whether this Service's Sessions enter the Job Environment `name` of
    /// `document`, read from `environment_statuses` as for a Step: they are
    /// `None`, or have an `Entered` row of a scope other than `Step` for it.
    #[must_use] pub fn enters_job_environment(&self, document: &Document, name: &str) -> bool;
    pub fn port_names(&self) -> impl Iterator<Item = &str>;
    /// The Steps it lists, in list order: it starts after each has completed.
    pub fn depends_on_steps(&self) -> impl Iterator<Item = &str>;
    /// The Services it lists with the `service` key, in list order: it
    /// starts after each is READY and is stopped before any of them.
    pub fn depends_on_services(&self) -> impl Iterator<Item = &str>;
    /// `depends_on_services()` contains `name`.
    pub fn depends_on_service(&self, name: &str) -> bool;
    pub fn port(&self, name: &str) -> Option<&ServicePort>;
}

/// §9.8 — an instantiated `externalServices` entry.
pub struct job::ServiceRequirement {
    pub name: String,
    pub ports: Vec<ServiceRequirementPort>,
}
impl job::ServiceRequirement {
    pub fn port_names(&self) -> impl Iterator<Item = &str>;
}

/// §9.8.1
pub struct job::ServiceRequirementPort {
    pub name: String,
    /// `TCP` (default, omitted from JSON) or `UDP`.
    #[serde(default, skip_serializing_if = "ServicePortProtocol::is_default")]
    pub protocol: ServicePortProtocol,
}

pub struct job::ServicePort {
    pub name: String,
    /// `None` when the runtime allocates the port (in `protocol`'s space).
    pub port: Option<u16>,
    /// `TCP` (default, omitted from JSON) or `UDP`.
    #[serde(default, skip_serializing_if = "ServicePortProtocol::is_default")]
    pub protocol: ServicePortProtocol,
}

#[serde(tag = "type")]
pub enum job::ServiceHealthCheck {
    #[serde(rename = "TCP_CONNECT")]
    TcpConnect {
        ports: Vec<String>,
        readiness_interval_seconds: u64,
        readiness_timeout_seconds: u64,
        health_interval_seconds: u64,
        failure_threshold: u64,
    },
    #[serde(rename = "COMMAND")]
    Command {
        readiness_interval_seconds: u64,
        readiness_timeout_seconds: u64,
        health_interval_seconds: u64,
        failure_threshold: u64,
    },
    #[serde(rename = "STDOUT")]
    Stdout {
        readiness_timeout_seconds: u64,
        /// `None` = no heartbeat expected (omitted from JSON).
        health_interval_seconds: Option<u64>,
        failure_threshold: u64,
    },
}

impl job::ServiceHealthCheck {
    pub fn type_name(&self) -> &'static str;
    pub fn readiness_interval_seconds(&self) -> Option<u64>;  // None for STDOUT
    pub fn readiness_timeout_seconds(&self) -> u64;
    pub fn health_interval_seconds(&self) -> Option<u64>;
    pub fn failure_threshold(&self) -> u64;
    /// `health_interval_seconds().is_some()`
    pub fn monitors_health(&self) -> bool;
}

pub struct job::ServiceRestartPolicy {
    pub max_restarts: u64,
    /// `Some` whenever `max_restarts > 0` (§9.5 item 2); `None` only with 0.
    /// Omitted from JSON when `None`.
    pub completed_tasks: Option<CompletedTasksPolicy>,
}
impl job::ServiceRestartPolicy {
    /// The policy for a relaunch after a failure; `None` only with `max_restarts` 0.
    pub fn completed_tasks_on_relaunch(&self) -> Option<CompletedTasksPolicy>;
    /// The policy when stopped and started again because a listed Service began
    /// a new Service Session: the value, or `Rerun` when none was given.
    pub fn completed_tasks_on_dependent_restart(&self) -> CompletedTasksPolicy;
    /// `completed_tasks == Some(Keep)` (constraint 9).
    pub fn may_be_suspended(&self) -> bool;
}

pub struct job::ServiceScript {
    pub let_bindings: Option<Vec<String>>,   // "let" wire key, alias "letBindings"
    pub actions: ServiceActions,
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

pub struct job::ServiceActions {
    pub on_enter: Option<Action>,
    pub on_run: Action,
    pub on_health_check: Option<Action>,
    pub on_exit: Option<Action>,
}

impl job::ServiceActions {
    pub fn named_slots(&self) -> [(&'static str, Option<&Action>); 4];
    pub fn iter_named(&self) -> impl Iterator<Item = (&'static str, &Action)>;
    pub fn iter_actions(&self) -> impl Iterator<Item = &Action>;
}
```

## Shared Types

Everything in this section is re-exported at the crate root from the
`types` module.

### Profile + Validation Context

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SpecificationRevision {
    V2023_09,
}

#[non_exhaustive]
pub enum ModelExtension {
    TaskChunking,      // RFC 0001 — "TASK_CHUNKING"
    RedactedEnvVars,   // RFC 0003 — "REDACTED_ENV_VARS"
    FeatureBundle1,    // RFC 0004 — "FEATURE_BUNDLE_1"
    Expr,              // RFC 0005 — "EXPR"
    WrapActions,       // RFC 0008 — "WRAP_ACTIONS"
    EnvParams,         // RFC 0010 — "ENV_PARAMS"
    Service,           // RFC 0009 — "SERVICE" (requires EXPR and ENV_PARAMS)
    EnvDaemon,         // RFC 0014 — "ENV_DAEMON" (requires EXPR)
    ColocatedService,  // RFC 0014 — "COLOCATED_SERVICE" (requires SERVICE)
}

impl ModelExtension {
    pub const ALL: &'static [ModelExtension];
    pub fn as_str(&self) -> &'static str;
}

impl std::str::FromStr for ModelExtension { /* ... */ }

pub type Extensions = HashSet<ModelExtension>;
```

`ModelExtension::ALL` lists the extensions the library fully supports, which callers use as
their default allowlist; it includes `EnvParams`. `FromStr` parses each name `as_str` gives,
`"ENV_PARAMS"` included, and fails with `Unknown extension: <name>` for any other; decoding and
`JobTemplate::profile` read a template's `extensions` list with it. See
[README.md](README.md#specification-version-coverage).

```rust
/// Model-side profile: spec revision + enabled extensions.
///
/// `ModelProfile` is the bridge to `openjd-expr`: call
/// `to_expr_profile(host_context)` to get an
/// `openjd_expr::ExprProfile` whose `FunctionLibrary::for_profile` will
/// match this template's declared rules.
#[derive(Debug, Clone)]
pub struct ModelProfile { /* private fields */ }

impl ModelProfile {
    pub fn new(revision: SpecificationRevision) -> Self;
    #[must_use] pub fn with_extensions(self, extensions: Extensions) -> Self;
    pub fn revision(&self) -> SpecificationRevision;
    pub fn extensions(&self) -> &Extensions;
    pub fn has_extension(&self, ext: ModelExtension) -> bool;

    /// Derive an `ExprProfile` for the given host context. Pass
    /// `HostContext::None` for template-scope work, `HostContext::Unresolved`
    /// for type checking host-scope (SESSION/TASK) fields at template
    /// validation (it also leaves literal paths unresolved, since the
    /// worker's path format isn't known), and
    /// `HostContext::WithRules(..)` for runtime evaluation with real path
    /// mapping.
    pub fn to_expr_profile(
        &self,
        host_context: openjd_expr::HostContext,
    ) -> openjd_expr::ExprProfile;
}

impl Default for ModelProfile { /* ... */ }
```

```rust
/// Caller-supplied limits beyond what the spec defines.
///
/// These tighten the spec-defined limits but can never loosen them.
/// Every field is optional; `None` means "no additional restriction."
#[derive(Debug, Clone, Default)]
pub struct CallerLimits {
    pub max_step_count: Option<usize>,
    pub max_env_count: Option<usize>,
    /// Cap on the `environment:` entries (ENV_PARAMS) in one Step's
    /// `dependencies`, counted as written (disabled and `required:
    /// false` entries count; `dependsOn` and `step` entries do not).
    /// Template Schemas §3 item 4 sets no maximum; the cap is not held to
    /// its floor of 50. Checked at template validation only, at
    /// `steps[i] -> dependencies`, so it takes effect only in the limits
    /// passed to decoding.
    pub max_step_environment_entries: Option<usize>,
    pub max_task_count: Option<u64>,
    pub max_step_script_size: Option<usize>,
    /// JSON-encoded size of each `job::Environment` of the created Job,
    /// its `resolved_symtab` included (for a Step Environment, the
    /// Step-scope symbols it references).
    pub max_environment_size: Option<usize>,
    pub max_template_size: Option<usize>,
    /// Cap on any resolved string destined for a process argument: the
    /// action `command` (§5.1) and each argv entry an `args` element
    /// produces (§5.2, after null-skip / list-flatten). The spec sets no
    /// maximum but notes the OS imposes one. The cap counts characters,
    /// while OS limits use other units (Linux `MAX_ARG_STRLEN` is
    /// 131072 bytes; the Windows command line is 32767 UTF-16 units) —
    /// pick a value with encoding headroom. Enforced at validation on
    /// the guaranteed lower bound of every possible resolution, at job
    /// creation on the bound recomputed with the job parameters bound
    /// to real values, and at run time by `openjd-sessions` on the
    /// final values.
    pub max_resolved_arg_len: Option<usize>,
    /// Cap on each resolved embedded-file `data` value (§6.1.2 sets no
    /// spec limit). Same enforcement stages as
    /// `max_resolved_arg_len`.
    pub max_resolved_data_len: Option<usize>,
    /// Evaluation memory budget in bytes for each format-string
    /// expression (Expression Language "Memory-bounded evaluation").
    /// `None` = the spec-recommended default
    /// (`openjd_expr::DEFAULT_MEMORY_LIMIT`, 100 MB). Lowering it is
    /// spec-sanctioned; applied to every evaluation at template
    /// validation and at job creation, and at run time when mirrored
    /// into `SessionLimits`.
    pub max_eval_memory_bytes: Option<usize>,
    /// Evaluation operation budget per expression. `None` = the
    /// spec-recommended default (`openjd_expr::DEFAULT_OPERATION_LIMIT`,
    /// 10 million).
    pub max_eval_operations: Option<usize>,
}

/// The thing every validation and instantiation function takes — a
/// `ModelProfile` plus `CallerLimits`. Most callers construct one via
/// `JobTemplate::default_validation_context` or
/// `ValidationContext::new(revision)`.
#[derive(Debug, Clone)]
pub struct ValidationContext {
    pub profile: ModelProfile,
    pub caller_limits: CallerLimits,
}

impl ValidationContext {
    pub fn new(revision: SpecificationRevision) -> Self;
    pub fn with_extensions(revision: SpecificationRevision, extensions: Extensions) -> Self;
    pub fn from_profile(profile: ModelProfile) -> Self;
    #[must_use] pub fn with_caller_limits(self, caller_limits: CallerLimits) -> Self;
}
```

### Parameter Types

```rust
/// Job parameter type — the `type` field on a job parameter definition,
/// after `UPPER_SNAKE_CASE` → Rust-identifier conversion.
#[non_exhaustive]
pub enum JobParameterType {
    String, Int, Float, Path, Bool, RangeExpr,
    ListString, ListInt, ListFloat, ListPath, ListBool, ListListInt,
}

impl JobParameterType {
    pub fn from_spec_str(s: &str) -> Option<Self>;  // case-insensitive
    pub fn as_spec_str(&self) -> &'static str;
    pub fn expr_type(&self) -> openjd_expr::ExprType;
}

pub enum TaskParameterType {
    Int, Float, String, Path, ChunkInt,
}

impl TaskParameterType {
    pub fn from_spec_str(s: &str) -> Option<Self>;
    pub fn as_spec_str(&self) -> &'static str;
    pub fn expr_type(&self) -> openjd_expr::ExprType;
    pub fn raw_expr_type(&self) -> openjd_expr::ExprType;
}
```

`TaskParameterType::expr_type` is the type of `Task.Param.<name>` and
`raw_expr_type` the type of `Task.RawParam.<name>`: the same, except `string`
for PATH (Expression Language, "Task Parameter Types"). Template validation's
task scope and job creation's check scope for a step script type a task
parameter's symbols by these two methods, and the session binds values of the
same types.

### Parameter Values

```rust
pub struct JobParameterValue {
    pub param_type: JobParameterType,
    pub value: openjd_expr::ExprValue,
}

pub struct TaskParameterValue {
    pub param_type: TaskParameterType,
    pub value: openjd_expr::ExprValue,
}

/// Input parameter values from the user. CLI callers typically pass
/// every value as `ExprValue::String(..)` and let
/// `preprocess_job_parameters` coerce to the target type; library
/// callers may pass typed values directly.
pub type JobParameterInputValues = HashMap<String, openjd_expr::ExprValue>;

/// Processed job parameter values (name → typed value).
pub type JobParameterValues = HashMap<String, JobParameterValue>;

/// A single task's parameter values, in insertion order.
pub type TaskParameterSet = IndexMap<String, TaskParameterValue>;
```

### Spec-String Enums

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FileType {
    Text,
}

#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EndOfLine {
    Lf, Crlf, Auto,
}

#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ObjectType {
    File, Directory,
}

#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DataFlow {
    None, In, Out, Inout,
}

pub enum TemplateSpecificationVersion {
    JobTemplate2023_09,      // "jobtemplate-2023-09"
    Environment2023_09,      // "environment-2023-09"
}

impl TemplateSpecificationVersion {
    pub fn as_str(&self) -> &'static str;
    pub fn is_job_template(&self) -> bool;
    pub fn is_environment_template(&self) -> bool;
    pub fn revision(&self) -> SpecificationRevision;
}

impl std::str::FromStr for TemplateSpecificationVersion { /* ... */ }
```

All implement `Display`. None (except `SpecificationRevision` and
`JobParameterType`) are currently `#[non_exhaustive]`; see the
future-revision-readiness report for the rationale and the list of
enums that should be marked before stable release.

## Parsing Module

```rust
pub mod parse {
    /// Document format.
    pub enum DocumentType { Json, Yaml }

    /// Maximum structural nesting depth for YAML documents: a YAML
    /// document parses up to 128 containers deep, counting the
    /// top-level mapping or sequence. A JSON document parses up to 127
    /// deep, the limit of serde_json's own recursion check (parsing.md
    /// § Pass 1).
    pub const MAX_DOCUMENT_DEPTH: usize = 128;

    /// Parse a JSON or YAML document of any shape into a generic JSON
    /// value, enforcing the caller-configured maximum document size (if
    /// any) before parsing.
    pub fn document_string_to_value(
        document: &str,
        doc_type: DocumentType,
        caller_limits: &CallerLimits,
    ) -> Result<serde_json::Value, ModelError>;

    /// Parse a JSON or YAML document whose top level is a mapping, as
    /// `document_string_to_value` does, and refuse any other shape.
    pub fn document_string_to_object(
        document: &str,
        doc_type: DocumentType,
        caller_limits: &CallerLimits,
    ) -> Result<serde_json::Value, ModelError>;

    // decode_* functions re-exported at the crate root (see above).

    /// Result of `decode_template`.
    pub enum DecodedTemplate {
        Job(JobTemplate),
        Environment(EnvironmentTemplate),
    }
}
```

Templates, job parameter files and the CLI's task files go through one
parser: `document_string_to_object` for templates and job parameter files, and
`document_string_to_value` for a document whose top level may be a list,
such as the CLI's `--tasks` file. The Python implementation has only
`document_string_to_object`. `document_string_to_value` and
`document_string_to_object` enforce the same limits:

- `max_template_size`, when set, is checked before parsing:
  `ModelError::ModelValidation` with `"Template document size (<N> bytes)
  exceeds caller limit of <M> bytes."`.
- YAML is parsed under fixed budgets, charged as aliases and merge keys
  expand: nesting depth `MAX_DOCUMENT_DEPTH`, 250,000 nodes, 1,000,000
  events, 64 MiB of scalar text, 1,000,000 replayed alias events, 1,000,000
  events and 64 MiB copied into open anchors in total, 50,000 aliases and 50,000
  anchors in the text, 10,000 merge keys (replayed ones included), and serde-saphyr's other default
  limits. An anchor may be aliased any number of times within them. See
  [parsing.md](parsing.md#pass-1-raw-parsing) for the full table.
- A document that does not parse, or breaches a budget, is a
  `ModelError::DecodeValidation`: `"The document is not a valid YAML
  document. <error>"` (or `JSON`) from `document_string_to_value`, and the
  same with `" consisting of key-value pairs"` after `document` from
  `document_string_to_object`. `document_string_to_object` reports a
  document that parses to anything but a mapping as `"The document is not a
  valid Yaml document consisting of key-value pairs."` (or `Json`).

## Error Types

```rust
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelError {
    /// Structural deserialization failure (bad YAML/JSON, missing
    /// fields, wrong types).
    DecodeValidation(String),

    /// Semantic validation failure — a template parsed but violates
    /// spec rules. The embedded `ValidationErrors` carries a per-field
    /// path for each problem.
    ModelValidation(ValidationErrors),

    /// Format string interpolation error with optional source position.
    FormatStringError {
        message: String,
        input: Option<String>,
        start: Option<usize>,
        end: Option<usize>,
        /// The `ExpressionError` behind a `create_job` resolution failure
        /// (job name, host-requirement names, amount `min`/`max`, attribute
        /// `anyOf`/`allOf` values; an amount bound whose text is not a
        /// finite number is `Expression` instead), or carried by a converted
        /// `FormatStringValidationError`; otherwise `None`. Also returned
        /// by `Error::source()`.
        source: Option<openjd_expr::ExpressionError>,
    },

    /// Expression evaluation or symbol table error. Preserves the
    /// full `ExpressionError` with its kind and source context.
    Expression(openjd_expr::ExpressionError),

    /// Incompatible env-template parameter merges (§1.2.1).
    Compatibility(String),

    /// The `specificationVersion` field named a revision this library
    /// does not support.
    UnsupportedSchema(String),
}
```

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathElement {
    Field(String),
    Index(usize),
}

#[derive(Debug, Clone)]
pub struct ValidationError {
    pub path: Vec<PathElement>,
    pub message: String,
    pub detail: Option<ErrorDetail>,
}

#[derive(Debug, Clone)]
pub struct ErrorDetail {
    pub summary: String,
    pub spans: Vec<DiagnosticSpan>,
}

#[derive(Debug, Clone)]
pub struct DiagnosticSpan {
    pub summary: String,
    pub source: String,
    pub start: usize,
    pub end: usize,
    pub caret: usize,
}

#[derive(Debug, Default)]
pub struct ValidationErrors {
    pub errors: Vec<ValidationError>,
    // model_name is private (set by into_result)
}

impl ValidationErrors {
    pub fn single(msg: impl Into<String>) -> Self;
    pub fn add(&mut self, path: &[PathElement], msg: impl Into<String>);
    pub fn add_with_detail(
        &mut self,
        path: &[PathElement],
        msg: impl Into<String>,
        detail: ErrorDetail,
    );
    pub fn is_empty(&self) -> bool;
    pub fn len(&self) -> usize;
    pub fn into_result(self, model_name: &str) -> Result<(), ModelError>;
    pub fn format(&self, model_name: &str) -> String;
}

impl std::fmt::Display for ValidationErrors { /* ... */ }

// Path-construction helpers
pub fn path_field(base: &[PathElement], field: &str) -> Vec<PathElement>;
pub fn path_index(base: &[PathElement], index: usize) -> Vec<PathElement>;
```

Errors format to match Python's Pydantic output: `steps[0] -> script ->
actions -> onRun -> command:\n\t<message>`. The format is part of the
stability contract — tools that consume CLI output depend on it
across both the Python and Rust reference implementations.

## Job Creation Module

### `PathParameterOptions`

Used by [`preprocess_job_parameters`] to control how PATH parameters
are anchored and what sources are allowed.

```rust
pub struct PathParameterOptions<'a> {
    /// Directory containing the job template. Relative PATH defaults
    /// (and relative `LIST[PATH]` default elements) are joined to this.
    pub job_template_dir: &'a str,

    /// Current working directory. Relative PATH user values (and
    /// relative `LIST[PATH]` user value elements) are joined to this.
    pub current_working_dir: &'a str,

    /// How path strings are interpreted. `PathFormat::host()` for
    /// local filesystem paths; `Posix` or `Windows` when paths
    /// originate from a known platform (e.g. cross-platform render
    /// farms).
    pub path_format: openjd_expr::path_mapping::PathFormat,

    /// If false, PATH defaults (and `LIST[PATH]` default elements)
    /// must be relative and within `job_template_dir`. If true,
    /// absolute defaults and `..` walk-up are permitted, and
    /// `job_template_dir` may be relative (a relative default is then
    /// left as written). Template validation of a document that lists
    /// `ENV_PARAMS` already rejects absolute and escaping defaults
    /// (§2.2), so for such a document the option decides only whether a
    /// relative `job_template_dir` is accepted.
    pub allow_template_dir_walk_up: bool,

    /// If true, URI values (`scheme://...`) in PATH parameters are
    /// preserved as-is (requires EXPR). If false with EXPR, URIs are
    /// rejected. Without EXPR, the flag is ignored.
    pub allow_uri_path_values: bool,
}

impl<'a> PathParameterOptions<'a> {
    pub fn new(job_template_dir: &'a str, current_working_dir: &'a str) -> Self;
}
```

### `MergedParameterDefinition`

The output of [`merge_job_parameter_definitions`]. Constraints from a
job template and its environment templates are tightened per §1.2.1
(allowed-values intersected, min taking the max, max taking the min).

```rust
#[derive(Debug, Clone)]
pub struct MergedParameterDefinition {
    pub name: String,
    pub param_type: JobParameterType,
    pub default: Option<String>,
    pub object_type: Option<ObjectType>,
    pub data_flow: Option<DataFlow>,
    /// The document that last defined this parameter: `JobTemplate`, or an
    /// attachment's label or `EnvironmentTemplate[i]`.
    pub source: String,
    // Merged constraint fields are crate-private; access via
    // `check_constraints`.
}

impl MergedParameterDefinition {
    /// Verify that merge produced a satisfiable set (§1.2.1 "No template
    /// may narrow another's constraints to the empty set").
    pub fn validate_satisfiable(&self) -> Result<(), ModelError>;

    pub fn check_constraints(&self, value: &ExprValue) -> Result<(), ModelError>;
    pub fn min_value_i64(&self) -> Option<i64>;
    pub fn max_value_i64(&self) -> Option<i64>;
    pub fn min_value_f64(&self) -> Option<f64>;
    pub fn max_value_f64(&self) -> Option<f64>;
    pub fn min_length(&self) -> Option<usize>;
    pub fn max_length(&self) -> Option<usize>;
    pub fn allowed_values_int(&self) -> Option<&[i64]>;
    pub fn allowed_values_float(&self) -> Option<&[f64]>;
    pub fn allowed_values_str(&self) -> Option<&[String]>;
}
```

### `job::service_symbols` (RFC 0009)

The runtime-facing side of the `Service.*` scope: how a Session runtime
(`openjd-sessions`, a scheduler) seeds the concrete endpoint values a
Service Session or Task Session needs, with the same key spellings and
types pass 8 and job creation type-checked against. The counterpart of
[`build_symbol_table`] for `Env.File.*`/`Param.*`.

```rust
pub const SERVICE_SCOPE: &str = "Service";
pub const SERVICE_FILE_PREFIX: &str = "Service.File";
pub const WRAPPED_SERVICE_SCOPE: &str = "WrappedService";

pub fn service_port_key(service: &str, port: &str) -> String;            // Service.<s>.<p>.port
pub fn service_bind_address_key(service: &str, port: &str) -> String;    // Service.<s>.<p>.bindAddress
pub fn service_connect_address_key(service: &str, port: &str) -> String; // Service.<s>.<p>.connectAddress
pub fn service_file_key(file_name: &str) -> String;                      // Service.File.<name>

/// The allocated endpoint of one port (Template Schemas §7.3.1; §9.3:
/// addresses are bare hostnames / IPv4 / unbracketed IPv6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServiceEndpoint {
    pub port: u16,
    /// The protocol the number was allocated in; `TCP` (default, omitted from JSON) or `UDP`.
    #[serde(default, skip_serializing_if = "ServicePortProtocol::is_default")]
    pub protocol: ServicePortProtocol,
    pub bind_address: String,
    pub connect_address: String,
}

/// One Service's endpoints, in port declaration order.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServiceEndpoints {
    pub name: String,
    pub ports: Vec<(String, ServiceEndpoint)>,
}

impl ServiceEndpoints {
    pub fn new(name: impl Into<String>, ports: Vec<(String, ServiceEndpoint)>) -> Self;
}

/// Seed `.port` (int) and `.connectAddress` (string), plus `.bindAddress`
/// when `include_bind_address` (the declaring Service's own Session only).
pub fn add_service_symbols(
    symtab: &mut SymbolTable,
    endpoints: &ServiceEndpoints,
    include_bind_address: bool,
) -> Result<(), ModelError>;

/// The `Service.*` table for one Session: every `in_scope` Service without
/// `bindAddress`, and `declaring` (a Service Session's own Service) with it.
pub fn build_service_symbol_table(
    in_scope: &[ServiceEndpoints],
    declaring: Option<&ServiceEndpoints>,
) -> Result<SymbolTable, ModelError>;

/// `WrappedService.Name` / `.PortNames` / `.Ports` / `.BindAddresses` /
/// `.Protocols` (Template Schemas §4.3.1) for the four `onWrapService*` hooks.
pub fn add_wrapped_service_symbols(
    symtab: &mut SymbolTable,
    endpoints: &ServiceEndpoints,
) -> Result<(), ModelError>;
```

Scope — which Services a Session may see — is the caller's decision
(Template Schemas §9 scope list): a Task Session sees the inline Services
whose `scope` includes its Step and the attached Services bound to the Job
Template's `externalServices`; a Service Session sees the Services of
`job::Service::depends_on_services()` (resolved within its `document`, a
required name to the bound attached Service) plus its own. A scheduler
starts a Service once every Service of `depends_on_services()` is READY and
every Step of `depends_on_steps()` has completed; pass 12 guarantees the
graph is acyclic. `Service.File.*` is seeded by the runtime's embedded-file
materialization using `service_file_key`.

### `convert_environment_with_symtab`

Re-exported at the crate root (see
[Entry Points at the Crate Root](#entry-points-at-the-crate-root)) and
also available via the `create_job::` module path:

```rust
/// Convert a template Environment to a `job::Environment` whose
/// `resolved_symtab` is the symbols of `symtab` this environment
/// references, or empty when `symtab` is `None`, so that the session
/// side can reconstruct this environment's context without the whole
/// job's state.
pub fn convert_environment_with_symtab(
    env: &template::Environment,
    symtab: Option<&SymbolTable>,
) -> job::Environment;
```

### Submission-time Service checks (RFC 0009)

Part of [`create_job`] (signatures under [Job
Instantiation](#job-instantiation)). Error contract: a `ModelValidation`
error for `Submission` collecting every requirement-matching failure of
§1.2.2 item 2 (at `JobTemplate -> externalServices[i]`: no attached Service of
that name, two or more, a missing port, or a protocol mismatch) and every
item-4 wrapper violation (at `<doc> -> environment` or `JobTemplate ->
jobEnvironments[i]`), reported alone, before anything else of the submission
stage (item 3 — Service names are per document — rejects nothing); thereafter
`instantiate_service` and the attached Environments' carried-forward checks
report into the submission stage's collection. A resolution failure from
`instantiate_service` aborts with the document prefixed to its paths
(validation errors, also reported for `Submission`) or to its message
(format-string and expression errors); one from an attached Environment's
checks aborts as one from a Job Environment's does.
They run for every submission: one with no attachment has no Service to
match, so each `externalServices` entry is then an error. Full messages and
the walk are in [job-creation.md](job-creation.md).

## Parameter Space Iteration

```rust
/// Lazy iterator over a resolved step parameter space.
///
/// Supports random access (`get(index)`) for non-adaptive spaces and
/// sequential iteration via `Iterator`. Construct from a
/// `job::StepParameterSpace` that `create_job` produced.
pub struct StepParameterSpaceIterator { /* private fields */ }

impl StepParameterSpaceIterator {
    /// Errors: `ModelError::DecodeValidation` naming both parameters when
    /// the space has more than one `CHUNK[INT]` parameter, e.g. `Task
    /// parameters 'A' and 'B' are both CHUNK[INT]: only one CHUNK[INT]
    /// parameter is allowed per step.`; `ModelError::DecodeValidation`
    /// naming the parameter when a
    /// `CHUNK[INT]` parameter's range (a list or a range expression) has a
    /// value of magnitude 2^62 or more (see parameter-space.md "Chunking");
    /// `ModelError::DecodeValidation` also when the combination expression
    /// does not fit the parameters or the task count overflows `u64`;
    /// and `ModelError::DecodeValidation` naming the parameter and the
    /// chunk when static `NONCONTIGUOUS` chunking would build a chunk with
    /// more than `openjd_expr::MAX_RANGE_EXPR_CHUNKS` runs in canonical
    /// form, e.g. `Task parameter 'F': chunk 1 (values 50004 to
    /// 3499850112): Range expression has too many sub-ranges in canonical
    /// form (50001); maximum is 50000` (see parameter-space.md
    /// "Noncontiguous Static Chunking"). Adaptive chunks never fail this
    /// way: one that would exceed the cap is shortened.
    pub fn new(space: &job::StepParameterSpace) -> Result<Self, ModelError>;

    /// Build with a one-task-per-chunk override. `Some(1)` disables
    /// adaptive chunking and lets the iterator count individual tasks.
    /// Same errors as `new`.
    pub fn new_with_chunk_override(
        space: &job::StepParameterSpace,
        override_count: Option<u64>,
    ) -> Result<Self, ModelError>;

    pub fn names(&self) -> &HashSet<String>;

    /// The exact number of task parameter sets (tasks, or chunks for a
    /// chunked parameter); 0 for adaptive chunking. A u64 on every
    /// target: on 32-bit targets (wasm32) a space can have more tasks
    /// than a usize can count, e.g. "1-5000000000".
    pub fn len(&self) -> u64;
    pub fn is_empty(&self) -> bool;

    /// Random access. Returns `None` for out-of-bounds and for adaptive
    /// chunking, the one case where chunk N is not a function of N.
    /// A contiguous chunked space answers, though `Iterator::next` still
    /// walks it sequentially — see parameter-space.md.
    pub fn get(&self, index: u64) -> Option<TaskParameterSet>;

    pub fn contains(&self, params: &TaskParameterSet) -> bool;
    pub fn validate_containment(&self, params: &TaskParameterSet) -> Result<(), String>;

    /// True only for adaptive chunking (TASK_CHUNKING with
    /// `targetRuntimeSeconds`).
    pub fn chunks_adaptive(&self) -> bool;

    /// The chunked parameter and its chunk size, for any chunked space —
    /// adaptive or static, and reflecting a chunk override when one was
    /// given. `None` when the space has no chunked parameter.
    pub fn chunks_parameter_name(&self) -> Option<&str>;
    pub fn chunks_default_task_count(&self) -> Option<u64>;

    /// Adaptive-only: a static chunk size cannot change mid-walk, so this
    /// is a no-op for a non-adaptive space. Any value is accepted: 0 acts
    /// as 1, and a size beyond the values that remain (up to u64::MAX)
    /// makes the next chunk take all of them (for CONTIGUOUS, the rest of
    /// its interval). The exception is a NONCONTIGUOUS chunk whose canonical
    /// form would have more than 50,000 runs: it is shortened to 50,000
    /// values.
    pub fn set_chunks_default_task_count(&mut self, value: u64);

    /// Rewind the iterator so a fresh `Iterator::next` walk yields the
    /// same elements again. Preserves the adaptive chunk size set via
    /// `set_chunks_default_task_count`.
    pub fn reset(&mut self);
}

impl Iterator for StepParameterSpaceIterator {
    type Item = TaskParameterSet;
    fn next(&mut self) -> Option<TaskParameterSet>;
    /// The exact remaining count when it fits a usize; otherwise
    /// (usize::MAX, None), never a truncated count. (0, None) for
    /// adaptive chunking.
    fn size_hint(&self) -> (usize, Option<usize>);
}
```

The iterator is deliberately not an `ExactSizeIterator`: that trait's
`len` is an exact `usize`, which a 32-bit target cannot give for every
space. `len()` above is the exact count (see parameter-space.md, "Counts
Are 64-bit").

Random-access indexing uses `O(1)` arithmetic on a product-of-factors
representation — submitters that want to shard a large parameter
space across workers can compute per-worker index slices without
iterating the whole space. A chunked parameter adds the cost of
building one chunk. For a range expression it never lists the
range's values: a NONCONTIGUOUS chunk is a `RangeExpr::slice`
(O(log R + runs it spans)), and a CONTIGUOUS chunk is found by binary
search over the range's interval groups (O(log G), with at most three
groups per run however many values the range has). A list range (at
most 1,024 values in a template) builds a NONCONTIGUOUS chunk from its
values, and has up to one interval group per value.

Adaptive chunking (TASK_CHUNKING §4 / RFC 0001) is the one case that
forces sequential iteration, because chunk size depends on runtime
feedback; for that case, callers mutate
`set_chunks_default_task_count` while iterating to reshape chunks
dynamically.

## Step Dependency Graph

```rust
#[derive(Debug)]
pub struct StepDependencyEdge {
    pub origin: usize,     // index of the depended-upon step
    pub dependent: usize,  // index of the depending step
}

#[derive(Debug)]
pub struct StepDependencyNode {
    pub step_index: usize,
    pub name: String,
    pub in_edges: Vec<usize>,   // indices into the edges vector
    pub out_edges: Vec<usize>,
}

/// Directed acyclic graph over an instantiated job's steps. Built from
/// the `dependsOn` entries of `job::Job.steps[].dependencies`; `service`
/// entries (RFC 0009) are skipped.
#[derive(Debug)]
pub struct StepDependencyGraph { /* private fields */ }

impl StepDependencyGraph {
    pub fn new(job: &job::Job) -> Result<Self, ModelError>;
    pub fn node_count(&self) -> usize;
    pub fn step_node(&self, name: &str) -> Option<&StepDependencyNode>;
    pub fn node(&self, index: usize) -> Option<&StepDependencyNode>;
    pub fn edge(&self, index: usize) -> Option<&StepDependencyEdge>;
    pub fn max_indegree(&self) -> usize;
    pub fn max_outdegree(&self) -> usize;

    /// Stable topological sort matching the Python reference
    /// implementation: DFS-based, template order is the tiebreaker.
    /// Returns step indices. Fails with a descriptive cycle path if
    /// the graph is cyclic.
    pub fn topo_sorted(&self) -> Result<Vec<usize>, ModelError>;

    /// Convenience wrapper returning step names instead of indices.
    pub fn topo_sorted_names(&self) -> Result<Vec<String>, ModelError>;
}
```

## Capabilities

Standard capability names are tied to `(revision, extensions)` because
a future revision could introduce capabilities, and the built-in
`STANDARD_*` tables are per-revision. All accessors return a `Result`
so the function signature is forward-compatible for "this revision
doesn't have this capability" outcomes.

```rust
pub mod capabilities {
    /// Amount capability names. Today (2023-09, no extensions):
    /// `amount.worker.vcpu`, `amount.worker.memory`, `amount.worker.gpu`,
    /// `amount.worker.gpu.memory`, `amount.worker.disk.scratch`.
    pub fn standard_amount_capability_names(
        revision: SpecificationRevision,
        extensions: &Extensions,
    ) -> Result<&'static [&'static str], ModelError>;

    /// Attribute capability names (just the names).
    pub fn standard_attribute_capability_names(
        revision: SpecificationRevision,
        extensions: &Extensions,
    ) -> Result<Vec<&'static str>, ModelError>;

    /// Attribute capability names paired with their allowed value sets.
    /// Today: `("attr.worker.os.family", ["linux", "windows", "macos"])`,
    /// `("attr.worker.cpu.arch", ["x86_64", "arm64"])`, and (RFC 0009, not
    /// gated by SERVICE) `("attr.worker.preemptible", ["true", "false"])`.
    pub fn standard_attribute_capabilities(
        revision: SpecificationRevision,
        extensions: &Extensions,
    ) -> Result<&'static [(&'static str, &'static [&'static str])], ModelError>;

    /// Check that a string matches the grammar for an amount capability
    /// name. Does not check whether the name is a *standard* capability —
    /// user-defined capabilities are allowed.
    pub fn validate_amount_capability_name(name: &str) -> Result<(), String>;

    /// Same, for attribute capability names.
    pub fn validate_attribute_capability_name(name: &str) -> Result<(), String>;

    /// Check a single attribute capability *value* against §3.3.2.2 for the
    /// named capability. A standard capability is checked against its allowed
    /// set (case-insensitively) and nothing else; any other capability is
    /// checked against the identifier pattern and the 100-character limit.
    /// Pass the table from `standard_attribute_capabilities`.
    pub fn validate_attribute_capability_value(
        capability_name: &str,
        value: &str,
        standard_capabilities: &[(&str, &[&str])],
    ) -> Result<(), String>;
}
```

## Re-exports from `openjd-expr`

These appear in the crate's public API because they're used as field
types on template / job structs (`FormatString`) or as inputs to
instantiation functions (`SymbolTable`). Re-exporting them here means
downstream callers don't need to depend on `openjd-expr` directly for
common operations.

```rust
pub use openjd_expr::format_string;          // module
pub use openjd_expr::format_string::FormatString;
pub use openjd_expr::symbol_table;           // module
pub use openjd_expr::symbol_table::SymbolTable;
```

## Versioning and Stability Conventions

The crate targets the 2023-09 specification revision exclusively at
present. Per the future-revision-readiness report, the plumbing for a
second revision exists (`EffectiveLimits::from_context` dispatches on
revision, `validation::validate_*` dispatches on revision,
`decode_job_template` wraps its deserialization (`decode_as`) in a
revision match), but no second revision has been defined.

Enums that are marked `#[non_exhaustive]` today:

- `SpecificationRevision`
- `JobParameterType`
- `TemplateSpecificationVersion`
- `ModelExtension`
- `TaskParameterType`
- `FileType`
- `ModelError`

`EndOfLine`, `ObjectType`, and `DataFlow` are intentionally closed:
they represent decidable logical concepts (newline mode, filesystem
entity kind, data direction) whose sets of variants are not expected
to change.
