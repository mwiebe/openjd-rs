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
│   ├── step_param_space  — StepParameterSpaceIterator
│   ├── ChunkTaskIndex    — per-Task indices of the Tasks an Action ran (CONTROL_FLOW)
│   └── step_dependency_graph — StepDependencyGraph + friends
├── outputs               — CONTROL_FLOW output directive parser + collector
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
`template::Environment`, `template::EnvironmentScript`,
`template::EnvironmentActions`, `template::Action`,
`template::EmbeddedFile`, `template::StepScript`,
`template::StepActions`, `template::CancelationMode`,
`template::HostRequirements`, `template::AmountRequirement`,
`template::AttributeRequirement`, `template::AttributeValues` (an
attribute's `anyOf` or `allOf`: `List` of format strings, or, with
ENV_PARAMS, one `Expression`; see [template-types.md](template-types.md)),
`template::StepDependency`,
`template::SimpleAction`, `template::SimpleActionKind`, `template::Description`,
`template::ExtensionName`,
`template::OutputVariableDefinition`, `template::JobOutputDefinition`,
`template::StepEntry`, `template::StepLoop`, `template::LoopDefinition`,
`template::LoopVariableDefinition`, `template::LoopOutputVariableDefinition`,
`template::StepTemplateRef`,
`template::TaskParameterDefinition`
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

// decode_job_template, also returning template validation's warnings for a
// valid template (RFC 0011's null-discard warning, with CONTROL_FLOW).
pub fn decode_job_template_with_warnings(
    template: serde_json::Value,
    supported_extensions: Option<&[&str]>,
    caller_limits: &CallerLimits,
) -> Result<(JobTemplate, Vec<SubmissionWarning>), ModelError>;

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

`decode_job_template_with_warnings` returns, with the template, the
warnings template validation found, each a `SubmissionWarning` whose path is
relative to the Job Template, in the order validation found them. The one
warning today is RFC 0011's null-discard warning (§Validation item 7): a
`{{ }}` expression in a position where the Expression Language discards a
`null` silently, whose static type includes `nulltype` and that reads a
`T?` `Steps.*` value (see `specs/model/validation.md` § The null-discard
warning). A warning never makes the template invalid. `decode_job_template`
and `decode_template` drop the warnings; `openjd check` prints them.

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

// Also the type of template validation's warnings
// (decode_job_template_with_warnings), whose path is relative to the Job
// Template.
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

/// CONTROL_FLOW: advance pending Step `step_index` of `job` with `inputs`
/// (each producer in the Step's input_producers() whose state is known, on
/// every call). A caller error is a BindingError holding a
/// ModelError::Compatibility.
pub fn advance_step_binding(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    step_index: usize,
    inputs: &job::StepInputs,
    committed_task_count: u64,
) -> Result<job::Step, job::BindingError>;

/// CONTROL_FLOW: the `Steps.*` symbols (`Steps.<Step>.<Member>.<Name>`,
/// sorted, no repeats) that top-level Step `step_index`'s groups read,
/// known or not, from the template. Every advance_step_binding call needs
/// those of known groups again, so a caller can tell which producers'
/// TaskParam lists it must build. Empty for an index past the template's
/// top-level Steps.
pub fn step_group_inputs(job_template: &JobTemplate, step_index: usize) -> Vec<String>;

/// CONTROL_FLOW: merge the `Steps.*` values a bound Step's host-scope
/// fields read into its `resolved_symtab`. A symbol whose value `inputs`
/// refused to build (StepInputs::add_tasks_known_within) is stored as a
/// refused symbol (SymbolTable::set_refused), which fails the action whose
/// expression reads it. A caller error (Step not bound, a symbol not
/// concrete) is a ModelError::Compatibility.
pub fn attach_step_inputs(
    step: &job::Step,
    inputs: &job::StepInputs,
) -> Result<job::Step, ModelError>;

/// CONTROL_FLOW: the `Steps.*` symbols job output `output_index` reads
/// (`Steps.<Step>.<Member>.<Name>`, sorted, no repeats). Empty for an
/// output that reads none and for an index past the Job's outputs.
pub fn job_output_inputs(job: &job::Job, output_index: usize) -> Vec<String>;

/// CONTROL_FLOW: evaluate job output `output_index` with the `Steps.*`
/// values in `inputs`. Ok(None) for a null result (constraints not checked).
/// A ModelValidation error at `jobOutputDefinitions[i] -> value` (for
/// Submission at `JobTemplate -> jobOutputDefinitions[i] -> value` with
/// Environment Templates attached) fails the Job: the evaluation, the
/// conversion, a constraint property, or the Job's job output total over
/// `CallerLimits::max_job_output_bytes`. That total counts the new value and
/// the other outputs' `JobOutput::evaluated` values in `job`, so the caller
/// stores each result there. A ModelError::Compatibility is a caller error.
pub fn evaluate_job_output(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    output_index: usize,
    inputs: &job::StepInputs,
) -> Result<Option<openjd_expr::ExprValue>, ModelError>;

pub fn convert_environment_with_symtab(
    env: &template::Environment,
    symtab: Option<&SymbolTable>,
) -> job::Environment;

/// CONTROL_FLOW (RFC 0013): advance pending loop `loop_index` of `job` (its
/// enablement, bound, strand enumeration, and start groups) with its
/// dependencies in `inputs`.
/// A caller error is a BindingError holding a ModelError::Compatibility.
pub fn advance_loop_binding(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    inputs: &job::StepInputs,
) -> Result<job::Loop, job::BindingError>;

/// CONTROL_FLOW (RFC 0013): create iteration `progress.iteration`'s body
/// Step instances of strand `progress.strand` of bound loop `loop_index`,
/// each bound as far as the values concrete then allow. `inputs` holds the
/// loop's dependencies. An error fails the loop finally; its
/// BindingError::step is `<Loop>[<N>].<Step>` (`<Loop>[<strand>][<N>].<Step>`
/// with a parameterSpace).
pub fn start_iteration(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    progress: &job::LoopProgress,
    inputs: &job::StepInputs,
    committed_task_count: u64,
) -> Result<job::LoopIteration, job::BindingError>;

/// CONTROL_FLOW (RFC 0013): advance_step_binding for pending body Step
/// instance `body_index` of `iteration`. `inputs` holds the loop's
/// dependencies and the iteration's instances the instance reads.
pub fn advance_body_step_binding(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    progress: &job::LoopProgress,
    iteration: &job::LoopIteration,
    body_index: usize,
    inputs: &job::StepInputs,
    committed_task_count: u64,
) -> Result<job::Step, job::BindingError>;

/// CONTROL_FLOW (RFC 0013): evaluate the boundary of iteration
/// `progress.iteration` of strand `progress.strand` (loop outputs, until,
/// next, while, the bound, in that order). `inputs` holds the loop's
/// dependencies and every instance of the iteration. Succeeded is the
/// strand's end. A LoopError fails the loop finally, unless it is a caller
/// error (LoopError::is_caller_error).
pub fn evaluate_iteration_boundary(
    job_template: &JobTemplate,
    job_parameter_values: &JobParameterValues,
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    progress: &job::LoopProgress,
    inputs: &job::StepInputs,
) -> Result<job::BoundaryOutcome, job::LoopError>;

/// CONTROL_FLOW (RFC 0013): the `Steps.*` symbols of Steps and loops
/// outside loop `loop_index` that the loop reads: its groups, boundary, and
/// body Steps' groups, scripts and Step Environments (sorted, no repeats).
/// Empty for an index past the template's loops.
pub fn loop_inputs(job_template: &JobTemplate, loop_index: usize) -> Vec<String>;

/// CONTROL_FLOW (RFC 0013): end strand `strand` (0 without a
/// parameterSpace) of a bound loop, whose first `while` is false, once the
/// loop's dependencies are satisfied: the APPEND outputs' `minLength`
/// against `[]`, then zero iterations with LAST `null` and APPEND `[]`.
/// `job_template` is the one `job` was created from, which shapes the
/// error for Submission with attached Environment Templates.
pub fn end_without_iterations(
    job_template: &JobTemplate,
    job: &job::Job,
    loop_index: usize,
    strand: usize,
) -> Result<job::LoopResult, job::LoopError>;

/// CONTROL_FLOW (RFC 0013): the results of bound loop `loop_index`'s
/// strands before any has ended, one slot per strand, counting every
/// strand's start values for max_loop_memory_bytes. A caller error is a
/// ModelError::Compatibility.
pub fn loop_strand_results(job: &job::Job, loop_index: usize)
    -> Result<job::LoopStrandResults, ModelError>;

/// CONTROL_FLOW (RFC 0013): record that strand `strand` ended with `result`,
/// in any order, checking max_loop_memory_bytes with its outputs added (a
/// failure is final, LoopErrorField::ValueSize). A caller error (a strand
/// past the loop's or already ended, outputs not the loop's) is a
/// LoopError holding a ModelError::Compatibility.
pub fn end_strand(
    ctx: &ValidationContext,
    job: &job::Job,
    loop_index: usize,
    results: &mut job::LoopStrandResults,
    strand: usize,
    result: job::LoopResult,
) -> Result<(), job::LoopError>;

