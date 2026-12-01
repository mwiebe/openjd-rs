# summary Command

## Purpose

`openjd summary <path>` prints summary information about a job template: its parameters,
steps, task counts, environments, and dependencies. It can summarize the entire job or a
single step. The command instantiates the job (resolving parameters and creating the job
object) to produce accurate task counts that reflect parameter space expansion.

## Interface

```
openjd summary <PATH> [--step <STEP>] [-p <KEY=VALUE>]... [--extensions <EXT>] [--output <FMT>]
```

### Arguments

| Argument | Type | Required | Description |
|----------|------|----------|-------------|
| `path` | `PathBuf` | Yes | Path to the job template file |
| `--step` | `Option<String>` | No | Print summary for this step only |
| `-p`, `--parameter` | `Vec<String>` | No | Job parameters (`Key=Value`, `file://path`, or inline JSON) |
| `--extensions` | `Option<String>` | No | Comma-separated extension names |
| `--output` | `String` | No | Output format: `human-readable` (default), `json`, `yaml` |

### SummaryArgs Struct

```rust
#[derive(Args)]
pub struct SummaryArgs {
    pub path: PathBuf,
    #[arg(long)]
    pub step: Option<String>,
    #[arg(short = 'p', long = "parameter")]
    pub parameters: Vec<String>,
    #[arg(long = "extensions")]
    pub extensions: Option<String>,
    #[arg(long = "output", value_parser = ["human-readable", "json", "yaml"], default_value = "human-readable")]
    pub output: String,
}
```

## Execution Pipeline

```
execute(args)
  │
  ├── Read and parse template (same pattern as check: common::read_input_file)
  ├── Resolve extensions list
  ├── decode_job_template()
  │
  ├── Preserve parameter definition order from template
  │   └── param_order: Vec<String> from job_template.parameter_definitions_list()
  │
  ├── Parse CLI parameters via run::parse_cli_parameters()
  ├── Resolve job_template_dir and current_working_dir
  ├── preprocess_job_parameters() → param_values
  ├── create_job() → Job
  │     context: job_template.default_validation_context() with
  │     common::caller_limits() layered on — the same limits the decode
  │     ran under (see run.md § Session Configuration / check.md § Caller-Limits Policy)
  │
  └── Dispatch on --step
      ├── Some(step_name) → output_step_summary(&job, step_name, output_format)
      └── None → output_job_summary(&job, &param_order, output_format)
```

## Parameter Definition Order

The summary preserves the order in which parameters are defined in the template file. This
is important for human-readable output — users expect to see parameters in the order they
wrote them, not sorted alphabetically or in hash map iteration order.

The implementation captures the order from `job_template.parameter_definitions_list()` before
job creation (which stores parameters in a `HashMap`), then uses that order vector when
iterating over `job.parameters` for display.

## Task Count Calculation

`step_total_tasks()` computes the total number of tasks for a step by constructing a
`StepParameterSpaceIterator` with a chunk override of 1. The chunk override ensures that
chunked parameters (CHUNK[INT]) are counted as individual tasks rather than chunks, giving
the true task count.

```rust
fn step_total_tasks(step: &job::Step) -> Result<u64, String> {
    match &step.parameter_space {
        None => Ok(1),
        Some(ps) => StepParameterSpaceIterator::new_with_chunk_override(ps, Some(1))
            .map(|it| it.len())
            .map_err(|e| format!("Step '{}': {e}", step.name)),
    }
}
```

Steps with no parameter space have exactly 1 task (the implicit single task).

Task counts are `u64`, the type of `StepParameterSpaceIterator::len`, so they are exact on
every target, including one where `usize` is 32 bits. The job summary's total is their
checked sum: when it passes `u64::MAX` (two steps of 2^63 tasks) the command fails with
`Job '<name>' has more than 18446744073709551615 tasks in total, so the total cannot be
reported.` rather than printing a wrapped total. A single step can have more than
`u64::MAX` tasks too (a chunked step: the job has its chunks, but counting one task per value
overflows); the summary then fails with `Step '<name>': Validation error: Total parameter
space size overflow: the product of parameter dimensions is too large.` rather than reporting
a count.

## Job Summary Output

`output_job_summary()` collects and displays:

1. **Parameters** — Name, type, and resolved value for each job parameter, in template
   definition order.
2. **Totals** — Total steps, total tasks (sum across all steps), total environments
   (root + step environments).
3. **Per-step details** — Name, description, task count, task parameter definitions
   (name and type), environment count, dependency count.
4. **Environments** — Root (job-level) and step-level environments with names and parent
   context.

### Human-Readable Format

```
--- Summary for 'MyJob' ---

Parameters:
  - Frames (STRING): 1-100
  - OutputDir (PATH): /output

Total steps: 2
Total tasks: 101
Total environments: 1

--- Steps in 'MyJob' ---

1. 'Render' (100 total Tasks)
  Task parameters:
    - Frame (INT)
  1 environments

2. 'Encode' (1 total Tasks)
  1 dependencies


--- Environments in 'MyJob' ---
  - RenderEnv (from 'Render')
```

