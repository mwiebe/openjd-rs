// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `openjd summary` command — print summary information about a Job Template.

use clap::Args;
use openjd_model::job;
use openjd_model::template::parse;
use std::path::PathBuf;

#[derive(Args)]
pub struct SummaryArgs {
    /// Path to the job template file
    pub path: PathBuf,

    /// Print information about this Step only
    #[arg(long)]
    pub step: Option<String>,

    /// Job parameters (Key=Value, file://path, or inline JSON)
    #[arg(short = 'p', long = "job-param", alias = "parameter")]
    pub parameters: Vec<String>,

    /// Extensions to support (comma-separated). Empty string disables all.
    #[arg(long = "extensions")]
    pub extensions: Option<String>,

    /// Environment Template files, attached in the order given, as for
    /// `openjd run` (repeatable)
    #[arg(long = "environment", alias = "env")]
    pub environments: Vec<PathBuf>,

    /// How to format the command's output
    #[arg(long = "output", value_parser = ["human-readable", "json", "yaml"], default_value = "human-readable")]
    pub output: String,
}

pub fn execute(args: SummaryArgs) -> Result<(), Box<dyn std::error::Error>> {
    let path = &args.path;
    let content = crate::common::read_input_file(path)?;
    let template_value = parse::document_string_to_object(
        &content,
        crate::common::document_type(path),
        &crate::common::caller_limits(),
    )?;

    let exts = crate::common::parse_extensions(&args.extensions)?;
    let supported_exts: Vec<&str> = exts.iter().map(|s| s.as_str()).collect();

    let job_template = parse::decode_job_template(
        template_value,
        Some(&supported_exts),
        &crate::common::caller_limits(),
    )?;

    // Preserve template parameter definition order
    let param_order: Vec<String> = job_template
        .parameter_definitions_list()
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    let param_descriptions: std::collections::HashMap<&str, &str> = job_template
        .parameter_definitions_list()
        .iter()
        .filter_map(|p| p.description().map(|d| (p.name(), d)))
        .collect();

    let env_templates =
        crate::common::read_environment_templates(&args.environments, &supported_exts)?;

    // Parse parameters
    let input_values = crate::run::parse_cli_parameters(
        &args.parameters,
        &crate::run::float_parameter_names(&job_template, &env_templates),
    )?;
    let job_template_dir = crate::run::strip_extended_prefix(
        std::fs::canonicalize(path)?
            .parent()
            .unwrap_or_else(|| std::path::Path::new(".")),
    );
    let current_working_dir = crate::run::strip_extended_prefix(&std::env::current_dir()?);
    let param_values = openjd_model::preprocess_job_parameters(
        &job_template,
        &input_values,
        &env_templates,
        &openjd_model::PathParameterOptions {
            job_template_dir: job_template_dir.to_str().unwrap_or("."),
            current_working_dir: current_working_dir.to_str().unwrap_or("."),
            path_format: openjd_expr::path_mapping::PathFormat::host(),
            allow_template_dir_walk_up: false,
            allow_uri_path_values: true,
        },
    )?;

    // Derive the context from the template itself — `create_job`
    // requires the context's revision/extensions to cover the
    // template's — and carry the CLI's caller limits, as `openjd run`
    // does.
    let ctx = crate::common::submission_context(&job_template);

    // Attach the --environment templates as `openjd run` does, so each
    // Step shows the effective Environment parameter values it would run
    // with (`ENV_PARAMS`, Template Schemas §3.2.2). The environment
    // listings stay those of the Job Template.
    let labels = crate::common::environment_labels(&args.environments);
    let attached = crate::common::attach_environment_templates(&env_templates, &labels);
    // Without `--environment` the Job Template alone is summarized: an
    // `externalServices` entry (RFC 0009) is shown unsatisfied rather than
    // rejected, as no submission attaches its provider, so it is created
    // with `create_job`, which does not match the entries.
    let combined = if attached.is_empty() {
        openjd_model::create_job(&job_template, &param_values, &ctx)?
    } else {
        openjd_model::create_job_with_environment_templates(
            &job_template,
            &attached,
            &param_values,
            &ctx,
        )?
    };
    // With `ENV_PARAMS`, each Step's Environment statuses and discarded
    // host requirements (Template Schemas §3.3, §4 items 4, 6 and 7), from
    // the combined Job, whose Steps carry them.
    let details = lists_env_params(&combined, &env_templates);
    // Each Service's Environment statuses and discarded host requirements
    // (Template Schemas §4 item 8), likewise from the combined Job, whose
    // Services carry them: a Service selects Environments exactly as a
    // Step does, so they are shown as a Step's are. `SERVICE` requires
    // `ENV_PARAMS`, so a Job with Services always has them.
    let service_details = StepDetails { job: &combined };
    // With `--environment`, each `externalServices` entry is bound to the
    // attachment that satisfies it (Template Schemas §1.2.2; a requirement
    // no attachment satisfies is the same error `run` reports). Without, a
    // requirement is shown unsatisfied.
    let bindings: Vec<(String, String)> = combined
        .requirement_bindings
        .iter()
        .map(|b| (b.requirement.clone(), b.document.to_string()))
        .collect();
    let mut the_job = combined.clone();
    let documents = the_job.job_environment_documents.take();
    let own: Vec<_> = the_job
        .job_environments
        .take()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(i, _)| {
            documents
                .as_ref()
                .is_none_or(|docs| docs[*i].is_job_template())
        })
        .map(|(_, env)| env)
        .collect();
    the_job.job_environments = (!own.is_empty()).then_some(own);
    let details = details.then_some(StepDetails { job: &combined });

    if let Some(step_name) = &args.step {
        output_step_summary(&the_job, details, step_name, &args.output)
    } else {
        output_job_summary(
            &the_job,
            details,
            service_details,
            &param_order,
            &param_descriptions,
            &bindings,
            &args.output,
        )
    }
}