/// CONTROL_FLOW (RFC 0013): the loop's outputs once every strand has ended:
/// its one strand's without a parameterSpace; with one, each output the
/// list over the strands in parameter-space iteration order (`[]` for zero
/// strands). A strand that has not ended is a caller error.
pub fn collect_loop_outputs(
    job: &job::Job,
    loop_index: usize,
    results: job::LoopStrandResults,
) -> Result<IndexMap<String, ExprValue>, job::LoopError>;
```

[`create_job`] is the high-level entry point: it resolves the job name
(template scope), instantiates every step, runs the resolved-value
checks on the carried-forward session/task-scope fields
(action `command`/`args`/`timeout`/`cancelation`, environment
`variables`, embedded-file `data`, and the `let` bindings feeding them
— see the Resolved-Value Checks on Carried-Forward Fields section of
[job-creation.md](job-creation.md); every such failure across the
template is reported together in one `ModelError::ModelValidation`),
runs the final task-count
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
(`CallerLimits::max_eval_memory_bytes` / `max_eval_operations`). With `CONTROL_FLOW`, it copies each Step's
`outputVariables` onto `job::Step::output_variables`, decides each Job
Environment's `enableIf`, and binds each Step as far as the values concrete
at job creation allow, in dependency order: a Step may come back `Bound`,
`Skipped`, or `PendingInputs` (see [job-creation.md](job-creation.md)
§ Step input binding). Its own checks of the carried-forward fields see the
`Steps.*` symbols of each Step's direct dependencies, concrete or
unresolved. It also stores each `jobOutputDefinitions` entry in
`job::Job::outputs`, and evaluates each one whose `Steps.*` inputs are
concrete at creation; a job output that fails there fails `create_job` (see
[job-outputs.md](job-outputs.md)). Each loop (RFC 0013) becomes a
[`job::Loop`] in `job::Job::loops`, bound like a Step through its
enablement, bound, strand enumeration, and start groups; a loop group that fails at creation
fails `create_job`. Nothing of a loop's body Steps is evaluated at creation
(see [job-creation.md](job-creation.md) § Loops).

[`advance_step_binding`] moves a pending Step on as upstream values arrive:
it evaluates each group of the Step whose inputs are now concrete, `enableIf`
first, and returns the Step with more known, `Bound`, or `Skipped`, or the
first group that failed as a [`job::BindingError`]. [`attach_step_inputs`]
merges the concrete `Steps.*` values a bound Step's script and Step
Environments read into its `resolved_symtab`, recording the path-typed ones
in `job::Step::path_inputs`. Both take a [`job::StepInputs`] assembled with
`StepInputs::add_producer`.

[`advance_loop_binding`], [`start_iteration`], [`advance_body_step_binding`],
[`evaluate_iteration_boundary`], [`end_without_iterations`], [`end_strand`],
and [`collect_loop_outputs`] run a loop (RFC 0013 §Running a loop and
§Strands): the caller keeps a [`job::LoopProgress`] for each strand between
iterations, binds each iteration's body Step instances as it binds Steps,
records each strand's end in a [`job::LoopStrandResults`] (from
[`loop_strand_results`]), and adds a succeeded or skipped loop, or one whose
strands are known, to its consumers' inputs with
`StepInputs::add_loop_producer`. Every loop failure these return is final;
whether a body Task's failure is recoverable is the caller's decision. See
[job-creation.md](job-creation.md) § Loops.

[`job_output_inputs`] names the `Steps.*` symbols a job output waits on, and
[`evaluate_job_output`] evaluates it once they are concrete in a
[`job::StepInputs`]; the caller stores the result in
`job::JobOutput::evaluated`. See [job-outputs.md](job-outputs.md).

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
Step considers, except that with `CONTROL_FLOW` they are `None` until the
Step's Environment selection is applied, and for good for a skipped Step. A label must name its document unambiguously (at most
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
`if`/`else`, or, with `CONTROL_FLOW`, for an error that RFC 0011 Validation
item 10 or RFC 0013 Validation item 11 has template validation report
whatever skips the field: in a Step's own fields whatever its `enableIf`, in
a loop's body Steps, and in a loop's own expressions, such as its `until`,
which job creation evaluates only for a Step it runs, or never at Job
creation. Beyond that it is best effort: its errors are job
creation's, with its messages and paths, where it can know them, and it
may report fewer, name fewer Steps, or miss a check job creation makes (with
`CONTROL_FLOW`, job-creation.md lists where it reports fewer, more, or other
forms of them). A
known gap: a Step `let` binding or an aborting field that reads a Job
Parameter and fails for some or every allowed value hides, at job
creation, errors that `check_environment_templates` still reports. Its error is
of the form job creation's is: one `ModelValidation`, for `JobTemplate`
without an attachment and `Submission` with one, or the label check's
`DecodeValidation`, or, for Job Parameter definitions that do not merge, the
same `Compatibility` error as job creation's. On success it returns the
[`SubmissionWarning`]s, which job creation does not report: the conditions
§3.2.1 says an implementation should warn of, an attachment named like a
`jobEnvironments` entry (item 4) or like a `stepEnvironments` entry of a
Step (item 5), and an enabled `required: false` entry that names nothing
(item 2, which says only that it is ignored). With `CONTROL_FLOW` it makes
the per-Step checks of Environment selection (RFC 0011 `<Environment>` item
3) only for a Step known to be enabled (an ambiguous attachment's
parameters that no Step can supply included), and the errors in a Step's
own fields and the other attachment-level checks always (RFC 0011
Validation item 10). A warning displays as
`path: message`, as an error does. `ctx` gives the caller limits; the Job
Template is checked under its own profile, each attachment under its own.
[`known_environment_statuses`] returns what the same pass knows of each
Step's Environments, with `EnvironmentStatus::NotKnown` where it is decided
only when the Job is created, and reports nothing: one per Step template, in
`JobTemplate::step_templates()` order, so with `CONTROL_FLOW` a loop's body
Steps are included. `job::Job::steps` holds only the top-level Steps, so
when the template has a loop, the list is not index for index with
`Job::steps`. A submission
that passes can still be rejected at job creation. See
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
    pub job_output_definitions: Option<Vec<JobOutputDefinition>>,  // CONTROL_FLOW
    pub job_environments: Option<Vec<template::Environment>>,
    pub steps: Vec<template::StepEntry>,   // Steps and, with CONTROL_FLOW, loops (RFC 0013)
}
```

Methods on `JobTemplate`:

```rust
impl JobTemplate {
    pub fn name(&self) -> &FormatString;
    pub fn description(&self) -> Option<&str>;
    pub fn parameter_definitions_list(&self) -> &[JobParameterDefinition];
    /// The `jobOutputDefinitions`, empty when there are none.
    pub fn job_output_definitions_list(&self) -> &[JobOutputDefinition];

    /// The top-level Steps, in template order, without the loops. For a
    /// template without loops, index `i` of this iterator is entry `i`.
    pub fn top_level_steps(&self) -> impl Iterator<Item = &StepTemplate>;
    /// The loops (RFC 0013), in template order.
    pub fn loops(&self) -> impl Iterator<Item = &StepLoop>;
    /// Whether any entry of `steps` is a loop.
    pub fn has_loops(&self) -> bool;
    /// Every `StepTemplate`, top-level or in a loop's body, in template
    /// order with each loop's body in place of the loop.
    pub fn step_templates(&self) -> impl Iterator<Item = StepTemplateRef<'_>>;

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
    pub environment: template::Environment,
}

impl EnvironmentTemplate {
    pub fn environment(&self) -> &template::Environment;
    /// The template's revision and the extensions it lists, as
    /// `JobTemplate::profile` gives a Job Template's.
    pub fn profile(&self) -> ModelProfile;
    /// `ValidationContext::from_profile(self.profile())`.
    pub fn default_validation_context(&self) -> ValidationContext;
}
```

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

### CONTROL_FLOW Template Types (RFC 0011, RFC 0012)

`CONTROL_FLOW` adds `JobTemplate::job_output_definitions` (above) and fields to
`template::StepTemplate`:

```rust
pub struct template::StepTemplate {
    // ...existing fields...
    pub enable_if: Option<ExprField>,            // an expression field
    pub on_failure: Option<StepFailurePolicy>,   // `onFailure`; None is FAIL
    pub output_variables: Option<Vec<OutputVariableDefinition>>,
}

impl template::StepTemplate {
    /// Whether `on_failure` is `CONTINUE`: the Step catches each final
    /// failure of its Tasks and has a `Steps.<name>.TaskFailed` value
    /// (RFC 0011 §Continuing after Task failures).
    pub fn continues_on_failure(&self) -> bool;
}

/// RFC 0011 `<StepFailurePolicy>` (CONTROL_FLOW), in `types` and re-exported
/// at the crate root. Case-sensitive: `FAIL` and `CONTINUE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StepFailurePolicy {
    #[default] Fail, Continue,
}

impl StepFailurePolicy {
    pub fn as_spec_str(&self) -> &'static str;   // "FAIL", "CONTINUE"
    pub fn is_fail(&self) -> bool;               // the default, which a job::Step omits
}
impl Display for StepFailurePolicy;              // as_spec_str
```

A `<StepLoop>` has no `onFailure`: one is a decode error (see
[template-types.md](template-types.md) § StepEntry).

and two types. An Environment's `enableIf` is `ENV_PARAMS`'s `Option<ExprField>` (above),
and a Step's and a loop's `enableIf` and a loop's `while` and `until` use the same
`template::ExprField`.

```rust
/// One `<OutputVariableDefinition>`: the job parameter definition of the
/// declared type plus `collect` and `unit`.
#[derive(Debug, Clone)]
pub struct template::OutputVariableDefinition { /* private fields */ }

