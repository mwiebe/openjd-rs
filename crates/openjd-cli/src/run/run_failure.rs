// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The run's failure flag.
//!
//! Once a run has failed, `openjd run` runs no further Task, so every
//! Service's scope has completed ("because the scope failed or was canceled",
//! How Jobs Are Run "Service lifecycle" constraint 6), and nothing observed
//! in a Service Session after that is a failure of the Service ("Service
//! failure and restart"). The flag is therefore set only together with the
//! decision to end every Service Session ([`RunFailure::set`]), so no
//! Environment that lists a Service can exit between the two
//! (specs/sessions/service-session.md, the route table of `openjd run`).

use super::services::ServiceManager;

/// Whether the run has failed: `openjd run` then runs no further Task and
/// exits 1. Its field is private to this module, so the only way to set it
/// is [`set`](Self::set), which decides every Service's end too.
#[derive(Debug, Default)]
pub(super) struct RunFailure {
    failed: bool,
}

impl RunFailure {
    /// Whether the run has failed.
    pub(super) fn is_set(&self) -> bool {
        self.failed
    }

    /// Record that the run has failed, and decide the end of every active
    /// Service's Service Session ([`ServiceManager::complete_all_scopes`]),
    /// wherever it is held, before anything else of the run happens.
    pub(super) fn set(&mut self, services: &mut ServiceManager) {
        self.failed = true;
        services.complete_all_scopes();
    }
}
