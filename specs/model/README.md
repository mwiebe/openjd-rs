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
- `SERVICE` (RFC 0009) — implemented. The `<Service>` schema (one `services`
  list per document, `externalServices` on a Job Template, the §9 sub-objects
  incl. `dependencies` and `<ServiceRequirement>`), the extension gating and
  the prerequisites (`SERVICE` requires `EXPR` and `ENV_PARAMS`), the §9.9 structural checks (incl. `completedTasks`
  required when `maxRestarts` > 0), the `<StepDependency>` forms (`dependsOn`
  / `step` a Step, `service` a Service, `environment` an Environment — the last
  also in a Job Template Service's `dependencies`; exactly one;
  `DependencyTarget`; the `service` key gated without `SERVICE`; wrong-key
  hints), the Job Environments each Service's Sessions enter (every `ALWAYS`
  one and every `BY_DEFAULT` one it does not decline, plus the `ON_REQUEST` ones it requests, less
  any whose `enableIf` is false for it or that its `exclusiveGroup` rule leaves out, exactly as for
  a Step; `template::Entrances`), Service scope
  computed from those `dependencies` and entrances (`template::service_scope`:
  the four §9.1 rules, cycle detection over the combined Step/Service/Job-
  Environment dependency graph, unused-Service rejection), the four
  `onWrapService*` hooks and Template Schemas §4.3 WRAP_ACTIONS constraint 6, the Environment
  Template root changes (`$schema`, optional `environment`, "at least one of"); the `Service.*` /
  `Service.File.*` format-string scope with the §9 scope rules (an inline Service visible to a Step
  or Service that lists it in `dependencies` and to Job Environments that list it, required
  Services' declared ports, no `Service.*` in any field resolved at job creation, §9 visibility
  rule, §9 job-creation exclusion) and their diagnostics (`service_diagnostics.rs`), the
  `WrappedService.*` wrap-hook variables, pass-8 validation of every format string and `let` inside
  a Service, job creation of Services (`job::Service` with its computed `scope`, `dependencies`, the
  Job Environments it enters (`environment_statuses`, `Job::service_entered_job_environments`) with its own `environment_parameters`, `enters_job_environment`, and combined
  `host_requirements`; `Job::services`, `Job::external_services`, resolved `<Service>.let` and
  numeric fields, job-side Service hooks), the runtime-facing `job::service_symbols` builders, and,
  in `create_job` with attached Environment Templates, the §1.2.2 external Services listed before the Job's
  `services`, each with its §9.1 scope over the combined Job and stamped with its `job::Document`,
  requirement matching with `RequirementBinding`s, the §4.3 WRAP_ACTIONS constraint 6 check, and
  per-document profiles via `EnvironmentTemplate::profile`; see
  [template-types.md](template-types.md), pass 8 "Service scopes", passes 10 and 12, and
  "Submission-time checks" in [validation.md](validation.md), "Services (SERVICE)" in
  [job-creation.md](job-creation.md#services-service), and [job-types.md](job-types.md). Execution
  lives in `openjd-sessions` (`ServiceSession`) and orchestration in `openjd-cli` (`openjd run`,
  which calls `create_job`), which passes each Service's own
  `job::Service::environment_parameters` (one per entered Environment) as
  `ServiceSessionConfig::environment_parameters`.
- `ENV_DAEMON` (RFC 0014, unreleased) — decode, template validation and job creation; no runtime.
  The schema: `ports`, `healthCheck` and `restartPolicy` on `<Environment>`
  (`EnvironmentDaemonPort`, `ServiceHealthCheck`, `EnvironmentDaemonRestartPolicy`), and
  `onDaemonRun`, `onDaemonHealthCheck`, `onWrapDaemonRun` and `onWrapDaemonHealthCheck` on
  `<EnvironmentActions>` (`WrapHookScope::Daemon`). Template validation: the `EXPR` prerequisite,
  the gating of each field, Template Schemas §4.6 constraints 2 to 7 (pass 13 and pass 10), the
  `Env.Port.*` scope (pass 8), and the §4.6.3 rules on wrapped daemons for the Sessions known to
  enter both Environments. Job creation carries the daemon's fields on `job::Environment`, checks
  its format string numbers with the submitted values, and checks §4.6.3 over the combined Job.
  `openjd-sessions` runs the daemon of an Environment a Session enters
  ([../sessions/daemons.md](../sessions/daemons.md)), resolving those numbers with the Session's
  table. See [template-types.md](template-types.md),
  [validation.md](validation.md#pass-13-env_daemon-rfc-0014), and
  [job-creation.md](job-creation.md).
- `COLOCATED_SERVICE` (RFC 0014, unreleased) — decode, template validation and job creation;
  openjd-model has no runtime for it. The schema: `placement` on `<Service>`
  (`ServicePlacement`, `ANY_HOST` or `WITH_CONSUMERS`), kept on `job::Service::placement`.
  Template validation: the `SERVICE` prerequisite, the gating of `placement`, and Template
  Schemas §9.10 constraints 1 and 3 (pass 14). Job creation checks constraint 1 over the
  combined Job (constraint 2) and the combined attribute check of §9.10, and
  `check_environment_templates` makes the first with what is certain before the values are
  known. `openjd run` runs a `WITH_CONSUMERS` Service as the host instance of its one host (see
  [run.md](../cli/run.md#services-placed-with-their-consumers-colocated_service)). See
  [validation.md](validation.md#pass-14-colocated_service-rfc-0014) and
  [job-creation.md](job-creation.md#placement-colocated_service).