impl template::OutputVariableDefinition {
    pub fn name(&self) -> &str;
    pub fn job_param_type(&self) -> JobParameterType;
    pub fn collect(&self) -> OutputCollectMode;
    pub fn unit(&self) -> Option<&str>;
    pub fn description(&self) -> Option<&str>;
    /// The wrapped job parameter definition (name, description,
    /// constraint properties, and `objectType` for PATH types).
    pub fn definition(&self) -> &JobParameterDefinition;
    pub fn constraints(&self) -> &job::OutputConstraints;
    pub fn to_job_output_variable(&self) -> job::OutputVariable;
    pub fn check_constraints(&self, value: &openjd_expr::ExprValue) -> Result<(), String>;
    pub fn check_element(&self, element: &openjd_expr::ExprValue) -> Result<(), String>;
    pub fn check_length(&self, len: usize, at_exit: bool) -> Result<(), String>;
}

/// One `<JobOutputDefinition>`: the job parameter definition of the
/// declared type plus `value` and `unit`.
#[derive(Debug, Clone)]
pub struct template::JobOutputDefinition { /* private fields */ }

impl template::JobOutputDefinition {
    pub fn name(&self) -> &str;
    pub fn job_param_type(&self) -> JobParameterType;
    pub fn value(&self) -> &FormatString;
    pub fn unit(&self) -> Option<&str>;
    pub fn description(&self) -> Option<&str>;
    /// The wrapped job parameter definition (name, description,
    /// constraint properties, and `objectType` for PATH types).
    pub fn definition(&self) -> &JobParameterDefinition;
    pub fn constraints(&self) -> &job::OutputConstraints;
    /// The job-side form, with `evaluated: None`.
    pub fn to_job_output(&self) -> job::JobOutput;
}
```

`OutputVariableDefinition` and `JobOutputDefinition` implement `Deserialize`. A Step's and a loop's `enableIf`
and a loop's `while` and `until` decode a present `null` as
`Some(ExprField::Null)`, not `None`, so that validation reports it. See
[template-types.md](template-types.md) § CONTROL_FLOW Types.

### CONTROL_FLOW Loop Template Types (RFC 0013)

`JobTemplate::steps` holds `StepEntry`s. `create_job` binds each loop into a
[`job::Loop`] (see [job-creation.md](job-creation.md) § Loops).

```rust
/// One entry of `steps`: a `<StepLoop>` when the mapping has a `loop` key,
/// a `<StepTemplate>` otherwise.
#[derive(Debug, Clone)]
pub enum template::StepEntry {
    Step(StepTemplate),
    Loop(StepLoop),
}

impl template::StepEntry {
    pub fn name(&self) -> &str;
    /// Empty when there are none.
    pub fn dependencies(&self) -> &[StepDependency];
    pub fn enable_if(&self) -> Option<&ExprField>;
    pub fn as_step(&self) -> Option<&StepTemplate>;
    pub fn as_step_mut(&mut self) -> Option<&mut StepTemplate>;
    pub fn as_loop(&self) -> Option<&StepLoop>;
}

/// `<StepLoop>`: `deny_unknown_fields`, so `script`,
/// `hostRequirements`, `stepEnvironments`, and `let` are unknown fields.
#[derive(Debug, Clone, Deserialize)]
pub struct template::StepLoop {
    pub name: String,
    pub description: Option<Description>,
    pub enable_if: Option<ExprField>,
    pub dependencies: Option<Vec<StepDependency>>,
    /// Its strands: one per combination (RFC 0013 §Strands). No CHUNK[INT].
    pub parameter_space: Option<StepParameterSpaceDefinition>,
    pub loop_definition: LoopDefinition,            // serde name `loop`
    pub output_variables: Option<Vec<LoopOutputVariableDefinition>>,
}

impl template::StepLoop {
    /// Empty when there are none.
    pub fn variables(&self) -> &[LoopVariableDefinition];
    /// Empty when there are none.
    pub fn output_variables_list(&self) -> &[LoopOutputVariableDefinition];
    pub fn body(&self) -> &[StepTemplate];
}

/// `<LoopDefinition>`: `deny_unknown_fields`. A body entry with a `loop`
/// key fails to parse ("loops do not nest").
#[derive(Debug, Clone, Deserialize)]
pub struct template::LoopDefinition {
    pub variables: Option<Vec<LoopVariableDefinition>>,
    pub while_condition: Option<ExprField>,   // serde name `while`
    pub until_condition: Option<ExprField>,   // serde name `until`
    pub max_iterations: IntOrFormatString,
    pub steps: Vec<StepTemplate>,
}

/// `<LoopVariableDefinition>`: the job parameter definition of the
/// declared type plus `initial` and `next`.
#[derive(Debug, Clone)]
pub struct template::LoopVariableDefinition { /* private fields */ }

impl template::LoopVariableDefinition {
    pub fn name(&self) -> &str;
    pub fn job_param_type(&self) -> JobParameterType;
    pub fn initial(&self) -> &FormatString;
    pub fn next(&self) -> &FormatString;
    pub fn description(&self) -> Option<&str>;
    pub fn definition(&self) -> &JobParameterDefinition;
    pub fn constraints(&self) -> &job::OutputConstraints;
    /// Name, type, and constraints, for `check_constraints`.
    pub fn to_output_variable(&self) -> job::OutputVariable;
}

/// `<LoopOutputVariableDefinition>`: the job parameter definition of the
/// declared type plus `collect` (as written), `value`, and `unit`.
#[derive(Debug, Clone)]
pub struct template::LoopOutputVariableDefinition { /* private fields */ }

impl template::LoopOutputVariableDefinition {
    pub fn name(&self) -> &str;
    pub fn job_param_type(&self) -> JobParameterType;
    /// `None` when omitted; a valid template has `LAST` or `APPEND`.
    pub fn collect(&self) -> Option<OutputCollectMode>;
    pub fn value(&self) -> &FormatString;
    pub fn unit(&self) -> Option<&str>;
    pub fn description(&self) -> Option<&str>;
    pub fn definition(&self) -> &JobParameterDefinition;
    pub fn constraints(&self) -> &job::OutputConstraints;
    /// Name, type, `collect`, `unit`, and constraints, for
    /// `check_constraints`, `check_element`, and `check_length`.
    pub fn to_output_variable(&self) -> job::OutputVariable;
}

/// A `StepTemplate` with where it is, from `JobTemplate::step_templates`.
#[derive(Debug, Clone, Copy)]
pub struct template::StepTemplateRef<'a> {
    pub step: &'a StepTemplate,
    /// Its entry in `steps`: its own, or its loop's.
    pub entry_index: usize,
    /// Its index in its loop's body; `None` for a top-level Step.
    pub body_index: Option<usize>,
    pub step_loop: Option<&'a StepLoop>,
}

impl template::StepTemplateRef<'_> {
    /// `steps[i]`, or `steps[i] -> loop -> steps[j]` for a body Step.
    pub fn path(&self) -> Vec<PathElement>;
}
```

`StepEntry`, `StepLoop`, `LoopDefinition`, `LoopVariableDefinition`, and
`LoopOutputVariableDefinition` implement `Deserialize`. See
[template-types.md](template-types.md) § CONTROL_FLOW Loop Types and
[validation.md](validation.md) § Loops.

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
by both `INT` and `CHUNK[INT]`), the type of the two `ChunksDefinition`
count fields, and with `CONTROL_FLOW` the type of `LoopDefinition::max_iterations`. A JSON integer, an integer-valued float, or a string that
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

The job types below implement `Debug`, `Clone`, `PartialEq`, and `Hash`
(the step input binding helpers `StepInputs`, `ProducerState`, and
`BindingError` are working values, not parts of a job, and their derives
are listed with them) with the invariant `a == b ⇒ hash(a) == hash(b)`. Equality is
structural on the *created job*, not the source template: derived
state such as `resolved_symtab` participates, and since its transport
format preserves original float literals, jobs created from `1.0` vs
`1.00` parameter values compare unequal. Map-typed fields (`IndexMap`,
`HashMap`) compare order-insensitively and hash as key-sorted entries.
`f64` fields hash via `to_bits()` after normalizing `-0.0` to `0.0`,
consistent with `-0.0 == 0.0`. Types whose (transitive) fields include
`f64` — `Job`, `Step`, `StepParameterSpace`, `TaskParameter`,
`HostRequirements`, `AmountRequirement` — implement `PartialEq` but
not `Eq`, and so do the CONTROL_FLOW types that hold an
`openjd_expr::value::Float64` (which implements `PartialEq` and `Hash`
but not `Eq`): `OutputVariable`, `OutputConstraints`,
`OutputAllowedValues`, `OutputBound`, and `JobOutput`, as do `StepBinding`,
`PendingBinding`, and `GroupState`, which can hold a `StepParameterSpace` and
`HostRequirements`, and the RFC 0013 loop types `Loop`, `LoopBinding`,
`BoundLoop`, `LoopStart`, and `PendingLoopBinding`, which hold an
`OutputVariable` or an `ExprValue`.
The rest also implement `Eq`.

```rust
pub struct job::Job {
    pub name: String,
    pub description: Option<String>,
    pub extensions: Option<Vec<ModelExtension>>,
    pub parameters: IndexMap<String, JobParameter>,
    /// The top-level Steps, in template order (a loop's body Steps are not
    /// here).
    pub steps: Vec<Step>,
    /// CONTROL_FLOW loops (RFC 0013), in template order. `#[serde(default)]`,
    /// skipped when empty.
    pub loops: Vec<Loop>,
    pub job_environments: Option<Vec<Environment>>,
    /// The document declaring each `job_environments` entry, index for
    /// index: `None` with no Environment Template attached (every entry is
    /// the Job Template's). Serde: skipped when `None`.
    pub job_environment_documents: Option<Vec<Document>>,
    /// CONTROL_FLOW job outputs, in template order. `#[serde(default)]`,
    /// skipped when `None`.
    pub outputs: Option<Vec<JobOutput>>,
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
    /// Job), read as written. With CONTROL_FLOW, a pending or skipped Step
    /// whose Environment selection is not applied also has `None` statuses,
    /// so read it for a bound Step.
    #[must_use] pub fn entered_job_environments(&self, step: &job::Step) -> Vec<EnvironmentRef>;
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
    /// With CONTROL_FLOW, a pending Step's Environment selection is applied
    /// only once its `enableIf` is `true`: until then it is `None` and the
    /// selection is in `PendingBinding::environment_selection`, so a caller
    /// enters a Step's Environments only once it is bound.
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
    /// CONTROL_FLOW: the Step's output declarations, or `None`.
    pub output_variables: Option<Vec<OutputVariable>>,
    /// CONTROL_FLOW: the template's `onFailure` (`FAIL` when absent): with
    /// `CONTINUE` a final Task failure is caught, and a scheduler gives the
    /// Step's consumers `ProducerState::SucceededWithFailedTasks` when a
    /// Task failed. Serde: `onFailure`, skipped when `FAIL`.
    pub on_failure: StepFailurePolicy,
    /// CONTROL_FLOW: the binding state. A pending or skipped Step keeps
    /// `parameter_space` and `host_requirements` `None` and `resolved_symtab`
    /// the empty symbol table, and, until its `enableIf` is `true`, `environment_parameters` and
    /// `environment_statuses` `None` too.
    pub binding: StepBinding,
    /// CONTROL_FLOW: path-typed `Steps.*` values stored in
    /// `resolved_symtab` in submission form, recorded by
    /// `attach_step_inputs`.
    pub path_inputs: Vec<PathInput>,
}

