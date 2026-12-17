// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Job-side loops (`CONTROL_FLOW`, RFC 0013 §Running a loop): a loop of a
//! [`Job`](super::Job) ([`Loop`]), its binding ([`LoopBinding`]), the state a
//! caller keeps while one of its strands runs ([`LoopProgress`]), one
//! iteration's body Step instances ([`LoopIteration`]), what an iteration
//! boundary decides ([`BoundaryOutcome`]), the results of its strands so far
//! ([`LoopStrandResults`]), and its errors ([`LoopError`]).
//!
//! A loop runs one strand of iterations, or, with a `parameterSpace`, one per
//! combination (RFC 0013 §Strands); a strand is named by its position in
//! parameter-space iteration order. The functions that bind and run a loop are
//! in [`create_job`](crate::create_job): `advance_loop_binding`,
//! `start_iteration`, `advance_body_step_binding`,
//! `evaluate_iteration_boundary`, `end_without_iterations`, `end_strand`,
//! and `collect_loop_outputs`. See `specs/model/job-creation.md` § Loops.

use std::fmt;
use std::hash::{Hash, Hasher};

use indexmap::IndexMap;
use openjd_expr::ExprValue;
use serde::Serialize;

use super::{
    hash_map_entries, GroupState, OutputVariable, Step, StepDependency, StepParameterSpace,
};
use crate::error::ModelError;
use crate::types::{OutputCollectMode, TaskParameterSet};

/// A loop of a Job (RFC 0013 `<StepLoop>`), in the form `create_job` stores in
/// [`Job::loops`](super::Job::loops).
///
/// A loop is a node of the step graph, as a Step is, and has no Tasks of its
/// own. Its body Step templates and its format strings stay in the
/// `JobTemplate`, which the loop functions take, as
/// [`advance_step_binding`](crate::create_job::advance_step_binding) does.
#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Loop {
    /// The loop's name, unique among all Steps of the template.
    pub name: String,
    /// For display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The index of the loop's entry in the template's `steps` list, so that a
    /// Job alone can list its Steps and loops in template order.
    pub entry_index: usize,
    /// The top-level Steps and loops the loop depends on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<Vec<StepDependency>>,
    /// `while` or `until`.
    pub condition: LoopCondition,
    /// Whether the loop has a `parameterSpace`, so that it runs one strand
    /// per combination and each of its outputs is a list over the strands
    /// (RFC 0013 §Strands).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_parameter_space: bool,
    /// The loop variables' declarations, in declaration order (name, type,
    /// and constraints; `collect` is the default and unused).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<OutputVariable>,
    /// The loop outputs' declarations, in declaration order (name, type,
    /// `collect` (`LAST` or `APPEND`), `unit`, and constraints).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_variables: Vec<OutputVariable>,
    /// The names of the body Steps, in body order.
    pub body: Vec<String>,
    /// The loop's binding state.
    pub binding: LoopBinding,
    /// Each body Step's Environment selection (`CONTROL_FLOW` with
    /// `ENV_PARAMS`, RFC 0011 `<Environment>` item 3), index for index with
    /// `body`, which job creation works out once and each instance applies
    /// once its `enableIf` is `true`: by items 1 and 2 it is the same in
    /// every iteration. Empty, and not serialized, when no body Step has one
    /// to apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body_environment_selections: Vec<super::EnvironmentSelection>,
}

/// Which of `while` and `until` a loop has (exactly one, RFC 0013
/// §`<LoopDefinition>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LoopCondition {
    /// `while`: checked before each iteration, including the first.
    While,
    /// `until`: checked after each iteration.
    Until,
}

/// A loop's binding (RFC 0013 §Loop binding), as [`StepBinding`](super::StepBinding)
/// is a Step's.
#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
#[serde(tag = "state", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LoopBinding {
    /// Every group has evaluated: the loop is `READY`.
    Bound(BoundLoop),
    /// Not bound yet (`PENDING_INPUTS`). What is known so far, per group.
    PendingInputs(PendingLoopBinding),
    /// The loop's `enableIf` evaluated to `false` (`SKIPPED`): no iteration
    /// runs, and its outputs are `null`.
    Skipped,
}

