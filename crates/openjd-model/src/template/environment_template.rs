// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Environment template per spec §1.2.

use super::constrained_strings::ExtensionName;
use super::environment::Environment;
use super::parameters::JobParameterDefinition;
use super::service::Service;
use serde::Deserialize;

/// §1.2 EnvironmentTemplate
///
/// Defines an Environment, a list of Services (`SERVICE` extension, RFC
/// 0009), or both; template validation rejects a document that defines
/// neither.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub struct EnvironmentTemplate {
    pub specification_version: String,
    /// §1.2 item 2 — ignored, as on the Job Template; allowed for
    /// compatibility with JSON-editing IDEs.
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    /// §1.2 item 3 — the extensions this document uses. Applies to this
    /// document only; a Job Template need not list the extensions used by
    /// the Environment Templates a scheduler applies to it, or vice versa.
    pub extensions: Option<Vec<ExtensionName>>,
    pub parameter_definitions: Option<Vec<JobParameterDefinition>>,
    /// §1.2 item 5 — the Environment this template defines. Required
    /// unless the document lists `SERVICE` (RFC 0009), in which case at
    /// least one of `environment` or `services` is. (`services` without
    /// `SERVICE` is rejected for the missing extension.)
    pub environment: Option<Environment>,
    /// §1.2 item 6 (RFC 0009) — the Services this template defines, which a
    /// scheduler applies per Job with Job scope ("external Services", see
    /// §1.2.2). Requires the `SERVICE` extension; same list constraints as a
    /// Job Template's `services`. A Service here may list other Services of
    /// this document and `environment:` entries, which follow a Step's rules
    /// with this document in place of the Job Template (§1.2 item 6
    /// constraint 5).
    pub services: Option<Vec<Service>>,
}

impl EnvironmentTemplate {
    /// The Environment this template defines, if any.
    pub fn environment(&self) -> Option<&Environment> {
        self.environment.as_ref()
    }

    /// The Services this template defines, in declaration order; empty when
    /// `services` is absent.
    pub fn services(&self) -> &[Service] {
        self.services.as_deref().unwrap_or_default()
    }

    /// The template's own profile: its specification revision and the
    /// extensions it declares, as [`JobTemplate::profile`](super::JobTemplate::profile)
    /// gives a Job Template's. An extension applies to the document that
    /// lists it (Template Schemas §1.2 item 3), so the merge of Job
    /// Parameter definitions applies each template's own RANGE_EXPR length
    /// rule (§2.10), and a submission evaluates the template's own
    /// Environment and Services (RFC 0009) under it.
    pub fn profile(&self) -> crate::ModelProfile {
        crate::ModelProfile::of_document(
            &self.specification_version,
            self.extensions.iter().flatten().map(|e| e.as_str()),
        )
    }

    /// Convenience: wrap [`profile`](Self::profile) in a
    /// [`ValidationContext`](crate::types::ValidationContext) with default
    /// caller limits — the "do what the document says" context. Callers
    /// that set caller limits at decode should carry them here with
    /// [`with_caller_limits`](crate::types::ValidationContext::with_caller_limits).
    pub fn default_validation_context(&self) -> crate::types::ValidationContext {
        crate::types::ValidationContext::from_profile(self.profile())
    }
}