impl job::Step {
    /// Whether the Step's Sessions enter the Job Environment (Environment of
    /// the Job) `name` of `document`: always when `environment_statuses` is `None`, else when
    /// it has an `Entered` row for it of a scope other than `Step`.
    /// Meaningful for a bound Step: with CONTROL_FLOW, a Step pending its
    /// `enableIf`, or skipped, has `None` statuses, since its Environment
    /// selection is not applied.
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
    /// CONTROL_FLOW: the Task count once Tasks are known (bound, or pending
    /// with `tasks: Known`); `Some(0)` when skipped; `None` otherwise,
    /// and for a Step without CONTROL_FLOW whose count does not fit a u64.
    pub fn tasks_known(&self) -> Option<u64>;
    /// CONTROL_FLOW: what is known of a pending Step, per group; `None`
    /// for a bound or skipped Step.
    pub fn binding_report(&self) -> Option<BindingReport>;
    /// CONTROL_FLOW: the producers whose `Steps.*` symbols the Step reads:
    /// in its script and Step Environments, and for a pending Step in any
    /// group, known or not. What a caller passes on each binding call.
    /// Sorted; empty for a skipped Step.
    pub fn input_producers(&self) -> Vec<String>;
    /// CONTROL_FLOW: the `Steps.<Step>.<Member>.<Name>` symbols the Step
    /// reads in its script and Step Environments (which attach_step_inputs
    /// needs concrete) and, while pending, those its groups wait on.
    /// Sorted; empty for a skipped Step.
    pub fn input_symbols(&self) -> Vec<String>;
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
    pub step_template_dependency_index: usize, // 0-based, in the Step template's `dependencies`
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
| `NotKnown` | Only from `known_environment_statuses`, never from job creation: decided when the Job is created, by an `enableIf` not known before then, or the Step has an error from §7.4.1 steps 2–4. |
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
    pub script: Option<EnvironmentScript>,
    pub variables: Option<HashMap<String, FormatString>>,
    /// Filtered symbol table with only the symbols this environment references,
    /// which job creation writes for every Environment, a Step Environment's
    /// from its Step's scope, except in a CONTROL_FLOW Job, whose Step
    /// Environments' tables are empty (their symbols are in the Step's; see
    /// job-creation.md § create_job). Serde: required, a JSON array.
    pub resolved_symtab: SerializedSymbolTable,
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
    pub on_exit: Option<Action>,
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

### CONTROL_FLOW Job Types (RFC 0011, RFC 0012)

Re-exported from `job`. Every new `job::Step` field has `#[serde(default)]` and is
skipped when it holds its default, so a Step serialized without these fields
deserializes, and a Step without `CONTROL_FLOW` features serializes without them.

```rust
#[derive(Debug, Clone, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::OutputVariable {
    pub name: String,
    /// Serialized as "type" with the spec string ("LIST[INT]"), read
    /// case-insensitively.
    pub param_type: JobParameterType,
    pub collect: OutputCollectMode,           // skipped when ONCE
    pub unit: Option<String>,
    pub constraints: OutputConstraints,       // skipped when empty
}

impl job::OutputVariable {
    /// One Task's whole value: its type, then the declared constraints
    /// (for a list: minLength, maxLength, and every element).
    pub fn check_constraints(&self, value: &ExprValue) -> Result<(), String>;
    /// One element reported under `collect: APPEND`. Errors for a
    /// scalar type.
    pub fn check_element(&self, element: &ExprValue) -> Result<(), String>;
    /// The length of a list being collected under APPEND: maxLength
    /// always, minLength only when `at_exit`. Errors for a scalar type.
    pub fn check_length(&self, len: usize, at_exit: bool) -> Result<(), String>;
}

/// The constraint properties the definition declared, and only those.
/// Every field is skipped when `None`.
#[derive(Debug, Clone, Default, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::OutputConstraints {
    pub allowed_values: Option<OutputAllowedValues>,
    pub min_value: Option<OutputBound>,
    pub max_value: Option<OutputBound>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub item: Option<Box<OutputConstraints>>,
}

impl job::OutputConstraints {
    pub fn is_empty(&self) -> bool;
}

/// Externally tagged in lowercase: {"int": [1, 2]}, {"string": ["a"]}.
#[derive(Debug, Clone, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum job::OutputAllowedValues {
    Int(Vec<i64>),
    Float(Vec<openjd_expr::value::Float64>),
    String(Vec<String>),
}

/// Externally tagged in lowercase: {"int": 1}, {"float": 0.5}.
#[derive(Debug, Clone, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum job::OutputBound {
    Int(i64),
    Float(openjd_expr::value::Float64),
}

/// Internally tagged on "state": BOUND, PENDING_INPUTS, SKIPPED; a
/// PENDING_INPUTS value holds the PendingBinding's fields beside "state".
#[derive(Debug, Clone, Default, PartialEq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "SCREAMING_SNAKE_CASE", rename_all_fields = "camelCase")]
pub enum job::StepBinding {
    #[default]
    Bound,
    PendingInputs(PendingBinding),
    Skipped,
}

impl job::StepBinding {
    pub fn is_bound(&self) -> bool;
}

#[derive(Debug, Clone, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::PendingBinding {
    pub enablement: GroupState<()>,
    pub tasks: GroupState<Option<StepParameterSpace>>,
    pub host_requirements: GroupState<Option<HostRequirements>>,
    pub remaining: GroupState<()>,
    /// The Step's Environment selection while its `enableIf` is not
    /// decided; `None` once applied, or when it has nothing to apply.
    /// Skipped when `None`.
    pub environment_selection: Option<EnvironmentSelection>,
    /// The entered Environments' host requirements from the applied
    /// selection, for the host selection group; skipped when empty.
    pub environment_host_requirements: Vec<EnvironmentHostRequirements>,
    /// The wrap-hook layers of the entered Job Environments, for the
    /// remaining group's single-wrap-layer check; skipped when empty.
    pub wrap_layers: Vec<String>,
    /// The producers any group reads, sorted; skipped when empty.
    pub producers: Vec<String>,
}

/// CONTROL_FLOW with ENV_PARAMS (RFC 0011 `<Environment>` item 3): a Step's
/// Environment selection, worked out at job creation for every Step and
/// applied once its `enableIf` is `true`. Each field is skipped when
/// empty; an unknown key is rejected when read. See
/// [job-creation.md](job-creation.md) § Environment selection.
#[derive(Debug, Clone, Default, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct job::EnvironmentSelection {
    /// The Job's Environments only (attached and `jobEnvironments`); applied,
    /// it becomes Step::environment_statuses, whose `Entered` ones
    /// Job::entered_job_environments lists. None when empty or with errors.
    pub environment_statuses: Option<StepEnvironmentStatuses>,
    pub environment_parameters: Option<Vec<EnvironmentParameterValues>>,
    pub host_requirements: Vec<EnvironmentHostRequirements>,
    /// The entered Environments', after the Step's own once applied; empty with errors.
    pub discarded_host_requirements: Vec<DiscardedHostRequirement>,
    pub wrap_layers: Vec<String>,
    /// Applying the selection fails the Step's enablement group with these.
    pub errors: Vec<SelectionError>,
    /// `JobTemplate`, or `Submission` with Environment Templates attached.
    pub model: String,
}
impl job::EnvironmentSelection {
    /// Nothing to apply: no statuses, values, host requirements, discards, layers, or errors.
    #[must_use] pub fn is_empty(&self) -> bool;
}

/// One error of an `EnvironmentSelection`, at its path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::SelectionError {
    pub path: Vec<PathElement>,   // relative to the Job Template, or document-first
    pub message: String,
}

/// One entered Environment's requirements resolved for a Step (§3.3.3).
#[derive(Debug, Clone, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::EnvironmentHostRequirements {
    pub label: String,        // `<path> -> hostRequirements (Environment '<name>')`
    pub requirements: HostRequirements,
}

/// Externally tagged in camelCase: {"waiting": {"on": [...]}}, {"known": ...}.
#[derive(Debug, Clone, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum job::GroupState<T> {
    /// `on`: the group's own `Steps.<Step>.<Member>.<Name>` inputs that are
    /// not concrete, sorted (not counting the enablement group's).
    Waiting { on: Vec<String> },
    Known(T),
}

impl<T> job::GroupState<T> {
    pub fn is_known(&self) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive] // TASK_DEPENDENCIES would add a Task graph group
pub enum job::MaterializationGroup {
    Enablement,
    TaskEnumeration,
    HostSelection,
    Remaining,
    /// A loop's `maxIterations` (RFC 0013).
    LoopBound,
    /// A loop's `parameterSpace`, which enumerates its strands (RFC 0013).
    StrandEnumeration,
    /// A loop's `initial` values and first `while`, per strand (RFC 0013).
    LoopStart,
}
/// "enablement", "Task enumeration", "host selection", "remaining",
/// "bound", "strand enumeration", "start".
impl Display for job::MaterializationGroup;

/// What a BindingError is about: a Step (or a loop's body Step
/// instance), or a loop's own groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum job::BindingSubject {
    Step,
    Loop,
}

/// A group that failed, which fails its Step (or loop) at once.
#[derive(Debug)]
pub struct job::BindingError {
    pub step: String,
    pub subject: BindingSubject,
    pub group: MaterializationGroup,
    pub errors: Vec<ModelError>,
    /// The Step or loop as bound before the failure, when its Tasks or
    /// strands were known by then (RFC 0011 §How a Step is bound, item 3);
    /// the caller swaps it in so its TaskParam symbols stay concrete.
    pub known_before_failure: Option<KnownBeforeFailure>,
}
impl job::BindingError {
    /// Every error is a ModelError::Compatibility: a caller error, which
    /// does not fail the Step. `false` when `errors` is empty.
    pub fn is_caller_error(&self) -> bool;
}
/// "Step '<step>' failed in its <group> group:" (for a caller error,
/// "Binding Step '<step>' was refused in its <group> group:") then each
/// error on its own line; for a loop, "Loop '<step>' failed ..." and
/// "Binding loop '<step>' was refused ..."
impl Display for job::BindingError;
impl std::error::Error for job::BindingError;

/// BindingError::known_before_failure: a Step (or body Step instance) whose
/// Tasks are known, or a loop with a parameterSpace whose strands are,
/// `PendingInputs` with the failed group `Waiting` and each other group
/// `Known` if it evaluated before the failure (in any call). Set by
/// advance_step_binding, advance_loop_binding and advance_body_step_binding;
/// never by start_iteration.
#[derive(Debug, Clone)]
pub enum job::KnownBeforeFailure {
    Step(Box<job::Step>),
    Loop(Box<job::Loop>),
}

#[derive(Debug, Clone, Copy)]
pub enum job::ProducerState<'a> {
    /// Tasks known, not finished: TaskParam and TaskRawParam only.
    TasksKnown,
    /// Each Task's outputs, in iteration order (chunking disabled), or none
    /// for a producer that declares no output variables. A producer whose
    /// onFailure is CONTINUE gets a TaskFailed of all false.
    Succeeded { task_outputs: &'a [outputs::TaskOutputs] },
    /// A producer whose onFailure is CONTINUE succeeded after one or more
    /// of its Tasks failed finally: its Output and RawOutput values are
    /// null, and its TaskFailed is `task_failed` (one flag per Task, in
    /// iteration order, at least one true). `None`: the caller did not
    /// build the flags because they are over the limit; only
    /// add_producer_within takes it, and only when it refuses TaskFailed,
    /// which is exactly when task_failed_fits_within is false for that
    /// StepInputs (it is whenever task_failed_fits is false). A caller
    /// error: a producer not bound or not CONTINUE, flags
    /// not one per Task or none true, or `None` where the value fits with
    /// what is held.
    SucceededWithFailedTasks { task_failed: Option<&'a [bool]> },
    /// As Succeeded, but a declared output no Task's map holds stays
    /// unknown (for a caller simulating the producer with some outputs),
    /// and so does a CONTINUE producer's TaskFailed.
    Given { task_outputs: &'a [outputs::TaskOutputs] },
    /// Every symbol of the producer is null.
    Skipped,
}

/// What one TaskFailed flag is charged against the expression memory
/// limit, 512 bytes, in place of the one byte EXPR counts: its worst cost
/// on a path a flag travels, rounded up (job-creation.md has the
/// measurements). At the default limit, with nothing else held, a Step
/// with one INT or CHUNK[INT] parameter has a TaskFailed of at most
/// 192,307 Tasks.
pub const job::TASK_FAILED_FLAG_BYTES: u128 = 512;

/// Whether `producer`'s Steps.<Step>.TaskFailed value (a list[bool] of one
/// flag per Task, charged 64 bytes and TASK_FAILED_FLAG_BYTES a flag, or
/// the bool of a Step without a parameterSpace, one flag) fits the
/// expression memory limit alone, with nothing held: the charge
/// StepInputs::task_failed_fits_within makes, which no StepInputs exceeds.
/// A caller that records which Tasks failed records them only when it is
/// true.
pub fn job::task_failed_fits(producer: &Step, max_eval_memory_bytes: Option<usize>) -> bool;

#[derive(Debug, Clone, Default)]
/// Each producer's values are shared between clones (an `Arc`), so a clone
/// costs a pointer per producer.
pub struct job::StepInputs { /* private */ }

impl job::StepInputs {
    pub fn new() -> Self;
    /// Add or replace a producer's `Steps.*` values, typed as RFC 0011
    /// §The `Steps.*` scope table types them. Path-typed values are held
    /// only in their Raw form, in the Posix format the model evaluates in
    /// with their text unchanged, whatever their format (a URI, or a
    /// Windows submitter's path, whose path operations then parse it as
    /// POSIX; see job-creation.md). TasksKnown on a skipped producer is
    /// Skipped. A caller error is a ModelError::Compatibility. The
    /// TaskParam and TaskFailed lists are built whatever their size
    /// (add_producer_within bounds them).
    pub fn add_producer(&mut self, producer: &Step, state: ProducerState<'_>)
        -> Result<(), ModelError>;
    /// add_producer(producer, TasksKnown), unless the producer's TaskParam
    /// lists need more than the expression memory limit together (None:
    /// EXPR's default), alone or with the lists this StepInputs already
    /// holds from other producers added with a bound, as EXPR counts a list
    /// when any expression reads it: per parameter 64 bytes and, per Task,
    /// 8 for an INT or the value's size otherwise (job-creation.md; the
    /// total is an openjd-rs limit).
    /// Then the lists are not built: the symbols are
    /// concrete with no value, and refusal() names why; an expression
    /// that reads one fails when it reads it, and one that only mentions
    /// it in a branch it does not take does not (see job-creation.md).
    pub fn add_tasks_known_within(&mut self, producer: &Step,
        max_eval_memory_bytes: Option<usize>) -> Result<(), ModelError>;
    /// add_producer(producer, state), except that the TaskParam and
    /// TaskRawParam lists are not built (refusal() names why) when they
    /// would pass the limit as add_tasks_known_within judges it, and a
    /// CONTINUE producer's TaskFailed list (Succeeded and
    /// SucceededWithFailedTasks) is not built when, charged
    /// TASK_FAILED_FLAG_BYTES a flag after its own TaskParam lists when
    /// those are built and with every list held, it would pass the limit
    /// (task_failed_fits_within); the outputs of Succeeded,
    /// SucceededWithFailedTasks and Given are added either way.
    /// add_tasks_known_within is this with TasksKnown.
    pub fn add_producer_within(&mut self, producer: &Step,
        state: ProducerState<'_>, max_eval_memory_bytes: Option<usize>)
        -> Result<(), ModelError>;
    /// Whether add_producer_within would build `producer`'s TaskFailed if
    /// it were added to this StepInputs now as Succeeded or
    /// SucceededWithFailedTasks: the same charge, made by the same
    /// function. A caller that builds the flags first asks it just before
    /// adding the producer and gives the flags exactly when it is true, so
    /// it never gives None where they fit. Implies task_failed_fits.
    pub fn task_failed_fits_within(&self, producer: &Step,
        max_eval_memory_bytes: Option<usize>) -> bool;
    /// Why a concrete TaskParam, TaskRawParam or TaskFailed symbol has no
    /// value: its producer was added with add_producer_within (or
    /// add_tasks_known_within) over the limit.
    pub fn refusal(&self, symbol: &str) -> Option<&str>;
    /// Add or replace a loop's (RFC 0013) `Output` and `RawOutput` symbols:
    /// each value converted to Loop::output_expr_type (no per-Task list; a
    /// list over the strands with a parameterSpace); a LAST output may be
    /// null, except under Succeeded for an until loop (it ran at least one
    /// iteration) or a loop with a parameterSpace; a path-typed one only in
    /// its Raw form unless null. With a parameterSpace, also `TaskParam` and
    /// `TaskRawParam` lists, one element per strand; StrandsKnown adds only
    /// those. Skipped: every symbol null. A caller error is a
    /// ModelError::Compatibility. The lists are built whatever their size.
    pub fn add_loop_producer(&mut self, producer: &Loop, state: LoopProducerState<'_>)
        -> Result<(), ModelError>;
    /// add_loop_producer, with the TaskParam lists refused (concrete, no
    /// value) when they would take this StepInputs over the expression
    /// memory limit, as add_producer_within refuses a Step's.
    pub fn add_loop_producer_within(&mut self, producer: &Loop,
        state: LoopProducerState<'_>, max_eval_memory_bytes: Option<usize>)
        -> Result<(), ModelError>;
    /// A loop's outputs alone, for Succeeded or Given, checked as
    /// add_loop_producer checks them: its TaskParam lists are not built,
    /// and those already held are kept (StrandsKnown later keeps the
    /// outputs), for a caller that builds the lists only for a reader.
    pub fn add_loop_outputs(&mut self, producer: &Loop, state: LoopProducerState<'_>)
        -> Result<(), ModelError>;
    /// The concrete value of `Steps.<Step>.<Member>.<Name>` (or
    /// `Steps.<Step>.TaskFailed`); `null` for any
    /// symbol of a skipped producer; `None` when not concrete and for a
    /// path-typed Output or TaskParam (derived on the worker host).
    pub fn get(&self, symbol: &str) -> Option<&ExprValue>;
    /// Concrete, including a path-typed Output or TaskParam whose Raw twin
    /// is, and a symbol whose value was refused (refusal() names why).
    pub fn is_concrete(&self, symbol: &str) -> bool;
    /// The producers added, sorted.
    pub fn producers(&self) -> impl Iterator<Item = &str>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum job::GroupReport {
    Known,
    Waiting { on: Vec<String>, for_enablement: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct job::BindingReport {
    pub enablement: GroupReport,
    pub tasks: GroupReport,
    pub host_requirements: GroupReport,
    pub remaining: GroupReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct job::PathInput {
    pub symbol: String,
    /// Serialized as "type" with its spelling, e.g. "list[path]".
    pub ty: openjd_expr::ExprType,
}
```

Job outputs (`job::Job::outputs`). Like `job::Job`, they implement `Serialize` but
not `Deserialize`, because `openjd_expr::ExprValue` does not.

```rust
#[derive(Debug, Clone, PartialEq, Hash)]
pub struct job::JobOutput {
    /// Name, type, unit, and declared constraints; serialized inline with
    /// the other fields. Its `collect` is always ONCE.
    pub declaration: OutputVariable,
    /// `objectType` of a PATH or LIST[PATH] output; skipped when None.
    pub object_type: Option<ObjectType>,
    pub description: Option<String>,          // skipped when None
    pub value: FormatString,
    /// None while pending; skipped when None.
    pub evaluated: Option<JobOutputValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum job::JobOutputValue {
    /// Serialized as {"state": "VALUE", "value": <ExprValue>}.
    Value(ExprValue),
    /// The value evaluated to `null`: the output has no value. Serialized
    /// as {"state": "NULL"}.
    Null,
}

impl Serialize for job::JobOutput;      // one plain struct (see job-types.md)
impl Serialize for job::JobOutputValue;

impl job::JobOutputValue {
    pub fn value(&self) -> Option<&ExprValue>;
}

/// `Some(v)` → `Value(v)`, `None` → `Null`, as `evaluate_job_output`
/// returns them.
impl From<Option<ExprValue>> for job::JobOutputValue;
```

See [job-types.md](job-types.md) § CONTROL_FLOW fields, which has an example of the
serialized form, and [job-outputs.md](job-outputs.md).

### CONTROL_FLOW Loop Job Types (RFC 0013)

Re-exported from `job`. A loop is `Serialize` but not `Deserialize`, like `job::Job`,
because its bound values are `openjd_expr::ExprValue`s. The working values a caller
keeps while a loop runs (`LoopProgress`, `LoopIteration`, `BoundaryOutcome`,
`LoopResult`, `LoopStrandResults`, `LoopError`) are not parts of a job and are not serialized. See
[job-types.md](job-types.md) § Loops and [job-creation.md](job-creation.md) § Loops.

```rust
#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct job::Loop {
    pub name: String,
    pub description: Option<String>,          // skipped when None
    /// Its index in the template's `steps` list.
    pub entry_index: usize,
    pub dependencies: Option<Vec<StepDependency>>,   // skipped when None
    pub condition: LoopCondition,
    /// One strand per combination of a parameterSpace. Skipped when false.
    pub has_parameter_space: bool,
    /// Declarations: name, type, constraints. Skipped when empty.
    pub variables: Vec<OutputVariable>,
    /// Declarations: name, type, collect (LAST or APPEND), unit,
    /// constraints. Skipped when empty.
    pub output_variables: Vec<OutputVariable>,
    /// The body Steps' names, in body order.
    pub body: Vec<String>,
    pub binding: LoopBinding,
    /// Each body Step's Environment selection, index for index with
    /// `body`, which each instance applies once its `enableIf` is `true`.
    /// Empty, and skipped, when no body Step has one to apply.
    pub body_environment_selections: Vec<EnvironmentSelection>,
}

impl job::Loop {
    /// Some(0) when skipped; None otherwise (not known until it ends).
    pub fn tasks_known(&self) -> Option<u64>;
    /// Per group, for a pending loop; None otherwise.
    pub fn binding_report(&self) -> Option<LoopBindingReport>;
    /// The producers its own groups read, sorted; empty unless pending.
    pub fn input_producers(&self) -> Vec<String>;
    pub fn output_variable(&self, name: &str) -> Option<&OutputVariable>;
    /// The strand enumeration result once known: Some(None) without a
    /// parameterSpace, Some(Some(space)) once its strands are known, None
    /// before and for a skipped loop.
    pub fn strands_known(&self) -> Option<Option<&StepParameterSpace>>;
    /// A loop output's type as its consumers read it: the declared type, or
    /// a list over the strands of it with a parameterSpace.
    pub fn output_expr_type(&self, decl: &OutputVariable) -> openjd_expr::ExprType;
    /// The `Steps.<Step>.<Member>.<Name>` symbols `expression` references,
    /// sorted, by symbol collection (RFC 0013 §Retries and re-runs). A
    /// caller error (no such loop in the template, variable, or output) is
    /// a ModelError::Compatibility.
    pub fn expression_inputs(&self, job_template: &JobTemplate,
        expression: &LoopExpression) -> Result<Vec<String>, ModelError>;
}

/// Serialized "WHILE" or "UNTIL".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum job::LoopCondition { While, Until }

/// Internally tagged on "state": BOUND, PENDING_INPUTS, SKIPPED.
#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
pub enum job::LoopBinding {
    Bound(BoundLoop),
    PendingInputs(PendingLoopBinding),
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
pub struct job::BoundLoop { /* private fields: only loop binding builds one */ }
impl job::BoundLoop {
    /// 1 to 1,000; it bounds each strand.
    pub fn max_iterations(&self) -> u32;
    /// The strands, for a loop with a parameterSpace (serialized as
    /// `parameterSpace`, skipped when None).
    pub fn parameter_space(&self) -> Option<&StepParameterSpace>;
    /// Each strand's start values, by position: one without a parameterSpace.
    pub fn strands(&self) -> &[LoopStart];
    pub fn strand_count(&self) -> usize;
    /// Strand `strand`'s loop parameters, in declaration order (empty
    /// without a parameterSpace); None past the strands.
    pub fn strand_parameters(&self, strand: usize) -> Option<TaskParameterSet>;
}

/// Hash by hand: `initial` entries sorted by name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct job::LoopStart {
    /// Each `initial`, converted, in declaration order.
    pub initial: IndexMap<String, ExprValue>,
    /// The first `while`; None for an `until` loop. Skipped when None.
    pub first_while: Option<bool>,
}
impl job::LoopStart {
    /// false when the first `while` is false (zero iterations).
    pub fn has_iterations(&self) -> bool;
}

#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
pub struct job::PendingLoopBinding {
    pub enablement: GroupState<()>,
    pub bound: GroupState<u32>,
    /// Known(None) without a parameterSpace.
    pub strand_enumeration: GroupState<Option<StepParameterSpace>>,
    /// Every strand's start values, by position.
    pub start: GroupState<Vec<LoopStart>>,
    pub producers: Vec<String>,               // skipped when empty
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct job::LoopBindingReport {
    pub enablement: GroupReport,
    pub bound: GroupReport,
    pub strand_enumeration: GroupReport,
    pub start: GroupReport,
}

/// A running strand's state between iterations, kept by the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct job::LoopProgress {
    /// The strand's position (0 without a parameterSpace).
    pub strand: usize,
    /// What the loop's other strands hold, for max_loop_memory_bytes.
    pub other_strands_bytes: usize,
    pub iteration: u32,
    /// `Loop.<V>` for `iteration`.
    pub values: IndexMap<String, ExprValue>,
    /// Each loop output so far: LAST the last value (null before the
    /// first), APPEND the list (`[]` before the first). Not committed.
    pub outputs: IndexMap<String, ExprValue>,
}
impl job::LoopProgress {
    /// Strand 0's iteration 0, nothing held elsewhere; None unless bound.
    pub fn new(job_loop: &Loop) -> Option<Self>;
    /// Strand `strand`'s iteration 0 with its `initial` values, and what
    /// `results` holds; None unless the loop is bound and has the strand.
    pub fn for_strand(job_loop: &Loop, strand: usize,
        results: Option<&LoopStrandResults>) -> Option<Self>;
}

/// The ended strands' outputs, by position (see end_strand).
#[derive(Debug, Clone, PartialEq)]
pub struct job::LoopStrandResults { /* private fields */ }
impl job::LoopStrandResults {
    pub fn strand_count(&self) -> usize;
    pub fn ended(&self) -> usize;
    pub fn is_ended(&self, strand: usize) -> bool;
    /// Every strand's start values and the ended strands' outputs, as
    /// max_loop_memory_bytes counts them.
    pub fn held_bytes(&self) -> usize;
}

#[derive(Debug, Clone, PartialEq)]
pub struct job::LoopIteration {
    pub loop_name: String,
    /// The strand's position, and its label with a parameterSpace.
    pub strand: usize,
    pub strand_label: Option<String>,
    pub index: u32,
    /// One instance per body Step, in body order.
    pub steps: Vec<Step>,
}
impl job::LoopIteration {
    /// `<Loop>[<N>].<Step>`, or `<Loop>[<label>][<N>].<Step>` with a
    /// parameterSpace; None past the body.
    pub fn instance_name(&self, body_index: usize) -> Option<String>;
}

/// A strand's loop parameters as `<Name>=<value>, ...`, each value cut at
/// STRAND_LABEL_VALUE_CHARS characters and the label at STRAND_LABEL_CHARS,
/// ending `...` where cut.
pub fn job::strand_label(parameters: &TaskParameterSet) -> String;
pub const job::STRAND_LABEL_VALUE_CHARS: usize = 64;
pub const job::STRAND_LABEL_CHARS: usize = 256;

/// The charge per strand, per element of a list over the strands, and the
/// copies of a strand's loop parameter values charged at their size
/// (see job-creation.md § Loops, Limits).
pub const job::STRAND_BYTES: u128 = 8192;
pub const job::STRAND_ELEMENT_BYTES: u128 = 2048;
pub const job::STRAND_VALUE_COPIES: u128 = 12;
/// strands x (STRAND_BYTES + elements x STRAND_ELEMENT_BYTES)
/// + STRAND_VALUE_COPIES x parameter_value_bytes, saturating: the one
/// charge for strands.
pub fn job::strand_charge(strands: u64, elements_per_strand: u64,
    parameter_value_bytes: u128) -> u128;
/// The memory_size of every strand's loop parameter values together.
pub fn job::strand_parameter_value_bytes(space: &StepParameterSpace)
    -> Result<u128, ModelError>;

#[derive(Debug, Clone, PartialEq)]
pub enum job::BoundaryOutcome {
    Continue(LoopProgress),
    Succeeded(LoopResult),
}

#[derive(Debug, Clone, PartialEq)]
pub struct job::LoopResult {
    pub iterations: u32,
    pub ended_by: LoopEnd,
    /// Each loop output's committed value, in declaration order.
    pub outputs: IndexMap<String, ExprValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum job::LoopEnd { Until, While, ZeroIterations }

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum job::LoopErrorField {
    OutputValue(String), Until, Next(String), While, MaxIterations,
    MinLength(String), ValueSize,
    /// The caller's arguments (a caller error).
    Inputs,
}
impl Display for job::LoopErrorField;

/// A loop failed at an iteration boundary or when it ended, which is final;
/// or, when is_caller_error(), a refused call that says nothing about the loop.
#[derive(Debug)]
pub struct job::LoopError {
    pub loop_name: String,
    /// The strand's label with a parameterSpace; None otherwise.
    pub strand: Option<String>,
    /// None after zero iterations.
    pub iteration: Option<u32>,
    pub field: LoopErrorField,
    pub errors: Vec<ModelError>,
}
impl job::LoopError {
    /// `errors` is not empty and every error is a ModelError::Compatibility
    /// (a caller error).
    pub fn is_caller_error(&self) -> bool;
}
/// "Loop '<L>' failed at the boundary of iteration <N>, in <field>:" (with
/// " strand [<label>]" after the name for a strand; or
/// "after zero iterations"; for a caller error "Evaluating the boundary of
/// iteration <N> of loop '<L>' was refused, in <field>:", or "Ending loop
/// '<L>' without iterations was refused, ..."), then each error on its own
/// line.
impl Display for job::LoopError;
impl std::error::Error for job::LoopError;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum job::LoopExpression {
    EnableIf, ParameterSpace, Initial(String), While, Until, Next(String),
    OutputValue(String),
}

#[derive(Debug, Clone, Copy)]
pub enum job::LoopProducerState<'a> {
    /// The strands of a loop with a parameterSpace are known: its TaskParam.
    StrandsKnown,
    Succeeded { outputs: &'a IndexMap<String, ExprValue> },
    /// As Succeeded, but a declared output `outputs` lacks stays unknown.
    Given { outputs: &'a IndexMap<String, ExprValue> },
    Skipped,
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

pub struct job::StepDependency {
    pub depends_on: String,
}
```

## Output Values (`outputs::*`, CONTROL_FLOW)

The `openjd_output_var` directive parser and the collector that turns one
Action's directives into each Task's output values (RFC 0012 §Output
emission). No I/O. See [outputs.md](outputs.md).

```rust
/// RFC 0012 §Limits item 2: the least `max_bytes` a runtime may pass.
pub const outputs::MIN_OUTPUT_BYTES_LIMIT: usize = 1_048_576;

/// The text after `openjd_output_var:`, parsed. Borrows from the payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum outputs::OutputDirective<'a> {
    /// `json` is unparsed, without surrounding spaces and tabs.
    Inline { name: &'a str, task: Option<i64>, json: &'a str },
    /// `path` is the text after `@` without trailing spaces and tabs; never empty.
    File { name: &'a str, task: Option<i64>, path: &'a str },
}

impl<'a> outputs::OutputDirective<'a> {
    pub fn name(&self) -> &'a str;
    pub fn task(&self) -> Option<i64>;
}

/// Grammar only (line terminator already removed). A task selector
/// outside the i64 range is a `Grammar` error.
pub fn outputs::parse_output_directive(payload: &str)
    -> Result<outputs::OutputDirective<'_>, outputs::OutputError>;

/// One Task's values, by output name, in declaration order.
pub type outputs::TaskOutputs = IndexMap<String, ExprValue>;

#[derive(Debug, Clone)]
pub struct outputs::OutputCollector { /* private */ }

impl outputs::OutputCollector {
    /// `chunk`: the chunk's CHUNK[INT] values in iteration order, or
    /// `None` for an unchunked Step. A repeated value is a `Selector` error;
    /// `collect: APPEND` on a non-list type is a `Declaration` error.
    /// `path_mapper`: the Session's own mapper, built from its full,
    /// unfiltered rules.
    pub fn new(
        declared: &[job::OutputVariable],
        max_bytes: usize,
        path_mapper: std::sync::Arc<openjd_expr::path_mapping::PathMapper>,
        worker_format: openjd_expr::path_mapping::PathFormat,
        chunk: Option<Vec<i64>>,
    ) -> Result<Self, outputs::OutputError>;
    /// Declared name; selector present iff chunked and in the chunk; a
    /// ONCE output not yet reported for that Task.
    pub fn check_name(&self, name: &str, task: Option<i64>) -> Result<(), outputs::OutputError>;
    /// `max_bytes` less the Task's held size, not counting a LAST value
    /// this one would replace.
    pub fn remaining_bytes_for(&self, name: &str, task: Option<i64>) -> usize;
    /// Repeats `check_name`; converts `json` (inline text, or a file's
    /// whole content when `from_file`), reverse-maps PATH values, checks
    /// constraints, applies the collect mode, counts the size. Returns the
    /// value (ONCE/LAST) or the new element (APPEND). State is unchanged
    /// on `Err`.
    pub fn accept(&mut self, name: &str, task: Option<i64>, json: &[u8], from_file: bool)
        -> Result<ExprValue, outputs::OutputError>;
    /// At exit: ONCE/LAST values present and APPEND minLength met for
    /// every Task. Keyed by CHUNK[INT] value in chunk order (`None` when
    /// unchunked).
    pub fn finish(self)
        -> Result<IndexMap<Option<i64>, outputs::TaskOutputs>, outputs::OutputError>;
}

/// `Display` is the message. It may quote an inline value's text and the
/// converted value that is invalid, but never an `@` file's text as such.
/// Quoted text and an appended EXPR coercion message are cut to 200
/// characters with control characters escaped. See outputs.md § Errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct outputs::OutputError { /* private */ }

impl outputs::OutputError {
    pub fn kind(&self) -> outputs::OutputErrorKind;
    pub fn message(&self) -> &str;
}
impl std::fmt::Display for outputs::OutputError;
impl std::error::Error for outputs::OutputError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum outputs::OutputErrorKind {
    Grammar, Undeclared, Selector, Repeated, Json, FileContent,
    Conversion, Path, Constraint, Size, Missing, Declaration,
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
    ControlFlow,       // RFC 0011, RFC 0012, RFC 0013 — "CONTROL_FLOW" (requires ENV_PARAMS and EXPR; Job Templates only)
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
    /// Each top-level Step, loop, and loop body Step (RFC 0013) counts once.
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
    /// With CONTROL_FLOW, checked as each Step's Tasks become known.
    pub max_task_count: Option<u64>,
    /// The Task count of one Step, checked when its Tasks become known.
    pub max_step_task_count: Option<u64>,
    /// Checked in create_job for every Step's script, the Job Template's own
    /// jobEnvironments (not attached ones) and every Step Environment, a
    /// loop's body Steps (CONTROL_FLOW) included. With
    /// CONTROL_FLOW every Step Environment counts as written, disabled or not.
    pub max_step_script_size: Option<usize>,
    /// JSON-encoded size of each `job::Environment` of the created Job,
    /// its `resolved_symtab` included (for a Step Environment, the
    /// Step-scope symbols it references; with CONTROL_FLOW, an empty table).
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
    /// Bytes of output values each Task holds (CONTROL_FLOW, RFC 0012
    /// §Limits item 2). Enforced only at run time, when mirrored into
    /// `SessionLimits`. `None` = `outputs::MIN_OUTPUT_BYTES_LIMIT`
    /// (1 MiB); the runtime raises a smaller value to it.
    pub max_task_output_bytes: Option<usize>,
    /// Total bytes of one loop's variable and output values, as JSON
    /// (CONTROL_FLOW, RFC 0013 §Limits item 4), checked after `initial` and
    /// at each boundary after the outputs and after `next`. `None` = no
    /// limit.
    pub max_loop_value_bytes: Option<usize>,
    /// Bytes of memory one loop's values take (CONTROL_FLOW), an
    /// openjd-rs limit the RFCs do not state: each value, list element and
    /// JSON value as a 64-byte slot plus its heap allocations (string
    /// buffers, kept float spellings), the variable and output values 12
    /// times, and the body Step instances' resolved symbol tables once each
    /// and the largest more times for its running Task. Checked as each
    /// `initial`, output `value` and `next` is evaluated and as each body
    /// Step instance is bound. `None` = no limit.
    pub max_loop_memory_bytes: Option<usize>,
    /// Total bytes of a Job's current job output values, as JSON
    /// (CONTROL_FLOW, RFC 0011 §Job outputs item 7), checked as each output
    /// is evaluated, at job creation and by `evaluate_job_output`. `None` =
    /// no limit.
    pub max_job_output_bytes: Option<usize>,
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
/// after `UPPER_SNAKE_CASE` → Rust-identifier conversion. Also the type of
/// a CONTROL_FLOW output variable. `Serialize` and `Deserialize` use the
/// variant names (`"Int"`, `"ListString"`), not the spec strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// Hash since CONTROL_FLOW: job::JobOutput holds one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ObjectType {
    File, Directory,
}

#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DataFlow {
    None, In, Out, Inout,
}

/// RFC 0012 `<OutputCollectMode>` (CONTROL_FLOW). Case-sensitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OutputCollectMode {
    #[default] Once, Last, Append,
}

impl OutputCollectMode {
    pub fn as_spec_str(&self) -> &'static str;   // "ONCE", "LAST", "APPEND"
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

    /// Incompatible env-template parameter merges (§1.2.1); a create_job
    /// context that does not cover the template; with CONTROL_FLOW, a caller
    /// error in step input binding (advance_step_binding,
    /// StepInputs::add_producer, attach_step_inputs) and in running a loop
    /// (RFC 0013: advance_loop_binding, start_iteration,
    /// advance_body_step_binding, evaluate_iteration_boundary,
    /// end_without_iterations, StepInputs::add_loop_producer,
    /// Loop::expression_inputs).
    Compatibility(String),

    /// The `specificationVersion` field named a revision this library
    /// does not support.
    UnsupportedSchema(String),
}
```

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

