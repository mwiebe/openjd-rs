// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

use std::time::{Duration, Instant};

/// Maximum time to forward output after the direct command exits.
///
/// Mirrors `subprocess::STDOUT_GRACE_TIME` in the parent crate. The equality test in
/// `subprocess.rs` pins the two crate-local constants together.
pub(crate) const OUTPUT_DRAIN_AFTER_COMMAND_EXIT: Duration = Duration::from_secs(5);

/// With `endAtExit`, the drain after the command's exit also ends once no output has
/// come for this long.
///
/// Mirrors `subprocess::EXIT_DRAIN_IDLE` in the parent crate; the same equality test
/// pins them.
pub(crate) const EXIT_DRAIN_IDLE: Duration = Duration::from_millis(50);

/// With `endAtExit`, the drain ends at most this long after a hard kill of the
/// command's process group (tree on Windows): a `TERMINATE` cancel, or the escalation
/// at the end of a notify period.
///
/// Mirrors `subprocess::STDOUT_DRAIN_AFTER_KILL` in the parent crate; the same
/// equality test pins them.
pub(crate) const DRAIN_AFTER_KILL: Duration = Duration::from_secs(1);

/// The drain's bound after a hard kill at `now`: `DRAIN_AFTER_KILL` from the first
/// one. A later kill, such as a second `TERMINATE`, does not move it.
pub(crate) fn first_kill_bound(bound: Option<Instant>, now: Instant) -> Option<Instant> {
    Some(bound.unwrap_or(now + DRAIN_AFTER_KILL))
}

/// Whether the end-at-exit drain is over at `now`, the one rule both runners use
/// (embedded-cross-user-helper.md "Ending at the command's exit", rule 2): the output
/// reached EOF (`output_done`); `OUTPUT_DRAIN_AFTER_COMMAND_EXIT` has passed since the
/// exit at `exit_at`; `EXIT_DRAIN_IDLE` has passed with no output since the later of the
/// exit and the last output read (`last_output_at`); or the bound after a hard kill
/// (`kill_drain_deadline`) has passed.
pub(crate) fn end_at_exit_drain_over(
    now: Instant,
    exit_at: Instant,
    last_output_at: Option<Instant>,
    output_done: bool,
    kill_drain_deadline: Option<Instant>,
) -> bool {
    let idle_from = last_output_at.map_or(exit_at, |t| t.max(exit_at));
    output_done
        || now >= exit_at + OUTPUT_DRAIN_AFTER_COMMAND_EXIT
        || now >= idle_from + EXIT_DRAIN_IDLE
        || kill_drain_deadline.is_some_and(|d| now >= d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second hard kill does not move the drain's bound after the first.
    #[test]
    fn the_bound_after_a_kill_is_the_first_one_s() {
        let now = Instant::now();
        let first = first_kill_bound(None, now);
        assert_eq!(first, Some(now + DRAIN_AFTER_KILL));
        assert_eq!(
            first_kill_bound(first, now + Duration::from_millis(700)),
            first
        );
    }

    /// The end-at-exit drain ends at EOF, 5 s after the exit, 50 ms with no output
    /// counted from the later of the exit and the last output, or at the bound after
    /// a hard kill; and not before any of these.
    #[test]
    fn the_drain_ends_at_the_first_of_its_bounds() {
        let at = Instant::now() + Duration::from_secs(10);
        let ms = |n: u64| Duration::from_millis(n);
        let over = end_at_exit_drain_over;
        // Nothing is due just after the exit.
        assert!(!over(at + ms(10), at, None, false, None));
        assert!(over(at + ms(10), at, None, true, None));
        // Idle from the exit when the last output came before it.
        assert!(!over(at + ms(49), at, Some(at - ms(1000)), false, None));
        assert!(over(at + ms(50), at, Some(at - ms(1000)), false, None));
        // Idle from the last output when it came after the exit.
        assert!(!over(at + ms(80), at, Some(at + ms(40)), false, None));
        assert!(over(at + ms(90), at, Some(at + ms(40)), false, None));
        // Output that keeps coming is cut at 5 s.
        assert!(!over(at + ms(4999), at, Some(at + ms(4990)), false, None));
        assert!(over(at + ms(5000), at, Some(at + ms(4999)), false, None));
        // The bound after a kill.
        let kill = Some(at + ms(1000));
        assert!(!over(at + ms(999), at, Some(at + ms(990)), false, kill));
        assert!(over(at + ms(1000), at, Some(at + ms(999)), false, kill));
    }
}