/// Whether the Job Template or an attached Environment Template lists
/// `ENV_PARAMS`, which decides whether the summary shows each Step's
/// Environment set and combined host requirements. An attached
/// Environment's `activation` and `hostRequirements` apply when its own
/// document lists the extension, so it is enough for one document to;
/// without it in any, the summary is unchanged.
fn lists_env_params(
    job: &job::Job,
    env_templates: &[openjd_model::template::EnvironmentTemplate],
) -> bool {
    job.extensions
        .iter()
        .flatten()
        .any(|e| *e == openjd_model::ModelExtension::EnvParams)
        || env_templates.iter().any(|t| {
            t.profile()
                .has_extension(openjd_model::ModelExtension::EnvParams)
        })
}

/// The combined Job, whose Steps carry the per-Step results the summary
/// shows with `ENV_PARAMS`, index for index with the Job's Steps, and
/// whose Services (`SERVICE`) carry the same per Service.
#[derive(Clone, Copy)]
struct StepDetails<'a> {
    job: &'a job::Job,
}

/// The statuses of a Step with none: empty.
static NO_STATUSES: job::StepEnvironmentStatuses = job::StepEnvironmentStatuses {
    environments: Vec::new(),
    optional_entries_not_found: Vec::new(),
};

impl<'a> StepDetails<'a> {
    /// The details of Step `index`, which is `step`.
    fn of(self, index: usize, step: &'a job::Step) -> EnvParamsDetails<'a> {
        let combined = &self.job.steps[index];
        EnvParamsDetails {
            statuses: combined
                .environment_statuses
                .as_ref()
                .unwrap_or(&NO_STATUSES),
            host_requirements: step.host_requirements.as_ref(),
            discarded: &combined.discarded_host_requirements,
            owner: "Step",
        }
    }

    /// The details of `service`, a Service of the combined Job, which
    /// carries its own results as a Step does.
    fn of_service(self, service: &'a job::Service) -> EnvParamsDetails<'a> {
        EnvParamsDetails {
            statuses: service
                .environment_statuses
                .as_ref()
                .unwrap_or(&NO_STATUSES),
            host_requirements: service.host_requirements.as_ref(),
            discarded: &service.discarded_host_requirements,
            owner: "Service",
        }
    }
}

fn task_param_type_name(tp: &job::TaskParameter) -> &'static str {
    match tp {
        job::TaskParameter::Int { .. } => "INT",
        job::TaskParameter::Float { .. } => "FLOAT",
        job::TaskParameter::String { .. } => "STRING",
        job::TaskParameter::Path { .. } => "PATH",
        job::TaskParameter::ChunkInt { .. } => "CHUNK[INT]",
    }
}

/// A step's task count, exact on every target (a `u64`, like
/// `StepParameterSpaceIterator::len`). Fails, naming the step, when the
/// count cannot be computed: a chunked step can have more than `u64::MAX`
/// tasks, which counting one task per value overflows.
fn step_total_tasks(step: &job::Step) -> Result<u64, String> {
    match &step.parameter_space {
        None => Ok(1),
        Some(ps) => openjd_model::StepParameterSpaceIterator::new_with_chunk_override(ps, Some(1))
            .map(|it| it.len())
            .map_err(|e| format!("Step '{}': {e}", step.name)),
    }
}

/// A `dependencies` list as written, each entry a Step (`dependsOn`) or,
/// with `SERVICE`, a Service (`service`).
fn dependency_infos(deps: Option<&[job::StepDependency]>) -> Vec<DepInfo> {
    deps.into_iter()
        .flatten()
        .filter_map(|d| match d.target()? {
            job::DependencyTarget::Step(name, _) => Some(DepInfo {
                name: name.to_string(),
                is_service: false,
            }),
            job::DependencyTarget::Service(name) => Some(DepInfo {
                name: name.to_string(),
                is_service: true,
            }),
            // A Job's dependencies hold no `environment:` entry (job
            // creation resolves those into the Step's Environments).
            job::DependencyTarget::Environment(_) => None,
        })
        .collect()
}

/// `main (TCP), ingest (UDP)` / `main (TCP, port 6379)` — a Service's or a
/// requirement's ports for display.
fn describe_ports<'a>(
    ports: impl Iterator<Item = (&'a str, job::ServicePortProtocol, Option<u16>)>,
) -> Vec<PortInfo> {
    ports
        .map(|(name, protocol, port)| PortInfo {
            name: name.to_string(),
            protocol: protocol.to_string(),
            port,
        })
        .collect()
}

/// The Job's Services (RFC 0009), each with its scope, ports, health check
/// type, restart policy, its Environment statuses, its combined host
/// requirements (Template Schemas §9 item 5), and the ones discarded
/// (§3.3), from `details`, in `job.services` order.
fn service_summaries<'a>(job: &'a job::Job, details: StepDetails<'a>) -> Vec<ServiceInfo<'a>> {
    job.services
        .iter()
        .flatten()
        .map(|svc| ServiceInfo {
            name: svc.name.clone(),
            description: svc.description.clone(),
            document: (!svc.document.is_job_template()).then(|| svc.document.to_string()),
            scope: svc.scope.to_string(),
            ports: describe_ports(
                svc.ports
                    .iter()
                    .map(|p| (p.name.as_str(), p.protocol, p.port)),
            ),
            health_check: svc.health_check.type_name().to_string(),
            max_restarts: svc.restart_policy.max_restarts,
            completed_tasks: svc
                .restart_policy
                .completed_tasks
                .map(|p| p.as_str().to_string()),
            deps: dependency_infos(svc.dependencies.as_deref()),
            env_params: svc.environment_parameters.as_deref().unwrap_or_default(),
            env_params_details: details.of_service(svc),
        })
        .collect()
}

/// The Job Template's `externalServices` (Template Schemas §9.8), each with
/// its ports and, when an attached Environment Template (`--environment`)
/// declares the Service, the document that satisfies it.
fn requirement_summaries(job: &job::Job, bindings: &[(String, String)]) -> Vec<RequirementInfo> {
    job.external_services
        .iter()
        .flatten()
        .map(|req| RequirementInfo {
            name: req.name.clone(),
            ports: describe_ports(
                req.ports
                    .iter()
                    .map(|p| (p.name.as_str(), p.protocol, None)),
            ),
            satisfied_by: bindings
                .iter()
                .find(|(name, _)| *name == req.name)
                .map(|(_, doc)| doc.clone()),
        })
        .collect()
}

fn output_job_summary(
    job: &job::Job,
    details: Option<StepDetails<'_>>,
    service_details: StepDetails<'_>,
    param_order: &[String],
    param_descriptions: &std::collections::HashMap<&str, &str>,
    bindings: &[(String, String)],
    output_format: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // Collect step summaries
    let mut step_envs_info: Vec<EnvInfo> = Vec::new();
    let step_summaries: Vec<StepInfo> = job
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let total_tasks = step_total_tasks(s)?;
            let task_params: Vec<(String, String)> = s
                .parameter_space
                .as_ref()
                .map(|ps| {
                    let mut v: Vec<_> = ps
                        .task_parameter_definitions
                        .iter()
                        .map(|(name, tp)| (name.clone(), task_param_type_name(tp).to_string()))
                        .collect();
                    v.sort_by(|a, b| a.0.cmp(&b.0));
                    v
                })
                .unwrap_or_default();
            let envs: Vec<String> = s
                .step_environments
                .as_ref()
                .map(|envs| envs.iter().map(|e| e.name.clone()).collect())
                .unwrap_or_default();
            if let Some(envs) = &s.step_environments {
                for e in envs {
                    step_envs_info.push(EnvInfo {
                        name: e.name.clone(),
                        description: e.description.clone(),
                        parent: s.name.clone(),
                    });
                }
            }
            Ok(StepInfo {
                name: s.name.clone(),
                description: s.description.clone(),
                total_tasks,
                task_params,
                envs,
                deps: dependency_infos(s.dependencies.as_deref()),
                env_params: s.environment_parameters.as_deref().unwrap_or_default(),
                env_params_details: details.map(|d| d.of(i, s)),
            })
        })
        .collect::<Result<_, String>>()?;

    // Each step's count is an exact u64, but their sum can pass u64::MAX
    // (two steps of 2^63 tasks). Fail rather than print a wrapped total.
    let total_tasks = step_summaries
        .iter()
        .try_fold(0u64, |acc, s| acc.checked_add(s.total_tasks))
        .ok_or_else(|| {
            format!(
                "Job '{}' has more than {} tasks in total, so the total cannot be reported.",
                job.name,
                u64::MAX
            )
        })?;
    let step_envs: usize = step_summaries.iter().map(|s| s.envs.len()).sum();
    let root_envs: Vec<EnvInfo> = job
        .job_environments
        .as_ref()
        .map(|envs| {
            envs.iter()
                .map(|e| EnvInfo {
                    name: e.name.clone(),
                    description: e.description.clone(),
                    parent: "root".into(),
                })
                .collect()
        })
        .unwrap_or_default();
    let total_envs = root_envs.len() + step_envs;

    // Collect parameter summaries in template definition order
    let params: Vec<ParamInfo> = param_order
        .iter()
        .filter_map(|name| {
            job.parameters.get(name).map(|p| ParamInfo {
                name: name.clone(),
                description: param_descriptions.get(name.as_str()).map(|s| s.to_string()),
                param_type: p.param_type.as_spec_str().to_string(),
                value: p.value.to_display_string(),
            })
        })
        .collect();

    let result = JobSummaryResult {
        name: job.name.clone(),
        params,
        step_summaries,
        root_envs,
        step_envs: step_envs_info,
        total_tasks,
        total_envs,
        services: service_summaries(job, service_details),
        requirements: requirement_summaries(job, bindings),
    };
    crate::common::print_cli_result(&result, output_format);
    Ok(())
}

