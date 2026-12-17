// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! openjd-rs's limit on the memory a loop's values take
//! (`CallerLimits::max_loop_memory_bytes`, `CONTROL_FLOW`). RFC 0013 states
//! no such limit: its §Limits item 4 measures a loop's values by their JSON
//! size, which [`super::loops`] checks as written. A value takes much more
//! memory than its JSON (a list element written `1,` takes a slot of up to
//! 64 bytes, a float its kept spelling of up to 1,024 characters), and the
//! process holds several copies of it, so this limit measures what the
//! process holds instead: [`held_len`] for one copy of a value and
//! [`table_len`] for one of a body Step instance's symbol tables, times the
//! copies. See `specs/model/job-creation.md` § Limits.

use indexmap::IndexMap;
use openjd_expr::value::Float64;
use openjd_expr::{ExprValue, SerializedSymbolTable};

use crate::error::{ModelError, PathElement};
use crate::job;
use crate::types::ValidationContext;

/// The bytes counted for each value and each list element: at least the
/// size of an `ExprValue` (a list element of a `list[list[...]]`, or one of
/// the `ExprValue` buffer EXPR builds a typed list from), a
/// `serde_json::Value` (an element of a resolved symbol table), and a
/// `Float64` or `String` (an element of a typed list).
pub(super) const SLOT: usize = 64;

/// The copies of each loop variable and loop output value this crate's loop
/// functions and a caller like `openjd run` hold at once, not counting the
/// symbol tables of body Step instances ([`Tables`] counts those): see
/// `specs/model/job-creation.md` § Limits for the list.
pub(super) const COPIES: usize = 12;

/// The copies of each start value (`initial`) of a strand other than the
/// running one that a loop with a `parameterSpace` and a caller like
/// `openjd run` hold: measured as 2.0 (the bound loop's and the caller's),
/// rounded up. See `specs/model/job-creation.md` § Loops, Limits.
pub(super) const START_COPIES: usize = 3;

/// The copies of each output value of a strand that has ended that a loop
/// with a `parameterSpace` and a caller like `openjd run` hold while its
/// other strands run and as its outputs are collected: measured as 5.0
/// with plain output and 6.0 with `--output json|yaml`, rounded up. See
/// `specs/model/job-creation.md` § Loops, Limits.
pub(super) const ENDED_OUTPUT_COPIES: usize = 6;

/// RFC 0013 §Limits item 4's floor: 1 MiB of loop values as JSON.
pub(super) const FLOOR_JSON_BYTES: usize = 1 << 20;

/// The most [`held_len`] adds to a scalar loop value beyond its JSON size:
/// its [`SLOT`], and an allocation's header and rounding ([`block`], at most
/// 8 + 15 bytes), less nothing for its quotes (a string's two JSON quotes
/// are not held, which only lowers it), rounded up. With it, values that
/// total `n` bytes as JSON in `k` scalars are held in at most `n + k x 88`.
pub(super) const FLOOR_VALUE_OVERHEAD: usize = 88;

/// One copy of a strand's values at the floor, in a loop with `values` loop
/// variables and loop outputs together: [`FLOOR_JSON_BYTES`] and
/// [`FLOOR_VALUE_OVERHEAD`] for each value.
pub(super) fn floor_held_len(values: usize) -> usize {
    FLOOR_JSON_BYTES.saturating_add(values.saturating_mul(FLOOR_VALUE_OVERHEAD))
}

/// The copies of the resolved symbol table of the body Step instance whose
/// Task is running that a caller holds, besides the instance's own: its copy
/// of the instance, and the Session's tables built from it.
pub(super) const RUNNING_COPIES: usize = 7;

/// The copies of the resolved symbol table of the body Step instance whose
/// Task is running that a Session holds for each Step Environment it has
/// entered: the Environment's table built from it, and for a path-typed
/// value its mapped form.
pub(super) const ENVIRONMENT_COPIES: usize = 2;