/// What a bound loop's groups evaluated to. Read-only: only loop binding
/// builds one, so its cached view of its strands always matches its
/// parameter space.
#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundLoop {
    /// `maxIterations`, from 1 to 1,000. It bounds each strand.
    max_iterations: u32,
    /// The strand enumeration group's result, for a loop with a
    /// `parameterSpace`: one strand per combination, in its iteration order.
    /// `None` for a loop without one, which has one strand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parameter_space: Option<StepParameterSpace>,
    /// Each strand's start group values, by strand position: one per
    /// combination of `parameter_space`, or exactly one for a loop without a
    /// `parameterSpace`.
    strands: Vec<LoopStart>,
    /// The iterator over `parameter_space` that
    /// [`strand_parameters`](Self::strand_parameters) reads, built once with
    /// the loop and shared by every clone, so a strand's parameters cost a
    /// random access rather than a rebuild of the space (which copies every
    /// value list).
    #[serde(skip)]
    strand_index: StrandIndex,
}

/// The iterator of a [`BoundLoop`]'s parameter space. It is derived from
/// the space, so it takes no part in equality or hashing, and it is not
/// serialized.
#[derive(Clone, Default)]
struct StrandIndex(Option<std::sync::Arc<crate::step_param_space::StepParameterSpaceIterator>>);

impl fmt::Debug for StrandIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StrandIndex")
    }
}

impl PartialEq for StrandIndex {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Hash for StrandIndex {
    fn hash<H: Hasher>(&self, _: &mut H) {}
}

impl BoundLoop {
    /// A bound loop with these groups' values. Fails when `parameter_space`
    /// does not make an iterator, or has another number of combinations
    /// than `strands` has elements, or, without one, `strands` is not one.
    pub(crate) fn new(
        max_iterations: u32,
        parameter_space: Option<StepParameterSpace>,
        strands: Vec<LoopStart>,
    ) -> Result<Self, ModelError> {
        let iter = parameter_space
            .as_ref()
            .map(crate::step_param_space::StepParameterSpaceIterator::new)
            .transpose()?;
        let expected = iter.as_ref().map_or(1, |it| it.len());
        if u64::try_from(strands.len()).ok() != Some(expected) {
            return Err(ModelError::Compatibility(format!(
                "a bound loop has {expected} strands, but {} start values were given.",
                strands.len()
            )));
        }
        Ok(Self {
            max_iterations,
            parameter_space,
            strands,
            strand_index: StrandIndex(iter.map(std::sync::Arc::new)),
        })
    }

    /// `maxIterations`, from 1 to 1,000. It bounds each strand.
    pub fn max_iterations(&self) -> u32 {
        self.max_iterations
    }

    /// The strand enumeration group's result, for a loop with a
    /// `parameterSpace`: one strand per combination, in its iteration order.
    /// `None` for a loop without one, which has one strand.
    pub fn parameter_space(&self) -> Option<&StepParameterSpace> {
        self.parameter_space.as_ref()
    }

    /// Each strand's start group values, by strand position.
    pub fn strands(&self) -> &[LoopStart] {
        &self.strands
    }

    /// The number of strands: 1 for a loop without a `parameterSpace`, and
    /// possibly 0 for one with an empty space.
    pub fn strand_count(&self) -> usize {
        self.strands.len()
    }

    /// The loop parameter values of strand `strand` (`Loop.Param.*`, in the
    /// submission path context), in declaration order, from the parameter
    /// space: empty for a loop without a `parameterSpace`, and `None` past
    /// the strands.
    pub fn strand_parameters(&self, strand: usize) -> Option<TaskParameterSet> {
        if strand >= self.strands.len() {
            return None;
        }
        let (Some(space), Some(iter)) = (&self.parameter_space, &self.strand_index.0) else {
            return Some(TaskParameterSet::new());
        };
        let mut set = iter.get(u64::try_from(strand).ok()?)?;
        // The iterator gives the combination's order; a strand is shown
        // with its parameters as they are declared.
        let order: Vec<&String> = space.task_parameter_definitions.keys().collect();
        set.sort_by_key(|name, _| order.iter().position(|o| *o == name));
        Some(set)
    }
}

/// A strand's start group values (RFC 0013 §Loop binding item 4).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopStart {
    /// Each variable's `initial` value, converted to its type, in declaration
    /// order. A `PATH` value is in the submission path context.
    pub initial: IndexMap<String, ExprValue>,
    /// The first `while`, for a `while` loop; `None` for an `until` loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_while: Option<bool>,
}

impl LoopStart {
    /// `false` when the strand has zero iterations: its first `while` is
    /// `false`. A strand of an `until` loop always runs at least once.
    pub fn has_iterations(&self) -> bool {
        self.first_while != Some(false)
    }
}

/// Manual because `IndexMap` has no `Hash`; entries hash sorted by key.
impl Hash for LoopStart {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_map_entries(self.initial.iter(), state);
        self.first_while.hash(state);
    }
}