fn output_step_summary(
    job: &job::Job,
    details: Option<StepDetails<'_>>,
    step_name: &str,
    output_format: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let step_index = job
        .steps
        .iter()
        .position(|s| s.name == step_name)
        .ok_or_else(|| format!("Step '{step_name}' does not exist in Job '{}'.", job.name))?;
    let step = &job.steps[step_index];

    let total_tasks = step_total_tasks(step)?;
    let task_params: Vec<(String, String)> = step
        .parameter_space
        .as_ref()
        .map(|ps| {
            let mut v: Vec<_> = ps
                .task_parameter_definitions
                .iter()
                .map(|(name, tp)| (name.clone(), task_param_type_name(tp).to_string()))
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        })
        .unwrap_or_default();
    let envs: Vec<EnvInfo> = step
        .step_environments
        .as_ref()
        .map(|envs| {
            envs.iter()
                .map(|e| EnvInfo {
                    name: e.name.clone(),
                    description: e.description.clone(),
                    parent: step.name.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let deps = dependency_infos(step.dependencies.as_deref());
    // The Services whose scope includes this Step: those it lists, those
    // reached through them, and every Job-wide one (Template Schemas §9.1).
    // An attached Service is labeled with its document, as in the job
    // summary, since its name may be another document's too.
    let services: Vec<StepServiceInfo> = job
        .services
        .iter()
        .flatten()
        .filter(|svc| svc.scope.contains(step_name))
        .map(|svc| StepServiceInfo {
            name: svc.name.clone(),
            document: (!svc.document.is_job_template()).then(|| svc.document.to_string()),
        })
        .collect();

    let result = StepSummaryResult {
        job_name: job.name.clone(),
        step_name: step_name.to_string(),
        total_tasks,
        task_params,
        envs,
        deps,
        env_params: step.environment_parameters.as_deref().unwrap_or_default(),
        env_params_details: details.map(|d| d.of(step_index, step)),
        services,
    };
    crate::common::print_cli_result(&result, output_format);
    Ok(())
}

// --- Result types ---

use crate::common::CliResult;
use std::fmt;

struct JobSummaryResult<'a> {
    name: String,
    params: Vec<ParamInfo>,
    step_summaries: Vec<StepInfo<'a>>,
    root_envs: Vec<EnvInfo>,
    step_envs: Vec<EnvInfo>,
    total_tasks: u64,
    total_envs: usize,
    services: Vec<ServiceInfo<'a>>,
    requirements: Vec<RequirementInfo>,
}

impl DepInfo {
    /// `{"step_name": …}` or `{"service_name": …}`.
    fn to_json(&self) -> serde_json::Value {
        if self.is_service {
            serde_json::json!({"service_name": self.name})
        } else {
            serde_json::json!({"step_name": self.name})
        }
    }

    /// `'Prepare'` / `Service 'Cache'`, for human-readable lists.
    fn display(&self) -> String {
        if self.is_service {
            format!("Service '{}'", self.name)
        } else {
            format!("'{}'", self.name)
        }
    }
}

impl PortInfo {
    fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), self.name.clone().into());
        m.insert("protocol".into(), self.protocol.clone().into());
        if let Some(port) = self.port {
            m.insert("port".into(), port.into());
        }
        serde_json::Value::Object(m)
    }

    /// `main (TCP)` / `main (TCP, port 6379)`.
    fn display(&self) -> String {
        match self.port {
            Some(port) => format!("{} ({}, port {port})", self.name, self.protocol),
            None => format!("{} ({})", self.name, self.protocol),
        }
    }
}

