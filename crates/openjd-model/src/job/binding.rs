// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Step input binding (`CONTROL_FLOW`, RFC 0011 §Step input binding): the
//! inputs a caller assembles for it ([`StepInputs`]), its error
//! ([`BindingError`]), and the read-only views of a [`Step`]'s binding
//! ([`Step::tasks_known`], [`Step::binding_report`], [`Step::input_producers`]).
//!
//! The functions that bind a Step are
//! [`advance_step_binding`](crate::create_job::advance_step_binding) and
//! [`attach_step_inputs`](crate::create_job::attach_step_inputs). See
//! `specs/model/job-creation.md` § Step input binding.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::value::Float64;
use openjd_expr::{ExprType, ExprValue};

use super::{
    GroupState, Loop, LoopBinding, LoopProducerState, Step, StepBinding, StepParameterSpace,
    TaskParameter,
};
use crate::error::ModelError;
use crate::outputs::TaskOutputs;
use crate::step_param_space::StepParameterSpaceIterator;
use crate::types::{JobParameterType, StepFailurePolicy};

/// A Step's materialization groups (RFC 0011 §Materialization groups), in the
/// order they are evaluated when more than one can be. There is no Task
/// graph group: `TASK_DEPENDENCIES` is not implemented, and would add one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MaterializationGroup {
    /// The Step's `enableIf`.
    Enablement,
    /// The `range` of each Task parameter, then the other format strings of
    /// `parameterSpace` (the `chunks` fields).
    TaskEnumeration,
    /// The format strings of `hostRequirements`.
    HostSelection,
    /// Every other materialization expression: each Step Environment's
    /// `enableIf` and TEMPLATE-scope fields, and the script's TEMPLATE-scope
    /// fields (an action's `timeout` and `cancelation`).
    Remaining,
    /// A loop's `maxIterations` (RFC 0013 §Loop binding item 2).
    LoopBound,
    /// A loop's `parameterSpace`, which enumerates its strands (RFC 0013
    /// §Loop binding item 3).
    StrandEnumeration,
    /// A loop's `initial` values, then its first `while`, for each strand
    /// (RFC 0013 §Loop binding item 4).
    LoopStart,
}

impl fmt::Display for MaterializationGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Enablement => "enablement",
            Self::TaskEnumeration => "Task enumeration",
            Self::HostSelection => "host selection",
            Self::Remaining => "remaining",
            Self::LoopBound => "bound",
            Self::StrandEnumeration => "strand enumeration",
            Self::LoopStart => "start",
        })
    }
}

/// What a [`BindingError`] is about: a Step (a top-level Step or a body Step
/// instance), or a loop's own groups (RFC 0013 §Loop binding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingSubject {
    /// A Step, or a loop's body Step instance (`<Loop>[<N>].<Step>`).
    Step,
    /// A loop: a failure of its own `enableIf`, `maxIterations`, or start
    /// group, or a caller error about the loop or its iteration from any of
    /// the loop functions.
    Loop,
}

/// A materialization group that failed to evaluate, which fails its Step at
/// once (RFC 0011 §How a Step is bound, item 3), or its loop (RFC 0013 §Loop
/// binding).
#[derive(Debug)]
pub struct BindingError {
    /// The Step's or loop's name.
    pub step: String,
    /// Whether [`step`](Self::step) names a Step or a loop, which the
    /// `Display` form names.
    pub subject: BindingSubject,
    /// The group that failed.
    pub group: MaterializationGroup,
    /// The group's errors: a `ModelValidation` error with a path per field
    /// (the message quotes the expression with a caret where the error comes
    /// from evaluating one), or a [`ModelError::Compatibility`] for a
    /// caller error, which does not fail the Step (see
    /// [`advance_step_binding`](crate::create_job::advance_step_binding)).
    pub errors: Vec<ModelError>,
    /// The Step or loop as far as it was bound before [`group`](Self::group)
    /// failed, when its Tasks or strands were known by then: what it gained
    /// before the failure remains (RFC 0011 §How a Step is bound, item 3;
    /// RFC 0013 §Loop binding). Set by
    /// [`advance_step_binding`](crate::create_job::advance_step_binding),
    /// [`advance_loop_binding`](crate::create_job::advance_loop_binding) for
    /// a loop with a `parameterSpace`, and
    /// [`advance_body_step_binding`](crate::create_job::advance_body_step_binding).
    /// `None` when the Tasks or strands were not known by then (always so for
    /// a failure of the enablement group or of the Task or strand enumeration
    /// group itself), for a loop without a `parameterSpace`, for a body Step
    /// instance over the loop memory limit or with an internal error storing
    /// its `Loop.*` path values (the
    /// limit is checked once the instance's groups have all evaluated, so
    /// there is no partly bound instance to give, and nothing reads an
    /// instance of a loop that has failed), from
    /// [`start_iteration`](crate::create_job::start_iteration), which creates
    /// no instance to keep, and for a caller error.
    pub known_before_failure: Option<KnownBeforeFailure>,
}

/// A Step or loop whose group failed after its Tasks or strands became known
/// ([`BindingError::known_before_failure`]), with a `PendingInputs` binding:
/// its enablement group and its Task or strand enumeration group are
/// `Known`, the failed group is `Waiting`, and each other group is `Known`
/// if it evaluated before the failure, in this call or an earlier one, and
/// `Waiting` otherwise. The failure is final, so nothing binds it further. A
/// caller swaps it into its Job in place of the Step or loop it passed, so
/// that the `TaskParam` and `TaskRawParam` symbols of its known Tasks or
/// strands stay concrete ([`StepInputs::add_tasks_known_within`],
/// [`LoopProducerState::StrandsKnown`]) and a job output that reads only
/// them is still evaluated (RFC 0011 §Job outputs, item 4).
#[derive(Debug, Clone)]
pub enum KnownBeforeFailure {
    /// A Step, or a loop's body Step instance, whose Tasks are known.
    Step(Box<Step>),
    /// A loop with a `parameterSpace` whose strands are known.
    Loop(Box<Loop>),
}

impl BindingError {
    /// `true` when this is a caller error rather than the Step failing:
    /// `errors` is not empty and every error is a
    /// [`ModelError::Compatibility`] (see
    /// [`advance_step_binding`](crate::create_job::advance_step_binding)).
    /// Every `BindingError` this crate returns holds one error.
    pub fn is_caller_error(&self) -> bool {
        !self.errors.is_empty()
            && self
                .errors
                .iter()
                .all(|e| matches!(e, ModelError::Compatibility(_)))
    }
}

impl fmt::Display for BindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (subject, binding) = match self.subject {
            BindingSubject::Step => ("Step", "Step"),
            BindingSubject::Loop => ("Loop", "loop"),
        };
        if self.is_caller_error() {
            write!(
                f,
                "Binding {binding} '{}' was refused in its {} group:",
                self.step, self.group
            )?;
        } else {
            write!(
                f,
                "{subject} '{}' failed in its {} group:",
                self.step, self.group
            )?;
        }
        for e in &self.errors {
            write!(f, "\n{e}")?;
        }
        Ok(())
    }
}

impl std::error::Error for BindingError {}

/// What a producer Step contributes to a [`StepInputs`], given to
/// [`StepInputs::add_producer`].
#[derive(Debug, Clone, Copy)]
pub enum ProducerState<'a> {
    /// The producer's Tasks are known (it is bound, or pending with its Task
    /// enumeration group evaluated), but it has not finished. It contributes
    /// `TaskParam` and `TaskRawParam` only; its outputs stay unknown.
    TasksKnown,
    /// The producer succeeded, with every one of its Tasks. `task_outputs`
    /// holds each Task's output values, in the Step's parameter-space
    /// iteration order (with chunking disabled): one map for a Step without
    /// a `parameterSpace`. A Step that declares no output variables may give
    /// no maps at all instead, so a caller need not build one per Task. For
    /// a producer whose `onFailure` is `CONTINUE`, its `TaskFailed` is
    /// `false` for every Task.
    Succeeded {
        /// Each Task's outputs, in iteration order.
        task_outputs: &'a [TaskOutputs],
    },
    /// The producer, whose `onFailure` is `CONTINUE`, succeeded after one or
    /// more of its Tasks failed finally (RFC 0011 §Continuing after Task
    /// failures items 3 to 5): its `Output` and `RawOutput` values are
    /// `null`, and its `TaskFailed` is `task_failed`. The succeeded Tasks'
    /// values are not given: no other Step reads them.
    SucceededWithFailedTasks {
        /// Whether each Task failed, in the order of
        /// [`ProducerState::Succeeded`]'s `task_outputs`, with at least one
        /// `true`. `None` when the caller did not build them because the
        /// list is over the expression memory limit. Only
        /// [`StepInputs::add_producer_within`] accepts that, and only when
        /// it refuses `TaskFailed`, which is exactly when
        /// [`StepInputs::task_failed_fits_within`] is `false` for that
        /// `StepInputs` (it is whenever [`task_failed_fits`] is `false`).
        /// Where the value fits, `None` is a caller error. A Step whose Sessions could not enter an
        /// Environment has a failed flag for every Task, including the ones
        /// that never ran, so the Task count alone sets the list's size.
        task_failed: Option<&'a [bool]>,
    },
    /// Some of the outputs of a bound producer, given by a caller that
    /// simulates it (such as a CLI running one Step alone with outputs the
    /// user supplies). As [`ProducerState::Succeeded`], except that a
    /// declared output absent from every Task's map stays unknown (not
    /// concrete), so a binding that reads it still waits on it. An output
    /// must be in every Task's map or in none. For a producer with zero
    /// Tasks every output is concrete (`[]`), since no Task can give one.
    Given {
        /// Each Task's given outputs, in iteration order.
        task_outputs: &'a [TaskOutputs],
    },
    /// The producer is skipped: each of its `Steps.*` symbols is `null`.
    Skipped,
}

