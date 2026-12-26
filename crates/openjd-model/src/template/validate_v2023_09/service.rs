// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Pass 12: `SERVICE` — validate or reject (RFC 0009, Template Schemas §9).
//!
//! Six fields are gated by the `SERVICE` extension:
//! - `services` on the job template root (§1.1 item 8)
//! - `externalServices` on the job template root (§1.1 item 9)
//! - `services` on the environment template root (§1.2)
//! - `dependencies` on `<Environment>` (§4 item 8)
//! - `service` on `<StepDependency>` (§3.2 item 4)
//!
//! (The `onWrapService*` hooks on `<EnvironmentActions>`, gated on both
//! `WRAP_ACTIONS` and `SERVICE`, are handled by pass 10 with the other wrap
//! hooks.)
//!
//! When the extension is not enabled, using any of these fields is a
//! validation error and nothing inside the lists is examined
//! ([`gate_services_job_template`] / [`gate_services_environment_template`],
//! run ahead of every other pass so these errors lead the list; what follows
//! from the missing extension — a `Service.*` reference to a Service the
//! gated lists name — is left unreported as a consequence). When it is
//! enabled, this pass additionally enforces:
//!
//! - **Prerequisites.** A template that lists `SERVICE` in
//!   `extensions:` must also list `EXPR` and `ENV_PARAMS` (Template Schemas
//!   §9; [`check_prerequisites`], run before any pass).
//! - **List shape.** Each `services` / `externalServices` list has 1–10
//!   elements (§1.1 items 8–9, §1.2).
//! - **Name uniqueness.** Service names are unique within a list,
//!   requirement names are unique within theirs, and no requirement bears
//!   the name of an inline Service (§9.2, §1.1 item 9.4).
//! - **`service: <name>`** (§3.2 constraint 10): on a Step or a
//!   Service, the name is a Service of the document's `services` or, in a
//!   Job Template, of its `externalServices`. (Step targets, self
//!   dependency, duplicates and the one-of rule are pass 6's for a Step; a
//!   Service's `dependencies` are checked wholly here: at least one
//!   element, each entry exactly one of `dependsOn` / `step` / `service` /
//!   `environment`, naming a Step of the Job Template or a Service other
//!   than itself, no duplicates, and in an Environment Template only the
//!   `service` key. A Service's `environment:` entries are pass 11's, as a
//!   Step's are.) A
//!   `service` entry that names no Service but a Step of that name gets `;
//!   did you mean 'dependsOn: <name>'?`, and a `dependsOn` that names no
//!   Step but a Service of that name the mirror hint
//!   ([`super::helpers::dependency_kind_hint`]).
//! - **One acyclic graph.** The `dependencies` of the document's Steps,
//!   Services, and Job Environments form one graph with every kind of
//!   edge — each Step and each Service whose Sessions enter a Job
//!   Environment gains an edge to every Service it lists — which must be
//!   acyclic (§3.2 constraint 12). Template validation reports a cycle all
//!   of whose edges are known (every `enableIf` they depend on known by
//!   §7.6 rule 5, and no Environment in an `exclusiveGroup`); job creation
//!   checks the rest. The error names the
//!   cycle and, when entering a Job Environment closed it, the
//!   Environment. See [`crate::template::service_scope`].
//! - **Scope** (§9.1): every Service of a Job Template has a
//!   non-empty scope — some Step lists it, directly or through other
//!   Services, or enters a Job Environment that lists it — else it is
//!   unused and rejected by name; a Service listed only by unused Services
//!   is unused, and the message names them. Where the scope depends on an
//!   `enableIf` not known (§7.6 rule 5), only a Service that no Step can be
//!   in the scope of is rejected here; job creation decides the rest.
//! - **`<Environment>.dependencies`** (§4 item 8):
//!   permitted only on a `jobEnvironments` entry and on an
//!   Environment Template's `environment`, never on a `stepEnvironments`
//!   entry; at least one element; every entry with the `service` key (a
//!   `dependsOn` entry is rejected — an Environment is entered by Sessions,
//!   not scheduled) naming a Service of the document's `services` or, in a
//!   Job Template, of its `externalServices`; and no Service listed twice.
//! - **`<Service>` structure** (§9–§9.7): identifier names that are not
//!   `File`; 1–10 uniquely named ports; literal `port` in 1–65535; the
//!   literal `<ServiceHealthCheck>` numeric fields
//!   (`readinessIntervalSeconds`, `readinessTimeoutSeconds`,
//!   `healthIntervalSeconds`, `failureThreshold`) positive; literal
//!   `maxRestarts` non-negative, and a literal `maxRestarts` greater than 0
//!   accompanied by `completedTasks` (§9.5 item 2 — a
//!   format-string `maxRestarts` is checked at job creation);
//!   `onHealthCheck` defined iff the health
//!   check type is `COMMAND`; a `TCP_CONNECT` check's `ports` has at most
//!   10 entries, names no port twice, and every port it names is declared
//!   and has `protocol: TCP`; a Service none of whose ports is TCP
//!   declares a `STDOUT` or `COMMAND` check; a `STDOUT` check gives
//!   `failureThreshold` only together with `healthIntervalSeconds` (§9 item
//!   7, §9.4 items 3 and 6 — a `STDOUT` check's
//!   `readinessIntervalSeconds` is rejected as an unknown field at decode,
//!   as `ports` is on anything but `TCP_CONNECT`); no two ports of the same
//!   `protocol` have the same literal `port` number (§9 item 6.4 —
//!   format-string numbers are checked at job creation).
//!   `description`, `variables`, `hostRequirements`, embedded files and
//!   every `<Action>` reuse the pass-6 validators.
//! - **`<ServiceRequirement>` structure** (§9.8): an identifier name that is
//!   not `File`; 1–10 uniquely named ports, each an identifier other than
//!   `File`.
//! - **Bounded errors** (Q14): an oversized `ports` list is reported as
//!   such and still checked in full, with one map lookup per entry; each
//!   kind of per-entry error of one list is reported at most
//!   [`MAX_REPORTED_LIST_ERRORS`] times and the rest counted in one error
//!   on the list ([`CappedReports`]), and a name the messages echo is
//!   shortened.
//!
//! The numeric `@fmtstring` fields are modeled like `<Action>.timeout`: a
//! value without an expression is checked here, and a format string is
//! resolved and range-checked at job creation. Format-string *scopes*
//! (`Service.*`, §9 visibility rule, §9 job-creation exclusion) and `let`
//! bindings are validated by the format-string pass, not here.

use std::collections::{HashMap, HashSet};

use super::helpers::dependency_kind_hint;
use super::structure::{
    validate_action, validate_embedded_files, validate_host_requirements_in_context,
    validate_variables,
};
use super::{EffectiveLimits, EffectiveRules};
use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::service_scope::{
    environment_template_service_cycle_with, ComputedServiceScope,
};
use crate::template::*;
use crate::types::{ModelExtension, ValidationContext};

/// §1.1 items 8–9 / §1.2 / §9 item 6 / §9.8 item 2: maximum elements in a
/// Service list, a requirement list, and a `ports` list.
const MAX_SERVICES: usize = 10;
pub(crate) const MAX_PORTS: usize = 10;

/// §9.2 / §9.3: the name reserved for `Service.File.*` references.
pub(crate) const RESERVED_FILE_NAME: &str = "File";

/// Validate RFC 0009 constraints for a job template that declares
/// `SERVICE`: every Service and requirement, every `service` dependency,
/// the combined dependency graph and the Services' scopes, and every
/// Environment's `dependencies`. (The prerequisites are
/// [`check_prerequisites`]'s and the gated fields
/// [`gate_services_job_template`]'s, both ahead of every other pass.)
pub fn validate_services_job_template(
    jt: &JobTemplate,
    limits: &EffectiveLimits,
    rules: &EffectiveRules,
    ctx: &ValidationContext,
    known_enable_ifs: &super::format_strings::KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    if !ctx.profile.has_extension(ModelExtension::Service) {
        // The gated fields were reported by `gate_services_job_template`,
        // ahead of every other pass.
        return;
    }

    let mut service_names: HashSet<&str> = HashSet::new();
    if let Some(services) = &jt.services {
        let list_path = path_field(&[], "services");
        validate_service_list(services, &list_path, limits, rules, ctx, errors);
        check_environment_entry_limit(services, &list_path, ctx, errors);
        service_names.extend(services.iter().map(|s| s.name.as_str()));
    }
    let env_params = ctx.profile.has_extension(ModelExtension::EnvParams);
    validate_job_template_dependencies(jt, env_params, known_enable_ifs, errors);

    if let Some(requirements) = &jt.external_services {
        let list_path = path_field(&[], "externalServices");
        validate_requirement_list(requirements, &list_path, &service_names, limits, errors);
    }

    // §4 item 8: `dependencies` on every Environment.
    let known = EnvironmentDependencyTargets {
        services: &service_names,
        required: &jt
            .external_services()
            .iter()
            .map(|r| r.name.as_str())
            .collect(),
        where_: "no Service of that name in services or externalServices",
    };
    if let Some(envs) = &jt.job_environments {
        let envs_path = path_field(&[], "jobEnvironments");
        for (i, env) in envs.iter().enumerate() {
            let env_path = path_index(&envs_path, i);
            validate_environment_dependencies(
                env,
                &env_path,
                EnvironmentKind::Job,
                &known,
                env_params,
                errors,
            );
        }
    }
    for (i, step) in jt.steps.iter().enumerate() {
        let Some(envs) = &step.step_environments else {
            continue;
        };
        let envs_path = path_field(
            &[PathElement::Field("steps".into()), PathElement::Index(i)],
            "stepEnvironments",
        );
        for (j, env) in envs.iter().enumerate() {
            let env_path = path_index(&envs_path, j);
            validate_environment_dependencies(
                env,
                &env_path,
                EnvironmentKind::Step,
                &known,
                env_params,
                errors,
            );
        }
    }
}