    /// The Tasks the set `next` last returned covers, each with its
    /// CHUNK[INT] value (None without one) and its index in per-Task order
    /// (chunking disabled, the order of a producer's Steps.* lists), found
    /// from where the set is in each parameter's range, never from its
    /// values: a chunk is a window of its range's consecutive values, so a
    /// value a list repeats is a Task each time it occurs in the window,
    /// and Tasks whose values repeat others' are found at their own
    /// indices. Empty before the first `next`, after `reset`, and for a
    /// space without per-Task indices (whose space with chunking disabled
    /// cannot be built, as when its Task count does not fit a u64). O(1) a
    /// Task.
    pub fn last_tasks(&self) -> Box<dyn Iterator<Item = (Option<i64>, u64)> + '_>;
    /// How many Tasks the set next last returned covers, without walking
    /// them: last_tasks' count, or for a space without per-Task indices the
    /// count last_tasks cannot give.
    pub fn last_task_count(&self) -> Option<u64>;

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

### `ChunkTaskIndex` (CONTROL_FLOW)

Re-exported at the crate root and from `job`. Built lazily: `take` walks the per-Task
iteration only as far as the Task it is asked for, so in-order Actions cost O(1) amortized
each and a run that stops early never walks the rest of a large space. Maps each Task an
Action ran to its index in
the Step's per-Task iteration order (`new_with_chunk_override(space, Some(1))`), the
order of a producer's `Steps.*` lists and of `ProducerState::Succeeded`. A chunked Step's
session reports outputs keyed by `CHUNK[INT]` value, not position (a chunk's values are
sorted, a list range iterates in written order), so a caller uses this to place them.

```rust
pub struct ChunkTaskIndex { /* private fields */ }

impl ChunkTaskIndex {
    /// Index the Tasks of `space`, iterated with chunking disabled. Walks
    /// nothing yet.
    pub fn new(space: &job::StepParameterSpace) -> Result<Self, ModelError>;
    /// The number of Tasks, with chunking disabled.
    pub fn task_count(&self) -> u64;
    /// The space's `CHUNK[INT]` parameter, if any.
    pub fn chunk_parameter_name(&self) -> Option<&str>;
    /// The next unused index of the Task with `CHUNK[INT]` value `value`
    /// (`None` for a space without one) in the Action whose Task parameter
    /// values are `action`; `None` when no unused Task matches. The walk
    /// stops at the Task count, so no index past it is ever given.
    pub fn take(&mut self, action: &TaskParameterSet, value: Option<i64>) -> Option<usize>;
}
```

A Task is keyed by the values of the other Task parameters (fixed within a chunk), each
with its type, compared by name in any order, and its `CHUNK[INT]` value. A key can repeat
(a `STRING` range `[a, a]`), so each has a queue of indices handed out in order; Tasks with
the same key have identical parameters, so which gets which index is not observable.

## Step Dependency Graph

```rust
#[derive(Debug)]
pub struct StepDependencyEdge {
    pub origin: usize,     // node index of the depended-upon Step or loop
    pub dependent: usize,  // node index of the depending Step or loop
}

/// Whether a node is a top-level Step or a loop (CONTROL_FLOW, RFC 0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepNodeKind { Step, Loop }

#[derive(Debug)]
pub struct StepDependencyNode {
    /// Into `job.steps` for a Step, into `job.loops` for a loop.
    pub step_index: usize,
    pub kind: StepNodeKind,
    pub name: String,
    pub in_edges: Vec<usize>,   // indices into the edges vector
    pub out_edges: Vec<usize>,
}

/// Directed acyclic graph over an instantiated job's top-level Steps and
/// loops, nodes in template order (node `i` is `job.steps[i]` for a Job
/// without loops). Built from their `dependencies`.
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
    /// Returns node indices. Fails with a descriptive cycle path if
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
    /// Today: `("attr.worker.os.family", ["linux", "windows", "macos"])`
    /// and `("attr.worker.cpu.arch", ["x86_64", "arm64"])`.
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
- `outputs::OutputErrorKind`, so a later change can split a kind without
  breaking callers that match on it
- `job::MaterializationGroup`, which `TASK_DEPENDENCIES` would extend with a
  Task graph group

`EndOfLine`, `ObjectType`, and `DataFlow` are intentionally closed:
they represent decidable logical concepts (newline mode, filesystem
entity kind, data direction) whose sets of variants are not expected
to change.

The `CONTROL_FLOW` enums are closed too, while the extension is a draft:
`OutputCollectMode` (RFC 0012's three modes), `StepFailurePolicy` (RFC 0011's two
`onFailure` values), `job::StepBinding` (RFC 0011's three
binding states), `job::OutputAllowedValues` / `job::OutputBound` (the
value kinds the constraint properties take), and `outputs::OutputDirective`
(RFC 0012's two directive forms), `job::GroupState` and `job::GroupReport`
(the two states of a group), `job::JobOutputValue` (a value or `null`), `job::ProducerState` and `job::LoopProducerState` (the states a producer
contributes inputs in, including `Given`, the state of a producer a caller simulates
with some of its outputs). A change to the RFCs that adds
a variant is a breaking change to these, which the crate's pre-1.0 version
allows, as does a new producer state a caller such as `openjd run` needs.