static NULL: ExprValue = ExprValue::Null;

/// The `Steps.*` values of one producer.
#[derive(Debug, Clone, Default)]
struct ProducerInputs {
    /// Every symbol of the producer is `null`.
    skipped: bool,
    /// Concrete values keyed by `<Member>.<Name>`, and `TaskFailed`, which
    /// has no `<Name>`.
    values: BTreeMap<String, ExprValue>,
    /// Why the producer's `TaskFailed` list was not built (see
    /// [`StepInputs::add_producer_within`]): it is concrete, so nothing
    /// waits on it, but whatever is evaluated with it fails with this
    /// message.
    task_failed_refused: Option<String>,
    /// Path-typed `Output.<Name>` and `TaskParam.<Name>` keys: concrete, but
    /// derived on the worker host from the `Raw` twin, which `values` holds.
    derived: BTreeSet<String>,
    /// Why the producer's `TaskParam` lists were not built (see
    /// [`StepInputs::add_tasks_known_within`]): its `TaskParam` and
    /// `TaskRawParam` symbols are concrete, so nothing waits on them, but
    /// whatever is evaluated with them fails with this message.
    oversized: Option<String>,
    /// The bytes [`task_param_list_bytes`] counts for the `TaskParam` lists
    /// [`StepInputs::add_tasks_known_within`] built for the producer, and
    /// [`task_failed_bytes`] for the `TaskFailed` value
    /// [`StepInputs::add_producer_within`] built for it (0 otherwise),
    /// toward the total one `StepInputs` may hold.
    list_bytes: u128,
}

/// The concrete `Steps.*` values a Step's binding reads, assembled from its
/// producers with [`add_producer`](Self::add_producer).
///
/// Symbols are named `Steps.<Step>.<Member>.<Name>`, where `<Member>` is
/// `Output`, `RawOutput`, `TaskParam`, or `TaskRawParam`, and
/// `Steps.<Step>.TaskFailed` for a Step whose `onFailure` is `CONTINUE`. Values are in the
/// submission path context: a `PATH` or `LIST[PATH]` value is held only in
/// its `Raw` form, and the `Output` or `TaskParam` form is derived from it on
/// the worker host (RFC 0012 §Path values).
///
/// Each producer's values are shared, so a clone costs one pointer per
/// producer, not a copy of its values: the CLI clones a loop's inputs for
/// each iteration of each strand, and a strand loop's `TaskParam` lists
/// hold a value per strand.
#[derive(Debug, Clone, Default)]
pub struct StepInputs {
    producers: BTreeMap<String, std::sync::Arc<ProducerInputs>>,
}

impl StepInputs {
    /// No inputs.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add (or replace) producer `producer`'s values, typed as RFC 0011 §The
    /// `Steps.*` scope table types them.
    ///
    /// * [`ProducerState::Succeeded`]: `Output.<V>` and `RawOutput.<V>` for
    ///   each declared output: the value itself for a producer without a
    ///   `parameterSpace`, otherwise a list with one element per Task in
    ///   iteration order (`[]` for zero Tasks). Each value is converted to
    ///   the declared type. For a producer whose `onFailure` is `CONTINUE`,
    ///   `TaskFailed`, `false` for each Task: `false` itself without a
    ///   `parameterSpace`, otherwise a list with one element per Task (`[]`
    ///   for zero Tasks). Also everything [`ProducerState::TasksKnown`]
    ///   adds.
    /// * [`ProducerState::SucceededWithFailedTasks`]: `Output.<V>` and
    ///   `RawOutput.<V>` are `null` for each declared output, and
    ///   `TaskFailed` is the given flags, shaped as for `Succeeded`. Also
    ///   everything [`ProducerState::TasksKnown`] adds.
    /// * [`ProducerState::Given`]: as `Succeeded`, but only for the outputs
    ///   the Tasks' maps hold; any other declared output is not concrete,
    ///   and nor is `TaskFailed`.
    /// * [`ProducerState::TasksKnown`]: `TaskParam.<N>` and
    ///   `TaskRawParam.<N>` for each Task parameter, a list with one element
    ///   per Task, from the parameter space with chunking disabled. A
    ///   `CHUNK[INT]` parameter contributes one `int` per Task. This builds
    ///   one value per Task, memory linear in the Task count, before any
    ///   expression's memory limit applies; use
    ///   [`add_tasks_known_within`](Self::add_tasks_known_within) to refuse a
    ///   producer whose lists no expression could read.
    /// * [`ProducerState::Skipped`]: every symbol of the producer is `null`.
    ///   [`ProducerState::TasksKnown`] on a skipped producer is the same,
    ///   since its `TaskParam` is concrete as `null`.
    ///
    /// For a type that is or contains `path`, only the `Raw` form gets a
    /// value, in the Posix format the model evaluates in with its text
    /// unchanged, since the evaluator refuses a path in another format: a
    /// URI (`PathFormat::Uri`), and a Windows submitter's path stored
    /// through a WINDOWS-source rule (`PathFormat::Windows`), which a path
    /// operation such as `.name` then parses as a POSIX path (see
    /// `specs/model/job-creation.md`, StepInputs). The other form is
    /// concrete but derived on the worker host.
    ///
    /// Errors, each a [`ModelError::Compatibility`] (a caller error), when
    /// the state does not match the producer's binding (`Succeeded` needs a
    /// bound Step, `Given` and `SucceededWithFailedTasks` too, `TasksKnown`
    /// known Tasks or a skipped Step, `Skipped` a skipped Step), when
    /// `SucceededWithFailedTasks` is given for a producer whose `onFailure`
    /// is not `CONTINUE`, with flags not one per Task or none `true`, or
    /// with no flags (only [`add_producer_within`](Self::add_producer_within)
    /// takes none, over the limit), when `task_outputs` does not have one
    /// map per Task (or none, for a Step without output variables), when a Task lacks a declared output (under `Given`, one that
    /// another Task has), when a Task holds an [`ExprValue::Unresolved`]
    /// value, at any depth of a list (an output value is concrete), when a
    /// Task holds a value for a name the Step does not declare, or when a Task holds a value that
    /// does not convert to its type.
    ///
    /// A producer need not be a dependency of anything: job outputs read any
    /// Step.
    ///
    /// The `TaskParam` and `TaskFailed` lists are built whatever their size;
    /// use [`add_producer_within`](Self::add_producer_within) to bound them.
    pub fn add_producer(
        &mut self,
        producer: &Step,
        state: ProducerState<'_>,
    ) -> Result<(), ModelError> {
        let entry = Self::build_entry(producer, state, true, true, false)?;
        self.producers
            .insert(producer.name.clone(), std::sync::Arc::new(entry));
        Ok(())
    }