/// The bytes an allocation of `n` bytes takes on the heap: `n` and an 8-byte
/// header, rounded up to 16, and at least 32, as glibc's allocator lays out
/// a block; nothing for `n` = 0, which allocates nothing.
pub(super) fn block(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    n.saturating_add(8).div_ceil(16).saturating_mul(16).max(32)
}

/// The bytes one copy of `value` takes in memory: a [`SLOT`] for the value,
/// and its heap allocations ([`heap_len`]).
pub(super) fn held_len(value: &ExprValue) -> usize {
    SLOT.saturating_add(heap_len(value))
}

/// The heap a float's kept spelling takes.
fn spelling_len(f: &Float64) -> usize {
    f.kept_spelling_len().map_or(0, block)
}

/// The heap `value` takes: a string or path's buffer (its capacity, which
/// can be more than its text), a float's kept spelling, and a list's buffer
/// of a [`SLOT`] per element with each element's own heap.
fn heap_len(value: &ExprValue) -> usize {
    let buffer = |n: usize| block(n.saturating_mul(SLOT));
    let sum = |it: &mut dyn Iterator<Item = usize>| it.fold(0, usize::saturating_add);
    match value {
        ExprValue::Null | ExprValue::Bool(_) | ExprValue::Int(_) | ExprValue::Unresolved(_) => 0,
        ExprValue::Float(f) => spelling_len(f),
        ExprValue::String(s) | ExprValue::Path { value: s, .. } => block(s.capacity()),
        ExprValue::ListBool(v) => buffer(v.len()),
        ExprValue::ListInt(v) => buffer(v.len()),
        ExprValue::ListFloat(v) => {
            buffer(v.len()).saturating_add(sum(&mut v.iter().map(spelling_len)))
        }
        ExprValue::ListString(v, _) | ExprValue::ListPath(v, _, _) => {
            buffer(v.len()).saturating_add(sum(&mut v.iter().map(|s| block(s.capacity()))))
        }
        ExprValue::ListList(v, _, _) => {
            buffer(v.len()).saturating_add(sum(&mut v.iter().map(heap_len)))
        }
        // A range expression, held in its own form: its heap as EXPR counts it.
        _ => block(
            value
                .memory_size()
                .saturating_sub(std::mem::size_of::<ExprValue>()),
        ),
    }
}

/// Shrink every list buffer and every string buffer in `value` to its
/// length, so the value holds no more than [`held_len`] counts. A list EXPR
/// builds by `+` keeps a buffer of about twice its length (the `ExprValue`
/// buffer of the concatenation, which a typed list is collected into in
/// place), a string built from a format string's pieces or by `+` keeps
/// spare capacity too (up to about twice its length), and the loop stores
/// what it evaluates for the rest of an iteration or longer. A `list[bool]`
/// is left as it is: its 1-byte elements cannot reuse the `ExprValue`
/// buffer (their alignment differs), so it is collected into a buffer of
/// its own, far under a slot an element.
pub(super) fn shrink_lists(value: &mut ExprValue) {
    match value {
        ExprValue::String(s) | ExprValue::Path { value: s, .. } => s.shrink_to_fit(),
        ExprValue::ListInt(v) => v.shrink_to_fit(),
        ExprValue::ListFloat(v) => v.shrink_to_fit(),
        ExprValue::ListString(v, _) | ExprValue::ListPath(v, _, _) => {
            v.shrink_to_fit();
            v.iter_mut().for_each(String::shrink_to_fit);
        }
        ExprValue::ListList(v, _, _) => {
            v.shrink_to_fit();
            v.iter_mut().for_each(shrink_lists);
        }
        _ => {}
    }
}

/// The bytes one node of a JSON object's B-tree takes: `serde_json::Map` is
/// a `BTreeMap<String, Value>`, whose internal node holds 11 keys (24 bytes
/// each), 11 values (32 bytes each) and 12 child pointers, 728 bytes in a
/// 736-byte block (a leaf node, 632 bytes, takes less).
pub(super) const OBJECT_NODE: usize = 736;