/// `n dependencies`, and — when any names a Service — `(k Step, m
/// Service)` or `(all Services)`, for a Step's line in the Job summary.
fn describe_dependency_counts(deps: &[DepInfo]) -> String {
    let services = deps.iter().filter(|d| d.is_service).count();
    let steps = deps.len() - services;
    match (steps, services) {
        (_, 0) => format!("{} dependencies", deps.len()),
        (0, _) => format!("{} dependencies (all Services)", deps.len()),
        _ => format!(
            "{} dependencies ({steps} Step, {services} Service)",
            deps.len()
        ),
    }
}

impl CliResult for JobSummaryResult<'_> {
    fn to_json_value(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert("status".into(), "success".into());
        obj.insert(
            "message".into(),
            format!("Summary for '{}'", self.name).into(),
        );
        obj.insert("name".into(), self.name.clone().into());
        if !self.params.is_empty() {
            obj.insert(
                "parameter_definitions".into(),
                serde_json::json!(self
                    .params
                    .iter()
                    .map(|p| {
                        let mut m = serde_json::Map::new();
                        m.insert("name".into(), p.name.clone().into());
                        if let Some(d) = &p.description {
                            m.insert("description".into(), d.clone().into());
                        }
                        m.insert("type".into(), p.param_type.clone().into());
                        m.insert("value".into(), p.value.clone().into());
                        serde_json::Value::Object(m)
                    })
                    .collect::<Vec<_>>()),
            );
        }
        obj.insert("total_steps".into(), self.step_summaries.len().into());
        obj.insert(
            "total_tasks".into(),
            serde_json::Value::Number(self.total_tasks.into()),
        );
        if self.total_envs > 0 {
            obj.insert("total_environments".into(), self.total_envs.into());
        }
        if !self.root_envs.is_empty() {
            obj.insert(
                "root_environments".into(),
                serde_json::json!(self
                    .root_envs
                    .iter()
                    .map(|e| serde_json::json!({"name": e.name, "parent": e.parent}))
                    .collect::<Vec<_>>()),
            );
        }
        let steps_json: Vec<serde_json::Value> = self
            .step_summaries
            .iter()
            .map(|s| {
                let mut m = serde_json::Map::new();
                m.insert("name".into(), s.name.clone().into());
                if let Some(d) = &s.description {
                    m.insert("description".into(), d.clone().into());
                }
                m.insert("total_tasks".into(), s.total_tasks.into());
                if !s.task_params.is_empty() {
                    m.insert(
                        "parameter_definitions".into(),
                        serde_json::json!(s
                            .task_params
                            .iter()
                            .map(|(n, t)| serde_json::json!({"name": n, "type": t}))
                            .collect::<Vec<_>>()),
                    );
                }
                if !s.envs.is_empty() {
                    m.insert("environments".into(), s.envs.len().into());
                }
                if !s.deps.is_empty() {
                    m.insert("dependencies".into(), s.deps.len().into());
                    let services: Vec<&str> = s
                        .deps
                        .iter()
                        .filter(|d| d.is_service)
                        .map(|d| d.name.as_str())
                        .collect();
                    if !services.is_empty() {
                        m.insert("service_dependencies".into(), serde_json::json!(services));
                    }
                }
                if !s.env_params.is_empty() {
                    m.insert(
                        "environment_parameters".into(),
                        env_params_json(s.env_params),
                    );
                }
                if let Some(d) = &s.env_params_details {
                    d.insert_json(&mut m);
                }
                serde_json::Value::Object(m)
            })
            .collect();
        obj.insert("steps".into(), steps_json.into());
        if !self.services.is_empty() {
            obj.insert(
                "services".into(),
                serde_json::json!(self
                    .services
                    .iter()
                    .map(ServiceInfo::to_json)
                    .collect::<Vec<_>>()),
            );
        }
        if !self.requirements.is_empty() {
            obj.insert(
                "external_services".into(),
                serde_json::json!(self
                    .requirements
                    .iter()
                    .map(|r| {
                        let mut m = serde_json::Map::new();
                        m.insert("name".into(), r.name.clone().into());
                        m.insert(
                            "ports".into(),
                            serde_json::json!(r
                                .ports
                                .iter()
                                .map(PortInfo::to_json)
                                .collect::<Vec<_>>()),
                        );
                        if let Some(doc) = &r.satisfied_by {
                            m.insert("satisfied_by".into(), doc.clone().into());
                        }
                        serde_json::Value::Object(m)
                    })
                    .collect::<Vec<_>>()),
            );
        }
        serde_json::Value::Object(obj)
    }
}