    /// The entry [`add_producer`](Self::add_producer) adds for `producer`,
    /// with its `TaskParam` lists only when `task_params`, and its
    /// `TaskFailed` only when `task_failed`. `bounded` is whether the
    /// lists are bounded by the expression memory limit
    /// ([`add_producer_within`](Self::add_producer_within)), which a caller
    /// error names. The state is checked either way.
    fn build_entry(
        producer: &Step,
        state: ProducerState<'_>,
        task_params: bool,
        task_failed: bool,
        bounded: bool,
    ) -> Result<ProducerInputs, ModelError> {
        let p = &producer.name;
        let mut entry = ProducerInputs::default();
        match state {
            ProducerState::Skipped => {
                if !matches!(producer.binding, StepBinding::Skipped) {
                    return Err(misuse(format!(
                        "Step '{p}' is not skipped, so it cannot be added as a skipped producer."
                    )));
                }
                entry.skipped = true;
            }
            // A skipped producer's TaskParam is concrete too, as `null`
            // (RFC 0011 §The `Steps.*` scope, Concreteness), and
            // `tasks_known` reports its zero Tasks.
            ProducerState::TasksKnown if matches!(producer.binding, StepBinding::Skipped) => {
                entry.skipped = true;
            }
            ProducerState::TasksKnown => {
                let Some(space) = known_parameter_space(producer) else {
                    return Err(misuse(format!(
                        "the Tasks of Step '{p}' are not known, so it cannot be added as a producer whose Tasks are known."
                    )));
                };
                if task_params {
                    add_task_params(&mut entry, space)?;
                }
            }
            ProducerState::Succeeded { task_outputs } | ProducerState::Given { task_outputs } => {
                let given = matches!(state, ProducerState::Given { .. });
                if !producer.binding.is_bound() {
                    let what = if given {
                        "be given outputs"
                    } else {
                        "have succeeded"
                    };
                    return Err(misuse(format!(
                        "Step '{p}' is not bound, so it cannot {what}."
                    )));
                }
                let space = producer.parameter_space.as_ref();
                let task_count = task_count(space)?;
                let no_outputs = producer.output_variables.is_none() && task_outputs.is_empty();
                if task_outputs.len() as u64 != task_count && !no_outputs {
                    return Err(misuse(format!(
                        "Step '{p}' has {task_count} Tasks, but outputs were given for {}.",
                        task_outputs.len()
                    )));
                }
                // A name the Step does not declare is a caller mistake; under
                // Given, a misspelled one would leave the declared output
                // unknown with no error.
                let declared = |name: &str| {
                    producer
                        .output_variables
                        .iter()
                        .flatten()
                        .any(|ov| ov.name == name)
                };
                for (i, outputs) in task_outputs.iter().enumerate() {
                    if let Some(name) = outputs.keys().find(|k| !declared(k)) {
                        return Err(misuse(format!(
                            "Task {i} of Step '{p}' has a value for '{name}', which is not an output variable of the Step."
                        )));
                    }
                }
                for ov in producer.output_variables.iter().flatten() {
                    // Under Given, an output no Task holds stays unknown.
                    if given
                        && !task_outputs.is_empty()
                        && task_outputs.iter().all(|o| !o.contains_key(&ov.name))
                    {
                        continue;
                    }
                    let ty = ov.param_type.expr_type();
                    let mut values = Vec::with_capacity(task_outputs.len());
                    for (i, outputs) in task_outputs.iter().enumerate() {
                        let Some(v) = outputs.get(&ov.name) else {
                            return Err(misuse(format!(
                                "Task {i} of Step '{p}' has no value for output '{}'.",
                                ov.name
                            )));
                        };
                        if contains_unresolved(v) {
                            return Err(misuse(format!(
                                "Task {i} of Step '{p}': output '{}' is unresolved; an output value must be concrete.",
                                ov.name
                            )));
                        }
                        values.push(conform(v.clone(), &ty).map_err(|e| {
                            misuse(format!(
                                "Task {i} of Step '{p}': output '{}' does not convert to {}: {e}",
                                ov.name,
                                ov.param_type.as_spec_str()
                            ))
                        })?);
                    }
                    let value = if space.is_some() {
                        // Only a Step a caller built can reach an error here
                        // (validation refuses a list output type in a Step
                        // with a parameter space beyond one level).
                        ExprValue::make_list(values, ty).map_err(|e| {
                            misuse(format!(
                                "Step '{p}': the per-Task list of output '{}' cannot be built: {e}",
                                ov.name
                            ))
                        })?
                    } else {
                        values.pop().expect("one Task")
                    };
                    let is_path = matches!(
                        ov.param_type,
                        JobParameterType::Path | JobParameterType::ListPath
                    );
                    insert(&mut entry, "Output", "RawOutput", &ov.name, value, is_path);
                }
                if producer.on_failure == StepFailurePolicy::Continue && !given && task_failed {
                    insert_task_failed(&mut entry, producer, task_count, None)?;
                }
                if task_params {
                    add_task_params(&mut entry, space)?;
                }
            }
            ProducerState::SucceededWithFailedTasks { task_failed: flags } => {
                if !producer.binding.is_bound() {
                    return Err(misuse(format!(
                        "Step '{p}' is not bound, so it cannot have succeeded."
                    )));
                }
                if producer.on_failure != StepFailurePolicy::Continue {
                    return Err(misuse(format!(
                        "Step '{p}' does not have onFailure: CONTINUE, so it cannot succeed with failed Tasks."
                    )));
                }
                let space = producer.parameter_space.as_ref();
                let task_count = task_count(space)?;
                match flags {
                    Some(flags) if flags.len() as u64 != task_count => {
                        return Err(misuse(format!(
                            "Step '{p}' has {task_count} Tasks, but failure flags were given for {}.",
                            flags.len()
                        )));
                    }
                    Some(flags) if !flags.contains(&true) => {
                        return Err(misuse(format!(
                            "Step '{p}': no Task is flagged as failed; give a Step whose Tasks all succeeded as succeeded, with their outputs."
                        )));
                    }
                    None if task_failed && bounded => {
                        return Err(misuse(format!(
                            "Step '{p}': its failure flags were not given, but its TaskFailed fits the expression memory limit, so they must be."
                        )));
                    }
                    None if task_failed => {
                        return Err(misuse(format!(
                            "Step '{p}': its failure flags were not given, but add_producer builds its TaskFailed whatever its size, so they must be; add_producer_within accepts them missing when its TaskFailed is over the expression memory limit."
                        )));
                    }
                    _ => {}
                }
                // Every output is `null`, in both forms, as a skipped
                // Step's is: there is no value to derive on the host.
                for ov in producer.output_variables.iter().flatten() {
                    for member in ["Output", "RawOutput"] {
                        entry
                            .values
                            .insert(format!("{member}.{}", ov.name), ExprValue::Null);
                    }
                }
                if let Some(flags) = flags.filter(|_| task_failed) {
                    insert_task_failed(&mut entry, producer, task_count, Some(flags))?;
                }
                if task_params {
                    add_task_params(&mut entry, space)?;
                }
            }
        }
        Ok(entry)
    }

    /// Add (or replace) loop `producer`'s values (RFC 0013 §`Steps.*` in and
    /// around a loop): `Output.<V>` and `RawOutput.<V>` for each declared
    /// loop output, set to the value itself for a loop without a
    /// `parameterSpace`, which has no Tasks, and for a loop with one the
    /// list over its strands; and, for a loop with one, `TaskParam.<N>` and
    /// `TaskRawParam.<N>` for each loop parameter, a list with one element
    /// per strand in parameter-space iteration order.
    ///
    /// * [`LoopProducerState::StrandsKnown`]: the `TaskParam` lists of a
    ///   loop with a `parameterSpace` whose strands are known
    ///   ([`Loop::strands_known`]).
    /// * [`LoopProducerState::Succeeded`]: each value of `outputs`, converted
    ///   to its output's type ([`Loop::output_expr_type`]), and the
    ///   `TaskParam` lists. A `LAST` output may be `null` only for a `while`
    ///   loop without a `parameterSpace` (after zero iterations): an `until`
    ///   loop that succeeded ran at least one. For a type that is or
    ///   contains `path`, only `RawOutput` gets the value, and `Output` is
    ///   derived on the worker host, as for a Step's output; a `null` sets
    ///   both.
    /// * [`LoopProducerState::Given`]: as `Succeeded`, but only for the
    ///   outputs `outputs` holds; any other declared output is not concrete.
    /// * [`LoopProducerState::Skipped`]: every symbol of the loop is `null`.
    ///
    /// Errors, each a [`ModelError::Compatibility`] (a caller error), when the
    /// state does not match the loop's binding (`Succeeded` and `Given` need
    /// a bound loop, `StrandsKnown` known strands, `Skipped` a skipped one),
    /// when `outputs` lacks a declared output under `Succeeded`, when it
    /// holds a name the loop does not declare, when it holds an
    /// [`ExprValue::Unresolved`] value, at any depth of a list, or when it
    /// holds a value that does not convert to its type.
    ///
    /// The `TaskParam` lists are built whatever their size; use
    /// [`add_loop_producer_within`](Self::add_loop_producer_within) to bound
    /// them.
    pub fn add_loop_producer(
        &mut self,
        producer: &Loop,
        state: LoopProducerState<'_>,
    ) -> Result<(), ModelError> {
        let entry = Self::build_loop_entry(producer, state, LoopLists::Unbounded)?;
        self.insert_loop_entry(producer, state, LoopLists::Unbounded, entry);
        Ok(())
    }

    /// [`add_loop_producer`](Self::add_loop_producer), except that the
    /// loop's `TaskParam` and `TaskRawParam` lists are not built when they
    /// could need more than the expression memory limit
    /// `max_eval_memory_bytes` (`None` is EXPR's default), alone or with the
    /// lists this `StepInputs` already holds, counted as a Step's are
    /// ([`add_producer_within`](Self::add_producer_within)): the symbols are
    /// then concrete and refused ([`refusal`](Self::refusal)).
    pub fn add_loop_producer_within(
        &mut self,
        producer: &Loop,
        state: LoopProducerState<'_>,
        max_eval_memory_bytes: Option<usize>,
    ) -> Result<(), ModelError> {
        let limit = max_eval_memory_bytes.unwrap_or(openjd_expr::DEFAULT_MEMORY_LIMIT) as u128;
        let held = self
            .producers
            .iter()
            .filter(|(name, _)| **name != producer.name)
            .map(|(_, entry)| entry.list_bytes)
            .sum::<u128>();
        let lists = LoopLists::Within { limit, held };
        let entry = Self::build_loop_entry(producer, state, lists)?;
        self.insert_loop_entry(producer, state, lists, entry);
        Ok(())
    }

    /// Add loop `producer`'s outputs, as
    /// [`add_loop_producer`](Self::add_loop_producer) does for
    /// [`LoopProducerState::Succeeded`] and [`LoopProducerState::Given`],
    /// without building its `TaskParam` and `TaskRawParam` lists: the lists
    /// this `StepInputs` already holds for it (from
    /// [`LoopProducerState::StrandsKnown`]) are kept, and otherwise its
    /// `TaskParam` symbols stay not concrete, for a caller that builds the
    /// lists only when something reads them. A later `StrandsKnown` add
    /// keeps these outputs. Errors as `add_loop_producer` does, and for any
    /// other state.
    pub fn add_loop_outputs(
        &mut self,
        producer: &Loop,
        state: LoopProducerState<'_>,
    ) -> Result<(), ModelError> {
        if !matches!(
            state,
            LoopProducerState::Succeeded { .. } | LoopProducerState::Given { .. }
        ) {
            return Err(misuse(format!(
                "loop '{}': only a loop that succeeded or was given outputs can have its outputs added alone.",
                producer.name
            )));
        }
        let entry = Self::build_loop_entry(producer, state, LoopLists::NotBuilt)?;
        self.insert_loop_entry(producer, state, LoopLists::NotBuilt, entry);
        Ok(())
    }