/// Report the `SERVICE`-gated fields of a job template that does not
/// declare the extension: `services`, `externalServices`, the `service` key
/// of every Step's `dependencies` entries, and every Environment's
/// `dependencies`. Nothing inside the lists is examined.
/// Runs ahead of every other pass so that these errors come first: an
/// `Undefined variable: 'Service.X.p.port'` that follows from the missing
/// extension is a consequence, and pass 8 leaves it unreported (see
/// [`super::service_diagnostics`]). Does nothing when the extension is
/// declared.
pub fn gate_services_job_template(
    jt: &JobTemplate,
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    if ctx.profile.has_extension(ModelExtension::Service) {
        return;
    }
    if jt.services.is_some() {
        errors.add(
            &path_field(&[], "services"),
            "services requires the SERVICE extension.",
        );
    }
    if jt.external_services.is_some() {
        errors.add(
            &path_field(&[], "externalServices"),
            "externalServices requires the SERVICE extension.",
        );
    }
    if let Some(envs) = &jt.job_environments {
        let envs_path = path_field(&[], "jobEnvironments");
        for (i, env) in envs.iter().enumerate() {
            gate_environment_fields(env, &path_index(&envs_path, i), errors);
        }
    }
    for (i, step) in jt.steps.iter().enumerate() {
        let step_path = [PathElement::Field("steps".into()), PathElement::Index(i)];
        gate_service_dependencies(
            step.dependencies.as_deref(),
            &path_field(&step_path, "dependencies"),
            errors,
        );
        let Some(envs) = &step.step_environments else {
            continue;
        };
        let envs_path = path_field(&step_path, "stepEnvironments");
        for (j, env) in envs.iter().enumerate() {
            gate_environment_fields(env, &path_index(&envs_path, j), errors);
        }
    }
}

/// §3.2 item 4 without `SERVICE`: the `service` key of a `<StepDependency>`
/// is an unknown field, reported on the entry's `service` path.
fn gate_service_dependencies(
    deps: Option<&[StepDependency]>,
    deps_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    for (j, dep) in deps.into_iter().flatten().enumerate() {
        if dep.service.is_some() {
            errors.add(
                &path_field(&path_index(deps_path, j), "service"),
                "service requires the SERVICE extension.",
            );
        }
    }
}

/// As [`gate_services_job_template`], for an environment template:
/// `services` and the Environment's `dependencies`.
pub fn gate_services_environment_template(
    et: &EnvironmentTemplate,
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    if ctx.profile.has_extension(ModelExtension::Service) {
        return;
    }
    if et.services.is_some() {
        errors.add(
            &path_field(&[], "services"),
            "services requires the SERVICE extension.",
        );
    }
    if let Some(env) = &et.environment {
        gate_environment_fields(env, &path_field(&[], "environment"), errors);
    }
}

/// §4 item 8 without `SERVICE`: `dependencies` on an Environment is
/// rejected outright.
fn gate_environment_fields(
    env: &Environment,
    env_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if env.dependencies.is_some() {
        errors.add(
            &path_field(env_path, "dependencies"),
            "dependencies requires the SERVICE extension.",
        );
    }
}

/// Where an Environment's `dependencies` entry may point (§4 item 8
/// constraint 2): the document's `services` and, in a Job Template, its
/// `externalServices`; `where_` says which lists were searched.
struct EnvironmentDependencyTargets<'a> {
    services: &'a HashSet<&'a str>,
    required: &'a HashSet<&'a str>,
    where_: &'static str,
}

impl EnvironmentDependencyTargets<'_> {
    /// Every Service name an entry could have meant.
    fn all(&self) -> impl Iterator<Item = &str> {
        self.services.iter().chain(self.required.iter()).copied()
    }
}

/// Which list an Environment is an entry of, for §4 item 8 constraint 4.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnvironmentKind {
    /// A `jobEnvironments` entry, or an Environment Template's
    /// `environment`: may give `dependencies`.
    Job,
    /// A `stepEnvironments` entry: follows its Step's `dependencies` and may
    /// not give a list of its own.
    Step,
}

/// §4 item 8: validate one Environment's
/// `dependencies` at `env_path`, with `SERVICE` declared. A Step
/// Environment may not give the list at all; else the list is non-empty,
/// every entry uses the `service` key (a `dependsOn` entry is rejected — an
/// Environment is entered, not scheduled; a malformed entry is rejected as
/// such) and names a Service in `known`, and no Service is listed twice.
fn validate_environment_dependencies(
    env: &Environment,
    env_path: &[PathElement],
    kind: EnvironmentKind,
    known: &EnvironmentDependencyTargets<'_>,
    env_params: bool,
    errors: &mut ValidationErrors,
) {
    let Some(deps) = &env.dependencies else {
        return;
    };
    let deps_path = path_field(env_path, "dependencies");
    if kind == EnvironmentKind::Step {
        errors.add(
            &deps_path,
            "a Step Environment follows its Step's dependencies and must not give a dependencies \
             list of its own (Template Schemas §4 item 8 constraint 4).",
        );
        return;
    }
    if deps.is_empty() {
        errors.add(&deps_path, "must not be empty.");
    }
    let mut seen: HashSet<DependencyTarget<'_>> = HashSet::new();
    for (j, dep) in deps.iter().enumerate() {
        let dep_path = path_index(&deps_path, j);
        check_non_step_list_entry(dep, &dep_path, ListOwner::Environment, env_params, errors);
        match dep.target() {
            None => errors.add(&dep_path, malformed_service_owned_dependency(dep)),
            Some(target @ DependencyTarget::Step(name, key)) => errors.add(
                &dep_path,
                format!(
                    "dependency '{}' names a Step, but an Environment is entered by Sessions, \
                     not scheduled; an Environment may depend only on a Service, as 'service: \
                     <name>'{}",
                    shown_dependency(key.as_str(), name),
                    dependency_kind_hint(target, known.all())
                ),
            ),
            // Reported by `check_non_step_list_entry`.
            Some(DependencyTarget::Environment(_)) => {}
            Some(DependencyTarget::Service(name)) => {
                if !known.services.contains(name) && !known.required.contains(name) {
                    errors.add(
                        &dep_path,
                        unknown_service_dependency(name, known.where_, std::iter::empty()),
                    );
                }
            }
        }
        if dep.target().is_some_and(|t| !seen.insert(dedup_key(t))) {
            errors.add(&dep_path, duplicate_dependency(dep, EchoedName::Shortened));
        }
    }
}

/// The key a dependency target is compared under for §3.2 constraint 11
/// (no target listed twice): a `step:` entry and a `dependsOn:` entry
/// naming one Step are the same target.
pub(super) fn dedup_key(target: DependencyTarget<'_>) -> DependencyTarget<'_> {
    match target {
        DependencyTarget::Step(name, _) => DependencyTarget::Step(name, StepKey::DependsOn),
        other => other,
    }
}

/// Where a `dependencies` list other than a Step's sits, for the rules on
/// its `environment:` entries (Template Schemas §3.2, the paragraph before constraint 10).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListOwner {
    /// A `<Service>` of a Job Template's `services`: may request
    /// Environments as a Step does (pass 11 checks the `environment:`
    /// entries).
    JobTemplateService,
    /// A `<Service>` of an Environment Template's `services`: its
    /// `environment:` entries follow a Step's rules with the document's own
    /// `environment` in the place of a Job Environment (§1.2 item 6
    /// constraint 5), which pass 11 checks, and an enabled one that names
    /// another Environment gives `required: false`
    /// ([`other_document_request_message`]).
    EnvironmentTemplateService,
    /// An `<Environment>`, which does not request another Environment.
    Environment,
}

