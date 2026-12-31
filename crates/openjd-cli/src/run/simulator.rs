// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The scheduler simulator of `openjd run` (`docs/control-flow-prototype-plan.md`
//! C1 and L8): the state of each Step, loop, and job output while a
//! `CONTROL_FLOW` Job runs.
//!
//! `create_job` returns each Step and loop bound, skipped, or pending inputs
//! (RFC 0011 §Step input binding, RFC 0013 §Loop binding). The simulator keeps
//! its own copy of the Job and, whenever a Step's Tasks become known or a Step
//! or loop succeeds or is skipped, advances every pending Step with
//! `advance_step_binding` and every pending loop with `advance_loop_binding`
//! until nothing changes, then evaluates every job output whose inputs have
//! become concrete. A group that fails stops the run, as a failed Task does.
//!
//! A loop runs its iterations one after another (RFC 0013 §Iterations): each
//! iteration's body Step instances are created with `start_iteration`,
//! advanced with `advance_body_step_binding`, and run through the same
//! per-Step path as a top-level Step ([`Slot::Body`]); then
//! `evaluate_iteration_boundary` continues or ends the strand. A loop with a
//! `parameterSpace` has one strand per combination (RFC 0013 §Strands): the
//! simulator first ends every strand with zero iterations, then runs the
//! other strands one after another in parameter-space iteration order, each
//! to its end, and records each with `end_strand`; `collect_loop_outputs`
//! then gives the loop's outputs. A Job without
//! `CONTROL_FLOW` has only bound Steps and no job outputs, so for it the
//! simulator only records what ran.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use indexmap::IndexMap;
use openjd_expr::ExprValue;
use openjd_model::job::{
    BoundaryOutcome, GroupReport, GroupState, Job, JobOutputValue, KnownBeforeFailure, Loop,
    LoopBinding, LoopEnd, LoopExpression, LoopIteration, LoopProducerState, LoopProgress,
    LoopResult, LoopStrandResults, ProducerState, Step, StepBinding, StepInputs,
};
use openjd_model::outputs::TaskOutputs;
use openjd_model::step_dependency_graph::StepNodeKind;
use openjd_model::template::{JobTemplate, StepLoop};
use openjd_model::types::{
    JobParameterValues, OutputCollectMode, StepFailurePolicy, TaskParameterSet, ValidationContext,
};
use openjd_model::{ChunkTaskIndex, ModelError};
use openjd_sessions::action::ActionOutputs;

use super::RunError;

/// A top-level entry of the Job's `steps`: a Step (an index into
/// `job.steps`) or a loop (an index into `job.loops`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Node {
    Step(usize),
    Loop(usize),
}

/// A Step whose Tasks the run can run: a top-level Step (an index into
/// `job.steps`), or a body Step instance of the iteration in progress (its
/// index in the loop's body). Only one loop runs at a time, and only its last
/// iteration is in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Top(usize),
    Body(usize),
}

/// A Step's or loop's state in the simulator: RFC 0011 §Step states and
/// RFC 0013 §Loop states, with `Bound` for `READY` and `Blocked` for a Step
/// that can never run because a dependency failed, is blocked, or has
/// incomplete outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SimStepState {
    Pending,
    Bound,
    /// A loop whose iterations are running.
    Running,
    Skipped,
    Succeeded,
    Failed,
    Blocked,
}

impl SimStepState {
    /// RFC 0011's name for the state, for `--output json|yaml`.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING_INPUTS",
            Self::Bound => "READY",
            Self::Running => "RUNNING",
            Self::Skipped => "SKIPPED",
            Self::Succeeded => "SUCCEEDED",
            Self::Failed => "FAILED",
            Self::Blocked => "BLOCKED",
        }
    }

    fn of_step(step: &Step) -> Self {
        match step.binding {
            StepBinding::Bound => Self::Bound,
            StepBinding::PendingInputs(_) => Self::Pending,
            StepBinding::Skipped => Self::Skipped,
        }
    }
}

/// How the Tasks of a running Step's Actions are placed in its per-Task
/// iteration order, for a Step that declares output variables.
#[derive(Debug)]
enum Placement {
    /// An unchunked parameter space iterated in order: the next Action is the
    /// next Task. No index is built, so a large space costs nothing until its
    /// Tasks run.
    Sequential(usize),
    /// A chunked space run in iteration order of its chunks.
    Indexed(Box<ChunkTaskIndex>),
    /// Tasks given with `--tasks` or `--task-param`, in any order: each
    /// Action's Task parameter values, `CHUNK[INT]` value, and outputs, in
    /// the order they ran. They are placed at their per-Task indices only
    /// when they are known to be every Task of the Step (see
    /// [`Simulator::finish_step`]), so a run of a few Tasks of a large space
    /// never walks it.
    Explicit(Vec<(TaskParameterSet, Option<i64>, TaskOutputs)>),
    /// A chunked Step whose `onFailure` is `CONTINUE`, run from its
    /// parameter space, within the `TaskFailed` limit or over it: each
    /// Task's outputs are placed at the per-Task index the iterator gives it
    /// (`StepParameterSpaceIterator::last_tasks`).
    ByOutcomes,
}

/// What a Step whose `onFailure` is `CONTINUE` records of its Actions, from
/// which its failed Tasks are known when it finishes: every Task that no
/// successful Action ran (RFC 0011 §Continuing after Task failures item 3;
/// a failed chunk fails each of its Tasks, RFC 0012 §Chunked Steps). It is
/// dropped when the Step finishes.
#[derive(Debug)]
struct TaskOutcomes {
    /// Within the `TaskFailed` limit (`job::task_failed_fits`), which Tasks
    /// succeeded, recorded per Task; `None` over it, where they are only
    /// counted.
    record: Option<OutcomeRecord>,
    /// How many Tasks a successful Action ran, each counted once.
    succeeded_tasks: u64,
    /// Over the limit, for Tasks given with `--tasks` or `--task-param`:
    /// the key (`set_key`) of each Action that succeeded, so a Task given
    /// more than once counts once. Bounded by the Tasks given.
    given_succeeded: Option<HashSet<Vec<String>>>,
}

/// A [`TaskOutcomes`]' per-Task record, within the `TaskFailed` limit.
#[derive(Debug)]
enum OutcomeRecord {
    /// Tasks run from the parameter space (or the one Task of a Step
    /// without one), whose per-Task indices the iterator gives
    /// (`StepParameterSpaceIterator::last_tasks`): whether each succeeded,
    /// one byte a Task. `next` is the next index for an Action the
    /// iterator does not locate (a Step without a `parameterSpace`).
    Positions { succeeded: Vec<bool>, next: usize },
    /// Tasks given with `--tasks` or `--task-param`, which name their
    /// Tasks by their values: the Tasks each successful Action ran, by the
    /// values of their other parameters (interned in `others`) and their
    /// `CHUNK[INT]` value. Bounded by the Tasks given. The flags are found
    /// by one walk of the per-Task order when the Step finishes.
    Given {
        others: HashMap<Vec<String>, u32>,
        succeeded: HashSet<(u32, Option<i64>)>,
    },
}

impl TaskOutcomes {
    /// What `step`, whose `onFailure` is `CONTINUE`, records: per Task when
    /// `fits` (its `TaskFailed` fits the limit alone, `job::task_failed_fits`),
    /// otherwise counts. `given` when its Tasks are given with `--tasks` or
    /// `--task-param`.
    fn new(step: &Step, given: bool, fits: bool) -> Result<Self, RunError> {
        let record = match (fits, given) {
            (false, _) => None,
            (true, true) => Some(OutcomeRecord::Given {
                others: HashMap::new(),
                succeeded: HashSet::new(),
            }),
            (true, false) => {
                let tasks = usize::try_from(step.tasks_known().unwrap_or(0))
                    .map_err(|_| internal(format!("Step '{}' has too many Tasks", step.name)))?;
                Some(OutcomeRecord::Positions {
                    succeeded: vec![false; tasks],
                    next: 0,
                })
            }
        };
        Ok(Self {
            record,
            succeeded_tasks: 0,
            given_succeeded: (given && !fits).then(HashSet::new),
        })
    }

    /// Record an Action of `step` with Task parameter values `action`
    /// (`None` without a `parameterSpace`), run from `space` (the
    /// parameter space's iterator, just past the Action, or `None` for
    /// Tasks given or a Step without a `parameterSpace`), that `succeeded`
    /// or not.
    fn record(
        &mut self,
        step: &Step,
        action: Option<&TaskParameterSet>,
        space: Option<&openjd_model::StepParameterSpaceIterator>,
        succeeded: bool,
    ) -> Result<(), RunError> {
        match self.record.as_mut() {
            Some(OutcomeRecord::Positions {
                succeeded: flags,
                next,
            }) => {
                let mut mark = |i: usize| -> Result<(), RunError> {
                    match flags.get_mut(i) {
                        Some(flag) => {
                            if succeeded && !*flag {
                                *flag = true;
                                self.succeeded_tasks += 1;
                            }
                            Ok(())
                        }
                        None => Err(internal(format!(
                            "Step '{}': a Task's index {i} is past its {} Tasks",
                            step.name,
                            flags.len()
                        ))),
                    }
                };
                match space {
                    Some(space) => {
                        for (_, i) in space.last_tasks() {
                            mark(usize::try_from(i).unwrap_or(usize::MAX))?;
                        }
                    }
                    None => {
                        *next += 1;
                        mark(*next - 1)?;
                    }
                }
            }
            Some(OutcomeRecord::Given {
                others,
                succeeded: set,
            }) => {
                let Some(action) = action.filter(|_| succeeded) else {
                    return Ok(());
                };
                let chunk = chunk_parameter(step);
                let next_id = others.len() as u32;
                let id = *others.entry(other_key(action, chunk)).or_insert(next_id);
                let values: Vec<Option<i64>> = match chunk {
                    Some(name) => chunk_range(step, action, name)?.iter().map(Some).collect(),
                    None => vec![None],
                };
                for value in values {
                    if set.insert((id, value)) {
                        self.succeeded_tasks += 1;
                    }
                }
            }
            None => {
                if !succeeded {
                    return Ok(());
                }
                if let (Some(keys), Some(action)) = (self.given_succeeded.as_mut(), action) {
                    if !keys.insert(set_key(action)) {
                        return Ok(());
                    }
                }
                let ran = match space
                    .and_then(openjd_model::StepParameterSpaceIterator::last_task_count)
                {
                    Some(n) => n,
                    None => action_task_count(step, action)?,
                };
                self.succeeded_tasks = self.succeeded_tasks.saturating_add(ran);
            }
        }
        Ok(())
    }

    /// Whether each of `step`'s Tasks failed, in per-Task order, from the
    /// record within the limit; `None` over it.
    fn flags(self, step: &Step) -> Result<Option<Vec<bool>>, RunError> {
        match self.record {
            None => Ok(None),
            Some(OutcomeRecord::Positions { succeeded, .. }) => {
                Ok(Some(succeeded.into_iter().map(|s| !s).collect()))
            }
            Some(OutcomeRecord::Given { others, succeeded }) => {
                let Some(space) = step.parameter_space.as_ref() else {
                    return Ok(Some(vec![succeeded.is_empty()]));
                };
                let chunk = chunk_parameter(step);
                let walk = openjd_model::StepParameterSpaceIterator::new_with_chunk_override(
                    space,
                    Some(1),
                )?;
                let tasks = usize::try_from(step.tasks_known().unwrap_or(0)).unwrap_or(usize::MAX);
                Ok(Some(
                    walk.take(tasks)
                        .map(|set| {
                            let value =
                                chunk.and_then(|c| set.get(c)).and_then(|v| match &v.value {
                                    ExprValue::RangeExpr(r) => r.iter().next(),
                                    _ => None,
                                });
                            !others
                                .get(&other_key(&set, chunk))
                                .is_some_and(|id| succeeded.contains(&(*id, value)))
                        })
                        .collect(),
                ))
            }
        }
    }
}

/// The `CHUNK[INT]` value `chunk` of an Action of `step` with Task
/// parameter values `action`: always a range expression.
fn chunk_range<'a>(
    step: &Step,
    action: &'a TaskParameterSet,
    chunk: &str,
) -> Result<&'a openjd_expr::RangeExpr, RunError> {
    match action.get(chunk).map(|v| &v.value) {
        Some(ExprValue::RangeExpr(r)) => Ok(r),
        other => Err(internal(format!(
            "Step '{}': the CHUNK[INT] parameter '{chunk}' of an Action is {other:?}, not a range expression",
            step.name
        ))),
    }
}

/// What the simulator knows of one Step or body Step instance.
#[derive(Debug)]
pub(super) struct StepRecord {
    pub(super) state: SimStepState,
    /// The outputs of each Task that succeeded, by per-Task index, for a
    /// Step that declares output variables. Kept sparse, so a run that
    /// stops early in a large space holds only what ran.
    pub(super) task_outputs: BTreeMap<usize, TaskOutputs>,
    /// Places each Action's Tasks' outputs; `None` while the Step has not
    /// started, or when it declares no output variables.
    placement: Option<Placement>,
    /// For a Step whose `onFailure` is `CONTINUE`, what it records of its
    /// Actions while it runs; dropped when it finishes.
    outcomes: Option<Box<TaskOutcomes>>,
    /// Whether every one of its Tasks ran and succeeded, or, for a Step
    /// whose `onFailure` is `CONTINUE`, whether every one of its Tasks ran
    /// (each succeeded or failed finally).
    all_tasks_ran: bool,
    /// For a Step whose `onFailure` is `CONTINUE` that succeeded with all
    /// of its Tasks, its `Steps.<S>.TaskFailed`, for the result.
    pub(super) task_failed: Option<TaskFailedRecord>,
    /// The outputs of Tasks given with `--tasks` or `--task-param` that do
    /// not cover the Step, in the order they ran (not placed).
    pub(super) unplaced: Vec<TaskOutputs>,
    /// Why the Step failed or is blocked.
    pub(super) reason: Option<String>,
    /// Whether `--step-inputs` gave its outputs.
    supplied: bool,
    /// For a body Step instance of an ended iteration, what its record
    /// keeps once the instance's own data is dropped (see
    /// [`Simulator::compact_last_iteration`]).
    ended: Option<EndedInstance>,
}

/// The `Steps.<S>.TaskFailed` a run reports for a Step whose `onFailure` is
/// `CONTINUE`.
#[derive(Debug)]
pub(super) enum TaskFailedRecord {
    /// Whether each Task failed, in per-Task order.
    Flags(Vec<bool>),
    /// Not kept: the flags of a Step whose `TaskFailed` is over the
    /// expression memory limit (`job::task_failed_fits` is `false`), or
    /// flags past the history budget, which the result's flags of every
    /// Step and body Step instance share with its loop history.
    Omitted,
}

/// What an ended iteration's body Step instance keeps.
#[derive(Debug)]
struct EndedInstance {
    /// Its Task count, once its parameter space is dropped.
    tasks: Option<u64>,
    /// Whether it had started (it had a placement for its outputs).
    started: bool,
    /// Whether its outputs were dropped, past the history budget.
    outputs_omitted: bool,
}

impl StepRecord {
    fn new(step: &Step) -> Self {
        Self {
            state: SimStepState::of_step(step),
            task_outputs: BTreeMap::new(),
            placement: None,
            outcomes: None,
            all_tasks_ran: false,
            task_failed: None,
            unplaced: Vec::new(),
            reason: None,
            supplied: false,
            ended: None,
        }
    }

    /// The Task count of `step`, whose record this is: kept here once an
    /// ended iteration dropped the instance's parameter space.
    fn tasks(&self, step: &Step) -> Option<u64> {
        match &self.ended {
            Some(ended) => ended.tasks,
            None => step.tasks_known(),
        }
    }

    /// Whether the Step succeeded with every one of its Tasks (for a Step
    /// whose `onFailure` is `CONTINUE`, each having succeeded or failed).
    fn complete(&self) -> bool {
        self.state == SimStepState::Succeeded && self.all_tasks_ran
    }

    /// Whether a dependent's `dependsOn` on it is satisfied with its outputs
    /// complete: it succeeded with all of its Tasks, or it is skipped.
    fn done(&self) -> bool {
        self.complete() || (self.state == SimStepState::Skipped && self.reason.is_none())
    }
}

/// One iteration a loop started (RFC 0013 §Iterations).
#[derive(Debug)]
pub(super) struct IterationRecord {
    /// Its body Step instances, in body order, each as advanced so far.
    pub(super) iteration: LoopIteration,
    /// `Loop.<V>` for the iteration.
    pub(super) values: IndexMap<String, ExprValue>,
    /// One record per instance, in body order.
    pub(super) records: Vec<StepRecord>,
    /// Each loop output's value for this iteration, once its boundary
    /// evaluated them: the `LAST` value, or the element `APPEND` added.
    pub(super) outputs: Option<IndexMap<String, ExprValue>>,
    /// The instance whose group failed as the iteration started, with why;
    /// `iteration.steps` is then empty, since `start_iteration` returned no
    /// instances.
    pub(super) failed_instance: Option<(String, String)>,
    /// Whether the iteration, having ended, was compacted.
    compacted: bool,
    /// How many body Step instances the iteration had, when their entries
    /// were dropped past the history budget (0 otherwise).
    pub(super) instances_omitted: usize,
    /// Whether `values` and `outputs` were dropped once the iteration ended,
    /// because the loop's earlier iterations' values already took the
    /// history budget (see [`Simulator::compact_last_iteration`]).
    pub(super) values_omitted: bool,
}

/// What the simulator knows of one loop.
#[derive(Debug)]
pub(super) struct LoopRecord {
    pub(super) state: SimStepState,
    /// Why the loop failed or is blocked.
    pub(super) reason: Option<String>,
    /// The progress of a running loop.
    progress: Option<LoopProgress>,
    /// The iterations it started, in order.
    pub(super) iterations: Vec<IterationRecord>,
    /// The loop's result once it succeeded.
    pub(super) result: Option<LoopSuccess>,
    /// Whether `--step-inputs` gave its outputs.
    supplied: bool,
    /// The results of the strands that have ended, while the loop runs.
    strand_results: Option<LoopStrandResults>,
    /// The strands with iterations still to start, in parameter-space
    /// iteration order, after the one running.
    pending_strands: VecDeque<usize>,
    /// Why the first strand blocked by an incomplete body Step instance
    /// (`--maximum-tasks`) is blocked: the run goes on to the later strands,
    /// then reports the loop blocked for this reason.
    blocked_strand: Option<String>,
    /// Whether its `TaskParam` lists were built into the run's inputs, once
    /// its strands were known and something that reads them needed them.
    task_params_built: bool,
    /// The iterations its ended strands ran, for a loop with a
    /// `parameterSpace`.
    strand_iterations: u32,
    /// How many of its ended iterations kept nothing for the result, past
    /// the history budget, and so were not kept at all: in a loop with a
    /// `parameterSpace`, whose iterations over every strand are not bounded
    /// by `maxIterations`, an iteration record past the budget is dropped,
    /// so the run's memory does not grow with them.
    pub(super) iterations_omitted: u64,
}

/// A loop that succeeded.
#[derive(Debug)]
pub(super) struct LoopSuccess {
    /// The iterations it ran, over every strand.
    pub(super) iterations: u32,
    /// Its committed outputs: lists over the strands for a loop with a
    /// `parameterSpace`.
    pub(super) outputs: IndexMap<String, ExprValue>,
}

/// What starting a Step comes to (see [`Simulator::begin_step`]).
pub(super) enum Begin {
    /// Run its Tasks: the bound Step, with its `Steps.*` inputs attached.
    Run(Box<Step>),
    /// It is skipped, failed, or blocked, so nothing runs.
    NotRun,
    /// The run must stop: Tasks were given with `--tasks` or `--task-param`
    /// for a Step skipped at run time, or a body Step instance's loop failed
    /// as it started.
    Failed,
}

impl From<IterationEnd> for Begin {
    /// An instance that cannot start because the loop ended: a failed loop
    /// stops the run, a blocked one does not.
    fn from(end: IterationEnd) -> Self {
        match end {
            IterationEnd::Failed => Begin::Failed,
            _ => Begin::NotRun,
        }
    }
}

/// What starting a loop comes to (see [`Simulator::begin_loop`]).
pub(super) enum LoopBegin {
    /// Run its iterations.
    Run,
    /// It is skipped, failed, blocked, or ended without iterations, so
    /// nothing runs.
    NotRun,
    /// It failed as it started (a zero-iteration loop's `minLength`), which
    /// stops the run.
    Failed,
}

/// What the end of an iteration comes to (see [`Simulator::end_iteration`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IterationEnd {
    /// The boundary continues the loop with the next iteration.
    Continue,
    /// The loop succeeded.
    Succeeded,
    /// The boundary failed the loop, which stops the run.
    Failed,
    /// A body Step instance did not complete, so the boundary is not
    /// evaluated and the loop is blocked.
    Blocked,
}

/// The simulator's state for one run.
pub(super) struct Simulator {
    jt: JobTemplate,
    params: JobParameterValues,
    vctx: ValidationContext,
    /// The Job, with each Step's and loop's binding as advanced so far and
    /// each job output's value once evaluated.
    pub(super) job: Job,
    /// One per top-level Step, as `job.steps`.
    pub(super) records: Vec<StepRecord>,
    /// One per loop, as `job.loops`.
    pub(super) loop_records: Vec<LoopRecord>,
    /// The loop whose last iteration is in progress.
    running: Option<usize>,
    /// The `Steps.*` values the instances of the iteration in progress and
    /// its boundary read: `inputs` as the iteration started, and each
    /// instance of the iteration as it is skipped, its Tasks become known,
    /// or it succeeds with all of its Tasks.
    iteration_inputs: StepInputs,
    /// The bytes, as EXPR counts them, of the loop values and Task outputs
    /// that every loop's ended iterations keep for the result (see
    /// [`compact_last_iteration`](Self::compact_last_iteration)).
    history_bytes: usize,
    /// Whether something did not fit that budget, so nothing later is kept.
    history_full: bool,
    /// The Task count of every compacted iteration's body Step instances,
    /// so the Task-count limit need not walk them (see
    /// [`committed_task_count`](Self::committed_task_count)).
    ended_tasks: u64,
    /// The body Steps whose `Steps.*` symbols another instance of the
    /// iteration in progress or its boundary reads: only these get their
    /// `TaskParam` lists and outputs built into `iteration_inputs`, so a
    /// large parameter space nothing reads is not enumerated.
    iteration_read: BTreeSet<String>,
    /// Every concrete `Steps.*` value so far, of the Steps and loops
    /// something reads, except the `TaskParam` lists of the Steps and loops
    /// in `task_params_pending`.
    inputs: StepInputs,
    /// Read Steps whose Tasks are known, and read loops whose strands are
    /// known, but whose `TaskParam` lists have not been built into `inputs`
    /// yet: they are built only when something that reads the Step's or
    /// loop's `TaskParam` or `TaskRawParam` is advanced, attached, or
    /// evaluated, so a large parameter space is not enumerated for nothing,
    /// and a consumer of a loop's outputs alone never holds a list over its
    /// strands.
    task_params_pending: BTreeSet<String>,
    read: BTreeSet<String>,
    /// Bumped on every change of a Step's or loop's state that can make
    /// `Steps.*` symbols concrete.
    generation: u64,
    /// The generation of each Step's and loop's last such change, by name.
    changed: HashMap<String, u64>,
    /// The generation at which each pending Step or loop was last advanced,
    /// by name: it is advanced again only once one of its producers has
    /// changed since, as nothing else can make more of its groups evaluable.
    advanced: HashMap<String, u64>,
    /// The entries this run runs.
    in_run: HashSet<Node>,
    /// Every entry, in dependency order.
    order: Vec<Node>,
    /// Every entry, in template order.
    template_order: Vec<Node>,
    /// Job outputs whose evaluation failed, so they are not retried.
    failed_outputs: BTreeSet<usize>,
    /// Whether the Job Template lists `CONTROL_FLOW`.
    control_flow: bool,
    /// Each top-level entry, by name.
    index_of: HashMap<String, Node>,
    /// The `--step-inputs` values given, for the examples in the errors
    /// that name what they lack.
    given_inputs: serde_json::Map<String, serde_json::Value>,
}

/// What the history budget is charged for a strand that ends:
/// `job::strand_charge(1, 0, 0)`, the one charge for a strand.
fn strand_history_charge() -> usize {
    usize::try_from(openjd_model::job::strand_charge(1, 0, 0)).unwrap_or(usize::MAX)
}

/// Print one line of the run's log.
fn say(line: &str) {
    println!("{}\t{line}", crate::format_log_timestamp());
}

fn internal(message: impl std::fmt::Display) -> RunError {
    format!("internal error in the openjd run scheduler simulator: {message}").into()
}

fn tasks_noun(n: u64) -> &'static str {
    if n == 1 {
        "task"
    } else {
        "tasks"
    }
}

fn iterations_noun(n: u32) -> &'static str {
    if n == 1 {
        "iteration"
    } else {
        "iterations"
    }
}

fn enablement_known(step: &Step) -> bool {
    match step.binding_report() {
        Some(report) => report.enablement == GroupReport::Known,
        None => step.binding.is_bound(),
    }
}

fn host_known(step: &Step) -> bool {
    match step.binding_report() {
        Some(report) => report.host_requirements == GroupReport::Known,
        None => step.binding.is_bound(),
    }
}

/// The producers of the `TaskParam` and `TaskRawParam` symbols among
/// `symbols` (`Steps.<Step>.<Member>.<Name>`).
fn task_param_producers(symbols: &[String]) -> BTreeSet<String> {
    symbols
        .iter()
        .filter(|s| s.contains(".TaskParam.") || s.contains(".TaskRawParam."))
        .filter_map(|s| crate::common::step_of_symbol(s).map(str::to_string))
        .collect()
}

/// Whether the Step has host requirements, once they are known.
fn has_host_requirements(step: &Step) -> bool {
    match &step.binding {
        StepBinding::Bound => step.host_requirements.is_some(),
        StepBinding::PendingInputs(pending) => matches!(
            &pending.host_requirements,
            openjd_model::job::GroupState::Known(Some(_))
        ),
        _ => false,
    }
}

/// What a Step's advance made known (see [`report_step_advance`]).
struct StepAdvance {
    /// It is skipped.
    skipped: bool,
    /// Its Tasks became known.
    tasks_known: bool,
}

/// Print each fact `after` gains over `before`, for the Step named `name`
/// in the log (`<Loop>[<N>].<Step>` for a body Step instance).
fn report_step_advance(name: &str, before: &Step, after: &Step) -> StepAdvance {
    if matches!(after.binding, StepBinding::Skipped) {
        say(&format!("Step '{name}' skipped (enableIf is false)"));
        return StepAdvance {
            skipped: true,
            tasks_known: false,
        };
    }
    if !enablement_known(before) && enablement_known(after) {
        say(&format!("Step '{name}': enabled (enableIf is true)"));
    }
    let mut tasks_known = false;
    if let (None, Some(n)) = (before.tasks_known(), after.tasks_known()) {
        say(&format!(
            "Step '{name}': Tasks known ({n} {})",
            tasks_noun(n)
        ));
        tasks_known = true;
    }
    if !host_known(before) && host_known(after) && has_host_requirements(after) {
        say(&format!("Step '{name}': host requirements known"));
    }
    if after.binding.is_bound() {
        say(&format!("Step '{name}' is ready"));
    }
    StepAdvance {
        skipped: false,
        tasks_known,
    }
}

/// Print the facts loop `name` gained from `before` to `after`, a pending
/// or bound loop: its enablement, its `maxIterations`, and its strands.
/// Returns whether its strands became known, which makes its `TaskParam`
/// symbols concrete.
fn report_loop_advance(name: &str, before: &Loop, after: &Loop) -> bool {
    if !loop_enablement_known(before) && loop_enablement_known(after) {
        say(&format!("Loop '{name}': enabled (enableIf is true)"));
    }
    if let (None, Some(n)) = (max_iterations(before), max_iterations(after)) {
        say(&format!("Loop '{name}': maxIterations {n}"));
    }
    let strands_known = |l: &Loop| matches!(l.strands_known(), Some(Some(_)));
    let became_known = strands_known(after) && !strands_known(before);
    if became_known {
        let n = crate::common::strand_count(after).unwrap_or(0);
        say(&format!(
            "Loop '{name}': strands known ({n} strand{})",
            if n == 1 { "" } else { "s" }
        ));
    }
    became_known
}

