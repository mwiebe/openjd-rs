// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The errors of one job creation, in the order Template Schemas §7.4.1
//! takes its steps, for every Job Template, with or without `ENV_PARAMS`.
//!
//! Every error is filed under a key: the §7.4.1 step it belongs to, then
//! the Step it is about (by index), then a position within the Step (the
//! Environment's place in the Job's Environment order, or an entry's place
//! in the Step's `dependencies`). [`StagedErrors::finish`] reports them in
//! key order, and in the order they were filed within a key. An error
//! about no single position within its Step, such as the single-layer
//! rule's, is filed after the Step's other errors of its step
//! ([`NO_SINGLE_INDEX`]); an error that names several Steps, such as the
//! single-layer rule's for Steps with the same layers or a failed `enableIf`
//! of an Environment, is filed under the first, except with
//! `CONTROL_FLOW`, where it is filed once per Step it names, since each
//! Step's Environment selection is applied on its own.
//!
//! The checks job creation makes in the template-validation style before
//! §7.4.1's steps (the carried-forward resolved-value checks and the
//! literal `default`s) are filed under [`Stage::Validation`], first, in the
//! order they were made.
//!
//! A Step with an error from steps 1–4 has no fixed set of Environments,
//! so the later steps are not taken for it ([`StagedErrors::stopped`]); the
//! other Steps go on. [`StagedErrors::finish`] also leaves out anything
//! filed for a stopped Step under the later steps, so no check needs to test
//! whether its Step is stopped before filing.

use std::collections::BTreeMap;

use crate::error::{PathElement, ValidationError, ValidationErrors};

/// `e` with `prefix` put before its path.
pub(crate) fn prefixed(prefix: &[PathElement], mut e: ValidationError) -> ValidationError {
    e.path = prefix.iter().cloned().chain(e.path).collect();
    e
}

/// Where an error falls in Template Schemas §7.4.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    /// The template-validation-style checks job creation makes before
    /// step 1.
    Validation,
    /// Step 2: each entry's `enableIf`.
    Step2,
    /// Step 3: the enabled entries that name no Environment of the Job, or
    /// one that two or more attachments define.
    Step3,
    /// Step 4: the Step's set of Environments from `activation` and its
    /// entries (a disabled entry for an `ALWAYS` Environment).
    Step4,
    /// Step 5: the Step's effective values (the entries' keys) and
    /// constraint 7 over the Environments that apply to it.
    Step5,
    /// Step 6: each Environment's own `enableIf`.
    Step6,
    /// Step 7: the checks of the values (constraint 6), and the checks
    /// over the Step's set, such as the single-layer rule.
    Step7,
    /// Step 8: the `hostRequirements` of the Environments of the Job and
    /// each Step's combination.
    Step8,
}

/// The Step or position of an error that is about no single one.
pub(crate) const NO_SINGLE_INDEX: usize = usize::MAX;

/// A job creation's errors, filed by [`Stage`], Step, and position.
///
/// With `CONTROL_FLOW`, the errors filed for a Step under §7.4.1 steps 2
/// to 8 are its Environment selection's (RFC 0011 `<Environment>` item
/// 3), which [`drop_steps`](Self::drop_steps) drops for a Step whose
/// selection is made later.
#[derive(Default)]
pub(crate) struct StagedErrors {
    buckets: BTreeMap<(Stage, usize, usize), ValidationErrors>,
}

impl StagedErrors {
    /// The errors filed under `stage`, Step `step`, and position `at`, to
    /// add to.
    pub(crate) fn at(&mut self, stage: Stage, step: usize, at: usize) -> &mut ValidationErrors {
        self.buckets.entry((stage, step, at)).or_default()
    }

    /// Drop the errors of the Environment selections of the Steps in
    /// `steps`: those filed for them under §7.4.1 steps 2 to 8, in one pass.
    pub(crate) fn drop_steps(&mut self, steps: &std::collections::HashSet<usize>) {
        self.buckets
            .retain(|(stage, s, _), _| !(steps.contains(s) && *stage >= Stage::Step2));
    }

    /// For every Step, the errors of its Environment selection: those filed
    /// for it under §7.4.1 steps 2 to 8, less
    /// steps 5 to 8 for a [`stopped`](Self::stopped) Step, copied, in key
    /// order. One pass over the buckets, so the cost
    /// does not grow with Steps times buckets.
    pub(crate) fn errors_by_step(&self) -> std::collections::HashMap<usize, Vec<ValidationError>> {
        let stopped: std::collections::HashSet<usize> = self
            .buckets
            .iter()
            .filter(|((stage, _, _), errors)| {
                (Stage::Step2..=Stage::Step4).contains(stage) && !errors.is_empty()
            })
            .map(|((_, step, _), _)| *step)
            .collect();
        let mut out: std::collections::HashMap<usize, Vec<ValidationError>> =
            std::collections::HashMap::new();
        for ((stage, step, _), errors) in &self.buckets {
            if *stage < Stage::Step2
                || (*stage >= Stage::Step5 && stopped.contains(step))
                || errors.is_empty()
            {
                continue;
            }
            out.entry(*step)
                .or_default()
                .extend(errors.errors.iter().cloned());
        }
        out
    }