/// The rules for an entry of a `dependencies` list other than a Step's: a
/// Service's or an Environment's (`SERVICE` lists). The `step:` synonym of
/// `dependsOn:` is read the same as in a Step's list and needs
/// `ENV_PARAMS`. The `environment:` form is permitted in a Step's list and
/// in a Service's, a Job Template's or an Environment Template's (§3.2;
/// Template Schemas §3.2, the paragraph before constraint 10; §1.2 item 6
/// constraint 5), whose `environment:` entries pass 11 checks, and is
/// rejected here for an Environment. `required`, `enableIf`, and
/// `parameters` are permitted only on an `environment:` entry: on any
/// other entry of a Service's list they are rejected with a Step's message
/// ([`super::structure::check_environment_only_keys`]), and on any entry of
/// an Environment's list with this one's.
fn check_non_step_list_entry(
    dep: &StepDependency,
    dep_path: &[PathElement],
    owner: ListOwner,
    env_params: bool,
    errors: &mut ValidationErrors,
) {
    if dep.step.is_some() && !env_params {
        errors.add(
            dep_path,
            "the 'step' form of a dependency requires the ENV_PARAMS extension.",
        );
    }
    let why = match owner {
        ListOwner::JobTemplateService | ListOwner::EnvironmentTemplateService => {
            super::structure::check_environment_only_keys(dep, dep_path, env_params, errors);
            return;
        }
        ListOwner::Environment => {
            "an Environment does not request another Environment (Template Schemas §3.2, \
             the paragraph before constraint 10)"
        }
    };
    if let Some(DependencyTarget::Environment(name)) = dep.target() {
        errors.add(
            dep_path,
            format!(
                "dependency 'environment: {}' names an Environment; {why}.",
                shortened_name(name)
            ),
        );
        // The entry's other keys are part of the same mistake.
        return;
    }
    for (key, present) in [
        ("required", dep.required.is_some()),
        ("enableIf", dep.enable_if.is_some()),
        ("parameters", dep.parameters.is_some()),
    ] {
        if present {
            errors.add(
                &path_field(dep_path, key),
                format!(
                    "'{key}' is permitted only in an 'environment' entry of the dependencies of a \
                     Step or of a Service."
                ),
            );
        }
    }
}

/// §3.2: the message for an entry that gives both keys or neither, in a
/// document without `ENV_PARAMS` (so without `SERVICE` either: an entry
/// that gives a `service` key there is also reported by the SERVICE gate).
pub(super) fn malformed_dependency(dep: &StepDependency) -> String {
    let keys = [&dep.depends_on, &dep.step, &dep.service, &dep.environment]
        .into_iter()
        .filter(|k| k.is_some())
        .count();
    match keys {
        2.. => format!(
            "a dependency names a Step with dependsOn or a Service with service, not both: \
             {{{}}} (Template Schemas §3.2).",
            dep.describe()
        ),
        _ => "a dependency must name a Step with dependsOn or a Service with service; this \
              entry gives neither (Template Schemas §3.2)."
            .to_string(),
    }
}

/// Template Schemas §3.2 constraint 1, for an entry of a Service's
/// or an Environment's `dependencies`, which exist only under `SERVICE` and
/// so always with `ENV_PARAMS`: the same message a Step's entry gets
/// (`validate_dependency_form` in `structure`), naming every form.
pub(super) fn malformed_service_owned_dependency(dep: &StepDependency) -> String {
    let present: Vec<&str> = [
        ("dependsOn", dep.depends_on.is_some()),
        ("step", dep.step.is_some()),
        ("service", dep.service.is_some()),
        ("environment", dep.environment.is_some()),
    ]
    .into_iter()
    .filter_map(|(key, is)| is.then_some(key))
    .collect();
    let all_forms = "must have exactly one of 'dependsOn', 'step', 'service', or 'environment'";
    match present.as_slice() {
        [a, b] => format!("{all_forms}, not both '{a}' and '{b}'."),
        [_, _, _] => format!("{all_forms}, not all three."),
        [_, _, _, _] => format!("{all_forms}, not all four."),
        _ => format!("{all_forms}."),
    }
}

/// How a message echoes the name of a Step or an Environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EchoedName {
    /// Whole, as openjd-rs's own messages echo a Step's or an
    /// Environment's name, such as those about a Step's `dependsOn`.
    Whole,
    /// Shortened ([`shortened_name`]), as every `SERVICE` message echoes a
    /// name.
    Shortened,
}

impl EchoedName {
    /// `name` as such a message shows it.
    pub(crate) fn shown(self, name: &str) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Whole => std::borrow::Cow::Borrowed(name),
            Self::Shortened => std::borrow::Cow::Owned(shortened_name(name)),
        }
    }
}

/// A Step's or a Service's dependency entry as a `SERVICE` message echoes
/// it: `dependsOn: X`, `step: X` or `service: X`, with the name shortened
/// ([`shortened_name`]).
pub(crate) fn shown_dependency(key: &str, name: &str) -> String {
    format!("{key}: {}", shortened_name(name))
}

/// §3.2 constraint 11: `duplicate dependency 'A'.` for a Step named twice,
/// `duplicate dependency 'service: X'.` for a Service. A Step's name is
/// echoed as `echo` says: whole in a Step's `dependencies`, as openjd-rs
/// echoes it, and shortened in the lists only `SERVICE` has. A Service's
/// is always shortened.
pub(super) fn duplicate_dependency(dep: &StepDependency, echo: EchoedName) -> String {
    match dep.target() {
        Some(DependencyTarget::Step(name, _)) => {
            format!("duplicate dependency '{}'.", echo.shown(name))
        }
        Some(DependencyTarget::Service(name)) => {
            format!("duplicate dependency 'service: {}'.", shortened_name(name))
        }
        _ => format!("duplicate dependency '{}'.", dep.describe()),
    }
}

/// `dependency 'service: X' not found: …` — a `service` entry names no
/// Service. `where_` says which lists were searched; `step_names` are the
/// Steps of the template: when one of that name exists the message is
/// instead `dependency 'X' names no Service; did you mean 'dependsOn: X'?`
/// ([`dependency_kind_hint`]).
fn unknown_service_dependency<'a>(
    name: &str,
    where_: &str,
    step_names: impl IntoIterator<Item = &'a str>,
) -> String {
    let hint = dependency_kind_hint(DependencyTarget::Service(name), step_names);
    let name = shortened_name(name);
    if hint == "." {
        format!("dependency 'service: {name}' not found: {where_}.")
    } else {
        format!("dependency '{name}' names no Service{hint}")
    }
}