    /// Insert a loop's entry. Under `StrandsKnown` the outputs of the entry
    /// it replaces are kept, and when `lists` is
    /// [`NotBuilt`](LoopLists::NotBuilt) its `TaskParam` lists (or their
    /// refusal and bytes) are; otherwise the new entry replaces it whole.
    fn insert_loop_entry(
        &mut self,
        producer: &Loop,
        state: LoopProducerState<'_>,
        lists: LoopLists,
        mut entry: ProducerInputs,
    ) {
        let keep: Option<fn(&str) -> bool> = match (state, lists) {
            (LoopProducerState::Skipped, _) => None,
            (LoopProducerState::StrandsKnown, _) => Some(|k| !is_task_param_key(k)),
            (_, LoopLists::NotBuilt) => Some(is_task_param_key),
            _ => None,
        };
        if let (Some(keep), Some(old)) = (keep, self.producers.get(&producer.name)) {
            if !old.skipped {
                for (k, v) in old.values.iter().filter(|(k, _)| keep(k)) {
                    entry.values.entry(k.clone()).or_insert_with(|| v.clone());
                }
                entry
                    .derived
                    .extend(old.derived.iter().filter(|k| keep(k)).cloned());
                if matches!(lists, LoopLists::NotBuilt) {
                    entry.oversized.clone_from(&old.oversized);
                    entry.list_bytes = old.list_bytes;
                }
            }
        }
        self.producers
            .insert(producer.name.clone(), std::sync::Arc::new(entry));
    }

    /// The entry [`add_loop_producer`](Self::add_loop_producer) adds for
    /// `producer`, with its `TaskParam` lists bounded by `bound`, the limit
    /// and the bytes other producers' lists hold, when it is given.
    fn build_loop_entry(
        producer: &Loop,
        state: LoopProducerState<'_>,
        lists: LoopLists,
    ) -> Result<ProducerInputs, ModelError> {
        let p = &producer.name;
        let mut entry = ProducerInputs::default();
        // A loop with a parameterSpace whose strands are known has
        // `TaskParam` lists, in every state but `Skipped`.
        let add_strand_params = |entry: &mut ProducerInputs| -> Result<(), ModelError> {
            let Some(Some(space)) = producer.strands_known() else {
                return Ok(());
            };
            if matches!(lists, LoopLists::NotBuilt) {
                return Ok(());
            }
            let strands = crate::step_param_space::StepParameterSpaceIterator::new(space)?.len();
            if let LoopLists::Within { limit, held } = lists {
                // The messages are a Step's (`task_param_bound_of`), for a loop.
                match task_param_list_bytes(space, strands, limit) {
                    Some(needed) if fits_with(needed, held, limit) => entry.list_bytes = needed,
                    Some(needed) => {
                        entry.oversized = Some(format!(
                            "loop '{p}' has {strands} strands, so its Steps.{p}.TaskParam lists need {needed} bytes together, and with the {held} bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of {limit} bytes; they are not built, and no expression can read them."
                        ));
                        return Ok(());
                    }
                    None => {
                        entry.oversized = Some(format!(
                            "loop '{p}' has {strands} strands, so its Steps.{p}.TaskParam lists need more than the expression memory limit of {limit} bytes together; they are not built, and no expression can read them."
                        ));
                        return Ok(());
                    }
                }
            }
            add_task_params(entry, Some(space))
        };
        match state {
            LoopProducerState::StrandsKnown => {
                if !matches!(producer.strands_known(), Some(Some(_))) {
                    return Err(misuse(format!(
                        "loop '{p}' has no parameterSpace whose strands are known, so it cannot be added as a loop whose strands are known."
                    )));
                }
                add_strand_params(&mut entry)?;
            }
            LoopProducerState::Skipped => {
                if !matches!(producer.binding, LoopBinding::Skipped) {
                    return Err(misuse(format!(
                        "loop '{p}' is not skipped, so it cannot be added as a skipped producer."
                    )));
                }
                entry.skipped = true;
            }
            LoopProducerState::Succeeded { outputs } | LoopProducerState::Given { outputs } => {
                let given = matches!(state, LoopProducerState::Given { .. });
                if !matches!(producer.binding, LoopBinding::Bound(_)) {
                    let what = if given {
                        "be given outputs"
                    } else {
                        "have succeeded"
                    };
                    return Err(misuse(format!(
                        "loop '{p}' is not bound, so it cannot {what}."
                    )));
                }
                if let Some(name) = outputs
                    .keys()
                    .find(|k| producer.output_variable(k).is_none())
                {
                    return Err(misuse(format!(
                        "loop '{p}' has a value for '{name}', which is not an output of the loop."
                    )));
                }
                // The number of strands of a loop with a parameterSpace.
                let strand_count = match producer.strands_known() {
                    Some(Some(space)) => {
                        Some(crate::step_param_space::StepParameterSpaceIterator::new(space)?.len())
                    }
                    _ => None,
                };
                for ov in &producer.output_variables {
                    let ty = producer.output_expr_type(ov);
                    let Some(v) = outputs.get(&ov.name) else {
                        // Under Given, an output not given stays unknown.
                        if given {
                            continue;
                        }
                        return Err(misuse(format!(
                            "loop '{p}' has no value for output '{}'.",
                            ov.name
                        )));
                    };
                    if contains_unresolved(v) {
                        return Err(misuse(format!(
                            "loop '{p}': output '{}' is unresolved; an output value must be concrete.",
                            ov.name
                        )));
                    }
                    let is_path = matches!(
                        ov.param_type,
                        JobParameterType::Path | JobParameterType::ListPath
                    );
                    if matches!(v, ExprValue::Null) {
                        // RFC 0013 §`Steps.*` in and around a loop: each
                        // output of a loop with a parameterSpace that is not
                        // skipped is a list over its strands.
                        if producer.has_parameter_space {
                            return Err(misuse(format!(
                                "loop '{p}': output '{}' is null; a loop with a parameterSpace has a list over its strands for each output.",
                                ov.name
                            )));
                        }
                        // An `until` loop that succeeded ran at least one
                        // iteration, so its LAST outputs have values. A
                        // caller simulating a loop (`Given`) may still give
                        // `null` for the type `T?` a `while` loop or an
                        // `enableIf` gives a LAST output; that caller checks
                        // which (the CLI's `--step-inputs` does).
                        if !given && producer.condition == super::LoopCondition::Until {
                            return Err(misuse(format!(
                                "loop '{p}': LAST output '{}' is null; an until loop that succeeded ran at least one iteration, so it has a value.",
                                ov.name
                            )));
                        }
                        if ov.collect == crate::types::OutputCollectMode::Append {
                            return Err(misuse(format!(
                                "loop '{p}': APPEND output '{}' is null; {}",
                                ov.name,
                                if given {
                                    "an APPEND output is a list."
                                } else {
                                    "a loop that succeeded has a list."
                                }
                            )));
                        }
                        insert(
                            &mut entry,
                            "Output",
                            "RawOutput",
                            &ov.name,
                            ExprValue::Null,
                            false,
                        );
                        continue;
                    }
                    let value = conform(v.clone(), &ty).map_err(|e| {
                        let to = if producer.has_parameter_space {
                            format!("a list over the strands of {}", ov.param_type.as_spec_str())
                        } else {
                            ov.param_type.as_spec_str().to_string()
                        };
                        misuse(format!(
                            "loop '{p}': output '{}' does not convert to {to}: {e}",
                            ov.name
                        ))
                    })?;
                    // One value per strand, as a Step has one per Task. The
                    // CLI's `--step-inputs` (`supplied_loop_outputs`) refuses
                    // a list of another length first, with its own message.
                    if let (Some(n), Some(len)) = (strand_count, value.list_len()) {
                        if u64::try_from(len).ok() != Some(n) {
                            return Err(misuse(format!(
                                "loop '{p}' has {n} strand{}, but output '{}' was given {len} value{}.",
                                if n == 1 { "" } else { "s" },
                                ov.name,
                                if len == 1 { "" } else { "s" }
                            )));
                        }
                    }
                    insert(&mut entry, "Output", "RawOutput", &ov.name, value, is_path);
                }
                add_strand_params(&mut entry)?;
            }
        }
        Ok(entry)
    }

    /// The concrete value of `symbol` (`Steps.<Step>.<Member>.<Name>`, or
    /// `Steps.<Step>.TaskFailed`):
    /// `null` for any symbol of a skipped producer. `None` when it is not
    /// concrete, and for a path-typed `Output` or `TaskParam`, which is
    /// derived from its `Raw` twin on the worker host (see
    /// [`is_concrete`](Self::is_concrete)).
    pub fn get(&self, symbol: &str) -> Option<&ExprValue> {
        let (p, key) = split_symbol(symbol)?;
        let entry = self.producers.get(p)?;
        if entry.skipped {
            return Some(&NULL);
        }
        entry.values.get(key)
    }

    /// Whether `symbol` is concrete: it has a value, it is a path-typed
    /// `Output` or `TaskParam` whose `Raw` twin has one, or its value was
    /// refused (see [`refusal`](Self::refusal)).
    pub fn is_concrete(&self, symbol: &str) -> bool {
        let Some((p, key)) = split_symbol(symbol) else {
            return false;
        };
        self.producers.get(p).is_some_and(|entry| {
            entry.skipped
                || entry.values.contains_key(key)
                || entry.derived.contains(key)
                || (entry.oversized.is_some() && is_task_param_key(key))
                || (entry.task_failed_refused.is_some() && key == TASK_FAILED)
        })
    }

    /// Why `symbol` has no value although it is concrete, when it is a
    /// `TaskParam`, `TaskRawParam` or `TaskFailed` symbol of a producer
    /// added with [`add_producer_within`](Self::add_producer_within) (or
    /// [`add_tasks_known_within`](Self::add_tasks_known_within)) whose lists
    /// were not built: an expression that reads it, in a group, a
    /// job output, a loop boundary or a Step's script, fails with
    /// `'<symbol>' cannot be read: <this message>` when it reads it. One that
    /// only mentions it, in a branch it does not take, does not fail.
    pub fn refusal(&self, symbol: &str) -> Option<&str> {
        let (p, key) = split_symbol(symbol)?;
        let entry = self.producers.get(p)?;
        if is_task_param_key(key) {
            entry.oversized.as_deref()
        } else if key == TASK_FAILED {
            entry.task_failed_refused.as_deref()
        } else {
            None
        }
    }