impl ServiceInfo<'_> {
    fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), self.name.clone().into());
        if let Some(d) = &self.description {
            m.insert("description".into(), d.clone().into());
        }
        if let Some(doc) = &self.document {
            m.insert("document".into(), doc.clone().into());
        }
        m.insert("scope".into(), self.scope.clone().into());
        m.insert(
            "ports".into(),
            serde_json::json!(self.ports.iter().map(PortInfo::to_json).collect::<Vec<_>>()),
        );
        m.insert("health_check".into(), self.health_check.clone().into());
        m.insert(
            "restart_policy".into(),
            serde_json::json!({
                "max_restarts": self.max_restarts,
                "completed_tasks": self.completed_tasks,
            }),
        );
        if !self.deps.is_empty() {
            m.insert(
                "dependencies".into(),
                serde_json::json!(self.deps.iter().map(DepInfo::to_json).collect::<Vec<_>>()),
            );
        }
        self.env_params_details.insert_json(&mut m);
        if !self.env_params.is_empty() {
            m.insert(
                "environment_parameters".into(),
                env_params_json(self.env_params),
            );
        }
        serde_json::Value::Object(m)
    }

    /// The lines under `--- Services in '<job>' ---`.
    fn write_human(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let origin = self
            .document
            .as_deref()
            .map(|d| format!(" (from {d})"))
            .unwrap_or_default();
        writeln!(f, "  - {}{origin} (scope: {})", self.name, self.scope)?;
        if let Some(d) = &self.description {
            writeln!(f, "    {d}")?;
        }
        writeln!(
            f,
            "    Ports: {}",
            self.ports
                .iter()
                .map(PortInfo::display)
                .collect::<Vec<_>>()
                .join(", ")
        )?;
        writeln!(f, "    Health check: {}", self.health_check)?;
        writeln!(
            f,
            "    Restart policy: maxRestarts {}, completedTasks {}",
            self.max_restarts,
            self.completed_tasks.as_deref().unwrap_or("none")
        )?;
        if !self.deps.is_empty() {
            writeln!(
                f,
                "    Dependencies: {}",
                self.deps
                    .iter()
                    .map(DepInfo::display)
                    .collect::<Vec<_>>()
                    .join(", ")
            )?;
        }
        self.env_params_details.write(f, "    ")?;
        write_env_params(f, self.env_params, "    ")
    }
}

impl fmt::Display for JobSummaryResult<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f)?;
        writeln!(f, "--- Summary for '{}' ---", self.name)?;
        if !self.params.is_empty() {
            writeln!(f)?;
            writeln!(f, "Parameters:")?;
            for p in &self.params {
                if p.value.is_empty() {
                    writeln!(f, "  - {} ({})", p.name, p.param_type)?;
                } else {
                    writeln!(f, "  - {} ({}): {}", p.name, p.param_type, p.value)?;
                }
            }
        }
        writeln!(f)?;
        writeln!(f, "Total steps: {}", self.step_summaries.len())?;
        writeln!(f, "Total tasks: {}", self.total_tasks)?;
        writeln!(f, "Total environments: {}", self.total_envs)?;
        writeln!(f)?;
        writeln!(f, "--- Steps in '{}' ---", self.name)?;
        writeln!(f)?;
        for (i, s) in self.step_summaries.iter().enumerate() {
            writeln!(f, "{}. '{}' ({} total Tasks)", i + 1, s.name, s.total_tasks)?;
            if !s.task_params.is_empty() {
                writeln!(f, "  Task parameters:")?;
                for (name, tp) in &s.task_params {
                    writeln!(f, "    - {name} ({tp})")?;
                }
            }
            if !s.envs.is_empty() {
                writeln!(f, "  {} environments", s.envs.len())?;
            }
            if !s.deps.is_empty() {
                writeln!(f, "  {}", describe_dependency_counts(&s.deps))?;
                let services: Vec<String> = s
                    .deps
                    .iter()
                    .filter(|d| d.is_service)
                    .map(|d| format!("'{}'", d.name))
                    .collect();
                if !services.is_empty() {
                    writeln!(f, "    Services: {}", services.join(", "))?;
                }
            }
            if let Some(d) = &s.env_params_details {
                d.write(f, "  ")?;
            }
            write_env_params(f, s.env_params, "  ")?;
            writeln!(f)?;
        }
        if !self.services.is_empty() {
            writeln!(f)?;
            writeln!(f, "--- Services in '{}' ---", self.name)?;
            for svc in &self.services {
                svc.write_human(f)?;
            }
        }
        if !self.requirements.is_empty() {
            writeln!(f)?;
            writeln!(f, "--- Required Services in '{}' ---", self.name)?;
            for req in &self.requirements {
                write!(
                    f,
                    "  - {} (ports: {})",
                    req.name,
                    req.ports
                        .iter()
                        .map(PortInfo::display)
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
                match &req.satisfied_by {
                    Some(doc) => writeln!(f, " — satisfied by {doc}")?,
                    None => writeln!(
                        f,
                        " — not satisfied: attach an Environment Template that declares it \
                         with --environment"
                    )?,
                }
            }
        }
        if self.total_envs > 0 {
            writeln!(f)?;
            writeln!(f, "--- Environments in '{}' ---", self.name)?;
            for e in &self.root_envs {
                write!(f, "  - {} (from '{}')", e.name, e.parent)?;
                if let Some(d) = &e.description {
                    write!(f, "\n {d}")?;
                }
                writeln!(f)?;
            }
            for e in &self.step_envs {
                write!(f, "  - {} (from '{}')", e.name, e.parent)?;
                if let Some(d) = &e.description {
                    write!(f, "\n {d}")?;
                }
                writeln!(f)?;
            }
        }
        Ok(())
    }
}