/// §3.2 constraints 10–12 / §9 item 4 / §3.2 constraint 12, §9.1 rule 4 for a Job Template
/// with `SERVICE`: every `service` entry of a Step's `dependencies` names a
/// Service of `services` or `externalServices`; each Service's
/// `dependencies` is non-empty, every entry exactly one of `dependsOn` /
/// `service`, names Steps of the template or Services other than itself,
/// and lists no target twice; the combined graph — including the edge from
/// every Step to each Service a Job Environment lists — is acyclic (the
/// error names the cycle); and every Service, and every `externalServices`
/// entry, has a non-empty scope. (An Environment's `dependencies` are
/// [`validate_environment_dependencies`]'s.)
fn validate_job_template_dependencies(
    jt: &JobTemplate,
    env_params: bool,
    known_enable_ifs: &super::format_strings::KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    let step_names: HashSet<&str> = jt.steps.iter().map(|s| s.name.as_str()).collect();
    let service_names: HashSet<&str> = jt.services().iter().map(|s| s.name.as_str()).collect();
    let required_names: HashSet<&str> = jt
        .external_services()
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    let where_ = "no Service of that name in services or externalServices";
    let known = || service_names.iter().chain(required_names.iter()).copied();
    let steps = || step_names.iter().copied();

    // Steps: `service` entries (pass 6 did the `dependsOn` entries, the
    // one-of rule and the duplicates).
    for (i, step) in jt.steps.iter().enumerate() {
        let deps_path = path_field(
            &[PathElement::Field("steps".into()), PathElement::Index(i)],
            "dependencies",
        );
        for (j, dep) in step.dependencies.iter().flatten().enumerate() {
            if let Some(name) = dep.service() {
                if !service_names.contains(name) && !required_names.contains(name) {
                    errors.add(
                        &path_index(&deps_path, j),
                        unknown_service_dependency(name, where_, steps()),
                    );
                }
            }
        }
    }

    // Services: the whole list.
    let list_path = path_field(&[], "services");
    for (k, svc) in jt.services().iter().enumerate() {
        let Some(deps) = &svc.dependencies else {
            continue;
        };
        let deps_path = path_field(&path_index(&list_path, k), "dependencies");
        if deps.is_empty() {
            errors.add(&deps_path, "must not be empty.");
        }
        let mut seen: HashSet<DependencyTarget<'_>> = HashSet::new();
        for (j, dep) in deps.iter().enumerate() {
            let dep_path = path_index(&deps_path, j);
            check_non_step_list_entry(
                dep,
                &dep_path,
                ListOwner::JobTemplateService,
                env_params,
                errors,
            );
            match dep.target() {
                None => errors.add(&dep_path, malformed_service_owned_dependency(dep)),
                Some(DependencyTarget::Step(name, _)) => {
                    if !step_names.contains(name) {
                        errors.add(
                            &dep_path,
                            unknown_step_dependency(name, known(), EchoedName::Shortened),
                        );
                    }
                }
                // Pass 11 checks the entry (Template Schemas §3.2, the
                // paragraph before constraint 10).
                Some(DependencyTarget::Environment(_)) => {}
                Some(DependencyTarget::Service(name)) => {
                    if name == svc.name {
                        errors.add(&dep_path, "cannot depend on itself.");
                    } else if !service_names.contains(name) && !required_names.contains(name) {
                        errors.add(&dep_path, unknown_service_dependency(name, where_, steps()));
                    }
                }
            }
            // Pass 11 reports a repeated `environment:` entry (§3.2 constraint 3).
            if dep
                .target()
                .filter(|t| !matches!(t, DependencyTarget::Environment(_)))
                .is_some_and(|t| !seen.insert(dedup_key(t)))
            {
                errors.add(&dep_path, duplicate_dependency(dep, EchoedName::Shortened));
            }
        }
    }

    // The combined graph (Steps, Services, and the edges a Job
    // Environment's entries add) and the scopes.
    let scopes = match crate::template::service_scope::compute_service_scopes_with(
        jt,
        &crate::template::Entrances::from_known_enable_ifs(jt, known_enable_ifs),
    ) {
        Ok(scopes) => scopes,
        Err(cycle) => {
            errors.add(&[], cycle.to_string());
            return;
        }
    };
    // Each list's unused entries are reported ten times and then counted
    // (Q14): a list over ten entries is an error of its own, and a message
    // is built only when it is reported.
    let mut unused = CappedReports::default();
    for (k, svc) in jt.services().iter().enumerate() {
        let Some(computed) = scopes.get(&svc.name) else {
            continue;
        };
        if computed.is_unused() {
            unused.add(errors, &path_index(&list_path, k), || {
                unused_service_message(computed)
            });
        }
    }
    unused.finish(errors, &list_path, "unused Services");
    // §9.1 rule 4 for `externalServices` entries: one that no Step, Service,
    // or Job Environment lists confers no scope on the Service it is matched
    // to, and nothing can reference it (§9.8).
    let requirements_path = path_field(&[], "externalServices");
    let mut unused = CappedReports::default();
    for (k, req) in jt.external_services().iter().enumerate() {
        if !scopes.requirement_possibly_used(&req.name) {
            unused.add(errors, &path_index(&requirements_path, k), || {
                // The inline Services that list the entry, which are
                // therefore unused themselves (§9.1 rule 4) — named so the
                // message points at the right fix.
                let listers: Vec<&str> = jt
                    .services()
                    .iter()
                    .filter(|svc| lists_service(svc.dependencies.as_deref(), &req.name))
                    .map(|svc| svc.name.as_str())
                    .collect();
                unused_external_service_message(&req.name, &listers)
            });
        }
    }
    unused.finish(errors, &requirements_path, "unused requirements");
}

/// §9.1 rule 4 applied to an `externalServices` entry: the message for an
/// entry in whose scope no Step falls, naming the inline Services that list
/// it when that is why (they are unused too).
fn unused_external_service_message(name: &str, listers: &[&str]) -> String {
    let name = shortened_name(name);
    let listers: Vec<String> = listers.iter().map(|s| shortened_name(s)).collect();
    match listers.as_slice() {
        [] => format!(
            "external Service '{name}' is unused: no Step, Service, or Job Environment lists it."
        ),
        [only] => format!(
            "external Service '{name}' is unused: no Step is in its scope (Service '{only}' lists \
             it, but no Step is in {only}'s scope either)."
        ),
        many => {
            let quoted: Vec<String> = many.iter().map(|s| format!("'{s}'")).collect();
            let (init, last) = quoted.split_at(quoted.len() - 1);
            format!(
                "external Service '{name}' is unused: no Step is in its scope (Services {} and {} \
                 list it, but no Step is in their scope either).",
                init.join(", "),
                last[0]
            )
        }
    }
}

/// `dependency 'dependsOn: X' not found…` — a `dependsOn` entry names no
/// Step. `service_names` are the Services the author could have meant,
/// for the `did you mean 'service: X'?` hint when one of that name exists.
/// The name is echoed as `echo` says ([`duplicate_dependency`]).
pub(super) fn unknown_step_dependency<'a>(
    name: &str,
    service_names: impl IntoIterator<Item = &'a str>,
    echo: EchoedName,
) -> String {
    let hint = dependency_kind_hint(
        DependencyTarget::Step(name, StepKey::DependsOn),
        service_names,
    );
    let name = echo.shown(name);
    if hint == "." {
        format!("dependency '{name}' not found.")
    } else {
        format!("dependency '{name}' names no Step{hint}")
    }
}

/// §9.1 rule 4: the message for a Service in whose scope no
/// Step falls. When only other Services list it, they are named, since
/// they are unused too (a Service listed only by unused Services is
/// unused); otherwise nothing lists it at all.
fn unused_service_message(computed: &ComputedServiceScope) -> String {
    let name = shortened_name(&computed.name);
    // Listed by Job Environments that no Step's Sessions enter (rule 3: an
    // `ON_REQUEST` Environment no Step requests, or one every Step's
    // `enableIf` excludes).
    if !computed.listing_environments.is_empty() {
        let envs: Vec<String> = computed
            .listing_environments
            .iter()
            .map(|e| format!("'{}'", shortened_name(e)))
            .collect();
        let (noun, verb) = if envs.len() == 1 {
            ("Job Environment", "lists")
        } else {
            ("Job Environments", "list")
        };
        let mut why = format!(
            "{noun} {} {verb} it, but no Step's Sessions enter {}",
            join_quoted(&envs),
            if envs.len() == 1 { "it" } else { "them" }
        );
        if !computed.dependent_services.is_empty() {
            let svcs: Vec<String> = computed
                .dependent_services
                .iter()
                .map(|s| format!("'{}'", shortened_name(s)))
                .collect();
            why.push_str(&format!(
                ", and no Step is in the scope of Service{} {}",
                if svcs.len() == 1 { "" } else { "s" },
                join_quoted(&svcs)
            ));
        }
        return format!("Service '{name}' is unused: no Step is in its scope ({why}).");
    }
    let dependents: Vec<String> = computed
        .dependent_services
        .iter()
        .map(|s| shortened_name(s))
        .collect();
    match dependents.as_slice() {
        [] => format!("Service '{name}' is unused: no Step, Service, or Job Environment lists it."),
        [only] => format!(
            "Service '{name}' is unused: no Step is in its scope (Service '{only}' lists it, but \
             no Step is in {only}'s scope either)."
        ),
        many => {
            let quoted: Vec<String> = many.iter().map(|s| format!("'{s}'")).collect();
            let (init, last) = quoted.split_at(quoted.len() - 1);
            format!(
                "Service '{name}' is unused: no Step is in its scope (Services {} and {} list it, \
                 but no Step is in their scope either).",
                init.join(", "),
                last[0]
            )
        }
    }
}

/// `'a'`, `'a' and 'b'`, or `'a', 'b', and 'c'`, for already-quoted names.
fn join_quoted(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [a, b] => format!("{a} and {b}"),
        [init @ .., last] => format!("{}, and {last}", init.join(", ")),
    }
}

/// Validate RFC 0009 constraints for an environment template: the
/// `services` list (§1.2, gated and validated exactly like
/// a Job Template's, except that a Service's `dependencies` may use only the
/// `service` key and name a Service of this list, since the document has
/// no Steps, and `externalServices` has no place here), and the
/// Environment's `dependencies` (which name Services of this document's
/// `services`).
pub fn validate_services_environment_template(
    et: &EnvironmentTemplate,
    limits: &EffectiveLimits,
    rules: &EffectiveRules,
    ctx: &ValidationContext,
    known: &super::format_strings::KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    if !ctx.profile.has_extension(ModelExtension::Service) {
        // The gated fields were reported by
        // `gate_services_environment_template`, ahead of every other pass.
        return;
    }

    let env_params = ctx.profile.has_extension(ModelExtension::EnvParams);
    if let Some(services) = &et.services {
        let list_path = path_field(&[], "services");
        validate_service_list(services, &list_path, limits, rules, ctx, errors);
        check_environment_entry_limit(services, &list_path, ctx, errors);
        validate_environment_template_dependencies(
            services,
            et.environment.as_ref(),
            &list_path,
            env_params,
            known,
            errors,
        );
    }

    if let Some(env) = &et.environment {
        let env_path = path_field(&[], "environment");
        let known = EnvironmentDependencyTargets {
            services: &et.services().iter().map(|s| s.name.as_str()).collect(),
            required: &HashSet::new(),
            where_: "no Service of that name in this document's services",
        };
        validate_environment_dependencies(
            env,
            &env_path,
            EnvironmentKind::Job,
            &known,
            env_params,
            errors,
        );
    }
    // §1.2 item 6 constraint 4: the graph of the Services' own
    // dependencies, with an edge from each Service whose Sessions enter the
    // document's Environment to each Service it lists.
    if let Some(cycle) = environment_template_service_cycle_with(et, known) {
        errors.add(&path_field(&[], "services"), cycle.to_string());
    }
}