/// What is known of a [`LoopBinding::PendingInputs`] loop, per group (RFC
/// 0013 §Loop binding).
#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingLoopBinding {
    /// `Known(())` once `enableIf` is `true` (or absent).
    pub enablement: GroupState<()>,
    /// `maxIterations` once evaluated. It reads no `Steps.*` symbol, so it
    /// waits only for `enableIf`.
    pub bound: GroupState<u32>,
    /// The strand enumeration group (the `parameterSpace`), once evaluated:
    /// `Known(None)` for a loop without one. Once known, the loop's
    /// `Steps.<L>.TaskParam.*` symbols are concrete.
    pub strand_enumeration: GroupState<Option<StepParameterSpace>>,
    /// Each strand's `initial` values and first `while`, by strand position,
    /// once evaluated for every strand.
    pub start: GroupState<Vec<LoopStart>>,
    /// The producers whose `Steps.*` symbols any of the loop's groups read,
    /// sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub producers: Vec<String>,
}

/// What is known of a pending loop, per group, as
/// [`BindingReport`](super::BindingReport) is for a Step.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LoopBindingReport {
    /// The loop's `enableIf`.
    pub enablement: super::GroupReport,
    /// `maxIterations`.
    pub bound: super::GroupReport,
    /// The `parameterSpace` (`Known` for a loop without one).
    pub strand_enumeration: super::GroupReport,
    /// The `initial` values and the first `while` of every strand.
    pub start: super::GroupReport,
}

impl Loop {
    /// `Some(0)` for a skipped loop, and `None` otherwise: a loop's Task count
    /// is not known until it ends (RFC 0013 §Iterations).
    pub fn tasks_known(&self) -> Option<u64> {
        matches!(self.binding, LoopBinding::Skipped).then_some(0)
    }

    /// What is known of a [`LoopBinding::PendingInputs`] loop, per group;
    /// `None` for a bound or skipped loop.
    pub fn binding_report(&self) -> Option<LoopBindingReport> {
        let LoopBinding::PendingInputs(p) = &self.binding else {
            return None;
        };
        fn report<T>(g: &GroupState<T>, for_enablement: bool) -> super::GroupReport {
            match g {
                GroupState::Known(_) => super::GroupReport::Known,
                GroupState::Waiting { on } => super::GroupReport::Waiting {
                    on: on.clone(),
                    for_enablement,
                },
            }
        }
        let waits = !p.enablement.is_known();
        Some(LoopBindingReport {
            enablement: report(&p.enablement, false),
            bound: report(&p.bound, waits),
            strand_enumeration: report(&p.strand_enumeration, waits),
            start: report(&p.start, waits),
        })
    }

    /// The strand enumeration group's result, once it is known: `Some(None)`
    /// for a loop without a `parameterSpace`, `Some(Some(space))` for one
    /// whose strands are known, and `None` while they are not (or for a
    /// skipped loop, which has none).
    pub fn strands_known(&self) -> Option<Option<&StepParameterSpace>> {
        match &self.binding {
            LoopBinding::Bound(b) => Some(b.parameter_space()),
            LoopBinding::PendingInputs(p) => match &p.strand_enumeration {
                GroupState::Known(space) => Some(space.as_ref()),
                GroupState::Waiting { .. } => None,
            },
            LoopBinding::Skipped => None,
        }
    }

    /// The expression type of loop output `decl` as its consumers read it
    /// (RFC 0013 §`Steps.*` in and around a loop): its declared type, or for
    /// a loop with a `parameterSpace` a list over the strands of it.
    pub fn output_expr_type(&self, decl: &OutputVariable) -> openjd_expr::ExprType {
        let t = decl.param_type.expr_type();
        if self.has_parameter_space {
            crate::types::fixed_type(openjd_expr::ExprType::list(t))
        } else {
            t
        }
    }

    /// The producers whose `Steps.*` symbols the loop's own groups read,
    /// sorted: those a caller passes to every
    /// [`advance_loop_binding`](crate::create_job::advance_loop_binding) call
    /// once their state is known. Empty for a bound or skipped loop.
    pub fn input_producers(&self) -> Vec<String> {
        match &self.binding {
            LoopBinding::PendingInputs(p) => p.producers.clone(),
            _ => Vec::new(),
        }
    }

    /// The declaration of loop output `name`.
    pub fn output_variable(&self, name: &str) -> Option<&OutputVariable> {
        self.output_variables.iter().find(|o| o.name == name)
    }
}