struct StepSummaryResult<'a> {
    job_name: String,
    step_name: String,
    total_tasks: u64,
    task_params: Vec<(String, String)>,
    envs: Vec<EnvInfo>,
    deps: Vec<DepInfo>,
    env_params: &'a [job::EnvironmentParameterValues],
    env_params_details: Option<EnvParamsDetails<'a>>,
    /// The Services whose scope includes the Step (Template Schemas §9.1).
    services: Vec<StepServiceInfo>,
}

/// One Service of a Step summary's "Services in scope".
struct StepServiceInfo {
    name: String,
    /// `Some(<document>)` for an external Service from an attached
    /// Environment Template; `None` for one of the Job Template's.
    document: Option<String>,
}

impl StepServiceInfo {
    /// `{"name", "document"?}`, the keys of a job summary `services` entry
    /// that name the Service.
    fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), self.name.clone().into());
        if let Some(doc) = &self.document {
            m.insert("document".into(), doc.clone().into());
        }
        serde_json::Value::Object(m)
    }
}

impl CliResult for StepSummaryResult<'_> {
    fn to_json_value(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert("status".into(), "success".into());
        obj.insert(
            "message".into(),
            format!(
                "Summary for Step '{}' in Job '{}'",
                self.step_name, self.job_name
            )
            .into(),
        );
        obj.insert("job_name".into(), self.job_name.clone().into());
        obj.insert("step_name".into(), self.step_name.clone().into());
        obj.insert("total_tasks".into(), self.total_tasks.into());
        obj.insert("total_parameters".into(), self.task_params.len().into());
        obj.insert("total_environments".into(), self.envs.len().into());
        if !self.deps.is_empty() {
            obj.insert(
                "dependencies".into(),
                serde_json::json!(self.deps.iter().map(DepInfo::to_json).collect::<Vec<_>>()),
            );
        }
        if !self.services.is_empty() {
            let names: Vec<&str> = self.services.iter().map(|s| s.name.as_str()).collect();
            obj.insert("services".into(), serde_json::json!(names));
            obj.insert(
                "services_in_scope".into(),
                serde_json::json!(self
                    .services
                    .iter()
                    .map(StepServiceInfo::to_json)
                    .collect::<Vec<_>>()),
            );
        }
        if !self.task_params.is_empty() {
            obj.insert(
                "parameter_definitions".into(),
                serde_json::json!(self
                    .task_params
                    .iter()
                    .map(|(n, t)| serde_json::json!({"name": n, "type": t}))
                    .collect::<Vec<_>>()),
            );
        }
        if !self.env_params.is_empty() {
            obj.insert(
                "environment_parameters".into(),
                env_params_json(self.env_params),
            );
        }
        if let Some(d) = &self.env_params_details {
            d.insert_json(&mut obj);
        }
        serde_json::Value::Object(obj)
    }
}

impl fmt::Display for StepSummaryResult<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f)?;
        writeln!(
            f,
            "--- Summary for Step '{}' in Job '{}' ---",
            self.step_name, self.job_name
        )?;
        writeln!(f)?;
        writeln!(f, "Total tasks: {}", self.total_tasks)?;
        writeln!(f, "Total task parameters: {}", self.task_params.len())?;
        writeln!(f, "Total environments: {}", self.envs.len())?;
        if !self.deps.is_empty() {
            writeln!(f)?;
            writeln!(f, "Dependencies ({}):", self.deps.len())?;
            for d in &self.deps {
                writeln!(f, "- {}", d.display())?;
            }
        }
        if !self.services.is_empty() {
            writeln!(f)?;
            writeln!(f, "Services in scope ({}):", self.services.len())?;
            for s in &self.services {
                match &s.document {
                    Some(d) => writeln!(f, "- '{}' (from {d})", s.name)?,
                    None => writeln!(f, "- '{}'", s.name)?,
                }
            }
        }
        if !self.task_params.is_empty() {
            writeln!(f)?;
            writeln!(f, "Parameters:")?;
            for (name, tp) in &self.task_params {
                writeln!(f, "- {name} ({tp})")?;
            }
        }
        if !self.envs.is_empty() {
            writeln!(f)?;
            writeln!(f, "Environments:")?;
            for e in &self.envs {
                write!(f, "- {} (from '{}')", e.name, e.parent)?;
                if let Some(d) = &e.description {
                    write!(f, "\n {d}")?;
                }
                writeln!(f)?;
            }
        }
        if let Some(d) = &self.env_params_details {
            writeln!(f)?;
            d.write(f, "")?;
        }
        if !self.env_params.is_empty() {
            writeln!(f)?;
            write_env_params(f, self.env_params, "")?;
        }
        Ok(())
    }
}

// --- Data types ---

struct StepInfo<'a> {
    name: String,
    description: Option<String>,
    total_tasks: u64,
    task_params: Vec<(String, String)>,
    envs: Vec<String>,
    deps: Vec<DepInfo>,
    env_params: &'a [job::EnvironmentParameterValues],
    /// `Some` when the Job Template or an attached Environment Template
    /// lists `ENV_PARAMS`.
    env_params_details: Option<EnvParamsDetails<'a>>,
}

