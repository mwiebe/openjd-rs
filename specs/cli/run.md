# run Command

## Purpose

`openjd run <path>` executes a job template locally in an OpenJD session. It is the
most complex command in the CLI, orchestrating the full session lifecycle: template parsing,
parameter resolution, job creation, environment enter/exit, task iteration with adaptive
chunking, embedded file materialization, let binding evaluation, and structured result output.

## Interface

```
openjd run <PATH> [--step <STEP>] [-p <KEY=VALUE>]... [-t <KEY=VALUE>]...
    [--tasks <JSON|file://path>] [--maximum-tasks <N>]
    [--environment <PATH>]... [--path-mapping-rules <JSON|file://path>]
    [--run-dependencies] [--no-run-dependencies] [--step-inputs <JSON|file://path>]
    [--extensions <EXT>] [--preserve] [--verbose]
    [--timestamp-format <FMT>] [--output <FMT>]
```

### Arguments

| Argument | Type | Required | Default | Description |
|----------|------|----------|---------|-------------|
| `path` | `PathBuf` | Yes | — | Path to the job template file |
| `--step` | `Option<String>` | No | — | Step or loop to run (auto-selects if the Job has one top-level Step or loop; runs all if omitted otherwise) |
| `-p`, `--job-param` (alias `--parameter`) | `Vec<String>` | No | — | Job parameters |
| `-t`, `--task-param` | `Vec<String>` | No | — | Explicit task parameter values for a single task |
| `--tasks` | `Option<String>` | No | — | JSON array or file of task parameter sets |
| `--maximum-tasks` | `Option<i64>` | No | none (all) | Max tasks to run per Step (-1 = all); for a loop, per body Step instance |
| `--environment` (alias `--env`) | `Vec<PathBuf>` | No | — | Environment Template files, attached in the order given (see [Environment Templates](#environment-templates-and-environment-parameters-env_params)) |
| `--path-mapping-rules` | `Option<String>` | No | — | Path mapping rules (JSON or file://) |
| `--run-dependencies` | `bool` | No | `false` | Run transitive dependency steps first |
| `--no-run-dependencies` | `bool` | No | — | Explicit opt-out (default behavior) |
| `--step-inputs` | `Option<String>` | No | — | `CONTROL_FLOW`: the `Steps.*` output values a Step or loop run alone reads (JSON or file://) |
| `--extensions` | `Option<String>` | No | all | Comma-separated extension names |
| `--preserve` | `bool` | No | `false` | Keep the session working directory, with the files the run wrote there and its embedded files directory, after the run ends, and print its path |
| `--verbose` | `bool` | No | `false` | Enable DEBUG-level logging |
| `--timestamp-format` | `String` | No | `relative` | Log timestamp format: `relative`, `local`, `utc` |
| `--output` | `String` | No | `human-readable` | Output format: `human-readable`, `json`, `yaml` |

### Mutual Exclusivity

Three task selection modes are mutually exclusive (enforced by clap `conflicts_with_all`):

- `--task-param` — Run a single task with explicit parameter values
- `--tasks` — Run specific tasks from a JSON array
- `--maximum-tasks` — Run up to N tasks from the parameter space

`--maximum-tasks` has no default value, so the run can tell a given value, even `-1`, from
none (`None` runs every Task). A loop needs that: an explicit `--maximum-tasks` is an error
with `--step` naming a loop (see [Loops](#control_flow-loops)).

### RunArgs Struct

```rust
#[derive(Args)]
pub struct RunArgs {
    pub path: PathBuf,
    #[arg(long)]
    pub step: Option<String>,
    #[arg(short = 'p', long = "job-param", alias = "parameter")]
    pub parameters: Vec<String>,
    #[arg(long = "task-param", short = 't', action = clap::ArgAction::Append,
          conflicts_with_all = ["tasks", "maximum_tasks"])]
    pub task_params: Vec<String>,
    #[arg(long = "tasks", conflicts_with_all = ["task_params", "maximum_tasks"])]
    pub tasks: Option<String>,
    #[arg(long = "environment", alias = "env")]
    pub environments: Vec<PathBuf>,
    #[arg(long = "path-mapping-rules")]
    pub path_mapping_rules: Option<String>,
    #[arg(long = "step-inputs")]
    pub step_inputs: Option<String>,
    #[arg(long = "run-dependencies")]
    pub run_dependencies: bool,
    #[arg(long = "no-run-dependencies")]
    pub no_run_dependencies: bool,
    #[arg(long = "maximum-tasks", allow_negative_numbers = true)]
    pub maximum_tasks: Option<i64>,
    #[arg(long = "extensions")]
    pub extensions: Option<String>,
    #[arg(long)]
    pub preserve: bool,
    #[arg(long)]
    pub verbose: bool,
    #[arg(long = "timestamp-format", value_parser = ["relative", "local", "utc"],
          default_value = "relative")]
    pub timestamp_format: String,
    #[arg(long = "output", value_parser = ["human-readable", "json", "yaml"],
          default_value = "human-readable")]
    pub output: String,
}
```

## Execution Pipeline

The async `execute()` entry point delegates to cohesive execution phases. A
`RunContext` owns the run's one `Session`, entered-environment ledger, failure state,
interruption flag, task count, run start time, and the Session's working directory once
it has ended with `--preserve`.

```
execute(args).await
  │
  ├── 1. SETUP
  │   ├── Enable verbose logging if --verbose
  │   ├── Initialize SESSION_START and TIMESTAMP_FORMAT globals
  │   ├── Read and parse job template
  │   ├── Read and parse environment templates (--environment)
  │   ├── Parse CLI parameters → input_values
  │   ├── Load path mapping rules
  │   ├── preprocess_job_parameters() with the --environment templates
  │   │   → param_values; an error is followed by the Job Template's help
  │   │   text (help.md), which lists its parameters
  │   └── create_job() with the --environment
  │       templates → Job, whose job_environments start with the attached
  │       Environments. An error is not followed by the help text: the
  │       parameter values were accepted, so it is about something the help
  │       does not describe
  │
  ├── 2. SELECTION AND PREFLIGHT
  │   ├── Resolve step selection (explicit / auto-select / all); a loop or a body
  │   │   Step gets the loop flag rules
  │   ├── Parse explicit task params and require a parameter space
  │   ├── Determine the execution order of the top-level Steps and loops
  │   └── Create the scheduler simulator; for a Step or loop run alone, give it the
  │       --step-inputs values and check that every Steps.* value it reads is concrete
  │
  ├── 3. SESSION CREATION
  │   ├── Create SessionConfig from parameters, path rules, and model profile
  │   └── Session::with_config()
  │
  ├── 4. STEP EXECUTION
  │   ├── Print what job creation decided (CONTROL_FLOW), and settle
  │   └── For each top-level Step or loop, in order (stopping after a failure or an
  │       interruption):
  │       ├── A Step:
  │       │   ├── Begin it: block it, skip it, or attach its Steps.* inputs
  │       │   │   (settling, below, is where a pending Step advances)
  │       │   ├── Move to the step's job environments: exit entered ones (LIFO)
  │       │   │   down to the longest prefix the step also enters with equal
  │       │   │   Environment parameter values, then enter the rest with its values
  │       │   ├── Enter step environments
  │       │   ├── Execute tasks (explicit, lazy iteration, or no-param single task),
  │       │   │   recording each Task's output values
  │       │   ├── Exit step environments (reverse order)
  │       │   └── Record it succeeded or failed
  │       ├── A loop: begin it, then for each iteration start it, run each body Step
  │       │   instance as a Step (above), and evaluate the iteration boundary
  │       └── Settle: advance pending Steps and loops, and evaluate job outputs
  │
  ├── 5. ENVIRONMENT EXIT
  │   └── Exit every entered environment (LIFO), including any whose
  │       enter action failed (cleanup guarantee)
  │
  └── 6. RESULTS
      ├── List the job outputs not evaluated (CONTROL_FLOW)
      ├── Treat any observed interruption as a failed run
      ├── Capture run duration (before filesystem cleanup)
      ├── Cleanup session; with --preserve it keeps the working directory and
      │   removes nothing. Otherwise, on Windows it can block and print
      │   per-pass warnings while it waits for open files
      ├── Print session summary (format depends on --output)
      └── Exit with code 1 if any action failed
```

The environment ledger is manipulated only through `RunContext` methods.
Each step unwinds to its pre-step baseline before propagating an error, and
the outer execution phase always unwinds the remaining environments. Thus a
`Session::run_task()` error cannot bypass environment cleanup.

Job creation (with the RFC 0008 single-layer check) and selection happen before session
creation. Invalid runs therefore do not create a working directory or print session-start
banners. The exception is a `CONTROL_FLOW` Step whose Environment set is decided at step
input binding or, for a loop's body Step instance, in its iteration: its Environment
selection errors and the single-layer check fail it, and so the run, after the Session has
started (see the single-wrap-layer check below).

### CONTROL_FLOW: the scheduler simulator

`CONTROL_FLOW` (RFC 0011) is enabled by default with every other extension. For a Job
whose template lists it, `run` acts as a scheduler would, in a small in-memory simulator
(`run/simulator.rs`, plan C1). A Job without it has only bound Steps and no job outputs,
so the simulator only records what ran, and the run's output is unchanged: the lines it
prints for a blocked or skipped Step are printed only for a `CONTROL_FLOW` Job.

Loops (RFC 0013) are nodes of the step graph and run as described in
[Loops](#control_flow-loops) below. The simulator addresses a top-level entry as a `Node`
(`Step(i)` into `job.steps`, `Loop(i)` into `job.loops`), in the order of
`StepDependencyGraph::topo_sorted`, whose node indices are not `job.steps` indices once a
Job has a loop.

**State.** The simulator keeps its own copy of the `job::Job`, a `StepRecord` per Step
(`SimStepState`: `Pending`, `Bound`, `Skipped`, `Succeeded`, `Failed`, `Blocked`; each
Task's outputs; why it failed or is blocked), a `LoopRecord` per loop (below), and one
`StepInputs` holding the
concrete `Steps.*` values so far of the Steps that something reads: a skipped Step's
`null`s, the outputs (and `TaskParam` lists) of a Step that succeeded with all of its
Tasks, and the `TaskParam` lists of a Step whose Tasks are known. Those last lists are
built only when something that reads the Step's `TaskParam` or `TaskRawParam` is advanced,
attached, or evaluated (for a top-level Step, `openjd_model::step_group_inputs` and
`Step::input_symbols` say which producers' it reads), so a large parameter space is not
enumerated for nothing; until then the simulator counts them as concrete. A loop builds, when
it is advanced or starts, the lists of the dependencies whose `TaskParam` or `TaskRawParam` its
groups, boundary, or body Steps read (`openjd_model::loop_inputs`). Lists are added with
`StepInputs::add_tasks_known_within` at the CLI's `max_eval_memory_bytes`, for a top-level
Step and a body Step instance alike, so a producer whose lists no expression could read is
refused rather than built; a Step with no output variables that succeeds is added the same
way, with no per-Task outputs built for it. A pending Step is advanced again only once one of its producers has changed
state since its last advance (create_job already evaluated everything evaluable with the
values concrete at creation), so a settle costs nothing for Steps nothing new can bind.

**Before the first Step,** `run` prints, for the Steps this run runs, the job outputs `create_job` evaluated
(`Job output Label = "x"`), each Step it skipped (`Step 'S' skipped (enableIf is
false)`), and, for each pending Step, what is known of it (`common::binding_lines`; see
[summary.md](summary.md)).

**Settling.** After each Step succeeds or is skipped (and once before the first Step), the
simulator advances every pending Step of the run with `advance_step_binding`, in
dependency order, repeating until a pass makes no Step's Tasks known and skips none,
since a Step whose Tasks become known makes its consumers' `TaskParam` inputs concrete.
Each fact a call adds is printed: `Step 'C': enabled (enableIf is true)`, `Step 'C':
Tasks known (3 tasks)`, `Step 'C': host requirements known` (for a Step that has host
requirements), `Step 'C' is ready`, or `Step 'C' skipped (enableIf is false)`. A pending
loop is advanced the same way, with `advance_loop_binding` (see [Loops](#control_flow-loops)). A group
that fails prints the `BindingError` (`ERROR: Step 'C' failed in its Task enumeration
group:` and the located message), marks the Step `Failed`, and stops the run before any
more Tasks start, as a failed Task does. A Step whose Tasks were known before the group
failed keeps them (RFC 0011 §How a Step is bound, item 3): the simulator swaps in the Step
the error carries (`BindingError::known_before_failure`), first printing the facts it
gained in that call, such as `Step 'C': Tasks known (2 tasks)` when the Task enumeration
group evaluated right before the failing one. Its `TaskParam` and `TaskRawParam` symbols
stay concrete, so a job output that reads only them is evaluated, and the `--output` result gives the failed
Step its `task_count`. A dependent whose groups read them is advanced with them, as
after any other fact: its Tasks may become known and its facts be reported (`Step 'D':
Tasks known (2 tasks)`, and `Step 'D' is ready` once it is bound), though it is blocked
and never runs, or one of its own groups may fail it. A job output that reads them and
something not concrete names only the other producers as what it waits on. A
body Step instance keeps its Tasks the same way (`advance_body_step_binding`), which only
the log and the result show, since nothing reads an instance of a loop that has failed;
one that fails the loop memory limit, or in `start_iteration`, does not. The pass still advances the other pending Steps
and then evaluates the job outputs whose inputs are concrete, as a scheduler evaluates
each as soon as its inputs are, so what is known does not depend on the order Steps are
declared in. This is RFC 0011's early failure: a Step whose
parameter space fails fails as soon as the producer it reads finishes, before a later
producer that only its script reads has run. Then every job output not yet evaluated
whose inputs (`job_output_inputs`) are all concrete is evaluated with
`evaluate_job_output` and printed once (`Job output Total = 30 px`, or `= null (no
value)`). An output evaluated from a Step's `TaskParam` stays committed if that Step later
fails. A job output that fails prints its error, after `ERROR: Job output '<name>' failed to
evaluate:`, and fails the run, as a failed Task does;
the other job outputs whose inputs are concrete are still evaluated.
A caller error from the model (`is_caller_error`, `ModelError::Compatibility`) is a bug in
the simulator and is reported as an internal error.

**Each Step,** in the run's order:

1. A `Failed` Step does not run. A Step whose dependency in this run failed or is blocked
   becomes `Blocked` and prints `Step 'X' is blocked: its dependency 'P' failed` (or
   `is blocked`). A skipped Step behind a failure stays `SKIPPED`, which is terminal
   (RFC 0011 §Step states), but never satisfies `dependsOn` (§Conditional execution,
   Failure is not skipping): it prints `Step 'S' is skipped and never satisfies dependsOn:
   its dependency 'P' failed`, keeps that as its reason, and its dependents are blocked
   with `its dependency 'S' is skipped but never satisfies dependsOn`. Since a failed Task
   stops the run, this is reached for a Step after a failed Step only at the end of the
   run (below).
2. A Step is not advanced here: its dependencies have finished, and settling advanced it
   after the last of them changed state, so it is bound, skipped, or failed by now. A Step
   still pending is an internal error, unless it reads the outputs of a Step that did not
   run all of its Tasks (below).
3. A `Skipped` Step prints `Step 'X' is skipped; it runs no Tasks` and runs nothing. If the
   run gives it Tasks with `--tasks` or `--task-param` (it was skipped at run time; one
   skipped at Job creation is refused in preflight), the run fails with `ERROR: Step 'S'
   is skipped by its enableIf; the Tasks given with --tasks or --task-param cannot be
   run.`
4. A bound Step that reads `Steps.*` gets `attach_step_inputs`. The Session moves to the
   Job Environments it enters (from its Environment selection, see above), and its Step
   Environments are entered: a Step Environment whose `enableIf` is `false` was left out of
   the Step by its remaining group, and prints `Step Environment 'E' is disabled by its
   enableIf; not entering it` (for a `CONTROL_FLOW` Job, since the decision may have been made
   only at step input binding; a Job without `CONTROL_FLOW` prints nothing). Applying a
   Step's Environment selection after Job creation (a Step whose `enableIf` is decided at step
   input binding, and every loop body Step instance) prints no warnings, as Job creation prints
   none: an optional entry that names nothing is recorded in the Step's `environment_statuses`.
   Its Tasks then run, and each
   successful Action's `ActionResult.outputs` is recorded per Task, in the Step's
   per-Task iteration order, through the model's `ChunkTaskIndex` (a chunk's outputs are
   keyed by `CHUNK[INT]` value). Each value is printed with its unit after its Action
   (`Output N = 3 frames`, or `Output Done[2] = 20` in a chunked Step). Outputs are kept
   sparsely, and only for a Step that declares output variables; an unchunked space run in
   order is placed by position, and a chunked one through the lazy `ChunkTaskIndex`.
   Tasks given with `--tasks` or `--task-param` are kept in the order they ran. They
   complete the Step only when they are known to be every Task of it
   (`given_tasks_complete`, decided only for a `CONTROL_FLOW` run, the only one that uses
   it), and only then are their outputs placed through a `ChunkTaskIndex`, the latest run
   first, so a Task given more than once has its last run's outputs, as a successful
   re-run's replace the earlier ones (RFC 0012 §Retries and re-runs, rule 1). Only the
   given Tasks that ran count, so a run that stops early does not complete the Step. The
   decision is
   made only where it is simple and exact: for a space without adaptive chunks whose
   parameters' values are all distinct (a range expression's are; a list range's are when
   it repeats no value), each given set is one of the iterator's Actions and the Actions
   are distinct, so the sets are every Task exactly when the distinct ones are as many as
   the Actions. Its cost is bounded by what was given and by the space's list ranges. For adaptive chunks (a given chunk
   may be any subset of the range) and for a space with a repeated value (which holds a
   Task more than once), it is not decided: once the given Tasks have run, the run prints
   `Step 'P' is not known to have run all of its Tasks: openjd run does not decide whether
   the Tasks given with --tasks or --task-param are all of them for a parameter space with
   adaptive chunks or a repeated value`, and the Step is incomplete, as below; without
   `CONTROL_FLOW`, or when a given Task failed (the Step then failed), nothing is printed. So the run
   never gives a consumer partial outputs as complete: a consumer of such a Step is
   blocked as a consumer of any incomplete producer is. `--tasks` is a convenience of this
   CLI, not part of the RFCs. Either way a
   large parameter space costs nothing for the Tasks that do not run. A `FLOAT` value is
   matched by number, so a range written `1.50` matches a given `1.5`. A Step with zero Tasks prints `Step 'X'
   has 0 tasks` (only for a `CONTROL_FLOW` template) and succeeds. In a `CONTROL_FLOW` run
   such a Step, or body Step instance, enters no Environment: neither the Job Environments
   only it would need nor its Step Environments (RFC 0011 §How a Step is bound item 4: it
   completes successfully once its dependencies are satisfied), so a failing `onEnter` does
   not fail it. Without `CONTROL_FLOW` the run enters them as the base CLI does. In a `CONTROL_FLOW`
   template, a Task whose Action fails to set up, such as an argument whose expression fails
   to resolve with the values a Step reported or reads a refused `TaskParam` list, prints
   `ERROR: Step 'S': <error>` and fails the Task, as a Task that exits non-zero does, so the
   run stops and reports as below (`RunContext::control_flow`). Without `CONTROL_FLOW` the
   run stops with that error, as in the base CLI.
5. The Step is recorded `Failed` if the run failed while it ran, and `Succeeded` otherwise
   (a failure that `onFailure: CONTINUE` caught does not fail the run; see
   [`onFailure: CONTINUE`](#control_flow-on-failure));
   then the simulator settles. The reason is the group that failed, `the run was
   interrupted`, or the first Environment action that failed the run while the Step ran
   (`RunContext::failed_environment`): `its Environment 'E' failed to enter` when one of the
   Job or Step Environments it moved to failed its `onEnter`, or `Environment 'E' failed to
   exit` when an Environment exited while the Session moved to the Step's Job Environments
   (or unwound its Step Environments) failed its `onExit` before anything else failed;
   otherwise `a Task failed`. A body Step instance whose move fails or is interrupted fails
   the same way, and so its loop (`its body Step instance 'L[0].B' failed`); a loop the run
   stops in any other way between instances fails with `the run stopped before its
   iteration completed`.

A Job Environment that a Step does not enter (by `activation`, its entries, the
Environment's `enableIf` for that Step, or an `exclusiveGroup`) is not entered for it; a
Session moves between Steps' sets as described above.

**Incomplete producers.** `--maximum-tasks`, `--tasks`, and `--task-param` can leave a
Step with Tasks that did not run, or, for `--tasks` and `--task-param`, not known to have
run (item 4 of "Each Step" above). It is recorded `Succeeded` but its outputs are not given
to anything (RFC 0011 §Reductions item 3). A Step that reads them becomes `Blocked` with
`inputs from Step 'P' are incomplete because not all of its Tasks ran`, and a job output
that reads them is not evaluated. This does not fail the run. A dependent that reads none
of them runs.

**A Step run alone.** `--step X` without `--run-dependencies` runs no other Step, so the
`Steps.*` values X reads from its producers must come from `--step-inputs`
(`file://inputs.yaml`, YAML unless the file ends in `.json`, or inline JSON): a map from
`Steps.P.Output.V` to a value, which for a producer with a `parameterSpace` is a list with
one value per Task. Each value is checked against the output's declared type and
constraints with the collector that checks reported values (`OutputCollector`). The values
are decoded as JSON or YAML data, which keeps a number's value but not its spelling, so a
`FLOAT` given as `1.50` reads as `1.5` (a reported `1.50` keeps its spelling); quote it as
the string `"1.50"` to keep it, since a `FLOAT` output accepts a numeric string. Only the
outputs X reads need values: the producer is added with `ProducerState::Given`, so an
output not given, including an `APPEND` one, stays unknown rather than defaulting. Before
the Session starts, the simulator checks that every `Steps.*` value X reads is then
concrete (its groups' inputs if it is pending, and the symbols its script and Step
Environments read, `job::Step::input_symbols`), and otherwise fails listing each one on
its own line with its declared type and shape, then a hint and, when `--step-inputs` can
give any of them, a ready-to-fill example that also holds every value `--step-inputs`
already gave, so it can replace that argument as it is (single-quoted for a POSIX shell,
with each `'` in a value written `'\''`):

```
Step 'C' reads Steps.* values of Steps this run does not run:
  Steps.P.Output.V (a list with one INT per Task, 2 Tasks)
  Steps.Q.Output.Mx (STRING)
Give them with --step-inputs, or run Step 'C' with --run-dependencies. For example:
  --step-inputs '{"Steps.P.Output.V": [0, 0], "Steps.Q.Output.Mx": ""}'
```

The shape is the declared type for a producer without a `parameterSpace`, `a list with
one T per Task, N Tasks` for one with, `T, the whole list` for a loop's `APPEND` output,
and `T, or null` for a loop's `LAST` output whose type is `T?`. The example holds one key
per output, its `Output` form for a missing `RawOutput` (so a missing `Output` and
`RawOutput` of one output share a key), with a placeholder of the type
(`0`, `0.0`, `false`, `""`, `"/path"` for `PATH` (`"C:\\path"` on Windows), since a
`PATH` value must be absolute, `"1"` for `RANGE_EXPR`, `[]` for a list type), and a per-Task
list of exactly N placeholders; a list over 16 Tasks shows its first 16 and `...`, with a
note that it needs one value per Task. A value `--step-inputs` cannot give is listed with
why: `T; Step 'Q' is pending inputs itself, so --step-inputs cannot give it` for an output
of a producer not bound at Job creation, and `a Task parameter of Step 'R', whose Tasks are
known only once it runs` for a `TaskParam` (for a loop's, `a loop parameter of Loop 'L', whose
strands are known only once its parameterSpace is evaluated`), and the example leaves it out. When no listed
value can be given, the hint is only `Run Step 'C' with --run-dependencies.` and there is
no example. A key naming a Step whose outputs C
does not read is refused (`--step-inputs: Step 'C' does not read the outputs of Step
'R'.`), as is a Step the Job does not have. A `Steps.P.Output.V` key also gives
`Steps.P.RawOutput.V`, so a missing `RawOutput` is given with the `Output` key. A producer's `TaskParam` comes from its parameter space, so a
`Steps.P.TaskParam.N` key is refused. So is a producer that is skipped (its values are
`null`), and one that is not bound at Job creation. This narrows the plan's C1 option,
which also lists `Steps.P.TaskParam.N` keys: a producer not bound at Job creation has a
binding that only its own inputs can advance, so supplying its `TaskParam` lists would
mean supplying a parameter space the model never materialized, and its outputs could not
be checked against it; such a Step is run with `--run-dependencies` instead. The
supplied values are a producer's state like any other, so job outputs that read only
supplied and concrete values are evaluated and printed. `--step-inputs` without a Step run
alone is an error (see [parameter-parsing.md](parameter-parsing.md) for its formats).

**The end of the run** first marks every Step of the run that a failed or blocked
dependency keeps from ever running, as in item 1 (not after an interruption, which stops
the run without making any Step unable to run; a Step interrupted while its Tasks ran is
`FAILED` with reason `the run was interrupted`), since the run stops at the first failure before
reaching them (RFC 0011 §Job outputs item 4: such an output is unavailable, naming the
Step). It then prints each job output not evaluated and why each Step it waits on has not
given its values: `Job output Sum was not evaluated: it waits on Step 'C', which failed`
(or `which is blocked`, `which this run does not run`, `which this run does not run, and
--step-inputs does not give the outputs this reads` for a producer `--step-inputs` gave
without them, `which did not run all of its Tasks`, `which the run stopped before`), or `Job output S has no value: its evaluation
failed`. With `--step` alone, the Steps not run are the ones this run does not run. The run succeeds only
after every job output whose inputs became concrete has been evaluated. The CLI limits the
Job's job output values to 100,000,000 bytes in total, measured as JSON
(`CallerLimits::max_job_output_bytes`, RFC 0011 §Job outputs item 7, which requires at least
1 MiB; see [check.md § Caller-Limits Policy](check.md#caller-limits-policy)), at Job creation
and as each output is evaluated: one that would take the total over it fails with `Job output
'X': the Job's job output values would total <n> bytes, over the limit of 100000000 bytes.`
and fails the run.

<a id="control_flow-on-failure"></a>
### CONTROL_FLOW: `onFailure: CONTINUE`

A Step whose `onFailure` is `CONTINUE` (RFC 0011 §Continuing after Task failures) catches
each final failure of its Tasks. `openjd run` has no retries, so a Task's first failure is
final. `RunContext::catches_failure` decides whether a failure is caught: in a
`CONTROL_FLOW` run, for such a Step, these are caught:

* a Task whose Action exits non-zero, reaches its `timeout`, or is canceled and failed by
  the Session for a directive (an undeclared output, a repeated `collect: ONCE` one), or
  fails for a missing output;
* a Task whose Action fails to set up, such as a format string that calls `fail(...)` with
  the Task's values (`ERROR: Step 'S': <error>`, as above);
* an Environment that fails to enter, for the Job Environments the Session moves to for
  the Step or its Step Environments: each of the Step's Tasks that has not run fails.

These are not caught, and fail the run as without `onFailure`: an interruption (the Task is
canceled), an Environment that fails to exit, and a materialization group of the Step that
fails (a binding failure, which fails the Step before any Task runs).

A caught Task failure prints `Task failed; Step 'S' continues with its other Tasks: its
onFailure is CONTINUE`; an Environment that fails to enter prints `Step 'S': an
Environment failed to enter, so each of its Tasks that has not run fails; its onFailure is
CONTINUE`. A caught failure ends its Session's work as any Task failure ends a Session
(`RunContext::end_caught_session`): the run exits every Environment it has entered, from
the most recently entered, and takes the Session out of ending-only mode
(`Session::clear_ending_only`), so that the Step's next Task enters the Step's Job
Environments and Step Environments again, as in a new Session. The run keeps one Session
and its working directory throughout, so `--preserve` keeps one directory. The caught
failure is then no longer the run's: an Environment that fails to exit while the Session's
work ends is not caught, fails the Step and the run, and is the Step's reason
(`Environment 'E' failed to exit`). Otherwise the Step runs its other Tasks. Once it has
run all of them, it is `Succeeded`, and the simulator gives its consumers:

* `ProducerState::Succeeded`, when every Task succeeded, with `TaskFailed` `false` for each
  Task;
* `ProducerState::SucceededWithFailedTasks`, when one or more failed: its `Output` and
  `RawOutput` values are `null`, and `TaskFailed` is `true` for each Task that did not
  succeed, in per-Task iteration order. The run prints `Step 'S' succeeded with 1 of its 3
  tasks failed: its onFailure is CONTINUE`.

What the run records of which Tasks failed is bounded by the CLI's `max_eval_memory_bytes`,
never by the Task count alone, since a Step whose Sessions could not enter an Environment
has failed Tasks that never ran. The model charges each `TaskFailed` flag
`job::TASK_FAILED_FLAG_BYTES`, 512 bytes, its worst measured cost on a path a flag travels,
rounded up (`specs/model/job-creation.md` has the measurements). So at the default limit of
100,000,000 bytes, with no other Step's lists held, a Step's consumers get its `TaskFailed`
only up to 192,307 Tasks with one `INT` or `CHUNK[INT]` parameter, or 189,393 with two
(its own `TaskParam` lists count first). Above that the model refuses `TaskFailed`. A Step
no consumer reads is decided by its flags alone (`job::task_failed_fits`), so the `--output
json|yaml` result keeps its flags up to 195,312 Tasks (`(100,000,000 - 64) / 512`), within
the history budget below.

The run keeps one `StepInputs` for the top-level Steps (and one for each loop iteration's
body Step instances), which holds every list it built for the rest of the run: so the
`TaskParam` and `TaskFailed` lists that consumers read, summed over every producer they read,
are at most the limit together, and a producer whose list does not fit with those already
held is refused with the bytes held (`... and with the H bytes of other Steps' TaskParam and
TaskFailed lists already built ...`). At the default limit that is about 192,000 `TaskFailed`
flags in all for producers of one `INT` parameter, which two producers of 150,000 Tasks each
exceed: the second one read is refused.

* A Step whose `onFailure` is `CONTINUE` records its Actions in a `TaskOutcomes`. Within
  the limit for the flags alone (`job::task_failed_fits`), it keeps one byte a Task for
  whether the Task succeeded. For Tasks run from the parameter space, the parameter space's
  iterator gives each Action's Tasks by their per-Task index
  (`StepParameterSpaceIterator::last_tasks`), from where the Action is in each Task
  parameter's range, never from its values, since a list range may repeat a value and Tasks
  with equal values are still distinct Tasks. A chunk is a window of its range's
  consecutive values, so a NONCONTIGUOUS chunk of a list that repeats a value covers it once
  for each time it occurs in the window, though the chunk's `RangeExpr` holds it once. Tasks
  given with `--tasks` or `--task-param` are named by their values: each successful Action
  records its Tasks' other parameters' values (interned) and `CHUNK[INT]` values, bounded by
  the Tasks given, and when the Step finishes one walk of the per-Task order flags each Task
  no successful Action ran; a Task given more than once counts once and succeeded if any of
  its runs did. A failed chunk fails each of its Tasks (RFC 0012 §Chunked Steps). Every
  Task no successful Action ran failed, including any that never ran because an Environment
  failed to enter.
* Over that limit nothing is recorded per Task: the run counts the Tasks each successful
  Action ran, the iterator's count for a chunk (`last_task_count`, so a repeated value counts
  each time it occurs), once each for Tasks given with `--tasks`, and the rest failed.
* A Step with output variables places each Task's outputs as any Step does (unchunked in
  order, Tasks given by their parameter values), except that a chunked `CONTINUE` Step run
  from its parameter space places them at the indices the iterator gives
  (`Placement::ByOutcomes`), within the limit and over it alike, so a Task's outputs are never
  placed by its values, which another parameter may repeat. The placement holds only the
  outputs that arrived, and a failed chunk places nothing.
* When the Step finishes, its `TaskOutcomes` is dropped, so a run of many Steps holds the
  record of one at a time. The flags are given to a consumer exactly when the `StepInputs` it
  is added to builds them (`StepInputs::task_failed_fits_within`, the charge
  `add_producer_within` makes), so the run never gives `None` where the model would build
  the list; otherwise its consumers get `SucceededWithFailedTasks { task_failed: None }`,
  and an expression that reads `TaskFailed` fails with the model's message.
* A consumer's Step Environments each keep their own copy of the consumer's table, which
  holds the `TaskFailed` lists it reads, so the run charges each list once per copy (the
  consumer's own and one for each Step Environment), at 64 bytes and `TASK_FAILED_FLAG_BYTES`
  a flag, against the same limit, in name order. A list whose copies do not fit is refused in
  the consumer's table: an expression that reads it fails with `Step 'C' has 1 Step
  Environment, which keeps its own copy of the Step's inputs, so its 2 copies of
  Steps.P.TaskFailed, a list of 97657 flags, need 100000896 bytes, more than the expression
  memory limit of 100000000 bytes; it is not built, and no expression can read it.` So a
  consumer with `E` Step Environments reads a `TaskFailed` of at most
  `(100,000,000 / (E + 1) - 64) / 512` Tasks at the default limit: 97,656 with one.
* The flags kept for the `--output json|yaml` result are charged to the run's one history
  budget (`max_loop_value_bytes`, shared with the loop history, **Limits** below) at
  `TASK_FAILED_FLAG_BYTES` a flag, for top-level Steps and loop
  body instances alike, once each when the Step finishes. For a Step one of whose Tasks
  failed, the result keeps the flags the run built: for a Step that any consumer or job
  output reads (any of its `Steps.*` symbols, even in a branch never evaluated), only when its
  consumers get them (`StepInputs::task_failed_fits_within` on the `StepInputs` it is added
  to, which counts the lists other Steps' consumers already hold); for any other Step, when
  they fit alone (`job::task_failed_fits`). A Step all of whose Tasks succeeded keeps its
  all-`false` flags when they fit alone, whether or not its consumers get them. Past the budget, or when the flags are not built, the Step's
  entry has `task_failed_omitted: true` in place of `task_failed`. A
caught failure is not a failure of the run, so a Job whose only failures were caught ends
`Session ended successfully` and exits 0, unless a job output fails to evaluate, such as
a reduction over the `null` outputs, which fails the run as any job output does. A body
Step instance whose `onFailure` is `CONTINUE` does not fail its loop when a Task fails;
the loop's boundary and the iteration's other instances read its `TaskFailed`.

`--maximum-tasks` and Tasks given with `--tasks` or `--task-param` leave such a Step
incomplete as any Step (above). An Environment that fails to enter fails every Task this run
was still to run, and the Step is complete only if those are all of its Tasks, whether it
fails before the Step's first Task or after a caught failure (`runs_every_task`,
`covers_the_rest`):

* With `--maximum-tasks`, the Tasks past the maximum leave it incomplete. The run counts
  the Actions left from the parameter space without walking them, and walks nothing without
  a maximum. Adaptive chunks have no count, so their Actions are walked, without running
  them, up to the maximum or 1,000,000 Actions (`ADAPTIVE_WALK_CAP`), whichever is fewer;
  past that limit the run prints `Step 'P' is not known to have run all of its Tasks: after
  its Environment failed to enter, openjd run counted at least 1000001 Actions of its
  adaptive chunks left, its limit for counting them, and does not decide whether
  --maximum-tasks M covers them`, and the Step is incomplete. `--maximum-tasks 0` runs
  every Task, as elsewhere.
* With `--tasks` or `--task-param`, every given Task fails, and the Step is complete only
  when they are known to be all of its Tasks (`given_tasks_complete`). `--step-inputs` cannot give a `Steps.P.TaskFailed` value: a key for one
is refused with `--step-inputs: 'Steps.P.TaskFailed' says which Tasks of Step 'P' failed,
which --step-inputs cannot simulate; use --run-dependencies.`, and a missing one is listed
as `whether each Task of Step 'P' failed, known only once it runs; --step-inputs cannot
give it`. A producer given with `--step-inputs` (`ProducerState::Given`) has no
`TaskFailed`, and is simulated as a producer whose Tasks all succeeded: its `Output` must
have one value per Task, so `--step-inputs` cannot give the `null` that a `CONTINUE`
producer's `Output` has after a failure. To run a consumer's branch for that `null`, run
it with `--run-dependencies`.

<a id="control_flow-loops"></a>
### CONTROL_FLOW: loops

A loop (RFC 0013, plan L8) runs in place in the order of the top-level entries, its
iterations one after another, in the one Session `run` opens. Each body Step instance moves
the Session to its Job Environments as a top-level Step does, keeping the longest prefix with
equal values (RFC 0013 §Sessions).

**State.** A `LoopRecord` holds the loop's `SimStepState` (with `Running`, `RUNNING`), its
`LoopProgress` while it runs, its `LoopSuccess` (iterations and outputs) once it succeeds,
and for a loop with a `parameterSpace` its `LoopStrandResults` and the strands still to
run (**Strands** below), why it failed or is
blocked, and one `IterationRecord` per iteration started: its `LoopIteration` (the body
Step instances, each as advanced so far), its loop variable values, a `StepRecord` per
instance, and the loop output values its boundary evaluated. While an iteration runs, a
second `StepInputs` holds the `Steps.*` values its instances and its boundary read: the
run's `StepInputs` as the iteration started, and each instance as it is skipped, its Tasks
become known, or it succeeds with all of its Tasks. Each dependency of a loop counts as
read, so its outputs are kept for the loop's body (`common::read_producers`).

**Binding.** A pending loop is advanced in settling, after a producer it reads changes, with
`advance_loop_binding`. Its facts are printed: `Loop 'L': enabled (enableIf is true)`,
`Loop 'L': maxIterations 6`, `Loop 'L': strands known (3 strands)`, `Loop 'L': the first
while is false, so it has 0 iterations` (`... in 2 of its 3 strands, so they have 0
iterations` with a `parameterSpace`, and `... in 1 of its 3 strands, so it has 0 iterations`
for one), `Loop 'L' is ready`, or `Loop 'L' skipped (enableIf is
false)`. Before the first Step, a pending loop is reported as `Loop 'L' is pending inputs:`
with one line per group (`common::loop_binding_lines`: `Enabled:`, `maxIterations:`,
`Strands:` for a loop with a `parameterSpace`, and `Start (initial values and first
while):`). A group that fails prints its `BindingError` and fails the loop, as for a Step.
A start group that fails after the strands are known keeps them, as a Step keeps its
Tasks: the simulator prints the facts gained in that call (`Loop 'L': enabled (enableIf
is true)`, `Loop 'L': maxIterations 3`, `Loop 'L': strands known (3 strands)`), swaps in
the loop the error carries, and a job output that reads only its `TaskParam` is
evaluated, while one that reads its outputs waits on `Loop 'L', which failed`; the
`--output` result gives the failed loop its `max_iterations` and `strands`.
Once a loop's strands are known, at Job creation or as it binds, its `TaskParam` symbols
count as concrete for a loop that something reads, and its `TaskParam` lists are built, as a
Step's are, only when something that reads its `TaskParam` or `TaskRawParam` is advanced,
attached, or evaluated: they are then added to the run's `StepInputs` with
`LoopProducerState::StrandsKnown` (`add_loop_producer_within`), so its consumers can bind
their Tasks from its `TaskParam` before it runs. When it succeeds, or `--step-inputs` gives
its outputs, only the outputs are added (`StepInputs::add_loop_outputs`), keeping the lists
if they were built, so a consumer of its outputs alone never holds a list over its strands.
The run's `StepInputs` is cloned for each iteration of each strand; a clone shares each
producer's values, so it costs a pointer per producer.

**Starting it.** A loop behind a failed or blocked dependency is blocked, and one still
pending because a producer did not run all of its Tasks is blocked as a Step is. A skipped
loop prints `Loop 'L' is skipped; it runs no iterations`. A bound loop whose first `while`
is false calls `end_without_iterations`: it succeeds with `Loop 'L' succeeded after 0
iterations (the first while is false)` and `null` and `[]` outputs, or fails on an
`APPEND` output's `minLength`, which stops the run. Any other bound loop prints `Running
loop 'L'` and is `RUNNING`.

**Each iteration** prints `Loop 'L' iteration 0: Samples = 64, Frames = [1, 2, 3]` (or
`Loop 'L' iteration 0` with no variables) and calls `start_iteration`. Each instance it
creates skipped prints `Step 'L[0].S' skipped (enableIf is false)`, and each pending one
`Step 'L[0].S' is pending inputs:` with its group lines. Then the instances run in body
dependency order through the path of a top-level Step, named `<Loop>[<N>].<Step>` in
every line (`Running step 'L[0].RenderPass'`, `Step 'L[1].P': Tasks known (3 tasks)`): a
pending instance is advanced with `advance_body_step_binding` after each instance
finishes, until nothing changes; a bound one gets `attach_step_inputs` with the
iteration's inputs (step input binding has checked its set against RFC 0008's
single-wrap-layer rule), the Session moves to its Job Environments, its Step Environments
are entered, and its Tasks
run, `--maximum-tasks` applying to it as to any Step. Only the instances that another
instance or the boundary reads (`input_producers()` of the instances, and the producers
`Loop::expression_inputs` finds in the boundary expressions) get their `TaskParam` lists
and outputs built into the iteration's inputs, so a large parameter space that nothing
reads is not enumerated. When every instance has succeeded with all of its Tasks or been
skipped, the simulator calls `evaluate_iteration_boundary`, prints the iteration's loop
output values (`Loop 'L' iteration 0 outputs: FinalSamples = 64, NoisyFrameCounts = 2`:
the `LAST` value, or the element `APPEND` added), and either starts the next iteration or
ends the loop: `Loop 'L' succeeded after 3 iterations (until is true)` (or `while is
false`), then `Loop 'L' outputs: FinalSamples = 256, NoisyFrameCounts = [2, 1, 0]`. A
succeeded loop is added to the run's `StepInputs` with `add_loop_producer_within`, its
dependents are advanced, and the job outputs that read it are evaluated.

**Strands.** A loop with a `parameterSpace` (RFC 0013 §Strands) runs in the order RFC 0013
§Implementation Impact gives, one a scheduler may choose: when the loop starts, the
simulator ends every strand with zero iterations first, with `end_without_iterations`,
printing `Loop 'L' strand [T=0] ended after 0 iterations (the first while is false)` and
checking its `minLength`s, whatever its place in the space. These lines come before
`Running loop 'L'`, which is printed once the loop has begun and has a strand to run; then it runs the other strands
one after another, in parameter-space iteration order, each to its end before the next
starts. Each iteration prints `Loop 'L' strand [T=2] iteration 0: V = 3`, its instances are
named `L[T=2][0].W` (`<Loop>[<label>][<N>].<Step>`, the label the strand's parameters as
`<Name>=<value>, ...` in declaration order, for display, each value cut at 64 characters
and the label at 256: two strands share a label when their values are equal or agree up
to where they are cut, and `--output json|yaml` tells them apart by `strand_index`), its
boundary's outputs print as `Loop 'L'
strand [T=2] iteration 0 outputs: H = 20`, and its end as `Loop 'L' strand [T=2] ended
after 2 iterations (while is false)`. Each strand's result goes to `end_strand`, and when
the last has ended, `collect_loop_outputs` gives the loop's outputs, printed once as lists
over the strands: `Loop 'L' succeeded after 3 iterations (3 strands)` and `Loop 'L'
outputs: H = [[20, 21], [], [10]]`. A loop with zero strands succeeds at once with `[]`
outputs. Strands are recorded by position, never by their parameter values. A failure in a
strand fails the loop finally and stops the run, as in a loop without strands, so the
strands after it do not start (RFC 0013 §Failure, Strands). A strand whose body Step
instance did not run all of its Tasks (`--maximum-tasks`) is blocked (`Loop 'L' strand
[T=2] is blocked: its body Step instance 'L[T=2][0].W' did not run all of its Tasks, so
iteration 0 never completes`); the run goes on to the later strands, which do not read it,
and then blocks the loop for the first blocked strand's reason, with its dependents blocked
behind it.

**Limits.** The CLI limits the total size of a loop's variable and output values to
100,000,000 bytes (`CallerLimits::max_loop_value_bytes` is
`common::DEFAULT_MAX_LOOP_VALUE_BYTES`, EXPR's default memory limit; RFC 0013 §Limits
item 4 requires at least 1 MiB; see [check.md § Caller-Limits Policy](check.md#caller-limits-policy)).
A loop over it fails at the boundary or binding that measures it. The CLI also limits the
memory a loop's values and its body Step instances' symbol tables take, counting each copy,
to 16 GiB (`CallerLimits::max_loop_memory_bytes`, an openjd-rs limit; see
[check.md § Caller-Limits Policy](check.md#caller-limits-policy)), checked as each value is
evaluated and each instance is bound. For a loop with a `parameterSpace` that limit also
caps the strands at 1,818, so that each strand may hold RFC 0013 §Limits item 4's 1 MiB of
loop values: (17,179,869,184 - 12 x 1,048,664) / (9 x 1,048,664) = 1,818 for a loop with one
loop variable or output (1,809 with 64), counting 1 MiB of values held as 1,048,576 bytes and
88 a value, 12 copies for the running strand, and 3 for each strand's start values and 6 for
its outputs once it ends (453 on a 32-bit build, whose limit is 4 GiB). A loop with more
strands fails when its strand enumeration group is evaluated, at Job creation or, for a space
computed from a dependency, at run time (`Loop 'L' has 1819 strands, over this
implementation's limit on strands: ...`, [../model/job-creation.md](../model/job-creation.md)
§ Loops, Limits). The cap keeps the floor for values held at about their JSON size; a loop
whose strands each hold 1 MiB of a list can still be refused past fewer strands (about 55
for a `LIST[INT]`), as that section says. To hold fewer copies, the run keeps one copy of the
Job (the simulator takes it, and probes a loop's iteration 0 for `--step-inputs` with the
loop in the Job's place rather than on a copy of the Job), a Step's Step Environments share
one copy of its table, and once every instance of an iteration has ended their symbol
tables are dropped, before the boundary is evaluated. Each iteration's log line
prints its values in full. Once an iteration ends, the run reduces each of its body Step
instances to its name, whether it declares outputs and its Task count, dropping its script,
Environment parameter values, parameter space, resolved symbol table and output placement,
none of which is used again. It keeps the iteration's loop variable and output values, and
each instance's Task outputs, for the result only while the ended iterations of all the
run's loops keep at most the loop value limit of them (the same 100,000,000 bytes), counting
each value's memory as EXPR counts it (`ExprValue::memory_size`), the spellings its `float`
list elements keep (which that count leaves out), and a JSON value's size for every scalar in
it, which bounds the tree `--output json|yaml` builds from them, in run order; from the first that does not
fit, nothing later is kept. In a loop with a `parameterSpace`, each strand that ends, with
or without iterations, is charged `job::strand_charge(1, 0, 0)` (8,192 bytes, the measured worst cost of a strand with
one iteration, [../model/job-creation.md](../model/job-creation.md) § Loops, Limits), and
each copy of an iteration's strand label counts with its instances: one in each instance's
name and one in its `strand` field, and two for the iteration (its record and its
`iteration_values` entry). The label is `job::strand_label`, which cuts each value at 64
characters and the label at 256, so every copy is bounded. An iteration of such a loop that
keeps nothing, neither its values nor its instances, is dropped and counted in the loop's
`iterations_omitted`, since `maxIterations` does not bound its iterations over every
strand; otherwise such an iteration has `values_omitted: true` in
`iteration_values` in place of its `variables` and `outputs`, such an instance has
`outputs_omitted: true` in place of its `outputs`, the `TaskFailed` flags of a Step or
instance whose `onFailure` is `CONTINUE`, charged when it finishes, are kept only while they
fit too (`job::TASK_FAILED_FLAG_BYTES` per flag; `task_failed_omitted: true` past it), and each
instance's own entry (its reduced
Step, record and result entry, about 1.5 KB) counts too: an iteration whose instances do not
fit keeps none of them, and its `iteration_values` entry has `instances_omitted: <n>`. The
Task-count limit counts the Tasks of every instance, kept or not, from a running total. A loop's last iteration is counted when
the loop stops. The Step entries of the result are built only for `--output json|yaml`.
So the run's memory does not grow with iterations, or loops, times the size of what they
hold.

**Failure.** A failed body Task fails its instance and the loop, as a failed Task fails a
Step: `Loop 'L' failed: its body Step instance 'L[1].Work' failed`. A body Step whose `onFailure` is
`CONTINUE` catches the failure instead (see [`onFailure: CONTINUE`](#control_flow-on-failure)),
so neither its instance nor the loop fails. The CLI has no retries, so every loop failure is
final. An instance group that fails, a boundary error,
reaching `maxIterations`, and a `minLength` violation print the model's error on stderr
and its first line on stdout (`Loop 'Refine' failed at the boundary of iteration 1, in
maxIterations`), and fail the loop. A loop's own group that fails at binding prints its `BindingError` on stderr and
`Loop 'L' failed in its start group` (or `enablement`, `bound`, `strand enumeration`) on
stdout. A failed loop stops the run. Its dependents are blocked with `its dependency 'L'
failed`, except a dependent that one of its own groups fails first, which can happen once
the loop's kept `TaskParam` is advanced into it, as for a Step (**Settling** above). A
job output that reads the loop's outputs waits on `Loop 'L', which failed`. A job output
that reads only its `TaskParam` waits on it too when its strands were never
known (it failed in its enablement, bound, or strand enumeration group). Every later
failure, in its start group, a body Step instance, an iteration boundary, `maxIterations`
or `minLength`, comes after its strands are known, and they stay known, so such a job
output is evaluated (RFC 0013 §Failure, Recovery).

**Incomplete instances.** An instance that did not run all of its Tasks
(`--maximum-tasks`) is incomplete. The other instances of its iteration follow the rule
for an incomplete producer: one that reads its outputs is blocked with `inputs from Step
'L[0].P' are incomplete because not all of its Tasks ran`, and one that does not read them
runs. The iteration never completes, so the boundary is not evaluated, and the loop is
blocked: `Loop 'L' is blocked: its body Step instance 'L[0].P' did not run all of its
Tasks, so iteration 0 never completes` (or `... 'L[1].Q' is blocked, so iteration 1 never
completes` for an instance blocked behind one). Its dependents are blocked behind it, and
the run does not fail. A dependency of the loop that did not run all of its Tasks blocks the loop
before its first iteration when the loop's boundary expressions read it (`Loop 'L' is
blocked: inputs from Step 'A' are incomplete because not all of its Tasks ran`), and blocks
the instances that read it as for any producer.

**Flag rules** (RFC 0013 §Implementation Impact):

* `--step L` naming a loop runs the whole loop. `--step` naming a body Step fails with
  `Step 'Q' is a body Step of loop 'L', so it runs only within the loop's iterations. Use
  --step L to run the whole loop.`
* `--tasks` and `--task-param` fail whenever the selected Step is a loop, named by `--step`
  or selected as the Job's only top-level entry: `Loop 'L' has no Task parameters or Tasks
  of its own; --tasks cannot be used.`, or for a loop with a `parameterSpace`, whose
  combinations are strands: `Loop 'L' has no Tasks of its own: the combinations of its
  parameterSpace are strands, not Tasks; --tasks cannot be used.`
* An explicit `--maximum-tasks`, even `-1`, fails with `--step` naming a loop: `Loop 'L'
  has no Tasks of its own; --maximum-tasks cannot be used with --step naming a loop.
  Without --step, --maximum-tasks applies to each body Step instance.` In every other run,
  including the selection of the Job's only loop without `--step`, it applies to each body
  Step instance.
* `--step-inputs` with `--step L` supplies outputs of `L`'s dependencies, the only Steps
  outside the loop it and its body read (RFC 0013 §`Steps.*` in and around a loop); a key
  naming another Step is refused with `--step-inputs: Loop 'L' does not read the outputs
  of Step 'X'.` Before the Session starts, the simulator checks that what the loop reads
  is concrete: its groups' inputs while it is pending, and once it is bound, the
  `Steps.*` symbols of producers outside the body that its boundary expressions
  (`Loop::expression_inputs`) and the body Step instances of iteration 0 read (a
  `start_iteration` call it discards), for each strand with iterations, since a body Step's
  `enableIf` may read its strand's `Loop.Param.*`. A missing one fails as for a Step: `Loop 'L' reads
  Steps.* values of Steps this run does not run:` followed by the list, the hint, and the
  example. An instance that iteration 0 skips is not checked. If a later iteration then reads
  a dependency this run does not run, the loop fails there with `Loop 'L' reads, in
  iteration 1, Steps.* values of 'A', which this run does not run.` (`in iteration 1 of
  strand [X=2], ...` with a `parameterSpace`) followed by `Give them
  with --step-inputs, or run Loop 'L' with --run-dependencies.` (or only `Run Loop 'L'
  with --run-dependencies.` when no such dependency was bound at Job creation, since
  `--step-inputs` cannot give it), the instance that needed it is `FAILED` with that
  reason, and the run reports its result. The simulator classifies a caller error from a
  loop function this way only when the error names a `Steps.*` symbol of such a
  dependency; any other is an internal error. When the dependency is one `--step-inputs`
  gave, but not the output the iteration reads, the loop fails there with `Loop 'L' reads,
  in iteration 1, Steps.* values that --step-inputs does not give (the first ones it
  found):` followed
  by the list as above, `Give them with --step-inputs too, with any other outputs of these
  Steps the loop reads. For example:`, and the example, which holds the values given too. The values are the `Steps.<P>.Output.<V>`
  and `RawOutput` symbols of such a dependency that the caller error names and that are not
  concrete. The model reports the first value an evaluation lacks, and what a later
  instance or iteration reads can depend on earlier results, so the list cannot be
  complete; the message says "the first ones it found" for that reason.
* For a Step that reads a loop, `--step-inputs` supplies each loop output in its declared
  type: one value under `LAST` and the whole list under `APPEND`, each element checked as a
  reported value is; for a loop with a `parameterSpace`, a list over its strands of those,
  one per strand, none `null` (`Steps.L.Output.H: the loop has 2 strands, but 1 value was
  given`), each element checked as one value is, a refusal ending with the strand (`...
  must be given as a list (strand 1, the value at index 1)`), and the example a missing one prints is such a list (`{"Steps.L.Output.H": [[],
  []]}`). `null` is accepted for a `LAST` output only when its type is `T?` (a
  `while` loop, or a loop with an `enableIf`; RFC 0013 §`Steps.*` in and around a loop).
  As for a Step producer, only the outputs the Step reads need values: the loop is added
  with `LoopProducerState::Given`, and an output not given stays unknown (the plan's L8,
  "each loop output it reads", in `docs/control-flow-prototype-plan.md`). A key
  that names the target itself is refused (`--step-inputs: 'Steps.L.Output.H' names Loop
  'L' itself; give the outputs of the Steps it reads.`). A `Steps.L.TaskParam.*` key is refused (`Loop 'L'
  has no Task parameters` without a `parameterSpace`; with one, `the strands of Loop 'L' are
  known at Job creation, so '<key>' comes from its parameterSpace; remove it.`, or
  `--step-inputs: Loop 'L' has no loop parameter 'Nope'; remove '<key>'.` for one it does
  not declare, or, when
  they are not, `... are determined at run time, which --step-inputs cannot simulate; use
  --run-dependencies.`), as is a key naming a body Step (`Step 'P' is a body Step of
  loop 'L', and its outputs are not available outside the loop.`). As for a Step producer,
  a loop that is pending inputs at Job creation is refused (`--step-inputs: Loop 'L' is
  pending inputs itself, which --step-inputs cannot simulate; use --run-dependencies.`).

When the template lists `CONTROL_FLOW`, `run` also sets `SessionConfig::control_flow` and
passes each Step's `outputVariables` to `run_task`, so `openjd_output_var:` lines are
collected and checked: an invalid directive, or a declared `ONCE` or `LAST` output with no
value, fails the Task, and the message appears in the Task's output.

## Step Selection Logic

The step selection has three modes:

1. **Explicit `--step`** — Run the named top-level Step or loop. Error if the name doesn't
   match any; a body Step's name gets the error that names its loop.
2. **Auto-select** — If the job has exactly one top-level Step or loop and no `--step` is
   provided, it is selected automatically.
3. **All steps** — If the job has several top-level entries and no `--step` is provided,
   all of them run in dependency order (`StepDependencyGraph`). Explicit task params (`--task-param`, `--tasks`)
   are not allowed in this mode because they're ambiguous across steps.

A selected loop gets the flag rules of [Loops](#control_flow-loops). When
`--run-dependencies` is set with an explicit step, `resolve_step_dependencies()` computes
the transitive closure of dependencies over Steps and loops and returns them in
topological order (dependencies before dependents) via recursive DFS.

Selection does not change which Environments a Step's Tasks run with: before each Step the
Session moves to that Step's Environments ([Moving between Steps](#moving-between-steps)), so
`--step C` for a Step that does not request an `ON_REQUEST` Environment does not enter it,
even if another Step of the Job does.

## Task Execution Modes

Within a selected step, tasks execute in one of three modes:

### No Parameter Space

If the step has no `parameterSpace`, a single task runs with no task parameters.
Supplying `--task-param` or `--tasks` for such a step is rejected during preflight,
including for a `CONTROL_FLOW` Step pending inputs at Job creation: whether a Step has a
`parameterSpace` comes from the template, not from the materialized space. They are also
rejected during preflight for a Step skipped at Job creation.

### Explicit Task Parameters

When `--task-param` or `--tasks` is provided, the CLI runs exactly the specified tasks.
Task parameter values are injected as `Task.Param.<name>` and `Task.RawParam.<name>` in
the symbol table. Each value is coerced to the type the step's parameter space declares
for it (`coerce_task_params` in `run/params.rs`): `INT` and `FLOAT` values are parsed, ignoring
white space around the number as for a template's numeric strings (Template Schemas §7.5), so
`--tasks '[{"Frame": " 7 "}]'` is `7`, and a `CHUNK[INT]` value is parsed as a range expression.
The error for a value that does not parse quotes it as given
(`Task parameter 'Frame': expected INT, got '7 0'`). For a `CONTIGUOUS` `CHUNK[INT]` parameter
the value carries the contiguous display flag, so it is written `<N>-<M>` even with one or
two values (`-t Frame=5-6` is written `5-6`, not `5,6`), as Template Schemas §3.4.1.5
requires and as the chunks the CLI computes itself are.

The value is accepted when it has the same values as one of the step's chunks
(`RangeExpr` equality is by value), however it is spelled, and the parameter-space error
quotes it in the form the chunk is written. **Divergence from openjd-cli (Python):** for a
`CONTIGUOUS` parameter, Python rejects a value not spelled `<N>-<M>` (`-t Frame=5,6` gives
`... is not a contiguous interval like '1-5' as required by the chunk range constraint`),
while openjd-rs accepts it when `5-6` is a chunk and writes it `5-6`; and for `-t Frame=5`
when `5` is not a chunk, openjd-rs's error quotes the value as `'5-5'`.

### Lazy Parameter Space Iteration

The default mode iterates the step's parameter space lazily via
`StepParameterSpaceIterator`. The iterator is never collected into a `Vec` — tasks are
consumed one at a time, which is critical for large parameter spaces (e.g., 100,000 frames)
that would exhaust memory if materialized.

For each task:
1. Get the next parameter set from the iterator
2. Copy it into a `TaskParameterSet`
3. Call `Session::run_task()` with `RunTaskOptions` carrying the Step's `output_variables` and
   `path_inputs`; the sessions crate builds symbols and materializes the script
4. Check the result and stop on failure

`--maximum-tasks` limits the iteration count. Without it, or with a value of 0 or less
(such as -1), there is no limit.

## Adaptive Chunking

When a step uses `CHUNK[INT]` task parameters (from the TASK_CHUNKING extension), the
iterator produces chunks of varying size. The CLI implements adaptive chunking to
dynamically adjust chunk sizes toward a target runtime:

```
For each completed task:
1. Count items in the chunk (from the RangeExpr value)
2. Accumulate total items and total duration
3. If the cumulative duration is zero or non-finite, keep the current chunk size and wait
   for a measurable sample
4. Compute duration_per_task = total_duration / total_items
5. Compute ideal_chunk_size = target_runtime_seconds / duration_per_task
6. For the first 10 tasks, blend: 75% current + 25% ideal (conservative ramp)
7. Clamp to minimum of 1
8. Update iterator's default task count if changed
```

Deferring adjustment when elapsed time is not measurable prevents a zero duration from
producing an infinite ideal size that would saturate to `u64::MAX`. Item counts and chunk
sizes are `u64`, matching `StepParameterSpaceIterator`, so they are exact on 32-bit targets too. The blending in step 6
prevents wild oscillation when early tasks have atypical durations. After 10 tasks, the
estimate stabilizes and the ideal size is used directly.

`target_runtime_seconds` comes from the step's CHUNK[INT] parameter definition. If not
specified or zero, the model layer's `StepParameterSpaceIterator` sets `chunks_adaptive()`
to `false` (it requires `target_runtime_seconds > 0`), so `is_adaptive` is `false` in the
CLI and the entire adaptive adjustment block is skipped. The iterator uses its
`defaultTaskCount` as-is throughout execution.

## Environment Lifecycle

`openjd run` runs every selected Step in one Session, with session ID `cli-<pid>` and one
working directory. The combined Job's `job_environments` (`job_envs` below) list the
attached Environments first, then the Job Template's own. Before each Step the Session moves
to the Job Environments that Step enters (see [Moving between
Steps](#moving-between-steps)):

```
For each step:
  Exit:   the entered job_envs the step does not keep, most recent first
  Enter:  the step's job_envs not yet entered, in Job order
  Enter:  step_envs[0], step_envs[1], ...
  (run tasks)
  Exit:   step_envs[N], ..., step_envs[1], step_envs[0]
Exit:   every entered job_env, most recent first
```

When every Step enters the same Job Environments with equal values, as in every Job whose
documents do not list `ENV_PARAMS`, the Session enters them once before the first step and
exits them once after the last.

Job creation gives each Job Environment, attached or the Job Template's own, a
`resolved_symtab` holding the TEMPLATE-scope values it was resolved with (see
[job-creation.md](../model/job-creation.md#the-result)). The CLI passes that symbol table when it
enters or exits the Environment (the Session takes an Environment's full symbol table and builds
no job-scope symbol itself, see [session.md § Enter](../sessions/session.md#enter)), so its
`onEnter`, `onExit`, and `variables` see `Job.Name`
and `Job.EnvNames` (with `EXPR`), and the session's RFC 0008 wrap-hook dispatch merges it into hook scope,
so a wrap hook sees an Environment Template's own `Param.*`/`RawParam.*` values.

A Step Environment is entered with its own `resolved_symtab`, which job creation writes from
its Step's scope, and each Task runs with the Step's `resolved_symtab`. With `CONTROL_FLOW`, a
Step Environment is entered and exited with the Step's `resolved_symtab` (one copy shared by
the Step's Step Environments) and the Step's `path_inputs`: its Step's `Steps.*` and `Loop.*`
inputs are bound after Job creation into the Step's table only, and the Step Environment's own
table holds only what was known at Job creation (see
[job-creation.md](../model/job-creation.md)).

**Single-wrap-layer check (RFC 0008).** Job creation applies the single-layer rule to every
Step's Environment set and rejects the Job if more than one environment in a set defines a
wrap hook (see [job-creation.md](../model/job-creation.md#step-7-value-checks-and-the-single-layer-rule)).
It checks every Step of the Job, so `--step` does not exempt the Steps a run does not select.
The RFC requires rejection "before entering any Environment", so this happens before the
first wrapper's own `onEnter` can run.

With `CONTROL_FLOW`, a Step's Environment set is fixed when its Environment selection is made
and its Step Environments' `enableIf` is decided, which may be at step input binding, so the
rule is checked then for such a Step, and for each body Step instance of a loop (RFC 0011
`<Environment>` item 6); a violation fails the Step, and so the run.

Each environment is entered and exited with an `EnvironmentOptions` whose `origin` is
`EnvironmentTemplate` for an attached Environment Template's environment and `JobTemplate`
for a job or step environment, so that under `CONTROL_FLOW` an `openjd_output_var` directive
in a job template environment's action fails it, while one in an environment template's
action is ordinary output. The origin used on entry is recorded and passed again on exit. A
step environment's `EnvironmentOptions` also carries the Step's `path_inputs`, on entry and
on exit, so path-typed `Steps.*` symbols it reads are mapped as they are for the Step's Tasks.

The session's enter-time check (`SessionError::MultipleWrapEnvironments`) remains as
defense in depth for library callers.

A loop's body Step instance's Step Environments, and whether each is enabled, are known only
when its iteration starts, so step input binding checks its set then. A conflict prints
`ERROR: Step '<Loop>[<N>].<Step>' failed in its remaining group: ...`, fails the instance
with that reason, and so fails the loop and the run, which still reports its result (see
[Loops](#control_flow-loops)).

Every entered environment — template, job, and step scoped — is tracked in an
`entered_envs` list of `EnteredEnvironment` values containing its identifier,
name, symbol table, and, for a Job Environment, its index in the combined Job's
`job_environments` and the Environment parameter values it was entered with. A failed
enter action marks the session
failed but still records the environment (the session keeps a failed-enter environment on its stack),
prints the failing action's `Process exited with code: N` line when it has an
exit code (a failure before the action starts, such as a symbol table that can't
be built, has none), and skips
entering further environments and running tasks. Step environments are
unwound to the pre-step baseline at the end of each step (or after a step-env
enter failure); before the next step, Job Environments are unwound to the prefix that step
keeps; final cleanup then exits every remaining recorded environment in LIFO order. This is
the OpenJD cleanup guarantee (extended to wrapped
exits by RFC 0008 "Lifecycle and cleanup guarantees"): every environment
entered or attempted has its `onExit` (or substituted `onWrapEnvExit`) run
before the session ends, unless the exit call itself fails before its action
starts (for example when the exit's symbol table can't be built), which the
session counts as the exit. An environment rejected before entry is not recorded
and not exited.

## Environment Templates and Environment Parameters (ENV_PARAMS)

Each `--environment` file is an Environment Template that the scheduler attaches, in the
order given (§3.2.1), labeled with its path as given when job creation accepts that as a
label (`AttachedEnvironmentTemplate::is_valid_label`), the path does not repeat an earlier
one, and it does not start with `EnvironmentTemplate[`; otherwise it is named by its
position, `EnvironmentTemplate[i]`, so any path works and one file may be given twice. A
file that does not parse or validate fails the run with `Environment Template '<path>':
<error>`. The CLI merges the Job Parameter definitions of all the documents
(`preprocess_job_parameters`, §1.2.1, with the attached templates, so its messages name each
document by its label too), then calls `openjd_model::create_job` with the attached templates,
the merged values, and the Job Template's default validation context with the CLI's caller
limits. It does so for every Job Template, whether or not a document lists `ENV_PARAMS`. Job
creation resolves the `environment:` entries against the attached Environments, fixes each
Step's Environment set, and computes each Step's effective values (Template Schemas §7.4.1;
see [job-creation.md](../model/job-creation.md#environments-and-their-values-env_params)).

What the CLI adds:

- Job creation reports no warnings, so `openjd run` prints none; `openjd check` with the same
  `--environment` templates prints the submission's warnings.
- A job-creation error fails the run with exit code 1 before any Session starts. With
  `CONTROL_FLOW`, that holds for a Step whose Environment selection is made at Job creation;
  for any other Step these are its Environment selection errors, which fail it later (see
  [CONTROL_FLOW: the scheduler simulator](#control_flow-the-scheduler-simulator)). With
  `--environment` it is one `Submission` validation error whose paths start with the
  document, and without it a `JobTemplate` validation error with the Job Template's own
  paths. It is not followed by the Job Template's help text, since the parameter values
  were accepted:

  ```
  ERROR: Model validation error: 1 validation error for Submission
  JobTemplate -> steps[0] -> dependencies[0] -> parameters -> Seats:
  	is not a valid INT value: Cannot parse 'abc' as integer
  ```

  Errors are listed in job creation's order (see
  [job-creation.md](../model/job-creation.md#error-order)).
- `openjd run` does not match host requirements against the local host. Job creation still
  combines each Step's (§3.3.3) and rejects a conflict, and `openjd summary` shows the
  combined set.

### Moving between Steps

A Session may run a Step's Tasks only when the Environments it has entered are exactly the
Step's, entered with equal values (§3.2.2, How Jobs Are Run). Before each selected Step, in
the order they run, `openjd run` moves its Session:

1. It lists the combined Job's Environments that the Step enters
   (`job::Step::enters_job_environment`), in Job order, each with the Step's values for it
   (`job::Step::environment_parameters_for`). Both look an Environment up by document and
   name, since an attached Environment may share its name with a Job Environment (§3.2.1
   item 4).
2. It keeps the longest prefix of the entered Job Environments in which every entry is the
   same Environment (the same index in `job_environments`) entered with values equal to the
   Step's (`EnvironmentParameterValues::values_equal`, §3.2.2), or with no values on both
   sides.
3. It exits the rest, most recently entered first, and then enters the Step's remaining
   Environments in order.

An environment above the first difference is exited and entered again even when its own
values are unchanged, because exits follow the reverse of entry order. For example, if Step
A enters `First`, the `ON_REQUEST` `Middle`, and `Last`, and Step B enters only `First` and
`Last`, the Session exits `Last` and `Middle` and enters `Last` again before B. Steps are
never reordered to reduce re-entries.

The run prints no message of its own for a move. The `Exiting Environment: <name>` and
`Entering Environment: <name>` banners, which precede the Step's `Running step '<name>'`
line, show it. A move exits environments the way the end of the run does, so an Environment
entered under an RFC 0008 wrapper is exited through the wrapper's `onWrapEnvExit` while the
wrapper is still entered, and entered again through its `onWrapEnvEnter`. A failed action or
an interruption stops the run before the next Step's move. A failed `onExit` or `onEnter`
during a move stops it too: the Session enters no further environment and does not run the
Step, then exits every entered environment (including one whose enter failed), and the run
fails.

### Environment parameter values

Each Job Environment is entered through `Session::enter_environment` with the Step's
values for it in the symbol table it enters with: `EnvironmentParameterValues::environment_symbol_table` on the
Environment's own `resolved_symtab`, which adds them as `Env.RawParam.*` and, for values other
than PATH and LIST[PATH], `Env.Param.*`. An Environment that declares no parameters, and every
Step Environment, is entered with its symbol table unchanged. `run` gets its Job only from `create_job`,
whose values `environment_symbol_table` accepts: they are a JSON array of at most 50 entries per
Environment (the `envParameterDefinitions` limit), and the fuzz crate's model target checks every
Job it creates, on the Environment's own symbol table. Were it to refuse them, the enter would fail
with `ERROR: Environment setup failed: <error>` before the Session is called. After the `Entering Environment` banner the values are
printed before path mapping, in parameter-name order (not declaration order), in the display
form `Param.*` values use (`ExprValue::to_display_string`):

```
Environment parameter values:
Channels(STRING) = conda-forge
Packages(STRING) = ffmpeg=7
```

A RANGE_EXPR value prints in canonical form (`1,2,3` as `1-3`), a FLOAT with the text it was
written with (`3.10`), a list as `[1, 2]` or `["/a", "/b"]`, and a PATH value or LIST[PATH]
element as stored, on every host (`/in.mp4` stays `/in.mp4` on Windows). The Session binds
the values as `Env.Param.*` and `Env.RawParam.*` for that Environment only, and reuses them for
its `onExit` and wrap hooks (see
[session.md](../sessions/session.md#enter-with-environment-parameter-values-env_params)).

## Script Runtime Delegation

The CLI passes the instantiated `StepScript`, task parameter values, and the step's
serialized symbol table to `Session::run_task()`. The sessions crate owns script-level
`let` evaluation, embedded-file allocation and materialization, action format-string
resolution, subprocess execution, and path-mapping symbol materialization. The CLI only
selects and sequences tasks.

## Host-Context Function Library

The CLI passes the instantiated job's `ModelProfile` and path-mapping rules through
`SessionConfig`. `Session::with_config()` derives the matching expression profile and
host-context function library used by environment and task actions.

## Session Configuration

The `SessionConfig` struct is populated with:

| Field | Source |
|-------|--------|
| `session_id` | `"cli-{pid}"` where pid is the current process ID |
| `job_parameter_values` | From `preprocess_job_parameters()` |
| `path_mapping_rules` | From `--path-mapping-rules` (None if empty) |
| `retain_working_dir` | From `--preserve` |
| `callback` | `None` (CLI doesn't use action callbacks) |
| `os_env_vars` | `None` (inherit current environment) |
| `session_root_directory` | `None` (use system temp) |
| `user` | `None` (run as current user) |
| `profile` | `ModelProfile` built from the job template's declared extensions |
| `control_flow` | Whether that profile, the Job Template's own, lists `CONTROL_FLOW` |
| `output_callback` | `None` (the CLI prints each Action's values from `ActionResult.outputs` once it exits) |
| `limits` | `SessionLimits` with `max_resolved_arg_len = common::DEFAULT_MAX_ARG_LEN` (the CLI's uniform 32K-character default — see [check.md § Caller-Limits Policy](check.md#caller-limits-policy)); everything else `None` |

The same OS-max cap applies at every enforcing stage the CLI drives:
template decode uses `common::caller_limits()` (early failure on the
lower bound), `create_job` carries the same limits on its
`ValidationContext` (early failure once parameter values are bound),
and the session mirrors them via `SessionConfig::limits` (the
authoritative check on final values). As its job-creation context the CLI passes
`job_template.default_validation_context()` with those caller limits.

## Result Output

After all steps complete (or on failure), the command prints a summary:

### Human-Readable

```
--- Results of local session ---

Session ended successfully
Working directory preserved at: /tmp/OpenJD/k3x9_q2m

Job: MyJob
Step: Render
Duration: 42.123 seconds
Chunks run: 100
```

With `--preserve`, the directory that line names exists after `openjd run` exits,
whether the run succeeded, a Task failed, or it ended with an error before the
summary, which still prints the `Working directory preserved at:` line. The CLI
never removes it; the user does.

For a `CONTROL_FLOW` Job with job outputs, a `Job outputs:` list follows, one line per
evaluated output (`Total = 30 px`) and per output not evaluated (`Sum: not evaluated
(waits on Step 'C', which failed)`, several separated by `; ` as in the log line), or
`Count: has no value (its evaluation failed)`).

### JSON

```json
{
  "status": "success",
  "message": "Session ended successfully",
  "job_name": "MyJob",
  "step_name": "Render",
  "duration": 42.123,
  "chunks_run": 100
}
```

For a template that lists `CONTROL_FLOW`, three more fields follow (other templates'
output matches the Python CLI's):

* `steps`: one entry per Step, in template order, `{name, state, task_count}` with RFC 0011's state name
  (`PENDING_INPUTS`, `READY`, `SKIPPED`, `SUCCEEDED`, `FAILED`), or `BLOCKED`, the
  simulator's own name for a Step that can never run because a dependency failed (RFC 0011
  has no state for it: "blocked; never runs, as today"), and
  `task_count` `null` while its Tasks are unknown; `incomplete: true` for a Step that did
  not run all of its Tasks; `reason` for a failed or blocked Step; and, for a Step that
  declares output variables and started, `outputs`, a list with one map from output name
  to value per Task in iteration order (a `FLOAT` here, and in `job_outputs`, a loop's
  `outputs` and its `iteration_values`, is written as a JSON or YAML number, so a value
  reported or written as `1.50` appears as `1.5`; the log and the human-readable summary keep
  the spelling), up to the last Task whose outputs arrived (`null`
  for a Task before it that did not succeed), so a Step whose Tasks all succeeded has one
  per Task and a zero-Task Step has `[]`. For Tasks given with `--tasks` or `--task-param`
  that are not known to be every Task of the Step (item 4 of "Each Step" above), `outputs`
  lists them in the order they ran, one entry per Task that ran, repeats included, and
  `outputs_in_run_order: true` says so; the same holds for such a Step that failed, which
  keeps the outputs of the given Tasks that succeeded. A producer whose outputs
  `--step-inputs` gave has `inputs_supplied: true` and stays `READY`, since it did not
  run. A Step whose `onFailure` is `CONTINUE` that ran all of its Tasks has `task_failed`,
  its `Steps.<S>.TaskFailed`: a `bool` without a `parameterSpace`, otherwise a list with one
  per Task, or `task_failed_omitted: true` in its place when the run did not build the flags
  (over the CLI's expression memory limit as **`onFailure: CONTINUE`** states it: for a Step
  something reads, with the lists already held) or they are past the history budget, which every
  Step's and body Step instance's flags share with the loop history (see
  [`onFailure: CONTINUE`](#control_flow-on-failure)). The key follows the result's other
  `*_omitted` keys, such as `outputs_omitted` and `values_omitted`, in snake case. Its `outputs`, when one of its Tasks failed, lists them
  as for an incomplete Step: up to the last Task that succeeded, `null` for one before it
  that failed.

  A loop has its own entry, `{name, kind: "loop", state, max_iterations, iterations,
  outputs, iteration_values}`: `state` may also be `RUNNING`; `max_iterations` once known;
  `strands`, for a loop with a `parameterSpace` once its strands are known;
  `iterations` the number it ran, over every strand (or started, for a loop that did not
  succeed); `iterations_omitted`, when iterations of a loop with a `parameterSpace` were
  dropped past the history budget; `outputs`
  the committed loop outputs, for a loop that succeeded or is skipped (`null`s); and
  `iteration_values`, one `{iteration, variables, outputs?}` per iteration started, with
  its loop variable values and the loop output values its boundary evaluated, and `strand`
  and `strand_index` first, the strand's label and its position in parameter-space order,
  for a loop with a `parameterSpace` (the label is for display, and two strands may share
  one) (or
  `{iteration, values_omitted: true}` past the history budget in **Limits** above), omitted
  when no iteration started. An instance past that budget has `outputs_omitted: true` in
  place of `outputs`, and an iteration whose instances are past it lists none of them and
  has `instances_omitted: <n>`. `reason` and
  `inputs_supplied` are as for a Step. One entry per body Step instance follows it, in run
  order, with `name` `<Loop>[<N>].<Step>` (`<Loop>[<label>][<N>].<Step>` with a
  `parameterSpace`), `loop`, `strand` and `strand_index` (with a `parameterSpace`),
  `iteration`, and the fields of a Step.
  When an instance's group fails as its iteration starts, `start_iteration` returns no
  instances, so that iteration has one entry, `{name, state: "FAILED", task_count: null,
  reason, loop, iteration}` (with `strand` and `strand_index` with a `parameterSpace`), for
  the instance that failed. A boundary that fails after
  evaluating the loop outputs does not report them, since `evaluate_iteration_boundary`
  returns only the error.
* `job_outputs`: a map from each evaluated job output's name to its value (`null` for no
  value).
* `job_outputs_not_evaluated`: a list of `{name, waits_on}`, as printed at the end, or
  `{name, failed: true}` for a job output whose evaluation failed.

### YAML

```yaml
status: success
message: Session ended successfully
job_name: MyJob
step_name: Render
duration: 42.123
chunks_run: 100
```

## Error Handling and Exit Codes

- Exit code 0: All actions completed successfully
- Exit code 1: Any action failed, setup failed, interruption was observed, or (for
  `CONTROL_FLOW`) a Step's materialization group, a job output, or a loop failed (a loop
  group, an instance group, an iteration boundary, `maxIterations`, `minLength`, a missing
  input, or an RFC 0008 conflict in a body Step instance; see
  [Loops](#control_flow-loops))

A Step or loop that is only blocked, by a failed dependency or by incomplete inputs, does not
by itself make the run fail. On failure, the session continues to exit environments
(cleanup) but skips remaining tasks. The `session_failed` flag tracks whether any action
returned a non-`Success` state, or a group, job output, or loop failed.

An interruption signal cancels the active session action. On Unix the handled
signals are SIGINT and SIGTERM; on Windows they are Ctrl+C and Ctrl+Break
(Ctrl+Break matters because a process started with CREATE_NEW_PROCESS_GROUP —
as worker tooling typically does — cannot receive Ctrl+C, making
CTRL_BREAK_EVENT the only console event another process can deliver to the
CLI alone). An interruption observed between actions also marks the run
failed, so stopping between environment entries cannot produce a successful
zero-task result. The run prints "Interruption signal received.", reports the
session as failed, and exits with code 1.

Setup errors (file not found, parse failure, invalid parameters) return immediately
via `Result::Err`, which `main()` prints to stderr before exiting with code 1.

## Differences from Python CLI

| Aspect | Python | Rust |
|--------|--------|------|
| Session wrapper | `LocalSession` context manager | Direct `Session` API calls |
| Signal handling | SIGINT/SIGTERM handlers with `cancel()` | Tokio signal task cancels the session token |
| Adaptive chunking | In `LocalSession._run_tasks_adaptive_chunking()` | Inline in task iteration loop |
| Step ordering | `StepDependencyGraph` topological sort for all-steps mode | `StepDependencyGraph` topological sort |
| Environment conversion | Implicit (Python sessions accept template types) | Done by job creation (`create_job`); the CLI enters the created Job's `job::Environment`s |
| Callback | `LocalSession._action_callback()` handles states | No callback; result checked after each await |