/// A running strand's state between iterations, kept by the caller (RFC
/// 0013 §Iterations and §Strands), as a scheduler keeps a Step's state. A
/// loop without a `parameterSpace` has one strand, strand 0.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopProgress {
    /// The strand's position in parameter-space iteration order (0 for a
    /// loop without a `parameterSpace`).
    pub strand: usize,
    /// The bytes the loop's other strands hold that
    /// `CallerLimits::max_loop_memory_bytes` counts with this strand's
    /// values: [`LoopStrandResults::held_bytes`] when the progress was made.
    pub other_strands_bytes: usize,
    /// The iteration about to start, or in progress, from 0.
    pub iteration: u32,
    /// `Loop.<V>` for `iteration`, in declaration order, each converted to
    /// its variable's type. A `PATH` value is in the submission path context.
    pub values: IndexMap<String, ExprValue>,
    /// Each loop output's value so far, in declaration order: for `LAST` the
    /// value of the last iteration whose boundary has been evaluated (`null`
    /// before the first), and for `APPEND` the list of every such
    /// iteration's element (`[]` before the first). Not committed until the
    /// loop succeeds (RFC 0013 §Loop outputs).
    pub outputs: IndexMap<String, ExprValue>,
}

impl LoopProgress {
    /// The progress of strand 0 of a loop about to start iteration 0 (the
    /// only strand of a loop without a `parameterSpace`), with nothing held
    /// by other strands: [`for_strand`](Self::for_strand) with no results.
    pub fn new(job_loop: &Loop) -> Option<Self> {
        Self::for_strand(job_loop, 0, None)
    }

    /// The progress of strand `strand` of a loop about to start iteration
    /// 0: its `initial` values and no outputs yet, and the bytes `results`
    /// (the loop's strand results so far) hold. `None` unless the loop is
    /// bound and has the strand.
    pub fn for_strand(
        job_loop: &Loop,
        strand: usize,
        results: Option<&LoopStrandResults>,
    ) -> Option<Self> {
        let LoopBinding::Bound(bound) = &job_loop.binding else {
            return None;
        };
        Some(Self {
            strand,
            other_strands_bytes: results.map_or(0, LoopStrandResults::held_bytes),
            iteration: 0,
            values: bound.strands.get(strand)?.initial.clone(),
            outputs: empty_outputs(job_loop),
        })
    }
}

/// What one strand of a loop with a `parameterSpace` is charged, in bytes,
/// besides [`STRAND_ELEMENT_BYTES`] for each of its elements of a list over
/// the strands and its loop parameter values at their size
/// ([`strand_charge`]): the worst cost per strand measured, rounded up, on
/// the paths a strand travels with one iteration and `INT` values, whose
/// size does not vary; see `specs/model/job-creation.md` § Loops, Limits
/// for the measurements.
pub const STRAND_BYTES: u128 = 8192;

/// What each element a strand adds to a list over the strands is charged,
/// in bytes ([`strand_charge`]), besides the size of a loop parameter's
/// value (a loop output's value is charged at its size by
/// `CallerLimits::max_loop_memory_bytes` instead): one element of a
/// `Steps.<L>.TaskParam.<N>` list or of a loop output's list, for each loop
/// parameter and loop output. Its worst measured cost with `INT` values,
/// rounded up, is an element of an `APPEND` output on a path where a
/// consumer's `resolved_symtab` and Step Environment, a job output, and
/// `--output json` all hold the lists.
pub const STRAND_ELEMENT_BYTES: u128 = 2048;

/// How many times a strand's loop parameter values are charged
/// ([`strand_charge`]), at their size as EXPR counts it
/// (`ExprValue::memory_size`): the most copies of a value measured on the
/// paths a strand travels, rounded up, so that a long `STRING` or `PATH`
/// value is charged what holding it costs. The most measured a strand itself
/// costs is 11.3 copies, for `PATH` values read through a consumer's
/// `TaskParam` lists (13.6 with three iterations under `--output json`, of
/// which the iterations' history, charged to the history budget, is 2.3); a
/// Step's `TaskParam` lists cost the same there, and a body Step that reads
/// the values costs about one.
pub const STRAND_VALUE_COPIES: u128 = 12;