/// A loop's `maxIterations`, once it is known.
fn max_iterations(job_loop: &Loop) -> Option<u32> {
    match &job_loop.binding {
        LoopBinding::Bound(bound) => Some(bound.max_iterations()),
        LoopBinding::PendingInputs(pending) => match pending.bound {
            GroupState::Known(n) => Some(n),
            GroupState::Waiting { .. } => None,
        },
        LoopBinding::Skipped => None,
    }
}

fn loop_enablement_known(job_loop: &Loop) -> bool {
    match &job_loop.binding {
        LoopBinding::PendingInputs(pending) => pending.enablement.is_known(),
        LoopBinding::Bound(_) => true,
        LoopBinding::Skipped => false,
    }
}

/// `V = <value>, ...` for each value, or `None` when there are none.
fn value_list(
    values: &IndexMap<String, ExprValue>,
    units: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    (!values.is_empty()).then(|| {
        values
            .iter()
            .map(|(name, value)| {
                format!(
                    "{name} = {}",
                    crate::common::with_unit(value, units(name).as_deref())
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// The body Steps' indices in dependency order, ties broken by body order.
/// Validation rejects a cycle; body order is the fallback.
fn body_order(l: &StepLoop) -> Vec<usize> {
    let body = l.body();
    let index_of = |name: &str| body.iter().position(|s| s.name == name);
    let mut in_degree = vec![0usize; body.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); body.len()];
    for (j, st) in body.iter().enumerate() {
        for dep in st.dependencies.iter().flatten() {
            if let Some(d) = dep.step().and_then(index_of) {
                dependents[d].push(j);
                in_degree[j] += 1;
            }
        }
    }
    let mut ready: BTreeSet<usize> = (0..body.len()).filter(|&j| in_degree[j] == 0).collect();
    let mut order = Vec::with_capacity(body.len());
    while let Some(j) = ready.pop_first() {
        order.push(j);
        for &k in &dependents[j] {
            in_degree[k] -= 1;
            if in_degree[k] == 0 {
                ready.insert(k);
            }
        }
    }
    if order.len() == body.len() {
        order
    } else {
        (0..body.len()).collect()
    }
}

/// Each loop output's value for one iteration, from the outputs so far
/// after its boundary: the `LAST` value, or the last element of an `APPEND`
/// list.
fn iteration_outputs(
    job_loop: &Loop,
    so_far: &IndexMap<String, ExprValue>,
) -> IndexMap<String, ExprValue> {
    job_loop
        .output_variables
        .iter()
        .filter_map(|o| {
            let value = so_far.get(&o.name)?;
            let value = match o.collect {
                OutputCollectMode::Append => value
                    .list_elements()
                    .and_then(|l| l.last().cloned())
                    .unwrap_or(ExprValue::Null),
                _ => value.clone(),
            };
            Some((o.name.clone(), value))
        })
        .collect()
}

/// What ended a loop, for its log line.
fn ended_by(end: LoopEnd) -> &'static str {
    match end {
        LoopEnd::Until => "until is true",
        LoopEnd::While => "while is false",
        LoopEnd::ZeroIterations => "the first while is false",
    }
}

/// The name of `step`'s `CHUNK[INT]` Task parameter, if it has one.
fn chunk_parameter(step: &Step) -> Option<&str> {
    step.parameter_space.as_ref().and_then(|space| {
        space
            .task_parameter_definitions
            .iter()
            .find(|(_, p)| matches!(p, openjd_model::job::TaskParameter::ChunkInt { .. }))
            .map(|(name, _)| name.as_str())
    })
}

/// How many Tasks an Action of `step` with Task parameter values `action`
/// ran: the values of its `CHUNK[INT]` parameter, whose value is always a
/// range expression, or one.
fn action_task_count(step: &Step, action: Option<&TaskParameterSet>) -> Result<u64, RunError> {
    let Some(name) = chunk_parameter(step) else {
        return Ok(1);
    };
    match action.and_then(|a| a.get(name)).map(|v| &v.value) {
        Some(ExprValue::RangeExpr(r)) => Ok(r.len()),
        other => Err(internal(format!(
            "Step '{}': the CHUNK[INT] parameter '{name}' of an Action is {other:?}, not a range expression",
            step.name
        ))),
    }
}

/// `set_key` of `set` without its `CHUNK[INT]` parameter `chunk`.
fn other_key(set: &TaskParameterSet, chunk: Option<&str>) -> Vec<String> {
    let mut rest = set.clone();
    if let Some(name) = chunk {
        rest.shift_remove(name);
    }
    set_key(&rest)
}

/// Charge `bytes` to the history budget `budget`, of which `used` is used:
/// `true` when they fit. Once something does not fit, `full` is set and
/// nothing later fits, so the result keeps a prefix in run order. The one
/// rule for everything the result keeps: loop history
/// (`compact_last_iteration`) and `TaskFailed` flags (`charge_history`).
fn charge(used: &mut usize, full: &mut bool, budget: usize, bytes: usize) -> bool {
    if !*full && used.saturating_add(bytes) <= budget {
        *used += bytes;
        true
    } else {
        *full = true;
        false
    }
}

/// A Task parameter set's key: every parameter's name and value, sorted by
/// name, compared as `validate_containment` compares them. A FLOAT is
/// compared by number, not spelling (`Float64` holds `-0.0` as `0.0`), and
/// a `CHUNK[INT]` value by its values (the runs of its canonical form).
pub(super) fn set_key(values: &TaskParameterSet) -> Vec<String> {
    let mut key: Vec<String> = values
        .iter()
        .map(|(name, v)| match &v.value {
            ExprValue::Float(f) => format!("{name}={:#x}", f.value().to_bits()),
            ExprValue::RangeExpr(r) => {
                let runs: Vec<String> = r
                    .ranges()
                    .iter()
                    .map(|run| format!("{}:{}:{}", run.start(), run.end(), run.step()))
                    .collect();
                format!("{name}=[{}]", runs.join(","))
            }
            other => format!("{name}={}", other.to_display_string()),
        })
        .collect();
    key.sort_unstable();
    key
}

/// Print each Task's `outputs` of an Action of `step` with its unit.
fn print_outputs(step: &Step, outputs: &ActionOutputs) {
    for (value, task_outputs) in outputs {
        for (name, output) in task_outputs {
            let unit = step
                .output_variables
                .iter()
                .flatten()
                .find(|v| &v.name == name)
                .and_then(|v| v.unit.as_deref());
            let label = match value {
                Some(v) => format!("{name}[{v}]"),
                None => name.clone(),
            };
            say(&format!(
                "Output {label} = {}",
                crate::common::with_unit(output, unit)
            ));
        }
    }
}

/// Place each Task's `outputs` of an Action of `step`, whose Task parameter
/// values were `action`, in `record`, and print each with its unit.
fn record_outputs(
    step: &Step,
    record: &mut StepRecord,
    action: Option<&TaskParameterSet>,
    outputs: ActionOutputs,
) {
    print_outputs(step, &outputs);
    for (value, task_outputs) in outputs {
        let slot = match (record.placement.as_mut(), action) {
            (Some(Placement::Sequential(next)), _) => {
                *next += 1;
                Some(*next - 1)
            }
            (Some(Placement::Indexed(index)), Some(action)) => index.take(action, value),
            (Some(Placement::Explicit(ran)), Some(action)) => {
                ran.push((action.clone(), value, task_outputs));
                continue;
            }
            _ => None,
        };
        if let Some(slot) = slot {
            record.task_outputs.insert(slot, task_outputs);
        }
    }
}

/// What a Step that succeeded with all of its Tasks gives its consumers.
enum Finished {
    /// Each Task's outputs, in per-Task order (empty for a Step that
    /// declares no output variables). For a Step whose `onFailure` is
    /// `CONTINUE`, every Task succeeded.
    Succeeded(Vec<TaskOutputs>),
    /// A Step whose `onFailure` is `CONTINUE`, one or more of whose Tasks
    /// failed.
    SucceededWithFailedTasks {
        /// Whether each Task failed, in per-Task order; `None` when its
        /// `TaskFailed` is over the expression memory limit
        /// (`job::task_failed_fits`), so they are not built.
        flags: Option<Vec<bool>>,
        /// How many of its Tasks failed.
        failed: u64,
        /// The Step's Task count.
        tasks: u64,
    },
}

/// Record that `step` finished in `record`: failed, or succeeded (see
/// [`Simulator::finish_step`]). Returns what it gives its consumers when it
/// succeeded with all of its Tasks. `fits` is whether the `TaskFailed`
/// flags of a Step whose `onFailure` is `CONTINUE` are built for them
/// (`StepInputs::task_failed_fits_within`), which implies the Step recorded
/// its Tasks' outcomes per Task (`job::task_failed_fits`). What the Step
/// recorded of its Actions is dropped here, whatever the outcome.
fn finish_record(
    step: &Step,
    record: &mut StepRecord,
    failed: bool,
    ran_all: bool,
    fits: bool,
) -> Result<Option<Finished>, RunError> {
    let outcomes = record.outcomes.take();
    let task_count = step.tasks_known().unwrap_or(0) as usize;
    let declares_outputs = step.output_variables.is_some();
    let continues = step.on_failure == StepFailurePolicy::Continue;
    if failed {
        record.state = SimStepState::Failed;
        record
            .reason
            .get_or_insert_with(|| "a Task failed".to_string());
        // Keep the outputs of the given Tasks that succeeded, in run order:
        // a failed Step cannot have run all of its Tasks.
        if let Some(Placement::Explicit(ran)) = &mut record.placement {
            record.unplaced = std::mem::take(ran)
                .into_iter()
                .map(|(_, _, outputs)| outputs)
                .collect();
        }
        return Ok(None);
    }
    record.state = SimStepState::Succeeded;
    // Under onFailure: CONTINUE, every Task that no successful Action ran
    // failed (RFC 0011 §Continuing after Task failures item 3), including
    // any that never ran because an Environment failed to enter.
    let tasks = step.tasks_known().unwrap_or(0);
    let failed_tasks = match &outcomes {
        Some(o) if continues => tasks.saturating_sub(o.succeeded_tasks),
        _ => 0,
    };
    // Tasks given explicitly are placed only when they are known to be every
    // Task of the Step (`ran_all`), so the walk is bounded by the Tasks that
    // ran. Only Tasks given with `--tasks` or `--task-param` are placed so,
    // and they are known to be every Task only when the space has no
    // repeated value (`given_tasks_complete`), so each Task has one place,
    // and the latest run is placed first: a Task given more than once has
    // its last run's outputs, as a successful re-run's replace the earlier
    // ones (RFC 0012 §Retries and re-runs, rule 1). Under onFailure:
    // CONTINUE, a Step one of whose Tasks failed gives no outputs, so its
    // Tasks are placed only when none failed: their outputs, which the run
    // holds, then bound the walk.
    if let Some(Placement::Explicit(ran)) = &mut record.placement {
        let ran = std::mem::take(ran);
        if ran_all && failed_tasks == 0 {
            if let Some(space) = step.parameter_space.as_ref() {
                let mut index = ChunkTaskIndex::new(space)?;
                for (action, value, outputs) in ran.into_iter().rev() {
                    if let Some(slot) = index.take(&action, value) {
                        record.task_outputs.insert(slot, outputs);
                    }
                }
            }
        } else {
            record.unplaced = ran.into_iter().map(|(_, _, outputs)| outputs).collect();
        }
    }
    // With output variables, count the Tasks whose outputs arrived. With
    // onFailure: CONTINUE, every Task that ran counts, and each that did not
    // succeed failed.
    record.all_tasks_ran = if continues {
        ran_all
    } else if declares_outputs {
        record.task_outputs.len() == task_count
    } else {
        ran_all
    };
    if !record.complete() {
        return Ok(None);
    }
    if failed_tasks > 0 {
        let flags = match outcomes {
            Some(outcomes) => outcomes.flags(step)?,
            None => None,
        };
        if fits && flags.is_none() {
            return Err(internal(format!(
                "Step '{}': its TaskFailed fits, but its Tasks' outcomes were not recorded",
                step.name
            )));
        }
        let flags = flags.filter(|_| fits);
        return Ok(Some(Finished::SucceededWithFailedTasks {
            flags,
            failed: failed_tasks,
            tasks,
        }));
    }
    // A Step with no output variables gives its consumers only its
    // TaskParam lists (see finish_step), and, if its onFailure is CONTINUE,
    // a TaskFailed of all false; no per-Task outputs are built for it.
    Ok(Some(Finished::Succeeded(if declares_outputs {
        record.task_outputs.values().cloned().collect()
    } else {
        Vec::new()
    })))
}

/// The `steps` entry of `--output json|yaml` for one Step or body Step
/// instance, named `name`.
fn step_json(
    name: &str,
    step: &Step,
    record: &StepRecord,
) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    m.insert("name".into(), name.into());
    m.insert("state".into(), record.state.as_str().into());
    m.insert(
        "task_count".into(),
        record
            .tasks(step)
            .map_or(serde_json::Value::Null, Into::into),
    );
    if record.state == SimStepState::Succeeded && !record.complete() {
        m.insert("incomplete".into(), true.into());
    }
    if let Some(reason) = &record.reason {
        m.insert("reason".into(), reason.clone().into());
    }
    if record.supplied {
        m.insert("inputs_supplied".into(), true.into());
    }
    // Its Steps.<S>.TaskFailed (onFailure: CONTINUE), once it succeeded
    // with all of its Tasks.
    match &record.task_failed {
        Some(TaskFailedRecord::Flags(task_failed)) => {
            let value: serde_json::Value = match (&step.parameter_space, task_failed.as_slice()) {
                (None, [flag]) => (*flag).into(),
                _ => task_failed.clone().into(),
            };
            m.insert("task_failed".into(), value);
        }
        Some(TaskFailedRecord::Omitted) => {
            m.insert("task_failed_omitted".into(), true.into());
        }
        None => {}
    }
    let started = record.placement.is_some() || record.ended.as_ref().is_some_and(|e| e.started);
    if record.ended.as_ref().is_some_and(|e| e.outputs_omitted) {
        m.insert("outputs_omitted".into(), true.into());
    } else if step.output_variables.is_some() && started {
        // One entry per Task up to the last whose outputs arrived (`null`
        // for a Task without them), so a run that stopped early lists only
        // what ran; a complete Step has one per Task.
        // A Step whose Tasks all succeeded has one per Task; otherwise up to
        // the last that succeeded, so a Step whose failed Tasks never ran
        // (onFailure: CONTINUE) lists only what ran.
        let all_succeeded = record.complete()
            && record
                .tasks(step)
                .is_some_and(|n| n == record.task_outputs.len() as u64);
        let len = if all_succeeded {
            record.task_outputs.len()
        } else {
            record
                .task_outputs
                .keys()
                .next_back()
                .map_or(0, |last| last + 1)
        };
        let to_json = |t: &TaskOutputs| {
            serde_json::Value::Object(
                t.iter()
                    .map(|(k, v)| (k.clone(), crate::common::expr_value_to_json(v)))
                    .collect(),
            )
        };
        let outputs: Vec<serde_json::Value> = if record.unplaced.is_empty() {
            (0..len)
                .map(|i| {
                    record
                        .task_outputs
                        .get(&i)
                        .map_or(serde_json::Value::Null, to_json)
                })
                .collect()
        } else {
            // Tasks given with --tasks or --task-param that are not known to
            // be every Task of the Step: in the order they ran.
            m.insert("outputs_in_run_order".into(), true.into());
            record.unplaced.iter().map(to_json).collect()
        };
        m.insert("outputs".into(), outputs.into());
    }
    m
}

/// Reduce `step`, a body Step instance of an ended iteration, to what the
/// run still reads of it: its name, whether it declares outputs (an empty
/// list), and whether it was skipped. Everything else, which can hold
/// values as large as an expression may build (Environment parameter
/// values, a parameter space, a resolved symbol table), the template's
/// script and embedded files, or its Environment statuses and discarded
/// host requirements, is dropped. What is left, the `Step` and its
/// record, counts toward the history budget ([`instance_bytes`]). With its
/// statuses gone, the model's accessors would say the reduced Step enters
/// every Job Environment; nothing asks that of an ended instance.
fn reduce_to_name(step: &mut Step) {
    let declares_outputs = step.output_variables.is_some();
    let skipped = matches!(step.binding, StepBinding::Skipped);
    step.description = None;
    step.script.let_bindings = None;
    step.script.embedded_files = None;
    step.script.actions.on_run.args = None;
    step.script.actions.on_run.timeout = None;
    step.script.actions.on_run.cancelation = None;
    if let Ok(empty) = openjd_expr::FormatString::new("") {
        step.script.actions.on_run.command = empty;
    }
    step.step_environments = None;
    step.parameter_space = None;
    step.host_requirements = None;
    step.dependencies = None;
    step.resolved_symtab =
        openjd_expr::SerializedSymbolTable::from_value(serde_json::Value::Array(Vec::new()));
    step.environment_parameters = None;
    step.environment_statuses = None;
    step.discarded_host_requirements = Vec::new();
    step.output_variables = declares_outputs.then(Vec::new);
    step.binding = if skipped {
        StepBinding::Skipped
    } else {
        StepBinding::Bound
    };
    step.path_inputs = Vec::new();
}

/// The memory one ended body Step instance named `name` takes to keep for
/// the result and to print it: its reduced `Step`, its record, and its
/// result entry, without its Task outputs.
fn instance_bytes(name: &str) -> usize {
    std::mem::size_of::<Step>()
        + std::mem::size_of::<StepRecord>()
        + 2 * name.len()
        + 8 * std::mem::size_of::<serde_json::Value>()
}

/// The memory `values` take to keep for the result and to print it, with
/// their names: each value's memory as EXPR counts it, the spellings its
/// `float` list elements keep (which EXPR's count leaves out), and a JSON
/// value's size for every scalar in it, so the bound also covers the
/// `--output json|yaml` tree built from them (a `bool` list is 1 byte per
/// element in EXPR's count, but 32 in the tree).
fn values_bytes(values: &IndexMap<String, ExprValue>) -> usize {
    fn scalars(v: &ExprValue) -> usize {
        match v {
            ExprValue::ListList(items, _, _) => {
                items.iter().map(scalars).fold(1, usize::saturating_add)
            }
            // A list's elements and the list itself, or one scalar.
            v => v.list_len().map_or(1, |n| n.saturating_add(1)),
        }
    }
    // The spellings a `float` list's elements keep, which EXPR's count
    // leaves out.
    fn spellings(v: &ExprValue) -> usize {
        match v {
            ExprValue::ListFloat(items) => items
                .iter()
                .map(|f| {
                    ExprValue::Float(f.clone()).memory_size() - std::mem::size_of::<ExprValue>()
                })
                .fold(0, usize::saturating_add),
            ExprValue::ListList(items, _, _) => {
                items.iter().map(spellings).fold(0, usize::saturating_add)
            }
            _ => 0,
        }
    }
    values
        .iter()
        .map(|(k, v)| {
            k.len()
                .saturating_add(v.memory_size())
                .saturating_add(spellings(v))
                .saturating_add(scalars(v).saturating_mul(std::mem::size_of::<serde_json::Value>()))
        })
        .fold(0, usize::saturating_add)
}

fn values_json(values: &IndexMap<String, ExprValue>) -> serde_json::Value {
    serde_json::Value::Object(
        values
            .iter()
            .map(|(k, v)| (k.clone(), crate::common::expr_value_to_json(v)))
            .collect(),
    )
}

impl Simulator {
    /// The simulator for `job`, created from `jt` with `params` and `vctx`,
    /// for a run of the entries `to_run`.
    pub(super) fn new(
        jt: JobTemplate,
        params: JobParameterValues,
        vctx: ValidationContext,
        job: Job,
        to_run: &[Node],
    ) -> Result<Self, RunError> {
        let graph = openjd_model::StepDependencyGraph::new(&job)?;
        let node = |i: usize| {
            let n = graph.node(i).expect("a node of the graph");
            match n.kind {
                StepNodeKind::Step => Node::Step(n.step_index),
                StepNodeKind::Loop => Node::Loop(n.step_index),
            }
        };
        let order: Vec<Node> = graph.topo_sorted()?.into_iter().map(node).collect();
        let template_order: Vec<Node> = (0..graph.node_count()).map(node).collect();
        let records = job.steps.iter().map(StepRecord::new).collect();
        let loop_records = job
            .loops
            .iter()
            .map(|l| LoopRecord {
                state: match l.binding {
                    LoopBinding::Bound(_) => SimStepState::Bound,
                    LoopBinding::PendingInputs(_) => SimStepState::Pending,
                    LoopBinding::Skipped => SimStepState::Skipped,
                },
                reason: None,
                progress: None,
                iterations: Vec::new(),
                result: None,
                supplied: false,
                strand_results: None,
                pending_strands: VecDeque::new(),
                blocked_strand: None,
                task_params_built: false,
                strand_iterations: 0,
                iterations_omitted: 0,
            })
            .collect::<Vec<_>>();
        let read = crate::common::read_producers(&job);
        let mut inputs = StepInputs::new();
        let mut task_params_pending = BTreeSet::new();
        for step in job.steps.iter().filter(|s| read.contains(&s.name)) {
            if matches!(step.binding, StepBinding::Skipped) {
                inputs
                    .add_producer(step, ProducerState::Skipped)
                    .map_err(internal)?;
            } else if step.tasks_known().is_some() {
                task_params_pending.insert(step.name.clone());
            }
        }
        for l in &job.loops {
            if !read.contains(&l.name) {
                continue;
            }
            if matches!(l.binding, LoopBinding::Skipped) {
                inputs
                    .add_loop_producer(l, LoopProducerState::Skipped)
                    .map_err(internal)?;
            } else if matches!(l.strands_known(), Some(Some(_))) {
                // Its strands are known at Job creation, so its TaskParam
                // lists are concrete before it runs; they are built when
                // something reads them.
                task_params_pending.insert(l.name.clone());
            }
        }
        let mut index_of: HashMap<String, Node> = job
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.clone(), Node::Step(i)))
            .collect();
        index_of.extend(
            job.loops
                .iter()
                .enumerate()
                .map(|(i, l)| (l.name.clone(), Node::Loop(i))),
        );
        let control_flow = jt
            .profile()
            .has_extension(openjd_model::types::ModelExtension::ControlFlow);
        Ok(Self {
            control_flow,
            index_of,
            jt,
            params,
            vctx,
            job,
            records,
            loop_records,
            running: None,
            iteration_inputs: StepInputs::new(),
            history_bytes: 0,
            history_full: false,
            ended_tasks: 0,
            iteration_read: BTreeSet::new(),
            inputs,
            task_params_pending,
            read,
            generation: 0,
            changed: HashMap::new(),
            advanced: HashMap::new(),
            in_run: to_run.iter().copied().collect(),
            order,
            template_order,
            failed_outputs: BTreeSet::new(),
            given_inputs: serde_json::Map::new(),
        })
    }

    /// Print what `create_job` decided: the job outputs it evaluated, the
    /// Steps and loops it skipped, and what is known of each pending Step
    /// and loop.
    pub(super) fn report_initial(&self) {
        for output in self.job.outputs.iter().flatten() {
            if let Some(value) = &output.evaluated {
                say(&job_output_line(output, value));
            }
        }
        for node in self
            .template_order
            .iter()
            .filter(|n| self.in_run.contains(n))
        {
            match *node {
                Node::Step(i) => {
                    let step = &self.job.steps[i];
                    match step.binding {
                        StepBinding::Skipped => {
                            say(&format!("Step '{}' skipped (enableIf is false)", step.name))
                        }
                        StepBinding::PendingInputs(_) => {
                            say(&format!("Step '{}' is pending inputs:", step.name));
                            for line in crate::common::binding_lines(step) {
                                say(&format!("  {line}"));
                            }
                        }
                        StepBinding::Bound => {}
                    }
                }
                Node::Loop(li) => {
                    let l = &self.job.loops[li];
                    match l.binding {
                        LoopBinding::Skipped => {
                            say(&format!("Loop '{}' skipped (enableIf is false)", l.name))
                        }
                        LoopBinding::PendingInputs(_) => {
                            say(&format!("Loop '{}' is pending inputs:", l.name));
                            for line in crate::common::loop_binding_lines(l) {
                                say(&format!("  {line}"));
                            }
                        }
                        LoopBinding::Bound(_) => {}
                    }
                }
            }
        }
    }

    /// Give the outputs of the Steps and loops the target reads, from
    /// `--step-inputs` (plan C1, Options, and L8): `values` maps
    /// `Steps.P.Output.V` to a value, which for a Step with a
    /// `parameterSpace` is a list with one value per Task, and for a loop
    /// one value of the output's declared type. Each value is checked
    /// against its declared type and constraints as a reported value is
    /// (the `openjd_output_var` collector). Only the outputs the target
    /// reads need values: a producer's outputs not given stay unknown
    /// ([`ProducerState::Given`]). Then check that every `Steps.*` value the
    /// target reads is concrete, so that a missing one is reported, with its
    /// type and a `--step-inputs` example, before the Session starts.
    ///
    /// For a target loop, the producers it may read are its dependencies
    /// (RFC 0013 §`Steps.*` in and around a loop), and what it reads is
    /// found from its pending groups, the body Step instances of iteration
    /// 0, and its boundary expressions.
    pub(super) fn give_step_inputs(
        &mut self,
        target: Node,
        values: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), RunError> {
        self.given_inputs = values.cloned().unwrap_or_default();
        let target_name = self.node_name(target).to_string();
        let target_kind = match target {
            Node::Step(_) => "Step",
            Node::Loop(_) => "Loop",
        };
        // The producers whose outputs the target may read: a Step's groups'
        // inputs while pending, and its script and Step Environments; a
        // loop's dependencies.
        let producers: BTreeSet<String> = match target {
            Node::Step(i) => self.job.steps[i]
                .input_symbols()
                .iter()
                .filter(|s| s.contains(".Output.") || s.contains(".RawOutput."))
                .filter_map(|s| crate::common::step_of_symbol(s).map(str::to_string))
                .collect(),
            Node::Loop(li) => self.job.loops[li]
                .dependencies
                .iter()
                .flatten()
                .map(|d| d.depends_on.clone())
                .collect(),
        };
        let mut by_producer: BTreeMap<String, Vec<(String, &serde_json::Value)>> =
            Default::default();
        for (key, value) in values.into_iter().flatten() {
            let parts: Vec<&str> = key.split('.').collect();
            if let ["Steps", p, "TaskFailed"] = parts.as_slice() {
                return Err(format!(
                    "--step-inputs: '{key}' says which Tasks of Step '{p}' failed, which --step-inputs cannot simulate; use --run-dependencies."
                )
                .into());
            }
            let [root, p, member, name] = parts.as_slice() else {
                return Err(format!(
                    "--step-inputs: '{key}' is not a Steps.<Step>.Output.<Name> symbol."
                )
                .into());
            };
            if *root != "Steps" || !matches!(*member, "Output" | "TaskParam") {
                return Err(format!(
                    "--step-inputs: '{key}' is not a Steps.<Step>.Output.<Name> symbol."
                )
                .into());
            }
            if *p == target_name {
                return Err(format!(
                    "--step-inputs: '{key}' names {target_kind} '{target_name}' itself; give the outputs of the Steps it reads."
                )
                .into());
            }
            let Some(node) = self.node_of(p) else {
                if let Some(l) = self.loop_of_body_step(p) {
                    return Err(format!(
                        "--step-inputs: Step '{p}' is a body Step of loop '{l}', and its outputs are not available outside the loop."
                    )
                    .into());
                }
                return Err(format!("--step-inputs: the Job has no Step '{p}'.").into());
            };
            self.check_supplied_key(
                node,
                key,
                p,
                member,
                name,
                &producers,
                &target_name,
                target_kind,
            )?;
            by_producer
                .entry(p.to_string())
                .or_default()
                .push((name.to_string(), value));
        }
        for (p, given) in by_producer {
            match self.node_of(&p).expect("checked above") {
                Node::Step(pi) => {
                    let task_outputs = supplied_task_outputs(&self.job.steps[pi], &given)
                        .map_err(|e| format!("--step-inputs: Step '{p}': {e}"))?;
                    self.inputs
                        .add_producer_within(
                            &self.job.steps[pi],
                            ProducerState::Given {
                                task_outputs: &task_outputs,
                            },
                            self.vctx.caller_limits.max_eval_memory_bytes,
                        )
                        .map_err(|e| format!("--step-inputs: {e}"))?;
                    // Given carries the TaskParam lists too; building
                    // them again as TasksKnown would replace the supplied
                    // outputs.
                    self.task_params_pending.remove(&p);
                    self.records[pi].supplied = true;
                }
                Node::Loop(li) => {
                    let nullable = self.loop_last_is_nullable(li)?;
                    let outputs = supplied_loop_outputs(&self.job.loops[li], nullable, &given)
                        .map_err(|e| format!("--step-inputs: Loop '{p}': {e}"))?;
                    self.inputs
                        .add_loop_outputs(
                            &self.job.loops[li],
                            LoopProducerState::Given { outputs: &outputs },
                        )
                        .map_err(|e| format!("--step-inputs: {e}"))?;
                    self.loop_records[li].supplied = true;
                }
            }
            self.mark_changed(&p);
        }
        let missing = match target {
            Node::Step(i) => self.missing_for_step(i)?,
            Node::Loop(li) => self.missing_for_loop(li)?,
        };
        if missing.is_empty() {
            return Ok(());
        }
        let (lines, example) = self.describe_missing(&missing);
        // --step-inputs can supply the outputs only of a producer bound at
        // Job creation, which are the ones the example holds.
        let hint = match example {
            Some(example) => format!(
                "Give them with --step-inputs, or run {target_kind} '{target_name}' with --run-dependencies. For example:\n{example}"
            ),
            None => format!("Run {target_kind} '{target_name}' with --run-dependencies."),
        };
        Err(format!(
            "{target_kind} '{target_name}' reads Steps.* values of Steps this run does not run:\n{lines}\n{hint}"
        )
        .into())
    }

    /// Describe the missing `Steps.*` values `missing`: one line each,
    /// `  <symbol> (<type and shape>)`, and, when `--step-inputs` can give
    /// any of them, a ready-to-fill `--step-inputs` example: the values
    /// `--step-inputs` gave, then a placeholder of the right type and shape
    /// for each missing one, so the example can replace the `--step-inputs`
    /// given.
    fn describe_missing(&self, missing: &[String]) -> (String, Option<String>) {
        let mut lines = Vec::with_capacity(missing.len());
        let mut example: IndexMap<String, Placeholder> = IndexMap::new();
        let given: IndexMap<String, Placeholder> = self
            .given_inputs
            .iter()
            .map(|(k, v)| (k.clone(), Placeholder::Value(v.clone())))
            .collect();
        for symbol in missing {
            let (shape, placeholder) = self.describe_input(symbol);
            lines.push(format!("  {symbol} ({shape})"));
            if let Some((key, placeholder)) = placeholder {
                example.entry(key).or_insert(placeholder);
            }
        }
        let example = (!example.is_empty()).then(|| {
            let mut all = given;
            all.extend(example);
            step_inputs_example(&all)
        });
        (lines.join("\n"), example)
    }

    /// The type and shape of `Steps.*` value `symbol`, and, when
    /// `--step-inputs` can give it, its `--step-inputs` key with a
    /// placeholder value.
    fn describe_input(&self, symbol: &str) -> (String, Option<(String, Placeholder)>) {
        let parts: Vec<&str> = symbol.splitn(4, '.').collect();
        if let ["Steps", p, "TaskFailed"] = parts.as_slice() {
            return (
                format!(
                    "whether each Task of Step '{p}' failed, known only once it runs; --step-inputs cannot give it"
                ),
                None,
            );
        }
        let [_, p, member, name] = parts.as_slice() else {
            return ("not a Steps.* symbol".to_string(), None);
        };
        let pending = |kind: &str| {
            format!("{kind} '{p}' is pending inputs itself, so --step-inputs cannot give it")
        };
        let key = format!("Steps.{p}.Output.{name}");
        match (self.node_of(p), *member) {
            (Some(Node::Step(_)), "TaskParam" | "TaskRawParam") => (
                format!("a Task parameter of Step '{p}', whose Tasks are known only once it runs"),
                None,
            ),
            (Some(Node::Step(j)), "Output" | "RawOutput") => {
                let producer = &self.job.steps[j];
                let Some(ov) = producer
                    .output_variables
                    .iter()
                    .flatten()
                    .find(|v| v.name == *name)
                else {
                    return ("not a declared output".to_string(), None);
                };
                let ty = ov.param_type.as_spec_str();
                if !producer.binding.is_bound() {
                    return (format!("{ty}; {}", pending("Step")), None);
                }
                match (&producer.parameter_space, producer.tasks_known()) {
                    (Some(_), Some(n)) => (
                        format!("a list with one {ty} per Task, {n} {}", plural(n, "Task")),
                        Some((key, Placeholder::PerTask(placeholder(ov.param_type), n))),
                    ),
                    _ => (
                        ty.to_string(),
                        Some((key, Placeholder::Value(placeholder(ov.param_type)))),
                    ),
                }
            }
            (Some(Node::Loop(j)), "TaskParam" | "TaskRawParam") => {
                let producer = &self.job.loops[j];
                if !producer.has_parameter_space {
                    return (
                        format!("not a value of Loop '{p}', which has no parameterSpace"),
                        None,
                    );
                }
                (
                    format!(
                        "a loop parameter of Loop '{p}', whose strands are known only once its parameterSpace is evaluated"
                    ),
                    None,
                )
            }
            (Some(Node::Loop(j)), "Output" | "RawOutput") => {
                let producer = &self.job.loops[j];
                let Some(ov) = producer.output_variable(name) else {
                    return ("not a declared output".to_string(), None);
                };
                let ty = ov.param_type.as_spec_str();
                if !matches!(producer.binding, LoopBinding::Bound(_)) {
                    return (format!("{ty}; {}", pending("Loop")), None);
                }
                // A loop with a parameterSpace gives a list over its strands
                // of what its one strand would (`supplied_loop_outputs`).
                if producer.has_parameter_space {
                    let n = crate::common::strand_count(producer).unwrap_or(0);
                    let each = match ov.collect {
                        OutputCollectMode::Append => format!("the whole {ty} list"),
                        _ => format!("one {ty}"),
                    };
                    return (
                        format!(
                            "a list over the loop's strands, {each} per strand, {n} {}",
                            plural(n, "strand")
                        ),
                        Some((key, Placeholder::PerTask(placeholder(ov.param_type), n))),
                    );
                }
                let shape = match ov.collect {
                    OutputCollectMode::Append => format!("{ty}, the whole list"),
                    _ if self.loop_last_is_nullable(j).unwrap_or(false) => {
                        format!("{ty}, or null")
                    }
                    _ => ty.to_string(),
                };
                (
                    shape,
                    Some((key, Placeholder::Value(placeholder(ov.param_type)))),
                )
            }
            _ => (
                "not a Steps.* value of a Step or loop of the Job".to_string(),
                None,
            ),
        }
    }

    /// Check one `--step-inputs` key, `Steps.<p>.<member>.<name>`, for
    /// producer `node`.
    #[allow(clippy::too_many_arguments)]
    fn check_supplied_key(
        &self,
        node: Node,
        key: &str,
        p: &str,
        member: &str,
        name: &str,
        producers: &BTreeSet<String>,
        target_name: &str,
        target_kind: &str,
    ) -> Result<(), RunError> {
        match node {
            Node::Step(pi) => {
                let producer = &self.job.steps[pi];
                if matches!(producer.binding, StepBinding::Skipped) {
                    return Err(format!(
                        "--step-inputs: Step '{p}' is skipped by its enableIf, so its Steps.* values are null; remove '{key}'."
                    )
                    .into());
                }
                if member == "TaskParam" {
                    return Err(if producer.tasks_known().is_some() {
                        format!(
                            "--step-inputs: the Tasks of Step '{p}' are known at Job creation, so '{key}' comes from its parameter space; remove it."
                        )
                    } else {
                        format!(
                            "--step-inputs: the Tasks of Step '{p}' are determined at run time, which --step-inputs cannot simulate; use --run-dependencies."
                        )
                    }
                    .into());
                }
                if !producers.contains(p) {
                    return Err(format!(
                        "--step-inputs: {target_kind} '{target_name}' does not read the outputs of Step '{p}'."
                    )
                    .into());
                }
                if !producer.binding.is_bound() {
                    return Err(format!(
                        "--step-inputs: Step '{p}' is pending inputs itself, which --step-inputs cannot simulate; use --run-dependencies."
                    )
                    .into());
                }
                if !producer
                    .output_variables
                    .iter()
                    .flatten()
                    .any(|v| v.name == name)
                {
                    return Err(format!(
                        "--step-inputs: Step '{p}' declares no output variable '{name}'."
                    )
                    .into());
                }
            }
            Node::Loop(li) => {
                let producer = &self.job.loops[li];
                if matches!(producer.binding, LoopBinding::Skipped) {
                    return Err(format!(
                        "--step-inputs: Loop '{p}' is skipped by its enableIf, so its Steps.* values are null; remove '{key}'."
                    )
                    .into());
                }
                let declares = |name: &str| {
                    producer
                        .strands_known()
                        .flatten()
                        .is_some_and(|space| space.task_parameter_definitions.contains_key(name))
                };
                if member == "TaskParam" {
                    return Err(if !producer.has_parameter_space {
                        format!("--step-inputs: Loop '{p}' has no Task parameters; remove '{key}'.")
                    } else if matches!(producer.strands_known(), Some(Some(_))) && !declares(name) {
                        format!(
                            "--step-inputs: Loop '{p}' has no loop parameter '{name}'; remove '{key}'."
                        )
                    } else if matches!(producer.strands_known(), Some(Some(_))) {
                        format!(
                            "--step-inputs: the strands of Loop '{p}' are known at Job creation, so '{key}' comes from its parameterSpace; remove it."
                        )
                    } else {
                        format!(
                            "--step-inputs: the strands of Loop '{p}' are determined at run time, which --step-inputs cannot simulate; use --run-dependencies."
                        )
                    }
                    .into());
                }
                if !producers.contains(p) {
                    return Err(format!(
                        "--step-inputs: {target_kind} '{target_name}' does not read the outputs of Loop '{p}'."
                    )
                    .into());
                }
                if !matches!(producer.binding, LoopBinding::Bound(_)) {
                    return Err(format!(
                        "--step-inputs: Loop '{p}' is pending inputs itself, which --step-inputs cannot simulate; use --run-dependencies."
                    )
                    .into());
                }
                if producer.output_variable(name).is_none() {
                    return Err(format!(
                        "--step-inputs: Loop '{p}' declares no output variable '{name}'."
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    /// The `Steps.*` values target Step `i` reads that are not concrete: its
    /// groups' inputs while it is pending, and what its script and Step
    /// Environments read.
    fn missing_for_step(&mut self, i: usize) -> Result<Vec<String>, RunError> {
        self.ensure_for_step(i)?;
        // Both calls are pure; the run's first settle advances the Step for
        // real.
        let step = &self.job.steps[i];
        let step = match step.binding {
            StepBinding::PendingInputs(_) => match openjd_model::advance_step_binding(
                &self.jt,
                &self.params,
                &self.vctx,
                &self.job,
                i,
                &self.inputs,
                self.committed_task_count(Some(Slot::Top(i))),
            ) {
                Ok(step) => step,
                Err(e) if e.is_caller_error() => return Err(internal(e)),
                // A group that fails fails the Step in the run's first settle.
                Err(_) => return Ok(Vec::new()),
            },
            _ => step.clone(),
        };
        Ok(step
            .input_symbols()
            .into_iter()
            .filter(|s| !self.is_concrete(s))
            .collect())
    }

    /// The `Steps.*` values of the dependencies of target loop `li` that the
    /// loop and its body read and that are not concrete: its groups' inputs
    /// while it is pending; otherwise those of the body Step instances of
    /// iteration 0 (once the loop is bound with iterations), and of its
    /// boundary expressions. Each call is pure.
    fn missing_for_loop(&mut self, li: usize) -> Result<Vec<String>, RunError> {
        self.ensure_for_loop(li)?;
        let job_loop = match openjd_model::advance_loop_binding(
            &self.jt,
            &self.params,
            &self.vctx,
            &self.job,
            li,
            &self.inputs,
        ) {
            Ok(l) => l,
            Err(e) if e.is_caller_error() => return Err(internal(e)),
            // A group that fails fails the loop in the run's first settle.
            Err(_) => return Ok(Vec::new()),
        };
        let mut symbols: BTreeSet<String> = BTreeSet::new();
        let mut probe: Vec<usize> = Vec::new();
        match &job_loop.binding {
            LoopBinding::PendingInputs(pending) => {
                for group in [
                    waiting_on(&pending.enablement),
                    waiting_on(&pending.bound),
                    waiting_on(&pending.strand_enumeration),
                    waiting_on(&pending.start),
                ] {
                    symbols.extend(group.into_iter().flatten().cloned());
                }
            }
            LoopBinding::Skipped => {}
            LoopBinding::Bound(bound) => {
                let body: BTreeSet<&str> = job_loop.body.iter().map(String::as_str).collect();
                let outside = |s: &String| {
                    crate::common::step_of_symbol(s).is_some_and(|p| !body.contains(p))
                };
                let mut expressions = vec![LoopExpression::Until, LoopExpression::While];
                expressions.extend(
                    job_loop
                        .variables
                        .iter()
                        .map(|v| LoopExpression::Next(v.name.clone())),
                );
                expressions.extend(
                    job_loop
                        .output_variables
                        .iter()
                        .map(|o| LoopExpression::OutputValue(o.name.clone())),
                );
                for e in &expressions {
                    let read = job_loop.expression_inputs(&self.jt, e).map_err(internal)?;
                    symbols.extend(read.into_iter().filter(outside));
                }
                probe = (0..bound.strand_count())
                    .filter(|&s| bound.strands()[s].has_iterations())
                    .collect();
            }
        }
        if !probe.is_empty() {
            // The bound loop takes the Job's place while iteration 0 is
            // probed, rather than the Job being copied: a loop's values can
            // be large. Each strand with iterations is probed, since its
            // body Steps' enableIf may read its own Loop.Param.*.
            let body: BTreeSet<String> = job_loop.body.iter().cloned().collect();
            let outside =
                |s: &String| crate::common::step_of_symbol(s).is_some_and(|p| !body.contains(p));
            let prior = std::mem::replace(&mut self.job.loops[li], job_loop);
            let mut failure = None;
            // One strand's progress at a time, so its start values are
            // copied for one strand only.
            for &strand in &probe {
                let Some(progress) = LoopProgress::for_strand(&self.job.loops[li], strand, None)
                else {
                    continue;
                };
                match openjd_model::start_iteration(
                    &self.jt,
                    &self.params,
                    &self.vctx,
                    &self.job,
                    li,
                    &progress,
                    &self.inputs,
                    0,
                ) {
                    Ok(iteration) => {
                        for step in &iteration.steps {
                            symbols.extend(step.input_symbols().into_iter().filter(outside));
                        }
                    }
                    Err(e) if e.is_caller_error() => {
                        failure = Some(e);
                        break;
                    }
                    // An instance group that fails fails the loop when the
                    // run starts that strand's iteration 0.
                    Err(_) => {}
                }
            }
            self.job.loops[li] = prior;
            if let Some(e) = failure {
                return Err(internal(e));
            }
        }
        Ok(symbols
            .into_iter()
            .filter(|s| !self.is_concrete(s))
            .collect())
    }

    /// Whether the Job Template lists `CONTROL_FLOW`.
    pub(super) fn control_flow(&self) -> bool {
        self.control_flow
    }

    fn step_index(&self, name: &str) -> Option<usize> {
        match self.index_of.get(name) {
            Some(Node::Step(i)) => Some(*i),
            _ => None,
        }
    }

    /// The top-level Step or loop named `name`.
    pub(super) fn node_of(&self, name: &str) -> Option<Node> {
        self.index_of.get(name).copied()
    }

    /// The name of top-level entry `node`.
    pub(super) fn node_name(&self, node: Node) -> &str {
        match node {
            Node::Step(i) => &self.job.steps[i].name,
            Node::Loop(li) => &self.job.loops[li].name,
        }
    }

    /// The loop whose body has a Step named `name`.
    fn loop_of_body_step(&self, name: &str) -> Option<&str> {
        self.job
            .loops
            .iter()
            .find(|l| l.body.iter().any(|b| b == name))
            .map(|l| l.name.as_str())
    }

    fn state_of(&self, node: Node) -> SimStepState {
        match node {
            Node::Step(i) => self.records[i].state,
            Node::Loop(li) => self.loop_records[li].state,
        }
    }

    fn reason_of(&self, node: Node) -> Option<&str> {
        match node {
            Node::Step(i) => self.records[i].reason.as_deref(),
            Node::Loop(li) => self.loop_records[li].reason.as_deref(),
        }
    }

    /// Record that the Step or loop named `name` changed state in a way that
    /// can make its `Steps.*` symbols concrete.
    fn mark_changed(&mut self, name: &str) {
        self.generation += 1;
        self.changed.insert(name.to_string(), self.generation);
    }

    /// Build into `inputs` the `TaskParam` lists of each of `producers`
    /// whose Tasks are known and that have not been built yet.
    fn ensure_task_params<'a>(
        &mut self,
        producers: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), RunError> {
        for p in producers {
            if self.task_params_pending.remove(p) {
                let limit = self.vctx.caller_limits.max_eval_memory_bytes;
                match self.node_of(p) {
                    // A list too large for any expression to read is
                    // refused before it is built (a run error, not an
                    // internal one).
                    Some(Node::Step(pi)) => self
                        .inputs
                        .add_tasks_known_within(&self.job.steps[pi], limit)?,
                    // A loop's lists keep the outputs it already has; one
                    // too large is refused as a Step's are.
                    Some(Node::Loop(li)) => {
                        self.inputs
                            .add_loop_producer_within(
                                &self.job.loops[li],
                                LoopProducerState::StrandsKnown,
                                limit,
                            )
                            .map_err(internal)?;
                        self.loop_records[li].task_params_built = true;
                    }
                    None => return Err(internal(format!("no Step or loop '{p}'"))),
                }
            }
        }
        Ok(())
    }

    /// Whether `symbol` (`Steps.<Step>.<Member>.<Name>`) is concrete,
    /// counting the `TaskParam` and `TaskRawParam` symbols of the Steps and
    /// loops in `task_params_pending`.
    fn is_concrete(&self, symbol: &str) -> bool {
        if self.inputs.is_concrete(symbol) {
            return true;
        }
        let mut parts = symbol.splitn(4, '.');
        let (_, Some(p), Some(member)) = (parts.next(), parts.next(), parts.next()) else {
            return false;
        };
        matches!(member, "TaskParam" | "TaskRawParam") && self.task_params_pending.contains(p)
    }

    /// Build the `TaskParam` lists Step `idx` reads: of the producers whose
    /// `TaskParam` or `TaskRawParam` its groups (known or not), script, or
    /// Step Environments read. A producer whose `Output` alone it reads gets
    /// none, so a large parameter space is not enumerated for nothing.
    fn ensure_for_step(&mut self, idx: usize) -> Result<(), RunError> {
        let mut symbols = openjd_model::step_group_inputs(&self.jt, idx);
        symbols.extend(self.job.steps[idx].input_symbols());
        let producers = task_param_producers(&symbols);
        self.ensure_task_params(producers.iter().map(String::as_str))
    }

    /// Build the `TaskParam` lists loop `li` reads: of the producers whose
    /// `TaskParam` or `TaskRawParam` its groups, boundary, or body Steps
    /// read ([`openjd_model::loop_inputs`]).
    fn ensure_for_loop(&mut self, li: usize) -> Result<(), RunError> {
        let producers = task_param_producers(&openjd_model::loop_inputs(&self.jt, li));
        self.ensure_task_params(producers.iter().map(String::as_str))
    }

    /// The Task count of every Step and body Step instance whose Tasks are
    /// known, except `exclude`, for the Task-count limit (plan A19).
    fn committed_task_count(&self, exclude: Option<Slot>) -> u64 {
        let top: u64 = self
            .job
            .steps
            .iter()
            .enumerate()
            .filter(|(j, _)| exclude != Some(Slot::Top(*j)))
            .filter_map(|(_, s)| s.tasks_known())
            .sum();
        let running_last = self
            .running
            .map(|li| (li, self.loop_records[li].iterations.len().saturating_sub(1)));
        // Compacted iterations are counted in `ended_tasks`; only the ones
        // not compacted, at most the last of each loop, are walked.
        let mut body = self.ended_tasks;
        for (li, record) in self.loop_records.iter().enumerate() {
            let len = record.iterations.len();
            for (back, it) in record
                .iterations
                .iter()
                .rev()
                .take_while(|it| !it.compacted)
                .enumerate()
            {
                let n = len - 1 - back;
                for (j, step) in it.iteration.steps.iter().enumerate() {
                    if running_last == Some((li, n)) && exclude == Some(Slot::Body(j)) {
                        continue;
                    }
                    body = body.saturating_add(it.records[j].tasks(step).unwrap_or(0));
                }
            }
        }
        top.saturating_add(body)
    }

    /// Advance pending Step `idx` with the inputs known now, print each fact
    /// it gains, and record the result (see [`Advanced`]). A group that
    /// fails is printed and fails the Step.
    fn advance(&mut self, idx: usize) -> Result<Advanced, RunError> {
        self.ensure_for_step(idx)?;
        let name = self.job.steps[idx].name.clone();
        self.advanced.insert(name.clone(), self.generation);
        let committed = self.committed_task_count(Some(Slot::Top(idx)));
        let step = match openjd_model::advance_step_binding(
            &self.jt,
            &self.params,
            &self.vctx,
            &self.job,
            idx,
            &self.inputs,
            committed,
        ) {
            Ok(step) => step,
            Err(e) if e.is_caller_error() => return Err(internal(e)),
            Err(mut e) => {
                // The facts it gained before the failure remain (RFC 0011
                // §How a Step is bound, item 3): Tasks known stay known, so
                // a job output that reads only its TaskParam is evaluated.
                if let Some(KnownBeforeFailure::Step(step)) = e.known_before_failure.take() {
                    let fact = report_step_advance(&name, &self.job.steps[idx], &step);
                    if fact.tasks_known {
                        if self.read.contains(&name) {
                            self.task_params_pending.insert(name.clone());
                        }
                        self.mark_changed(&name);
                    }
                    self.job.steps[idx] = *step;
                }
                eprintln!("ERROR: {e}");
                let record = &mut self.records[idx];
                record.state = SimStepState::Failed;
                record.reason = Some(e.to_string());
                return Ok(Advanced::Failed);
            }
        };
        let fact = report_step_advance(&name, &self.job.steps[idx], &step);
        let mut opened = false;
        if fact.skipped {
            self.records[idx].state = SimStepState::Skipped;
            if self.read.contains(&name) {
                self.inputs
                    .add_producer(&step, ProducerState::Skipped)
                    .map_err(internal)?;
            }
            self.mark_changed(&name);
            opened = true;
        } else {
            if fact.tasks_known {
                if self.read.contains(&name) {
                    self.task_params_pending.insert(name.clone());
                }
                self.mark_changed(&name);
                opened = true;
            }
            if step.binding.is_bound() {
                self.records[idx].state = SimStepState::Bound;
            }
        }
        self.job.steps[idx] = step;
        Ok(if opened {
            Advanced::Opened
        } else {
            Advanced::Quiet
        })
    }

    /// Advance pending loop `li` with the inputs known now (RFC 0013 §Loop
    /// binding), print each fact it gains, and record the result. A group
    /// that fails is printed and fails the loop.
    fn advance_loop(&mut self, li: usize) -> Result<Advanced, RunError> {
        self.ensure_for_loop(li)?;
        let name = self.job.loops[li].name.clone();
        self.advanced.insert(name.clone(), self.generation);
        let job_loop = match openjd_model::advance_loop_binding(
            &self.jt,
            &self.params,
            &self.vctx,
            &self.job,
            li,
            &self.inputs,
        ) {
            Ok(l) => l,
            Err(e) if e.is_caller_error() => return Err(internal(e)),
            Err(mut e) => {
                // Strands known stay known (RFC 0013 §Loop binding), as a
                // Step's Tasks do in `advance`.
                if let Some(KnownBeforeFailure::Loop(job_loop)) = e.known_before_failure.take() {
                    // Strands that became known in this call have no
                    // TaskParam lists built yet; they are built when read.
                    if report_loop_advance(&name, &self.job.loops[li], &job_loop) {
                        if self.read.contains(&name) {
                            self.task_params_pending.insert(name.clone());
                        }
                        self.mark_changed(&name);
                    }
                    self.job.loops[li] = *job_loop;
                }
                eprintln!("ERROR: {e}");
                say(&format!("Loop '{name}' failed in its {} group", e.group));
                let record = &mut self.loop_records[li];
                record.state = SimStepState::Failed;
                record.reason = Some(e.to_string());
                return Ok(Advanced::Failed);
            }
        };
        let before = &self.job.loops[li];
        let mut opened = false;
        if matches!(job_loop.binding, LoopBinding::Skipped) {
            say(&format!("Loop '{name}' skipped (enableIf is false)"));
            self.loop_records[li].state = SimStepState::Skipped;
            if self.read.contains(&name) {
                self.inputs
                    .add_loop_producer(&job_loop, LoopProducerState::Skipped)
                    .map_err(internal)?;
            }
            self.mark_changed(&name);
            opened = true;
        } else {
            report_loop_advance(&name, before, &job_loop);
            let strands_known = matches!(job_loop.strands_known(), Some(Some(_)));
            if let LoopBinding::Bound(bound) = &job_loop.binding {
                let zero = bound
                    .strands()
                    .iter()
                    .filter(|s| !s.has_iterations())
                    .count();
                if !job_loop.has_parameter_space && zero > 0 {
                    say(&format!(
                        "Loop '{name}': the first while is false, so it has 0 iterations"
                    ));
                } else if zero > 0 {
                    let n = bound.strands().len();
                    let (strands, they) = match (n, zero) {
                        (1, _) => ("strand", "it has"),
                        (_, 1) => ("strands", "it has"),
                        _ => ("strands", "they have"),
                    };
                    say(&format!(
                        "Loop '{name}': the first while is false in {zero} of its {n} {strands}, so {they} 0 iterations"
                    ));
                }
                say(&format!("Loop '{name}' is ready"));
                self.loop_records[li].state = SimStepState::Bound;
            }
            if strands_known
                && self.read.contains(&name)
                && !self.loop_records[li].task_params_built
                && self.task_params_pending.insert(name.clone())
            {
                // Its TaskParam symbols are concrete now; the lists are
                // built when something that reads them needs them.
                self.mark_changed(&name);
                opened = true;
            }
        }
        self.job.loops[li] = job_loop;
        Ok(if opened {
            Advanced::Opened
        } else {
            Advanced::Quiet
        })
    }

    /// Advance every pending Step and loop this run runs, in dependency
    /// order, until a pass changes nothing (a Step whose Tasks become known
    /// can make its consumers' `TaskParam` inputs concrete), then evaluate
    /// every job output whose inputs are concrete. Returns `true` when a
    /// group or a job output failed, which stops the run.
    pub(super) fn settle(&mut self) -> Result<bool, RunError> {
        // A Step whose group fails fails at once, but the other pending
        // Steps are still advanced and job outputs evaluated, as a scheduler
        // evaluates each as soon as its inputs are concrete; only Tasks stop.
        let mut failed = false;
        loop {
            let mut opened = false;
            for node in self.order.clone() {
                if !self.in_run.contains(&node)
                    || self.state_of(node) != SimStepState::Pending
                    || !self.is_fresh(node)
                {
                    continue;
                }
                let advanced = match node {
                    Node::Step(i) => self.advance(i)?,
                    Node::Loop(li) => self.advance_loop(li)?,
                };
                match advanced {
                    Advanced::Failed => failed = true,
                    Advanced::Opened => opened = true,
                    Advanced::Quiet => {}
                }
            }
            if !opened {
                break;
            }
        }
        let output_failed = self.evaluate_job_outputs()?;
        Ok(failed || output_failed)
    }

    /// Whether one of pending `node`'s producers changed state since it was
    /// last advanced, so advancing it could make more of it known.
    fn is_fresh(&self, node: Node) -> bool {
        let (name, producers) = match node {
            Node::Step(i) => (&self.job.steps[i].name, self.job.steps[i].input_producers()),
            Node::Loop(li) => (
                &self.job.loops[li].name,
                self.job.loops[li].input_producers(),
            ),
        };
        let since = self.advanced.get(name).copied().unwrap_or(0);
        producers
            .iter()
            .any(|p| self.changed.get(p).is_some_and(|&g| g > since))
    }

    /// Evaluate each job output not yet evaluated whose inputs are all
    /// concrete, and print it. Returns `true` when one fails; the others
    /// whose inputs are concrete are evaluated too.
    fn evaluate_job_outputs(&mut self) -> Result<bool, RunError> {
        let count = self.job.outputs.as_ref().map_or(0, Vec::len);
        let mut failed = false;
        for i in 0..count {
            let output = &self.job.outputs.as_ref().expect("counted")[i];
            if output.evaluated.is_some() || self.failed_outputs.contains(&i) {
                continue;
            }
            let symbols = openjd_model::job_output_inputs(&self.job, i);
            if !symbols.iter().all(|s| self.is_concrete(s)) {
                continue;
            }
            // Only the producers whose TaskParam or TaskRawParam it reads, as
            // for a Step: one that reads only a loop's outputs builds none of
            // its lists.
            let producers = task_param_producers(&symbols);
            self.ensure_task_params(producers.iter().map(String::as_str))?;
            let output = &self.job.outputs.as_ref().expect("counted")[i];
            match openjd_model::evaluate_job_output(
                &self.jt,
                &self.params,
                &self.vctx,
                &self.job,
                i,
                &self.inputs,
            ) {
                Ok(value) => {
                    let value = JobOutputValue::from(value);
                    say(&job_output_line(output, &value));
                    self.job.outputs.as_mut().expect("counted")[i].evaluated = Some(value);
                }
                Err(ModelError::Compatibility(message)) => return Err(internal(message)),
                Err(e) => {
                    // As a binding failure names its Step and group first.
                    eprintln!(
                        "ERROR: Job output '{}' failed to evaluate:\n{e}",
                        output.declaration.name
                    );
                    self.failed_outputs.insert(i);
                    failed = true;
                }
            }
        }
        Ok(failed)
    }

    /// Why `node` can never run, when a dependency this run runs has failed
    /// or is blocked.
    fn blocked_reason(&self, node: Node) -> Option<String> {
        let deps = match node {
            Node::Step(i) => self.job.steps[i].dependencies.as_ref(),
            Node::Loop(li) => self.job.loops[li].dependencies.as_ref(),
        };
        for dep in deps.into_iter().flatten() {
            let j = self.node_of(&dep.depends_on)?;
            if !self.in_run.contains(&j) {
                continue;
            }
            match self.state_of(j) {
                SimStepState::Failed => {
                    return Some(format!("its dependency '{}' failed", dep.depends_on))
                }
                SimStepState::Blocked => {
                    return Some(format!("its dependency '{}' is blocked", dep.depends_on))
                }
                // A skipped Step behind a failure never satisfies dependsOn
                // (RFC 0011 §Conditional execution, Failure is not skipping).
                SimStepState::Skipped if self.reason_of(j).is_some() => {
                    return Some(format!(
                        "its dependency '{}' is skipped but never satisfies dependsOn",
                        dep.depends_on
                    ))
                }
                _ => {}
            }
        }
        None
    }

    /// The Step this run runs whose outputs `node` reads but that did not
    /// run all of its Tasks (`--maximum-tasks`, `--tasks`, `--task-param`).
    fn incomplete_producer(&self, node: Node) -> Option<String> {
        let producers = match node {
            Node::Step(i) => self.job.steps[i].input_producers(),
            Node::Loop(li) => self.job.loops[li].input_producers(),
        };
        producers.into_iter().find(|p| self.is_incomplete_top(p))
    }

    /// Whether top-level Step `p`, which this run runs, succeeded without
    /// running all of its Tasks.
    fn is_incomplete_top(&self, p: &str) -> bool {
        self.step_index(p).is_some_and(|j| {
            self.in_run.contains(&Node::Step(j))
                && self.records[j].state == SimStepState::Succeeded
                && !self.records[j].complete()
        })
    }

    /// At the end of a run that stopped early, mark every Step and loop of
    /// the run that can never run because a dependency failed or is blocked,
    /// so its state and the job outputs waiting on it say so (RFC 0011 §Job
    /// outputs item 4). An entry the run did not reach for another reason
    /// (an interruption, a failed job output) keeps its state.
    pub(super) fn block_unreachable(&mut self, interrupted: bool) {
        // After an interruption the run did not reach Steps because it
        // stopped, not because they can never run.
        if interrupted {
            return;
        }
        for node in self.order.clone() {
            let done = match self.state_of(node) {
                SimStepState::Succeeded
                | SimStepState::Failed
                | SimStepState::Blocked
                | SimStepState::Running => true,
                SimStepState::Skipped => self.reason_of(node).is_some(),
                _ => false,
            };
            if !self.in_run.contains(&node) || done {
                continue;
            }
            if let Some(reason) = self.blocked_reason(node) {
                self.block(node, reason);
            }
        }
    }

    /// Record that `node` can never run, for `reason`. A skipped Step stays
    /// `SKIPPED`, which is terminal (RFC 0011 §Step states), but its
    /// dependents are blocked behind it.
    fn block(&mut self, node: Node, reason: String) {
        let kind = match node {
            Node::Step(_) => "Step",
            Node::Loop(_) => "Loop",
        };
        let name = self.node_name(node).to_string();
        let (state, stored) = match node {
            Node::Step(i) => {
                let r = &mut self.records[i];
                (&mut r.state, &mut r.reason)
            }
            Node::Loop(li) => {
                let r = &mut self.loop_records[li];
                (&mut r.state, &mut r.reason)
            }
        };
        let skipped = *state == SimStepState::Skipped;
        if !skipped {
            *state = SimStepState::Blocked;
        }
        *stored = Some(reason.clone());
        // A Job without CONTROL_FLOW prints only what ran (RFC 0011
        // Technical Requirement 1).
        if !self.control_flow() {
            return;
        }
        if skipped {
            say(&format!(
                "{kind} '{name}' is skipped and never satisfies dependsOn: {reason}"
            ));
        } else {
            say(&format!("{kind} '{name}' is blocked: {reason}"));
        }
    }

    /// Start Step `idx` of the run (plan C1 items 1 to 4): block it behind a
    /// failed or blocked dependency, block a Step still pending because a
    /// producer did not run all of its Tasks (settle is the one place a
    /// pending Step advances, after each producer change), and for a bound
    /// Step attach its `Steps.*` inputs.
    ///
    /// `explicit_tasks` is whether the run gives this Step's Tasks with
    /// `--tasks` or `--task-param`, so its Actions do not follow iteration
    /// order.
    pub(super) fn begin_step(
        &mut self,
        idx: usize,
        explicit_tasks: bool,
    ) -> Result<Begin, RunError> {
        if self.records[idx].state == SimStepState::Failed {
            return Ok(Begin::NotRun);
        }
        if let Some(reason) = self.blocked_reason(Node::Step(idx)) {
            self.block(Node::Step(idx), reason);
            return Ok(Begin::NotRun);
        }
        // A pending Step is not advanced here: settle advanced it after the
        // last change of any of its producers, so nothing new can bind it,
        // and it stays pending (below).
        let name = self.job.steps[idx].name.clone();
        match self.records[idx].state {
            SimStepState::Skipped if explicit_tasks => {
                // As for a Step skipped at Job creation (preflight).
                eprintln!(
                    "ERROR: Step '{name}' is skipped by its enableIf; the Tasks given with \
                     --tasks or --task-param cannot be run."
                );
                Ok(Begin::Failed)
            }
            SimStepState::Skipped => {
                say(&format!("Step '{name}' is skipped; it runs no Tasks"));
                Ok(Begin::NotRun)
            }
            SimStepState::Pending => {
                if let Some(p) = self.incomplete_producer(Node::Step(idx)) {
                    self.block(Node::Step(idx), incomplete(&p));
                    return Ok(Begin::NotRun);
                }
                Err(internal(format!(
                    "Step '{name}' is still pending inputs after its dependencies finished: {}",
                    crate::common::binding_lines(&self.job.steps[idx]).join("; ")
                )))
            }
            SimStepState::Bound => {
                // attach_step_inputs needs the TaskParam lists only of the
                // producers whose TaskParam the Step reads.
                let producers = task_param_producers(&self.job.steps[idx].input_symbols());
                self.ensure_task_params(producers.iter().map(String::as_str))?;
                let prepared = prepare_bound(
                    &self.job.steps[idx],
                    &self.inputs,
                    explicit_tasks,
                    self.vctx.caller_limits.max_eval_memory_bytes,
                );
                match prepared {
                    Ok((step, placement, outcomes)) => {
                        let record = &mut self.records[idx];
                        record.task_outputs.clear();
                        record.unplaced.clear();
                        record.all_tasks_ran = false;
                        record.task_failed = None;
                        record.placement = placement;
                        record.outcomes = outcomes;
                        Ok(Begin::Run(Box::new(step)))
                    }
                    Err(e) => {
                        if let Some(p) = self.incomplete_producer(Node::Step(idx)) {
                            self.block(Node::Step(idx), incomplete(&p));
                            return Ok(Begin::NotRun);
                        }
                        Err(e)
                    }
                }
            }
            other => Err(internal(format!(
                "Step '{name}' cannot start in state {}",
                other.as_str()
            ))),
        }
    }

    /// The Step and record of `slot`.
    fn slot_mut(&mut self, slot: Slot) -> (&Step, &mut StepRecord) {
        match slot {
            Slot::Top(i) => (&self.job.steps[i], &mut self.records[i]),
            Slot::Body(j) => {
                let li = self.running.expect("a loop is running");
                let it = self.loop_records[li]
                    .iterations
                    .last_mut()
                    .expect("an iteration is in progress");
                (&it.iteration.steps[j], &mut it.records[j])
            }
        }
    }

    /// Record a successful Action of `slot` whose Task parameter values were
    /// `action` (`None` for a Step without a `parameterSpace`), run from
    /// `space` (the parameter space's iterator, just past the Action;
    /// `None` for Tasks given or a Step without one): each Task's `outputs`,
    /// placed at its per-Task index. Prints each output value with its unit
    /// (plan C1 item 4).
    pub(super) fn record_action(
        &mut self,
        slot: Slot,
        action: Option<&TaskParameterSet>,
        space: Option<&openjd_model::StepParameterSpaceIterator>,
        outputs: Option<ActionOutputs>,
    ) -> Result<(), RunError> {
        let (step, record) = self.slot_mut(slot);
        if let Some(outcomes) = record.outcomes.as_mut() {
            outcomes.record(step, action, space, true)?;
        }
        let Some(outputs) = outputs else {
            return Ok(());
        };
        if let (Some(Placement::ByOutcomes), Some(space)) = (&record.placement, space) {
            print_outputs(step, &outputs);
            // A Step with outputs has distinct CHUNK[INT] values.
            let index: HashMap<Option<i64>, u64> = space.last_tasks().collect();
            for (value, task_outputs) in outputs {
                if let Some(&i) = index.get(&value) {
                    record
                        .task_outputs
                        .insert(usize::try_from(i).unwrap_or(usize::MAX), task_outputs);
                }
            }
            return Ok(());
        }
        record_outputs(step, record, action, outputs);
        Ok(())
    }

    /// Keep `slot`'s `TaskFailed` flags for the result, a Step whose
    /// `onFailure` is `CONTINUE` that `finished`, charged to the history
    /// budget at `TASK_FAILED_FLAG_BYTES` a flag, so the flags every Step and body Step instance keeps are
    /// bounded together; past the budget, or over the limit within which
    /// they are built, they are omitted.
    fn record_task_failed(&mut self, slot: Slot, finished: Finished) {
        let limit = self.vctx.caller_limits.max_eval_memory_bytes;
        let (step, _) = self.slot_mut(slot);
        if step.on_failure != StepFailurePolicy::Continue {
            return;
        }
        let tasks = step.tasks_known().unwrap_or(0);
        let fits_limit = openjd_model::job::task_failed_fits(step, limit);
        // Each flag is charged what the model charges it
        // (`TASK_FAILED_FLAG_BYTES`), which covers its `serde_json::Value`
        // and its `--output json` text.
        let per_flag =
            usize::try_from(openjd_model::job::TASK_FAILED_FLAG_BYTES).unwrap_or(usize::MAX);
        let kept = match finished {
            Finished::SucceededWithFailedTasks { flags, .. } => {
                flags.filter(|f| self.charge_history(f.len().saturating_mul(per_flag)))
            }
            // All false: charged before they are built, and built only
            // within the limit, so a Step of very many Tasks that all
            // succeeded builds none.
            Finished::Succeeded(_) => usize::try_from(tasks)
                .ok()
                .filter(|n| fits_limit && self.charge_history(n.saturating_mul(per_flag)))
                .map(|n| vec![false; n]),
        };
        let (_, record) = self.slot_mut(slot);
        record.task_failed = Some(match kept {
            Some(flags) => TaskFailedRecord::Flags(flags),
            None => TaskFailedRecord::Omitted,
        });
    }

    /// Charge `bytes` of what the result keeps to the history budget
    /// (`max_loop_value_bytes`): `true` when they fit, and once something
    /// does not fit, nothing later does, so the result keeps a prefix in
    /// run order.
    fn charge_history(&mut self, bytes: usize) -> bool {
        let budget = self
            .vctx
            .caller_limits
            .max_loop_value_bytes
            .unwrap_or(crate::common::DEFAULT_MAX_LOOP_VALUE_BYTES);
        charge(
            &mut self.history_bytes,
            &mut self.history_full,
            budget,
            bytes,
        )
    }

    /// Record that an Action of `slot` with Task parameter values `action`,
    /// run from `space` (see [`record_action`](Self::record_action)),
    /// failed: its Tasks have no outputs, so under `onFailure: CONTINUE`
    /// they are among the Step's failed Tasks. A placement in iteration
    /// order needs it to keep the next Action's Tasks at their own indices.
    pub(super) fn record_failed_action(
        &mut self,
        slot: Slot,
        action: Option<&TaskParameterSet>,
        space: Option<&openjd_model::StepParameterSpaceIterator>,
    ) -> Result<(), RunError> {
        let (step, record) = self.slot_mut(slot);
        if let Some(outcomes) = record.outcomes.as_mut() {
            outcomes.record(step, action, space, false)?;
        }
        if let Some(Placement::Sequential(next)) = record.placement.as_mut() {
            *next += 1;
        }
        Ok(())
    }

    /// The names of Step `name`'s Step Environments that its `enableIf`
    /// left out of `step` (the bound Step, or body Step instance), in
    /// written order: those the template declares that `step` does not
    /// hold.
    pub(super) fn disabled_step_environments(&self, name: &str, step: &Step) -> Vec<String> {
        let entered: std::collections::HashSet<&str> = step
            .step_environments
            .iter()
            .flatten()
            .map(|e| e.name.as_str())
            .collect();
        self.jt
            .step_templates()
            .find(|r| r.step.name == name)
            .into_iter()
            .flat_map(|r| r.step.step_environments.iter().flatten())
            .filter(|e| !entered.contains(e.name.as_str()))
            .map(|e| e.name.clone())
            .collect()
    }

    /// Set why `slot` failed, before [`finish_step`](Self::finish_step).
    pub(super) fn set_reason(&mut self, slot: Slot, reason: &str) {
        self.slot_mut(slot).1.reason = Some(reason.to_string());
    }

    /// Record that `slot` finished: failed, or succeeded. `ran_all` is
    /// whether every one of its Tasks is known to have run (not so after
    /// `--maximum-tasks`, or for Tasks given with `--tasks` or
    /// `--task-param` that are not known to be all of them). A top-level Step that succeeded with
    /// all of them gives its outputs to its consumers and to the job
    /// outputs; a body Step instance, to the other instances of its
    /// iteration and to the boundary. A failed body Step instance fails its
    /// loop.
    pub(super) fn finish_step(
        &mut self,
        slot: Slot,
        failed: bool,
        ran_all: bool,
    ) -> Result<(), RunError> {
        let limit = self.vctx.caller_limits.max_eval_memory_bytes;
        let fits = self.task_failed_fits_for(slot, limit);
        let (step, record) = self.slot_mut(slot);
        let Some(finished) = finish_record(step, record, failed, ran_all, fits)? else {
            if failed {
                if let Slot::Body(j) = slot {
                    let li = self.running.expect("a loop is running");
                    let name = self.instance_name(j);
                    self.fail_loop(li, format!("its body Step instance '{name}' failed"));
                }
            }
            return Ok(());
        };
        if let Finished::SucceededWithFailedTasks { failed, tasks, .. } = &finished {
            let name = match slot {
                Slot::Top(_) => step.name.clone(),
                Slot::Body(j) => self.instance_name(j),
            };
            say(&format!(
                "Step '{name}' succeeded with {failed} of its {tasks} {} failed: its onFailure is CONTINUE",
                tasks_noun(*tasks)
            ));
        }
        let give = |inputs: &mut StepInputs, step: &Step| -> Result<(), RunError> {
            match &finished {
                Finished::Succeeded(_)
                    if step.output_variables.is_none()
                        && step.on_failure != StepFailurePolicy::Continue =>
                {
                    Ok(inputs.add_tasks_known_within(step, limit)?)
                }
                Finished::Succeeded(task_outputs) => inputs
                    .add_producer_within(step, ProducerState::Succeeded { task_outputs }, limit)
                    .map_err(internal),
                Finished::SucceededWithFailedTasks { flags, .. } => inputs
                    .add_producer_within(
                        step,
                        ProducerState::SucceededWithFailedTasks {
                            task_failed: flags.as_deref(),
                        },
                        limit,
                    )
                    .map_err(internal),
            }
        };
        match slot {
            Slot::Top(idx) => {
                let step = &self.job.steps[idx];
                if self.read.contains(&step.name) {
                    // Succeeded carries the TaskParam lists too; building
                    // them again as TasksKnown would replace the outputs.
                    self.task_params_pending.remove(&step.name);
                    give(&mut self.inputs, step)?;
                    let name = step.name.clone();
                    self.mark_changed(&name);
                }
            }
            Slot::Body(j) => {
                let li = self.running.expect("a loop is running");
                let it = self.loop_records[li]
                    .iterations
                    .last()
                    .expect("an iteration");
                if self.iteration_read.contains(&it.iteration.steps[j].name) {
                    let step = &it.iteration.steps[j];
                    give(&mut self.iteration_inputs, step).map_err(internal)?;
                }
            }
        }
        // The model has copied what it reads; the flags move to the record.
        self.record_task_failed(slot, finished);
        Ok(())
    }

    /// Whether `slot`'s `TaskFailed` flags are built when it finishes: when
    /// a consumer reads the Step, exactly when the `StepInputs` it is added
    /// to builds them (`task_failed_fits_within`, the charge
    /// `add_producer_within` makes), so the flags are given exactly when
    /// they are needed; otherwise, for the result alone, when they fit the
    /// limit alone (`job::task_failed_fits`).
    fn task_failed_fits_for(&self, slot: Slot, limit: Option<usize>) -> bool {
        match slot {
            Slot::Top(idx) => {
                let step = &self.job.steps[idx];
                if self.read.contains(&step.name) {
                    self.inputs.task_failed_fits_within(step, limit)
                } else {
                    openjd_model::job::task_failed_fits(step, limit)
                }
            }
            Slot::Body(j) => {
                let li = self.running.expect("a loop is running");
                let it = self.loop_records[li]
                    .iterations
                    .last()
                    .expect("an iteration is in progress");
                let step = &it.iteration.steps[j];
                if self.iteration_read.contains(&step.name) {
                    self.iteration_inputs.task_failed_fits_within(step, limit)
                } else {
                    openjd_model::job::task_failed_fits(step, limit)
                }
            }
        }
    }

    /// Record that loop `li` failed, for `reason`, and print its first line
    /// (an error's located message is printed on stderr).
    fn fail_loop(&mut self, li: usize, reason: String) {
        let name = &self.job.loops[li].name;
        let first = reason
            .lines()
            .next()
            .unwrap_or_default()
            .trim_end_matches(':');
        if first.starts_with(&format!("Loop '{name}' failed")) {
            say(first);
        } else {
            say(&format!("Loop '{name}' failed: {first}"));
        }
        let record = &mut self.loop_records[li];
        record.state = SimStepState::Failed;
        record.reason = Some(reason);
        self.running = None;
    }

    // ── Loops ─────────────────────────────────────────────────────

    /// Start loop `li` of the run (plan L8): block it behind a failed or
    /// blocked dependency, or a producer that did not run all of its Tasks;
    /// end each strand whose first `while` is false with
    /// `end_without_iterations`, first, whatever the other strands do (RFC
    /// 0013 §Strands item 3); succeed a loop with no other strand; and set
    /// any other bound loop running its first strand with iterations.
    pub(super) fn begin_loop(&mut self, li: usize) -> Result<LoopBegin, RunError> {
        let node = Node::Loop(li);
        if self.loop_records[li].state == SimStepState::Failed {
            return Ok(LoopBegin::NotRun);
        }
        if let Some(reason) = self.blocked_reason(node) {
            self.block(node, reason);
            return Ok(LoopBegin::NotRun);
        }
        let name = self.job.loops[li].name.clone();
        match self.loop_records[li].state {
            SimStepState::Skipped => {
                say(&format!("Loop '{name}' is skipped; it runs no iterations"));
                Ok(LoopBegin::NotRun)
            }
            SimStepState::Pending => {
                if let Some(p) = self.incomplete_producer(node) {
                    self.block(node, incomplete(&p));
                    return Ok(LoopBegin::NotRun);
                }
                Err(internal(format!(
                    "Loop '{name}' is still pending inputs after its dependencies finished: {}",
                    crate::common::loop_binding_lines(&self.job.loops[li]).join("; ")
                )))
            }
            SimStepState::Bound => {
                let LoopBinding::Bound(bound) = &self.job.loops[li].binding else {
                    return Err(internal(format!("Loop '{name}' is ready but not bound")));
                };
                let with_iterations: VecDeque<usize> = (0..bound.strands().len())
                    .filter(|&s| bound.strands()[s].has_iterations())
                    .collect();
                let zero: Vec<usize> = (0..bound.strands().len())
                    .filter(|&s| !bound.strands()[s].has_iterations())
                    .collect();
                let strands = bound.strands().len();
                let mut results =
                    openjd_model::loop_strand_results(&self.job, li).map_err(internal)?;
                for s in zero {
                    let result =
                        match openjd_model::end_without_iterations(&self.jt, &self.job, li, s) {
                            Ok(result) => result,
                            Err(e) if e.is_caller_error() => return Err(internal(e)),
                            Err(e) => {
                                eprintln!("ERROR: {e}");
                                self.fail_loop(li, e.to_string());
                                return Ok(LoopBegin::Failed);
                            }
                        };
                    if let Some(label) = self.strand_label(li, s) {
                        say(&format!(
                            "Loop '{name}' strand [{label}] ended after 0 iterations ({})",
                            ended_by(LoopEnd::ZeroIterations)
                        ));
                    }
                    if self.job.loops[li].has_parameter_space {
                        // Every strand that ends is charged to the history
                        // budget as a strand is (`job::strand_charge`).
                        self.charge_history(strand_history_charge());
                    }
                    if let Err(e) =
                        openjd_model::end_strand(&self.vctx, &self.job, li, &mut results, s, result)
                    {
                        if e.is_caller_error() {
                            return Err(internal(e));
                        }
                        eprintln!("ERROR: {e}");
                        self.fail_loop(li, e.to_string());
                        return Ok(LoopBegin::Failed);
                    }
                }
                if with_iterations.is_empty() {
                    let outputs = openjd_model::collect_loop_outputs(&self.job, li, results)
                        .map_err(internal)?;
                    let ended = if self.job.loops[li].has_parameter_space {
                        format!("{strands} strand{}", if strands == 1 { "" } else { "s" })
                    } else {
                        ended_by(LoopEnd::ZeroIterations).to_string()
                    };
                    self.succeed_loop(li, 0, outputs, &ended)?;
                    return Ok(LoopBegin::NotRun);
                }
                // The boundary may read a dependency that the loop's own
                // groups do not, so one that did not run all of its Tasks
                // blocks the loop before its first iteration, as it blocks
                // a Step whose script reads it.
                let boundary = self.boundary_producers(li)?;
                if let Some(p) = boundary.iter().find(|p| self.is_incomplete_top(p)) {
                    self.block(node, incomplete(p));
                    return Ok(LoopBegin::NotRun);
                }
                // The body and the boundary read the loop's dependencies'
                // TaskParam lists from `inputs`.
                self.ensure_for_loop(li)?;
                let mut pending = with_iterations;
                let first = pending.pop_front().expect("a strand with iterations");
                let progress = LoopProgress::for_strand(&self.job.loops[li], first, Some(&results));
                let record = &mut self.loop_records[li];
                record.progress = progress;
                record.strand_results = Some(results);
                record.pending_strands = pending;
                record.state = SimStepState::Running;
                self.running = Some(li);
                Ok(LoopBegin::Run)
            }
            other => Err(internal(format!(
                "Loop '{name}' cannot start in state {}",
                other.as_str()
            ))),
        }
    }

    /// The producers whose `Steps.*` symbols loop `li`'s boundary
    /// expressions (`until`, `while`, each `next`, and each loop output
    /// `value`) reference, found by symbol collection: its dependencies and
    /// its body Steps.
    fn boundary_producers(&self, li: usize) -> Result<BTreeSet<String>, RunError> {
        let l = &self.job.loops[li];
        let mut expressions = vec![LoopExpression::Until, LoopExpression::While];
        expressions.extend(
            l.variables
                .iter()
                .map(|v| LoopExpression::Next(v.name.clone())),
        );
        expressions.extend(
            l.output_variables
                .iter()
                .map(|o| LoopExpression::OutputValue(o.name.clone())),
        );
        let mut producers = BTreeSet::new();
        for e in &expressions {
            for s in l.expression_inputs(&self.jt, e).map_err(internal)? {
                if let Some(p) = crate::common::step_of_symbol(&s) {
                    producers.insert(p.to_string());
                }
            }
        }
        Ok(producers)
    }

    /// Explain a caller error `e` from a loop function for iteration
    /// `iteration` of running loop `li` as what the run did, when it names a
    /// `Steps.*` value of one of the loop's dependencies that is missing for a
    /// reason the run knows: a dependency that did not run all of its Tasks
    /// blocks the loop, and one this run does not run, with no
    /// `--step-inputs` values, fails it with a message that says how to give
    /// them (or, for a dependency not bound at Job creation, which
    /// `--step-inputs` cannot give, to use `--run-dependencies`). One
    /// `--step-inputs` gave, but without an output the error names, fails
    /// it with a message listing those outputs with a `--step-inputs`
    /// example. Any other caller error is a bug in the simulator.
    fn missing_loop_input(
        &mut self,
        li: usize,
        iteration: u32,
        e: impl std::fmt::Display,
    ) -> Result<IterationEnd, RunError> {
        let name = self.job.loops[li].name.clone();
        let text = e.to_string();
        // The strand of the iteration, for a loop with a parameterSpace.
        let strand = self.loop_records[li]
            .iterations
            .last()
            .and_then(|it| it.iteration.strand_label.as_ref())
            .map(|l| format!(" of strand [{l}]"))
            .unwrap_or_default();
        // The dependencies whose symbols the error names.
        let named: Vec<String> = self.job.loops[li]
            .dependencies
            .iter()
            .flatten()
            .map(|d| d.depends_on.clone())
            .filter(|p| text.contains(&format!("Steps.{p}.")))
            .collect();
        if let Some(p) = named.iter().find(|p| self.is_incomplete_top(p)) {
            let reason = incomplete(p);
            self.block(Node::Loop(li), reason);
            self.running = None;
            return Ok(IterationEnd::Blocked);
        }
        let not_run: Vec<(String, bool)> = named
            .iter()
            .filter_map(|p| {
                let n = self.node_of(p)?;
                let supplied = match n {
                    Node::Step(j) => self.records[j].supplied,
                    Node::Loop(j) => self.loop_records[j].supplied,
                };
                let suppliable = match n {
                    Node::Step(j) => self.job.steps[j].binding.is_bound(),
                    Node::Loop(j) => matches!(self.job.loops[j].binding, LoopBinding::Bound(_)),
                };
                (!self.in_run.contains(&n)
                    && !supplied
                    && self.state_of(n) != SimStepState::Skipped)
                    .then(|| (format!("'{p}'"), suppliable))
            })
            .collect();
        if not_run.is_empty() {
            // A dependency --step-inputs gave, but not every output of it
            // that this iteration reads.
            let not_given: Vec<String> = named
                .iter()
                .filter(|p| {
                    self.node_of(p).is_some_and(|n| match n {
                        Node::Step(j) => self.records[j].supplied,
                        Node::Loop(j) => self.loop_records[j].supplied,
                    })
                })
                .flat_map(|p| output_symbols_in(&text, p))
                .filter(|s| !self.is_concrete(s))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if not_given.is_empty() {
                return Err(internal(text));
            }
            let (lines, example) = self.describe_missing(&not_given);
            let example = example
                .map(|e| format!(" For example:\n{e}"))
                .unwrap_or_default();
            let message = format!(
                "Loop '{name}' reads, in iteration {iteration}{strand}, Steps.* values that --step-inputs does not give (the first ones it found):\n{lines}\nGive them with --step-inputs too, with any other outputs of these Steps the loop reads.{example}"
            );
            eprintln!("ERROR: {message}");
            self.fail_loop(li, message);
            return Ok(IterationEnd::Failed);
        }
        let hint = if not_run.iter().any(|(_, suppliable)| *suppliable) {
            format!("Give them with --step-inputs, or run Loop '{name}' with --run-dependencies.")
        } else {
            format!("Run Loop '{name}' with --run-dependencies.")
        };
        let producers: Vec<&str> = not_run.iter().map(|(p, _)| p.as_str()).collect();
        let message = format!(
            "Loop '{name}' reads, in iteration {iteration}{strand}, Steps.* values of {}, which this run does not run.\n{hint}",
            producers.join(", ")
        );
        eprintln!("ERROR: {message}");
        self.fail_loop(li, message);
        Ok(IterationEnd::Failed)
    }

    /// The index of the iteration in progress of loop `li`.
    fn current_iteration(&self, li: usize) -> u32 {
        self.loop_records[li]
            .iterations
            .last()
            .map_or(0, |it| it.iteration.index)
    }

    /// Record that loop `li` succeeded with `outputs` after `iterations`
    /// iterations over its strands, `ended` saying what ended it (or how
    /// many strands it had), print it, and give its outputs to its consumers
    /// and to the job outputs.
    fn succeed_loop(
        &mut self,
        li: usize,
        iterations: u32,
        outputs: IndexMap<String, ExprValue>,
        ended: &str,
    ) -> Result<(), RunError> {
        let name = self.job.loops[li].name.clone();
        say(&format!(
            "Loop '{name}' succeeded after {iterations} {} ({ended})",
            iterations_noun(iterations),
        ));
        if let Some(line) = value_list(&outputs, |n| self.loop_unit(li, n)) {
            say(&format!("Loop '{name}' outputs: {line}"));
        }
        if self.read.contains(&name) {
            // Its outputs only: its TaskParam lists, built or pending,
            // are kept as they are.
            self.inputs
                .add_loop_outputs(
                    &self.job.loops[li],
                    LoopProducerState::Succeeded { outputs: &outputs },
                )
                .map_err(internal)?;
            self.mark_changed(&name);
        }
        let record = &mut self.loop_records[li];
        record.state = SimStepState::Succeeded;
        record.result = Some(LoopSuccess {
            iterations,
            outputs,
        });
        record.progress = None;
        record.strand_results = None;
        self.running = None;
        Ok(())
    }

    /// The label of strand `strand` of loop `li`, `<Name>=<value>, ...`, for
    /// a bound loop with a `parameterSpace`; `None` otherwise.
    fn strand_label(&self, li: usize, strand: usize) -> Option<String> {
        let LoopBinding::Bound(bound) = &self.job.loops[li].binding else {
            return None;
        };
        bound.parameter_space()?;
        bound
            .strand_parameters(strand)
            .map(|p| openjd_model::job::strand_label(&p))
    }

    fn loop_unit(&self, li: usize, output: &str) -> Option<String> {
        self.job.loops[li]
            .output_variable(output)
            .and_then(|o| o.unit.clone())
    }

    /// Whether loop `li`'s `LAST` outputs are `T?` (RFC 0013 §`Steps.*` in
    /// and around a loop): a `while` loop's (`null` after zero iterations),
    /// or any loop's with an `enableIf`.
    fn loop_last_is_nullable(&self, li: usize) -> Result<bool, RunError> {
        Ok(
            self.job.loops[li].condition == openjd_model::job::LoopCondition::While
                || self.step_loop(li)?.enable_if.is_some(),
        )
    }

    /// The template of loop `li`.
    fn step_loop(&self, li: usize) -> Result<&StepLoop, RunError> {
        let job_loop = &self.job.loops[li];
        self.jt
            .steps
            .get(job_loop.entry_index)
            .and_then(|e| e.as_loop())
            .ok_or_else(|| internal(format!("no loop '{}' in the template", job_loop.name)))
    }

    /// The body Steps of running loop `li`, in dependency order.
    pub(super) fn body_order(&self, li: usize) -> Result<Vec<usize>, RunError> {
        Ok(body_order(self.step_loop(li)?))
    }

    /// Whether loop `li` is running an iteration.
    pub(super) fn is_running(&self, li: usize) -> bool {
        self.running == Some(li)
    }

    /// `<Loop>[<N>].<Step>` for body Step instance `j` of the iteration in
    /// progress.
    pub(super) fn instance_name(&self, j: usize) -> String {
        self.running
            .and_then(|li| self.loop_records[li].iterations.last())
            .and_then(|it| it.iteration.instance_name(j))
            .unwrap_or_default()
    }

    /// Make loop `li`'s last iteration, which has ended, cheap to keep. Its
    /// instances will not run again, so each is reduced to its name and
    /// whether it declares outputs ([`reduce_to_name`]), and its output
    /// placement is dropped, keeping its Task count. Its loop variable and output values, and each instance's
    /// Task outputs, are kept for the result only while the ended
    /// iterations of every loop of the run keep at most the loop value limit
    /// of them, as EXPR counts their memory (`ExprValue::memory_size`)
    /// (`CallerLimits::max_loop_value_bytes`, or
    /// [`DEFAULT_MAX_LOOP_VALUE_BYTES`] when it is unset); from the first
    /// that does not fit, they are dropped and the result says so. So the
    /// run's memory does not grow with iterations times the size of what
    /// they hold. Called as each iteration ends and, for the last, when the
    /// loop stops running ([`end_loop`](Self::end_loop)); a second call
    /// does nothing.
    ///
    /// [`DEFAULT_MAX_LOOP_VALUE_BYTES`]: crate::common::DEFAULT_MAX_LOOP_VALUE_BYTES
    fn compact_last_iteration(&mut self, li: usize) {
        let budget = self
            .vctx
            .caller_limits
            .max_loop_value_bytes
            .unwrap_or(crate::common::DEFAULT_MAX_LOOP_VALUE_BYTES);
        let Some(it) = self.loop_records[li].iterations.last_mut() else {
            return;
        };
        if it.compacted {
            return;
        }
        it.compacted = true;
        let (history_bytes, history_full) = (&mut self.history_bytes, &mut self.history_full);
        let mut fits = |bytes: usize| charge(history_bytes, history_full, budget, bytes);
        let kept = values_bytes(&it.values) + it.outputs.as_ref().map_or(0, values_bytes);
        if !fits(kept) {
            it.values = IndexMap::new();
            it.outputs = None;
            it.values_omitted = true;
        }
        // Its instances' Tasks count toward the Task-count limit whatever is
        // kept of them.
        self.ended_tasks = it
            .iteration
            .steps
            .iter()
            .zip(&it.records)
            .map(|(step, rec)| rec.tasks(step).unwrap_or(0))
            .fold(self.ended_tasks, u64::saturating_add);
        // What keeping the instances' entries costs, each with its result
        // entry; past the budget the iteration keeps none of them.
        // In a loop with a parameterSpace, the strand label is kept in the
        // iteration's record and written to its `iteration_values` entry,
        // and each instance's result entry has it in its name and its
        // `strand` field, so each copy is charged (`job::strand_label` is
        // bounded, so each copy is too).
        let label_bytes = it.iteration.strand_label.as_ref().map_or(0, String::len);
        let instances_bytes: usize = (0..it.iteration.steps.len())
            .map(|j| match &it.iteration.strand_label {
                Some(_) => instance_bytes(&it.iteration.instance_name(j).unwrap_or_default())
                    .saturating_add(label_bytes),
                None => instance_bytes(&it.iteration.steps[j].name),
            })
            .fold(0, usize::saturating_add)
            .saturating_add(label_bytes.saturating_mul(2));
        if instances_bytes > 0 && !fits(instances_bytes) {
            it.instances_omitted = it.iteration.steps.len();
            it.iteration.steps = Vec::new();
            it.records = Vec::new();
            if it.values_omitted && self.job.loops[li].has_parameter_space {
                // Nothing of it is kept: drop the record, and count it.
                self.loop_records[li].iterations.pop();
                self.loop_records[li].iterations_omitted += 1;
            }
            return;
        }
        for (step, rec) in it.iteration.steps.iter_mut().zip(&mut it.records) {
            let tasks = rec.tasks(step);
            let started = rec.placement.is_some();
            reduce_to_name(step);
            rec.placement = None;
            let outputs_bytes: usize = rec
                .task_outputs
                .values()
                .chain(&rec.unplaced)
                .map(values_bytes)
                .sum();
            let outputs_omitted = outputs_bytes > 0 && !fits(outputs_bytes);
            if outputs_omitted {
                rec.task_outputs = BTreeMap::new();
                rec.unplaced = Vec::new();
            }
            // Its TaskFailed flags were charged when it finished
            // (`record_task_failed`).
            rec.ended = Some(EndedInstance {
                tasks,
                started,
                outputs_omitted,
            });
        }
    }

    /// Once loop `li` has stopped running, compact its last iteration (see
    /// [`compact_last_iteration`](Self::compact_last_iteration)), so the
    /// history budget counts it in run order.
    pub(super) fn end_loop(&mut self, li: usize) {
        if self.running != Some(li) {
            self.compact_last_iteration(li);
        }
    }

    /// Start the next iteration of running loop `li` (RFC 0013 §Iterations):
    /// print its index and loop variable values, create its body Step
    /// instances with `start_iteration`, and record what each is. Returns
    /// `None` when it started, and otherwise how the loop ended: failed, when
    /// an instance's group fails, or blocked (see
    /// [`missing_loop_input`](Self::missing_loop_input)).
    pub(super) fn start_next_iteration(
        &mut self,
        li: usize,
    ) -> Result<Option<IterationEnd>, RunError> {
        // Moved out and back rather than copied: an `APPEND` output can be
        // large, and is copied once per iteration otherwise.
        let progress = self.loop_records[li]
            .progress
            .take()
            .ok_or_else(|| internal("a running loop has no progress"))?;
        let result = self.start_iteration_with(li, &progress);
        self.loop_records[li].progress.get_or_insert(progress);
        result
    }

    /// [`start_next_iteration`](Self::start_next_iteration) with the loop's
    /// `progress`.
    fn start_iteration_with(
        &mut self,
        li: usize,
        progress: &LoopProgress,
    ) -> Result<Option<IterationEnd>, RunError> {
        let name = self.job.loops[li].name.clone();
        let n = progress.iteration;
        let strand_label = self.strand_label(li, progress.strand);
        let strand = strand_label
            .as_ref()
            .map(|l| format!(" strand [{l}]"))
            .unwrap_or_default();
        match value_list(&progress.values, |_| None) {
            Some(values) => say(&format!("Loop '{name}'{strand} iteration {n}: {values}")),
            None => say(&format!("Loop '{name}'{strand} iteration {n}")),
        }
        self.compact_last_iteration(li);
        let committed = self.committed_task_count(None);
        let iteration = match openjd_model::start_iteration(
            &self.jt,
            &self.params,
            &self.vctx,
            &self.job,
            li,
            progress,
            &self.inputs,
            committed,
        ) {
            Ok(iteration) => iteration,
            Err(e) => {
                // The iteration started, though it has no instances.
                let failed_instance =
                    (!e.is_caller_error()).then(|| (e.step.clone(), e.to_string()));
                self.loop_records[li].iterations.push(IterationRecord {
                    iteration: LoopIteration {
                        loop_name: name.clone(),
                        strand: progress.strand,
                        strand_label,
                        index: n,
                        steps: Vec::new(),
                    },
                    values: progress.values.clone(),
                    records: Vec::new(),
                    outputs: None,
                    failed_instance,
                    compacted: false,
                    instances_omitted: 0,
                    values_omitted: false,
                });
                if e.is_caller_error() {
                    return self.missing_loop_input(li, n, e).map(Some);
                }
                eprintln!("ERROR: {e}");
                self.fail_loop(li, e.to_string());
                return Ok(Some(IterationEnd::Failed));
            }
        };
        self.iteration_inputs = self.inputs.clone();
        let mut read = self.boundary_producers(li)?;
        for step in &iteration.steps {
            read.extend(step.input_producers());
        }
        self.iteration_read = read;
        for (j, step) in iteration.steps.iter().enumerate() {
            let instance = iteration.instance_name(j).unwrap_or_default();
            match step.binding {
                StepBinding::Skipped => {
                    say(&format!("Step '{instance}' skipped (enableIf is false)"));
                    self.iteration_inputs
                        .add_producer(step, ProducerState::Skipped)
                        .map_err(internal)?;
                }
                StepBinding::PendingInputs(_) => {
                    say(&format!("Step '{instance}' is pending inputs:"));
                    for line in crate::common::binding_lines(step) {
                        say(&format!("  {line}"));
                    }
                    if step.tasks_known().is_some() && self.iteration_read.contains(&step.name) {
                        self.iteration_inputs
                            .add_tasks_known_within(
                                step,
                                self.vctx.caller_limits.max_eval_memory_bytes,
                            )
                            .map_err(internal)?;
                    }
                }
                StepBinding::Bound if self.iteration_read.contains(&step.name) => {
                    self.iteration_inputs
                        .add_tasks_known_within(step, self.vctx.caller_limits.max_eval_memory_bytes)
                        .map_err(internal)?;
                }
                StepBinding::Bound => {}
            }
        }
        let records = iteration.steps.iter().map(StepRecord::new).collect();
        self.loop_records[li].iterations.push(IterationRecord {
            values: progress.values.clone(),
            iteration,
            records,
            outputs: None,
            failed_instance: None,
            compacted: false,
            instances_omitted: 0,
            values_omitted: false,
        });
        Ok(None)
    }

    /// Advance every pending body Step instance of the iteration in
    /// progress, in body order, until a pass changes nothing (C1 item 6
    /// within the iteration). Returns `None`, or how the loop ended: failed
    /// when an instance's group failed, or blocked.
    pub(super) fn settle_iteration(&mut self) -> Result<Option<IterationEnd>, RunError> {
        let li = self.running.ok_or_else(|| internal("no loop is running"))?;
        let order = self.body_order(li)?;
        loop {
            let mut opened = false;
            for &j in &order {
                let it = self.loop_records[li]
                    .iterations
                    .last()
                    .expect("an iteration");
                if it.records[j].state != SimStepState::Pending {
                    continue;
                }
                match self.advance_instance(li, j)? {
                    Ok(Advanced::Failed) => return Ok(Some(IterationEnd::Failed)),
                    Ok(Advanced::Opened) => opened = true,
                    Ok(Advanced::Quiet) => {}
                    Err(end) => return Ok(Some(end)),
                }
            }
            if !opened {
                return Ok(None);
            }
        }
    }

    /// Advance pending body Step instance `j` of the iteration in progress
    /// of loop `li`, print each fact it gains, and record the result; or
    /// `Err` with how the loop ended when an input it needs is missing.
    fn advance_instance(
        &mut self,
        li: usize,
        j: usize,
    ) -> Result<Result<Advanced, IterationEnd>, RunError> {
        let committed = self.committed_task_count(Some(Slot::Body(j)));
        let record = &self.loop_records[li];
        let it = record.iterations.last().expect("an iteration");
        let progress = record.progress.as_ref().expect("a running loop");
        let name = it.iteration.instance_name(j).unwrap_or_default();
        let step = match openjd_model::advance_body_step_binding(
            &self.jt,
            &self.params,
            &self.vctx,
            &self.job,
            li,
            progress,
            &it.iteration,
            j,
            &self.iteration_inputs,
            committed,
        ) {
            Ok(step) => step,
            Err(e) if e.is_caller_error() => {
                let n = self.current_iteration(li);
                return self.missing_loop_input(li, n, e).map(Err);
            }
            Err(mut e) => {
                // Its Tasks known stay known, as in `advance`. The loop
                // fails finally, so nothing reads them; they are reported.
                if let Some(KnownBeforeFailure::Step(step)) = e.known_before_failure.take() {
                    report_step_advance(&name, &it.iteration.steps[j], &step);
                    self.loop_records[li]
                        .iterations
                        .last_mut()
                        .expect("an iteration")
                        .iteration
                        .steps[j] = *step;
                }
                eprintln!("ERROR: {e}");
                let it = self.loop_records[li]
                    .iterations
                    .last_mut()
                    .expect("an iteration");
                it.records[j].state = SimStepState::Failed;
                it.records[j].reason = Some(e.to_string());
                self.fail_loop(li, format!("its body Step instance '{name}' failed"));
                return Ok(Ok(Advanced::Failed));
            }
        };
        let fact = report_step_advance(&name, &it.iteration.steps[j], &step);
        let mut opened = false;
        if fact.skipped {
            self.iteration_inputs
                .add_producer(&step, ProducerState::Skipped)
                .map_err(internal)?;
            opened = true;
        } else if fact.tasks_known {
            if self.iteration_read.contains(&step.name) {
                // A list too large for any expression to read is refused
                // before it is built, as for a top-level producer.
                self.iteration_inputs
                    .add_tasks_known_within(&step, self.vctx.caller_limits.max_eval_memory_bytes)
                    .map_err(internal)?;
            }
            opened = true;
        }
        let it = self.loop_records[li]
            .iterations
            .last_mut()
            .expect("an iteration");
        it.records[j].state = SimStepState::of_step(&step);
        it.iteration.steps[j] = step;
        Ok(Ok(if opened {
            Advanced::Opened
        } else {
            Advanced::Quiet
        }))
    }

    /// Start body Step instance `j` of the iteration in progress, as
    /// [`begin_step`](Self::begin_step) starts a top-level Step: block it
    /// behind a failed or blocked dependency in the iteration, or a producer
    /// that did not run all of its Tasks, and for a bound instance attach
    /// its `Steps.*` inputs.
    pub(super) fn begin_instance(&mut self, j: usize) -> Result<Begin, RunError> {
        let li = self.running.ok_or_else(|| internal("no loop is running"))?;
        let name = self.instance_name(j);
        let it = self.loop_records[li]
            .iterations
            .last()
            .expect("an iteration");
        if it.records[j].state == SimStepState::Failed {
            return Ok(Begin::NotRun);
        }
        if let Some(reason) = self.instance_blocked_reason(j) {
            self.block_instance(j, reason);
            return Ok(Begin::NotRun);
        }
        let it = self.loop_records[li]
            .iterations
            .last()
            .expect("an iteration");
        match it.records[j].state {
            SimStepState::Skipped => {
                say(&format!("Step '{name}' is skipped; it runs no Tasks"));
                Ok(Begin::NotRun)
            }
            SimStepState::Pending => {
                if let Some(p) = self.instance_incomplete_producer(j) {
                    self.block_instance(j, incomplete(&p));
                    return Ok(Begin::NotRun);
                }
                let e = format!(
                    "Step '{name}' is still pending inputs after its dependencies finished: {}",
                    crate::common::binding_lines(&it.iteration.steps[j]).join("; ")
                );
                self.instance_without_input(li, j, e)
            }
            SimStepState::Bound => {
                match prepare_bound(
                    &it.iteration.steps[j],
                    &self.iteration_inputs,
                    false,
                    self.vctx.caller_limits.max_eval_memory_bytes,
                ) {
                    Ok((step, placement, outcomes)) => {
                        let it = self.loop_records[li]
                            .iterations
                            .last_mut()
                            .expect("an iteration");
                        let record = &mut it.records[j];
                        record.task_outputs.clear();
                        record.all_tasks_ran = false;
                        record.task_failed = None;
                        record.placement = placement;
                        record.outcomes = outcomes;
                        Ok(Begin::Run(Box::new(step)))
                    }
                    Err(e) => {
                        if let Some(p) = self.instance_incomplete_producer(j) {
                            self.block_instance(j, incomplete(&p));
                            return Ok(Begin::NotRun);
                        }
                        self.instance_without_input(li, j, e)
                    }
                }
            }
            other => Err(internal(format!(
                "Step '{name}' cannot start in state {}",
                other.as_str()
            ))),
        }
    }

    /// Body Step instance `j` of loop `li`'s iteration in progress cannot
    /// start because an input, named in `e`, is missing (see
    /// [`missing_loop_input`](Self::missing_loop_input)): record the
    /// instance as failed or blocked with its loop's reason.
    fn instance_without_input(
        &mut self,
        li: usize,
        j: usize,
        e: impl std::fmt::Display,
    ) -> Result<Begin, RunError> {
        let n = self.current_iteration(li);
        let end = self.missing_loop_input(li, n, e)?;
        let reason = self.loop_records[li].reason.clone();
        let it = self.loop_records[li]
            .iterations
            .last_mut()
            .expect("an iteration");
        it.records[j].state = match end {
            IterationEnd::Failed => SimStepState::Failed,
            _ => SimStepState::Blocked,
        };
        it.records[j].reason = reason;
        Ok(Begin::from(end))
    }

    /// Why body Step instance `j` of the iteration in progress can never
    /// run, when a body Step it depends on failed or is blocked in the
    /// iteration.
    fn instance_blocked_reason(&self, j: usize) -> Option<String> {
        let li = self.running?;
        let it = self.loop_records[li].iterations.last()?;
        for dep in it.iteration.steps[j].dependencies.iter().flatten() {
            let Some(k) = it
                .iteration
                .steps
                .iter()
                .position(|s| s.name == dep.depends_on)
            else {
                continue;
            };
            let dep_name = it.iteration.instance_name(k).unwrap_or_default();
            match it.records[k].state {
                SimStepState::Failed => return Some(format!("its dependency '{dep_name}' failed")),
                SimStepState::Blocked => {
                    return Some(format!("its dependency '{dep_name}' is blocked"))
                }
                _ => {}
            }
        }
        None
    }

    /// The producer, named as in the log, whose outputs body Step instance
    /// `j` reads but that did not run all of its Tasks: another instance of
    /// the iteration, or a dependency of the loop.
    fn instance_incomplete_producer(&self, j: usize) -> Option<String> {
        let li = self.running?;
        let it = self.loop_records[li].iterations.last()?;
        it.iteration.steps[j]
            .input_producers()
            .into_iter()
            .find_map(
                |p| match it.iteration.steps.iter().position(|s| s.name == p) {
                    Some(k) => (it.records[k].state == SimStepState::Succeeded
                        && !it.records[k].complete())
                    .then(|| it.iteration.instance_name(k).unwrap_or_default()),
                    None => self.is_incomplete_top(&p).then_some(p),
                },
            )
    }

    /// Record that body Step instance `j` of the iteration in progress can
    /// never run, for `reason`.
    fn block_instance(&mut self, j: usize, reason: String) {
        let name = self.instance_name(j);
        say(&format!("Step '{name}' is blocked: {reason}"));
        let li = self.running.expect("a loop is running");
        let it = self.loop_records[li]
            .iterations
            .last_mut()
            .expect("an iteration");
        it.records[j].state = SimStepState::Blocked;
        it.records[j].reason = Some(reason);
    }

    /// End the iteration in progress of loop `li` (RFC 0013 §The iteration
    /// boundary): when every instance of it succeeded with all of its Tasks
    /// or was skipped, evaluate the boundary with
    /// `evaluate_iteration_boundary`, print the iteration's loop output
    /// values, and continue, succeed, or fail the loop. Otherwise the
    /// iteration never completes (`--maximum-tasks`), and the loop is
    /// blocked.
    pub(super) fn end_iteration(&mut self, li: usize) -> Result<IterationEnd, RunError> {
        let name = self.job.loops[li].name.clone();
        let it = self.loop_records[li]
            .iterations
            .last()
            .expect("an iteration");
        let n = it.iteration.index;
        let unfinished = (0..it.records.len()).find(|&j| !it.records[j].done());
        if let Some(j) = unfinished {
            let instance = it.iteration.instance_name(j).unwrap_or_default();
            let why = match it.records[j].state {
                SimStepState::Succeeded => "did not run all of its Tasks",
                SimStepState::Blocked => "is blocked",
                SimStepState::Failed => "failed",
                _ => "did not run",
            };
            let reason = format!(
                "its body Step instance '{instance}' {why}, so iteration {n} never completes"
            );
            if self.job.loops[li].has_parameter_space {
                // The strand is blocked; the later strands, which do not
                // read it, still run (RFC 0013 §Implementation Impact).
                let strand = it.iteration.strand_label.clone().unwrap_or_default();
                say(&format!(
                    "Loop '{name}' strand [{strand}] is blocked: {reason}"
                ));
                let record = &mut self.loop_records[li];
                record.blocked_strand.get_or_insert(reason);
                return self.next_strand(li);
            }
            self.block(Node::Loop(li), reason);
            self.running = None;
            return Ok(IterationEnd::Blocked);
        }
        // Every instance has ended, and nothing reads their symbol tables
        // again: drop them before the boundary, whose memory limit
        // (`CallerLimits::max_loop_memory_bytes`) counts only the loop's
        // values.
        if let Some(it) = self.loop_records[li].iterations.last_mut() {
            for step in &mut it.iteration.steps {
                step.resolved_symtab = openjd_expr::SerializedSymbolTable::from_value(
                    serde_json::Value::Array(Vec::new()),
                );
            }
        }
        let progress = self.loop_records[li]
            .progress
            .take()
            .ok_or_else(|| internal("a running loop has no progress"))?;
        let outcome = openjd_model::evaluate_iteration_boundary(
            &self.jt,
            &self.params,
            &self.vctx,
            &self.job,
            li,
            &progress,
            &self.iteration_inputs,
        );
        let so_far = match &outcome {
            Ok(BoundaryOutcome::Continue(next)) => Some(&next.outputs),
            Ok(BoundaryOutcome::Succeeded(result)) => Some(&result.outputs),
            Err(_) => None,
        };
        if let Some(so_far) = so_far {
            let values = iteration_outputs(&self.job.loops[li], so_far);
            if let Some(line) = value_list(&values, |o| self.loop_unit(li, o)) {
                let strand = self
                    .strand_label(li, progress.strand)
                    .map(|l| format!(" strand [{l}]"))
                    .unwrap_or_default();
                say(&format!(
                    "Loop '{name}'{strand} iteration {n} outputs: {line}"
                ));
            }
            let it = self.loop_records[li]
                .iterations
                .last_mut()
                .expect("an iteration");
            it.outputs = Some(values);
        }
        // Put it back for what follows, unless `next` replaces it.
        self.loop_records[li].progress = Some(progress);
        match outcome {
            Ok(BoundaryOutcome::Continue(next)) => {
                self.loop_records[li].progress = Some(next);
                Ok(IterationEnd::Continue)
            }
            Ok(BoundaryOutcome::Succeeded(result)) => self.end_running_strand(li, result),
            Err(e) if e.is_caller_error() => self.missing_loop_input(li, n, e),
            Err(e) => {
                eprintln!("ERROR: {e}");
                self.fail_loop(li, e.to_string());
                Ok(IterationEnd::Failed)
            }
        }
    }

    /// Record that the running strand of loop `li` ended with `result`: give
    /// it to `end_strand`, and start the next strand with iterations, or,
    /// when none is left, succeed the loop with `collect_loop_outputs` (or
    /// block it, when a strand was blocked).
    fn end_running_strand(
        &mut self,
        li: usize,
        result: LoopResult,
    ) -> Result<IterationEnd, RunError> {
        let name = self.job.loops[li].name.clone();
        let record = &mut self.loop_records[li];
        let progress = record
            .progress
            .take()
            .ok_or_else(|| internal("a running loop has no progress"))?;
        let mut results = record
            .strand_results
            .take()
            .ok_or_else(|| internal("a running loop has no strand results"))?;
        let (iterations, ended) = (result.iterations, result.ended_by);
        let strands = self.job.loops[li].has_parameter_space;
        let label = self.strand_label(li, progress.strand);
        if let Some(label) = &label {
            say(&format!(
                "Loop '{name}' strand [{label}] ended after {iterations} {} ({})",
                iterations_noun(iterations),
                ended_by(ended)
            ));
        }
        if let Err(e) = openjd_model::end_strand(
            &self.vctx,
            &self.job,
            li,
            &mut results,
            progress.strand,
            result,
        ) {
            if e.is_caller_error() {
                return Err(internal(e));
            }
            eprintln!("ERROR: {e}");
            self.fail_loop(li, e.to_string());
            return Ok(IterationEnd::Failed);
        }
        if strands {
            // What the run keeps of an ended strand, for its result, is
            // charged as a strand is (`job::strand_charge`).
            self.charge_history(strand_history_charge());
            let record = &mut self.loop_records[li];
            record.strand_iterations = record.strand_iterations.saturating_add(iterations);
        }
        self.loop_records[li].strand_results = Some(results);
        if !strands {
            let results = self.loop_records[li]
                .strand_results
                .take()
                .expect("just set");
            let outputs =
                openjd_model::collect_loop_outputs(&self.job, li, results).map_err(internal)?;
            self.succeed_loop(li, iterations, outputs, ended_by(ended))?;
            return Ok(IterationEnd::Succeeded);
        }
        self.next_strand(li)
    }

    /// Start the next strand with iterations of loop `li`, whose running
    /// strand has ended or is blocked; when none is left, succeed the loop,
    /// or block it when a strand was blocked.
    fn next_strand(&mut self, li: usize) -> Result<IterationEnd, RunError> {
        let record = &mut self.loop_records[li];
        if let Some(next) = record.pending_strands.pop_front() {
            record.progress =
                LoopProgress::for_strand(&self.job.loops[li], next, record.strand_results.as_ref());
            return Ok(IterationEnd::Continue);
        }
        record.progress = None;
        if let Some(reason) = record.blocked_strand.clone() {
            record.strand_results = None;
            self.block(Node::Loop(li), reason);
            self.running = None;
            return Ok(IterationEnd::Blocked);
        }
        let results = record
            .strand_results
            .take()
            .ok_or_else(|| internal("a running loop has no strand results"))?;
        let strands = results.strand_count();
        let iterations = self.loop_records[li].strand_iterations;
        let outputs =
            openjd_model::collect_loop_outputs(&self.job, li, results).map_err(internal)?;
        self.succeed_loop(
            li,
            iterations,
            outputs,
            &format!("{strands} strand{}", if strands == 1 { "" } else { "s" }),
        )?;
        Ok(IterationEnd::Succeeded)
    }

    /// Record that running loop `li` stopped before its iteration in
    /// progress completed, because the run stopped between actions (an
    /// interruption that failed no action). An instance whose own action,
    /// or move to its Environments, failed or was interrupted fails the
    /// loop through `finish_step` instead.
    pub(super) fn stop_loop(&mut self, li: usize, reason: &str) {
        if self.loop_records[li].state == SimStepState::Running {
            self.fail_loop(li, reason.to_string());
        }
        self.running = None;
    }

    /// The job outputs not evaluated, each with the Steps and loops it waits
    /// on and why each has not given its values; an output whose evaluation
    /// failed has none.
    pub(super) fn not_evaluated(&self) -> Vec<(String, Vec<String>)> {
        let mut result = Vec::new();
        for (i, output) in self.job.outputs.iter().flatten().enumerate() {
            if output.evaluated.is_some() {
                continue;
            }
            if self.failed_outputs.contains(&i) {
                result.push((output.declaration.name.clone(), Vec::new()));
                continue;
            }
            let mut steps: Vec<String> = openjd_model::job_output_inputs(&self.job, i)
                .iter()
                .filter(|s| !self.is_concrete(s))
                .filter_map(|s| crate::common::step_of_symbol(s).map(str::to_string))
                .collect();
            steps.dedup();
            let waits = steps
                .into_iter()
                .map(|p| match self.node_of(&p) {
                    None => format!("Step '{p}', which is unknown"),
                    Some(node) => {
                        let kind = match node {
                            Node::Step(_) => "Step",
                            Node::Loop(_) => "Loop",
                        };
                        let supplied = match node {
                            Node::Step(j) => self.records[j].supplied,
                            Node::Loop(j) => self.loop_records[j].supplied,
                        };
                        let why = if supplied {
                            "this run does not run, and --step-inputs does not give the outputs this reads"
                        } else if !self.in_run.contains(&node) {
                            "this run does not run"
                        } else {
                            match self.state_of(node) {
                                SimStepState::Failed => "failed",
                                SimStepState::Blocked => "is blocked",
                                SimStepState::Succeeded => "did not run all of its Tasks",
                                _ => "the run stopped before",
                            }
                        };
                        format!("{kind} '{p}', which {why}")
                    }
                })
                .collect();
            result.push((output.declaration.name.clone(), waits));
        }
        result
    }

    /// Print the job outputs not evaluated at the end of the run.
    pub(super) fn report_not_evaluated(&self) {
        for (name, waits) in self.not_evaluated() {
            if waits.is_empty() {
                say(&format!(
                    "Job output {name} has no value: its evaluation failed"
                ));
            } else {
                say(&format!(
                    "Job output {name} was not evaluated: it waits on {}",
                    waits.join("; ")
                ));
            }
        }
    }

    /// The `steps` entries of `--output json|yaml`, in template order: one
    /// per Step, and for a loop its own entry followed by one per body Step
    /// instance, in run order (plan L8, Reporting).
    pub(super) fn steps_json(&self) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for node in &self.template_order {
            match *node {
                Node::Step(i) => {
                    let step = &self.job.steps[i];
                    out.push(step_json(&step.name, step, &self.records[i]).into());
                }
                Node::Loop(li) => {
                    let l = &self.job.loops[li];
                    let record = &self.loop_records[li];
                    let mut m = serde_json::Map::new();
                    m.insert("name".into(), l.name.clone().into());
                    m.insert("kind".into(), "loop".into());
                    m.insert("state".into(), record.state.as_str().into());
                    if let Some(n) = max_iterations(l) {
                        m.insert("max_iterations".into(), n.into());
                    }
                    if l.has_parameter_space {
                        if let Some(n) = crate::common::strand_count(l) {
                            m.insert("strands".into(), n.into());
                        }
                    }
                    let iterations = record.result.as_ref().map_or(
                        (record.iterations.len() as u64).saturating_add(record.iterations_omitted),
                        |r| u64::from(r.iterations),
                    );
                    m.insert("iterations".into(), iterations.into());
                    if record.iterations_omitted > 0 {
                        m.insert(
                            "iterations_omitted".into(),
                            record.iterations_omitted.into(),
                        );
                    }
                    if let Some(result) = &record.result {
                        m.insert("outputs".into(), values_json(&result.outputs));
                    } else if record.state == SimStepState::Skipped {
                        let nulls: IndexMap<String, ExprValue> = l
                            .output_variables
                            .iter()
                            .map(|o| (o.name.clone(), ExprValue::Null))
                            .collect();
                        m.insert("outputs".into(), values_json(&nulls));
                    }
                    if let Some(reason) = &record.reason {
                        m.insert("reason".into(), reason.clone().into());
                    }
                    if record.supplied {
                        m.insert("inputs_supplied".into(), true.into());
                    }
                    // Each iteration's loop variable values, and its loop
                    // output values once its boundary evaluated them.
                    let history: Vec<serde_json::Value> = record
                        .iterations
                        .iter()
                        .map(|it| {
                            let mut h = serde_json::Map::new();
                            if let Some(strand) = &it.iteration.strand_label {
                                h.insert("strand".into(), strand.clone().into());
                                h.insert("strand_index".into(), it.iteration.strand.into());
                            }
                            h.insert("iteration".into(), it.iteration.index.into());
                            if it.instances_omitted > 0 {
                                h.insert("instances_omitted".into(), it.instances_omitted.into());
                            }
                            if it.values_omitted {
                                h.insert("values_omitted".into(), true.into());
                            } else {
                                h.insert("variables".into(), values_json(&it.values));
                            }
                            if let Some(outputs) = &it.outputs {
                                h.insert("outputs".into(), values_json(outputs));
                            }
                            h.into()
                        })
                        .collect();
                    if !history.is_empty() {
                        m.insert("iteration_values".into(), history.into());
                    }
                    out.push(m.into());
                    for it in &record.iterations {
                        for (j, step) in it.iteration.steps.iter().enumerate() {
                            let name = it.iteration.instance_name(j).unwrap_or_default();
                            let mut m = step_json(&name, step, &it.records[j]);
                            m.insert("loop".into(), l.name.clone().into());
                            if let Some(strand) = &it.iteration.strand_label {
                                m.insert("strand".into(), strand.clone().into());
                                m.insert("strand_index".into(), it.iteration.strand.into());
                            }
                            m.insert("iteration".into(), it.iteration.index.into());
                            out.push(m.into());
                        }
                        if let Some((name, reason)) = &it.failed_instance {
                            let mut m = serde_json::json!({
                                "name": name,
                                "state": SimStepState::Failed.as_str(),
                                "task_count": null,
                                "reason": reason,
                                "loop": l.name,
                                "iteration": it.iteration.index,
                            });
                            if let Some(strand) = &it.iteration.strand_label {
                                m["strand"] = strand.clone().into();
                                m["strand_index"] = it.iteration.strand.into();
                            }
                            out.push(m);
                        }
                    }
                }
            }
        }
        out
    }

    /// The `job_outputs` map of `--output json|yaml`: each evaluated job
    /// output's value (`null` for no value).
    pub(super) fn job_outputs_json(&self) -> serde_json::Map<String, serde_json::Value> {
        self.job
            .outputs
            .iter()
            .flatten()
            .filter_map(|o| {
                let value = match o.evaluated.as_ref()? {
                    JobOutputValue::Value(v) => crate::common::expr_value_to_json(v),
                    JobOutputValue::Null => serde_json::Value::Null,
                };
                Some((o.declaration.name.clone(), value))
            })
            .collect()
    }

    /// The job outputs, as `name = value` lines, for the run's summary.
    pub(super) fn job_output_lines(&self) -> Vec<String> {
        self.job
            .outputs
            .iter()
            .flatten()
            .filter_map(|o| o.evaluated.as_ref().map(|v| job_output_line(o, v)))
            .collect()
    }

    /// Whether the supplied `--step-inputs` gave Step `idx`'s values.
    #[cfg(test)]
    fn supplied(&self, idx: usize) -> bool {
        self.records[idx].supplied
    }
}

fn waiting_on<T>(g: &GroupState<T>) -> Option<&Vec<String>> {
    match g {
        GroupState::Waiting { on } => Some(on),
        GroupState::Known(_) => None,
    }
}

/// `inputs from Step 'P' are incomplete because not all of its Tasks ran`.
fn incomplete(p: &str) -> String {
    format!("inputs from Step '{p}' are incomplete because not all of its Tasks ran")
}

/// `step`, its `Steps.*` inputs attached, with the `Steps.<P>.TaskFailed`
/// lists its table holds refused when its copies of them do not fit the
/// expression memory limit `max_eval_memory_bytes` together. The Session
/// keeps a copy of a Step's table for each Step Environment it enters, as
/// well as the Step's own, so each list is charged once per copy, at
/// `TASK_FAILED_FLAG_BYTES` a flag and 64 for the list, as the model
/// charges the one it builds (`job::task_failed_fits`). The lists are
/// charged in name order; a list whose copies do not fit with those before
/// it is refused, so an expression that reads it fails with why, and one
/// that only mentions it in a branch it does not take does not. A Step
/// without Step Environments holds one copy, which the model already
/// charged, so it is returned unchanged.
fn refuse_copied_task_failed(
    step: Step,
    max_eval_memory_bytes: Option<usize>,
) -> Result<Step, RunError> {
    let environments = step.step_environments.as_ref().map_or(0, Vec::len);
    if environments == 0 {
        return Ok(step);
    }
    let table = &step.resolved_symtab;
    let copies = environments as u128 + 1;
    let limit = max_eval_memory_bytes.unwrap_or(openjd_expr::DEFAULT_MEMORY_LIMIT) as u128;
    let mut lists: Vec<(String, u128)> = table
        .entries()
        .map_err(|e| internal(e.to_string()))?
        // A refused symbol's entry has no type, and is not a list.
        .filter_map(Result::ok)
        .filter(|e| e.name.starts_with("Steps.") && e.name.ends_with(".TaskFailed"))
        .filter_map(|e| {
            e.value
                .as_array()
                .map(|a| (e.name.to_string(), a.len() as u128))
        })
        .collect();
    lists.sort();
    let mut held = 0u128;
    let mut refused = Vec::new();
    for (name, flags) in lists {
        let needed = copies * (64 + flags * openjd_model::job::TASK_FAILED_FLAG_BYTES);
        if held + needed <= limit {
            held += needed;
            continue;
        }
        let environments_keep = if environments == 1 {
            "1 Step Environment, which keeps".to_string()
        } else {
            format!("{environments} Step Environments, each of which keeps")
        };
        let what = format!(
            "Step '{}' has {environments_keep} its own copy of the Step's inputs, so its {copies} copies of {name}, a list of {flags} flags, need {needed} bytes",
            step.name
        );
        refused.push((
            name,
            if held == 0 {
                format!("{what}, more than the expression memory limit of {limit} bytes; it is not built, and no expression can read it.")
            } else {
                format!("{what}, and with the {held} bytes of the copies of its other TaskFailed lists that is more than the expression memory limit of {limit} bytes; it is not built, and no expression can read it.")
            },
        ));
    }
    if refused.is_empty() {
        return Ok(step);
    }
    let mut symtab = table
        .to_symtab(openjd_expr::path_mapping::PathFormat::Posix)
        .map_err(internal)?;
    for (name, reason) in refused {
        symtab
            .set_refused(&name, reason)
            .map_err(|e| internal(e.to_string()))?;
    }
    let mut step = step;
    step.resolved_symtab = openjd_expr::SerializedSymbolTable::from_symtab(&symtab);
    Ok(step)
}

/// What [`prepare_bound`] gives: the bound Step, its [`Placement`], and its
/// [`TaskOutcomes`].
type PreparedStep = (Step, Option<Placement>, Option<Box<TaskOutcomes>>);

/// Bound `step` with its `Steps.*` inputs from `inputs` attached, how to
/// place its Actions' outputs, and, for a Step whose `onFailure` is
/// `CONTINUE`, what it records of its Actions.
fn prepare_bound(
    step: &Step,
    inputs: &StepInputs,
    explicit_tasks: bool,
    max_eval_memory_bytes: Option<usize>,
) -> Result<PreparedStep, RunError> {
    let step = if step.input_producers().is_empty() {
        step.clone()
    } else {
        // A value no expression could read (add_tasks_known_within) is
        // attached as a refused symbol: the action that reads it fails.
        let attached = openjd_model::attach_step_inputs(step, inputs).map_err(internal)?;
        refuse_copied_task_failed(attached, max_eval_memory_bytes)?
    };
    let chunked = step.parameter_space.as_ref().is_some_and(|space| {
        space
            .task_parameter_definitions
            .values()
            .any(|p| matches!(p, openjd_model::job::TaskParameter::ChunkInt { .. }))
    });
    let continues = step.on_failure == StepFailurePolicy::Continue;
    let fits = openjd_model::job::task_failed_fits(&step, max_eval_memory_bytes);
    let outcomes = if continues {
        Some(Box::new(TaskOutcomes::new(&step, explicit_tasks, fits)?))
    } else {
        None
    };
    let placement = match &step.parameter_space {
        _ if step.output_variables.is_none() => None,
        Some(_) if explicit_tasks => Some(Placement::Explicit(Vec::new())),
        // A chunked CONTINUE Step run from its parameter space places each
        // Task's outputs at the index the iterator gives it, over the
        // TaskFailed limit as within it: never by value, since another
        // parameter may repeat a value. It holds only the outputs that
        // arrived, as an Indexed placement does, and walks no failed chunk.
        Some(_) if continues && chunked => Some(Placement::ByOutcomes),
        Some(space) if chunked => Some(Placement::Indexed(Box::new(ChunkTaskIndex::new(space)?))),
        _ => Some(Placement::Sequential(0)),
    };
    Ok((step, placement, outcomes))
}

/// The result of advancing a pending Step or loop.
enum Advanced {
    /// A group failed: the Step or loop is failed.
    Failed,
    /// Its Tasks became known or it was skipped, which can make other
    /// Steps' inputs concrete.
    Opened,
    /// Anything else, including no change.
    Quiet,
}

/// `Job output <name> = <value> <unit>`, or `= null (no value)`.
fn job_output_line(output: &openjd_model::job::JobOutput, value: &JobOutputValue) -> String {
    let name = &output.declaration.name;
    match value {
        JobOutputValue::Value(v) => format!(
            "Job output {name} = {}",
            crate::common::with_unit(v, output.declaration.unit.as_deref())
        ),
        JobOutputValue::Null => format!("Job output {name} = null (no value)"),
    }
}

/// A placeholder value in a `--step-inputs` example.
#[derive(Debug)]
enum Placeholder {
    /// One value.
    Value(serde_json::Value),
    /// A list with this value once per Task, for this many Tasks (or once
    /// per strand of a loop with a `parameterSpace`).
    PerTask(serde_json::Value, u64),
}

/// The most values of a per-Task list a `--step-inputs` example writes out;
/// a longer list is written with its first values and `...`.
const EXAMPLE_LIST_LIMIT: u64 = 16;

/// A placeholder of type `ty` for a `--step-inputs` example.
fn placeholder(ty: openjd_model::types::JobParameterType) -> serde_json::Value {
    use openjd_model::types::JobParameterType as T;
    match ty {
        T::String => serde_json::Value::from(""),
        // A PATH value must be absolute on the host.
        T::Path => serde_json::Value::from(if cfg!(windows) { "C:\\path" } else { "/path" }),
        T::RangeExpr => serde_json::Value::from("1"),
        T::Int => serde_json::Value::from(0),
        T::Float => serde_json::Value::from(0.0),
        T::Bool => serde_json::Value::from(false),
        T::ListString | T::ListInt | T::ListFloat | T::ListPath | T::ListBool | T::ListListInt => {
            serde_json::Value::Array(Vec::new())
        }
        // A type added later: the user fills it in.
        _ => serde_json::Value::Null,
    }
}

/// `  --step-inputs '{"<key>": <placeholder>, ...}'`, with a note when a
/// per-Task list is too long to write out.
fn step_inputs_example(example: &IndexMap<String, Placeholder>) -> String {
    let mut truncated = false;
    let entries: Vec<String> = example
        .iter()
        .map(|(key, placeholder)| {
            let value = match placeholder {
                Placeholder::Value(v) => spaced_json(v),
                Placeholder::PerTask(v, n) => {
                    let shown = (*n).min(EXAMPLE_LIST_LIMIT) as usize;
                    let mut items = vec![v.to_string(); shown];
                    if *n > EXAMPLE_LIST_LIMIT {
                        truncated = true;
                        items.push("...".to_string());
                    }
                    format!("[{}]", items.join(", "))
                }
            };
            format!("{}: {value}", serde_json::Value::from(key.as_str()))
        })
        .collect();
    // Single-quoted for a POSIX shell: each ' in the JSON closes the quotes,
    // writes an escaped ', and opens them again.
    let json = format!("{{{}}}", entries.join(", ")).replace('\'', r"'\''");
    let mut text = format!("  --step-inputs '{json}'");
    if truncated {
        text.push_str(&format!(
            "\n(A list ending in ... needs one value per Task; only the first {EXAMPLE_LIST_LIMIT} are shown.)"
        ));
    }
    text
}

/// `value` as JSON with `, ` between list elements, as the placeholders
/// are written. An output value holds no JSON object (the collector refuses
/// one), so an object is written as serde writes it.
fn spaced_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(items) => {
            format!(
                "[{}]",
                items.iter().map(spaced_json).collect::<Vec<_>>().join(", ")
            )
        }
        v => v.to_string(),
    }
}

/// `n` `noun`s: `noun` when `n` is 1, `nouns` otherwise.
fn plural(n: u64, noun: &str) -> String {
    if n == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    }
}

/// The `Steps.<p>.Output.<V>` and `Steps.<p>.RawOutput.<V>` symbols `text`
/// names, each as written.
fn output_symbols_in(text: &str, p: &str) -> Vec<String> {
    let mut symbols = Vec::new();
    for member in ["Output", "RawOutput"] {
        let prefix = format!("Steps.{p}.{member}.");
        let mut rest = text;
        while let Some(at) = rest.find(&prefix) {
            // Not the tail of a longer name, such as Steps.Ap for Steps.p.
            let boundary = text.len() - rest.len() + at;
            let preceded = text[..boundary]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
            let after = &rest[at + prefix.len()..];
            let len = after
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            if !preceded && len > 0 {
                symbols.push(format!("{prefix}{}", &after[..len]));
            }
            rest = &after[len..];
        }
    }
    symbols
}

/// Loop `producer`'s outputs from `--step-inputs` values: each given in its
/// declared type, a single value under `LAST` and the whole list under
/// `APPEND`, checked as reported values are, each element of an `APPEND`
/// output separately. A `LAST` output may be `null` only when `nullable`
/// (its type is `T?`). For a loop with a `parameterSpace`, each is a list
/// over the strands of such values (one per strand, once the strands are
/// known), each checked so, and none `null`. Only the outputs given are
/// returned; the others stay unknown ([`LoopProducerState::Given`]).
fn supplied_loop_outputs(
    producer: &Loop,
    nullable: bool,
    given: &[(String, &serde_json::Value)],
) -> Result<IndexMap<String, ExprValue>, String> {
    if !producer.has_parameter_space {
        return supplied_strand_outputs(producer, nullable, given);
    }
    let strands = crate::common::strand_count(producer);
    let mut outputs = IndexMap::new();
    for (name, value) in given {
        let where_ = format!("Steps.{}.Output.{name}", producer.name);
        let decl = producer
            .output_variable(name)
            .ok_or_else(|| format!("{where_}: the loop declares no such output"))?;
        let serde_json::Value::Array(list) = value else {
            return Err(format!(
                "{where_}: the loop has a parameterSpace, so each of its outputs is a list over its strands; give a list"
            ));
        };
        // `StepInputs::add_loop_producer` refuses a list of another length
        // too, as a caller error; this is the user's message for it.
        if let Some(n) = strands.filter(|&n| n != list.len() as u64) {
            return Err(format!(
                "{where_}: the loop has {n} strand{}, but {} value{} given",
                if n == 1 { "" } else { "s" },
                list.len(),
                if list.len() == 1 { " was" } else { "s were" }
            ));
        }
        let mut elements = Vec::with_capacity(list.len());
        for (k, element) in list.iter().enumerate() {
            let mut one = supplied_strand_outputs(producer, false, &[(name.clone(), element)])
                .map_err(|e| format!("{e} (strand {k}, the value at index {k})"))?;
            elements.push(one.swap_remove(name).unwrap_or(ExprValue::Null));
        }
        let list = ExprValue::make_list(elements, decl.param_type.expr_type())
            .map_err(|e| format!("{where_}: {e}"))?;
        outputs.insert(name.clone(), list);
    }
    Ok(outputs)
}

/// [`supplied_loop_outputs`] for the values of one strand.
fn supplied_strand_outputs(
    producer: &Loop,
    nullable: bool,
    given: &[(String, &serde_json::Value)],
) -> Result<IndexMap<String, ExprValue>, String> {
    let declared = &producer.output_variables;
    let is_given = |name: &str| given.iter().any(|(n, _)| n == name);
    // A LAST output given as null (after zero iterations of a while loop, or
    // when the loop is skipped) is not reported to the collector, which
    // requires a LAST value.
    let nulls: Vec<&str> = given
        .iter()
        .filter(|(name, value)| {
            nullable
                && value.is_null()
                && producer
                    .output_variable(name)
                    .is_some_and(|o| o.collect != OutputCollectMode::Append)
        })
        .map(|(name, _)| name.as_str())
        .collect();
    let reported: Vec<openjd_model::job::OutputVariable> = declared
        .iter()
        .filter(|o| is_given(&o.name) && !nulls.contains(&o.name.as_str()))
        .cloned()
        .collect();
    let mut collector = openjd_model::outputs::OutputCollector::new(
        &reported,
        openjd_model::outputs::MIN_OUTPUT_BYTES_LIMIT,
        std::sync::Arc::new(openjd_expr::PathMapper::default()),
        openjd_expr::PathFormat::host(),
        None,
    )
    .map_err(|e| e.message().to_string())?;
    for (name, value) in given {
        if nulls.contains(&name.as_str()) {
            continue;
        }
        let where_ = format!("Steps.{}.Output.{name}", producer.name);
        let decl = producer
            .output_variable(name)
            .ok_or_else(|| format!("{where_}: the loop declares no such output"))?;
        match (decl.collect, value) {
            (OutputCollectMode::Append, serde_json::Value::Array(list)) => {
                for element in list {
                    collector
                        .accept(name, None, element.to_string().as_bytes(), false)
                        .map_err(|e| format!("{where_}: {}", e.message()))?;
                }
            }
            (OutputCollectMode::Append, _) => {
                return Err(format!(
                    "{where_}: an APPEND output must be given as a list"
                ))
            }
            (_, value) => {
                collector
                    .accept(name, None, value.to_string().as_bytes(), false)
                    .map_err(|e| format!("{where_}: {}", e.message()))?;
            }
        }
    }
    let mut finished = collector.finish().map_err(|e| e.message().to_string())?;
    let mut values = finished.swap_remove(&None).unwrap_or_default();
    let outputs = declared
        .iter()
        .filter(|o| is_given(&o.name))
        .map(|o| {
            let value = values.swap_remove(&o.name).unwrap_or(ExprValue::Null);
            (o.name.clone(), value)
        })
        .collect();
    Ok(outputs)
}

/// Each Task's outputs of `producer` from `--step-inputs` values, checked
/// as reported values are: a value per Task for a Step with a
/// `parameterSpace` (a JSON list with one element per Task), each element
/// of an `APPEND` output reported separately. Only the outputs given are
/// in each Task's map; the others stay unknown ([`ProducerState::Given`]).
fn supplied_task_outputs(
    producer: &Step,
    given: &[(String, &serde_json::Value)],
) -> Result<Vec<TaskOutputs>, String> {
    let declared: Vec<openjd_model::job::OutputVariable> = producer
        .output_variables
        .iter()
        .flatten()
        .filter(|v| given.iter().any(|(n, _)| *n == v.name))
        .cloned()
        .collect();
    let declared = declared.as_slice();
    let task_count = producer.tasks_known().ok_or("its Tasks are not known")?;
    let multi = producer.parameter_space.is_some();
    // Every list's length is checked before anything is allocated per Task,
    // so a wrong-length list for a very large producer is refused rather
    // than allocated for: once they match, the given lists hold a value per
    // Task already.
    let mut lists = Vec::with_capacity(given.len());
    for (name, value) in given {
        if multi {
            let list = value
                .as_array()
                .filter(|l| l.len() as u64 == task_count)
                .ok_or_else(|| {
                    format!(
                    "Steps.{}.Output.{name} must be a list with one value per Task ({task_count})",
                    producer.name
                )
                })?;
            lists.push((name.as_str(), list.iter().collect::<Vec<_>>()));
        } else {
            lists.push((name.as_str(), vec![*value]));
        }
    }
    let task_count = if multi { task_count as usize } else { 1 };
    let mut per_task: Vec<Vec<(&str, &serde_json::Value)>> = vec![Vec::new(); task_count];
    for (name, values) in lists {
        for (task, v) in per_task.iter_mut().zip(values) {
            task.push((name, v));
        }
    }
    let mut result = Vec::with_capacity(task_count);
    for (t, values) in per_task.into_iter().enumerate() {
        let mut collector = openjd_model::outputs::OutputCollector::new(
            declared,
            openjd_model::outputs::MIN_OUTPUT_BYTES_LIMIT,
            std::sync::Arc::new(openjd_expr::PathMapper::default()),
            openjd_expr::PathFormat::host(),
            None,
        )
        .map_err(|e| e.message().to_string())?;
        let where_ = |name: &str| {
            if multi {
                format!("Steps.{}.Output.{name}[{t}]", producer.name)
            } else {
                format!("Steps.{}.Output.{name}", producer.name)
            }
        };
        for (name, value) in values {
            let append = declared
                .iter()
                .find(|v| v.name == name)
                .is_some_and(|v| v.collect == openjd_model::types::OutputCollectMode::Append);
            let elements: Vec<&serde_json::Value> = match (append, value.as_array()) {
                (true, Some(list)) => list.iter().collect(),
                (true, None) => {
                    return Err(format!(
                        "{}: an APPEND output must be given as a list",
                        where_(name)
                    ))
                }
                (false, _) => vec![value],
            };
            for element in elements {
                collector
                    .accept(name, None, element.to_string().as_bytes(), false)
                    .map_err(|e| format!("{}: {}", where_(name), e.message()))?;
            }
        }
        let mut finished = collector.finish().map_err(|e| e.message().to_string())?;
        result.push(finished.swap_remove(&None).unwrap_or_default());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simulator(template: &str, steps_to_run: Option<&[usize]>) -> Simulator {
        simulator_with(template, steps_to_run, Default::default())
    }

    fn simulator_with(
        template: &str,
        steps_to_run: Option<&[usize]>,
        limits: openjd_model::CallerLimits,
    ) -> Simulator {
        let value = openjd_model::template::parse::document_string_to_object(
            template,
            openjd_model::template::parse::DocumentType::Yaml,
            &Default::default(),
        )
        .unwrap();
        let jt = openjd_model::template::parse::decode_job_template(
            value,
            Some(&["EXPR", "ENV_PARAMS", "CONTROL_FLOW"]),
            &Default::default(),
        )
        .unwrap();
        let params = openjd_model::preprocess_job_parameters(
            &jt,
            &Default::default(),
            &[],
            &openjd_model::PathParameterOptions {
                job_template_dir: "/",
                current_working_dir: "/",
                path_format: openjd_expr::PathFormat::Posix,
                allow_template_dir_walk_up: false,
                allow_uri_path_values: true,
            },
        )
        .unwrap();
        let vctx = jt.default_validation_context().with_caller_limits(limits);
        let job = openjd_model::create_job(&jt, &[], &params, &vctx).unwrap();
        let to_run: Vec<Node> = match steps_to_run {
            Some(steps) => steps.iter().map(|&i| Node::Step(i)).collect(),
            None => (0..job.steps.len())
                .map(Node::Step)
                .chain((0..job.loops.len()).map(Node::Loop))
                .collect(),
        };
        Simulator::new(jt, params, vctx, job, &to_run).unwrap()
    }

    const FAN_OUT: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
jobOutputDefinitions:
- name: Frames
  type: LIST[INT]
  value: "{{Steps.C.TaskParam.F}}"
steps:
- name: P
  outputVariables:
  - {name: N, type: INT}
  script: {actions: {onRun: {command: x}}}
- name: C
  dependencies: [{dependsOn: P}]
  parameterSpace:
    taskParameterDefinitions:
    - {name: F, type: INT, range: "{{range(Steps.P.Output.N)}}"}
  script: {actions: {onRun: {command: x}}}
"#;

    fn outputs(pairs: &[(&str, openjd_expr::ExprValue)]) -> ActionOutputs {
        let mut task = TaskOutputs::new();
        for (k, v) in pairs {
            task.insert(k.to_string(), v.clone());
        }
        let mut result = ActionOutputs::new();
        result.insert(None, task);
        result
    }

    #[test]
    fn producer_success_binds_consumer_and_evaluates_job_output() {
        let mut sim = simulator(FAN_OUT, None);
        assert_eq!(sim.records[1].state, SimStepState::Pending);
        assert!(!sim.settle().unwrap());
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("P runs")
        };
        sim.record_action(
            Slot::Top(0),
            None,
            None,
            Some(outputs(&[("N", openjd_expr::ExprValue::Int(3))])),
        )
        .unwrap();
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        assert!(!sim.settle().unwrap());
        assert_eq!(sim.records[1].state, SimStepState::Bound);
        assert_eq!(sim.job.steps[1].tasks_known(), Some(3));
        // The job output reads only C's TaskParam, concrete once its Tasks
        // are known, before C runs.
        assert_eq!(
            sim.job_outputs_json()["Frames"],
            serde_json::json!([0, 1, 2])
        );
        assert!(sim.not_evaluated().is_empty());
    }

    /// A read Step whose Tasks are known has its TaskParam lists built only
    /// when something that reads it needs them.
    #[test]
    fn task_param_lists_are_built_only_when_needed() {
        let template = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {name: I, type: INT, range: [1, 2]}
  outputVariables:
  - {name: V, type: INT}
  script: {actions: {onRun: {command: x}}}
- name: C
  dependencies: [{dependsOn: P}]
  script: {actions: {onRun: {command: "{{Steps.P.TaskParam.I}} {{Steps.P.Output.V}}"}}}
"#;
        let mut sim = simulator(template, None);
        assert!(sim.is_concrete("Steps.P.TaskParam.I"));
        assert!(!sim.is_concrete("Steps.P.Output.V"));
        assert_eq!(sim.inputs.get("Steps.P.TaskParam.I"), None);
        sim.ensure_for_step(1).unwrap();
        assert_eq!(
            sim.inputs
                .get("Steps.P.TaskParam.I")
                .map(|v| v.to_display_string()),
            Some("[1, 2]".to_string())
        );
    }

    /// A strand loop's `TaskParam` lists are built only when something that
    /// reads them needs them: a consumer of its outputs alone builds none,
    /// before or after the loop succeeds or `--step-inputs` gives them, and
    /// building them for a later reader keeps the outputs.
    #[test]
    fn a_strand_loops_task_param_lists_are_built_only_for_a_reader() {
        const STRANDS: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
jobOutputDefinitions:
- {name: J, type: INT, value: "{{len(Steps.L.Output.O)}}"}
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {name: T, type: INT, range: [1, 2]}
  loop:
    until: "true"
    maxIterations: 2
    steps:
    - name: B
      script: {actions: {onRun: {command: x}}}
  outputVariables:
  - {name: O, type: INT, collect: LAST, value: "{{Loop.Iteration}}"}
- name: C
  dependencies: [{dependsOn: L}]
  script: {actions: {onRun: {command: x, args: ["{{Steps.L.Output.O}}"]}}}
- name: D
  dependencies: [{dependsOn: C}, {dependsOn: L}]
  script: {actions: {onRun: {command: x, args: ["{{Steps.L.TaskParam.T}}"]}}}
"#;
        let mut sim = simulator(STRANDS, None);
        let lists = |sim: &Simulator| {
            sim.inputs
                .get("Steps.L.TaskParam.T")
                .map(|v| v.to_display_string())
        };
        assert_eq!(lists(&sim), None);
        assert!(sim.is_concrete("Steps.L.TaskParam.T"));
        sim.ensure_for_step(0).unwrap();
        assert_eq!(lists(&sim), None, "C reads only the outputs");
        let outputs: IndexMap<String, ExprValue> = [(
            "O".to_string(),
            ExprValue::make_list(
                vec![ExprValue::Int(0), ExprValue::Int(0)],
                openjd_expr::ExprType::INT,
            )
            .unwrap(),
        )]
        .into_iter()
        .collect();
        // Giving its outputs with --step-inputs builds no lists either.
        let mut given = simulator(STRANDS, None);
        let values = serde_json::json!({"Steps.L.Output.O": [0, 0]});
        given
            .give_step_inputs(Node::Step(0), values.as_object())
            .unwrap();
        assert_eq!(lists(&given), None, "--step-inputs adds only the outputs");
        assert_eq!(
            given
                .inputs
                .get("Steps.L.Output.O")
                .map(|v| v.to_display_string())
                .as_deref(),
            Some("[0, 0]")
        );
        sim.succeed_loop(0, 1, outputs, "until").unwrap();
        assert_eq!(lists(&sim), None, "succeeding adds only the outputs");
        sim.evaluate_job_outputs().unwrap();
        assert_eq!(lists(&sim), None, "job output J reads only the outputs");
        assert_eq!(sim.job_outputs_json().get("J"), Some(&serde_json::json!(2)));
        assert!(!sim.loop_records[0].task_params_built);
        let output = |sim: &Simulator| {
            sim.inputs
                .get("Steps.L.Output.O")
                .map(|v| v.to_display_string())
        };
        assert_eq!(output(&sim).as_deref(), Some("[0, 0]"));
        sim.ensure_for_step(1).unwrap();
        assert_eq!(lists(&sim).as_deref(), Some("[1, 2]"), "D reads them");
        assert_eq!(
            output(&sim).as_deref(),
            Some("[0, 0]"),
            "the outputs are kept"
        );
        assert!(sim.loop_records[0].task_params_built);
    }

    /// A loop builds a dependency's `TaskParam` lists only when its groups,
    /// boundary, or body Steps read them.
    #[test]
    fn a_loop_builds_task_param_lists_only_when_it_reads_them() {
        let template = |body_range: &str| {
            format!(
                r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {{name: I, type: INT, range: [1, 2]}}
  script: {{actions: {{onRun: {{command: x}}}}}}
- name: L
  dependencies: [{{dependsOn: P}}]
  loop:
    until: 'true'
    maxIterations: 1
    steps:
    - name: B
      parameterSpace:
        taskParameterDefinitions:
        - {{name: X, type: INT, range: "{body_range}"}}
      script: {{actions: {{onRun: {{command: x}}}}}}
"#
            )
        };
        let mut sim = simulator(&template("1-2"), None);
        sim.ensure_for_loop(0).unwrap();
        assert_eq!(sim.inputs.get("Steps.P.TaskParam.I"), None);
        let mut sim = simulator(&template("{{Steps.P.TaskParam.I}}"), None);
        sim.ensure_for_loop(0).unwrap();
        assert_eq!(
            sim.inputs
                .get("Steps.P.TaskParam.I")
                .map(|v| v.to_display_string()),
            Some("[1, 2]".to_string())
        );
    }

    /// A Step that reads only a producer's `Output` (here in a group, so it
    /// is pending) gets no `TaskParam` lists for it; one whose group reads
    /// its `TaskParam` does.
    #[test]
    fn task_param_lists_are_not_built_for_a_step_reading_only_outputs() {
        let template = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {name: I, type: INT, range: [1, 2]}
  outputVariables:
  - {name: V, type: INT}
  script: {actions: {onRun: {command: x}}}
- name: C
  dependencies: [{dependsOn: P}]
  enableIf: 'len(Steps.P.Output.V) > 0'
  script: {actions: {onRun: {command: x}}}
- name: T
  dependencies: [{dependsOn: P}]
  enableIf: 'len(Steps.P.Output.V) > len(Steps.P.TaskParam.I)'
  script: {actions: {onRun: {command: x}}}
"#;
        let mut sim = simulator(template, None);
        sim.ensure_for_step(1).unwrap();
        assert_eq!(sim.inputs.get("Steps.P.TaskParam.I"), None);
        sim.ensure_for_step(2).unwrap();
        assert_eq!(
            sim.inputs
                .get("Steps.P.TaskParam.I")
                .map(|v| v.to_display_string()),
            Some("[1, 2]".to_string())
        );
    }

    #[test]
    fn failed_producer_blocks_its_consumer() {
        let mut sim = simulator(FAN_OUT, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("P runs")
        };
        sim.finish_step(Slot::Top(0), true, false).unwrap();
        let Begin::NotRun = sim.begin_step(1, false).unwrap() else {
            panic!("C is blocked")
        };
        assert_eq!(sim.records[1].state, SimStepState::Blocked);
        assert_eq!(
            sim.records[1].reason.as_deref(),
            Some("its dependency 'P' failed")
        );
        assert_eq!(
            sim.not_evaluated(),
            [(
                "Frames".to_string(),
                vec!["Step 'C', which is blocked".to_string()]
            )]
        );
    }

    #[test]
    fn incomplete_producer_blocks_the_consumer_that_reads_it() {
        let template = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {name: I, type: INT, range: [1, 2]}
  outputVariables:
  - {name: N, type: INT}
  script: {actions: {onRun: {command: x}}}
- name: C
  dependencies: [{dependsOn: P}]
  script: {actions: {onRun: {command: "{{Steps.P.Output.N}}"}}}
"#;
        let mut sim = simulator(template, None);
        let Begin::Run(step) = sim.begin_step(0, false).unwrap() else {
            panic!("P runs")
        };
        let first =
            openjd_model::StepParameterSpaceIterator::new(step.parameter_space.as_ref().unwrap())
                .unwrap()
                .next()
                .unwrap();
        sim.record_action(
            Slot::Top(0),
            Some(&first),
            None,
            Some(outputs(&[("N", openjd_expr::ExprValue::Int(1))])),
        )
        .unwrap();
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        assert!(!sim.records[0].complete());
        let Begin::NotRun = sim.begin_step(1, false).unwrap() else {
            panic!("C is blocked")
        };
        assert_eq!(
            sim.records[1].reason.as_deref(),
            Some("inputs from Step 'P' are incomplete because not all of its Tasks ran")
        );
    }

    #[test]
    fn step_inputs_bind_a_step_run_alone() {
        let mut sim = simulator(FAN_OUT, Some(&[1]));
        let err = sim
            .give_step_inputs(Node::Step(1), None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Step 'C' reads Steps.* values of Steps this run does not run:\n  \
             Steps.P.Output.N (INT)\n\
             Give them with --step-inputs, or run Step 'C' with --run-dependencies. For example:\n  \
             --step-inputs '{\"Steps.P.Output.N\": 0}'"
        );
        let values: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"Steps.P.Output.N": "2"}"#).unwrap();
        sim.give_step_inputs(Node::Step(1), Some(&values)).unwrap();
        assert!(sim.supplied(0));
        assert!(!sim.settle().unwrap());
        assert_eq!(sim.job.steps[1].tasks_known(), Some(2));
    }

    #[test]
    fn output_symbols_in_finds_whole_symbols_of_one_producer() {
        assert_eq!(
            output_symbols_in(
                "Steps.p.Output.Y, (Steps.p.RawOutput.Z_1) Steps.pq.Output.X \
                 XSteps.p.Output.W Foo.Steps.p.Output.V _Steps.p.Output.U Steps.p.Output. \
                 Steps.p.TaskParam.I",
                "p"
            ),
            ["Steps.p.Output.Y", "Steps.p.RawOutput.Z_1"]
        );
    }

    #[test]
    fn step_inputs_are_checked_against_the_declared_type() {
        let mut sim = simulator(FAN_OUT, Some(&[1]));
        let values: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"Steps.P.Output.N": 1.5}"#).unwrap();
        let err = sim
            .give_step_inputs(Node::Step(1), Some(&values))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "--step-inputs: Step 'P': Steps.P.Output.N: Output variable 'N': value (float) \
             '1.5' does not convert to int: Cannot coerce float to int: 1.5 is not a whole number"
        );
        for (json, want) in [
            (
                r#"{"Steps.Q.Output.N": 1}"#,
                "--step-inputs: the Job has no Step 'Q'.",
            ),
            (
                r#"{"Steps.P.Output.M": 1}"#,
                "--step-inputs: Step 'P' declares no output variable 'M'.",
            ),
            (
                r#"{"Steps.P.TaskParam.I": [1]}"#,
                "--step-inputs: the Tasks of Step 'P' are known at Job creation, so 'Steps.P.TaskParam.I' comes from its parameter space; remove it.",
            ),
            (
                r#"{"Steps.P.Out.N": 1}"#,
                "--step-inputs: 'Steps.P.Out.N' is not a Steps.<Step>.Output.<Name> symbol.",
            ),
        ] {
            let values: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(json).unwrap();
            let mut sim = simulator(FAN_OUT, Some(&[1]));
            assert_eq!(sim.give_step_inputs(Node::Step(1), Some(&values)).unwrap_err().to_string(), want);
        }
    }

    #[test]
    fn early_group_failure_fails_the_step() {
        let template = FAN_OUT.replace(
            "range: \"{{range(Steps.P.Output.N)}}\"",
            "range: \"{{range(Steps.P.Output.N) if Steps.P.Output.N > 0 else fail('none')}}\"",
        );
        let mut sim = simulator(&template, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("P runs")
        };
        sim.record_action(
            Slot::Top(0),
            None,
            None,
            Some(outputs(&[("N", openjd_expr::ExprValue::Int(0))])),
        )
        .unwrap();
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        assert!(sim.settle().unwrap());
        assert_eq!(sim.records[1].state, SimStepState::Failed);
        let reason = sim.records[1].reason.clone().unwrap();
        assert_eq!(
            reason,
            "Step 'C' failed in its Task enumeration group:\n\
             Model validation error: 1 validation error for JobTemplate\n\
             steps[1] -> parameterSpace -> taskParameterDefinitions[0] -> range:\n\
             \tnone\n  \
             range(Steps.P.Output.N) if Steps.P.Output.N > 0 else fail('none')\n  \
             \x20                                                    ^~~~~~~~~~~~"
        );
        let Begin::NotRun = sim.begin_step(1, false).unwrap() else {
            panic!("a failed Step does not run")
        };
    }

    const LOOP: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  loop:
    variables:
    - {name: K, type: INT, initial: "{{2}}", next: "{{Loop.K - 1}}"}
    while: "Loop.K > 0"
    maxIterations: 5
    steps:
    - name: C
      dependencies: [{dependsOn: B}]
      script: {actions: {onRun: {command: x}}}
    - name: A
      script: {actions: {onRun: {command: x}}}
    - name: B
      dependencies: [{dependsOn: A}]
      script: {actions: {onRun: {command: x}}}
  outputVariables:
  - {name: Last, type: INT, collect: LAST, value: "{{Loop.K}}", minValue: 1}
  - {name: All, type: 'LIST[INT]', collect: APPEND, value: "{{Loop.K}}", maxLength: 2}
