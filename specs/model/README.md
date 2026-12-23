# openjd-model Crate Specifications

Design specifications for the `openjd-model` crate — the Rust implementation of the
Open Job Description template model.

This crate implements parsing, validation, and instantiation of OpenJD job and environment
templates per the [2023-09 Template Schemas](https://github.com/OpenJobDescription/openjd-specifications/wiki/2023-09-Template-Schemas)
specification. It was inspired by the Python reference implementation
([openjd-model-for-python](https://github.com/OpenJobDescription/openjd-model-for-python))
but redesigned for Rust's type system and performance characteristics.

## Document Index

| Document | Description |
|----------|-------------|
| [architecture.md](architecture.md) | Crate structure, module layout, dependency graph, and key design decisions |
| [public-api.md](public-api.md) | Reference for every public type, function, and re-export |
| [public-api.txt](public-api.txt) | Generated listing of every public item and signature, checked by CI (`scripts/check_public_api.sh`) |
| [template-types.md](template-types.md) | Unresolved template types (deserialized from YAML, format strings unevaluated) |
| [job-types.md](job-types.md) | Instantiated job types (fully resolved, output of `create_job`) |
| [outputs.md](outputs.md) | `CONTROL_FLOW` output values: the `openjd_output_var` directive parser and the output collector |
| [job-outputs.md](job-outputs.md) | `CONTROL_FLOW` job outputs: `jobOutputDefinitions`, their scope, evaluation at job creation, `job_output_inputs` and `evaluate_job_output` |
| [parameters.md](parameters.md) | Job and task parameter type systems, value coercion, constraint checking |
| [parsing.md](parsing.md) | Template decoding pipeline: YAML/JSON → version dispatch → serde → validation |
| [validation.md](validation.md) | Multi-pass validation pipeline: limits, structure, extensions, format strings |
| [job-creation.md](job-creation.md) | Job creation pipeline: parameter merging, preprocessing, symbol table, instantiation |
| [parameter-space.md](parameter-space.md) | Lazy parameter space iteration: node tree, combination expressions, chunking |
| [step-dependencies.md](step-dependencies.md) | Step dependency graph: construction, topological sort, cycle detection |
| [capabilities.md](capabilities.md) | Standard capability constants, name validation functions, regex patterns |
| [error-handling.md](error-handling.md) | Error types, structured error paths, validation error accumulation |

## Two-Phase Type System

The crate's central architectural pattern is a two-phase type system that mirrors the two
stages of the job lifecycle:

1. **`template::*` types** — A template file (JSON or YAML) is parsed and validated according
   to the specification revision and extensions it declares. The result is a typed template
   struct with `FormatString` fields still unevaluated. This phase catches structural errors,
   constraint violations, and invalid variable references before any parameter values are involved.

2. **`job::*` types** — A validated template is combined with specific job parameter values
   and the Environment Templates a scheduler attaches, if any, via `create_job()`, to produce a
   runnable job (`check_environment_templates()` runs the checks of job creation that need no Job
   Parameter values). Template-scope format strings are resolved
   to concrete values; session/task-scope strings remain as `FormatString` for evaluation
   at runtime when the execution environment is known.

This separation reflects the job lifecycle: a template is a reusable artifact that is validated
once, then instantiated into many jobs with different parameter values. The two type phases
exist because a template definition and a concrete job instance are fundamentally different
things.

## Relationship to the Python Library

The Rust crate mirrors the Python library's public API surface but diverges in implementation:

- **Validation**: Python uses Pydantic model validators; Rust uses a multi-pass pipeline with
  explicit `ValidationErrors` accumulation after serde deserialization.
- **Type dispatch**: Python uses Union types over version-specific Pydantic models; Rust uses
  enums and direct struct types with `#[serde(deny_unknown_fields)]`.
- **Parameter space**: Python's `StepParameterSpaceIterator` mutates a passed-in dict to avoid
  allocation; Rust's version uses index arithmetic on a node tree for zero-allocation random access.
- **Error formatting**: Both produce Pydantic-compatible error paths for consistency with existing
  tooling and error message expectations.

## Specification Version Coverage

Currently implements `2023-09` with extensions:
- `TASK_CHUNKING` (RFC 0001)
- `REDACTED_ENV_VARS` (RFC 0003)
- `FEATURE_BUNDLE_1` (RFC 0004)
- `EXPR` (RFC 0005)
- `WRAP_ACTIONS` (RFC 0008) — full schema and runtime support. Wrap-action
  routing tests live in `crates/openjd-sessions/tests/integration/test_wrap_actions.rs`.
  Re-materialization of the wrap environment's embedded files on each task
  run (needed to resolve `Env.File.*` inside `onWrapTaskRun` scripts) is a
  follow-up.
- `ENV_PARAMS` (RFC 0010) — decode and template validation ([validation.md](validation.md)),
  job creation with or without attached Environment Templates and `check_environment_templates`
  ([job-creation.md](job-creation.md#environments-and-their-values-env_params)), the
  openjd-sessions runtime
  ([session.md](../sessions/session.md#enter-with-environment-parameter-values-env_params)), and
  the CLI ([../cli/run.md](../cli/run.md)). The Python reference does not implement it, so there
  is no Python behavior to match.
- `CONTROL_FLOW` (RFC 0011, RFC 0012, RFC 0013, draft) — a template that lists
  `CONTROL_FLOW` must also list `ENV_PARAMS` and `EXPR` (validation pass 12). Template
  validation covers the `outputVariables` and Step `enableIf` schema, the extension gate and
  the structural rules (pass 12), the `Steps.*` scope with `enableIf` typed `bool` (pass 8),
  and every template-validation rule of RFC 0013 loops ([validation.md](validation.md)
  § Loops). Each Step's Environment selection (RFC 0011 `<Environment>` item 3) is worked out
  at job creation and applied once the Step's `enableIf` is `true`, and the checks whose
  outcome depends on whether a Step runs are made before job creation only for a Step known to
  be enabled ([job-creation.md](job-creation.md#environment-selection-control_flow),
  [validation.md](validation.md#known-to-be-enabled-control_flow)). Step input binding is
  progressive: `create_job` decides each `enableIf` and evaluates each materialization group
  whose inputs are concrete, and `advance_step_binding`, `StepInputs`, and
  `attach_step_inputs` finish a pending Step as upstream values arrive
  ([job-creation.md](job-creation.md#step-input-binding-control_flow)). `create_job` binds
  each loop into `job::Job::loops`, and `advance_loop_binding`, `start_iteration`,
  `advance_body_step_binding`, `evaluate_iteration_boundary`, and `end_without_iterations`
  run one ([job-creation.md](job-creation.md#loops-control_flow-rfc-0013)).
  `jobOutputDefinitions` are validated, `create_job` evaluates those whose inputs are
  concrete, and `evaluate_job_output` evaluates the rest ([job-outputs.md](job-outputs.md)).
  The `outputs` module parses `openjd_output_var` directives and collects a Task's values
  ([outputs.md](outputs.md)), and `ChunkTaskIndex` places the outputs of a chunked Step's
  Tasks in per-Task iteration order ([public-api.md](public-api.md#chunktaskindex-control_flow)).
  The openjd-sessions runtime recognizes the directive
  ([../sessions/README.md](../sessions/README.md)), and `openjd run` simulates binding, loops,
  and job output evaluation ([../cli/run.md](../cli/run.md#control_flow-the-scheduler-simulator)).
  The Python reference does not implement it, so there is no Python behavior to match.