/// §1.2 item 6 constraints 4–5 / §3.2 constraint 1 / §9 item 4 for an
/// Environment Template's `services`: each `dependencies` list is non-empty,
/// every entry uses the `service` key and names a Service of this list other
/// than the one listing it, or is an `environment:` entry, and no Service is
/// listed twice. Pass 11 checks the `environment:` entries as a Step's
/// (a repeated one included); here, an enabled one that does not name
/// `own_environment` gives `required: false`, where `known` says it is
/// enabled (§7.6 rule 5; job creation checks the others). The graph is
/// checked by the caller, with the edges the document's Environment adds.
/// (Scope is not checked: an external Service's scope is computed over the
/// combined Job, and one nothing lists is never started.)
fn validate_environment_template_dependencies(
    services: &[Service],
    own_environment: Option<&crate::template::Environment>,
    list_path: &[PathElement],
    env_params: bool,
    known: &super::format_strings::KnownEnableIfs,
    errors: &mut ValidationErrors,
) {
    let service_names: HashSet<&str> = services.iter().map(|s| s.name.as_str()).collect();
    for (k, svc) in services.iter().enumerate() {
        let Some(deps) = &svc.dependencies else {
            continue;
        };
        let deps_path = path_field(&path_index(list_path, k), "dependencies");
        if deps.is_empty() {
            errors.add(&deps_path, "must not be empty.");
        }
        let mut seen: HashSet<DependencyTarget<'_>> = HashSet::new();
        for (j, dep) in deps.iter().enumerate() {
            let dep_path = path_index(&deps_path, j);
            check_non_step_list_entry(
                dep,
                &dep_path,
                ListOwner::EnvironmentTemplateService,
                env_params,
                errors,
            );
            match dep.target() {
                None => errors.add(&dep_path, malformed_service_owned_dependency(dep)),
                Some(target @ DependencyTarget::Step(name, key)) => errors.add(
                    &dep_path,
                    format!(
                        "dependency '{}' names a Step, but an Environment Template has no \
                         Steps; a Service here may depend only on a Service of the same \
                         document, as 'service: <name>'{}",
                        shown_dependency(key.as_str(), name),
                        dependency_kind_hint(target, service_names.iter().copied())
                    ),
                ),
                Some(DependencyTarget::Environment(name)) => {
                    if known.service_entry(k, j) == Some(true) {
                        let own = own_environment.map(|e| e.name.as_str());
                        if let Some(msg) = other_document_request_message(dep, name, own) {
                            errors.add(&dep_path, msg);
                        }
                    }
                }
                Some(DependencyTarget::Service(name)) => {
                    if name == svc.name {
                        errors.add(&dep_path, "cannot depend on itself.");
                    } else if !service_names.contains(name) {
                        errors.add(
                            &dep_path,
                            unknown_service_dependency(
                                name,
                                "no Service of that name in this document's services",
                                std::iter::empty(),
                            ),
                        );
                    }
                }
            }
            // Pass 11 reports a repeated `environment:` entry (§3.2
            // constraint 3).
            if dep
                .target()
                .filter(|t| !matches!(t, DependencyTarget::Environment(_)))
                .is_some_and(|t| !seen.insert(dedup_key(t)))
            {
                errors.add(&dep_path, duplicate_dependency(dep, EchoedName::Shortened));
            }
        }
    }
}

/// The caller limit on `environment:` entries
/// ([`CallerLimits::max_step_environment_entries`](crate::types::CallerLimits::max_step_environment_entries)),
/// applied to each Service of `services` at `list_path` as to a Step: a
/// Service's entries work exactly as a Step's (Template Schemas §3.2, the
/// paragraph before constraint 10). Every entry with a non-null `environment` counts as written,
/// and the error is at the Service's `dependencies`, with the Step's
/// message.
fn check_environment_entry_limit(
    services: &[Service],
    list_path: &[PathElement],
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    let Some(max) = ctx.caller_limits.max_step_environment_entries else {
        return;
    };
    for (k, svc) in services.iter().enumerate() {
        let count = svc
            .dependencies
            .iter()
            .flatten()
            .filter(|d| d.environment.is_some())
            .count();
        if count > max {
            errors.add(
                &path_field(&path_index(list_path, k), "dependencies"),
                format!("exceeds caller limit of {max} 'environment' entries ({count} entries)."),
            );
        }
    }
}

/// §1.2 item 6 constraint 5, the rule it adds to a Step's: an enabled
/// `environment:` entry of an Environment Template's Service, naming
/// `name`, that does not name the document's own `environment` (`own`, the
/// name of the document's `environment`, if it has one) must give
/// `required: false`, since it can name only an Environment of an
/// Environment Template attached before this one, which the Service cannot
/// rely on being attached. The message for an entry that breaks it, or
/// `None`. Template validation applies it to an entry known to be enabled
/// (§7.6 rule 5), and job creation, with the same message at the same
/// path, the entry, to one whose `enableIf` is known only then.
pub(crate) fn other_document_request_message(
    dep: &StepDependency,
    name: &str,
    own: Option<&str>,
) -> Option<String> {
    (own != Some(name) && dep.is_required()).then(|| {
        let name = shortened_name(name);
        format!(
            "must give 'required: false': dependency 'environment: {name}' of a Service in an \
             Environment Template does not name this document's environment, so it can name only \
             an Environment of an Environment Template attached before this one, which the \
             Service cannot rely on being attached (Template Schemas §1.2 item 6 constraint 5)."
        )
    })
}

/// The prerequisites of `SERVICE`: a document that lists it must also list
/// `EXPR` and `ENV_PARAMS` (Template Schemas §9; §1.2 item 3
/// gives an Environment Template the same prerequisites). Reports at
/// `extensions`, naming the missing ones, and returns `false` when the
/// document breaks the rule; the caller then runs no other pass, as for
/// `ENV_PARAMS` without `EXPR`, so every `SERVICE` rule may take both as
/// listed.
pub(super) fn check_prerequisites(ctx: &ValidationContext, errors: &mut ValidationErrors) -> bool {
    if !ctx.profile.has_extension(ModelExtension::Service) {
        return true;
    }
    let missing: Vec<&str> = [ModelExtension::Expr, ModelExtension::EnvParams]
        .into_iter()
        .filter(|e| !ctx.profile.has_extension(*e))
        .map(|e| e.as_str())
        .collect();
    if missing.is_empty() {
        return true;
    }
    errors.add(
        &path_field(&[], "extensions"),
        format!(
            "SERVICE requires EXPR and ENV_PARAMS; {} must also be listed in the template's \
             `extensions` (RFC 0009).",
            missing.join(" and ")
        ),
    );
    false
}

/// Validate one `services` list: its size, the uniqueness of its names
/// (ten repeats reported, the rest counted: [`CappedReports`]), and each
/// `<Service>`.
fn validate_service_list(
    services: &[Service],
    list_path: &[PathElement],
    limits: &EffectiveLimits,
    rules: &EffectiveRules,
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    if services.is_empty() {
        errors.add(list_path, "must not be empty.");
    }
    if services.len() > MAX_SERVICES {
        errors.add(
            list_path,
            format!("must not contain more than {MAX_SERVICES} elements."),
        );
    }
    let mut duplicates = CappedReports::default();
    for ((i, service), repeat) in services
        .iter()
        .enumerate()
        .zip(repeated_service_names(services))
    {
        let service_path = path_index(list_path, i);
        if repeat {
            duplicates.add(errors, &service_path, || {
                duplicate_service_name(&service.name)
            });
        }
        validate_service(service, &service_path, limits, rules, ctx, errors);
    }
    duplicates.finish(errors, list_path, "duplicate Service names");
}

/// Template Schemas §1.1 item 8 constraint 3 and §1.2 item 6 constraint 3:
/// for each Service of one `services` list, whether an earlier one has its
/// name. The one implementation of the rule, read by template validation
/// ([`validate_service_list`]) and, for a template edited after it was
/// decoded, by job creation (`report_duplicate_service_names` in
/// `job/create_job/services.rs`).
pub(crate) fn repeated_service_names(services: &[Service]) -> Vec<bool> {
    let mut names: HashSet<&str> = HashSet::new();
    services
        .iter()
        .map(|svc| !names.insert(svc.name.as_str()))
        .collect()
}

