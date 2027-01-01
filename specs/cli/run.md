# run Command

## Purpose

`openjd run <path>` executes a job template locally in an OpenJD session. It is the
most complex command in the CLI, orchestrating the full session lifecycle: template parsing,
parameter resolution, job creation, environment enter/exit, task iteration with adaptive
chunking, embedded file materialization, let binding evaluation, and structured result output.
With the `SERVICE` extension (RFC 0009) it is also the scheduler for the Job's Services: it
allocates their endpoints, runs each in its own Service Session, gates Tasks on their
readiness, applies their restart policies, and stops them when their scope completes (see
[Services](#services-rfc-0009)).

## Interface

```
openjd run <PATH> [--step <STEP>] [-p <KEY=VALUE>]... [-t <KEY=VALUE>]...
    [--tasks <JSON|file://path>] [--maximum-tasks <N>]
    [--environment <PATH>]... [--path-mapping-rules <JSON|file://path>]
    [--run-dependencies] [--no-run-dependencies]
    [--extensions <EXT>] [--preserve] [--verbose]
    [--timestamp-format <FMT>] [--output <FMT>]
```

### Arguments

| Argument | Type | Required | Default | Description |
|----------|------|----------|---------|-------------|
| `path` | `PathBuf` | Yes | — | Path to the job template file |
| `--step` | `Option<String>` | No | — | Step to run (auto-selects if single step; runs all if omitted with multi-step job) |
| `-p`, `--parameter` | `Vec<String>` | No | — | Job parameters |
| `-t`, `--task-param` | `Vec<String>` | No | — | Explicit task parameter values for a single task |
| `--tasks` | `Option<String>` | No | — | JSON array or file of task parameter sets |
| `--maximum-tasks` | `i64` | No | `-1` | Max tasks to run (-1 = all) |
| `--environment` (alias `--env`) | `Vec<PathBuf>` | No | — | Environment Template files, attached in the order given, as a queue would: their Environments and (SERVICE) Services join the Job (see [Environment Templates and Environment Parameters](#environment-templates-and-environment-parameters-env_params) and [Services](#services-rfc-0009)) |
| `--path-mapping-rules` | `Option<String>` | No | — | Path mapping rules (JSON or file://) |
| `--run-dependencies` | `bool` | No | `false` | Run transitive dependency steps first |
| `--no-run-dependencies` | `bool` | No | — | Explicit opt-out (default behavior) |
| `--extensions` | `Option<String>` | No | all | Comma-separated extension names |
| `--preserve` | `bool` | No | `false` | Keep the Session working directories (each Task Session's and each Service Session's), with the files the run wrote there and their embedded files directories, after the run ends, and print their paths |
| `--verbose` | `bool` | No | `false` | Enable DEBUG-level logging; with Services, print every health probe result (see Output) |
| `--timestamp-format` | `String` | No | `relative` | Log timestamp format: `relative`, `local`, `utc` |
| `--output` | `String` | No | `human-readable` | Output format: `human-readable`, `json`, `yaml` |

### Mutual Exclusivity

Three task selection modes are mutually exclusive (enforced by clap `conflicts_with_all`):

- `--task-param` — Run a single task with explicit parameter values
- `--tasks` — Run specific tasks from a JSON array
- `--maximum-tasks` — Run up to N tasks from the parameter space

### RunArgs Struct

```rust
#[derive(Args)]
pub struct RunArgs {
    pub path: PathBuf,
    #[arg(long)]
    pub step: Option<String>,
    #[arg(short = 'p', long = "parameter")]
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
    #[arg(long = "run-dependencies")]
    pub run_dependencies: bool,
    #[arg(long = "no-run-dependencies")]
    pub no_run_dependencies: bool,
    #[arg(long = "maximum-tasks", default_value = "-1")]
    pub maximum_tasks: i64,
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
`RunContext` owns the current Task `Session`, entered-environment ledger, failure state,
interruption flag, task count, run start time, and, with `--preserve`, the working
directory of each Task Session once it has ended (the run's Session and each one that
replaces it).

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
  │   │   → param_values
  │   └── create_job() with the --environment
  │       templates → the combined Job: attached Environments ahead of
  │       jobEnvironments (with their documents), external Services ahead of
  │       the Job Template's services, requirement bindings kept (RFC 0009 /
  │       Template Schemas §1.2.2)
  │
  ├── 2. SELECTION AND PREFLIGHT
  │   ├── Resolve step selection (explicit / auto-select / all)
  │   ├── Parse explicit task params and require a parameter space
  │   ├── Determine step execution order (the Step entries of Step dependencies,
  │   │   plus the Step entries of a Service's `dependencies` folded into the
  │   │   Steps in its scope; `service` entries are the readiness gate's)
  │   └── (RFC 0008's single-wrap-layer rule needs no preflight: job creation
  │       has checked every Step's and every used Service's Environment set)
  │
  ├── 3. SESSION CREATION
  │   ├── Create SessionConfig from parameters, path rules, and model profile
  │   ├── Session::with_config() — the run's Task Session
  │   └── ServiceManager::new() — the scheduler side of RFC 0009 (no Session yet)
  │
  ├── 4. JOB-WIDE SERVICES
  │   ├── Register every Service of the combined Job; activate those whose
  │   │   scope is every Step (unless no Task will run)
  │   └── Readiness gate: start every active Service, wait until READY
  │
  ├── 5. STEP EXECUTION
  │   └── For each step not yet completed, in order (stopping after a failure
  │       or an interruption):
  │       ├── Activate every Service whose scope includes the Step (unless no
  │       │   Task of it will run), once the Steps it lists have completed
  │       ├── Readiness gate: start every active Service, wait until READY
  │       ├── Move to the step's job environments: exit entered ones (LIFO)
  │       │   down to the longest prefix the step also enters with equal
  │       │   Environment parameter values, then enter the rest with its values
  │       ├── Enter step environments
  │       ├── Execute tasks (explicit, lazy iteration, or no-param single task),
  │       │   each behind the readiness gate and watched for Service instance failures
  │       ├── Exit step environments (reverse order)
  │       └── Stop every Service whose scope has no remaining Step (dependency order)
  │       A completedTasks: RERUN relaunch returns every Step in the Service's
  │       scope, and every Step depending on one of them, to pending: every job
  │       environment is exited, and the loop resumes over the uncompleted Steps
  │       in a new Task Session.
  │
  ├── 6. ENVIRONMENT EXIT AND SERVICE STOP
  │   ├── Exit every entered environment (LIFO), including any whose
  │   │   enter action failed (cleanup guarantee)
  │   └── Stop every Service still running (a Service before any it
  │       depends on), whatever its state
  │
  └── 7. RESULTS
      ├── Treat any observed interruption as a failed run
      ├── Capture run duration (after step 6's Service stop, which cleans up
      │   each Service Session's directories unless --preserve keeps them, and
      │   before the Task Session's filesystem cleanup)
      ├── Cleanup session; with --preserve it keeps the working directory and
      │   removes nothing. Otherwise, on Windows it can block and print
      │   per-pass warnings while it waits for open files
      ├── Print session summary (format depends on --output), naming any
      │   FAILED Service
      └── Exit with code 1 if any action failed or a Service failed its scope
```

The environment ledger is manipulated only through `RunContext` methods.
Each step unwinds to its pre-step baseline before propagating an error, and
the outer execution phase always unwinds the remaining environments and
stops every Service. Thus a `Session::run_task()` error cannot bypass
environment cleanup or Service teardown.

Job creation (with the RFC 0008 single-layer check) and selection happen before session
creation. Invalid runs therefore do not create a working directory or print session-start
banners.

## Step Selection Logic

The step selection has three modes:

1. **Explicit `--step`** — Run the named step. Error if the name doesn't match any step.
2. **Auto-select** — If the job has exactly one step and no `--step` is provided, that
   step is selected automatically.
3. **All steps** — If the job has multiple steps and no `--step` is provided, all steps
   run in topological order (`StepDependencyGraph`). Explicit task params (`--task-param`, `--tasks`) are not allowed
   in this mode because they're ambiguous across steps.

When `--run-dependencies` is set with an explicit step, `resolve_step_dependencies()`
computes the transitive closure of dependencies and returns them in topological order
(dependencies before dependents) via recursive DFS. With `SERVICE` a `service: <Name>`
entry names a Service, not a Step (`StepDependency::step()` is `None`), and is skipped;
the Service it names is reached through its scope instead (see
[Services](#services-rfc-0009)).

Both orderings are computed over `with_implied_step_dependencies(job)`: a copy of the
Job in which every Step in the scope of a Service that lists Steps in its `dependencies`
(Template Schemas §9 item 4) also depends on those Steps
(`job::Service::depends_on_steps()`) — its Tasks wait for the Service, which waits for
those Steps. A Service's scope already includes the Steps that reach it through other
Services (§9.1 rule 2), so a chain `Use -> Service Front -> Service Back -> Prepare`
folds `Prepare` into `Use` through Back's scope; `service` entries are not folded. A
cycle this introduces is reported with the step-graph message plus `(Step dependencies
include those implied by Services' dependencies)`.

Selection does not change which Environments a Step's Tasks run with: before each Step the
Session moves to that Step's Environments ([Moving between Steps](#moving-between-steps)), so
`--step C` for a Step that does not request an `ON_REQUEST` Environment does not enter it,
even if another Step of the Job does.

## Task Execution Modes

Within a selected step, tasks execute in one of three modes:

### No Parameter Space

If the step has no `parameterSpace`, a single task runs with no task parameters.
Supplying `--task-param` or `--tasks` for such a step is rejected during preflight.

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
3. Pass the readiness gate (every active Service READY — a no-op without
   Services), then call `Session::run_task()`; the sessions crate builds symbols
   and materializes the script
4. Check the result and stop on failure; a Task canceled for a `RERUN` relaunch
   ends the iteration so the returned Steps can start over

`--maximum-tasks` limits the iteration count. A value of -1 (default) means no limit.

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

The same call instantiates the templates' `services` as external Services (see
[Services](#services-rfc-0009)), each stamped with its document, and runs the
submission-time checks of RFC 0009 (requirement matching, and a wrapping Environment
from a document that does not declare `SERVICE` with a Service in its scope), reporting
them like any other job-creation error with the template's path as the document label.
`PreparedRun::environment_documents` (`Job::job_environment_documents`) records,
index for index with the combined `job_environments`, which document each Environment
came from. The CLI enters nothing itself from the template objects.

**Per-document extension profiles.** An extension applies to the document that
lists it (Template Schemas §1.2 item 3: a Job Template need not list the extensions the
Environment Templates applied to it use, and vice versa). The Task Session's
`SessionConfig::profile` is the Job Template's, so an attached Environment is entered
through `Session::enter_environment_with_profile(env, symtab, None, None,
Some(profile))`, its values in `symtab` (see [Environment parameter
values](#environment-parameter-values)), with **its own template's** profile —
`PreparedRun::attached_profiles` (each `--environment` template's
`EnvironmentTemplate::profile()`, by attachment index) looked up through
`PreparedRun::profile_for(document)` — and the Job Template's own Environments with
`None` (the Session's). The profile is kept on the `EnteredEnvironment` so a re-entry
after a Service's endpoints change uses it again. Without this, the queue use case of
RFC 0009 failed at run time (`Failed to resolve env var 'KV_ADDR': Unknown function:
'join_host_port'`) whenever the Job Template did not itself declare `SERVICE`: the
attached Environment's `join_host_port` was looked up in the Job Template's library. The
same rule applies to Service Sessions (see [Services](#services-rfc-0009) "Documents and
profiles").

The profile also decides whether `openjd_redacted_env` is honored: an Environment's
`onEnter` / `onExit` sets a redacted variable iff **its own** document declares
`REDACTED_ENV_VARS` (or has a revision newer than 2023-09); a Task's `onRun` and a
Service's actions iff their document does. When it is not, the runtime still redacts
the value from the log but sets nothing, and — so the redacted `NAME=********` line is
not mistaken for a set variable — logs a WARN line in the action's output, which the
run log shows next to that line:

```
0:00:00.017	Received openjd_redacted_env for 'SECRET' but the REDACTED_ENV_VARS extension is not declared; the variable is not set.
0:00:00.017	openjd_redacted_env: SECRET=********
```

The line names the variable only (the value never appears) and is emitted once per
directive, by the sessions runtime's `ActionFilter`
(`specs/sessions/action-filter.md`); inside a Service Session it is tagged like the
rest of that Session's output (`[Service Vault] Received openjd_redacted_env for
'SECRET' …`). This was stumble S6 of the exploratory report (`08-secret.yaml`, whose
Service `onEnter` generated a token the `onRun` then could not find; `08c` for a plain
Environment): the fix is to add `REDACTED_ENV_VARS` to that document's `extensions`.
Tests: `test_service_on_enter_redacted_env_without_the_extension_warns`,
sessions `redacted_env_without_the_extension_warns_in_the_environments_output`.

The `EnteredEnvironment` also keeps the symbol table the Environment was actually
entered with (`resolved`: the caller's table with the document's READY `Service.*`
endpoints layered on), and `exit_environments_down_to` passes it to
`Session::exit_environment`, so an `onExit` that references `Service.*` resolves the
same values its `onEnter` and `variables` did instead of failing teardown with an
undefined variable.

A Step Environment is entered with its own `resolved_symtab`, which job creation writes from
its Step's scope, and each Task runs with the Step's `resolved_symtab`. When Services are in
scope, `RunContext::task_symtab` layers the endpoints of the Environment's **own document's**
Services onto that symbol table
(see [Task Sessions see the endpoints](#task-sessions-see-the-endpoints)).

**Single-wrap-layer check (RFC 0008).** Job creation applies the single-layer rule to every
Step's Environment set and rejects the Job if more than one environment in a set defines a
wrap hook (see [job-creation.md](../model/job-creation.md#step-7-value-checks-and-the-single-layer-rule)).
It checks every Step of the Job, so `--step` does not exempt the Steps a run does not select.
The RFC requires rejection "before entering any Environment", so this happens before the
first wrapper's own `onEnter` can run. The session's enter-time check
(`SessionError::MultipleWrapEnvironments`) remains as defense in depth for library callers.

**Environment daemons (RFC 0014).** The Sessions run the daemons of the Environments they
enter ([../sessions/daemons.md](../sessions/daemons.md)); the runner adds four things:

- One `openjd_sessions::HostPorts` record for the run, given to every Task Session
  (`SessionSettings::host_ports`) and every Service Session (`ServiceSession::with_host_ports`),
  in which the Service port allocator (`service_ports.rs`, `PortAllocator::with_host_ports`)
  reserves every number it hands out. A daemon is never given a Service's number, held or
  released, and a requested Service port that a daemon holds is refused as a start failure
  ("... which a daemon of this run holds").
- `exit_environments_down_to(baseline)` first calls `Session::begin_environment_exit` for the
  Environment at `baseline`, so the daemons of the Environments it exits are not supervised
  while the later ones exit (Template Schemas §4.6 item 6). A Job Environment's daemon stays
  supervised when only Step Environments are exited between Steps.
- A daemon failure is a Session failure: `run_task` or `enter_environment` returns
  `SessionError::EnvironmentDaemonFailed`, which ends the run with that error after the
  Environments are exited. A daemon that fails while a Task runs cancels the Task (§4.6 item
  5); the run then names each FAILED daemon of the Environments it entered, from the
  Session's `daemon_state` rather than the Task's message (`ERROR: Step '<name>': The daemon
  of Environment '<env>' is FAILED: <reason>`). In a Service Session it is a failure of the
  Service (§4.6 item 11): a start failure before `onRun` is launched there; `FailureKind::DaemonFailed`,
  from `ServiceHealth::DaemonFailed`, after it, which relaunches in a new Service Session; and
  `FailureKind::DaemonFailedAfterFailure` when a relaunch in the same Service Session after a
  failed instance finds a daemon FAILED, which uses no restart and begins a new Service
  Session once lifecycle constraint 2 allows it, as any relaunch (`hold_relaunch`, below).
  Each of the three begins a new Service Session, which step 8 applies to through the same
  `restart_dependents` as any other ("Stopping", invariant O, below). Tests: the start failure,
  `a_daemon_failure_before_the_first_launch_is_a_start_failure`; step 8 after the second and the
  third, `a_lister_of_a_service_whose_daemon_failed_is_stopped_and_sees_its_new_session` and
  `a_lister_is_stopped_when_a_daemon_failure_after_the_instance_failed_begins_a_new_session`,
  and after a relaunch the in-Task watcher promotes (`Managed::pending_replaced`),
  `a_lister_is_stopped_when_a_daemon_relaunch_promoted_during_a_task_began_a_new_session`.
- The `Entering Environment` and `Running Task` banners follow the daemon gate (§4.6 item 2):
  before each, the runner calls `Session::wait_for_daemon_gate`, for an entry inside
  `watch_services_while` and for a Task inside the future the in-Task watcher polls, so the
  Services are watched during the wait as during the call (invariant W). An error of the wait
  is reported as the call's own, with no banner and without making the call
  (`the_banners_follow_the_daemon_gate`, `a_failed_re_entry_in_the_gate_is_the_calls_error`).
  How the wait before an entry or a Task ends, by what `wait_for_daemon_gate` returns
  (`DaemonWait`, [daemons.md, "The stop"](../sessions/daemons.md#the-stop)); each case holds on
  both paths, and each test runs both:
  1. `Err(SessionError::EnvironmentDaemonFailed)`: a daemon FAILED refuses the call before any
     action runs. The error is the call's, with no `Process exited with code` line, which would
     be an earlier action's (`a_daemon_failed_in_the_wait_prints_no_earlier_actions_exit_code`).
     It is reported whether or not the run has stopped, as after an interruption, which cancels
     the wait but does not stop the gate; a daemon FAILED that a wait would read after the stop
     is not, since the stop is read first (case 4).
  2. `ReentryFailed` with `canceled: false`: a re-entry's `onEnter` or `onExit` (§4.6 item 4)
     failed on its own. Its error is the call's, with that action's exit code, whether or not
     the run has stopped (`a_failed_re_entry_in_the_gate_is_the_calls_error`,
     `a_failed_re_entry_on_exit_is_not_exited_again`, and mode "exitfail" of
     `a_stop_in_a_re_entry_action_during_the_daemon_wait`: an `onExit` the stop let finish,
     which then exits 5).
  3. `Canceled`: an interruption canceled the wait through the Session-wide token. Nothing is
     entered; the Task ends canceled at once, as the Session's own wait ends it
     (`an_interruption_during_the_daemon_wait_before_an_entry_stops_the_entry`).
  4. `Stopped`: a Service became FAILED during the wait, and the runner stopped the daemon gate
     through `SessionCancelHandle::stop_daemon_gate`, for an entry in `watch_services_while`
     (`cancel_on_failure`) and for a Task in the in-Task watcher. For a Task it does so for a
     Service in any scope while the Task is still in the wait, and for one in the Step's scope
     once the Task runs, where the stop cancels the Task as a daemon's FAILED would; a Task that
     has begun finishes when a Service outside the Step's scope fails. Nothing is entered and
     the Task does not run; no error is reported
     (`a_service_failed_during_the_daemon_wait_before_an_entry_stops_the_entry`,
     `a_service_failed_outside_the_steps_scope_stops_the_daemon_wait`,
     `a_failed_run_does_not_enter_an_environment_again_during_the_daemon_wait`, and mode "exit"
     of `a_stop_in_a_re_entry_action_during_the_daemon_wait`: a re-entry's `onExit` runs to
     completion and the Environment is not entered again).
  5. `ReentryFailed` with `canceled: true`: the stop or a cancel ended a re-entry's action, such
     as an `onEnter` the stop came during. It is no error of the call, and the run stops as in
     case 4 (mode "enter" of `a_stop_in_a_re_entry_action_during_the_daemon_wait`). On the Task
     path, one that a `RERUN`'s cancel ended is the Task's error, since the Session, now
     ending-only, cannot run the returned Task.
  6. `Clear`: the call is made, unless the run stopped during the wait (a Service FAILED whose
     stop came after the wait ended, or an interruption), in which case nothing is entered, as
     when the run stops while an earlier Environment is entered (invariant W).

  A `RERUN` still cancels a Task in its wait with `SessionCancelHandle::cancel`, which can be
  lost if it comes as a daemon change wakes the wait; the Task then runs to its end before it
  returns to the queue.
  The wait can exit an Environment: a re-entry (§4.6 item 4) whose `onExit` fails leaves the
  Environment off the Session's stack. After each wait the runner drops from `entered_envs`
  every Environment the Session no longer lists (`forget_environments_the_session_exited`),
  so teardown does not exit it again (`a_failed_re_entry_on_exit_is_not_exited_again`).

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
  `--environment` it is one `Submission` validation error whose paths start with the
  document, and without it a `JobTemplate` validation error with the Job Template's own
  paths. Like every job-creation error it is followed by the Job Template's help text:

  ```
  ERROR: Model validation error: 1 validation error for Submission
  JobTemplate -> steps[0] -> dependencies[0] -> parameters -> Seats:
  	is not a valid INT value: Cannot parse 'abc' as integer
  ```

  Errors are listed in job creation's order (see
  [job-creation.md](../model/job-creation.md#error-order)).
- `openjd run` does not match host requirements against the local host. Job creation still
  combines each Step's (§3.3.3) and, with `SERVICE`, each Service's (its own and those of
  every Environment its Sessions enter, resolved with the Service's values; Template
  Schemas §9 item 5), rejects a conflict, and `openjd summary` shows the combined sets. A
  scheduler places a Service on a host satisfying `job::Service::host_requirements`; the
  local runner runs every Service on the one host.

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

The run has one Task Session and one working directory, except that with `SERVICE` a
`completedTasks: RERUN` requeue exits every job environment and continues in a new Task
Session, with the same session ID and its own working directory (see
[Failure and restart](#failure-and-restart)).

### Environment parameter values

Each Job Environment is entered through `Session::enter_environment_with_profile` with the
Step's values for it in the symbol table it enters with, and an attached one with its Environment
Template's profile (see [Environment Lifecycle](#environment-lifecycle)). The values are written by
`EnvironmentParameterValues::environment_symbol_table` onto the symbol table the Environment is
entered with (its own `resolved_symtab`, with the `Service.*` symbols in scope layered on), which
adds them as `Env.RawParam.*` and, for values other than PATH and LIST[PATH], `Env.Param.*`. An
Environment that declares no parameters, and every Step Environment, is entered with its symbol
table unchanged. `run` gets its Job only from `create_job`, whose values `environment_symbol_table`
accepts: they are a JSON array of at most 50 entries per Environment (the `envParameterDefinitions`
limit), and the fuzz crate's model target checks every Job it creates, on the Environment's own
symbol table. Were it to refuse them, the enter would fail with `ERROR: Environment setup failed:
<error>` before the Session is called. After the `Entering Environment` banner the values are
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

## Services (RFC 0009)

`openjd run` is the scheduler and the only host, so it takes the scheduler's side of
the split described in `specs/sessions/service-session.md`: everything *inside* one
Service Session is the `openjd_sessions::ServiceSession` runtime's; the decisions
below are the CLI's, in `run/services.rs` (`ServiceManager`) and
`run/service_ports.rs` (`PortAllocator`). Normative references: wiki *How Jobs Are
Run* § Services, including "Service lifecycle" (constraints 1–10) and "Service
failure and restart", and Template Schemas §1.2.2 "Services from Environment
Templates".

### Services placed with their consumers (COLOCATED_SERVICE)

`openjd run` runs a Service whose placement is `WITH_CONSUMERS` (RFC 0014, Template Schemas
§9.10) as the *host instance* of its one host, through the same `ServiceManager` as an
`ANY_HOST` one. Template Schemas §9.10 says every rule about a Service's instance, Service
Session, state and restarts applies to each host instance "with the Tasks of the Service's scope
that run on that host in place of the scope's Tasks"; the run is one host that runs one Task
Session at a time, so its one host instance serves every Task of the scope that the run selects,
and the substitution changes nothing. No decision of `ServiceManager` reads the placement. Two
things do:

- the banner of each new Service Session: `Starting Service: Detector (placement:
  WITH_CONSUMERS)` (`placement_suffix`; an `ANY_HOST` Service's banner names no placement);
- the line that follows its endpoints line when a wrapping Environment may be entered on either
  side (rule 5 below, `loopback_under_wrapper`).

How Jobs Are Run "Services placed with their consumers" (its items 1 to 8, with RFC 0009's
lifecycle constraints as RFC 0014 adapts them) and what `openjd run` does for each:

1. **One host instance per host.** Already does it: `ServiceManager` runs one instance of a
   Service at a time, in one live Service Session (`Managed`, lifecycle constraint 5), and that
   instance is the host instance of the only host.
2. **Item 1: the host instance starts before the scope's first Task on the host.** Already does
   it: a Service scoped to some Steps is activated when the first of them is about to run, once the
   Steps it lists have completed (`activate_for_step`), and a Job-wide one before the Job
   Environments are entered ("Start ordering (constraints 2, 9)" below).
3. **Item 1: Tasks go only to hosts that meet the Service's host requirements, with its amounts
   reserved apart.** Cannot be shown on one host: `openjd run` does not match host requirements
   against the local host ("Environment Templates and Environment Parameters (ENV_PARAMS)" above), and with one host there is no other to
   send a Task to. Job creation makes §9.10's combined attribute check.
4. **Item 2: readiness gates only this host's Tasks and Environments.** Already does it: the
   gate holds a Task, an Environment that lists the Service, and a Step Environment of a Step
   that lists it, until the Service is READY (`gate`, constraint 3). That a Session on another
   host does not wait cannot be shown on one host.
5. **Item 3: `connectAddress` reaches the service process from this host's Sessions, from inside
   their wrapping Environments.** Already does it where neither side is wrapped: `bindAddress` and
   `connectAddress` are both `127.0.0.1` ("Endpoint allocation (constraint 1)" below). Where a wrapping
   Environment (one that defines an RFC 0008 wrap hook, an RFC 0009 `onWrapService*` hook or an
   RFC 0014 `onWrapDaemon*` hook) is entered on either side, item 3 asks for an address of the
   host that both sides reach, when the scheduler cannot tell whether the wrapper gives its
   actions a network namespace. `openjd run` cannot tell, and gives the same loopback address as
   for an `ANY_HOST` Service, which a wrapper with host networking reaches and one with a network
   namespace of its own does not. This is a difference from item 3. It logs one line, after the
   endpoints line of each new Service Session, naming the Service and each wrapping Environment
   that may be entered on the consumers' side or its own, in three lists, each of at most ten
   names with the rest counted:
   1. the Job Environments its own Service Session enters, `'X'` (with ` (from <document>)` for
      an attached one);
   2. the Environments the Task Sessions of the Steps of its scope that the run selects enter: the
      Job Environments each Step enters, named as in list 1, and its Step Environments, `'X' of
      Step 'S'`;
   3. the Job Environments that the Service Sessions of the Services that depend on it enter
      (item 8's dependents: those that list it, and those whose Sessions enter a Job Environment
      that lists it), among the dependents whose scope holds a Step the run selects, named as in
      list 1 followed by ` of Service 'D'` (with ` (from <document>)` for an attached
      dependent).

   The lists are decided when the run registers its Services, before any Step runs, from the
   Steps the run selects (counting a selected Step whether or not it runs a Task, where
   `services_that_may_start` below also asks that it run one; a selected Step that runs no Task
   starts no Service, so the two agree on every line logged): a Step outside the `--step` selection, and a dependent whose scope
   holds none of the selected Steps, are not counted, but a selected Step that the run does not
   reach, because an earlier Step failed, is. For
   example: `Service 'Detector' (scope: Step Render): its connectAddress is this host's loopback
   address, as for an ANY_HOST Service, although a wrapping Environment may be entered: the
   Sessions of the Steps of its scope enter 'Sandbox' of Step 'Render'. A wrapper that runs actions
   in a network namespace of their own does not reach it.`
6. **Item 4: a `KEEP` host instance may end early when its host gets no more Tasks of the
   scope.** Nothing to change: whether the scope has work is judged over the whole scope, and on
   one host "this host gets no more Tasks of the scope" is the scope completing, when
   `stop_completed_scopes` stops the Service. Ending early is a separate event only with a second
   host, so it cannot be shown on one; `openjd run` also never suspends a Service.
7. **Item 7 case 3: a host's restart count is kept for the life of the Job.** Already does it:
   `pending_relaunches` carries the count across every stop that is not a failure, a scope stop
   and a `RERUN` restart included, so `maxRestarts` bounds relaunches for the whole run ("Failure
   and restart" below). That the counts differ per host cannot be shown on one host.
8. **Item 5: a host instance is relaunched on the same host; `RERUN` returns only this host's
   completed Tasks of the scope, and the Steps that depend on them on every host.** Already does
   it: a relaunch never moves, and `RERUN` returns the scope's completed Tasks and the Steps that
   depend on them (`RerunGraph::plan`); on one host this host's Tasks are all of them. The plan is
   built from the same graph whatever the placement, so a `RERUN` returns the scope of a
   `WITH_CONSUMERS` dependent of a held consumer as for `ANY_HOST` (CLI test
   `colocated_service::a_rerun_returns_the_scope_of_a_held_consumer_s_stopped_dependent`).
9. **Item 6: a host instance with no restarts left makes the Service FAILED everywhere.**
   Already does it: FAILED fails the scope, and the run exits 1 naming the Service. That one
   host's failure fails the scope on the others cannot be shown on one host.
10. **`completedTasks`.** Already does it: `KEEP`, `RERUN`, and an omitted value read as `RERUN`
    for a dependent. An omitted value read as `RERUN` on host loss does not arise (rule 11).
11. **Item 7 and step 6: host loss, and a host that reappears.** Cannot be shown on one host:
    losing the host ends the run itself, and `openjd run` does not simulate it.
12. **Item 8: a `WITH_CONSUMERS` dependent uses this host's instance of the Service it lists, and
    step 8 applies per host.** Already does it: dependents are stopped and started again when a
    Service they list begins a new Service Session (`restart_dependents`). Job creation enforces
    §9.10 constraint 1, that an `ANY_HOST` Service does not depend on a `WITH_CONSUMERS` one.
13. **Constraint 2: no action of a Service Session begins until the Steps the Service lists have
    completed and the Services it lists are READY, and not while a Step it lists is being
    returned.** Already does it, with `Holds::hold` at every first start, restart and relaunch,
    and with the same gap as for `ANY_HOST` (row L24b of
    [`service-extension-status.md`](../service-extension-status.md)).
14. **Constraint 6: a Service is not stopped while a Session is inside an Environment that lists
    it.** Already does it: `defer_stops_for_task_session` and `exit_task_session_before_stopping`
    exit those Environments first.
15. **Constraint 3 and step 8: a Task Session that entered a listing Environment runs no further
    Task after a new Service Session.** Already does it (`end_session_for_new_service_sessions`).
    Several Task Sessions on one host using one host instance at the same time cannot be shown,
    since the run has one Task Session at a time ("Failure and restart" below); one after another can,
    when the run replaces its Task Session to stop a different Service.
16. **Constraints 7 and 10, as RFC 0014 adapts them: a daemon of the Service Session ends with
    its Environment, and `onRun` and a daemon exit at their process's exit.** Already does it,
    inside `openjd_sessions::ServiceSession` ([service-session.md](../sessions/service-session.md),
    "Daemons in a Service Session"); the placement does not reach the Session.

So a `WITH_CONSUMERS` Service under `openjd run` behaves as an `ANY_HOST` one on loopback, as the
`COLOCATED_SERVICE` conformance README says. The rules above that cannot be shown on one host need
a scheduler with more than one host, or one that runs several Sessions at once.

### Submission

`create_job` folds the `--environment` templates into the
Job: `job.services` is the external Services (attachment order, then each template's
`services` order) followed by the Job Template's `services`, and `job.job_environments`
the attached Environments followed by the template's own. Its `requirement_bindings` —
the attached Service each `externalServices` entry matched — are kept in `PreparedRun`
and handed to the `ServiceManager`. A requirement that no
attachment provides, that two provide, or whose provider lacks a port or carries it
with another protocol is rejected before any Session exists, with the model's error naming
the entry and the cause: a `Submission` error at `JobTemplate -> externalServices[i]` with
`--environment`, and a `JobTemplate` error at `externalServices[i]` without, followed by a
line naming the required Services and `--environment` (see `specs/model/validation.md`,
"Submission-time checks").

**Dependencies and scope.** A Step's or a Service's `dependencies` list Steps and
Services in one list: `service: <Name>` names a Service, `dependsOn: <Name>` a Step
(Template Schemas §3.2); a Job Environment's `dependencies` lists Services only (§4
item 8). A Step's Tasks are scheduled once the Steps it lists have completed and the
Services it lists are READY; a Service starts once the Steps it lists have completed and
the Services it lists are READY, and is stopped before any Service it lists. Every
Service of the combined Job carries the scope job creation computed for it from those
dependencies (`job::Service::scope`, Template Schemas §9.1): the Steps that list
`service: <Name>`; for a Service a Job Environment lists (an attached document's own
`environment` included), every Step whose Sessions enter that Environment (every Step
for `ALWAYS`, every Step that does not decline it for `BY_DEFAULT`, the requesting Steps
for `ON_REQUEST`, less any for which its `enableIf` is false or that an earlier one of its
`exclusiveGroup` supersedes); and the scope of every Service that depends on it — lists it, or whose
Sessions enter a Job Environment that lists it — transitively. An external Service nothing in the combined Job lists has an
empty scope and is never activated.
A Job Environment's list otherwise matters to scheduling only through the Sessions that
enter it: every Service it lists is in the scope of each Step whose Sessions enter it, so
it is READY before a Task Session enters the Environment, and a Service whose Sessions
enter it waits at the gate for those Services (`depends_on_services`). (Validation rejects a Job Template Service whose scope is empty.) The
manager registers all of them once and *activates* each when the run reaches its
scope: a Service whose scope is every Step before the Task Session enters the Job's
Environments; one scoped to some Steps when the first of them is about to run, before
the Task Session moves to that Step's Job Environments (so one of them that lists the
Service is entered only once it is READY) — after
every Step it lists (`job::Service::depends_on_steps()`) has completed (a dependency
outside the selection counts as completed, as a Step's own dependencies do under
`--step`). A Step that lists `service: X` is in X's scope, so its Tasks wait for X
through the readiness gate; Steps outside a Service's scope never wait on it. A Service is stopped once no Step still to run is in
its scope, and returns to idle; a `RERUN` that returns one of its Steps to the queue
activates it again, in a new Service Session (lifecycle constraint 8). *When* a Service
starts, between the satisfaction of its `dependencies` and the first Task of its scope,
is the scheduler's choice (constraint 9): this runner starts lazily — at the last gate
before the first Task of the scope — which is one valid choice; an eager scheduler
that starts a Service as soon as its `dependencies` are satisfied is another.

**Service names are per document** (Template Schemas §1.2.2 item 3). An
external Service may be named like a Service of the Job Template or of another
attachment; the submission is rejected for it only when a requirement names that name
(the ambiguity above). The manager identifies every Service by `ServiceKey {
document, name }` — `job::Service::document` is `Document::JobTemplate` for the Job
Template's own Services and the attachment (by index, labeled with its path) for an
external one — so two `Cache`s are two Services with two Sessions, two sets of ports,
and two readiness verdicts. A name is looked up across documents in exactly one place:

- A `service: <Name>` entry in a Service's `dependencies`
  (`job::Service::depends_on_services()`) names a Service of the same document — or,
  in a Job Template Service, a required external Service, which resolves to the
  attached Service its requirement was bound to (`ServiceKey::of_binding`) unless the
  Job Template declares that name itself. Each is keyed accordingly in
  `Managed::depends_on_services` for the start-ordering waves, the stop order, and
  restarting dependents.
- A Service Session's in-scope endpoints (constraint 2) are the READY Services it
  depends on, so keyed. A same-named Service from another document is never seeded, so
  its symbols cannot collide.
- The Task Session sees, for a Task of Step `S` or `S`'s Step Environments
  (`Visibility::Step(S)`), the Job Template's READY Services whose scope includes `S`
  and the attached Services bound to the Job Template's requirements
  (`Service.<requirement>.*` is the bound Service's endpoints); for a Job Environment
  (`Visibility::Environment(env)`, the Job Template's own or an attached one), exactly
  the READY Services of its document that it lists in its `dependencies`
  (`job::Environment::depends_on_service`) and, for the Job Template's own, the bound
  requirements it lists (`RunContext::task_symtab(…, document, visibility)` with
  `ServiceManager::task_scope_endpoints(document, visibility)`). The RFC's queue-cache
  Environment, which lists `service: Cache`, therefore publishes the queue's `Cache`
  through `VALKEY_HOST` / `VALKEY_PORT` while the Job Template's Tasks resolve
  `Service.Cache.*` to their own — or, with `externalServices: [{name: Cache, …}]` and no
  inline `Cache`, to the queue's. For a Task the seeding is by *scope*, not by
  *visibility*: a required Service's endpoints are seeded into every Job Template Task
  Session, including a Step that does not list `service: <requirement>` — which template
  validation forbids from referencing them (Template Schemas §9 visibility item 3, §9.8 item
  2; `specs/model/validation.md` "Service scopes"). The wider table is harmless because
  no format string that reaches a Session can name a symbol validation did not let it
  see; the runtime does not re-check the dependency rule. For a Job Environment the
  seeding follows the list because the list is the Environment's whole relationship to
  Services: a Job Environment that lists a Service it never references (an opaque
  consumer) still puts every Step that enters it in the Service's scope — every Step
  for an `ALWAYS` Environment, and every Step that does not decline a `BY_DEFAULT` one,
  so the Service is up Job-wide when no Step declines it
  (`service_job_environment_dependency_opaque.yaml`).
- Log lines, the failure summary, and `failed_services` name an external Service
  with its document: `Service 'Cache' (from queue-cache.yaml)` (the path as given
  to `--environment`); the Job Template's own stay `Service 'Cache'`. See
  [Output](#output).

**Documents and profiles.** Each document's strings are evaluated under its own
extensions (Template Schemas §1.2 item 3). A Service Session's `SessionConfig::profile`
is the profile of the Service's own document — `ServiceRunConfig::profile_for(&service.document)`:
the Job Template's `profile` for its `services`, the attachment's entry of
`attached_profiles` for an external Service — so an external Service's actions,
`variables`, `let` and embedded files use its template's `SERVICE` / `EXPR` functions
whatever the Job Template declares. The Environments a Service Session enters (the
combined `job_environments`; never a Step's `stepEnvironments`, since a Service belongs
to no Step) each come from a document; `ServiceManager::register` takes
`PreparedRun::environment_documents` and fills `ServiceSessionConfig::environment_profiles`
with `Some(profile_for(doc))` for every Job Environment whose document differs from the
Service's (`None` for those sharing it). The Job Template's `jobEnvironments` entered in
an external Service's Session thus keep the Job's profile, and an attached Environment
entered in a Job Template Service's Session keeps its template's.

**Which Environments a Service Session enters, and with what values** (Template Schemas §4 item 8,
`ENV_PARAMS`). Job creation decides it per Service, as it does per Step:
`Job::service_entered_job_environments` lists the Job Environments of the combined Job (attached ones
included, in `jobEnvironments` order) the Service's Sessions enter, chosen exactly as a Step's are
— every `activation: ALWAYS` Environment and every `BY_DEFAULT` one the Service does not decline
with a disabled `environment:` entry, plus every `ON_REQUEST` Environment the Service requests with
an enabled `environment:` entry in its own `dependencies`, less any whose `enableIf` is false for
the Service or that an earlier one of its `exclusiveGroup` supersedes; a Service of an Environment
Template chooses only among its own document's Environments and those of earlier attachments
(`None` means every Job Environment) — and `job::Service::environment_parameters` the Service's own
effective values for each entered Environment that declares parameters (Template Schemas §3.2.2
applied to the Service). `ServiceManager::register` selects the entered Environments with
`job::Service::enters_job_environment(document, name)` and passes, index for index, the matching
`environment_parameters` entry as `ServiceSessionConfig::environment_parameters`; every Environment
in `ServiceSessionConfig::environments` is entered. A Service also depends on every Service a Job
Environment its Sessions enter lists (Template Schemas §3.2 constraint 12): those join its
`depends_on_services`, the Session waits at the gate for them to be READY, and the Environment is
entered with their endpoints layered on its own `resolved_symtab`, as in a Task Session.

Template validation (per document) and job creation (across documents) between them
enforce Template Schemas §4.3 WRAP_ACTIONS constraint 6 — a wrapping Environment that
any Service Session enters defines `onWrapEnvEnter`, `onWrapEnvExit` and all four
`onWrapService*` hooks — and job creation checks RFC 0008's single-layer rule over
every Step's and every used Service's Environment set (`Service 'X': its Sessions
would enter 2 Environments that define wrap hooks …`), so the CLI has no wrap
preflight of its own.

### Endpoint allocation (constraint 1)

`PortAllocator` (`run/service_ports.rs`) is the **local runner's** policy: every
Service is given the loopback address to bind and is reached on it. `openjd run` adds no
authentication, so any user or process on the host can connect to a Service's ports
while it runs, and a Service whose command binds another address than its
`bindAddress` may be reachable from other hosts; `openjd run --help`, and `openjd run <template> --help` for a template
with `services` or `externalServices`, say so (`help::SERVICE_ACCESS_NOTE`), as RFC 0009 §Security
Considerations asks a scheduler to document who can reach a Service. For each declared port it
binds `127.0.0.1:0` with a socket of the port's `protocol` — a `TcpListener` for a
TCP port, a `UdpSocket` for a UDP port (§9.3 item 3) — to find a free port in that
protocol's space (or binds the requested `port` once, the same way, to confirm it is
available), releases the socket, and records `(protocol, number)` with the Service
that received it, so that no two Services of the run ever receive the same port of one
protocol — numbers are never reused within a run, even after a Service Session ends,
so a Task that resolved an old endpoint cannot reach the wrong Service. The one
exception is a *requested* port: a new Service Session of the same Service (same
document and name) asks for its pinned number again and receives it, bound once more
to confirm it is free — the number was always that Service's, so no stale endpoint can
point elsewhere. TCP and UDP are independent spaces: a TCP port and a UDP port may be
allocated, or requested, with the same number. `bindAddress` and `connectAddress` are
both `127.0.0.1`, as bare addresses (Template Schemas §9.3; templates join an
address and a port with `join_host_port`). A requested port that is already allocated
in its protocol to *another* Service, or that cannot be bound (`Service 'A' port
'dgram' requests UDP port 8125, which is not available on 127.0.0.1: …`), is a *start
failure* of the Service. Endpoints are allocated when the Service Session is opened,
before any of its actions runs; a new Service Session gets new free ports and the same
requested ones.

### Start ordering (constraints 2, 9)

Services are started by the **readiness gate** (`ServiceManager::gate`), which runs
before the Task Session enters the Job's Environments, before each Step's Job
Environments and Step Environments, and before every Task. The gate starts the *active* Services that are
idle, in *waves*: a Service may start when every Service in its
`depends_on_services` is READY — the `service: <Name>` entries of its `dependencies`,
each keyed with the Service's document (or the bound attached Service, for a
requirement), never from list position, which carries no meaning — and Services that
do not depend on one another start concurrently, each on its own tokio task. A
Service's Session is seeded with the endpoints of exactly the READY Services it depends
on (the "in scope" set of Template Schemas §9 visibility list; validation ensures a Service references
`Service.X.*` only for an X it lists), so a depended-on Service's endpoint is always known at the
dependent Session's start. If no active idle Service can start and none is starting, the gate fails
the run with `cannot order the start of Services <names>: each depends on a Service that is not
READY and is not starting`.

A Service whose scope is every Step is activated at job start, but only if some
selected Step will run at least one Task (constraint 9 — a `--tasks '[]'` selection
runs none, and the run logs `Not starting the N Service(s) whose scope is every Step:
no Task of this Job will run`); a Service scoped to some Steps is activated when the
first Step of its scope is about to run, only if that Step will run a Task (`Not
starting Service 'X', Service 'Y' for Step '<name>': no Task of this Step will run`),
and only after every Step it lists has completed (§9 item 4; the Step ordering
guarantees it, see [Step Selection Logic](#step-selection-logic) — should it not, the
activation fails with `Service 'X' (scope: …) cannot start before Step '<name>': it
depends on Step(s) 'D' which have not completed`). A Service
Session enters the Job Environments job creation decided for it
(`job::Service::enters_job_environment`), each with the Service's own values.

### A Step that runs no Task (constraints 3, 6, 9)

A Step runs no Task when it is the selected Step and `--tasks '[]'` names no Task
(`step_runs_tasks`). Its Services are not started (constraint 9, above), so the rules that
govern Environments that list a Service decide what the Task Session enters for it:

- How Jobs Are Run lifecycle constraint 3: "no **Session** enters an **Environment** that lists
  a **Service**, or a Step **Environment** of a Step that lists one, until that **Service** is
  **READY**".
- How Jobs Are Run "Sessions": the Environments "must be entered in a defined order at the start
  of a **Session** prior to running any Tasks", so an Environment that is not entered cannot be
  skipped over to enter a later one.

So for a Step that runs no Task, `run_workload` keeps of the Step's Job Environment targets only
those before the first one that lists a Service (`ServiceManager::lists_a_service`), and
`execute_step` enters its Step Environments only when no target was dropped and the Step lists
no Service (`StepRun::enter_step_environments`). The Environments before the first that lists a
Service are still entered, as on openjd-rs main for a Job without Services, so a Job without
Services runs exactly as it does there. The Sessions section also says a **Session** is created
"to run a set of Tasks", so a scheduler need not form one for such a Step at all; `openjd run`
keeps entering that prefix so that a change that matters only with Services leaves its
behaviour without them alone.

A Step that runs no Task is not a Step still to run for scope completion either (constraint 6: a
scope completes once "no Step in the scope has a Task that could still run"): `remaining` in
`run_workload` holds only the later Steps that run a Task, so a Service whose scope holds such a
Step is stopped after the last Step of its scope that runs one ("Stopping", below).

Tests: `test_a_step_that_runs_no_task_enters_only_the_environments_before_a_listing_one` (a Job
Environment that lists the Service, and one after it, are not entered; the one before it is),
`test_a_step_that_runs_no_task_and_lists_a_service_enters_no_step_environment`,
`test_a_step_that_runs_no_task_enters_no_environment_listing_a_bound_requirement` (an attached
Service, through the requirement it was bound to),
`test_a_step_that_runs_tasks_enters_its_listing_environments` (the same Steps with Tasks), and
`test_service_stays_up_for_a_client_on_exit_with_a_step_that_runs_no_task_heartbeat`,
`_timeout`, `_fail` (the scope completes at the last Step that runs a Task, and the Step that runs
none does not enter the client Environment again).

### Task gating (constraint 3)

No Task runs until the gate reports every active Service READY. A Service scoped to
Steps is activated and started when the first Step of its scope is reached in
dependency order (the existing topological loop), before the Task Session moves to the
Step's Job Environments. The order within a Step is therefore: the Step's Services start →
the Step's Job Environments entered (kept ones stay) → step Environments entered → Tasks →
scope completion signaled → step Environments exited → the Job Environments down to the
first one that lists a Service whose scope is now complete exited → those Services
stopped. Constraint 6 has the Sessions that ran the scope exit their Environments before
the Service is stopped, so an `onExit` can still reach the Service, as at the Job level
(Job Environments exit, then the Job-wide Services stop) and in the RFC's execution-order
example. No Step still to run enters an exited Job Environment that lists such a Service
(it would be in the Service's scope); one entered after it that lists none is entered again
by the next Step's move if that Step needs it. The scope is
nonetheless *complete* the moment its last Task returns: the manager decides the end of
every Service whose scope has no Step left by cancelling its stop token, which decides the
end of its Service Session wherever it is held (`complete_scopes`; for every Service, when the
run's last Task returns or the run fails, `complete_all_scopes`; see "Stopping") before the
Environments exit, so a relaunch still in
flight during those exits is cut short rather than deciding FAILED — "an exit observed
after the scope has completed is not a failure" — and the Session teardown follows once
the Environments have exited. A Service whose scope spans several Steps keeps its
Session — and its state — across them (the RFC's coordinator example).

### Task Sessions see the endpoints

`RunContext::task_symtab` builds the symbol table a Task Session action resolves
against: the caller's table (the Step's `resolved_symtab` for a Task or a step
Environment, an Environment's own `resolved_symtab` for a job Environment, or the
submission's `Param.*` table when neither exists) with
`openjd_model::job::service_symbols::build_service_symbol_table(in_scope, None)`
appended — the `Service.<name>.<port>.port` and `.connectAddress` of every READY
Service the resolving entity may see: for a Task or a step Environment
(`EnteredEnvironment::step` is `Some`), the Job Template's inline Services whose scope
includes the Step plus the attached Services bound to its `externalServices` under the
requirement's name; for a job Environment (`step` is `None`), the Services of its
document (`EnteredEnvironment::document`, recorded so a re-entry uses the same scope —
`Document::JobTemplate`, or the `--environment` attachment that defines it) and, for
the Job Template's own, the bound requirements, that its `dependencies` list; never
`bindAddress` (§7.3.1 scope rows). The two serialized tables are
concatenated entry-for-entry, so no path value is re-interpreted. Without Services
in scope the caller's table is passed unchanged (the pre-RFC-0009 behavior,
including `None` for job Environments).

### Failure and restart

While a Task runs, `RunContext::run_task` selects between the Task and
`ServiceManager::wait_in_task_event`, which (through `wait_ready_instance_failure`)
resolves when a READY Service suffers an instance failure: its `onRun` exits other than by cancelation, its health check
declares it **UNHEALTHY** (`failureThreshold` consecutive failed probes after READY —
Template Schemas §9.4; the Service Session reports it on its health watch and has already canceled
`onRun` with its cancelation method, the cancel "Service failure and restart" step 2 describes), or
its `onRun` **reports** that it has failed with an `openjd_fail` line (Template Schemas §9.7; the
Service Session publishes `ServiceHealth::Failed` on its health watch the moment the line is read
and cancels `onRun` at once, so — exactly as for UNHEALTHY — the Service is UNREADY and no further
Task is gated on it before the canceled `onRun` has exited, even under a long
`NOTIFY_THEN_TERMINATE` grace; the exit then carries `reported_failure`, the message being the
failure's reason — `FailureKind::Reported`, whether the line came before or after READY). A relaunch
that becomes READY *while the Task runs* is watched the same way: the watcher also wakes when a
background start or relaunch finishes (`Shared::settled`; the task records its ID in `settled_tasks`
before the signal, because the signal can wake the watcher before the task has finished, so the
re-scan takes a recorded task as finished rather than waiting for a second signal) and, when it
finished READY, holds the instance as READY at once rather than leaving it to the next gate
(`promote_finished_relaunches`), so a second exit during the same Task is detected; a relaunch that
began a new Session is remembered (`pending_replaced`) for the next gate to restart its dependents
as if the gate had awaited it — also when the promoted instance has failed again by then and the
gate awaits a later relaunch of it (whose own outcome may say `replaced: false`), and when that
wait is interrupted by another Service's failure: `await_busy` takes the flag at the start of the
Service's turn and restores it on every early return, so only an outcome the gate decides
consumes it (`test_a_new_session_promoted_during_a_task_survives_an_interrupted_wait`); the flag
is dropped when the Service is stopped. A background task that panicked (an internal error) is handed
to the next gate as a FAILED outcome, logged `is FAILED: background task failed: …`, so the run
fails rather than carrying on without the Service. Between Tasks, the gate polls the same health and
exit channels, and outside Tasks the same watcher runs around every Task Session Environment enter
and exit (`watch_services_while`) and while a gate awaits a start or relaunch (`await_busy`): no
Environment that lists a Service whose failure was seen there is entered, by the Task Session or by
a Service Session, before a gate has handled it ([service-session.md](../sessions/service-session.md)
invariant W, with its table of stretches). An `onRun` has exited once its process has, though a
descendant still holds its output: the exit is published once what is left is read, for at most 5 s,
and a `COMMAND` health-check invocation in flight has been stopped, which its cancelation method
bounds (invariant H). From the process's exit the Service is not READY: a gate waits for the exit and
decides on it before a Task or an Environment that lists the Service begins, and no Action of a
Service Session that depends on it begins (`ServiceSession::run_process_exit_watch`). An exit observed after the scope completed is not a failure (How Jobs Are Run
"Service failure and restart") — a stop race: the scope's completion cancels the Service's stop
token when its last Task returns (see "Task gating"), and nothing watches a READY instance after
that.

The select is `task_or_service_event`. It polls the Task first, so when the Task ends in the same
poll as a Service event is reported, the Task's end decides: "Service failure and restart" steps 1
and 4 cancel or fail only running Tasks, and the rest of the restart decision applies to the
completed Task as to the scope's other completed Tasks
(`a_task_that_ends_in_the_same_poll_as_a_service_event_decides`).
It polls the watcher inside `tokio::task::unconstrained`. A Task that floods its output spends the
cooperative budget on every poll, because the subprocess reader charges each line, and the watch
channels and `JoinHandle`s the watcher awaits are budget-aware, so within the budget a Service's
failure would not be seen until the Task ended
(`a_watch_change_is_seen_while_the_task_spends_the_budget`,
`a_finished_join_handle_is_seen_while_the_task_spends_the_budget`, and the CLI test
`test_service_failed_during_a_flooding_task_cancels_it`).

On an instance failure the Service becomes UNREADY (an UNHEALTHY one is logged as
`is UNHEALTHY: <reason>` first) and the restart decision runs on a background task
(`start_or_recover`), so a `KEEP` relaunch proceeds while the Task continues:

- `completedTasks: RERUN` — when the running Task's Step is **in the Service's
  scope**, the Task is canceled through the Task Session's cancel handle (its own
  `cancelation` method), logged as `Canceling the running Task of Step 'B': …` and
  `Task canceled; it returns to the queue (not a Task failure)` and not counted in
  `chunks_run` or as a failure (a returned Task counts again when it re-runs, and
  `--maximum-tasks` applies afresh to the requeued pass, so a run may report more chunks
  than its limit); the Step's remaining Tasks are abandoned. When the
  running Task's Step is **outside** the scope (a Service scoped to Steps A and C fails
  while B runs), or the relaunch is observed by a gate between Tasks or Steps, nothing is
  canceled — "Service failure and restart" step 1 cancels only the Tasks in the Service's
  scope — and the `RERUN` stays pending until the running Step completes, or, when the
  `RERUN` returns that Step too, until its running Task has finished: the Task's result is
  returned to pending, and no further Task of the Step starts, since it would only run again
  (`ServiceManager::rerun_returns`, asked by `gate_services_for_step`;
  `test_rerun_starts_no_further_task_of_a_running_step_it_returns`). Either way, per "`RERUN`
  and Step dependencies", every selected Step in the Service's scope then returns to pending,
  and with it every selected Step that depends on one of them, directly or transitively, and
  the Steps that the Services that consumed their results return in turn ("The rerun plan",
  below): `run_workload` resumes over the Steps no longer marked completed,
  in the original order, re-running their completed Tasks — **only once the Service is
  actually relaunched**: after the canceled Task's Step unwinds (or the running Step
  completes), `run_workload` runs the readiness gate before announcing the requeue, so
  the restart decision (and the relaunch) has settled; a second `RERUN` Service that
  failed during the same Task is observed by that gate, and joins the same plan, so several
  `RERUN` Services failing during one
  Task return the union of their scopes in one requeue. If the Service's attempts are
  exhausted it is FAILED instead, the gate records the failure, and the run fails without
  printing `Returning Step(s) …` or `New Task Session for the requeued Tasks` (the
  exploratory report's stumble S10). Otherwise the requeue is logged (`Returning Step(s)
  'A', 'B' to the queue (their completed Tasks run again): Service(s) with
  completedTasks: RERUN covering them were relaunched`, followed by `; dependent Step(s)
  'C' return to the queue too (their completed Tasks run again: they consumed the returned
  Steps' results)` when a Step outside the scope that depends on a returned Step is returned
  ("Service failure and restart" step 7) — the line names the
  Steps, not a Service or scope, since the scope may be the union of several Services'
  and a returned Step may have had no Task complete yet; each relaunched Service and its
  scope is on its own `Relaunching Service …` line above. A Step that is returned only because
  a Service consumed a returned Step's results, and of which no Task has started since it was
  last returned (`RunContext::begun_steps`), has nothing to return, and is left out of the line,
  `RerunPlan::announced`) and the requeued Tasks run in a
  **new Task Session** (`RunContext::replace_task_session`, logging `New Task Session for
  the requeued Tasks: <dir>`): a canceled action leaves a
  Session ending-only ("Brittle Sessions", `specs/sessions/session.md`), and a scheduler
  would form new Sessions for requeued Tasks anyway. Every job environment is exited
  first, and the new Session enters the next Step's job environments as any Step's are
  entered (above). A Service that had been stopped because its scope completed, and whose
  scope includes a returned Step, is activated again when that Step is next reached and
  starts in a new Service Session (constraint 8). A Service outside the scope that lists a
  returned Step in its `dependencies` waited on that Step and consumed its results
  ("Service failure and restart" step 7), so before the requeue is logged `run_workload`
  applies the plan (`ServiceManager::apply_rerun_plan`), which handles each such
  Service (below). A Service with a Session that lists a returned Step is stopped,
  dependents first (constraint 4), with every Service that depends on it, logging
  `Service 'B' (scope: Steps S2, S4) is stopping: Step 'S1' it lists was returned to the
  queue, and it consumed that Step's results (completedTasks: RERUN; no relaunch attempt
  consumed)`; it is reported as beginning a new Service Session, so a Task Session holding
  its endpoint would be ended ("Task Sessions that hold an old endpoint", below; at the
  requeue `run_workload` has already exited every Environment of the Task Session,
  `exit_environments_down_to(0)`, so none is). A Service that lists a returned Step but had
  already stopped because its scope completed (`Managed::scope_stopped`) consumed the Step's
  results too, and its `completedTasks` applies to its scope the same way: under `RERUN`, or
  when it gave none, it logs `Service 'B' (scope: Step S2) stopped when its scope completed
  and starts again in a new Service Session when its scope runs again: Step 'S1' it lists
  was returned to the queue, and it consumed that Step's results (completedTasks: RERUN; no
  relaunch attempt consumed)`; under `KEEP` it logs `… stopped when its scope completed: Step
  'S1' it lists was returned to the queue, and it consumed that Step's results, but
  completedTasks: KEEP keeps its scope's completed Tasks; it starts again in a new Service
  Session when a Step of its scope runs again`, and nothing of its scope is returned for it. It
  is started again, with the usual `is starting again` line, only if a Step of its scope runs
  again for another reason: a Step that depends on a returned Step (step 7), or a Step another
  `RERUN` returns. Its `completedTasks` is applied once for the results it consumed: the flag is
  cleared when it is applied and when the Service starts again, and set again only when a later
  scope completion stops it. A stopped Service that depends on a
  Service handled for a returned Step is handled the same way, whether or not that Service has a
  Session at the requeue
  (`test_rerun_returns_the_scope_of_a_held_consumer_s_stopped_dependent`). Each handled
  Service's own `completedTasks` applies to its own scope: under `RERUN` its scope's Steps are
  in the plan, and so is a Service that lists one of them, through any chain of such Services;
  under `KEEP` its completed Tasks stand. The Steps `run_workload` marks not completed are the
  plan's Steps. A handled Service returns to idle
  inactive, as do the Services handled because they depend on it (the hold below): the Steps in its scope run
  after the Steps it lists ("Step Selection Logic"), so `activate_for_step` activates it
  again when its next Step is reached, once the returned Step has completed again, and the
  gate starts it in a new Service Session, logging `Service 'B' (scope: Steps S2, S4) is
  starting again in a new Service Session: Step 'S1' has completed again` (a Service that
  depends on it logs `… : Service 'B' is READY`). Under `KEEP` a stopped one with a Session
  starts again at the first Step of its scope still to run.

  Lifecycle constraint 2 says no action of a Service begins while a Step it lists is being
  returned. The run checks it at every first start, restart and relaunch, against the pending
  plan. One rule decides it, `Holds::hold` in
  `run/services.rs`: a Service is held when it lists a Step being returned, or depends on a
  Service that is held. The Steps being returned are the Steps of the pending plan, which are
  exactly those the requeue will return ("The rerun plan", below).
  So when A's `RERUN` returns S1, and Service D (`RERUN`), which lists
  S1, has S2 in its scope, a Service B that lists S2 is held from the moment A's `RERUN` is
  observed, as is one at the end of a longer chain of such Services. Instance failures are
  handled one poll at a time:
  every failure a poll observes goes to one `ServiceManager::begin_recovery` call, in the gate
  (`ServiceManager::poll_failures`) and in the in-Task watcher of `RunContext::run_task` (the
  failure it woke for, with every other failure a poll then shows,
  `ServiceManager::failures_observed_with`). `begin_recovery` adds the plan of each failing
  Service under `RERUN` to the pending one, publishes it once, and only then begins each relaunch, so the
  order of the failures within the poll does not matter: a Service B (`KEEP`) that lists S1,
  whose failure the same poll observes as that of the `RERUN` Service A whose scope has S1, is
  held even when B comes first. A test hook, read in every build profile, lets a CLI test pin
  this: the environment variable `OPENJD_RUN_TEST_DELAY_AFTER_RELAUNCH_SPAWN_MS`, when it is one
  or more ASCII digits, makes `begin_recovery` sleep that many milliseconds (at most 10000, a
  larger number giving 10000) after each failure it handles, its relaunch or FAILED verdict
  spawned (`test_delay_after_relaunch_spawn` and `parse_test_delay_ms` in `run/services.rs`), so
  a relaunch reaches its check before the next failure is handled. Any other value delays
  nothing. The sleep leaves the decisions for the failures already observed as they are, but it
  changes the run's timing, and so can change its outcome: it delays the next poll, so failures
  that separate polls would observe can be observed together, which changes which relaunches are
  held (the in-Task CLI test relies on this); and in the in-Task watcher the running Task is not
  polled during the sleep while its `timeout` keeps running, so a Task whose timeout is shorter
  than the delay can fail. It is for tests only.

  The manager applies the rule to every Service it would start
  (`ServiceManager::hold_for_returned_steps`): `start_pending` before each wave, and the requeue
  once it has stopped the Services of the plan. Every active
  idle Service the rule holds returns to idle inactive (`Managed::held_for` names the Step), and
  `activate_for_step` activates it again when its next Step is reached, once the returned Step
  has completed again. So a dependent the gate stops because a relaunch began a new Service
  Session (a Service B listing both Service A and Step S1 in A's scope) does not start again at
  once against the results S1 is about to replace, and a Service activated for the Step about
  to run is not started for the first time against them either. `hold_for_returned_steps` and
  `begin_recovery` publish the rule's inputs, the Steps being returned and the held Services
  (`ServiceManager::publish_holds`, into `Shared::holds`), and a background relaunch
  (`start_or_recover`, the only caller of `launch_until_ready`, which enters the Session and
  launches `onRun`) applies the rule to its own Service before it begins
  (`Shared::hold_instance`). A first start needs no second check there: `start_pending` spawns
  it right after applying the rule, and no Task runs while the gate awaits the wave, so the only
  change to the rule's inputs before the launch is a held relaunch of a member of the same wave,
  on which no other member depends (a wave holds only Services whose Service dependencies are
  READY). A relaunch, after an instance failure or after a launch that failed before READY, is
  checked after the `maxRestarts` check: a failure with no attempt left is FAILED as usual, and a
  held relaunch has used its attempt. The relaunch for a daemon failure that uses no restart
  (RFC 0014 §4.6 item 11, `FailureKind::DaemonFailedAfterFailure`) has no `maxRestarts` check and
  uses no attempt; it is checked against the rule before it begins, and its line counts only the
  relaunches earlier failures used, as `(1 of 1 relaunch(es) used)` where the other reads
  `(relaunch 1 of 1 used)`. Both go through `hold_relaunch`. A held relaunch logs `Service 'B' (scope: Step
  T) is not relaunched until Step 'S1' has completed again: Step 'S1' it lists is being returned
  to the queue (relaunch 1 of 1 used); it starts again in a new Service Session then` (for a
  Service held because it depends on a held one, the reason reads `Service 'B', which it depends
  on, is not started until Step 'S1' has completed again`), ends its Service Session (its
  `onExit` and Environment exits run, constraint 7) and returns `Outcome::Held`, which the gate
  records as `hold_for_returned_steps` does, carrying the attempts its failures used. The
  Service starts again in a new Service Session, whether the relaunch would have been in its
  Session or in a new one, because it consumed the results the requeue returns (step 7, as for
  a READY Service the requeue stops): it logs `Service 'B' (scope: Step T) is starting again in a
  new Service Session: Step 'S1' has completed again`, and a dependent still READY then is
  stopped and started again (step 8). The rule sees the `RERUN`s the run has observed: a launch
  begun before any poll has observed the `RERUN` is not held (a relaunch begun for a failure
  the same poll observes is, as above), and a Service it makes READY that lists a returned Step
  is stopped at the requeue (above).

  A gate that holds a Service in the scope of the Step it runs for makes that Step wait for the
  requeue (`ServiceManager::held_for_step`): no Task of the Step can run before the Service is
  READY (constraint 3), which is after the requeue. It logs `Step 'T' waits for the requeue:
  Service 'B' (scope: Step T) is not started again until Step 'S1' has completed again` (`is not
  started until` for a Service not stopped to start again). The gate before a Step is entered
  runs before its Job Environments and Step Environments, so none that reads the held Service's
  endpoint is entered before the Service is READY; the Task Session is not ended for the new
  Service Sessions there, since the Step unwinds and the requeue replaces it. The Step is not
  marked completed. When the wait comes at the gate before one of its Tasks, `execution.rs`
  keeps the Step's walk over its parameter space (`TaskWalk` in `RunContext::step_walks`: the
  iterator, the Task it stopped at, the `--maximum-tasks` count left and the adaptive chunking
  state). A requeue that returns the Step drops the walk, so the Step runs again from its first
  Task; otherwise the Step resumes there after the requeue, logging `Step 'T' resumes at its
  first Task that has not completed: its 1 completed Task(s) keep their results`, so its
  completed Tasks keep their results (step 8 under `KEEP`; only Tasks a `RERUN` returns run
  again). The explicit Task sets of `--task-param` and `--tasks` keep no walk: they are given
  for the run's last Step, whose dependencies run before it, so a `RERUN` observed while it runs
  comes from a Service whose scope includes it, and the requeue returns it. CLI tests
  `test_rerun_stops_and_restarts_a_service_listing_a_returned_step`,
  `test_rerun_line_leaves_out_a_step_returned_before_and_not_begun_since`,
  `test_rerun_line_leaves_out_a_step_returned_at_its_first_task_s_gate`,
  `test_rerun_restarts_a_keep_service_listing_a_returned_step_keeping_its_tasks`,
  `test_rerun_restarts_the_dependents_of_a_service_listing_a_returned_step`,
  `test_rerun_stops_each_service_in_a_chain_listing_returned_steps`,
  `test_rerun_restarts_a_stopped_service_listing_a_returned_step`,
  `test_rerun_keeps_a_stopped_keep_service_listing_a_returned_step_stopped`,
  `test_rerun_in_a_new_session_does_not_start_a_service_listing_a_returned_step`,
  `test_rerun_pending_gate_does_not_start_a_service_listing_a_returned_step`,
  `test_rerun_pending_gate_holding_a_service_a_running_step_needs_resumes_the_step`,
  `test_rerun_observed_by_a_gate_does_not_restart_a_service_listing_a_returned_step`,
  `test_rerun_observed_by_a_gate_does_not_first_start_a_service_listing_a_returned_step`,
  `test_rerun_observed_by_a_gate_enters_no_step_environment_before_its_service_is_ready`,
  `test_rerun_restarts_a_stopped_keep_service_whose_scope_runs_again`,
  `test_rerun_twice_applies_a_stopped_keep_service_s_completed_tasks_once`,
  `test_rerun_stops_a_restarted_service_listing_a_returned_step`,
  `test_rerun_pending_holds_the_relaunch_of_a_service_listing_a_returned_step`,
  `test_rerun_held_relaunch_counts_against_the_service_s_restarts`,
  `test_rerun_pending_holds_a_relaunch_already_under_way`,
  `test_rerun_held_relaunch_resumes_an_adaptively_chunked_step`,
  `test_rerun_held_relaunch_holds_the_relaunch_of_a_dependent`,
  `test_rerun_requeue_gate_holds_the_relaunch_of_a_service_listing_a_returned_step`,
  `test_rerun_holds_the_relaunch_of_a_service_listing_a_step_a_lister_s_rerun_returns`,
  `test_rerun_holds_the_relaunch_of_a_service_at_the_end_of_a_chain_of_listers`,
  `test_rerun_holds_the_first_start_of_a_service_listing_a_step_a_lister_s_rerun_returns`,
  `test_rerun_returns_the_scope_of_a_held_consumer_s_stopped_dependent`,
  `test_rerun_starts_no_further_task_of_a_running_step_it_returns`,
  `test_rerun_returns_the_steps_of_step_7_over_a_sample_of_graphs`,
  `test_rerun_observed_in_one_poll_holds_the_relaunch_of_a_lister_handled_first`,
  `test_rerun_observed_in_one_in_task_poll_holds_the_relaunch_of_a_lister_handled_first`.
- `completedTasks: KEEP` — the Task continues; if it fails on its own that is an
  ordinary Task failure, which the local runner (having no Task retry) treats as it
  always has: the run fails. Completed Tasks stand.
- `completedTasks` omitted — allowed only with `maxRestarts` 0 (template validation
  and job creation require it otherwise), so no relaunch follows: the Service is FAILED
  and the failure fails the scope. The `is UNREADY` line says so (`(completedTasks:
  none; maxRestarts 0, so the failure fails the scope)`).

Then, if relaunches so far `< restartPolicy.maxRestarts`, the Service is relaunched
(consuming one attempt), unless it lists a Step being returned to the queue, or depends on a
Service held for one, which holds the relaunch until that Step has completed again (the attempt
stays used; "Failure and restart" above): `ServiceSession::launch()` again in the same Session
after an exit of a READY instance, an UNHEALTHY verdict or a reported `openjd_fail` (the relaunch
first awaits the exit of the `onRun` the Session canceled — "Service failure and restart" step 2,
constraint 5; a reported failure stays in the Session whether or not the instance was READY, since
the Service said so itself and no port conflict is suspected), or a ready timeout (which first
cancels `onRun` and awaits its exit — step 2), but in a **new Service Session** (new working
directory, new free ports — a requested port stays the Service's — Environments re-entered,
`onEnter` re-run) when the failure may be a port conflict — `onRun` exited before becoming READY —
or was a start failure (requested port unavailable, Environment `onEnter` failed, Service `onEnter`
failed, Session could not be created). A new Session of a Service that lists other Services does not
start in that background task — it cannot see whether those Services are READY — so the task ends
the old Session and hands the Service back to the gate (`Outcome::Regate`, carrying the consumed
attempts); `start_pending` restarts it from idle once every Service it lists is READY (constraint
2), re-seeding the new Session's in-scope endpoints with their current values. That restart opens a
new Service Session, so the gate treats its `Ready` as `replaced` in turn — restarting *this*
Service's own dependents and ending a Task Session that entered an Environment that lists it
(constraint 8, below) — exactly as for a new Session it had awaited directly. A Service Session also asks, before each Action it begins (an Environment's enter, the
Service's `onEnter`, an `onRun` launch), whether every Service that Action depends on is READY
(`ServiceSessionConfig::action_check`, answered from the READY Services' watches the gate
publishes), and whether each is READY in the Service Session whose endpoints this Session was
started with: one READY in a new Service Session has new endpoints (step 8). A refused Action ends
that Session and hands the Service back to the gate the same way,
using none of its attempts, so a refused relaunch in the same Session becomes a start in a new one
([service-session.md](../sessions/service-session.md) invariant W). (An interruption while the Service waits here ends the
run through the normal stop path, not the "cannot order the start of Services" error.) Otherwise the
Service is FAILED: its Session is ended, the failure is recorded with its name and scope, and the
scope fails — every Step in it, and with it the Job when the scope is every Step; in the local
runner either fails the run (no further Task runs, exit code 1). Per "Service failure and restart"
step 4, every Task in the scope not yet completed successfully fails without a Task retry, and
completed Tasks keep their result: a Task of a Step in the scope that is running when the Service
becomes FAILED is canceled and fails, not requeued — `RunContext::run_task` watches
`ServiceManager::wait_in_task_event`, which reports the first unseen FAILED verdict as
`InTaskEvent::Failed(scope)` (once per Service, `failed_noticed`), and logs `Canceling the running
Task of Step '<name>': a Service in whose scope it falls is FAILED; the Task fails and is not
retried` (a Task of a Step outside that scope continues); a verdict decided during a scope's last
Task is returned by `stop_completed_scopes` and recorded the same way. A `RERUN` requeue never
consumes a Task retry (the local runner has none).

**Relaunch backoff.** RFC 0009 leaves the delay between relaunches to the scheduler: How Jobs Are
Run "Service failure and restart" step 3 says only that the scheduler relaunches the Service while
its restart policy has restarts left, and Template Schemas §9.5 bounds `maxRestarts` only from
below ("0 or greater"). `openjd run` waits before each relaunch after the first
(`relaunch_backoff` in `run/services.rs`): none before relaunch 1, 250 ms before relaunch 2, and
twice the previous wait before each later one, at most 30 s, so a `maxRestarts` up to
`2^63 − 1` with an `onRun` that fails at once relaunches 6 times in the first 10 s (the waits
before relaunches 2 to 6 add up to 7.75 s), and from relaunch 9 on once every 30 s. Before a wait it logs `Waiting <seconds> s before relaunching Service '<name>'
(relaunch <n> of <maxRestarts>)`. The wait is in `start_or_recover`, after the decision to relaunch
and the attempt is counted, and before the hold for a returned Step is checked, the old Session is
ended for a new-Session relaunch, or the Service is handed back to the gate (`Outcome::Regate`), so
every relaunch path waits, and a stop during the wait leaves the attempt used, as a hold does. Nothing is decided during it, and the Service's stop token ends it at
once (`Outcome::Stopped`, as for a stop before the wait): a stop, a scope completion, `fail_run`
and an interruption all cancel that token, so after `fail_run` no relaunch begins
([service-session.md](../sessions/service-session.md) invariant B). Tests:
`test_relaunches_back_off`, `test_an_interruption_ends_the_relaunch_backoff`,
`test_a_stop_during_the_relaunch_backoff_leaves_the_attempt_used`, and the unit test
`relaunch_backoff_doubles_up_to_its_cap`.

**Dependents of a relaunched Service** (How Jobs Are Run "Service failure and restart"). A
relaunch that began a new Service Session changed the Service's endpoints, so every Service that
lists it, or whose Sessions enter an Environment that lists it, directly or transitively, holds
endpoint values that are no longer valid. At the next gate (`restart_dependents`) the runner stops
each such dependent that has a READY Session, in the order of constraint 4 among themselves
(dependents before the Services they depend on, `stop_order`), logging `Service 'Front' (scope:
Step Work) is stopping: Service 'Back' began a new Service Session (completedTasks: KEEP; no
relaunch attempt consumed)`, ends its Session, and leaves it idle but active, so the gate starts
it again in a new Service Session once every Service it depends on is READY — `Service 'Front'
(scope: Step Work) is starting again in a new Service Session: Service 'Back' is READY` — with the
new in-scope endpoints, unless it lists a Step being returned to the queue, which holds it until
that Step has completed again (`hold_for_returned_steps`, "Failure and restart" above). The stop
consumes none of the dependent's `maxRestarts`, and gives back none it used: the instance's
relaunch count is carried into the new Session (`Managed::pending_relaunches`), so a start failure
of the restart is the dependent's own, decided by its restart policy, and makes it FAILED when it
has no relaunch left (`Service 'Front' (scope: Step Work) is FAILED: failed to start: …; 1 of 1
relaunch(es) used`). The count is carried in the same way across every stop that is not a failure,
including a stop because the scope completed, so `maxRestarts` bounds a Service's relaunches for
the whole run. The dependent's own `completedTasks` applies to its own scope exactly as for any
instance that is stopped and started again: under `RERUN` the completed Tasks of its scope are
returned to the queue (a `RERUN` observed at that stop, added to the pending plan, so the same
`Returning Step(s) …` path runs); under `KEEP` they stand. A dependent that gives no `completedTasks` (allowed only with
`maxRestarts` 0) is treated as `RERUN` — it has not said that its state survives a new instance —
and the log line says `completedTasks omitted, read as RERUN`. A relaunch within the same Service
Session keeps the same ports and requires nothing of dependents. Locally a new Session follows a
start failure or an `onRun` exit before READY (a suspected port conflict); host loss, suspension
and relocation do not arise with one host.

Lifecycle constraint 6 keeps a dependent whose current instance has not failed up while a Session is still
inside an Environment that lists it. So before the gate stops a dependent, it checks the Environments the
Task Session is inside (`TaskSessionHolder`, built by `RunContext::task_session_holders`): when one
lists a dependent it would stop, the gate leaves the stop undone, flags the relaunched Services
`pending_replaced` so that its next pass handles them as this one would have, and returns the
dependents in `GateOutcome::deferred_stops`. `RunContext::gate_services_for` then logs, from
`exit_task_session_before_stopping`, `Ending the Task Session before stopping Service 'Front': the
Session entered Environment 'Client', which lists it, and exits it while it still runs; the
remaining Tasks run in a new Task Session`, and exits every Environment the Session entered, in
reverse order, while the dependent still runs. It then runs the gate again with no holders, so that
the second pass stops and restarts the dependent, and holds a Service that lists a Step of the
pending plan, exactly as the first pass would have. The two passes' outcomes are merged (`GateOutcome::absorb`). When the gate has
finished, the runner forms a new Task Session for the remaining Tasks and enters the Environments
again in it, with the new endpoints. It does neither when a Service failed, when the Step waits for
the requeue (which forms the new Session itself), or when the run is stopping; and when the run is
already stopping once the Environments have exited, it runs no second pass.

**The rerun plan.** What a `RERUN` returns is decided once, when it is observed, by one function,
`RerunGraph::plan` in `run/rerun_plan.rs`.

**Invariant P.** The Steps a `RERUN` returns, and the Services handled for them, are a function of
the run's dependency graph and the scope of the Service whose `RERUN` was observed. One function
computes them, once, when the `RERUN` is first observed, and the result only grows until the
requeue applies and clears it. No Service state is an input: a state decides only what the
requeue does to a Service of the plan.

The plan starts from the selected Steps in the scope and adds, until nothing is added:

1. every selected Step that depends on a returned Step;
2. every Service that lists a returned Step, or depends on a Service of the plan (a *consumer*);
3. the selected Steps in the scope of every consumer whose `completedTasks` is `RERUN` or omitted.

Each rule adds one thing because of one other, so the plan of two `RERUN`s is the union of their
plans, and a later `RERUN` only adds to the pending one (`RerunPlan::absorb`).

State is not needed, because including a Service that has not consumed a returned Step's results
returns nothing extra. A Task in the Service's scope completes only while the Service is READY
(lifecycle constraint 3), which is only after the Steps it lists, and those listed by the Services
it depends on, have completed (constraint 2). So a completed Task in its scope shows that the
results were consumed, and without one there is nothing to return. A FAILED Service, which step 7
excludes, fails the run before any requeue: the gate before the requeue records the failure
(`RunContext::gate_services_for`), and `run_workload` then returns before `apply_rerun_plan` (CLI
test `test_rerun_failed_service_does_not_announce_a_requeue`). A plan computed from the Services'
states instead would depend on when it is computed: a Service that is idle because its relaunch is
held, or because it waits for a gate to start it in a new Service Session, looks like one that
consumed nothing.

`RerunGraph` is built when the Services are registered and holds no Service state, and
`ServiceManager::observe_rerun` is the only caller of `plan`, which makes the invariant hold by
construction. Every path that holds, stops, requeues or restarts for a `RERUN` reads the manager's
one pending plan:

| Path | How invariant P holds there |
| --- | --- |
| A failure during a Task (`run_task`, `begin_recovery`) | Adds the failing Service's plan to the pending one before any relaunch begins. The running Task is canceled only when its Step is in the failed Service's scope |
| A failure a gate observes (`gate`, `poll_failures`) | The same `begin_recovery` |
| A failure while the Task Session enters or exits an Environment (`watch_services_while`, `defer_failure`) | Adds the plan when the failure is deferred to the next gate, not at that gate |
| Dependents of a Service that began a new Service Session (step 8, `restart_dependents`) | Which Services stop depends on which hold a live Session with old endpoints (`stale_dependents`), as step 8 says. The scope of one that is stopped under `RERUN` or an omitted policy is a `RERUN` observed then, and is added before the stops. A `Stopping` one adds nothing |
| Starts and restarts (`start_pending`, `hold_for_returned_steps`) | Read the plan's Steps |
| A background relaunch (`Shared::hold_instance`) | Reads the same Steps, as published (`publish_holds`) |
| A gate's second pass after a deferred stop | Reads the same plan: there is nothing to pass from one pass to the other |
| The gate before a Step or a Task (`gate_services_for_step`) | With a plan pending, the Step waits for the requeue when the plan returns it (`rerun_returns`) or a Service in whose scope it falls is held (`held_for_step`) |
| The requeue (`apply_rerun_plan`) | Applies the plan to its consumers and clears it. A consumer with a Session is stopped, to start again; one stopped with its scope has its `completedTasks` applied; an idle one has nothing to stop |
| `run_workload` | `completed`, `step_walks` and `begun_steps` drop exactly the plan's Steps |

The test module `run/services/rerun_agreement.rs` checks the manager against a model of step 7 that
shares none of this. The model tracks which run of each Step, and which Session of each Service,
every Service Session was started with, and which Sessions each Task used, and takes from that what
consumed a returned result. An enumerator drives the real `ServiceManager`, with scripted Service
launches in place of processes and a paused clock, over graphs of up to 3 Services and 4 Steps,
every `completedTasks` value, and every choice of where one or two failures are observed (during a
Task, while an Environment is entered or exited, or at a gate), whether each relaunch stays in its
Session, and whether it has settled when the next event comes. At every requeue it compares the
Steps returned and the Services stopped with the model's, and at every launch it checks constraint
2. `every_requeue_agrees_with_step_7_after_one_failure` and
`every_requeue_agrees_with_step_7_after_two_failures` run about 67,500 interleavings; the ignored
`every_requeue_agrees_with_step_7_over_a_wider_sample` runs about 800,000. They do not cover a failure
that arrives while a gate waits, Environments that list Services, or an interruption, which CLI
tests cover. `test_rerun_returns_the_steps_of_step_7_over_a_sample_of_graphs` runs the binary over
48 combinations.

**Task Sessions that hold an old endpoint** ("Service failure and restart" step 8). A Session that
runs Tasks holds endpoint values in the `variables` and actions of the Environments it entered, so
when a Service begins a new Service Session, a Task Session that entered an Environment that lists
the Service runs no further Tasks. Each gate reports the Services that began a new Service Session
since the last one (`GateOutcome::new_sessions`: relaunched in one, or stopped and started again
as dependents, above), and `RunContext::gate_services` hands them to
`end_session_for_new_service_sessions`, unless the gate already ended the Session before stopping
a dependent it holds ("Dependents of a relaunched Service" above), when that log line is not
printed. A Job Environment lists a Service in its own `dependencies`, a Step Environment in its
Step's, which it shares (Template Schemas §9 visibility items), and the Job Template's lists a bound
required Service through its requirement (`ServiceManager::lists_one_of`). When an entered
Environment lists one, the runner logs `Ending the Task Session: Service 'Store' began a new
Service Session, and the Session entered Environment 'Client', which lists it; the remaining Tasks
run in a new Task Session`, or, when two or more entered Environments list one, names them all:
`the Session entered Environments 'Client1', 'Client2', which list it`. The runner then exits
every Environment the Session entered, in the reverse of the order it entered them, as at the end
of any Session, and runs the remaining Tasks in a new Task Session (`replace_task_session`, `New
Task Session for the remaining Tasks: <dir>`; the old Session's working directory is removed
unless `--preserve` keeps it). The new Session enters the same Environments again, in order, with
the current endpoints; the gate has made every such Service READY first. A Task that was running
when the Service began its new Session was handled by step 1 (canceled and requeued under `RERUN`,
or left to finish under `KEEP`), and the Session ends at the next gate, before the next Task. A
Session that entered no such Environment is kept: Tasks resolve `Service.*` per Task, so they see
the new value without further action.

`openjd run` runs every Session on one host, one Task Session at a time, so the cases it can show
are a new Service Session after a start failure and after an `onRun` exit before READY, at the gate
before a Step or a Task, or promoted during a Task. A relocation of a Service to another host, host
loss and suspension, and several open Task Sessions of which only some entered a listing
Environment, do not arise here.

The relaunched Service's own old Session, however, is ended by the background relaunch
task before the gate runs, so a READY dependent outlives the Service it lists by up to
one gate interval and its `onExit` runs after the listed Service's. The same holds when
a Service becomes FAILED while a dependent is READY. Constraint 4 allows both: it orders
stops of a Service whose current instance has not failed ("Stopping", invariant O, below).

Not implemented: suspension (constraint 9's `KEEP`-only pause — a Service may be
suspended only if its `completedTasks` is `KEEP`, and not while any Service that lists
it has a Session) — a single-process runner never pauses a Job; relocation and host
loss do not arise with one host.

### Stopping (constraints 4, 6, 7)

A Service is stopped when its scope completes — no Step still to run that runs a Task is in it
("A Step that runs no Task", above)
(`ServiceManager::stop_completed_scopes`, after each Step, with the Steps that remain, once
the Task Session has exited the Step's Environments and the Job Environments down to the
first one that lists such a Service, `RunContext::exit_environments_of_completing_scopes`,
so their `onExit` runs while the Service is up; no Step still to run enters one that lists
it),
or the run ends, fails, or is interrupted (`stop_all`, after the Task Session has
exited the Job's Environments). A set of Services is stopped (`stop_set`) in reverse
topological order of their dependency graph: a Service before any Service it depends
on, Services that do not depend on one another in reverse registration order. A
Service whose scope is every Step is therefore stopped only at the end of the run,
after every Service scoped to Steps; a Service two Steps list is stopped after the
second of them, before any later Step runs.

The manager decides the end of a Service's Service Session as soon as it has decided to stop
the Service. Every Service Session is created with the Service's stop token as its
`ServiceSessionConfig::decide_end_on`, so canceling the token (`Managed::decide_end`) decides the
end wherever the Session is held, READY in the manager or in a start or relaunch under way. The
rule is that whenever a Service's scope completes, by any route, its end is decided before any
Task Session exits an Environment that lists it. So the token is canceled when the scope completes
with its last Step (`complete_scopes`, after the Step's last Task returns); for every Service
(`complete_all_scopes`) the moment the run fails (a Task, an Environment's `onEnter` or `onExit`,
or a Service failed, at a gate or during a Task of its scope): the run's failure flag can be set only by `RunContext::fail_run`, which
decides every Service with it (`run_failure.rs`), since the run then runs no further Task and every
scope has completed; for every Service when the run ends without failing, before the last Step's
Environments exit (`execute_step`'s `run_goes_on`: the run's last Task has returned, or the Tasks
ended with an error; `run_workload` and `execute` call it again before the Job Environments exit);
before a set is stopped (`stop_set`); for every consumer a requeue stops (step 7) and every
dependent a gate pass stops (step 8), before the first of them is stopped
(`decide_ends_before_stops`, unit test `every_end_is_decided_before_the_first_stop`), since one
decision stops them all: while another is being stopped, no `openjd_fail` line or failed probe
cancels a Service's `onRun` (`test_rerun_consumer_keeps_running_while_another_is_stopped`), and one
whose `onRun` exits has not failed, uses no relaunch and starts again
(`test_rerun_consumer_that_exits_while_another_is_stopped_has_not_failed`,
`test_dependent_that_exits_while_another_is_stopped_has_not_failed`);
and when the run is interrupted (the token is a child of the run's). A Service that becomes FAILED
during a Task outside its scope lets the Task finish, and the run fails when it returns; every
start or relaunch that has reached FAILED by the time a Step's Tasks end is collected, recorded for
the Results and fails the run before the Step's Environments exit
(`RunContext::collect_finished_service_failures`). One that reaches FAILED during those exits is
collected by the next gate or `stop_all`. Deciding every Service at a
failure cuts short every other Service's start or relaunch under way then, which How Jobs Are Run
"Service failure and restart" allows: nothing observed after the scope has completed is a failure
of the Service.
[service-session.md](../sessions/service-session.md) tables each route with where it is decided
and its test. When
a step 8 stop is deferred until the Task Session has exited an Environment that lists the
dependent (`defer_stops_for_task_session`), the dependent's Session is decided directly
(`ServiceSession::decide_end`). From then on the Service Session's health check no longer cancels `onRun` (no missed heartbeat,
`onRun` `timeout` or `openjd_fail` line stops it), and the watchers (`poll_failures`,
`wait_ready_instance_failure`) skip it, so nothing observed in it is an instance failure ("Service
failure and restart"). This is what keeps a Service up while a client Environment's `onExit`
still reaches it (lifecycle constraint 6; `test_service_stays_up_for_a_client_on_exit_after_its_scope_completes_heartbeat`,
`_timeout`, `_fail`, `test_job_wide_service_stays_up_for_a_step_environment_on_exit`,
`test_relaunch_cut_short_stays_up_for_a_client_on_exit`, and
`test_new_session_dependent_stays_up_for_a_client_on_exit_while_its_stop_waits`).

Stopping is `ServiceSession::end()`: cancel `onRun`
with its own `cancelation` method, `onExit` (if any action ran), Environments exited
in reverse, working directory deleted (kept under `--preserve`, with its path
logged). A background start or relaunch in flight is cut short through the Service's
stop token (the Service's running action is canceled through its cancel handle) and
its Session ended the same way; the stopped Service returns to idle, with a fresh
token, so a later `RERUN` can start it again. A Service whose Session never started is
skipped; a FAILED Service's Session was ended when it failed. A relaunch that had
already decided FAILED when the stop reaches it (its attempts ran out during the
scope's last Task, before the scope's completion canceled its token) keeps that
verdict: `stop_set` returns the failure and the scope fails. An internal error while
stopping one Service (its background task panicked) does not stop the stopping of the
others: every Service in the set is stopped, in order, and the first such error is
returned afterwards (not covered by a test: the path needs a panicking background task,
which the public interface cannot provoke).

**Invariant O (stop order, How Jobs Are Run "Service lifecycle" constraint 4).** Whenever the
runner ends the Service Session of a Service whose current instance has not failed, it has first
ended the Session of every Service that lists it and holds a live Session: one READY, one whose
start or relaunch is under way (`Busy`), or one cut short at the gate (`Stopping`). A Service
lists X when it names X in its `dependencies` or its Sessions enter a Job Environment that names X
(`Managed::depends_on_services`). An instance has failed from the failure the runner observes (an
instance failure, or a start failure) until a relaunch launches `onRun` again; a first start has
no Service with a live Session that lists it (constraint 2). The rule is kept by construction: a
Session whose current instance has not failed is ended only by `end_session_of`, and only from
`stop_set`, `restart_dependents` and `apply_rerun_plan`, which each end a set of Services in `stop_order` (dependents
first) and take into the set every Service with a live Session that lists a member. Every other
path that ends a Session ends that of a failed instance, which constraint 4 does not order. The
unit tests `a_service_cut_short_at_the_gate_is_ended_before_a_service_it_lists` and
`a_stopping_service_is_ended_with_its_completed_scope_before_a_service_it_lists` check the order
on the two paths a `Stopping` Session can take (`Shared::ended`);
`a_replaced_service_that_lists_a_stale_one_is_stopped_first` checks a lister that began a new
Session itself, `test_a_replaced_lister_holding_an_old_session_is_stopped` one whose `onRun`
launched before the Service it lists moved to a new Session in the same gate pass, and
`restart_dependents_handles_every_candidate_kind_and_cause` checks `restart_dependents` over every
kind of candidate (READY, `Busy`, `Stopping`, replaced holding an older or the current Session of
the Service it lists, stopped with its scope) and every cause (it lists a replaced Service, or a
stale one), with the Steps a `RERUN` candidate returns.

| Path that ends a Service Session | Instance | How invariant O holds there |
| --- | --- | --- |
| The gate's `await_busy`, `Outcome::Stopped` arm (a start or relaunch cut short by its stop token by an interruption; `fail_run` cancels the tokens too, but no gate runs once the run has failed, `is_stopping`) | not failed once the relaunch has launched `onRun` | It ends nothing: the instance, with its live Session, is held as `State::Stopping`, never started or watched again, and ended by the gate's `restart_dependents`, or the requeue's `apply_rerun_plan`, when a Service it lists is stopped there, or else by `stop_all` (which always follows, in `execute`) through `stop_set` |
| `stop_set`, from `stop_all` | any | Every Service is in the set, so every READY Service that lists a member is in it, and `stop_order` ends it first. A `Busy` entry's task is awaited, cut short, and its Session ended in the same order (`end_session_of`) |
| `stop_set`, from `stop_completed_scopes` | any | The set is every Service whose scope completes (`scope_completes`: active, or `State::Stopping`). A READY or `Busy` Service is active, and the scope of a Service that lists X is inside X's (Template Schemas §9.1), so a Service with a live Session that lists a member has a completed scope too and is in the set |
| `apply_rerun_plan` (How Jobs Are Run "Service failure and restart" step 7) | any | It ends the plan's consumers that have a Session. The plan holds every Service that depends on a consumer, so every Service with a live Session that lists a member is a member |
| `restart_dependents` (How Jobs Are Run "Service failure and restart" step 8) | any | It ends the stale set, which `stale_dependents` closes under every Service with a live Session (READY, `Busy` or `Stopping`) that depends on a member, in `stop_order`; a `Stopping` member is ended and not started again. A Service that began a new Service Session in the same gate pass (`replaced`) is closed over too, and being in `replaced` does not make it stale. A Service listing one of `replaced` is stale unless its READY instance holds that Service's current Session: the Session number the listed Service was READY in when the lister's Session started (`Instance::dependency_sessions`, set by `start_pending`) is the one it is READY in now (`holds_current_session`). A candidate whose instance cannot be read (a start or relaunch under way, `Busy`), or whose listed Service is not READY, counts as not holding it, so the rule errs toward stopping: at worst a restart more, never a dead endpoint kept. A `Busy` candidate that becomes READY later was already stopped in the pass that saw its listed Service replaced, or, when `defer_stops_for_task_session` deferred that pass's stops, in the next pass, by the same comparison, and one promoted READY during a Task is checked at the next gate, by the same comparison, when its listed Service's new Session is in that gate's `replaced`. A replaced Service whose new Session made the set stale is not otherwise in it: its old Session was ended by its relaunch, after a failure (next rows). `defer_stops_for_task_session` takes the same set from `stale_dependents` |
| `start_or_recover`, FAILED (attempts exhausted) | failed | Not ordered by constraint 4. Its READY dependents are stopped as their scopes fail |
| `start_or_recover`, a relaunch that requires a new Service Session | failed | Not ordered. Its READY dependents are stopped by `restart_dependents` at the next gate |
| `start_or_recover`, a relaunch held for a returned Step (`Outcome::Held`) | failed | Not ordered |
| `start_or_recover`, `Launch::Regate` (an Action refused because a Service of the dependency set is not READY) | failed; a first start; or a start again after a stop (steps 7 and 8, or a scope that completed) | Refused before this attempt's `onRun` was launched, so a relaunch's current instance is still the failed one. A first start has no Service with a live Session that lists it (constraint 2), and a start again after a stop has none either: the Services that list it were stopped with it, and start only once it is READY |

**Teardown errors.** A Service Session's teardown (`ServiceSession::end`) fails when its `onExit`
fails, or the exit of an Environment it entered fails. That is a failed action, so the run fails
("Error Handling and Exit Codes"): `end_instance` logs `ERROR: Service '<name>' teardown reported
an error: …` and records the error (`Shared::teardown_errors`), and the run takes the recorded
errors and calls `fail_run` wherever it acts on Service results:
after each gate pass (`gate_services_for`), before a Step's Environments exit and after an
Environment exit that saw a Service fail (`collect_finished_service_failures`), after the stops of
a completed scope (`execute_step`) and of the Services that list a returned Step (the requeue),
and after `stop_all`, where every Session has ended, so no teardown error is missed. A Session
that ends in the background, for a relaunch, fails the run at the next of these, so the run
finishes the Task that is running then. It is not a failure of the Service: no Service becomes
FAILED, none is relaunched for it, and none is named in the Results. Tests:
`test_a_failed_service_on_exit_fails_the_run` (text and `--output json`),
`test_a_failed_service_on_exit_in_a_relaunch_fails_the_run_at_the_gate`. An internal error from
`stop_all` (a background task that panicked) is logged and fails the run too
(`RunContext::record_stop_all`; `run::tests::an_error_stopping_the_services_fails_the_run`).

An interruption (Ctrl-C) cancels the running Task through the shared cancellation
token, and the Services through the manager: a Service Session does **not**
share the run's token — a token canceled during teardown would also cancel `onExit`
and the Environment exits, which constraint 7 wants run — so the manager cancels a
running `onEnter`/`onRun` through the Session's cancel handle and then ends the
Session normally. The readiness gate stops its loop the moment the run's token is
cancelled (and starts nothing more), so a Service left idle waiting for a relaunching
dependency terminates the gate rather than erroring or spinning; teardown then runs
through `stop_all`. A relaunch or start the gate was awaiting when the interrupt arrived returns
`Outcome::Stopped`, and the gate does not end its Session: it holds the instance as
`State::Stopping`, and it is ended in `stop_order`, after every Service with a live Session that
lists it, whose `onExit` therefore runs first: by the gate's `restart_dependents` when a Service it
lists is stopped there, and otherwise by `stop_all` (invariant O below;
`test_interrupt_during_a_relaunch_stops_a_ready_dependent_first`).

**A second interruption.** The signal handler (`install_signal_handler`) keeps its signals
installed for the whole run. The first SIGINT or SIGTERM (Ctrl+C or Ctrl+Break on Windows) does
what the paragraph above says; a Service Session's teardown then runs its `onExit` and its
Environment exits in full, as constraint 7 says. A second one logs `Second interruption signal
received: canceling the Services' teardown` and cancels `ServiceRunConfig::teardown_cancel_token`,
which every Service Session has as its session-wide `SessionConfig::cancel_token`: every Service
Session action running then, or begun later, is canceled with its own cancelation method
(`ERROR: Service '<name>' teardown reported an error: Service '<name>' onExit failed: canceled`),
and the run exits once every Session has ended. Later signals change nothing more. This gives a
Service Session's teardown what openjd-rs main gives a Task Session's on the first signal: main
passes its interruption token to the Task Session as its session-wide cancel token
(`create_session`), so the first signal cancels that Session's `onExit` actions as well. How Jobs
Are Run constraint 7 asks for a Service's teardown to run, so the Service path runs it after the
first signal and cancels it only on a second. Two signals of one kind (two SIGINTs, say) that
arrive before the handler has read the first count as one, since the operating system and tokio
merge a pending signal; two key presses are far enough apart, and a SIGINT and a SIGTERM are never merged. A second signal does not
shorten a cancelation already under way: an action the first signal canceled, such as a Service
`onRun` or `onEnter` with `NOTIFY_THEN_TERMINATE`, still gets the rest of its notify period, and
the second signal cancels the actions that begin after it, such as the `onExit` that follows.
Test:
`test_a_second_interruption_cancels_service_teardown`.

### Output

Service lifecycle is logged on the run's timeline with the same banners the
Environments use (`Starting Service: <name>` / `Stopping Service: <name>`; a `WITH_CONSUMERS`
Service's start banner adds ` (placement: WITH_CONSUMERS)`, see "Services placed with their
consumers" above) and one line per event naming the Service. The lines that describe a state
the scheduler tracks — `endpoints`, `is UNHEALTHY`, `is UNREADY`, `is FAILED`, `is stopping`,
`is starting again` — also carry the scope: `(scope: every Step)`, `(scope: Step Render)`, or
`(scope: Steps Gather, Scatter)` (sorted Step names), the `Display` of `job::ServiceScope`, and
so does the loopback line of rule 5 of "Services placed with their consumers"; the per-Session
and per-launch lines (`Session enters`, `working
directory`, `onRun launched`, `is READY`, `onRun (launch N) …`, `Relaunching …`, `stopped`)
do not. The lines: endpoints
(`Service 'Cache' (scope: every Step) endpoints: main -> 127.0.0.1:41235`; a UDP port's
address is suffixed `/udp` — `ingest -> 127.0.0.1:50780/udp` — and a TCP port's is
unsuffixed), the loopback line of rule 5 of "Services placed with their consumers", the Job
Environments the Service Session enters
(`Service 'Cache' Session enters Job Environment(s): Shared, Conda`, or `Service 'Cache'
Session enters no Job Environment`; Template Schemas §4 item 8), `working directory: <path>` (the
Service Session's, printed as soon as it is allocated — the only place the path appears unless
`--preserve` keeps it), `onRun launched (launch N in this Session); health check: <TYPE>[ on
<port>, <port>] (readinessTimeoutSeconds N[, readinessIntervalSeconds N], healthIntervalSeconds
N, failureThreshold N)` (a `TCP_CONNECT` check names the ports it probes — `TCP_CONNECT on api` —
since a Service with UDP ports is probed on its TCP ports only; or `…, no heartbeat after READY)`
for a `STDOUT` check without one), `is READY[: <message>]`, `is UNHEALTHY: N consecutive health
probes failed (failureThreshold: N); last probe:
<what failed>`, `is UNREADY: <reason> (completedTasks: <policy>)` (a reason that quotes
an `openjd_fail` message carries it redacted, as the echoed line was), `onRun (launch N) canceled;
exit code: N/A` or `… exited; exit code: <n>` (how the failed instance's `onRun` ended:
`canceled` when the runtime canceled it after UNHEALTHY, a reported `openjd_fail`, or a
readiness timeout, `exited` when
it exited on its own; logged once the exit is collected and always before the relaunch
or FAILED line, so the old instance is seen gone before the new one starts — How Jobs Are Run
"Service failure and restart" step 2. For a failure detected while the instance was READY it
follows the `is UNREADY` line; for one the start task itself observes — a readiness timeout, or
UNHEALTHY before READY was seen — it precedes it. An exit *before* READY has no separate line: its
`is UNREADY` reason already carries the exit code), `Relaunching Service '<name>' onRun in its
Service Session (relaunch N of M): <reason>` / `… in a new Service Session …`, `is FAILED:
<reason>; N of M relaunch(es) used (restartPolicy.maxRestarts)`, and `stopped` (or `stopped;
working directory preserved at: <path>` under `--preserve`). The `<reason>` of a failure is one of
`failed to start: …`, `onRun exited before becoming READY (exit code: N[; <fail message>])`, `did
not become READY within readinessTimeoutSeconds`, `onRun exited while the scope still had work
(…)`, `instance UNHEALTHY: <the UNHEALTHY detail>`, or `onRun reported openjd_fail: <message>`.
The Service's subprocess output streams through the session logger like a Task's, with the
`[onHealthCheck]` tag the runtime adds — including the runtime's WARN line when the Service's
`onEnter` uses `openjd_redacted_env` without the document declaring `REDACTED_ENV_VARS` (see
[Environment Lifecycle](#environment-lifecycle) "Per-document extension profiles").

**Attribution inside a Service Session.** Once Tasks run, a Service's `onRun` output
interleaves with Task output in the single run log, and the sessions runtime enters a
Service Session's Environments and runs its actions internally, where the CLI cannot
print banners of its own. Both are solved with the Session's log tag
(`SessionConfig::log_tag`, `specs/sessions/logging.md`): every Service Session is
created with `log_tag = "Service <name>"` — `"Service <name> (from <document>)"` for an
external Service — so **every line the Service Session logs is prefixed `[Service
<name>] `**: its Environments' `onEnter` / `onExit` output, `onEnter`'s, `onRun`'s,
`onExit`'s, the `Output:` headers, and the process-control lines. The concurrent
`onHealthCheck`'s lines keep the Template Schemas §9.7.1 rule-3 action tag *after*
the Service tag: `[Service Files] [onHealthCheck] CHECK_OK`. A tagged Session's
section banners collapse to one tagged line each, and the CLI's `SessionLogger`
prints `BANNER` records that carry a session tag (it still drops the untagged Task
Session's, whose banners the CLI prints itself) — except the Session's outermost
`Starting Service:` and `Ending Service:` lines, which the CLI's own framed `Starting
Service:` / `Stopping Service:` banners already cover and which are dropped
(`DUPLICATE_SESSION_BANNERS`) — so a Service Session's phases read:

```
--------- Starting Service: Files                        ← the CLI's banner (4 lines)
Service 'Files' (scope: every Step) endpoints: main -> 127.0.0.1:41235
Service 'Files' Session enters Job Environment(s): Shared
Service 'Files' working directory: /tmp/OpenJD/cli-1234-svc-Files-0abc…
[Service Files] --------- Entering Environment: Shared
[Service Files] Output:
[Service Files] Shared.onEnter running in a Session
[Service Files] --------- Service onEnter: Files
[Service Files] Output:
[Service Files] --------- Service onRun: Files (launch 1)
Service 'Files' onRun launched (launch 1 in this Session); health check: TCP_CONNECT on main (readinessTimeoutSeconds 300, readinessIntervalSeconds 1, healthIntervalSeconds 30, failureThreshold 3)
[Service Files] Output:
Service 'Files' is READY
…
--------- Stopping Service: Files                        ← the CLI's banner (4 lines)
[Service Files] --------- Service onExit: Files
[Service Files] --------- Exiting Environment: Shared
Service 'Files' stopped
```

The CLI's own event lines (`Service 'Files' …`) are not tagged: they are the run's
narrative, not the Session's output. The Task Session carries no tag, so Task and
Task-Session Environment output is unchanged.

**`--verbose` and the probe timeline.** The sessions runtime records every health probe
result as a tagged `PROCESS_CONTROL` record — `Service '<name>' is not yet READY: <why>`
(info, before READY), `Service '<name>' health probe ok` (debug), `Service '<name>' health
probe ok; failure count reset from n` (info), `Service '<name>' health probe failed (n of t):
<why>` (warn) — for every check type: a `TCP_CONNECT` connection, a `COMMAND` exit, a
`STDOUT` heartbeat line or its missed interval. `SessionLogger` prints these only at
`--verbose` (`log::max_level() >= Debug`), with the Service's tag (`[Service <name>] …`, or
`[Service <name> (from <label>)] …` for an attached Service), so the timing of a
`TCP_CONNECT` or `STDOUT` check — which has no command output of its own — can be read off
the log; the default log carries only the state changes (`is READY`, `is UNHEALTHY`). The
probe that reaches `failureThreshold` has no record of its own: it is the `last probe` of the
UNHEALTHY line, which the CLI prints once. `is_probe_result` in `main.rs` recognizes a probe
result by its shape: it removes the record's own tag prefix (`LogTag::prefix` of the record's
`openjd_session_tag` and `openjd_action` fields, so a label holding `] ` or quotes changes
nothing), and the rest must be `Service '<name>' ` followed by `health probe ok` (alone or with
`; failure count reset from n`), `health probe failed (` or `is not yet READY: `. A
`<ServiceName>` is an `<Identifier>`, so the name ends at its first `'`. The runtime's other
tagged records are not probe results, so none is printed beside the CLI's own line: the
UNHEALTHY record (`Service '<name>' is UNHEALTHY: …`), and the READY and `openjd_fail` records
(`Service '<name>' is READY: <message>`, `Canceling Service '<name>' onRun: it reported
openjd_fail: <reason>`), even when the text the Service wrote holds one of those phrases.
A daemon (RFC 0014) of an Environment a Service Session enters is probed the same way, and
its records carry the Service Session's tag and the daemon's (`[Service <name>] [<Environment>
onDaemonRun] Environment '<Environment>' daemon health probe ok`). After the prefix,
`is_probe_result` also takes `Environment '<Environment>' daemon ` followed by the same
phrases, where `<Environment>` is the action tag's name before ` onDaemonRun` (before
` onWrapDaemonRun` when a wrapping Environment's hook runs the daemon, whose records carry that
tag), so an Environment name holding `'` changes nothing. `--verbose` prints a daemon's probe results and,
as for a Service, not the runtime's UNHEALTHY and FAILED records of it, whose reasons the CLI's
failure lines carry (`verbose_prints_a_service_session_daemons_probe_results_once`). The Task
Session has no tag, so the probe results of a daemon there are not printed.

A FAILED Service is reported **once in the log** (`… is FAILED: <reason>`) **and once in
the Results** (`Failed Service: <name> (scope: <scope>): <reason>`; the result message
becomes `Service '<name>' (scope: <scope>) failed: <reason>`), and as `failed_services`
(`name`, `scope` — the scope text, `every Step` / `Step A` / `Steps A, B` — and
`reason`) in the JSON/YAML result. It is not echoed to stderr and not restated before
`Session ended with errors.` The exit code is 1.

**Before any Service starts**, the Services the selection may start (`services_that_may_start`:
one whose scope is every Step, or holds a selected Step, when a selected Step in its scope runs a
Task, the rule the readiness gate follows; a Service none of whose selected Steps runs a Task is
not one) are checked for two
that pin the same `(protocol, port)` number (`PortAllocator::reserve_requested`, through
`ServiceManager::reserve_requested_ports`):
template validation accepts the template (the two could be placed on different hosts),
but the single-host runner cannot honor both and fails the run then — `Service 'B' port
'p' requests TCP port 47200, which is already allocated to another Service of this run
(Service 'A' port 'p')` — rather than after A is READY. An external Service is named
with its document on both sides of that line (`Service 'Cache' (from queue.yaml) port
'main'`), since two documents may each declare a `Cache`. The same call reserves every
pinned number for its owner before any Service starts (nothing when the check fails), so a
free port handed to an earlier-starting Service never takes a number a later one has
pinned.

**`--step` without `--run-dependencies`**, when the selected Step's Service lists a Step
that is not being run: the Service is started as if that Step had completed, as the
Step's own dependencies are treated, and the log says so before the Service starts —
`Service 'Lookup' depends on Step(s) 'Prepare', which is not being run (--step without
--run-dependencies); starting it as if it had completed`.

An **external Service** (one from an `--environment` template) is named with its
document everywhere a Service of the Job Template is named alone, so two
same-named Services are told apart: the banners read `Starting Service: Cache (from
queue-cache.yaml)` / `Stopping Service: Cache (from queue-cache.yaml)`, every event
line `Service 'Cache' (from queue-cache.yaml) …`, the Results lines
`Service 'Cache' (from queue-cache.yaml) (scope: every Step) failed: …` and `Failed
Service: Cache (from queue-cache.yaml) (scope: every Step): …`, and the
`failed_services` entry gains
a `document` key holding the template's path as given on the command line (absent
for the Job Template's own Services). The document is the label the CLI passes to
`create_job`, so it matches the submission-time error paths.

## Script Runtime Delegation

The CLI passes the instantiated `StepScript`, task parameter values, and the step's
serialized symbol table to `Session::run_task()`. The sessions crate owns script-level
`let` evaluation, embedded-file allocation and materialization, action format-string
resolution, subprocess execution, and path-mapping symbol materialization. The CLI only
selects and sequences tasks.

## Host-Context Function Library

The CLI passes the instantiated job's `ModelProfile` and path-mapping rules through
`SessionConfig`. `Session::with_config()` derives the matching expression profile and
host-context function library used by the Job Template's environment and task actions.
An attached Environment Template's Environment carries its own profile into the
Session (`enter_environment_with_profile`), and each Service Session's `SessionConfig`
carries the profile of the Service's own document; see
[Environment Lifecycle](#environment-lifecycle) and [Services](#services-rfc-0009).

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
| `profile` | `ModelProfile` built from the job template's declared extensions (the Task Session; a Service Session gets its own document's — `ServiceRunConfig::profile_for`) |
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

With `--preserve`, each directory a `Working directory preserved at:` line names
(one per Task Session; a run that replaces its Task Session prints one per Session)
exists after `openjd run` exits, whether the run succeeded, a Task failed, or it ended
with an error before the summary, which still prints those lines. The CLI never
removes them; the user does.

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

When a Service failed its scope (RFC 0009) the result additionally carries
`"failed_services": [{"name": "Cache", "scope": "every Step", "reason": "..."}]` (the
`scope` is the same label the log uses — `every Step`, `Step A`, or `Steps A, B` — see
§ Output; an external Service's entry also carries `"document": "<path given to
--environment>"`, since Service names are scoped to their document), the `status` is
`error`, and the `message` names the first failed Service; the human-readable output
appends a `Failed Service: <name>[ (from <document>)] (scope: <scope>): <reason>` line
per Service.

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
- Exit code 1: Any action failed (a Service Session's `onExit` or Environment exit
  included, RFC 0009, "Stopping"), a Service became FAILED (RFC 0009), setup failed,
  or interruption was observed

On action failure, the session continues to exit environments (cleanup) but skips
remaining tasks. The `session_failed` flag tracks whether any action returned a
non-`Success` state.

An interruption signal cancels the active session action. On Unix the handled
signals are SIGINT and SIGTERM; on Windows they are Ctrl+C and Ctrl+Break
(Ctrl+Break matters because a process started with CREATE_NEW_PROCESS_GROUP —
as worker tooling typically does — cannot receive Ctrl+C, making
CTRL_BREAK_EVENT the only console event another process can deliver to the
CLI alone). An interruption observed between actions also marks the run
failed, so stopping between environment entries cannot produce a successful
zero-task result. The run prints "Interruption signal received.", reports the
session as failed, and exits with code 1.

The cancel carries no time limit, so each action is canceled with its own
cancelation method: a `NOTIFY_THEN_TERMINATE` action, and an ENV_DAEMON daemon
with that method, has its whole notify period to exit before it is killed
(Template Schemas §5.3.2; [subprocess.md](../sessions/subprocess.md)). A process
that ignores the notify signal keeps the run waiting that long.

Setup errors (file not found, parse failure, invalid parameters) return immediately
via `Result::Err`, which `main()` prints to stderr before exiting with code 1.

## Differences from Python CLI

| Aspect | Python | Rust |
|--------|--------|------|
| Session wrapper | `LocalSession` context manager | Direct `Session` API calls |
| Signal handling | SIGINT/SIGTERM handlers with `cancel()` | Tokio signal task cancels the session token |
| Adaptive chunking | In `LocalSession._run_tasks_adaptive_chunking()` | Inline in task iteration loop |
| Step ordering | `StepDependencyGraph` topological sort for all-steps mode | `StepDependencyGraph` topological sort |
| Environment conversion | Implicit (Python sessions accept template types) | Done by job creation (`create_job`) |
| Services (RFC 0009) | Not implemented | `ServiceManager` orchestrates Service Sessions (see [Services](#services-rfc-0009)) |
| Callback | `LocalSession._action_callback()` handles states | No callback; result checked after each await |