    /// Whether Step `step` has an error from §7.4.1 steps 1–4, so that
    /// the later steps are not taken for it.
    pub(crate) fn stopped(&self, step: usize) -> bool {
        [Stage::Step2, Stage::Step3, Stage::Step4]
            .iter()
            .any(|&stage| {
                self.buckets
                    .range((stage, step, 0)..=(stage, step, usize::MAX))
                    .any(|(_, errors)| !errors.is_empty())
            })
    }

    /// Keep only the errors filed under the keys `(stage, step, at)` for
    /// which `keep` holds.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(Stage, usize, usize) -> bool) {
        self.buckets
            .retain(|&(stage, step, at), _| keep(stage, step, at));
    }

    /// The errors filed under `stage`, Step `step` and position `at`,
    /// taken out.
    pub(crate) fn take(&mut self, stage: Stage, step: usize, at: usize) -> ValidationErrors {
        self.buckets.remove(&(stage, step, at)).unwrap_or_default()
    }

    /// Whether an error is filed for Step `step` under a key `(stage, step,
    /// at)` for which `counts(stage, at)` holds.
    pub(crate) fn has_errors_for_step(
        &self,
        step: usize,
        mut counts: impl FnMut(Stage, usize) -> bool,
    ) -> bool {
        self.buckets
            .iter()
            .any(|(&(stage, s, at), errors)| s == step && !errors.is_empty() && counts(stage, at))
    }

    /// Drop every error filed under a stage after `stage`.
    pub(crate) fn discard_after(&mut self, stage: Stage) {
        self.buckets.retain(|(s, _, _), _| *s <= stage);
    }

    /// Every error, in key order, as one `ModelValidation` error for
    /// `model`, or `Ok` when there are none. The errors filed under steps
    /// 5–8 for a [`stopped`](Self::stopped) Step are left out.
    pub(crate) fn finish(self, model: &str) -> Result<(), crate::error::ModelError> {
        let stopped: std::collections::HashSet<usize> = self
            .buckets
            .iter()
            .filter(|((stage, _, _), errors)| {
                (Stage::Step2..=Stage::Step4).contains(stage) && !errors.is_empty()
            })
            .map(|((_, step, _), _)| *step)
            .collect();
        self.report(model, &stopped)
    }

    /// Every error in key order, less those under the later steps of the Steps
    /// in `stopped`.
    fn report(
        self,
        model: &str,
        stopped: &std::collections::HashSet<usize>,
    ) -> Result<(), crate::error::ModelError> {
        let mut all = ValidationErrors::default();
        for ((stage, step, _), errors) in self.buckets {
            if stage > Stage::Step4 && stopped.contains(&step) {
                continue;
            }
            all.errors.extend(errors.errors);
        }
        all.into_result(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(staged: StagedErrors, model: &str) -> String {
        staged.finish(model).unwrap_err().to_string()
    }

    #[test]
    fn errors_are_reported_by_stage_then_step_then_position_then_filing_order() {
        let mut staged = StagedErrors::default();
        staged.at(Stage::Step7, 0, 1).add(&[], "7/0/1 a");
        staged.at(Stage::Step3, 1, 0).add(&[], "3/1/0");
        staged.at(Stage::Step7, 0, 0).add(&[], "7/0/0");
        staged
            .at(Stage::Step7, NO_SINGLE_INDEX, 0)
            .add(&[], "7/any");
        staged.at(Stage::Step7, 0, 1).add(&[], "7/0/1 b");
        staged.at(Stage::Step7, 2, 0).add(&[], "7/2/0");
        staged.at(Stage::Step5, 2, 0).add(&[], "5/2/0");
        staged.at(Stage::Validation, 0, 0).add(&[], "validation");
        assert_eq!(
            messages(staged, "M"),
            "Model validation error: 8 validation errors for M\nM: validation\nM: 3/1/0\n\
             M: 5/2/0\nM: 7/0/0\nM: 7/0/1 a\nM: 7/0/1 b\nM: 7/2/0\nM: 7/any"
        );
    }

    #[test]
    fn a_step_is_stopped_by_an_error_of_steps_2_to_4_only() {
        let mut staged = StagedErrors::default();
        staged.at(Stage::Validation, 0, 0).add(&[], "v");
        staged.at(Stage::Step5, 0, 0).add(&[], "5");
        staged.at(Stage::Step7, 0, 0).add(&[], "7");
        // An empty bucket stops nothing.
        staged.at(Stage::Step2, 0, 0);
        assert!(!staged.stopped(0));
        for (i, stage) in [Stage::Step2, Stage::Step3, Stage::Step4]
            .into_iter()
            .enumerate()
        {
            staged.at(stage, i + 1, 0).add(&[], "x");
            assert!(staged.stopped(i + 1), "{stage:?}");
        }
        assert!(!staged.stopped(0));
        assert!(!staged.stopped(5));
    }

    #[test]
    fn retain_keeps_the_keys_it_is_told_to() {
        let mut staged = StagedErrors::default();
        staged.at(Stage::Step6, 0, 1).add(&[], "6/0/1");
        staged.at(Stage::Step6, 0, 2).add(&[], "6/0/2 dropped");
        staged.at(Stage::Step6, 0, 3).add(&[], "6/0/3 dropped");
        staged.at(Stage::Step6, 1, 2).add(&[], "6/1/2");
        staged.at(Stage::Step5, 0, 2).add(&[], "5/0/2");
        staged.at(Stage::Step7, 0, 2).add(&[], "7/0/2");
        staged.retain(|stage, step, at| !(stage == Stage::Step6 && step == 0 && at >= 2));
        assert_eq!(
            messages(staged, "M"),
            "Model validation error: 4 validation errors for M\nM: 5/0/2\nM: 6/0/1\nM: 6/1/2\n\
             M: 7/0/2"
        );
    }

    #[test]
    fn discard_after_keeps_the_stages_up_to_and_including_its_own() {
        let mut staged = StagedErrors::default();
        staged.at(Stage::Step3, 0, 0).add(&[], "3");
        staged.at(Stage::Step2, 1, 0).add(&[], "2");
        staged
            .at(Stage::Validation, NO_SINGLE_INDEX, 0)
            .add(&[], "v");
        staged.discard_after(Stage::Step2);
        assert_eq!(
            messages(staged, "M"),
            "Model validation error: 2 validation errors for M\nM: v\nM: 2"
        );
    }

    #[test]
    fn a_stopped_steps_errors_from_steps_5_to_8_are_left_out() {
        let mut staged = StagedErrors::default();
        staged
            .at(Stage::Step5, 0, 0)
            .add(&[], "5/0 filed before the stop");
        staged.at(Stage::Step2, 0, 0).add(&[], "2/0");
        staged.at(Stage::Step7, 0, NO_SINGLE_INDEX).add(&[], "7/0");
        staged.at(Stage::Step5, 1, 0).add(&[], "5/1");
        staged.at(Stage::Step7, 1, 0).add(&[], "7/1");
        staged.at(Stage::Step8, 0, 0).add(&[], "8/0");
        staged.at(Stage::Step8, 1, NO_SINGLE_INDEX).add(&[], "8/1");
        staged
            .at(Stage::Step8, NO_SINGLE_INDEX, 0)
            .add(&[], "8/any");
        staged
            .at(Stage::Step7, NO_SINGLE_INDEX, 0)
            .add(&[], "7/any");
        assert_eq!(
            messages(staged, "M"),
            "Model validation error: 6 validation errors for M\nM: 2/0\nM: 5/1\nM: 7/1\nM: 7/any\n\
             M: 8/1\nM: 8/any"
        );
    }

    /// A Step's Environment selection errors are those of §7.4.1 steps 2 to
    /// 8 filed for it, less steps 5 to 8 when it is stopped, and none from
    /// before step 2.
    #[test]
    fn errors_by_step_are_a_steps_selection_errors() {
        let mut staged = StagedErrors::default();
        staged.at(Stage::Validation, 0, 0).add(&[], "v/0");
        staged.at(Stage::Step5, 0, 0).add(&[], "5/0");
        staged.at(Stage::Step3, 1, 0).add(&[], "3/1");
        staged.at(Stage::Step6, 1, 0).add(&[], "6/1 left out");
        staged.at(Stage::Step8, 2, 0);
        let by_step = staged.errors_by_step();
        let messages = |step: usize| -> Vec<String> {
            by_step
                .get(&step)
                .into_iter()
                .flatten()
                .map(|e| e.message.clone())
                .collect()
        };
        assert_eq!(messages(0), ["5/0"]);
        assert_eq!(messages(1), ["3/1"]);
        assert!(!by_step.contains_key(&2));
        assert_eq!(by_step.len(), 2);
    }
}