/// The message for a Service whose name an earlier Service of the same
/// `services` list has (Template Schemas §1.1 item 8 constraint 3, §1.2 item 6
/// constraint 3), at template validation and, for a template edited after
/// it was decoded, at job creation (`report_duplicate_service_names` in
/// `job/create_job/services.rs`).
pub(crate) fn duplicate_service_name(name: &str) -> String {
    format!("duplicate service name: '{}'", shortened_name(name))
}

/// Template Schemas §9 item 6 and §9.8: the message for a Service's or a
/// requirement's `ports` list that is empty, at the list, at template
/// validation and, for a template edited after it was decoded, at job
/// creation (`report_invalid_service_names` in
/// `job/create_job/services.rs`).
pub(crate) const EMPTY_PORTS_MESSAGE: &str = "must not be empty.";

/// For each name of one list (the ports of a Service's or a requirement's
/// `ports`, §9 item 6 and §9.8, or the entries of `externalServices`,
/// §1.1 item 9), whether an earlier entry of the list has it. The one
/// implementation of these rules, read by template validation
/// ([`validate_service`], [`validate_requirement_list`]) and, for a
/// template edited after it was decoded, by job creation
/// (`report_invalid_service_names` and `report_duplicate_service_names` in
/// `job/create_job/services.rs`).
pub(crate) fn repeated_names<'n>(names: impl IntoIterator<Item = &'n str>) -> Vec<bool> {
    let mut seen: HashSet<&str> = HashSet::new();
    names.into_iter().map(|name| !seen.insert(name)).collect()
}

/// The message for an `externalServices` entry whose name an earlier entry
/// has ([`repeated_names`]), at template validation and, for a template
/// edited after it was decoded, at job creation.
pub(crate) fn duplicate_requirement_name(name: &str) -> String {
    format!(
        "duplicate service requirement name: '{}'",
        shortened_name(name)
    )
}

/// §9 item 6, §9.8 and §9.4 item 2: a Service's, a requirement's or a
/// TCP_CONNECT health check's `ports` list of `len` entries, at
/// `ports_path`, has at most [`MAX_PORTS`]. The one home of the rule, read
/// by template validation and, for a template edited after it was decoded,
/// by job creation (`report_invalid_service_names` in
/// `job/create_job/services.rs`).
pub(crate) fn check_ports_length(
    len: usize,
    ports_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if len > MAX_PORTS {
        errors.add(
            ports_path,
            format!("must not contain more than {MAX_PORTS} elements."),
        );
    }
}

/// §9.7 item 3: `service`, at `service_path`, defines `onHealthCheck`
/// exactly when its health check is `COMMAND`. The one home of the rule,
/// read by template validation and, for a template edited after it was
/// decoded, by job creation (`report_invalid_service_names` in
/// `job/create_job/services.rs`).
pub(crate) fn check_on_health_check(
    service: &Service,
    service_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    let health = service.health_check();
    let actions_path = path_field(&path_field(service_path, "script"), "actions");
    let is_command = matches!(health, ServiceHealthCheck::Command { .. });
    match (&service.script.actions.on_health_check, is_command) {
        (None, true) => errors.add(
            &actions_path,
            "onHealthCheck must be defined when healthCheck.type is COMMAND.",
        ),
        (Some(_), false) => errors.add(
            &path_field(&actions_path, "onHealthCheck"),
            format!(
                "onHealthCheck must not be defined when healthCheck.type is {}.",
                health.type_name()
            ),
        ),
        _ => {}
    }
}

/// The message for a port whose name an earlier port of the same list has
/// ([`repeated_names`]; a TCP_CONNECT health check's `ports` too,
/// §9.4 item 2), with the name shortened ([`shortened_name`]).
pub(crate) fn duplicate_port_name(name: &str) -> String {
    format!("duplicate port name '{}'.", shortened_name(name))
}

/// Validate an `externalServices` list (§1.1 item 9, §9.8): its size, the
/// uniqueness of its names (ten repeats reported, the rest counted:
/// [`CappedReports`]), that no name is also an inline Service's
/// (`service_names`), and each `<ServiceRequirement>`'s ports.
fn validate_requirement_list(
    requirements: &[ServiceRequirement],
    list_path: &[PathElement],
    service_names: &HashSet<&str>,
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    if requirements.is_empty() {
        errors.add(list_path, "must not be empty.");
    }
    if requirements.len() > MAX_SERVICES {
        errors.add(
            list_path,
            format!("must not contain more than {MAX_SERVICES} elements."),
        );
    }
    let repeats = repeated_names(requirements.iter().map(|r| r.name.as_str()));
    let mut duplicates = CappedReports::default();
    for ((i, req), repeat) in requirements.iter().enumerate().zip(repeats) {
        let req_path = path_index(list_path, i);
        if repeat {
            duplicates.add(errors, &req_path, || duplicate_requirement_name(&req.name));
        }
        let name_path = path_field(&req_path, "name");
        validate_service_identifier(&req.name, &name_path, limits, errors);
        if service_names.contains(req.name.as_str()) {
            errors.add(
                &name_path,
                format!(
                    "'{}' is also declared in services; a Service is either declared or \
                     required, not both.",
                    shortened_name(&req.name)
                ),
            );
        }
        let ports_path = path_field(&req_path, "ports");
        if req.ports.is_empty() {
            errors.add(&ports_path, EMPTY_PORTS_MESSAGE);
        }
        check_ports_length(req.ports.len(), &ports_path, errors);
        let mut duplicate_names = CappedReports::default();
        let repeats = repeated_names(req.ports.iter().map(|p| p.name.as_str()));
        for ((j, port), repeat) in req.ports.iter().enumerate().zip(repeats) {
            let port_path = path_index(&ports_path, j);
            if repeat {
                duplicate_names.add(errors, &port_path, || duplicate_port_name(&port.name));
            }
            validate_service_identifier(
                &port.name,
                &path_field(&port_path, "name"),
                limits,
                errors,
            );
        }
        duplicate_names.finish(errors, &ports_path, "duplicate port names");
    }
    duplicates.finish(errors, list_path, "duplicate requirement names");
}

/// Validate one `<Service>` (§9) at `path`.
fn validate_service(
    service: &Service,
    path: &[PathElement],
    limits: &EffectiveLimits,
    rules: &EffectiveRules,
    ctx: &ValidationContext,
    errors: &mut ValidationErrors,
) {
    // §9.2 <ServiceName>
    validate_service_identifier(&service.name, &path_field(path, "name"), limits, errors);

    if let Some(hr) = &service.host_requirements {
        validate_host_requirements_in_context(
            hr,
            &path_field(path, "hostRequirements"),
            rules,
            ctx,
            errors,
        );
    }

    // §9 item 6, §9.3 <ServicePort>
    let ports_path = path_field(path, "ports");
    if service.ports.is_empty() {
        errors.add(&ports_path, EMPTY_PORTS_MESSAGE);
    }
    check_ports_length(service.ports.len(), &ports_path, errors);
    // The list has no cap of its own here (an oversized one is reported
    // above), so each check makes one map lookup per port and reports at
    // most MAX_REPORTED_LIST_ERRORS of its kind (Q14).
    let mut duplicate_names = CappedReports::default();
    let repeats = repeated_names(service.ports.iter().map(|p| p.name.as_str()));
    // §9 item 6.4: the first port of each (protocol, literal number).
    let mut numbers: HashMap<(ServicePortProtocol, i64), &str> = HashMap::new();
    let mut duplicate_numbers = CappedReports::default();
    for ((i, port), repeat) in service.ports.iter().enumerate().zip(repeats) {
        let port_path = path_index(&ports_path, i);
        if repeat {
            duplicate_names.add(errors, &port_path, || duplicate_port_name(&port.name));
        }
        validate_service_identifier(&port.name, &path_field(&port_path, "name"), limits, errors);
        if let Some(number) = &port.port {
            let number_path = path_field(&port_path, "port");
            check_literal_int(
                number,
                &number_path,
                1..=65535,
                "must be between 1 and 65535.",
                errors,
            );
            // §9 item 6.4: the same literal number twice in
            // one protocol's space. Format-string numbers are compared at
            // job creation, once resolved.
            if let Some(n) = literal_int(number) {
                match numbers.entry((port.protocol, n)) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(port.name.as_str());
                    }
                    std::collections::hash_map::Entry::Occupied(e) => {
                        let earlier = *e.get();
                        duplicate_numbers.add(errors, &number_path, || {
                            format!(
                                "{} port {n} is also used by port '{}'; two ports with the same \
                                 protocol must not have the same port number.",
                                port.protocol,
                                shortened_name(earlier)
                            )
                        });
                    }
                }
            }
        }
    }
    duplicate_names.finish(errors, &ports_path, "duplicate port names");
    duplicate_numbers.finish(errors, &ports_path, "ports that reuse a port number");
    // §9.4 <ServiceHealthCheck>
    check_tcp_connect_has_tcp_port(service, path, errors);
    if let Some(declared) = &service.health_check {
        let ports: Vec<(&str, ServicePortProtocol)> = service
            .ports
            .iter()
            .map(|p| (p.name.as_str(), p.protocol))
            .collect();
        check_declared_health_check(declared, &ports, &path_field(path, "healthCheck"), errors);
    }

    // §9.5 <ServiceRestartPolicy>
    if let Some(policy) = &service.restart_policy {
        let policy_path = path_field(path, "restartPolicy");
        if let Some(attempts) = &policy.max_restarts {
            check_literal_int(
                attempts,
                &path_field(&policy_path, "maxRestarts"),
                0..=i64::MAX,
                "must be >= 0.",
                errors,
            );
            // §9.5 item 2: a literal maxRestarts > 0 needs
            // completedTasks. A format string is checked at job creation.
            if policy.completed_tasks.is_none() && literal_int(attempts).is_some_and(|n| n > 0) {
                errors.add(
                    &policy_path,
                    completed_tasks_required_message(literal_int(attempts).expect("literal")),
                );
            }
        }
    }

    if let Some(vars) = &service.variables {
        validate_variables(vars, &path_field(path, "variables"), limits, errors);
    }

    // §9.6 <ServiceScript>, §9.7 <ServiceActions>
    let script_path = path_field(path, "script");
    let actions_path = path_field(&script_path, "actions");
    for (name, action) in service.script.actions.iter_named() {
        validate_action(action, &path_field(&actions_path, name), rules, errors);
    }
    check_on_health_check(service, path, errors);
    if let Some(files) = &service.script.embedded_files {
        let files_path = path_field(&script_path, "embeddedFiles");
        if files.is_empty() {
            errors.add(&files_path, "must not be empty.");
        }
        validate_embedded_files(files, &files_path, errors);
        for (i, f) in files.iter().enumerate() {
            if f.name.chars().count() > limits.max_identifier_len {
                errors.add(
                    &path_field(&path_index(&files_path, i), "name"),
                    format!("exceeds {} characters.", limits.max_identifier_len),
                );
            }
            if let Some(filename) = &f.filename {
                if filename.chars().count() > limits.max_filename_len {
                    errors.add(
                        &path_field(&path_index(&files_path, i), "filename"),
                        format!("exceeds {} characters.", limits.max_filename_len),
                    );
                }
            }
        }
    }
}

