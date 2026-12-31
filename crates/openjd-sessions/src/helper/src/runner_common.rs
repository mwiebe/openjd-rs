// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

use std::time::Duration;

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