    /// Put `symbol` into `symtab` for an expression to read: its value if
    /// it has one, or, if its value was refused (see
    /// [`refusal`](Self::refusal)), a refused symbol
    /// (`SymbolTable::set_refused`) that fails only the expression that
    /// reads it. Nothing otherwise.
    pub(crate) fn put(
        &self,
        symbol: &str,
        symtab: &mut openjd_expr::SymbolTable,
    ) -> Result<(), openjd_expr::symbol_table::SymbolTableError> {
        if let Some(v) = self.get(symbol) {
            symtab.set(symbol, v.clone())
        } else if let Some(why) = self.refusal(symbol) {
            symtab.set_refused(symbol, why)
        } else {
            Ok(())
        }
    }

    /// The names of the producers added, sorted.
    pub fn producers(&self) -> impl Iterator<Item = &str> {
        self.producers.keys().map(String::as_str)
    }

    /// [`add_producer`](Self::add_producer), except that the producer's
    /// `TaskParam` and `TaskRawParam` lists are not built when they could
    /// need more than the expression memory limit `max_eval_memory_bytes`
    /// (`CallerLimits::max_eval_memory_bytes`; `None` is EXPR's default of
    /// 100,000,000 bytes), alone or with the lists this `StepInputs` already
    /// holds from other producers added with a bound. Its outputs (for
    /// `Succeeded`, `SucceededWithFailedTasks` and `Given`) are added either
    /// way. A list is counted as
    /// EXPR counts it when an expression reads it, even for one element
    /// (RFC 0011 §Limits item 2): 64 bytes for each list and, per Task, 8
    /// for an `INT`, 24 and its spelling for a `FLOAT`, or a string's size
    /// and length (see `specs/model/job-creation.md`).
    ///
    /// The `TaskFailed` value of a producer whose `onFailure` is `CONTINUE`
    /// (`Succeeded` and `SucceededWithFailedTasks`) is bounded the same
    /// way, charged [`TASK_FAILED_FLAG_BYTES`] a flag (and 64 for a
    /// `list[bool]`), its worst cost on the paths a flag travels rather
    /// than the one byte EXPR counts, after the producer's own `TaskParam`
    /// lists when those are built, and with every list this `StepInputs`
    /// holds: when it would take the
    /// total over the limit it is not built, and `Steps.<Step>.TaskFailed`
    /// is concrete and refused as the `TaskParam` symbols are. A Step whose
    /// Sessions could not enter an Environment has a failed flag for every
    /// Task, including the ones that never ran, so its Task count alone sets
    /// this list's size: a caller that builds the flags first checks
    /// [`task_failed_fits`], and gives `SucceededWithFailedTasks` no flags
    /// when it is `false`.
    ///
    /// The lists not built keep a very large parameter space, many or long
    /// values, or many producers from exhausting memory: the symbols are
    /// concrete with no value, and [`refusal`](Self::refusal) gives the
    /// message that whatever is evaluated with them fails with, naming the
    /// producer, its Task count, the bytes needed (and those already held)
    /// and the limit. So a reader fails only when it is evaluated, at the
    /// stage that evaluates it; a skipped one never does. The total is an
    /// openjd-rs limit that the RFCs do not state: which of two producers
    /// is refused depends on the order they are added in.
    pub fn add_producer_within(
        &mut self,
        producer: &Step,
        state: ProducerState<'_>,
        max_eval_memory_bytes: Option<usize>,
    ) -> Result<(), ModelError> {
        let bound = self.task_param_bound(producer, max_eval_memory_bytes);
        let list_bytes = match bound {
            Bound::Fits(needed) => needed,
            Bound::Refused(_) => 0,
        };
        let task_failed_bound =
            self.task_failed_bound(producer, state, list_bytes, max_eval_memory_bytes);
        let mut entry = Self::build_entry(
            producer,
            state,
            matches!(bound, Bound::Fits(_)),
            matches!(task_failed_bound, Bound::Fits(_)),
            true,
        )?;
        match bound {
            Bound::Fits(needed) => entry.list_bytes = needed,
            Bound::Refused(message) if !entry.skipped => entry.oversized = Some(message),
            Bound::Refused(_) => {}
        }
        match task_failed_bound {
            Bound::Fits(needed) => entry.list_bytes += needed,
            Bound::Refused(message) => entry.task_failed_refused = Some(message),
        }
        self.producers
            .insert(producer.name.clone(), std::sync::Arc::new(entry));
        Ok(())
    }

    /// [`add_producer_within`](Self::add_producer_within) with
    /// [`ProducerState::TasksKnown`].
    pub fn add_tasks_known_within(
        &mut self,
        producer: &Step,
        max_eval_memory_bytes: Option<usize>,
    ) -> Result<(), ModelError> {
        self.add_producer_within(producer, ProducerState::TasksKnown, max_eval_memory_bytes)
    }

    /// Whether `producer`'s `TaskFailed` value, which `state` gives a
    /// producer whose `onFailure` is `CONTINUE` once it has succeeded, fits
    /// ([`task_failed_charge`](Self::task_failed_charge)). `Fits(0)` when
    /// `state` gives no `TaskFailed`.
    fn task_failed_bound(
        &self,
        producer: &Step,
        state: ProducerState<'_>,
        list_bytes: u128,
        max_eval_memory_bytes: Option<usize>,
    ) -> Bound {
        let gives = producer.on_failure == StepFailurePolicy::Continue
            && producer.binding.is_bound()
            && matches!(
                state,
                ProducerState::Succeeded { .. } | ProducerState::SucceededWithFailedTasks { .. }
            );
        if !gives {
            return Bound::Fits(0);
        }
        self.task_failed_charge(producer, list_bytes, max_eval_memory_bytes)
    }

    /// Whether [`add_producer_within`](Self::add_producer_within) would
    /// build `producer`'s `TaskFailed` value if it were added to this
    /// `StepInputs` now as `Succeeded` or `SucceededWithFailedTasks`: the
    /// same charge (`task_failed_charge`, private) with
    /// the producer's own `TaskParam` lists counted only when they would be
    /// built, and every list held from other producers. A caller that
    /// builds the flags first (a CLI that records which Tasks failed) asks
    /// this just before adding the producer, and gives
    /// [`ProducerState::SucceededWithFailedTasks`] its flags exactly when
    /// it is `true`.
    #[must_use]
    pub fn task_failed_fits_within(
        &self,
        producer: &Step,
        max_eval_memory_bytes: Option<usize>,
    ) -> bool {
        let list_bytes = match self.task_param_bound(producer, max_eval_memory_bytes) {
            Bound::Fits(needed) => needed,
            Bound::Refused(_) => 0,
        };
        matches!(
            self.task_failed_charge(producer, list_bytes, max_eval_memory_bytes),
            Bound::Fits(_)
        )
    }

    /// The one charge for a `TaskFailed` value: `producer`'s, charged
    /// [`task_failed_bytes`], fits the limit with `list_bytes` (the bytes
    /// of its own `TaskParam` lists that are built, 0 when they are not)
    /// and the lists this `StepInputs` holds from other producers.
    /// `Fits(0)` for a producer whose Tasks are not known.
    fn task_failed_charge(
        &self,
        producer: &Step,
        list_bytes: u128,
        max_eval_memory_bytes: Option<usize>,
    ) -> Bound {
        let Some(tasks) = producer.tasks_known() else {
            return Bound::Fits(0);
        };
        let limit = max_eval_memory_bytes.unwrap_or(openjd_expr::DEFAULT_MEMORY_LIMIT) as u128;
        let needed = task_failed_bytes(producer);
        let others = self.held_bytes_except(producer);
        if fits_with(needed, others + list_bytes, limit) {
            return Bound::Fits(needed);
        }
        let p = &producer.name;
        let what = if producer.parameter_space.is_some() {
            format!("Step '{p}' has {tasks} Tasks, so its Steps.{p}.TaskFailed list needs {needed} bytes")
        } else {
            format!(
                "Step '{p}' has one Task, so its Steps.{p}.TaskFailed value needs {needed} bytes"
            )
        };
        // Name what is held: the producer's own TaskParam lists, and other
        // Steps' lists.
        let own = format!("its own TaskParam lists of {list_bytes} bytes");
        let other = format!(
            "the {others} bytes of other Steps' TaskParam and TaskFailed lists already built"
        );
        let with = match (list_bytes, others) {
            (0, 0) => ",".to_string(),
            (_, 0) => format!(", and with {own} that is"),
            (0, _) => format!(", and with {other} that is"),
            _ => format!(", and with {own} and {other} that is"),
        };
        Bound::Refused(format!(
            "{what}{with} more than the expression memory limit of {limit} bytes; it is not built, and no expression can read it."
        ))
    }

    /// The bytes of the `TaskParam` and `TaskFailed` lists this
    /// `StepInputs` holds from producers other than `producer`.
    fn held_bytes_except(&self, producer: &Step) -> u128 {
        self.producers
            .iter()
            .filter(|(name, _)| **name != producer.name)
            .map(|(_, entry)| entry.list_bytes)
            .sum()
    }

    /// Whether `producer`'s `TaskParam` lists fit the limit with those this
    /// `StepInputs` holds from other producers.
    fn task_param_bound(&self, producer: &Step, max_eval_memory_bytes: Option<usize>) -> Bound {
        let limit = max_eval_memory_bytes.unwrap_or(openjd_expr::DEFAULT_MEMORY_LIMIT) as u128;
        let Some((tasks, needed)) = task_param_needs(producer, limit) else {
            return Bound::Fits(0);
        };
        self.task_param_bound_of(producer, tasks, needed, limit)
    }