/// The checks of a `<ServiceHealthCheck>` given as `declared` at
/// `hc_path` that depend only on it and its owner's `ports` (each name and
/// protocol): every literal numeric field is a `<posinteger>` (§9.4
/// items 3–6); a `TCP_CONNECT` check's `ports`, when given, has 1–10
/// entries, names no port twice, and names only declared TCP ports (§9.4
/// item 2); and a `STDOUT` check gives `failureThreshold` only together
/// with `healthIntervalSeconds` (§9.4 item 6). A Service's (§9 item 7)
/// and, with `ENV_DAEMON`, an Environment's daemon's health check
/// (Template Schemas §4 item 13 constraint 2, §4.6 constraint 4) are both
/// checked here; `MAX_PORTS` is the limit on both owners' `ports`.
pub(super) fn check_declared_health_check(
    declared: &ServiceHealthCheck,
    ports: &[(&str, ServicePortProtocol)],
    hc_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // §9.4 items 3–6: every numeric field is a <posinteger>.
    for (name, value) in declared.numeric_fields() {
        if let Some(value) = value {
            check_literal_int(
                value,
                &path_field(hc_path, name),
                1..=i64::MAX,
                "must be > 0.",
                errors,
            );
        }
    }
    match declared {
        ServiceHealthCheck::TcpConnect {
            ports: Some(probed),
            ..
        } => check_tcp_connect_ports(probed, ports, &path_field(hc_path, "ports"), errors),
        // §9.4 item 6: a STDOUT check gives failureThreshold only together
        // with healthIntervalSeconds — without a heartbeat there is no probe
        // for it to count.
        ServiceHealthCheck::Stdout {
            health_interval_seconds: None,
            failure_threshold: Some(_),
            ..
        } => {
            errors.add(
                &path_field(hc_path, "failureThreshold"),
                STDOUT_FAILURE_THRESHOLD_WITHOUT_INTERVAL,
            );
        }
        _ => {}
    }
}

/// §9 item 7: a `TCP_CONNECT` health check, given or defaulted, of the
/// Service at `path` needs a TCP port to probe. Not reported when `ports`
/// is empty, which is an error of its own. The one implementation of the
/// rule, read by template validation ([`validate_service`]) and, for a
/// template edited after it was decoded, by job creation
/// (`report_invalid_service_names` in `job/create_job/services.rs`).
pub(crate) fn check_tcp_connect_has_tcp_port(
    service: &Service,
    path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if !service.ports.is_empty()
        && service.tcp_port_names().next().is_none()
        && matches!(
            service.health_check(),
            ServiceHealthCheck::TcpConnect { .. }
        )
    {
        let which = if service.health_check.is_some() {
            "a TCP_CONNECT health check"
        } else {
            "the default TCP_CONNECT health check"
        };
        errors.add(
            &path_field(path, "healthCheck"),
            format!(
                "{which} has no TCP port to probe: none of the Service's ports has protocol \
                 TCP, so a healthCheck of type STDOUT or COMMAND is required."
            ),
        );
    }
}

/// §9.4 item 2: a `TCP_CONNECT` check's `ports`, `probed` at `probed_path`,
/// has 1–10 entries, names no port twice, and names only TCP ports of its
/// Service's `ports` (each name and protocol). The one implementation of
/// the rule, read by template validation ([`check_declared_health_check`])
/// and, for a template edited after it was decoded, by job creation
/// (`report_invalid_service_names` in `job/create_job/services.rs`).
pub(crate) fn check_tcp_connect_ports(
    probed: &[String],
    ports: &[(&str, ServicePortProtocol)],
    probed_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    // One lookup per entry: an oversized list of either kind is an error
    // of its own, so neither is capped here. The first port of a name
    // decides, as a search would (a repeated name is an error of its own).
    let mut protocols: HashMap<&str, ServicePortProtocol> = HashMap::new();
    for (name, protocol) in ports {
        protocols.entry(name).or_insert(*protocol);
    }
    if probed.is_empty() {
        errors.add(probed_path, "if provided, must not be empty.");
    }
    check_ports_length(probed.len(), probed_path, errors);
    // §9.4 item 2: every port a TCP_CONNECT check names is declared
    // and has protocol TCP, and none is named twice. The errors are
    // bounded (Q14): the list of declared names is built once,
    // capped, each name echoed is shortened, and after
    // MAX_REPORTED_LIST_ERRORS errors of a kind the rest are
    // counted in one.
    let declared_list = if ports.is_empty() {
        "no ports are declared".to_string()
    } else {
        let shortened: Vec<String> = ports
            .iter()
            .take(super::helpers::MAX_LISTED_NAMES)
            .map(|(n, _)| shortened_name(n))
            .collect();
        format!(
            "declared ports: {}",
            super::helpers::capped_name_list(shortened.iter().map(String::as_str), ports.len())
        )
    };
    let mut named: HashSet<&str> = HashSet::new();
    let mut duplicates = CappedReports::default();
    let mut not_tcp = CappedReports::default();
    for (i, name) in probed.iter().enumerate() {
        let entry_path = path_index(probed_path, i);
        if !named.insert(name.as_str()) {
            // The first entry of the name was checked.
            duplicates.add(errors, &entry_path, || duplicate_port_name(name));
            continue;
        }
        match protocols.get(name.as_str()) {
            Some(ServicePortProtocol::Tcp) => {}
            None => not_tcp.add(errors, &entry_path, || {
                format!(
                    "references undeclared port '{}'; {declared_list}.",
                    shortened_name(name)
                )
            }),
            Some(protocol) => not_tcp.add(errors, &entry_path, || {
                format!(
                    "port '{}' has protocol {protocol} and cannot be probed by a \
                     TCP_CONNECT health check; only TCP ports may be named.",
                    shortened_name(name)
                )
            }),
        }
    }
    duplicates.finish(errors, probed_path, "duplicate port names");
    not_tcp.finish(
        errors,
        probed_path,
        "entries that do not name a declared TCP port",
    );
}

/// The most entries of one list reported with errors of one kind; the rest
/// are counted in one error at the list ([`CappedReports`]).
pub(crate) const MAX_REPORTED_LIST_ERRORS: usize = 10;