/// The bytes `strands` strands of a loop are charged, each with
/// `elements_per_strand` elements in lists over the strands (one per loop
/// parameter and loop output), whose loop parameter values take
/// `parameter_value_bytes` together, over every strand
/// ([`strand_parameter_value_bytes`]): [`STRAND_BYTES`] and
/// [`STRAND_ELEMENT_BYTES`] for each element, per strand, and
/// [`STRAND_VALUE_COPIES`] times the values' size. The one charge for
/// strands: loop binding charges a loop's strands against the expression
/// memory limit (`CallerLimits::max_eval_memory_bytes`) when its strand
/// enumeration group is evaluated, which is this implementation's limit on
/// strands (RFC 0013 §Limits item 6), and a caller charges what it keeps of
/// an ended strand against its history budget (`strand_charge(1, 0, 0)`).
/// Saturates rather than overflowing.
#[must_use]
pub fn strand_charge(strands: u64, elements_per_strand: u64, parameter_value_bytes: u128) -> u128 {
    let per_strand = STRAND_BYTES
        .saturating_add(u128::from(elements_per_strand).saturating_mul(STRAND_ELEMENT_BYTES));
    u128::from(strands)
        .saturating_mul(per_strand)
        .saturating_add(parameter_value_bytes.saturating_mul(STRAND_VALUE_COPIES))
}

/// The size, as EXPR counts it (`ExprValue::memory_size`), of every
/// strand's loop parameter values together: the sum over the combinations
/// of `space`, each value counted once for each strand that has it, since
/// each strand holds its own copy as it runs. Walks the space, so a caller
/// checks the strand count first ([`strand_charge`] with no value bytes).
pub fn strand_parameter_value_bytes(space: &StepParameterSpace) -> Result<u128, ModelError> {
    let iter = crate::step_param_space::StepParameterSpaceIterator::new(space)?;
    Ok(iter
        .map(|set| {
            set.values()
                .map(|v| v.value.memory_size() as u128)
                .fold(0u128, u128::saturating_add)
        })
        .fold(0u128, u128::saturating_add))
}

/// The outputs of a loop's strands that have ended, by strand position,
/// which [`collect_loop_outputs`](crate::create_job::collect_loop_outputs)
/// turns into the loop's outputs once every strand has (RFC 0013 §Loop
/// outputs). A caller keeps one per running loop and adds each strand's
/// [`LoopResult`] with [`end_strand`](crate::create_job::end_strand), in
/// any order.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopStrandResults {
    /// Each strand's outputs once it has ended.
    pub(crate) outputs: Vec<Option<IndexMap<String, ExprValue>>>,
    /// The bytes `CallerLimits::max_loop_memory_bytes` counts for every
    /// strand's start values, which the bound loop holds, and for the
    /// outputs of the strands that have ended.
    pub(crate) held_bytes: usize,
    /// How many strands have ended.
    pub(crate) ended: usize,
}

impl LoopStrandResults {
    /// The number of the loop's strands.
    pub fn strand_count(&self) -> usize {
        self.outputs.len()
    }

    /// How many strands have ended.
    pub fn ended(&self) -> usize {
        self.ended
    }

    /// Whether strand `strand` has ended.
    pub fn is_ended(&self, strand: usize) -> bool {
        self.outputs.get(strand).is_some_and(Option::is_some)
    }

    /// The bytes `CallerLimits::max_loop_memory_bytes` counts for what the
    /// loop holds besides a running strand's own progress: every strand's
    /// start values and the outputs of the strands that have ended.
    pub fn held_bytes(&self) -> usize {
        self.held_bytes
    }
}

/// Each loop output's value before any iteration: `null` for `LAST`, `[]` of
/// the declared type for `APPEND`.
pub(crate) fn empty_outputs(job_loop: &Loop) -> IndexMap<String, ExprValue> {
    job_loop
        .output_variables
        .iter()
        .map(|o| {
            let value = match o.collect {
                OutputCollectMode::Append => {
                    let ty = o.param_type.expr_type();
                    let elem = ty
                        .list_element_type()
                        .cloned()
                        .unwrap_or(openjd_expr::ExprType::NULLTYPE);
                    ExprValue::make_list(Vec::new(), elem).unwrap_or(ExprValue::Null)
                }
                _ => ExprValue::Null,
            };
            (o.name.clone(), value)
        })
        .collect()
}