    /// [`task_param_bound`](Self::task_param_bound) for a producer of
    /// `tasks` Tasks whose lists are known to need `needed` bytes (`None`:
    /// more than `limit`).
    fn task_param_bound_of(
        &self,
        producer: &Step,
        tasks: u64,
        needed: Option<u128>,
        limit: u128,
    ) -> Bound {
        let p = &producer.name;
        let Some(needed) = needed else {
            return Bound::Refused(format!(
                "Step '{p}' has {tasks} Tasks, so its Steps.{p}.TaskParam lists need more than the expression memory limit of {limit} bytes together; they are not built, and no expression can read them."
            ));
        };
        let held = self.held_bytes_except(producer);
        if !fits_with(needed, held, limit) {
            Bound::Refused(format!(
                "Step '{p}' has {tasks} Tasks, so its Steps.{p}.TaskParam lists need {needed} bytes together, and with the {held} bytes of other Steps' TaskParam and TaskFailed lists already built that is more than the expression memory limit of {limit} bytes; they are not built, and no expression can read them."
            ))
        } else {
            Bound::Fits(needed)
        }
    }

    /// [`add_tasks_known_within`](Self::add_tasks_known_within), copying the
    /// producer's values from `cache` and adding them to `cache` first if it
    /// does not hold them. Building a producer's `TaskParam` lists walks its
    /// whole parameter space, so `create_job` and `start_iteration`, which
    /// add the same producer for each consumer, build them once. The caller
    /// keeps `cache` only while `producer` cannot change. The lists count
    /// against the limit with those this `StepInputs` holds too, so one that
    /// starts with other producers' lists (an iteration's instance, cloned
    /// from its loop's inputs) also holds at most the limit.
    pub(crate) fn add_tasks_known_cached(
        &mut self,
        producer: &Step,
        cache: &mut StepInputs,
        max_eval_memory_bytes: Option<usize>,
    ) -> Result<(), ModelError> {
        if !cache.producers.contains_key(&producer.name) {
            cache.add_tasks_known_within(producer, max_eval_memory_bytes)?;
        }
        let entry = &cache.producers[&producer.name];
        // The cache counted the lists it built; a refused or skipped entry
        // is copied as it is. Nothing is walked again.
        let refused = (entry.oversized.is_none() && !entry.skipped)
            .then(|| {
                let limit =
                    max_eval_memory_bytes.unwrap_or(openjd_expr::DEFAULT_MEMORY_LIMIT) as u128;
                let tasks = producer.tasks_known().unwrap_or(0);
                match self.task_param_bound_of(producer, tasks, Some(entry.list_bytes), limit) {
                    Bound::Refused(message) => Some(message),
                    Bound::Fits(_) => None,
                }
            })
            .flatten();
        let entry = match refused {
            Some(message) => std::sync::Arc::new(ProducerInputs {
                oversized: Some(message),
                ..Default::default()
            }),
            // Shared with the cache, not copied.
            None => std::sync::Arc::clone(entry),
        };
        self.producers.insert(producer.name.clone(), entry);
        Ok(())
    }
}

/// Whether a producer's `TaskParam` lists, or its `TaskFailed` value, are
/// built ([`StepInputs::add_producer_within`]).
enum Bound {
    /// They fit, needing this many bytes.
    Fits(u128),
    /// They are not built, for this reason.
    Refused(String),
}

/// A producer's Task count and the bytes [`task_param_list_bytes`] counts
/// for its `TaskParam` lists (`None` when they are more than `limit`), or
/// `None` when no lists would be built: it is skipped, or its Tasks are not
/// known (see [`StepInputs::add_producer_within`]).
fn task_param_needs(producer: &Step, limit: u128) -> Option<(u64, Option<u128>)> {
    if matches!(producer.binding, StepBinding::Skipped) {
        return None;
    }
    let tasks = producer.tasks_known()?;
    let needed = match known_parameter_space(producer).flatten() {
        Some(space) => task_param_list_bytes(space, tasks, limit),
        None => Some(0),
    };
    Some((tasks, needed))
}

/// The bytes EXPR counts (`ExprValue::memory_size`) for all of `space`'s
/// `TaskParam` lists of `tasks` values together, or `None` when they are
/// more than `limit`: for each Task parameter, 64 for the list and, per
/// Task, 8 for an `INT` or `CHUNK[INT]` value, a `Float64`'s size and the
/// length of a `FLOAT`'s spelling, if it keeps one, or a `String`'s size
/// and the length of a `STRING` or `PATH` value: what the lists hold, which
/// for spelled floats is more than EXPR charges to read them. Counting the sum, not each list, bounds what
/// [`add_task_params`] builds whatever the parameters' number and values.
///
/// When every parameter's values have one size the count is arithmetic.
/// Otherwise the space is walked, without building anything, and the walk
/// stops once the count passes `limit`, so it costs at most about `limit /
/// 8` Tasks, no more than building the lists would.
fn task_param_list_bytes(space: &StepParameterSpace, tasks: u64, limit: u128) -> Option<u128> {
    let sizes: Vec<(usize, usize)> = space
        .task_parameter_definitions
        .values()
        .map(|p| match p {
            TaskParameter::Int { .. } | TaskParameter::ChunkInt { .. } => (8, 8),
            TaskParameter::Float { range } => min_max(range.iter().map(float_bytes)),
            TaskParameter::String { range } | TaskParameter::Path { range } => min_max(
                range
                    .iter()
                    .map(|v| std::mem::size_of::<String>() + v.len()),
            ),
        })
        .collect();
    let lists = 64 * sizes.len() as u128;
    let total = |per_task: u128| lists + u128::from(tasks) * per_task;
    let low = total(sizes.iter().map(|(lo, _)| *lo as u128).sum());
    let high = total(sizes.iter().map(|(_, hi)| *hi as u128).sum());
    if low > limit {
        return None;
    }
    if low == high {
        return Some(low);
    }
    // Walk the Tasks, counting what each value adds over its column's
    // smallest.
    let walk = StepParameterSpaceIterator::new_with_chunk_override(space, Some(1)).ok()?;
    let mut count = low;
    for set in walk {
        for ((name, _), (lo, hi)) in space.task_parameter_definitions.iter().zip(&sizes) {
            if lo == hi {
                continue;
            }
            if let Some(v) = set.get(name.as_str()) {
                count += task_param_value_bytes(&v.value).saturating_sub(*lo) as u128;
            }
        }
        if count > limit {
            return None;
        }
    }
    Some(count)
}

/// The bytes a `STRING`, `PATH` or `FLOAT` value counts in a `TaskParam`
/// list (see [`task_param_list_bytes`], which walks only those columns: an
/// `INT` column's values all have one size).
fn task_param_value_bytes(value: &ExprValue) -> usize {
    match value {
        ExprValue::String(s) | ExprValue::Path { value: s, .. } => {
            std::mem::size_of::<String>() + s.len()
        }
        ExprValue::Float(f) => float_bytes(f),
        _ => 0,
    }
}

/// What a `FLOAT` element holds: a `Float64` and its spelling, if it keeps
/// one (`ExprValue::memory_size` of the scalar, less the `ExprValue`).
/// EXPR counts a `float` list without the spellings, so for a list of
/// spelled values this is more than EXPR charges to read it.
fn float_bytes(f: &Float64) -> usize {
    std::mem::size_of::<Float64>()
        + (ExprValue::Float(f.clone()).memory_size() - std::mem::size_of::<ExprValue>())
}

/// The smallest and largest of `sizes`, or `(0, 0)` for none.
fn min_max(sizes: impl Iterator<Item = usize>) -> (usize, usize) {
    sizes
        .fold(None, |acc: Option<(usize, usize)>, n| match acc {
            None => Some((n, n)),
            Some((lo, hi)) => Some((lo.min(n), hi.max(n))),
        })
        .unwrap_or((0, 0))
}

/// Whether `key` (`Member.Name`) is a `TaskParam` or `TaskRawParam` key.
fn is_task_param_key(key: &str) -> bool {
    key.starts_with("TaskParam.") || key.starts_with("TaskRawParam.")
}

/// Whether `value` is, or holds at any depth, an `ExprValue::Unresolved`.
/// `make_list` refuses one inside a list, but a caller can build a
/// `ListList` directly.
pub(crate) fn contains_unresolved(value: &ExprValue) -> bool {
    match value {
        ExprValue::Unresolved(_) => true,
        ExprValue::ListList(items, _, _) => items.iter().any(contains_unresolved),
        _ => false,
    }
}

fn misuse(message: String) -> ModelError {
    ModelError::Compatibility(message)
}

/// `("P", "Member.Name")` for `Steps.P.Member.Name`, and `("P",
/// "TaskFailed")` for `Steps.P.TaskFailed`.
fn split_symbol(symbol: &str) -> Option<(&str, &str)> {
    let rest = symbol.strip_prefix("Steps.")?;
    let (p, key) = rest.split_once('.')?;
    if key == TASK_FAILED {
        return Some((p, key));
    }
    // `Member.Name`, with nothing after the name.
    let (_, name) = key.split_once('.')?;
    (!name.contains('.')).then_some((p, key))
}

/// The `Steps.<Step>` member that is a value itself, with no `<Name>`.
const TASK_FAILED: &str = "TaskFailed";