- name: D
  dependencies: [{dependsOn: L}]
  script: {actions: {onRun: {command: "{{Steps.L.Output.Last}}"}}}
"#;

    #[test]
    fn body_steps_run_in_dependency_order() {
        let sim = simulator(LOOP, None);
        // C depends on B, which depends on A.
        assert_eq!(sim.body_order(0).unwrap(), [1, 2, 0]);
        assert_eq!(sim.template_order, [Node::Loop(0), Node::Step(0)]);
        assert_eq!(sim.order, [Node::Loop(0), Node::Step(0)]);
    }

    #[test]
    fn instances_are_named_by_loop_iteration_and_body_step() {
        let mut sim = simulator(LOOP, None);
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        assert_eq!(sim.loop_records[0].state, SimStepState::Running);
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        assert_eq!(
            (0..3).map(|j| sim.instance_name(j)).collect::<Vec<_>>(),
            ["L[0].C", "L[0].A", "L[0].B"]
        );
    }

    #[test]
    fn supplied_loop_outputs_are_checked_against_their_declarations() {
        let sim = simulator(LOOP, None);
        let l = &sim.job.loops[0];
        let given = |json: &str| -> Result<IndexMap<String, ExprValue>, String> {
            let map: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(json).unwrap();
            let pairs: Vec<(String, &serde_json::Value)> =
                map.iter().map(|(k, v)| (k.clone(), v)).collect();
            supplied_loop_outputs(l, true, &pairs)
        };
        // A LAST output may be null, after zero iterations of a while loop.
        let outputs = given(r#"{"Last": null, "All": []}"#).unwrap();
        assert_eq!(outputs["Last"], ExprValue::Null);
        assert_eq!(outputs["All"].to_display_string(), "[]");
        let outputs = given(r#"{"Last": 3, "All": [1, 2]}"#).unwrap();
        assert_eq!(outputs["Last"], ExprValue::Int(3));
        assert_eq!(outputs["All"].to_display_string(), "[1, 2]");
        // Only the outputs given are returned; the others stay unknown.
        let outputs = given(r#"{"Last": 3}"#).unwrap();
        assert_eq!(outputs.keys().collect::<Vec<_>>(), ["Last"]);
        let outputs = given(r#"{"All": []}"#).unwrap();
        assert_eq!(outputs.keys().collect::<Vec<_>>(), ["All"]);
        for (json, want) in [
            (
                r#"{"Last": 0, "All": []}"#,
                "Steps.L.Output.Last: Output variable 'Last': value 0 is less than minimum 1",
            ),
            (
                r#"{"Last": 1, "All": [1, 2, 3]}"#,
                "Steps.L.Output.All: Output variable 'All': list length 3 exceeds maximum 2",
            ),
            (
                r#"{"Last": 1, "All": null}"#,
                "Steps.L.Output.All: an APPEND output must be given as a list",
            ),
        ] {
            assert_eq!(given(json).unwrap_err(), want, "{json}");
        }
    }

    #[test]
    fn iteration_outputs_are_the_last_value_and_the_appended_element() {
        let sim = simulator(LOOP, None);
        let mut so_far = IndexMap::new();
        so_far.insert("Last".to_string(), ExprValue::Int(1));
        so_far.insert(
            "All".to_string(),
            ExprValue::make_list(
                vec![ExprValue::Int(2), ExprValue::Int(1)],
                openjd_expr::ExprType::INT,
            )
            .unwrap(),
        );
        let values = iteration_outputs(&sim.job.loops[0], &so_far);
        assert_eq!(values["Last"], ExprValue::Int(1));
        assert_eq!(values["All"], ExprValue::Int(1));
    }

    #[test]
    fn a_dependency_of_a_loop_counts_as_read() {
        let sim = simulator(
            &LOOP
                .replace(
                    "- name: L\n  loop:",
                    "- name: L\n  dependencies: [{dependsOn: P}]\n  loop:",
                )
                .replace(
                    "steps:\n- name: L",
                    "steps:\n- name: P\n  script: {actions: {onRun: {command: x}}}\n- name: L",
                ),
            None,
        );
        assert!(sim.read.contains("P"));
        assert!(sim.read.contains("L"));
    }

    /// `A` has 2 Tasks, and each iteration's `B` has 3.
    const COUNTED: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: A
  parameterSpace:
    taskParameterDefinitions:
    - {name: I, type: INT, range: [1, 2]}
  script: {actions: {onRun: {command: x}}}
- name: L
  dependencies: [{dependsOn: A}]
  loop:
    until: "Loop.Iteration >= 4"
    maxIterations: 5
    steps:
    - name: B
      parameterSpace:
        taskParameterDefinitions:
        - {name: J, type: INT, range: [1, 2, 3]}
      script: {actions: {onRun: {command: x}}}
    - name: R
      dependencies: [{dependsOn: B}]
      script: {actions: {onRun: {command: x}}}
"#;

    /// Run the iteration in progress of loop 0: every instance succeeds with
    /// all of its Tasks and no outputs.
    fn run_iteration(sim: &mut Simulator) {
        for j in sim.body_order(0).unwrap() {
            let Begin::Run(_) = sim.begin_instance(j).unwrap() else {
                panic!("instance {j} runs")
            };
            sim.finish_step(Slot::Body(j), false, true).unwrap();
            assert_eq!(sim.settle_iteration().unwrap(), None);
        }
    }

    /// The iteration boundary runs after the instances' symbol tables are
    /// dropped: nothing reads them once every instance has ended, and the
    /// loop memory limit's check at the boundary counts only the loop's
    /// values.
    #[test]
    fn an_ended_iteration_drops_its_instances_tables_before_the_boundary() {
        // The body Steps read `Loop.Iteration`, so their tables are not empty
        // until they are dropped.
        let (top, body) = COUNTED.split_once("  loop:").unwrap();
        let template = format!(
            "{top}  loop:{}",
            body.replace("command: x", "command: \"{{Loop.Iteration}}\"")
        );
        let mut sim = simulator_with(&template, None, openjd_model::CallerLimits::default());
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("A runs")
        };
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        let tables = |sim: &Simulator| -> Vec<bool> {
            sim.loop_records[0].iterations[0]
                .iteration
                .steps
                .iter()
                .map(|s| {
                    s.resolved_symtab
                        .as_value()
                        .as_array()
                        .is_some_and(|a| !a.is_empty())
                })
                .collect()
        };
        assert_eq!(tables(&sim), [true, true]);
        run_iteration(&mut sim);
        assert_eq!(tables(&sim), [true, true]);
        assert_eq!(sim.end_iteration(0).unwrap(), IterationEnd::Continue);
        assert_eq!(tables(&sim), [false, false]);
    }

    /// Plan A19: `max_task_count` counts the Tasks of every Step and of every
    /// earlier iteration's instances. With a limit of 12, iterations 0 (2 +
    /// 3 + 1 Tasks) and 1 (10 in all) fit, and iteration 2's `B` would bring
    /// the total to 13.
    #[test]
    fn the_task_count_limit_counts_every_iteration() {
        let limits = openjd_model::CallerLimits {
            max_task_count: Some(12),
            ..Default::default()
        };
        let mut sim = simulator_with(COUNTED, None, limits);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("A runs")
        };
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        for n in 0..2 {
            assert_eq!(sim.start_next_iteration(0).unwrap(), None, "iteration {n}");
            run_iteration(&mut sim);
            assert_eq!(sim.end_iteration(0).unwrap(), IterationEnd::Continue);
        }
        assert_eq!(sim.committed_task_count(None), 2 + 2 * 4);
        assert_eq!(
            sim.start_next_iteration(0).unwrap(),
            Some(IterationEnd::Failed)
        );
        assert_eq!(sim.loop_records[0].state, SimStepState::Failed);
        let reason = sim.loop_records[0].reason.clone().unwrap();
        assert!(
            reason.starts_with("Step 'L[2].B' failed in its Task enumeration group:"),
            "{reason}"
        );
    }

    /// Ended iterations keep their loop values and Task outputs only within
    /// the loop value limit, from the first iteration on: once one does not
    /// fit, none later is kept, the last included once the run finishes.
    /// They drop their instances' parameter spaces, resolved symbol tables
    /// and placements, keeping each one's Task count; the iteration in
    /// progress keeps them.
    #[test]
    fn ended_iterations_keep_their_values_within_the_limit() {
        const HIST: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  loop:
    while: "Loop.Iteration < 5"
    maxIterations: 10
    variables:
    - {name: S, type: STRING, initial: "{{'x' * 40}}", next: "{{'x' if Loop.Iteration == 1 else Loop.S}}"}
    steps:
    - name: B
      parameterSpace:
        taskParameterDefinitions: [{name: F, type: INT, range: [1, 2]}]
      outputVariables: [{name: V, type: INT}]
      script: {actions: {onRun: {command: x}}}
"#;
        // Each iteration's `S` counts 1 + 64 + 40 bytes as EXPR counts
        // memory, plus 32 for its JSON value (iteration 2's 1 + 64 + 1 + 32),
        // and each instance's two outputs `V` of `1` 1 + 64 + 32 each.
        let (values, outputs) = (1 + 64 + 40 + 32, 2 * (1 + 64 + 32));
        let b = instance_bytes("B");
        let limits = openjd_model::CallerLimits {
            max_loop_value_bytes: Some(2 * (values + b + outputs)),
            ..Default::default()
        };
        let mut sim = simulator_with(HIST, None, limits);
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        let run = |sim: &mut Simulator| {
            let Begin::Run(step) = sim.begin_instance(0).unwrap() else {
                panic!("B runs")
            };
            for f in 1..=2 {
                let set: openjd_model::types::TaskParameterSet = [(
                    "F".to_string(),
                    openjd_model::types::TaskParameterValue {
                        param_type: openjd_model::types::TaskParameterType::Int,
                        value: ExprValue::Int(f),
                    },
                )]
                .into_iter()
                .collect();
                let outputs: TaskOutputs = [("V".to_string(), ExprValue::Int(1))].into();
                sim.record_action(
                    Slot::Body(0),
                    Some(&set),
                    None,
                    Some([(None, outputs)].into_iter().collect()),
                )
                .unwrap();
            }
            assert!(step.tasks_known() == Some(2));
            sim.finish_step(Slot::Body(0), false, true).unwrap();
            assert_eq!(sim.settle_iteration().unwrap(), None);
        };
        for _ in 0..4 {
            assert_eq!(sim.start_next_iteration(0).unwrap(), None);
            run(&mut sim);
            assert_eq!(sim.end_iteration(0).unwrap(), IterationEnd::Continue);
        }
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        {
            let its = &sim.loop_records[0].iterations;
            // Iterations 0 and 1 fill the budget; iteration 2's 98 + 194
            // does not fit, and nothing later is kept.
            let omitted: Vec<bool> = its.iter().map(|it| it.values_omitted).collect();
            assert_eq!(omitted, [false, false, true, true, false]);
            // Past the budget an iteration keeps none of its instances.
            let instances: Vec<usize> = its.iter().map(|it| it.instances_omitted).collect();
            assert_eq!(instances, [0, 0, 1, 1, 0]);
            assert!(its[2].records.is_empty() && its[2].iteration.steps.is_empty());
            let outputs: Vec<Option<bool>> = its
                .iter()
                .map(|it| {
                    it.records
                        .first()
                        .and_then(|r| r.ended.as_ref().map(|e| e.outputs_omitted))
                })
                .collect();
            assert_eq!(outputs, [Some(false), Some(false), None, None, None]);
            assert!(its[2].values.is_empty() && its[2].outputs.is_none());
            assert_eq!(its[0].values["S"], ExprValue::String("x".repeat(40)));
            for it in &its[..2] {
                let step = &it.iteration.steps[0];
                assert!(
                    step.resolved_symtab
                        .as_value()
                        .as_array()
                        .is_some_and(Vec::is_empty)
                        && step.parameter_space.is_none()
                );
                assert_eq!(step.name, "B");
                assert_eq!(step.output_variables.as_deref(), Some(&[][..]));
                assert!(it.records[0].placement.is_none());
                assert_eq!(it.records[0].tasks(step), Some(2));
            }
            assert!(!its[4].values.is_empty());
            // The running iteration's instance is not reduced.
            assert!(its[4].iteration.steps[0].parameter_space.is_some());
        }
        assert_eq!(sim.history_bytes, 2 * (values + b + outputs));
        assert!(sim.history_full);
        // The Task count limit still counts the ended instances' Tasks.
        assert_eq!(sim.committed_task_count(None), 5 * 2);
        // The result reports what was dropped.
        let steps = sim.steps_json();
        assert_eq!(
            steps[0]["iteration_values"][2],
            serde_json::json!({"iteration": 2, "instances_omitted": 1, "values_omitted": true})
        );
        assert_eq!(
            steps[0]["iteration_values"][3],
            serde_json::json!({"iteration": 3, "instances_omitted": 1, "values_omitted": true})
        );
        // Iterations 0, 1 and 4 list their instance.
        assert_eq!(steps[3]["name"], "L[4].B");
        assert_eq!(steps[1]["outputs"], serde_json::json!([{"V": 1}, {"V": 1}]));
        // The last iteration is compacted once the loop stops, once; not
        // while it runs.
        sim.end_loop(0);
        assert!(!sim.loop_records[0].iterations[4].compacted);
        sim.running = None;
        sim.end_loop(0);
        sim.end_loop(0);
        assert!(sim.loop_records[0].iterations[4].values_omitted);
        assert_eq!(sim.history_bytes, 2 * (values + b + outputs));
    }

    /// The history budget counts each value's memory as EXPR counts it plus
    /// a JSON value per scalar, so a `bool` list, 1 byte per element in
    /// EXPR's count, is charged for the tree `--output json` builds.
    #[test]
    fn history_bytes_count_a_json_value_per_scalar() {
        let json = std::mem::size_of::<serde_json::Value>();
        let bools =
            ExprValue::make_list(vec![ExprValue::Bool(true); 3], openjd_expr::ExprType::BOOL)
                .unwrap();
        let nested = ExprValue::make_list(
            vec![bools.clone(), bools.clone()],
            openjd_expr::ExprType::list(openjd_expr::ExprType::BOOL).unwrap(),
        )
        .unwrap();
        let one = |name: &str, v: &ExprValue| -> IndexMap<String, ExprValue> {
            [(name.to_string(), v.clone())].into_iter().collect()
        };
        // Each map holds a copy, whose memory is measured.
        let check = |name: &str, v: &ExprValue, scalars: usize| {
            let values = one(name, v);
            assert_eq!(
                values_bytes(&values),
                1 + values[name].memory_size() + scalars * json,
                "{name}"
            );
        };
        check("B", &bools, 4);
        check("N", &nested, 1 + 2 * 4);
        check("S", &ExprValue::String("abc".into()), 1);
        // A float list's spellings count too.
        let spelled = ExprValue::make_list(
            vec![
                ExprValue::Float(
                    openjd_expr::value::Float64::with_str(1.5, "1.500".into()).unwrap()
                );
                2
            ],
            openjd_expr::ExprType::FLOAT,
        )
        .unwrap();
        let values = one("F", &spelled);
        assert_eq!(
            values_bytes(&values),
            1 + values["F"].memory_size() + 2 * 5 + 3 * json
        );
    }

    /// An ended iteration's instance keeps only its name, whether it
    /// declares outputs and whether it was skipped: its description,
    /// script, Environments, Environment parameter values, dependencies and
    /// path inputs are dropped.
    #[test]
    fn reduce_to_name_drops_everything_else() {
        const FULL: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
jobEnvironments:
- name: JE
  activation: ON_REQUEST
  envParameterDefinitions: [{name: N, type: INT}]
  variables: {X: x}
steps:
- name: A
  outputVariables: [{name: P, type: PATH}]
  script: {actions: {onRun: {command: x}}}
- name: L
  dependencies: [{dependsOn: A}]
  loop:
    until: "true"
    maxIterations: 1
    steps:
    - name: B
      description: d
      dependencies: [{environment: JE, parameters: {N: "{{1}}"}}]
      hostRequirements:
        amounts: [{name: amount.worker.vcpu, min: 1}]
        attributes: [{name: custom:attr.gone, anyOf: "{{null}}"}]
      stepEnvironments: [{name: SE, variables: {Y: y}}]
      outputVariables: [{name: V, type: INT}]
      script:
        let: ["k = 1"]
        actions: {onRun: {command: x, args: ["{{Steps.A.RawOutput.P}}"], timeout: 5, cancelation: {mode: TERMINATE}}}
        embeddedFiles: [{name: F, type: TEXT, data: d}]
"#;
        let mut sim = simulator(FULL, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("A runs")
        };
        let outputs: TaskOutputs = [("P".to_string(), ExprValue::String("/p".into()))].into();
        sim.record_action(
            Slot::Top(0),
            None,
            None,
            Some([(None, outputs)].into_iter().collect()),
        )
        .unwrap();
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        let mut b = sim.loop_records[0].iterations[0].iteration.steps[0].clone();
        // A body Step's own fields that start_iteration leaves unset here.
        b.dependencies = Some(vec![openjd_model::job::StepDependency {
            depends_on: "X".into(),
        }]);
        b.path_inputs = vec![openjd_model::job::PathInput {
            symbol: "Steps.A.RawOutput.P".into(),
            ty: openjd_expr::ExprType::PATH,
        }];
        // The Steps.* value attach_step_inputs would add, so that the table
        // is not empty before the reduction.
        b.resolved_symtab = openjd_expr::SerializedSymbolTable::from_value(serde_json::json!([
            {"name": "Steps.A.RawOutput.P", "type": "string", "value": "/p"}
        ]));
        assert!(b.description.is_some() && b.script.let_bindings.is_some());
        assert!(b.script.embedded_files.is_some() && b.script.actions.on_run.args.is_some());
        assert!(b.script.actions.on_run.timeout.is_some());
        assert!(b.script.actions.on_run.cancelation.is_some());
        assert!(b.step_environments.is_some() && b.host_requirements.is_some());
        assert!(b.dependencies.is_some() && b.environment_parameters.is_some());
        assert!(!b.path_inputs.is_empty());
        assert!(b.environment_statuses.is_some() && !b.discarded_host_requirements.is_empty());
        reduce_to_name(&mut b);
        assert_eq!(b.name, "B");
        assert_eq!(b.output_variables.as_deref(), Some(&[][..]));
        assert_eq!(b.binding, StepBinding::Bound);
        assert!(b.description.is_none() && b.script.let_bindings.is_none());
        assert!(b.script.embedded_files.is_none() && b.script.actions.on_run.args.is_none());
        assert!(b.script.actions.on_run.timeout.is_none());
        assert!(b.script.actions.on_run.cancelation.is_none());
        assert_eq!(b.script.actions.on_run.command.raw(), "");
        assert!(b.step_environments.is_none() && b.host_requirements.is_none());
        assert!(b.dependencies.is_none() && b.environment_parameters.is_none());
        assert!(b.path_inputs.is_empty());
        assert!(
            b.parameter_space.is_none()
                && b.resolved_symtab
                    .as_value()
                    .as_array()
                    .is_some_and(Vec::is_empty)
        );
        assert!(b.environment_statuses.is_none() && b.discarded_host_requirements.is_empty());
        // A skipped instance stays skipped.
        b.binding = StepBinding::Skipped;
        reduce_to_name(&mut b);
        assert_eq!(b.binding, StepBinding::Skipped);
    }

    /// An instance whose entry fits the history budget but whose Task
    /// outputs do not drops them and says so; an iteration whose instances
    /// do not fit counts all of them in `instances_omitted`; and an
    /// instance's entry counts what it holds: its `Step`, record, name and
    /// result entry.
    #[test]
    fn instance_outputs_and_entries_past_the_budget_are_dropped() {
        assert_eq!(
            instance_bytes("B"),
            std::mem::size_of::<Step>()
                + std::mem::size_of::<StepRecord>()
                + 2
                + 8 * std::mem::size_of::<serde_json::Value>()
        );
        assert!(instance_bytes("B") > 1000, "{}", instance_bytes("B"));
        assert_eq!(instance_bytes("Bcd"), instance_bytes("B") + 2 * 2);
        const TWO: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  loop:
    while: "Loop.Iteration < 3"
    maxIterations: 10
    steps:
    - name: B
      parameterSpace:
        taskParameterDefinitions: [{name: F, type: INT, range: [1, 2]}]
      outputVariables: [{name: V, type: STRING}]
      script: {actions: {onRun: {command: x}}}
    - name: C
      script: {actions: {onRun: {command: x}}}
"#;
        let outputs = |n: usize| 2 * (1 + std::mem::size_of::<ExprValue>() + n + 32);
        let entries = instance_bytes("B") + instance_bytes("C");
        // Iteration 0's entries and outputs fit; iteration 1's entries fit,
        // its 200-character outputs do not; iteration 2 keeps no instance.
        let limits = openjd_model::CallerLimits {
            max_loop_value_bytes: Some(entries + outputs(10) + entries + 1),
            ..Default::default()
        };
        let mut sim = simulator_with(TWO, None, limits);
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        for n in 0..3 {
            assert_eq!(sim.start_next_iteration(0).unwrap(), None);
            let Begin::Run(_) = sim.begin_instance(0).unwrap() else {
                panic!("B runs")
            };
            let len = if n == 0 { 10 } else { 200 };
            for f in 1..=2 {
                let set: openjd_model::types::TaskParameterSet = [(
                    "F".to_string(),
                    openjd_model::types::TaskParameterValue {
                        param_type: openjd_model::types::TaskParameterType::Int,
                        value: ExprValue::Int(f),
                    },
                )]
                .into_iter()
                .collect();
                let outputs: TaskOutputs =
                    [("V".to_string(), ExprValue::String("x".repeat(len)))].into();
                sim.record_action(
                    Slot::Body(0),
                    Some(&set),
                    None,
                    Some([(None, outputs)].into_iter().collect()),
                )
                .unwrap();
            }
            sim.finish_step(Slot::Body(0), false, true).unwrap();
            let Begin::Run(_) = sim.begin_instance(1).unwrap() else {
                panic!("C runs")
            };
            sim.finish_step(Slot::Body(1), false, true).unwrap();
            let _ = sim.end_iteration(0).unwrap();
        }
        sim.end_loop(0);
        let its = &sim.loop_records[0].iterations;
        let b = |n: usize| its[n].records.first().and_then(|r| r.ended.as_ref());
        assert!(b(0).is_some_and(|e| !e.outputs_omitted));
        assert!(!its[0].records[0].task_outputs.is_empty());
        assert!(b(1).is_some_and(|e| e.outputs_omitted));
        // C has no outputs, so none are omitted, though the budget is full.
        assert!(its[1].records[1]
            .ended
            .as_ref()
            .is_some_and(|e| !e.outputs_omitted));
        assert!(its[1].records[0].task_outputs.is_empty());
        assert!(its[1].records[0].unplaced.is_empty());
        assert_eq!(its[2].instances_omitted, 2);
        let steps = sim.steps_json();
        let b1 = steps.iter().find(|e| e["name"] == "L[1].B").unwrap();
        assert_eq!(b1["outputs_omitted"], true);
        assert!(b1.get("outputs").is_none());
    }

    /// Loop output values count toward the history budget with the loop
    /// variables, and compacting an iteration twice counts it once.
    #[test]
    fn loop_outputs_count_and_an_iteration_is_compacted_once() {
        const OUTS: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  loop:
    while: "Loop.Iteration < 2"
    maxIterations: 10
    variables:
    - {name: S, type: STRING, initial: "{{'x' * 40}}", next: "{{Loop.S}}"}
    steps:
    - name: B
      script: {actions: {onRun: {command: x}}}
  outputVariables:
  - {name: O, type: STRING, collect: LAST, value: "{{Loop.S}}"}
"#;
        let mut sim = simulator(OUTS, None);
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        run_iteration(&mut sim);
        assert_eq!(sim.end_iteration(0).unwrap(), IterationEnd::Continue);
        sim.compact_last_iteration(0);
        // `S` and `O` of 40 characters: 1 + 64 + 40 + 32 each, and the
        // instance's entry.
        let one = 2 * (1 + 64 + 40 + 32) + instance_bytes("B");
        assert_eq!(sim.history_bytes, one);
        // Again: nothing more is counted.
        sim.compact_last_iteration(0);
        assert_eq!(sim.history_bytes, one);
    }

    /// The two copies of the rule that a strand loop's output is one value
    /// per strand, and never `null`, agree: `--step-inputs`
    /// (`supplied_loop_outputs`) and the model (`add_loop_producer`) refuse
    /// the same shapes and accept the same one.
    #[test]
    fn step_inputs_and_the_model_take_the_same_strand_output_shapes() {
        const STRANDS: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {name: T, type: INT, range: [1, 2]}
  loop:
    until: "true"
    maxIterations: 2
    steps:
    - name: B
      script: {actions: {onRun: {command: x}}}
  outputVariables:
  - {name: H, type: "LIST[INT]", collect: APPEND, value: "{{Loop.Iteration}}"}
"#;
        let sim = simulator_with(STRANDS, None, Default::default());
        let l = &sim.job.loops[0];
        let int_lists = |lists: &[&[i64]]| {
            ExprValue::make_list(
                lists
                    .iter()
                    .map(|v| {
                        ExprValue::make_list(
                            v.iter().map(|i| ExprValue::Int(*i)).collect(),
                            openjd_expr::ExprType::INT,
                        )
                        .unwrap()
                    })
                    .collect(),
                openjd_expr::ExprType::list(openjd_expr::ExprType::INT).unwrap(),
            )
            .unwrap()
        };
        let cases: [(serde_json::Value, Option<ExprValue>); 4] = [
            (serde_json::json!([[1]]), Some(int_lists(&[&[1]]))),
            (
                serde_json::json!([[1], [], [2]]),
                Some(int_lists(&[&[1], &[], &[2]])),
            ),
            (serde_json::json!(null), Some(ExprValue::Null)),
            (serde_json::json!([[1], []]), None),
        ];
        for (given, model_value) in cases {
            let cli = supplied_loop_outputs(l, false, &[("H".to_string(), &given)]);
            let value = model_value
                .clone()
                .unwrap_or_else(|| cli.clone().unwrap()["H"].clone());
            let outputs: IndexMap<String, ExprValue> =
                [("H".to_string(), value)].into_iter().collect();
            let model = StepInputs::new()
                .add_loop_producer(l, LoopProducerState::Given { outputs: &outputs });
            assert_eq!(
                cli.is_ok(),
                model.is_ok(),
                "{given}: --step-inputs {cli:?}, model {model:?}"
            );
            assert_eq!(cli.is_ok(), model_value.is_none(), "{given}");
        }
    }

    /// A strand that ends with zero iterations is charged to the history
    /// budget as one that ran is.
    #[test]
    fn a_zero_iteration_strand_is_charged_to_the_history_budget() {
        const STRANDS: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {name: T, type: INT, range: [0, 0, 0]}
  loop:
    while: "Loop.Iteration < Loop.Param.T"
    maxIterations: 10
    steps:
    - name: B
      script: {actions: {onRun: {command: x}}}
"#;
        let strand = usize::try_from(openjd_model::job::strand_charge(1, 0, 0)).unwrap();
        let mut sim = simulator_with(STRANDS, None, Default::default());
        let LoopBegin::NotRun = sim.begin_loop(0).unwrap() else {
            panic!("L ends without iterations")
        };
        assert_eq!(sim.loop_records[0].state, SimStepState::Succeeded);
        assert_eq!(sim.history_bytes, 3 * strand);
    }

    /// In a loop with a `parameterSpace`, whose iterations over every strand
    /// `maxIterations` does not bound, an iteration that keeps nothing past
    /// the history budget is dropped and counted, so the run holds nothing
    /// for it; each ended strand is charged `strand_charge(1, 0, 0)`.
    #[test]
    fn strand_iterations_past_the_history_budget_are_dropped_and_counted() {
        const STRANDS: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  parameterSpace:
    taskParameterDefinitions:
    - {name: T, type: INT, range: [1, 2, 3]}
  loop:
    until: "Loop.Iteration >= 1"
    maxIterations: 10
    steps:
    - name: B
      script: {actions: {onRun: {command: x}}}
"#;
        let strand = usize::try_from(openjd_model::job::strand_charge(1, 0, 0)).unwrap();
        // An iteration's one instance, named `L[T=<n>][<i>].B` with its
        // strand's label `T=<n>`, and the label twice for the iteration.
        let iteration = instance_bytes("L[T=1][0].B") + 3 * "T=1".len();
        // Strand 0's two iterations and its strand fit; of strand 1's first
        // iteration only its values (none, 0 bytes) do, and every later
        // iteration keeps nothing.
        let limits = openjd_model::CallerLimits {
            max_loop_value_bytes: Some(2 * iteration + strand + iteration - 1),
            ..Default::default()
        };
        let mut sim = simulator_with(STRANDS, None, limits);
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        let mut ends = Vec::new();
        loop {
            assert_eq!(sim.start_next_iteration(0).unwrap(), None);
            run_iteration(&mut sim);
            let end = sim.end_iteration(0).unwrap();
            ends.push(end);
            if end != IterationEnd::Continue {
                break;
            }
        }
        sim.end_loop(0);
        assert_eq!(ends.len(), 6);
        assert_eq!(ends[5], IterationEnd::Succeeded);
        let record = &sim.loop_records[0];
        let kept: Vec<(Option<&str>, u32)> = record
            .iterations
            .iter()
            .map(|it| (it.iteration.strand_label.as_deref(), it.iteration.index))
            .collect();
        assert_eq!(kept, [(Some("T=1"), 0), (Some("T=1"), 1), (Some("T=2"), 0)]);
        assert_eq!(record.iterations[2].instances_omitted, 1);
        assert_eq!(record.iterations_omitted, 3);
        assert!(sim.history_full);
        let json = sim.steps_json();
        assert_eq!(json[0]["iterations"], 6);
        assert_eq!(json[0]["iterations_omitted"], 3);
    }

    /// Once one item does not fit the history budget, nothing later is
    /// kept, even a smaller one that would; and an instance with no outputs
    /// is never marked `outputs_omitted`.
    #[test]
    fn nothing_is_kept_after_the_first_item_that_does_not_fit() {
        const SIZES: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: L
  loop:
    while: "Loop.Iteration < 4"
    maxIterations: 10
    variables:
    - {name: S, type: STRING, initial: "{{'x' * 40}}", next: "{{'x' * 200 if Loop.Iteration == 1 else 'x'}}"}
    steps:
    - name: B
      script: {actions: {onRun: {command: x}}}
"#;
        // `S` (each iteration's `next` reads the iteration it ends) counts
        // 1 + 64 + 40 + 32 bytes in iteration 0, 1 + 64 + 1 + 32 in 1 and
        // 3, and 1 + 64 + 200 + 32 in 2: with a budget of 333, 2 does not
        // fit after 0 and 1 (235 + 297), and 3 would (235 + 98), but is not
        // kept.
        let b = instance_bytes("B");
        let limits = openjd_model::CallerLimits {
            max_loop_value_bytes: Some(333 + 2 * b),
            ..Default::default()
        };
        let mut sim = simulator_with(SIZES, None, limits);
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        for _ in 0..4 {
            assert_eq!(sim.start_next_iteration(0).unwrap(), None);
            run_iteration(&mut sim);
            let _ = sim.end_iteration(0).unwrap();
        }
        sim.end_loop(0);
        let its = &sim.loop_records[0].iterations;
        let omitted: Vec<bool> = its.iter().map(|it| it.values_omitted).collect();
        assert_eq!(omitted, [false, false, true, true]);
        let instances: Vec<usize> = its.iter().map(|it| it.instances_omitted).collect();
        assert_eq!(instances, [0, 0, 1, 1]);
        assert!(its
            .iter()
            .flat_map(|it| &it.records)
            .all(|r| r.ended.as_ref().is_some_and(|e| !e.outputs_omitted)));
        assert_eq!(
            sim.history_bytes,
            (1 + 64 + 40 + 32) + (1 + 64 + 1 + 32) + 2 * b
        );
    }

    /// Excluding a body Step instance from the count leaves out only that
    /// instance of the iteration in progress, not the same Step's instances
    /// of earlier iterations.
    #[test]
    fn excluding_an_instance_leaves_out_only_the_iteration_in_progress() {
        let mut sim = simulator(COUNTED, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("A runs")
        };
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        for _ in 0..2 {
            assert_eq!(sim.start_next_iteration(0).unwrap(), None);
            run_iteration(&mut sim);
            assert_eq!(sim.end_iteration(0).unwrap(), IterationEnd::Continue);
        }
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        // A's 2 Tasks, and B's 3 and R's 1 in each of iterations 0 to 2.
        assert_eq!(sim.committed_task_count(None), 2 + 3 * 4);
        assert_eq!(sim.committed_task_count(Some(Slot::Body(0))), 2 + 3 * 4 - 3);
        assert_eq!(sim.committed_task_count(Some(Slot::Body(1))), 2 + 3 * 4 - 1);
        assert_eq!(sim.committed_task_count(Some(Slot::Top(0))), 3 * 4);
    }

    /// A loop stopped while it runs (the run interrupted between actions)
    /// fails with the reason given and is no longer running; stopping one
    /// that has already ended keeps its state.
    #[test]
    fn stopping_a_running_loop_fails_it() {
        let mut sim = simulator(COUNTED, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("A runs")
        };
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        assert!(!sim.is_running(0));
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        assert!(sim.is_running(0));
        sim.stop_loop(0, "the run stopped before its iteration completed");
        assert!(!sim.is_running(0));
        assert_eq!(sim.loop_records[0].state, SimStepState::Failed);
        assert_eq!(
            sim.loop_records[0].reason.as_deref(),
            Some("the run stopped before its iteration completed")
        );
        sim.stop_loop(0, "again");
        assert_eq!(
            sim.loop_records[0].reason.as_deref(),
            Some("the run stopped before its iteration completed")
        );
    }

    /// Only the instances another instance or the boundary reads get their
    /// `TaskParam` lists built into the iteration's inputs.
    #[test]
    fn only_read_instances_are_built_into_the_iteration_inputs() {
        let mut sim = simulator(COUNTED, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("A runs")
        };
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        assert!(sim.iteration_read.is_empty());
        assert!(!sim.iteration_inputs.is_concrete("Steps.B.TaskParam.J"));

        let read = COUNTED.replace(
            "      dependencies: [{dependsOn: B}]\n      script: {actions: {onRun: {command: x}}}",
            "      dependencies: [{dependsOn: B}]\n      script: {actions: {onRun: {command: \"{{Steps.B.TaskParam.J}}\"}}}",
        );
        let mut sim = simulator(&read, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("A runs")
        };
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        assert_eq!(sim.start_next_iteration(0).unwrap(), None);
        assert_eq!(sim.iteration_read, BTreeSet::from(["B".to_string()]));
        assert!(sim.iteration_inputs.is_concrete("Steps.B.TaskParam.J"));
    }

    /// A caller error that names no missing input of the loop is a bug in
    /// the simulator, reported as internal even when a dependency is not
    /// run (a simulated fault: an iteration past `maxIterations`).
    #[test]
    fn a_caller_error_that_names_no_missing_input_is_internal() {
        let sim = simulator(COUNTED, None);
        let mut sim =
            Simulator::new(sim.jt, sim.params, sim.vctx, sim.job, &[Node::Loop(0)]).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        sim.loop_records[0].progress.as_mut().unwrap().iteration = 7;
        let err = sim.start_next_iteration(0).unwrap_err().to_string();
        assert!(
            err.starts_with("internal error in the openjd run scheduler simulator: "),
            "{err}"
        );
        assert!(err.contains("so it has no iteration 7"), "{err}");
    }

    /// The work of an iteration does not grow with the strand count: every
    /// iteration of every strand shares the values its inputs hold, here
    /// `P`'s `TaskParam` lists with a value per strand, with the run's
    /// inputs, so starting one costs a pointer per producer rather than a
    /// copy of the lists. It grew with the strand count when each iteration
    /// copied the lists. The same value is held from the loop's start to its
    /// end, so no iteration rebuilds it either.
    #[test]
    fn every_iteration_shares_the_values_of_the_loops_inputs() {
        const LONG: &str = r#"
specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: J
steps:
- name: P
  parameterSpace:
    taskParameterDefinitions:
    - {name: I, type: INT, range: "1-3"}
    - {name: S, type: STRING, range: ["xxxxxxxx"]}
  script: {actions: {onRun: {command: x}}}
- name: L
  dependencies: [{dependsOn: P}]
  parameterSpace:
    taskParameterDefinitions:
    - {name: I, type: INT, range: "{{Steps.P.TaskParam.I}}"}
  loop:
    until: "Loop.Iteration >= 2"
    maxIterations: 4
    steps:
    - name: B
      script: {actions: {onRun: {command: x}}}
"#;
        let mut sim = simulator(LONG, None);
        let Begin::Run(_) = sim.begin_step(0, false).unwrap() else {
            panic!("P runs")
        };
        sim.finish_step(Slot::Top(0), false, true).unwrap();
        let LoopBegin::Run = sim.begin_loop(0).unwrap() else {
            panic!("L runs")
        };
        let symbols = ["Steps.P.TaskParam.I", "Steps.P.TaskParam.S"];
        let held: Vec<*const ExprValue> = symbols
            .iter()
            .map(|s| std::ptr::from_ref(sim.inputs.get(s).unwrap()))
            .collect();
        let mut iterations = 0;
        loop {
            assert_eq!(sim.start_next_iteration(0).unwrap(), None);
            for (symbol, &value) in symbols.iter().zip(&held) {
                assert!(
                    std::ptr::eq(sim.iteration_inputs.get(symbol).unwrap(), value),
                    "iteration {iterations} copied {symbol}"
                );
                assert!(std::ptr::eq(sim.inputs.get(symbol).unwrap(), value));
            }
            iterations += 1;
            run_iteration(&mut sim);
            match sim.end_iteration(0).unwrap() {
                IterationEnd::Continue => {}
                end => {
                    assert_eq!(end, IterationEnd::Succeeded);
                    break;
                }
            }
        }
        sim.end_loop(0);
        // 3 strands of 3 iterations each.
        assert_eq!(iterations, 9);
        assert_eq!(sim.loop_records[0].state, SimStepState::Succeeded);
    }
}