/// What the summary adds for a Step when the Job Template or an attached
/// Environment Template lists `ENV_PARAMS`, and for every Service (RFC
/// 0009): the Environments its Sessions
/// enter, the ones an `enableIf` disabled or an `exclusiveGroup`
/// superseded for it (Template Schemas §4 items 6 and 7), the ones it
/// declined (§3.2 item 3.2), its `required: false` entries that named
/// nothing (§3.2.1 item 2), its combined host requirements (§3.3.3), and
/// the requirements that resolved to nothing and were discarded (§3.3).
struct EnvParamsDetails<'a> {
    statuses: &'a job::StepEnvironmentStatuses,
    host_requirements: Option<&'a job::HostRequirements>,
    discarded: &'a [job::DiscardedHostRequirement],
    /// `Step` or `Service`: what the text form calls the entity whose own
    /// requirement was discarded.
    owner: &'static str,
}

/// One section of [`EnvParamsDetails`]: its JSON key and value, and its
/// text heading and lines.
struct Section {
    key: &'static str,
    json: serde_json::Value,
    heading: &'static str,
    lines: Vec<String>,
}

impl Section {
    /// A section listing `items`, each as its JSON value and text line.
    fn list(
        key: &'static str,
        heading: &'static str,
        items: impl Iterator<Item = (serde_json::Value, String)>,
    ) -> Self {
        let (json, lines): (Vec<_>, Vec<_>) = items.unzip();
        Self {
            key,
            json: json.into(),
            heading,
            lines: lines.into_iter().map(|l| format!("- {l}")).collect(),
        }
    }
}

/// An Environment as `{"name", "source"}` and as `Name (source)`.
fn named(name: &str, source: String) -> (serde_json::Value, String) {
    let line = format!("{name} ({source})");
    (serde_json::json!({"name": name, "source": source}), line)
}

/// The source of a Step's (or Service's) status item: its declaring
/// document, or `stepEnvironments` for the Step's own.
fn status_source(s: &job::StepEnvironmentStatus) -> String {
    match s.scope {
        job::EnvironmentScope::Step => "stepEnvironments".to_string(),
        _ => s.document.to_string(),
    }
}

impl EnvParamsDetails<'_> {
    /// The sections, in output order: `session_environments` always (in
    /// the order the Sessions enter them; `(none)` in text when empty),
    /// `host_requirements` when the Step has any, and each other one when
    /// it has items.
    fn sections(&self) -> Vec<Section> {
        use openjd_model::job::EnvironmentStatus as S;
        let envs = &self.statuses.environments;
        let mut entered = Section::list(
            "session_environments",
            "Session environments",
            envs.iter()
                .filter(|s| s.status == S::Entered)
                .map(|s| named(&s.environment, status_source(s))),
        );
        if entered.lines.is_empty() {
            entered.lines.push("(none)".to_string());
        }
        let disabled = envs.iter().filter_map(|s| {
            let status = match s.status {
                S::Disabled => "disabled",
                S::Superseded => "superseded",
                // `Entered`, `Declined` (listed below), `NotKnown`.
                _ => return None,
            };
            let (mut json, mut line) = named(&s.environment, status_source(s));
            json["status"] = status.into();
            line = format!("{line}: {status}");
            if let Some(group) = &s.exclusive_group {
                json["exclusive_group"] = group.as_str().into();
            }
            if let Some(w) = &s.superseded_by {
                let (by, by_line) = named(&w.environment, w.document.to_string());
                json["superseded_by"] = by;
                line = format!("{line} by {by_line}");
            }
            Some((json, line))
        });
        let declined = envs
            .iter()
            .filter(|s| s.status == S::Declined)
            .map(|s| named(&s.environment, status_source(s)));
        let not_found = self.statuses.optional_entries_not_found.iter().map(|n| {
            let (i, name) = (n.step_template_dependency_index, &n.environment);
            let json =
                serde_json::json!({"step_template_dependency_index": i, "environment": name});
            (json, format!("dependencies[{i}]: {name}"))
        });
        let discarded = self.discarded.iter().map(|d| {
            let kind = match d.kind {
                job::HostRequirementKind::Amount => "amount",
                job::HostRequirementKind::Attribute => "attribute",
            };
            let mut json = serde_json::json!({"kind": kind, "name": d.name});
            let line = match &d.environment {
                None => format!("{kind} {} ({})", d.name, self.owner),
                Some(e) => {
                    let (env, _) = named(&e.environment, e.document.to_string());
                    json["environment"] = env;
                    format!(
                        "{kind} {} (Environment {}, {})",
                        d.name, e.environment, e.document
                    )
                }
            };
            (json, line)
        });
        let mut sections = vec![entered];
        sections.extend(
            [
                Section::list("disabled_environments", "Disabled environments", disabled),
                Section::list("declined_environments", "Declined environments", declined),
                Section::list(
                    "optional_entries_not_found",
                    "Optional entries not found",
                    not_found,
                ),
            ]
            .into_iter()
            .filter(|s| !s.lines.is_empty()),
        );
        sections.extend(self.host_requirements.map(|hr| {
            Section {
                key: "host_requirements",
                json: host_requirements_json(hr),
                heading: "Host requirements",
                lines: host_requirement_lines(hr)
                    .into_iter()
                    .map(|l| format!("- {l}"))
                    .collect(),
            }
        }));
        let discarded = Section::list(
            "discarded_host_requirements",
            "Discarded host requirements",
            discarded,
        );
        sections.extend((!discarded.lines.is_empty()).then_some(discarded));
        sections
    }

    /// Add each section to `m` under its key.
    fn insert_json(&self, m: &mut serde_json::Map<String, serde_json::Value>) {
        for s in self.sections() {
            m.insert(s.key.into(), s.json);
        }
    }

    /// Each section as its `Heading:` and one line per item, indented by
    /// `indent`.
    fn write(&self, f: &mut fmt::Formatter<'_>, indent: &str) -> fmt::Result {
        for s in self.sections() {
            writeln!(f, "{indent}{}:", s.heading)?;
            for line in &s.lines {
                writeln!(f, "{indent}  {line}")?;
            }
        }
        Ok(())
    }
}