/// What one `Steps.<Step>.TaskFailed` flag is charged against the
/// expression memory limit: its worst measured cost on a path a flag
/// travels, rounded up, not the one byte EXPR counts for it. The worst path
/// is a consumer whose Action reads the value: `attach_step_inputs` gives it
/// the whole list in its `resolved_symtab`, a JSON value, which peaks at up
/// to about 290 bytes a flag while the Session decodes it (see
/// `specs/model/job-creation.md` for the measurements). The value is
/// charged after the producer's own `TaskParam` lists when they are built
/// (64 bytes and 8 a Task for an `INT` or `CHUNK[INT]` parameter), so at
/// the default limit of 100,000,000 bytes, with no other producer's lists
/// held, a Step with one such parameter has a `TaskFailed` of at most
/// 192,307 Tasks (`(100,000,000 - 128) / 520`) and one with two at most
/// 189,393. Lists other producers hold lower that count; when they refuse
/// the Step's own `TaskParam` lists, those are not counted, and the count
/// is at most 195,312 (`(100,000,000 - 64) / 512`).
pub const TASK_FAILED_FLAG_BYTES: u128 = 512;

/// The bytes `producer`'s `Steps.<Step>.TaskFailed` value is charged:
/// for a Step with a `parameterSpace`, a `list[bool]` of one flag per Task,
/// 64 bytes and [`TASK_FAILED_FLAG_BYTES`] per flag; for one without, one
/// flag. Zero for a producer whose Tasks are not known.
fn task_failed_bytes(producer: &Step) -> u128 {
    match (producer.parameter_space.is_some(), producer.tasks_known()) {
        (_, None) => 0,
        (true, Some(tasks)) => 64 + u128::from(tasks) * TASK_FAILED_FLAG_BYTES,
        (false, Some(_)) => TASK_FAILED_FLAG_BYTES,
    }
}

/// Whether `needed` more bytes fit `limit` with `held` already held: the
/// one rule [`StepInputs::add_producer_within`] applies to `TaskParam`
/// lists and `TaskFailed` values alike, and [`task_failed_fits`] with
/// nothing held.
fn fits_with(needed: u128, held: u128, limit: u128) -> bool {
    held + needed <= limit
}

/// Whether `producer`'s `Steps.<Step>.TaskFailed` value, one flag per Task
/// (RFC 0011 §Continuing after Task failures) charged at
/// [`TASK_FAILED_FLAG_BYTES`], fits the expression memory limit
/// `max_eval_memory_bytes` (`None` is EXPR's default) alone, with nothing
/// else held: [`StepInputs::task_failed_fits_within`] on an empty
/// `StepInputs` with no `TaskParam` lists counted, the same charge. Adding
/// what is held never makes a value fit, so when this is `false` no
/// `StepInputs` builds the value; when it is `true`, one that holds other
/// lists may still refuse it. A caller that records which Tasks failed
/// records them only when this is `true`, and decides whether to give the
/// flags with `task_failed_fits_within` on the `StepInputs` it adds the
/// producer to.
#[must_use]
pub fn task_failed_fits(producer: &Step, max_eval_memory_bytes: Option<usize>) -> bool {
    matches!(
        StepInputs::new().task_failed_charge(producer, 0, max_eval_memory_bytes),
        Bound::Fits(_)
    )
}

/// Add `TaskFailed` for `producer`, which has `task_count` Tasks: the
/// given flags (one per Task, checked by `StepInputs::build_entry`), or
/// `false` for every Task with `None`. The flag itself for a Step without a
/// `parameterSpace`, otherwise a `list[bool]`.
fn insert_task_failed(
    entry: &mut ProducerInputs,
    producer: &Step,
    task_count: u64,
    flags: Option<&[bool]>,
) -> Result<(), ModelError> {
    let value = match (producer.parameter_space.is_some(), flags) {
        (true, Some(flags)) => ExprValue::ListBool(flags.to_vec()),
        (true, None) => {
            let n = usize::try_from(task_count).map_err(|_| {
                misuse(format!(
                    "Step '{}' has {task_count} Tasks, more than a TaskFailed list can hold on this platform.",
                    producer.name
                ))
            })?;
            ExprValue::ListBool(vec![false; n])
        }
        // One Task: `build_entry` checked that `flags` has one flag.
        (false, flags) => ExprValue::Bool(flags.is_some_and(|f| f.first() == Some(&true))),
    };
    entry.values.insert(TASK_FAILED.to_string(), value);
    Ok(())
}

/// Which `TaskParam` lists [`StepInputs::build_loop_entry`] builds for a
/// loop with a `parameterSpace` whose strands are known.
#[derive(Clone, Copy)]
enum LoopLists {
    /// Whatever their size.
    Unbounded,
    /// When they fit `limit` bytes with the `held` bytes of other
    /// producers' lists; otherwise they are refused.
    Within { limit: u128, held: u128 },
    /// None: the symbols are left as they are.
    NotBuilt,
}

fn insert(
    entry: &mut ProducerInputs,
    member: &str,
    raw_member: &str,
    name: &str,
    value: ExprValue,
    is_path: bool,
) {
    let value = if is_path {
        in_eval_format(value)
    } else {
        value
    };
    if is_path {
        entry.derived.insert(format!("{member}.{name}"));
    } else {
        entry
            .values
            .insert(format!("{member}.{name}"), value.clone());
    }
    entry.values.insert(format!("{raw_member}.{name}"), value);
}

/// `value`, a `path` value or a (nested) list of them, with every path in the
/// Posix format the model evaluates in (see `create_job`), its text
/// unchanged. The EXPR evaluator refuses a `path` value in another format
/// than its own ("Path format mismatch"), so a group or job output could
/// not read a stored value otherwise:
///
/// * A reported URI output carries `PathFormat::Uri`. EXPR recognizes a URI
///   by its text, so its format changes nothing else.
/// * A path stored through a reverse-mapping rule with a Windows source
///   format (a Windows submitter, RFC 0012 §Path values) carries
///   `PathFormat::Windows`. It is read in the Posix format, as a `PATH` job
///   parameter from a Windows submitter is in `RawParam`: the value, a
///   `null` check, and passing it on are exact, but a path operation such
///   as `.name` parses it as a POSIX path (`P:\shot\out.exr` has no `/`, so
///   its `.name` is the whole text).
///
/// Anything else, such as a skipped producer's `null`, is returned as it
/// is.
fn in_eval_format(value: ExprValue) -> ExprValue {
    match &value {
        ExprValue::ListPath(_, PathFormat::Posix, _) => value,
        ExprValue::Path {
            value: text,
            format,
            ..
        } if *format != PathFormat::Posix => ExprValue::new_path(text.clone(), PathFormat::Posix),
        v if v.is_list() => {
            let ty = v.expr_type();
            let Some(elements) = v.list_elements() else {
                return value;
            };
            let element_ty = ty.list_element_type().cloned().unwrap_or(ExprType::PATH);
            let elements: Vec<ExprValue> = elements.into_iter().map(in_eval_format).collect();
            ExprValue::make_list(elements, element_ty).unwrap_or(value)
        }
        _ => value,
    }
}

/// Convert `value` to `ty` with EXPR's implicit coercion, unless it already
/// has that type.
fn conform(value: ExprValue, ty: &ExprType) -> Result<ExprValue, String> {
    if value.expr_type() == *ty {
        return Ok(value);
    }
    value.coerce(ty, PathFormat::Posix)
}

/// The materialized parameter space of a Step whose Tasks are known:
/// `Some(None)` for a Step without a `parameterSpace`, `None` when its Tasks
/// are not known.
fn known_parameter_space(step: &Step) -> Option<Option<&StepParameterSpace>> {
    match &step.binding {
        StepBinding::Bound => Some(step.parameter_space.as_ref()),
        StepBinding::PendingInputs(pending) => match &pending.tasks {
            GroupState::Known(space) => Some(space.as_ref()),
            GroupState::Waiting { .. } => None,
        },
        StepBinding::Skipped => None,
    }
}

/// The number of Tasks of a parameter space (one for none), with chunking
/// disabled.
pub(crate) fn task_count(space: Option<&StepParameterSpace>) -> Result<u64, ModelError> {
    match space {
        None => Ok(1),
        Some(space) => {
            Ok(StepParameterSpaceIterator::new_with_chunk_override(space, Some(1))?.len())
        }
    }
}