/// The body Step instances of one iteration of one strand, in body order
/// (RFC 0013 §Iterations item 2).
///
/// An instance is a [`Step`] named by its body Step's name, which is unique
/// in the template, so [`StepInputs::add_producer`](super::StepInputs::add_producer)
/// and [`attach_step_inputs`](crate::create_job::attach_step_inputs) work on
/// it unchanged. A scheduler identifies it by the loop, the strand, the
/// iteration, and that name: [`instance_name`](Self::instance_name) gives
/// `<Loop>[<N>].<Step>`, or `<Loop>[<Name>=<value>, ...][<N>].<Step>` in a
/// loop with a `parameterSpace`.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopIteration {
    /// The loop's name.
    pub loop_name: String,
    /// The strand's position (0 for a loop without a `parameterSpace`).
    pub strand: usize,
    /// The strand's loop parameter values as `<Name>=<value>, ...`, for
    /// display, in a loop with a `parameterSpace`; `None` without one.
    pub strand_label: Option<String>,
    /// The iteration's index, from 0.
    pub index: u32,
    /// One instance per body Step, in body order. The caller swaps in the
    /// result of each
    /// [`advance_body_step_binding`](crate::create_job::advance_body_step_binding) call.
    pub steps: Vec<Step>,
}

impl LoopIteration {
    /// `<Loop>[<N>].<Step>`, or `<Loop>[<strand>][<N>].<Step>` in a loop
    /// with a `parameterSpace`, for body Step `body_index`; `None` past the
    /// body.
    pub fn instance_name(&self, body_index: usize) -> Option<String> {
        self.steps.get(body_index).map(|s| {
            instance_name(
                &self.loop_name,
                self.strand_label.as_deref(),
                self.index,
                &s.name,
            )
        })
    }
}

/// `<Loop>[<N>].<Step>`, or `<Loop>[<strand>][<N>].<Step>`.
pub(crate) fn instance_name(
    loop_name: &str,
    strand: Option<&str>,
    iteration: u32,
    step: &str,
) -> String {
    match strand {
        Some(label) => format!("{loop_name}[{label}][{iteration}].{step}"),
        None => format!("{loop_name}[{iteration}].{step}"),
    }
}

/// The most characters of one value a [`strand_label`] shows.
pub const STRAND_LABEL_VALUE_CHARS: usize = 64;

/// The most characters a [`strand_label`] has.
pub const STRAND_LABEL_CHARS: usize = 256;

/// A strand's loop parameter values as `<Name>=<value>, ...`, in declaration
/// order, each value as it displays (a string or path without quotes), for
/// display: a log line, an instance name, a message. A value longer than
/// [`STRAND_LABEL_VALUE_CHARS`] characters is cut there and ends with `...`,
/// and so is a label longer than [`STRAND_LABEL_CHARS`], so a label's size
/// does not grow with its values. Two strands may have the same label; a
/// strand is identified by its position.
pub fn strand_label(parameters: &TaskParameterSet) -> String {
    let label = parameters
        .iter()
        .map(|(name, v)| {
            format!(
                "{name}={}",
                cut(&v.value.to_display_string(), STRAND_LABEL_VALUE_CHARS)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    cut(&label, STRAND_LABEL_CHARS)
}

/// `text`, or its first `max - 3` characters and `...` when it has more
/// than `max`.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// What an iteration boundary decides (RFC 0013 §The iteration boundary).
#[derive(Debug, Clone, PartialEq)]
pub enum BoundaryOutcome {
    /// Start the strand's next iteration, with this progress: the next
    /// iteration's index and variable values, and the outputs so far.
    Continue(LoopProgress),
    /// The strand ended and passed its `minLength` checks: for a loop
    /// without a `parameterSpace`, the loop succeeded.
    Succeeded(LoopResult),
}

/// A strand that ended and passed its `minLength` checks: for a loop
/// without a `parameterSpace`, the loop, which then succeeded.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopResult {
    /// The number of iterations it ran.
    pub iterations: u32,
    /// What ended it.
    pub ended_by: LoopEnd,
    /// Each loop output's value for the strand, in declaration order: for
    /// `LAST` the last iteration's (`null` after zero iterations), for
    /// `APPEND` the list of every iteration's (`[]` after zero iterations).
    /// Give it to [`end_strand`](crate::create_job::end_strand), whose
    /// results [`collect_loop_outputs`](crate::create_job::collect_loop_outputs)
    /// turns into the loop's outputs for
    /// [`StepInputs::add_loop_producer`](super::StepInputs::add_loop_producer).
    pub outputs: IndexMap<String, ExprValue>,
}

/// What ended a strand that ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoopEnd {
    /// `until` was `true`.
    Until,
    /// `while` was `false` at a boundary.
    While,
    /// The first `while` was `false`, so no iteration ran.
    ZeroIterations,
}

/// The field of a loop that a [`LoopError`] comes from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LoopErrorField {
    /// Loop output `name`'s `value`.
    OutputValue(String),
    /// `until`.
    Until,
    /// Loop variable `name`'s `next`.
    Next(String),
    /// `while`.
    While,
    /// `maxIterations`: the loop reached it while continuing.
    MaxIterations,
    /// `APPEND` loop output `name`'s `minLength`, when the loop ends.
    MinLength(String),
    /// The total size of the loop variable and loop output values (RFC 0013
    /// §Limits item 4).
    ValueSize,
    /// The caller's arguments (a caller error, which does not fail the loop).
    Inputs,
}

