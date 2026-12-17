// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Validate or reject `COLOCATED_SERVICE` features (RFC 0014, Template
//! Schemas §9 item 11, §9.10): a Service's `placement`.
//!
//! A document that lists `COLOCATED_SERVICE` also lists `SERVICE`
//! ([`check_prerequisite`]). Without the extension, a Service's
//! `placement` is an error. With it, a `WITH_CONSUMERS` Service gives no
//! port number (§9.10 constraint 3), and an `ANY_HOST` Service does not
//! depend on a `WITH_CONSUMERS` one (§9.10 constraint 1) by an edge known
//! at template validation: listing it, or entering an Environment its
//! Sessions are known to enter that lists it. The same rule over the
//! combined Job, for the edges known only then and across documents
//! (§9.10 constraint 2), and the combined attribute check of §9.10 are
//! job creation's (`job::create_job`). A `placement` value that is not
//! recognized is a decode error.

use super::format_strings::KnownEnableIfs;
use super::service::CappedReports;
use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::service_scope::{
    any_host_on_with_consumers, environment_template_graph, known_job_template_graph,
    DependencyGraph,
};
use crate::template::{Entrances, EnvironmentTemplate, JobTemplate, Service, ServicePlacement};
use crate::types::{ModelExtension, ValidationContext};

/// Template Schemas §1.1 item 3, §9.10: a document that lists
/// `COLOCATED_SERVICE` also lists `SERVICE`. Reports the error and returns
/// `false` when it does not; every `COLOCATED_SERVICE` rule is about a
/// Service, so the document is then rejected with this error alone.
/// `SERVICE`'s own prerequisites are [`super::service::check_prerequisites`].
pub(super) fn check_prerequisite(ctx: &ValidationContext, errors: &mut ValidationErrors) -> bool {
    if !ctx.profile.has_extension(ModelExtension::ColocatedService)
        || ctx.profile.has_extension(ModelExtension::Service)
    {
        return true;
    }
    errors.add(
        &path_field(&[], "extensions"),
        "COLOCATED_SERVICE requires SERVICE, and so EXPR and ENV_PARAMS; SERVICE must also be \
         listed in the template's `extensions` (Template Schemas §1.1 item 3, §9.10, RFC 0014).",
    );
    false
}

/// The message for a `port` of a `WITH_CONSUMERS` Service (§9.10
/// constraint 3).
pub(crate) const WITH_CONSUMERS_PORT_MESSAGE: &str =
    "a Service whose placement is WITH_CONSUMERS must not provide a port number, as a literal or \
     a format string; the scheduler allocates every number of its host instances (Template \
     Schemas §9.10 constraint 3).";

/// Gate or validate the `placement` of each Service of `services` at
/// `list_path`: without `COLOCATED_SERVICE` each written one is an error;
/// with it, a `WITH_CONSUMERS` Service's `ports` give no `port` (§9.10
/// constraint 3).
fn check_services(
    services: &[Service],
    list_path: &[PathElement],
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    let enabled = ctx.profile.has_extension(ModelExtension::ColocatedService);
    for (k, svc) in services.iter().enumerate() {
        let svc_path = path_index(list_path, k);
        if !enabled {
            if svc.placement.is_some() {
                errors.add(
                    &path_field(&svc_path, "placement"),
                    "placement requires the COLOCATED_SERVICE extension.",
                );
            }
            continue;
        }
        if svc.placement() != ServicePlacement::WithConsumers {
            continue;
        }
        // An oversized `ports` list is reported by pass 12 and still
        // walked here, so after MAX_REPORTED_LIST_ERRORS errors the rest
        // are counted in one (Q14).
        let ports_path = path_field(&svc_path, "ports");
        let mut reports = CappedReports::default();
        for (i, port) in svc.ports.iter().enumerate() {
            if port.port.is_some() {
                reports.add(
                    errors,
                    &path_field(&path_index(&ports_path, i), "port"),
                    || WITH_CONSUMERS_PORT_MESSAGE.to_string(),
                );
            }
        }
        reports.finish(errors, &ports_path, "ports that provide a port number");
    }
}

/// §9.10 constraint 1 over `graph`, whose nodes `first_service..` are
/// `services`, index for index, each error at `services[k]` under
/// `list_path`.
fn check_dependencies(
    graph: &DependencyGraph,
    first_service: usize,
    services: &[Service],
    list_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let placement_of = |i: usize| {
        i.checked_sub(first_service)
            .and_then(|k| services.get(k))
            .map(Service::placement)
    };
    for (from, message) in any_host_on_with_consumers(graph, placement_of, |_| true) {
        errors.add(&path_index(list_path, from - first_service), message);
    }
}

/// Validate or reject `COLOCATED_SERVICE` in `jt` (the Job Template's
/// `services`). Runs only when the document lists `SERVICE`; without it
/// `services` itself is rejected.
pub(super) fn validate_colocated_service_job_template(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    if !ctx.profile.has_extension(ModelExtension::Service) {
        return;
    }
    let services = jt.services();
    let list_path = path_field(&[], "services");
    check_services(services, &list_path, ctx, errors);
    if !ctx.profile.has_extension(ModelExtension::ColocatedService) {
        return;
    }
    let entrances = Entrances::from_known_enable_ifs(jt, known);
    let graph = known_job_template_graph(jt, &entrances).graph;
    check_dependencies(&graph, jt.steps.len(), services, &list_path, errors);
}

/// [`validate_colocated_service_job_template`] for an Environment
/// Template's `services`: §9.10 constraint 1 over its Services' own
/// `service` entries and the document's `environment` where its Sessions
/// are known to enter it (§9.10 constraint 2, "Two Services of one
/// Environment Template").
pub(super) fn validate_colocated_service_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
    known: &KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    if !ctx.profile.has_extension(ModelExtension::Service) {
        return;
    }
    let services = et.services();
    let list_path = path_field(&[], "services");
    check_services(services, &list_path, ctx, errors);
    if !ctx.profile.has_extension(ModelExtension::ColocatedService) {
        return;
    }
    let graph = environment_template_graph(et, known);
    check_dependencies(&graph, 0, services, &list_path, errors);
}