/// The heap a JSON value takes, as a resolved symbol table holds its
/// values: a string's text; an array's buffer of a [`SLOT`] per element;
/// and an object's B-tree, one [`OBJECT_NODE`] for up to 11 entries and,
/// past 11, one per 5 entries in all (each node is at least half full), with
/// each key's text; with each element's and value's own heap.
fn json_heap(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => block(s.len()),
        Value::Array(items) => items.iter().map(json_heap).fold(
            block(items.len().saturating_mul(SLOT)),
            usize::saturating_add,
        ),
        Value::Object(entries) => {
            let nodes = match entries.len() {
                0 => 0,
                n @ ..=11 => n.min(1),
                n => n.div_ceil(5),
            };
            entries
                .iter()
                .map(|(k, v)| block(k.len()).saturating_add(json_heap(v)))
                .fold(nodes.saturating_mul(OBJECT_NODE), usize::saturating_add)
        }
    }
}

/// The bytes one copy of a resolved symbol table takes.
pub(super) fn table_len(table: &SerializedSymbolTable) -> usize {
    SLOT.saturating_add(json_heap(table.as_value()))
}

/// The memory body Step instances' resolved symbol tables take. A table
/// holds every value its Step's fields read, its Step Environments' too
/// (they have no table of their own): `Loop.*` and `RawLoop.*` values,
/// `Param.*` values, and the values of its step-level `let` bindings,
/// however they were computed.
#[derive(Default)]
pub(super) struct Tables {
    /// One copy of each instance's table.
    stored: usize,
    /// The most any one instance's table takes while its Task runs, beyond
    /// that copy ([`RUNNING_COPIES`], and [`ENVIRONMENT_COPIES`] for each of
    /// its Step Environments).
    running: usize,
}

impl Tables {
    /// Add body Step instance `step`.
    pub(super) fn add(&mut self, step: &job::Step) {
        let own = step.resolved_symtab.as_ref().map_or(0, table_len);
        let environments = step.step_environments.as_ref().map_or(0, Vec::len);
        self.stored = self.stored.saturating_add(own);
        let copies = RUNNING_COPIES.saturating_add(ENVIRONMENT_COPIES.saturating_mul(environments));
        self.running = self.running.max(own.saturating_mul(copies));
    }

    /// The memory the instances added so far take.
    pub(super) fn len(&self) -> usize {
        self.stored.saturating_add(self.running)
    }
}

/// `n byte` or `n bytes`.
fn bytes(n: usize) -> String {
    format!("{n} byte{}", if n == 1 { "" } else { "s" })
}

/// How one loop's values are measured against `max_loop_memory_bytes`.
pub(super) struct LoopMemory {
    limit: usize,
}

impl LoopMemory {
    /// The measure, or `None` when the caller sets no limit.
    pub(super) fn of(ctx: &ValidationContext) -> Option<Self> {
        Some(Self {
            limit: ctx.caller_limits.max_loop_memory_bytes?,
        })
    }

    /// The memory a loop variable's or loop output's value takes: one
    /// copy's, times [`COPIES`].
    pub(super) fn value_len(value: &ExprValue) -> usize {
        held_len(value).saturating_mul(COPIES)
    }

    /// The memory `values` take ([`value_len`](Self::value_len) of each).
    pub(super) fn values_len(values: &IndexMap<String, ExprValue>) -> usize {
        Self::copies_len(values, COPIES)
    }

    /// The memory a strand's start values take while it is not the running
    /// strand: one copy's, times [`START_COPIES`].
    pub(super) fn start_len(values: &IndexMap<String, ExprValue>) -> usize {
        Self::copies_len(values, START_COPIES)
    }

