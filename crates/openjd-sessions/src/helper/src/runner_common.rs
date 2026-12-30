// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

use std::time::Duration;

/// Maximum time to forward output after the direct command exits.
///
/// Mirrors `subprocess::STDOUT_GRACE_TIME` in the parent crate. The equality test in
/// `subprocess.rs` pins the two crate-local constants together.
pub(crate) const OUTPUT_DRAIN_AFTER_COMMAND_EXIT: Duration = Duration::from_secs(5);

/// The least a daemon's exit read takes of what its output pipe gives at
/// once (Template Schemas §4.6 item 4 case 2), besides the bytes the
/// reader already holds; with those, also its cap on lines, since a line
/// takes at least its newline. Both runners use it (`runner::read_at_exit`,
/// `runner_win::read_at_exit`). Mirrors `subprocess::READ_AT_EXIT_MIN_BYTES`
/// in the parent crate; the equality test in `subprocess.rs` pins the two.
pub(crate) const READ_AT_EXIT_MIN_BYTES: usize = 65_536;