/// The errors of one kind for the entries of one list, such as the
/// repeated names of a `ports` list: those of the first
/// [`MAX_REPORTED_LIST_ERRORS`] entries are reported at the entries (one
/// error each with [`add`](Self::add); with
/// [`add_entry`](Self::add_entry), every error of the entry, which for a
/// name is at most three), and [`finish`](Self::finish) counts the other
/// entries in one error at the list, so an oversized list cannot make the
/// output grow with it (Q14).
#[derive(Default)]
pub(crate) struct CappedReports {
    reported: usize,
    unreported: usize,
}

impl CappedReports {
    /// Report `message()` at `path`, or count it once the cap is reached;
    /// `message` is built only when it is reported.
    pub(crate) fn add(
        &mut self,
        errors: &mut ValidationErrors,
        path: &[PathElement],
        message: impl FnOnce() -> String,
    ) {
        if self.reported == MAX_REPORTED_LIST_ERRORS {
            self.unreported += 1;
        } else {
            errors.add(path, message());
            self.reported += 1;
        }
    }

    /// Report `found`, the errors of one entry, or count the entry once
    /// the cap is reached; an empty `found` is neither.
    pub(crate) fn add_entry(&mut self, errors: &mut ValidationErrors, found: ValidationErrors) {
        if found.is_empty() {
            return;
        }
        if self.reported == MAX_REPORTED_LIST_ERRORS {
            self.unreported += 1;
        } else {
            errors.errors.extend(found.errors);
            self.reported += 1;
        }
    }

    /// `and N more <what>.` at `list_path`, when any were counted.
    pub(crate) fn finish(
        self,
        errors: &mut ValidationErrors,
        list_path: &[PathElement],
        what: &str,
    ) {
        if self.unreported > 0 {
            errors.add(list_path, format!("and {} more {what}.", self.unreported));
        }
    }
}

/// The longest name, in characters, that a `SERVICE` message echoes.
const MAX_ECHOED_NAME_CHARS: usize = 64;

/// `name`, a Service's, a port's, a requirement's, a Step's or an
/// Environment's, as a `SERVICE` message of template validation or job
/// creation echoes it (`specs/model/validation.md` "Echoed names"): at most
/// [`MAX_ECHOED_NAME_CHARS`] characters, then `...`. A template edited
/// after it was decoded, or one being decoded, may give a name of any
/// length, and a message may repeat it once for each entry that reaches
/// it, so the whole name is never repeated (Q14).
pub(crate) fn shortened_name(name: &str) -> String {
    match name.char_indices().nth(MAX_ECHOED_NAME_CHARS) {
        Some((end, _)) => format!("{}...", &name[..end]),
        None => name.to_string(),
    }
}

/// §9.4 item 6: the message for a STDOUT health check that gives
/// `failureThreshold` without `healthIntervalSeconds`, at template
/// validation when the interval is absent as written and at job creation
/// when it resolves to `null` (§9.5.1: not provided).
pub(crate) const STDOUT_FAILURE_THRESHOLD_WITHOUT_INTERVAL: &str =
    "a STDOUT health check gives failureThreshold only together with healthIntervalSeconds; \
     without a heartbeat interval there is no probe for it to count.";

/// Template Schemas §9.4 item 6 with §9.5.1, over resolved values: a
/// `STDOUT` `health_check`, at `hc_path`, whose `failureThreshold` resolves
/// to a number (`threshold_resolves_to_number`) beside a
/// `healthIntervalSeconds` that is not provided (`interval_not_provided`:
/// absent, or resolves to `null`) is reported at `failureThreshold`. Both
/// not provided is accepted, and a field the caller could not resolve, or
/// that failed with its own error, is passed as `false`. Job creation and
/// `check_environment_templates` make it for a Service
/// (`create_job::instantiate::check_service_number_rules`) and, with
/// `ENV_DAEMON`, for an Environment's daemon
/// (`format_strings::carried_forward::check_daemon_stdout_threshold`).
/// Template validation makes it on the fields as written, in
/// [`check_declared_health_check`].
pub(crate) fn check_resolved_stdout_failure_threshold(
    health_check: &ServiceHealthCheck,
    interval_not_provided: bool,
    threshold_resolves_to_number: bool,
    hc_path: &[PathElement],
    errors: &mut ValidationErrors,
) {
    if matches!(health_check, ServiceHealthCheck::Stdout { .. })
        && interval_not_provided
        && threshold_resolves_to_number
    {
        errors.add(
            &path_field(hc_path, "failureThreshold"),
            STDOUT_FAILURE_THRESHOLD_WITHOUT_INTERVAL,
        );
    }
}

/// §9.5 item 2: the message for a `restartPolicy` whose
/// `maxRestarts` (`n`, greater than 0) is given without `completedTasks`.
pub fn completed_tasks_required_message(n: i64) -> String {
    format!(
        "completedTasks must be provided when maxRestarts is greater than 0 (maxRestarts is \
         {n}): a template that allows relaunch must say what a relaunch means for completed \
         Tasks, KEEP or RERUN (Template Schemas §9.5 item 2)."
    )
}

/// Whether `name` is an `<Identifier>` (§7.1): an ASCII letter or `_`, then
/// ASCII letters, digits and `_`. The length limit and the reserved name
/// `File` are checked apart ([`validate_service_identifier`]).
pub(crate) fn is_service_identifier(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// §9.2 / §9.3 item 1 / §9.8: a Service, requirement, or port name is an `<Identifier>` (§7.1)
/// within the effective identifier length limit, and is not `File`. The one implementation of
/// the rule, read by template validation and, for a template edited after it was decoded, by
/// job creation (`report_invalid_service_names` in `job/create_job/services.rs`).
pub(crate) fn validate_service_identifier(
    name: &str,
    path: &[PathElement],
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    if !is_service_identifier(name) {
        errors.add(
            path,
            format!("'{}' is not a valid identifier.", shortened_name(name)),
        );
    }
    if name.chars().count() > limits.max_identifier_len {
        errors.add(
            path,
            format!("exceeds {} characters.", limits.max_identifier_len),
        );
    }
    if name == RESERVED_FILE_NAME {
        errors.add(
            path,
            format!(
                "must not be '{RESERVED_FILE_NAME}'; it is reserved for Service.File.* references."
            ),
        );
    }
}

/// The integer a numeric `@fmtstring` field holds when it carries no
/// expression, or `None` for a format string or non-integer text.
fn literal_int(value: &openjd_expr::FormatString) -> Option<i64> {
    let raw = value.raw().trim();
    if value.has_complex_expressions() || raw.contains("{{") {
        return None;
    }
    raw.parse::<i64>().ok()
}

/// Check a numeric `@fmtstring` field whose value carries no expression,
/// in the manner of `<Action>.timeout`: it must be an integer within
/// `range` ([`int_in_range`]). A value containing an expression is
/// resolved and range-checked at job creation instead, with the same
/// function.
pub(super) fn check_literal_int(
    value: &openjd_expr::FormatString,
    path: &[PathElement],
    range: std::ops::RangeInclusive<i64>,
    range_msg: &str,
    errors: &mut ValidationErrors,
) {
    let raw = value.raw().trim();
    if value.has_complex_expressions() || raw.contains("{{") {
        return;
    }
    if let Err(message) = int_in_range(raw, range, range_msg) {
        errors.add(path, message);
    }
}

/// The message for a Service number above `i64::MAX` in a field whose
/// range has no smaller maximum. The spec sets none; it is this
/// implementation's limit.
pub(crate) const ABOVE_I64_MAX_MESSAGE: &str = "must be at most 9223372036854775807.";

/// `text`, with surrounding white space ignored (§7.5), as one of a
/// Service's numeric fields reads it: the integer when it lies in `range`,
/// else the error message. An integer outside `range` gives `range_msg`;
/// so does one too large or too small for `i64`, except that one above
/// `i64::MAX` gives [`ABOVE_I64_MAX_MESSAGE`] when `range` reaches
/// `i64::MAX` (every Service range starts at 0 or above). Text that is not
/// an integer gives "must be an integer.". Template validation checks a
/// literal value with it and job creation a resolved one.
pub(crate) fn int_in_range<'m>(
    text: &str,
    range: std::ops::RangeInclusive<i64>,
    range_msg: &'m str,
) -> Result<i64, &'m str> {
    use std::num::IntErrorKind;
    match text.trim().parse::<i64>() {
        Ok(v) if range.contains(&v) => Ok(v),
        Ok(_) => Err(range_msg),
        Err(e) => match e.kind() {
            IntErrorKind::PosOverflow if *range.end() == i64::MAX => Err(ABOVE_I64_MAX_MESSAGE),
            IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => Err(range_msg),
            _ => Err("must be an integer."),
        },
    }
}

#[cfg(test)]
mod tests {
    //! Integration tests in `tests/integration/test_service.rs` exercise
    //! the full decode + validate pipeline against real templates and
    //! assert every error path and message. No direct unit tests here:
    //! every helper is pure-data and already covered through the
    //! integration surface.
}