    /// The memory an ended strand's output values take: one copy's, times
    /// [`ENDED_OUTPUT_COPIES`].
    pub(super) fn ended_outputs_len(values: &IndexMap<String, ExprValue>) -> usize {
        Self::copies_len(values, ENDED_OUTPUT_COPIES)
    }

    fn copies_len(values: &IndexMap<String, ExprValue>, copies: usize) -> usize {
        values
            .values()
            .map(|v| held_len(v).saturating_mul(copies))
            .fold(0, usize::saturating_add)
    }

    /// The most strands a loop with `values` loop variables and loop outputs
    /// may have so that every strand may hold RFC 0013 §Limits item 4's
    /// floor, 1 MiB of loop values as JSON, within `max_loop_memory_bytes`:
    /// the running strand's values counted as [`COPIES`] of
    /// [`floor_held_len`], and every strand's start values and an ended
    /// strand's outputs as [`START_COPIES`] and [`ENDED_OUTPUT_COPIES`] of
    /// it, each strand's together. It holds for values held at about their
    /// JSON size (strings, paths, scalars), not for every shape: see
    /// `specs/model/job-creation.md` § Loops, Limits. `None` when the
    /// caller sets no limit, when the loop has no values, and when the limit
    /// cannot hold the floor for one strand: such a limit already departs
    /// from item 4 for every loop, as for a loop without a
    /// `parameterSpace`, so it caps nothing.
    pub(super) fn floor_strand_cap(ctx: &ValidationContext, values: usize) -> Option<u64> {
        let limit = ctx.caller_limits.max_loop_memory_bytes?;
        if values == 0 {
            return None;
        }
        let floor = floor_held_len(values);
        let running = floor.saturating_mul(COPIES);
        let per_strand = floor.saturating_mul(START_COPIES.saturating_add(ENDED_OUTPUT_COPIES));
        let cap = limit.checked_sub(running)? / per_strand;
        (cap > 0).then(|| u64::try_from(cap).unwrap_or(u64::MAX))
    }

    /// The bytes [`floor_strand_cap`](Self::floor_strand_cap) counts for
    /// `strands` strands at the floor with `values` values.
    #[cfg(test)]
    pub(super) fn floor_strands_len(strands: u64, values: usize) -> u128 {
        let floor = floor_held_len(values);
        let per_strand = floor.saturating_mul(START_COPIES.saturating_add(ENDED_OUTPUT_COPIES));
        (floor.saturating_mul(COPIES) as u128)
            .saturating_add(u128::from(strands).saturating_mul(per_strand as u128))
    }

    /// Fail when `total`, the memory of loop `job_loop`'s variable and
    /// output values, is over the limit. The error is at `path`.
    pub(super) fn check(
        &self,
        job_loop: &job::Loop,
        total: usize,
        path: &[PathElement],
    ) -> Result<(), ModelError> {
        if total <= self.limit {
            return Ok(());
        }
        Err(super::loops::error_at(
            path,
            format!(
                "Loop '{}': its loop variable and loop output values take {} of memory, counting each copy this implementation holds, over its limit of {}.",
                job_loop.name,
                bytes(total),
                bytes(self.limit)
            ),
        ))
    }