impl fmt::Display for LoopErrorField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutputValue(n) => write!(f, "the value of loop output '{n}'"),
            Self::Until => f.write_str("until"),
            Self::Next(n) => write!(f, "the next of loop variable '{n}'"),
            Self::While => f.write_str("while"),
            Self::MaxIterations => f.write_str("maxIterations"),
            Self::MinLength(n) => write!(f, "the minLength of loop output '{n}'"),
            Self::ValueSize => f.write_str("the size of its values"),
            Self::Inputs => f.write_str("its arguments"),
        }
    }
}

/// A loop that failed at an iteration boundary or when a strand ended (RFC
/// 0013 §Failure), which is final; or, when
/// [`is_caller_error`](Self::is_caller_error) is `true`, a call the loop
/// functions refused, which says nothing about the loop.
#[derive(Debug)]
pub struct LoopError {
    /// The loop's name.
    pub loop_name: String,
    /// The strand's loop parameter values as `<Name>=<value>, ...`, for a
    /// strand of a loop with a `parameterSpace` ([`strand_label`]); `None`
    /// otherwise.
    pub strand: Option<String>,
    /// The iteration whose boundary failed; `None` for a zero-iteration loop.
    pub iteration: Option<u32>,
    /// The field that failed.
    pub field: LoopErrorField,
    /// The errors: a `ModelValidation` error at the field's path, whose
    /// message names the expression (with a caret for an evaluation error),
    /// or a [`ModelError::Compatibility`] for a caller error, which does not
    /// fail the loop.
    pub errors: Vec<ModelError>,
}

impl LoopError {
    /// `true` when this is a caller error rather than the loop failing:
    /// `errors` is not empty and every error is a
    /// [`ModelError::Compatibility`].
    pub fn is_caller_error(&self) -> bool {
        !self.errors.is_empty()
            && self
                .errors
                .iter()
                .all(|e| matches!(e, ModelError::Compatibility(_)))
    }
}

impl fmt::Display for LoopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = match self.iteration {
            Some(n) => format!("at the boundary of iteration {n}"),
            None => "after zero iterations".to_string(),
        };
        let strand = self
            .strand
            .as_ref()
            .map(|s| format!(" strand [{s}]"))
            .unwrap_or_default();
        if self.is_caller_error() {
            // A refused call says nothing about the loop's iterations.
            let call = match self.iteration {
                Some(n) => format!(
                    "Evaluating the boundary of iteration {n} of loop '{}'{strand}",
                    self.loop_name
                ),
                None => format!(
                    "Ending loop '{}'{strand} without iterations",
                    self.loop_name
                ),
            };
            write!(f, "{call} was refused, in {}:", self.field)?;
        } else {
            write!(
                f,
                "Loop '{}'{strand} failed {at}, in {}:",
                self.loop_name, self.field
            )?;
        }
        for e in &self.errors {
            write!(f, "\n{e}")?;
        }
        Ok(())
    }
}

impl std::error::Error for LoopError {}

/// One of a loop's own expressions that reads `Steps.*`, for
/// [`Loop::expression_inputs`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LoopExpression {
    /// `enableIf`.
    EnableIf,
    /// The `parameterSpace`'s ranges and their other format strings.
    ParameterSpace,
    /// Loop variable `name`'s `initial`.
    Initial(String),
    /// `while`.
    While,
    /// `until`.
    Until,
    /// Loop variable `name`'s `next`.
    Next(String),
    /// Loop output `name`'s `value`.
    OutputValue(String),
}