/// Add `TaskParam.<N>` / `TaskRawParam.<N>` for each Task parameter of
/// `space` (none for a Step without one).
fn add_task_params(
    entry: &mut ProducerInputs,
    space: Option<&StepParameterSpace>,
) -> Result<(), ModelError> {
    let Some(space) = space else {
        return Ok(());
    };
    // One walk of the space for every column, each allocated once at its
    // length and held as its element type (`make_list` would keep the
    // `ExprValue` slots' allocation, 64 bytes per element). The caller
    // bounds their size (`add_producer_within`).
    enum Column {
        Ints(Vec<i64>),
        Floats(Vec<Float64>),
        Strings(Vec<String>),
        /// A value not of the column's type (cannot happen for a space the
        /// model built): the column is held as values.
        Values(Vec<ExprValue>),
    }
    impl Column {
        fn push(&mut self, value: ExprValue) {
            match (&mut *self, value) {
                (Column::Ints(v), ExprValue::Int(i)) => v.push(i),
                // With its spelling, as EXPR passes a copied float through
                // (`1.50` stays `1.50`); the bound counts the spelling.
                (Column::Floats(v), ExprValue::Float(f)) => v.push(f),
                (Column::Strings(v), ExprValue::String(s) | ExprValue::Path { value: s, .. }) => {
                    v.push(s)
                }
                (Column::Values(v), value) => v.push(value),
                (_, value) => {
                    let mut values = match std::mem::replace(self, Column::Values(Vec::new())) {
                        Column::Ints(v) => v.into_iter().map(ExprValue::Int).collect(),
                        Column::Floats(v) => v.into_iter().map(ExprValue::Float).collect(),
                        Column::Strings(v) => v.into_iter().map(ExprValue::String).collect(),
                        Column::Values(v) => v,
                    };
                    values.push(value);
                    *self = Column::Values(values);
                }
            }
        }
    }
    let tasks = StepParameterSpaceIterator::new_with_chunk_override(space, Some(1))?;
    let len = usize::try_from(tasks.len()).unwrap_or(0);
    let mut columns: Vec<Column> = space
        .task_parameter_definitions
        .values()
        .map(|p| match p {
            TaskParameter::Int { .. } | TaskParameter::ChunkInt { .. } => {
                Column::Ints(Vec::with_capacity(len))
            }
            TaskParameter::Float { .. } => Column::Floats(Vec::with_capacity(len)),
            TaskParameter::String { .. } | TaskParameter::Path { .. } => {
                Column::Strings(Vec::with_capacity(len))
            }
        })
        .collect();
    for mut set in tasks {
        for (column, name) in columns
            .iter_mut()
            .zip(space.task_parameter_definitions.keys())
        {
            column.push(task_param_value(
                set.swap_remove(name.as_str())
                    .map(|v| v.value)
                    .unwrap_or(ExprValue::Null),
            ));
        }
    }
    let string_heap =
        |v: &[String]| std::mem::size_of_val(v) + v.iter().map(String::len).sum::<usize>();
    for ((name, param), column) in space.task_parameter_definitions.iter().zip(columns) {
        let (ty, is_path) = match param {
            TaskParameter::Int { .. } | TaskParameter::ChunkInt { .. } => (ExprType::INT, false),
            TaskParameter::Float { .. } => (ExprType::FLOAT, false),
            TaskParameter::String { .. } => (ExprType::STRING, false),
            TaskParameter::Path { .. } => (ExprType::PATH, true),
        };
        let list = match column {
            Column::Ints(v) if !v.is_empty() => ExprValue::ListInt(v),
            Column::Floats(v) if !v.is_empty() => ExprValue::ListFloat(v),
            Column::Strings(v) if !v.is_empty() && is_path => {
                let heap = string_heap(&v);
                ExprValue::ListPath(v, PathFormat::Posix, heap)
            }
            Column::Strings(v) if !v.is_empty() => {
                let heap = string_heap(&v);
                ExprValue::ListString(v, heap)
            }
            Column::Values(values) if is_path => make_list(
                values
                    .into_iter()
                    .map(|v| ExprValue::new_path(v.to_display_string(), PathFormat::Posix))
                    .collect(),
                ty,
            )?,
            Column::Values(values) => make_list(values, ty)?,
            _ => make_list(Vec::new(), ty)?,
        };
        insert(entry, "TaskParam", "TaskRawParam", name, list, is_path);
    }
    Ok(())
}

fn make_list(values: Vec<ExprValue>, ty: ExprType) -> Result<ExprValue, ModelError> {
    ExprValue::make_list(values, ty).map_err(ModelError::Expression)
}

/// One Task's value of a Task parameter as a `Steps.*` list element: the
/// one-value range of a `CHUNK[INT]` parameter becomes its `int`.
fn task_param_value(value: ExprValue) -> ExprValue {
    match value {
        ExprValue::RangeExpr(r) => match r.iter().collect::<Vec<i64>>().as_slice() {
            [single] => ExprValue::Int(*single),
            _ => ExprValue::RangeExpr(r),
        },
        other => other,
    }
}

/// What is known of one materialization group of a pending Step, in a
/// [`BindingReport`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GroupReport {
    /// The group has evaluated.
    Known,
    /// The group has not evaluated.
    Waiting {
        /// Its own `Steps.*` inputs that are not concrete yet, sorted.
        on: Vec<String>,
        /// `true` when it also waits for the Step's undecided `enableIf`
        /// (always `false` for the enablement group itself).
        for_enablement: bool,
    },
}

/// What is known of a pending Step (RFC 0011 §Implementation strategy): for
/// its enablement, its Tasks, its host requirements, and its remaining
/// group, whether each is known and what it waits for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BindingReport {
    /// The Step's `enableIf`.
    pub enablement: GroupReport,
    /// Its Task enumeration group: once known, its Tasks are enumerable
    /// ([`Step::tasks_known`]).
    pub tasks: GroupReport,
    /// Its host selection group.
    pub host_requirements: GroupReport,
    /// Its remaining group, which says why a Step whose Tasks and host
    /// requirements are known is still pending.
    pub remaining: GroupReport,
}

impl Step {
    /// The Step's Task count once its Tasks are known: bound, or pending
    /// with its Task enumeration group evaluated (one Task without a
    /// `parameterSpace`), and `Some(0)` when it is skipped. `None` while
    /// its Tasks are not known, and also when the count does not fit a
    /// `u64`, which only a Step created without `CONTROL_FLOW` can have
    /// (with `CONTROL_FLOW`, `create_job` rejects such a Step).
    pub fn tasks_known(&self) -> Option<u64> {
        if matches!(self.binding, StepBinding::Skipped) {
            return Some(0);
        }
        task_count(known_parameter_space(self)?).ok()
    }

    /// What is known of a [`StepBinding::PendingInputs`] Step, per group;
    /// `None` for a bound or skipped Step.
    pub fn binding_report(&self) -> Option<BindingReport> {
        let StepBinding::PendingInputs(pending) = &self.binding else {
            return None;
        };
        let enablement_waits = !pending.enablement.is_known();
        let report = |state_on: Option<&Vec<String>>, for_enablement: bool| match state_on {
            None => GroupReport::Known,
            Some(on) => GroupReport::Waiting {
                on: on.clone(),
                for_enablement,
            },
        };
        fn waiting<T>(g: &GroupState<T>) -> Option<&Vec<String>> {
            match g {
                GroupState::Waiting { on } => Some(on),
                GroupState::Known(_) => None,
            }
        }
        Some(BindingReport {
            enablement: report(waiting(&pending.enablement), false),
            tasks: report(waiting(&pending.tasks), enablement_waits),
            host_requirements: report(waiting(&pending.host_requirements), enablement_waits),
            remaining: report(waiting(&pending.remaining), enablement_waits),
        })
    }

    /// The `Steps.<Step>.<Member>.<Name>` symbols the Step reads, sorted:
    /// in its script and Step Environments (which
    /// [`attach_step_inputs`](crate::create_job::attach_step_inputs) needs
    /// concrete) and, while it is pending, those its groups wait on. Empty
    /// for a skipped Step.
    pub fn input_symbols(&self) -> Vec<String> {
        if matches!(self.binding, StepBinding::Skipped) {
            return Vec::new();
        }
        let mut symbols: BTreeSet<String> = crate::job::create_job::host_scope_symbols(self)
            .iter()
            .filter_map(|s| steps_key(s))
            .collect();
        if let StepBinding::PendingInputs(pending) = &self.binding {
            let groups: [Option<&Vec<String>>; 4] = [
                waiting_on(&pending.enablement),
                waiting_on(&pending.tasks),
                waiting_on(&pending.host_requirements),
                waiting_on(&pending.remaining),
            ];
            symbols.extend(groups.into_iter().flatten().flatten().cloned());
        }
        symbols.into_iter().collect()
    }

    /// The producers whose `Steps.*` symbols the Step reads, sorted: in its
    /// script and Step Environments (for
    /// [`attach_step_inputs`](crate::create_job::attach_step_inputs)) and,
    /// while it is pending, in any of its groups, known or not. A caller
    /// passes each of them whose state is known (Tasks known, succeeded, or
    /// skipped) to every
    /// [`advance_step_binding`](crate::create_job::advance_step_binding) call
    /// and to `attach_step_inputs`. Empty for a skipped Step, which
    /// dispatches nothing.
    pub fn input_producers(&self) -> Vec<String> {
        if matches!(self.binding, StepBinding::Skipped) {
            // A skipped Step dispatches nothing, so it needs nothing.
            return Vec::new();
        }
        let mut producers = BTreeSet::new();
        let symbols = crate::job::create_job::host_scope_symbols(self);
        for s in &symbols {
            if let Some((p, _)) = steps_key(s).as_deref().and_then(split_owned) {
                producers.insert(p);
            }
        }
        if let StepBinding::PendingInputs(pending) = &self.binding {
            producers.extend(pending.producers.iter().cloned());
            // The groups' waiting sets name producers too; they are in
            // `producers` for a Step this crate bound, and are added for one
            // deserialized without it.
            let groups: [Option<&Vec<String>>; 4] = [
                waiting_on(&pending.enablement),
                waiting_on(&pending.tasks),
                waiting_on(&pending.host_requirements),
                waiting_on(&pending.remaining),
            ];
            for s in groups.into_iter().flatten().flatten() {
                if let Some((p, _)) = split_owned(s) {
                    producers.insert(p);
                }
            }
        }
        producers.into_iter().collect()
    }
}

fn waiting_on<T>(g: &GroupState<T>) -> Option<&Vec<String>> {
    match g {
        GroupState::Waiting { on } => Some(on),
        GroupState::Known(_) => None,
    }
}

fn split_owned(symbol: &str) -> Option<(String, String)> {
    split_symbol(symbol).map(|(p, k)| (p.to_string(), k.to_string()))
}

/// The `Steps.<Step>.<Member>.<Name>` or `Steps.<Step>.TaskFailed` symbol
/// a symbol read starts with: `Steps.P.Output.X` for
/// `Steps.P.Output.X.name`. `None` outside the `Steps` root, or for an
/// incomplete reference (validation rejects those).
pub(crate) fn steps_key(symbol: &str) -> Option<String> {
    if !symbol.starts_with("Steps.") {
        return None;
    }
    let parts: Vec<&str> = symbol.splitn(5, '.').collect();
    if parts.get(2) == Some(&TASK_FAILED) {
        return Some(parts[..3].join("."));
    }
    (parts.len() >= 4).then(|| parts[..4].join("."))
}