    /// Fail when `total`, the memory of iteration `iteration`'s variable and
    /// output values and of its body Step instances' symbol tables so far,
    /// is over the limit. The error is at `path`, the body Step's.
    pub(super) fn check_iteration(
        &self,
        job_loop: &job::Loop,
        iteration: u32,
        total: usize,
        path: &[PathElement],
    ) -> Result<(), ModelError> {
        if total <= self.limit {
            return Ok(());
        }
        Err(super::loops::error_at(
            path,
            format!(
                "Loop '{}': the loop variable and loop output values of iteration {iteration}, with the symbol tables of its body Step instances so far, take {} of memory, counting each copy this implementation holds, over its limit of {}.",
                job_loop.name,
                bytes(total),
                bytes(self.limit)
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_covers_each_element_representation() {
        assert!(std::mem::size_of::<ExprValue>() <= SLOT);
        assert!(std::mem::size_of::<serde_json::Value>() <= SLOT);
        assert!(std::mem::size_of::<Float64>() <= SLOT);
        assert!(std::mem::size_of::<String>() <= SLOT);
    }

    /// A strand's values at the floor are held in at most
    /// `floor_held_len`, for one 1 MiB string or for 64 values that total
    /// 1 MiB as JSON; and the cap at the CLI's 16 GiB is 1,818 strands for
    /// one value and 1,809 for 64.
    #[test]
    fn the_floor_strand_cap_counts_each_strand_at_the_floor() {
        let one = ExprValue::String("a".repeat(1_048_574));
        assert_eq!(
            serde_json::to_string(&"a".repeat(1_048_574)).unwrap().len(),
            1 << 20
        );
        assert!(held_len(&one) <= floor_held_len(1));
        // 64 strings of 16,382 characters: 64 x 16,384 = 1 MiB as JSON.
        let piece = ExprValue::String("a".repeat(16_382));
        assert!(
            64 * held_len(&piece) <= floor_held_len(64),
            "{}",
            64 * held_len(&piece)
        );
        // 64 scalars, each 1 JSON byte but a slot held, within the bound too.
        assert!(64 * held_len(&ExprValue::Int(0)) <= floor_held_len(64) - FLOOR_JSON_BYTES + 64);
        let ctx = |limit| {
            let mut ctx = ValidationContext::new(crate::types::SpecificationRevision::V2023_09);
            ctx.caller_limits.max_loop_memory_bytes = limit;
            ctx
        };
        assert_eq!(LoopMemory::floor_strand_cap(&ctx(None), 1), None);
        assert_eq!(LoopMemory::floor_strand_cap(&ctx(Some(16 << 30)), 0), None);
        assert_eq!(
            LoopMemory::floor_strand_cap(&ctx(Some(16 << 30)), 1),
            Some(1_818)
        );
        assert_eq!(
            LoopMemory::floor_strand_cap(&ctx(Some(16 << 30)), 64),
            Some(1_809)
        );
        assert!(LoopMemory::floor_strands_len(1_818, 1) <= 16 << 30);
        assert!(LoopMemory::floor_strands_len(1_819, 1) > 16 << 30);
        assert!(LoopMemory::floor_strands_len(1_809, 64) <= 16 << 30);
        assert!(LoopMemory::floor_strands_len(1_810, 64) > 16 << 30);
        // A limit that cannot hold one strand at the floor caps nothing.
        let one = usize::try_from(LoopMemory::floor_strands_len(1, 1)).unwrap();
        assert_eq!(LoopMemory::floor_strand_cap(&ctx(Some(one)), 1), Some(1));
        assert_eq!(LoopMemory::floor_strand_cap(&ctx(Some(one - 1)), 1), None);
        assert_eq!(LoopMemory::floor_strand_cap(&ctx(Some(0)), 1), None);
        let floor = ExprValue::String("a".repeat(1_048_574));
        let values: IndexMap<String, ExprValue> =
            [("V".to_string(), floor.clone())].into_iter().collect();
        assert_eq!(LoopMemory::start_len(&values), 3 * held_len(&floor));
        assert_eq!(LoopMemory::ended_outputs_len(&values), 6 * held_len(&floor));
        assert_eq!(LoopMemory::values_len(&values), 12 * held_len(&floor));
    }

    /// A string built with spare capacity is shrunk to its length, so it
    /// is counted at its size.
    #[test]
    fn shrinking_drops_a_strings_spare_capacity() {
        let mut s = String::with_capacity(4096);
        s.push_str("abc");
        let mut value = ExprValue::String(s);
        shrink_lists(&mut value);
        assert_eq!(held_len(&value), SLOT + block(3));
        let mut list = ExprValue::ListString(
            vec![{
                let mut s = String::with_capacity(4096);
                s.push('x');
                s
            }],
            0,
        );
        shrink_lists(&mut list);
        assert_eq!(held_len(&list), SLOT + block(SLOT) + block(1));
    }

    #[test]
    fn block_rounds_as_glibc_lays_out_a_block() {
        assert_eq!(block(0), 0);
        assert_eq!(block(1), 32);
        assert_eq!(block(24), 32);
        assert_eq!(block(25), 48);
        assert_eq!(block(1024), 1040);
        assert_eq!(block(usize::MAX), usize::MAX);
    }

    fn spelled(v: f64, s: &str) -> Float64 {
        Float64::with_str(v, s.to_string()).unwrap()
    }

    #[test]
    fn held_len_counts_a_slot_and_each_allocation() {
        use openjd_expr::path_mapping::PathFormat;
        use openjd_expr::ExprType;
        // Scalars: a slot, and a string's text or a float's kept spelling.
        assert_eq!(held_len(&ExprValue::Null), 64);
        assert_eq!(held_len(&ExprValue::Bool(true)), 64);
        assert_eq!(held_len(&ExprValue::Int(7)), 64);
        assert_eq!(held_len(&ExprValue::Float(Float64::new(1.5).unwrap())), 64);
        assert_eq!(held_len(&ExprValue::Float(spelled(1.5, "1.50"))), 96);
        assert_eq!(
            held_len(&ExprValue::Float(spelled(0.0, &"0".repeat(1024)))),
            1104
        );
        assert_eq!(held_len(&ExprValue::String(String::new())), 64);
        assert_eq!(held_len(&ExprValue::String("x".repeat(25))), 112);
        assert_eq!(held_len(&ExprValue::new_path("/a", PathFormat::Posix)), 96);
        // Lists: a slot, a buffer of a slot per element, and each element's
        // own heap.
        assert_eq!(held_len(&ExprValue::ListBool(vec![])), 64);
        assert_eq!(held_len(&ExprValue::ListBool(vec![true; 3])), 64 + 208);
        assert_eq!(held_len(&ExprValue::ListInt(vec![1; 2])), 64 + 144);
        let floats = ExprValue::ListFloat(vec![spelled(1.5, "1.50"), Float64::new(2.0).unwrap()]);
        assert_eq!(held_len(&floats), 64 + 144 + 32);
        let strings = ExprValue::make_list(
            vec![
                ExprValue::String("ab".into()),
                ExprValue::String(String::new()),
            ],
            ExprType::STRING,
        )
        .unwrap();
        assert_eq!(held_len(&strings), 64 + 144 + 32);
        let paths = ExprValue::make_list(
            vec![ExprValue::new_path("/a", PathFormat::Posix)],
            ExprType::PATH,
        )
        .unwrap();
        assert_eq!(held_len(&paths), 64 + 80 + 32);
        let nested = ExprValue::make_list(
            vec![ExprValue::ListInt(vec![1]), ExprValue::ListInt(vec![])],
            crate::types::fixed_type(ExprType::list(ExprType::INT)),
        )
        .unwrap();
        assert_eq!(held_len(&nested), 64 + 144 + 80);
    }

    #[test]
    fn held_len_counts_a_range_expression_as_expr_does() {
        let range = ExprValue::from_str_coerce(
            "1-10:2",
            &openjd_expr::ExprType::RANGE_EXPR,
            openjd_expr::path_mapping::PathFormat::Posix,
        )
        .unwrap();
        let heap = range.memory_size() - std::mem::size_of::<ExprValue>();
        assert_eq!(held_len(&range), 64 + block(heap));
    }
    #[test]
    fn held_len_counts_a_strings_buffer() {
        let mut s = String::with_capacity(100);
        s.push_str("ab");
        assert_eq!(held_len(&ExprValue::String(s)), 64 + 112);
    }

    fn table(json: serde_json::Value) -> SerializedSymbolTable {
        SerializedSymbolTable::from_value(json)
    }

    #[test]
    fn table_len_counts_a_slot_per_json_value_and_each_allocation() {
        use serde_json::json;
        assert_eq!(table_len(&table(json!([]))), 64);
        // A one-slot buffer (80), the entry's B-tree node, each key's block
        // (32), the name's block (32), the list's two-slot buffer (144) and
        // its strings' blocks (32 each).
        let one = table(json!([{"name": "Loop.A", "value": ["1", "2"]}]));
        assert_eq!(
            table_len(&one),
            64 + 80 + OBJECT_NODE + 2 * 32 + 32 + 144 + 64
        );
        assert_eq!(table_len(&table(json!([null, true, 1]))), 64 + 208);
        // An object of up to 11 entries is one node; past 11, one per 5 in all.
        let object = |n: usize| {
            serde_json::Value::Object((0..n).map(|i| (format!("{i:02}"), json!(null))).collect())
        };
        assert_eq!(json_heap(&object(0)), 0);
        assert_eq!(json_heap(&object(11)), OBJECT_NODE + 11 * 32);
        assert_eq!(json_heap(&object(12)), 3 * OBJECT_NODE + 12 * 32);
    }

    fn step(own: Option<serde_json::Value>, environments: usize) -> job::Step {
        let template: crate::template::StepTemplate = serde_json::from_value(serde_json::json!({
            "name": "S",
            "script": {"actions": {"onRun": {"command": "echo"}}}
        }))
        .unwrap();
        let mut step = super::super::instantiate::step_shell(&template).unwrap();
        step.resolved_symtab = own.map(table);
        let env: crate::template::Environment = serde_json::from_value(serde_json::json!({
            "name": "E",
            "variables": {"X": "1"}
        }))
        .unwrap();
        step.step_environments = (environments > 0).then(|| {
            (0..environments)
                .map(|_| super::super::instantiate::convert_environment(&env))
                .collect()
        });
        step
    }

    #[test]
    fn tables_hold_each_instance_once_and_the_largest_while_it_runs() {
        use serde_json::json;
        let mut tables = Tables::default();
        assert_eq!(tables.len(), 0);
        // A Step with no table holds nothing.
        tables.add(&step(None, 0));
        assert_eq!(tables.len(), 0);
        tables.add(&step(Some(json!([])), 0));
        assert_eq!(tables.len(), 64 + 7 * 64);
        // The Step's table is held twice more for each Step Environment
        // while the Task runs.
        let big_len = 64 + 208;
        tables.add(&step(Some(json!([null, true, 1])), 2));
        assert_eq!(tables.len(), 64 + big_len + big_len * (7 + 2 * 2));
        // A smaller instance adds only its one copy.
        tables.add(&step(Some(json!([])), 0));
        assert_eq!(tables.len(), 2 * 64 + big_len + big_len * (7 + 2 * 2));
    }

    #[test]
    fn which_loops_at_the_rfc_floor_fit_in_16_gib() {
        // The most memory per JSON byte: a float list element written `0,`
        // that keeps a 1,024-character spelling. 524,287 of them are
        // 1,048,575 bytes as JSON, within RFC 0013's 1 MiB floor.
        let n = 524_287;
        let one = SLOT + block(n * SLOT) + n * block(1024);
        assert_eq!(one, 578_812_928);
        // The CLI's limit, `common::DEFAULT_MAX_LOOP_MEMORY_BYTES`.
        let cli: usize = 16 << 30;
        // 12 copies of the values; `r` in the running instance's own table,
        // counted 1 + RUNNING_COPIES times; `o` in the other tables.
        let total = |r: usize, o: usize| (COPIES + r * (1 + RUNNING_COPIES) + o) * one;
        assert!(total(2, 0) <= cli);
        assert!(total(3, 0) > cli);
        assert!(total(1, 9) <= cli);
        assert!(total(1, 10) > cli);
    }
}