/// One line per requirement of `hr`: `name: min 1, max 2` for an amount,
/// `name: anyOf a, b` or `name: allOf a, b` for an attribute.
fn host_requirement_lines(hr: &job::HostRequirements) -> Vec<String> {
    let mut lines = Vec::new();
    for a in hr.amounts.iter().flatten() {
        let bounds: Vec<String> = [("min", a.min), ("max", a.max)]
            .iter()
            .filter_map(|(k, v)| v.map(|v| format!("{k} {v}")))
            .collect();
        lines.push(format!("{}: {}", a.name, bounds.join(", ")));
    }
    for a in hr.attributes.iter().flatten() {
        for (k, values) in [("anyOf", &a.any_of), ("allOf", &a.all_of)] {
            if let Some(values) = values {
                lines.push(format!("{}: {k} {}", a.name, values.join(", ")));
            }
        }
    }
    lines
}

/// `hr` as `{"amounts": [{name, min?, max?}], "attributes": [{name,
/// anyOf?, allOf?}]}`, each list present when non-empty.
fn host_requirements_json(hr: &job::HostRequirements) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    if let Some(amounts) = hr.amounts.as_ref().filter(|a| !a.is_empty()) {
        m.insert(
            "amounts".into(),
            amounts
                .iter()
                .map(|a| {
                    let mut o = serde_json::Map::new();
                    o.insert("name".into(), a.name.clone().into());
                    if let Some(v) = a.min {
                        o.insert("min".into(), v.into());
                    }
                    if let Some(v) = a.max {
                        o.insert("max".into(), v.into());
                    }
                    serde_json::Value::Object(o)
                })
                .collect(),
        );
    }
    if let Some(attributes) = hr.attributes.as_ref().filter(|a| !a.is_empty()) {
        m.insert(
            "attributes".into(),
            attributes
                .iter()
                .map(|a| {
                    let mut o = serde_json::Map::new();
                    o.insert("name".into(), a.name.clone().into());
                    if let Some(v) = &a.any_of {
                        o.insert("anyOf".into(), v.clone().into());
                    }
                    if let Some(v) = &a.all_of {
                        o.insert("allOf".into(), v.clone().into());
                    }
                    serde_json::Value::Object(o)
                })
                .collect(),
        );
    }
    serde_json::Value::Object(m)
}

/// A Step's or (Template Schemas §9 item 4) a Service's effective
/// Environment parameter values (`ENV_PARAMS`), in the order its Sessions
/// enter the Environments, as `[{environment, document,
/// values: [{name, type, value}]}]`.
fn env_params_json(values: &[job::EnvironmentParameterValues]) -> serde_json::Value {
    serde_json::json!(values
        .iter()
        .map(|v| serde_json::json!({
            "environment": v.environment,
            "document": v.document.to_string(),
            "values": crate::common::environment_parameter_entries(v)
                .iter()
                .map(|(n, t, v)| serde_json::json!({"name": n, "type": t, "value": v}))
                .collect::<Vec<_>>(),
        }))
        .collect::<Vec<_>>())
}

/// `Environment parameters:` then, per Environment, `Name (document):` and
/// one `- name (TYPE): value` line per parameter, indented by `indent`.
fn write_env_params(
    f: &mut fmt::Formatter<'_>,
    values: &[job::EnvironmentParameterValues],
    indent: &str,
) -> fmt::Result {
    if values.is_empty() {
        return Ok(());
    }
    writeln!(f, "{indent}Environment parameters:")?;
    for v in values {
        writeln!(f, "{indent}  {} ({}):", v.environment, v.document)?;
        for (name, ty, value) in crate::common::environment_parameter_entries(v) {
            writeln!(f, "{indent}    - {name} ({ty}): {value}")?;
        }
    }
    Ok(())
}

/// One `dependencies` entry: a Step, or (RFC 0009) a Service.
struct DepInfo {
    name: String,
    is_service: bool,
}

/// One port of a Service or a requirement.
struct PortInfo {
    name: String,
    protocol: String,
    /// The pinned number, when the template gives one.
    port: Option<u16>,
}

/// One Service of the Job (Template Schemas §9).
struct ServiceInfo<'a> {
    name: String,
    description: Option<String>,
    /// `Some(<document>)` for an external Service from an attached
    /// Environment Template.
    document: Option<String>,
    scope: String,
    ports: Vec<PortInfo>,
    health_check: String,
    max_restarts: u64,
    /// `KEEP` / `RERUN`, or `None` when the template gave none (allowed
    /// only with `maxRestarts` 0).
    completed_tasks: Option<String>,
    deps: Vec<DepInfo>,
    /// Its effective Environment parameter values (Template Schemas §9 item
    /// 4), shown as for a Step.
    env_params: &'a [job::EnvironmentParameterValues],
    /// Its Environment statuses, its combined host requirements (Template
    /// Schemas §9 item 5), and the ones discarded (§3.3), shown as for a
    /// Step.
    env_params_details: EnvParamsDetails<'a>,
}

/// One `externalServices` entry (Template Schemas §9.8).
struct RequirementInfo {
    name: String,
    ports: Vec<PortInfo>,
    /// The attached Environment Template whose Service satisfies it, when
    /// `--environment` attached one.
    satisfied_by: Option<String>,
}

struct ParamInfo {
    name: String,
    description: Option<String>,
    param_type: String,
    value: String,
}

struct EnvInfo {
    name: String,
    description: Option<String>,
    parent: String,
}