/// What a loop contributes to a [`StepInputs`](super::StepInputs), given to
/// [`StepInputs::add_loop_producer`](super::StepInputs::add_loop_producer).
#[derive(Debug, Clone, Copy)]
pub enum LoopProducerState<'a> {
    /// The strands of a loop with a `parameterSpace` are known
    /// ([`Loop::strands_known`]), so its `TaskParam` and `TaskRawParam`
    /// symbols are concrete, before it succeeds.
    StrandsKnown,
    /// The loop succeeded, with these outputs (from
    /// [`collect_loop_outputs`](crate::create_job::collect_loop_outputs)).
    Succeeded {
        /// Each loop output's committed value, by name.
        outputs: &'a IndexMap<String, ExprValue>,
    },
    /// Some of the outputs of a bound loop, given by a caller that simulates
    /// it (such as a CLI running one Step alone with outputs the user
    /// supplies). As [`LoopProducerState::Succeeded`], except that a declared
    /// output `outputs` does not hold stays unknown (not concrete).
    Given {
        /// The given outputs, by name.
        outputs: &'a IndexMap<String, ExprValue>,
    },
    /// The loop is skipped: each of its `Steps.*` symbols is `null`.
    Skipped,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::DefaultHasher;

    fn hash_of(start: &LoopStart) -> u64 {
        let mut h = DefaultHasher::new();
        start.hash(&mut h);
        h.finish()
    }

    /// A bound loop builds its space's iterator once, with the loop, and a
    /// clone shares it, so a strand's parameters cost a random access, not a
    /// rebuild of the space; the iterator takes no part in equality. The
    /// strand count must match the space.
    #[test]
    fn strand_parameters_read_the_iterator_built_with_the_loop() {
        let space = StepParameterSpace {
            task_parameter_definitions: [(
                "S".to_string(),
                super::super::TaskParameter::String {
                    range: vec!["a".into(), "b".into()],
                },
            )]
            .into_iter()
            .collect(),
            combination: None,
        };
        let start = LoopStart {
            initial: IndexMap::new(),
            first_while: None,
        };
        let bound = BoundLoop::new(1, Some(space.clone()), vec![start.clone(); 2]).unwrap();
        let copy = bound.clone();
        let (Some(a), Some(b)) = (&bound.strand_index.0, &copy.strand_index.0) else {
            panic!("no iterator");
        };
        assert!(std::sync::Arc::ptr_eq(a, b), "a clone shares the iterator");
        let label = |b: &BoundLoop, s| strand_label(&b.strand_parameters(s).unwrap());
        assert_eq!(label(&bound, 1), "S=b");
        assert_eq!(label(&copy, 0), "S=a");
        assert!(bound.strand_parameters(2).is_none());
        assert_eq!(copy, bound);
        assert_eq!(
            BoundLoop::new(1, Some(space), vec![start.clone(); 3])
                .unwrap_err()
                .to_string(),
            "Compatibility error: a bound loop has 2 strands, but 3 start values were given."
        );
        let one = BoundLoop::new(2, None, vec![start]).unwrap();
        assert!(one.strand_parameters(0).is_some_and(|p| p.is_empty()));
        assert_eq!((one.max_iterations(), one.strand_count()), (2, 1));
    }

    /// A strand label cuts each long value, and a long label, so its size
    /// does not grow with the values.
    #[test]
    fn strand_labels_are_bounded() {
        let set = |pairs: &[(&str, &str)]| -> TaskParameterSet {
            pairs
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string(),
                        crate::types::TaskParameterValue {
                            param_type: crate::types::TaskParameterType::String,
                            value: ExprValue::String(v.to_string()),
                        },
                    )
                })
                .collect()
        };
        assert_eq!(strand_label(&set(&[("A", "x"), ("B", "é")])), "A=x, B=é");
        let long = "é".repeat(100);
        assert_eq!(
            strand_label(&set(&[("A", &long)])),
            format!("A={}...", "é".repeat(61))
        );
        let at = "é".repeat(64);
        assert_eq!(strand_label(&set(&[("A", &at)])), format!("A={at}"));
        let many: Vec<(String, String)> =
            (0..16).map(|k| (format!("P{k}"), long.clone())).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let label = strand_label(&set(&many));
        assert_eq!(label.chars().count(), STRAND_LABEL_CHARS);
        assert!(
            label.starts_with("P0=é") && label.ends_with("..."),
            "{label}"
        );
    }

    /// A loop's start values take part in its hash: the `initial` values,
    /// in any order, and the first `while`.
    #[test]
    fn loop_start_values_take_part_in_hash() {
        let start = |pairs: &[(&str, i64)], first_while| LoopStart {
            initial: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), ExprValue::Int(*v)))
                .collect(),
            first_while,
        };
        let a = start(&[("X", 1), ("Y", 2)], None);
        assert_eq!(hash_of(&a), hash_of(&start(&[("Y", 2), ("X", 1)], None)));
        assert_ne!(hash_of(&a), hash_of(&start(&[("X", 2), ("Y", 2)], None)));
        assert_ne!(
            hash_of(&a),
            hash_of(&start(&[("X", 1), ("Y", 2)], Some(true)))
        );
    }
}