### JSON Format

The JSON output includes a `status` and `message` field for consistency with the Python
CLI's `OpenJDCliResult` pattern, plus structured data for all summary fields.
`print_cli_result` writes it with `serde_json::to_string_pretty`, which indents 2 spaces.
The objects are `serde_json::Map`s, and without serde_json's `preserve_order` feature a
`Map` keeps its keys in byte-wise order, so every object's keys are listed in that order.

Besides `status`, `message` and `name`, the job summary object has `parameter_definitions`
(each `{"name", "description", "type", "value"}`, `description` omitted when the template
gives none, `value` present even when it is empty), `total_steps`, `total_tasks`,
`total_environments`, `root_environments` (each `{"name", "parent"}`) and `steps`. Each
step has `name`, `description`, `total_tasks`, `parameter_definitions` (each `{"name",
"type"}`), and `environments` and `dependencies`, which are the number of step
environments and of dependencies. `parameter_definitions`, `total_environments`,
`root_environments` and each step's `description`, `parameter_definitions`, `environments`
and `dependencies` are omitted when empty or zero.

Besides `status` and `message`, the step summary object (`--step`) has `job_name`,
`step_name`, `total_tasks`, `total_parameters` and `total_environments`, which are always
present, and `dependencies` (each `{"step_name"}`) and `parameter_definitions` (each
`{"name", "type"}`), which are omitted when empty. It does not list the step's
environments; only the human-readable output does.

### YAML Format

The YAML output contains the same structured data as JSON, serialized via
`serde_saphyr::to_string()`. Both formats share the same `serde_json::Value` construction
code, so they are always in sync.

## Step Summary Output

`output_step_summary()` displays details for a single step:

- Total tasks, total task parameters, total environments
- Dependencies (step names)
- Parameter definitions (name and type)
- Environments (name, parent step, description)

The step is looked up by name in `job.steps`. If the step name doesn't match any step,
an error is returned with the job name for context.

## Internal Types

Three private structs organize the collected summary data:

```rust
struct StepInfo {
    name: String,
    description: Option<String>,
    total_tasks: u64,
    task_params: Vec<(String, String)>,  // (name, type_name)
    envs: Vec<String>,
    deps: Vec<String>,
}

struct ParamInfo {
    name: String,
    description: Option<String>,
    param_type: String,
    value: String,
}

struct EnvInfo {
    name: String,
    description: Option<String>,
    parent: String,
}
```

These are display-oriented — they hold string representations ready for output, not the
original model types. Task parameters are sorted alphabetically by name for deterministic
output.

## Task Parameter Type Names

`task_param_type_name()` maps `job::TaskParameter` variants to their specification string
names:

| Variant | Display Name |
|---------|-------------|
| `Int` | `INT` |
| `Float` | `FLOAT` |
| `String` | `STRING` |
| `Path` | `PATH` |
| `ChunkInt` | `CHUNK[INT]` |

## Differences from Python CLI

| Aspect | Python | Rust |
|--------|--------|------|
| Result type | `OpenJDJobSummaryResult` / `OpenJDStepSummaryResult` dataclasses | `JobSummaryResult` / `StepSummaryResult` structs implementing `CliResult` |
| Output decorator | `@print_cli_result` handles format dispatch | The shared `print_cli_result` function in `src/common.rs` |
| JSON/YAML parity | Identical structured output in both | Identical — same value, different serializer |
| JSON and YAML key order | Dataclass field order | Byte-wise order of the key names |
| JSON indentation | 4 spaces (`json.dumps(..., indent=4)`) | 2 spaces (`serde_json::to_string_pretty`) |
| YAML string quoting | Single quotes around a string that would read as another type (`value: '3'`, `value: 'yes'`) | Double quotes, around the same strings and also around some that Python leaves plain, such as `N` (`name: "N"`) |
| Job summary `parameter_definitions[].value` for an empty value | Omitted | `""` |
| Job summary `steps[].environments` | A list of `{"name", "description", "parent"}` objects | The number of step environments |
| Job summary `steps[].dependencies` | A list of `{"step_name"}` objects | The number of dependencies |
| Job summary `root_environments[]` | `{"name", "description", "parent"}` | `{"name", "parent"}`: no `description` |
| `--step` `total_parameters` and `total_environments` | Omitted when zero | Always present, `0` included |
| `--step` `environments` | A list of `{"name", "description", "parent"}` objects | Not present |

Python builds the JSON and YAML from its result dataclasses with `_asdict_omit_null`, which
drops every field whose value is empty or zero, and writes YAML with
`yaml.safe_dump(..., sort_keys=False)`. It omits an environment's `description` when the
environment has none. The human-readable output does not differ in these ways: it
shows the same counts, and lists each environment with its parent and description.
