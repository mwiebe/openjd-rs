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

    /// Print information about this Step or loop only (not a loop's body Step)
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
    // Attach the --environment templates as `openjd run` does, so each
    // Step shows the effective Environment parameter values it would run
    // with (`ENV_PARAMS`, Template Schemas §3.2.2), and preprocessing names
    // each document as job creation does. The environment listings stay
    // those of the Job Template.
    let labels = crate::common::environment_labels(&args.environments);
    let attached = crate::common::attach_environment_templates(&env_templates, &labels);
    let param_values = openjd_model::preprocess_job_parameters(
        &job_template,
        &input_values,
        &attached,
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

    let combined = openjd_model::create_job(&job_template, &attached, &param_values, &ctx)?;
    // With `ENV_PARAMS`, each Step's Environment statuses and discarded
    // host requirements (Template Schemas §3.3, §4 items 4, 6 and 7), from
    // the combined Job, whose Steps carry them. With `CONTROL_FLOW`, a
    // skipped Step has no Environment set, and one whose `enableIf` is
    // decided at run time applies its Environment selection then (RFC 0011
    // `<Environment>` item 3), so neither is listed ([`StepDetails::of`]).
    let details = lists_env_params(&combined, &env_templates);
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
                .is_none_or(|docs| matches!(docs[*i], job::Document::JobTemplate))
        })
        .map(|(_, env)| env)
        .collect();
    the_job.job_environments = (!own.is_empty()).then_some(own);
    let details = details.then_some(StepDetails {
        job: &combined,
        template: &job_template,
    });
    let control_flow = job_template
        .profile()
        .has_extension(openjd_model::types::ModelExtension::ControlFlow);
    // Task parameter names and types come from the template, so a pending
    // Step, whose parameter space is not materialized, still lists them.
    let task_params: std::collections::HashMap<String, Vec<(String, String)>> = job_template
        .step_templates()
        .map(|r| r.step)
        .map(|step| {
            let mut v: Vec<(String, String)> = step
                .parameter_space
                .iter()
                .flat_map(|ps| &ps.task_parameter_definitions)
                .map(|tp| {
                    (
                        tp.name().to_string(),
                        tp.task_param_type().as_spec_str().to_string(),
                    )
                })
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            (step.name.clone(), v)
        })
        .collect();

    if let Some(step_name) = &args.step {
        if let Some(l) = the_job.loops.iter().find(|l| l.name == *step_name) {
            let info = loop_info(&job_template, l, &task_params);
            let result = LoopSummaryResult {
                job_name: the_job.name.clone(),
                info,
            };
            crate::common::print_cli_result(&result, &args.output);
            return Ok(());
        }
        if let Some(l) = the_job
            .loops
            .iter()
            .find(|l| l.body.iter().any(|b| b == step_name))
        {
            return Err(format!(
                "Step '{step_name}' is a body Step of loop '{}'; summarize the loop with --step {}.",
                l.name, l.name
            )
            .into());
        }
        output_step_summary(
            &the_job,
            details,
            step_name,
            &task_params,
            control_flow,
            &args.output,
        )
    } else {
        output_job_summary(
            &job_template,
            &the_job,
            details,
            &task_params,
            control_flow,
            &args.output,
        )
    }
}

/// Whether `step`'s Environments are decided: not for a skipped Step, nor
/// for one whose `enableIf` is not decided yet (`CONTROL_FLOW`).
fn environments_decided(step: &job::Step) -> bool {
    match &step.binding {
        job::StepBinding::Bound => true,
        job::StepBinding::PendingInputs(p) => p.enablement.is_known(),
        job::StepBinding::Skipped => false,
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
/// shows with `ENV_PARAMS`, index for index with the Job's Steps.
#[derive(Clone, Copy)]
struct StepDetails<'a> {
    /// The combined Job.
    job: &'a job::Job,
    /// The Job Template, for the Step Environments of a pending Step whose
    /// `enableIf` is not decided yet.
    template: &'a openjd_model::template::JobTemplate,
}

/// The statuses of a Step with none: empty.
static NO_STATUSES: job::StepEnvironmentStatuses = job::StepEnvironmentStatuses {
    environments: Vec::new(),
    optional_entries_not_found: Vec::new(),
};

impl<'a> StepDetails<'a> {
    /// The details of the Step at `step_index`, which is `step`; `None` when
    /// its Environments are not decided ([`environments_decided`]).
    fn of(self, step_index: usize, step: &'a job::Step) -> Option<EnvParamsDetails<'a>> {
        let combined = &self.job.steps[step_index];
        environments_decided(step).then(|| EnvParamsDetails {
            statuses: combined
                .environment_statuses
                .as_ref()
                .unwrap_or(&NO_STATUSES),
            host_requirements: step.host_requirements.as_ref(),
            discarded: &combined.discarded_host_requirements,
            undecided_step_envs: undecided_step_envs(self.template, step),
        })
    }
}

/// The Step Environments of a Step whose remaining group has not decided
/// their `enableIf` yet (`CONTROL_FLOW`, RFC 0011 `<Environment>` item 4),
/// each with whether it has an `enableIf`: its Sessions enter one with an
/// `enableIf` only if it is `true`. The model leaves such a Step's Step
/// Environments out of its statuses, so the summary lists them from the
/// Step. Empty for any other Step.
fn undecided_step_envs<'a>(
    jt: &openjd_model::template::JobTemplate,
    step: &'a job::Step,
) -> Vec<(&'a str, bool)> {
    let undecided =
        matches!(&step.binding, job::StepBinding::PendingInputs(p) if !p.remaining.is_known());
    if !undecided {
        return Vec::new();
    }
    let template_envs: Vec<&openjd_model::template::Environment> = jt
        .step_templates()
        .find(|r| r.body_index.is_none() && r.step.name == step.name)
        .into_iter()
        .flat_map(|r| r.step.step_environments.iter().flatten())
        .collect();
    step.step_environments
        .iter()
        .flatten()
        .map(|env| {
            let has_enable_if = template_envs
                .iter()
                .any(|e| e.name == env.name && e.enable_if.is_some());
            (env.name.as_str(), has_enable_if)
        })
        .collect()
}

/// RFC 0013's name for a loop's state at Job creation.
fn loop_state(job_loop: &job::Loop) -> &'static str {
    match job_loop.binding {
        job::LoopBinding::Bound(_) => "READY",
        job::LoopBinding::PendingInputs(_) => "PENDING_INPUTS",
        job::LoopBinding::Skipped => "SKIPPED",
    }
}

/// A pending loop's binding report as JSON, as [`binding_json`] is a
/// Step's.
fn loop_binding_json(job_loop: &job::Loop) -> Option<serde_json::Value> {
    let report = job_loop.binding_report()?;
    let mut json = serde_json::json!({
        "enablement": group_json(&report.enablement),
        "bound": group_json(&report.bound),
        "start": group_json(&report.start),
    });
    if job_loop.has_parameter_space {
        json["strand_enumeration"] = group_json(&report.strand_enumeration);
    }
    Some(json)
}

/// What the summary shows of loop `l` (plan L8, Reporting): its condition,
/// its bound, its variables and outputs, and its body Steps, whose Tasks are
/// determined at run time in each iteration.
fn loop_info(
    jt: &openjd_model::template::JobTemplate,
    l: &job::Loop,
    task_params: &std::collections::HashMap<String, Vec<(String, String)>>,
) -> LoopInfo {
    let body_templates: Vec<&openjd_model::template::StepTemplate> = jt
        .steps
        .get(l.entry_index)
        .and_then(|e| e.as_loop())
        .map(|t| t.body().iter().collect())
        .unwrap_or_default();
    let body = body_templates
        .iter()
        .map(|st| BodyStepInfo {
            name: st.name.clone(),
            task_params: task_params.get(&st.name).cloned().unwrap_or_default(),
            envs: st
                .step_environments
                .iter()
                .flatten()
                .map(|e| EnvInfo {
                    name: e.name.clone(),
                    description: e.description.as_ref().map(|d| d.0.clone()),
                    parent: st.name.clone(),
                    parent_loop: Some(l.name.clone()),
                })
                .collect(),
            deps: st
                .dependencies
                .iter()
                .flatten()
                .filter_map(|d| d.step().map(str::to_string))
                .collect(),
        })
        .collect();
    let max_iterations = match &l.binding {
        job::LoopBinding::Bound(b) => Some(b.max_iterations()),
        job::LoopBinding::PendingInputs(p) => match p.bound {
            job::GroupState::Known(n) => Some(n),
            job::GroupState::Waiting { .. } => None,
        },
        job::LoopBinding::Skipped => None,
    };
    // Every strand's first while is false (or there are no strands).
    let zero_iterations = matches!(&l.binding, job::LoopBinding::Bound(b)
        if b.strands().iter().all(|s| !s.has_iterations()));
    let parameters = jt
        .steps
        .get(l.entry_index)
        .and_then(|e| e.as_loop())
        .and_then(|t| t.parameter_space.as_ref())
        .map(|ps| {
            ps.task_parameter_definitions
                .iter()
                .map(|tp| (tp.name().to_string(), tp.task_param_type().to_string()))
                .collect()
        })
        .unwrap_or_default();
    LoopInfo {
        parameters,
        strands: crate::common::strand_count(l),
        name: l.name.clone(),
        description: l.description.clone(),
        state: loop_state(l),
        condition: match l.condition {
            job::LoopCondition::While => "while",
            job::LoopCondition::Until => "until",
        },
        max_iterations,
        zero_iterations,
        variables: l
            .variables
            .iter()
            .map(|v| (v.name.clone(), v.param_type.as_spec_str().to_string()))
            .collect(),
        outputs: l
            .output_variables
            .iter()
            .map(|o| LoopOutputInfo {
                name: o.name.clone(),
                output_type: o.param_type.as_spec_str().to_string(),
                collect: o.collect.as_spec_str(),
                unit: o.unit.clone(),
            })
            .collect(),
        body,
        deps: l
            .dependencies
            .iter()
            .flatten()
            .map(|d| d.depends_on.clone())
            .collect(),
        binding_lines: crate::common::loop_binding_lines(l),
        binding_json: loop_binding_json(l),
    }
}

/// A Step's Task count, exact on every target (a `u64`, like
/// `StepParameterSpaceIterator::len`), or `None` while it is determined at
/// run time (a pending Step whose Tasks are not known). Fails, naming the
/// Step, when the count of a bound Step cannot be computed: a chunked Step
/// can have more than `u64::MAX` Tasks, which counting one Task per value
/// overflows.
fn step_total_tasks(step: &job::Step) -> Result<Option<u64>, String> {
    if let Some(n) = step.tasks_known() {
        return Ok(Some(n));
    }
    match (&step.binding, &step.parameter_space) {
        (job::StepBinding::Bound, Some(ps)) => {
            openjd_model::StepParameterSpaceIterator::new_with_chunk_override(ps, Some(1))
                .map(|it| Some(it.len()))
                .map_err(|e| format!("Step '{}': {e}", step.name))
        }
        _ => Ok(None),
    }
}

/// RFC 0011's name for a `CONTROL_FLOW` Step's state at Job creation.
fn step_state(step: &job::Step) -> &'static str {
    match step.binding {
        job::StepBinding::Bound => "READY",
        job::StepBinding::PendingInputs(_) => "PENDING_INPUTS",
        job::StepBinding::Skipped => "SKIPPED",
    }
}

/// A pending Step's binding report as JSON: for each group, whether it is
/// known and, if not, the `Steps.*` symbols it waits on and whether it
/// waits for the Step's `enableIf`.
fn binding_json(step: &job::Step) -> Option<serde_json::Value> {
    let report = step.binding_report()?;
    Some(serde_json::json!({
        "enablement": group_json(&report.enablement),
        "tasks": group_json(&report.tasks),
        "host_requirements": group_json(&report.host_requirements),
        "remaining": group_json(&report.remaining),
    }))
}

/// One group of a binding report as JSON.
fn group_json(g: &job::GroupReport) -> serde_json::Value {
    match g {
        job::GroupReport::Known => serde_json::json!({"known": true}),
        job::GroupReport::Waiting { on, for_enablement } => serde_json::json!({
            "known": false,
            "waits_on": on,
            "waits_for_enable_if": for_enablement,
        }),
    }
}

/// What is known of each job output at Job creation.
fn job_output_infos(job: &job::Job) -> Vec<JobOutputInfo> {
    job.outputs
        .iter()
        .flatten()
        .enumerate()
        .map(|(i, o)| JobOutputInfo {
            name: o.declaration.name.clone(),
            output_type: o.declaration.param_type.as_spec_str().to_string(),
            unit: o.declaration.unit.clone(),
            description: o.description.clone(),
            value: o.evaluated.clone(),
            waits_on: openjd_model::job_output_inputs(job, i)
                .into_iter()
                .filter(|s| !crate::common::concrete_at_creation(job, s))
                .collect(),
        })
        .collect()
}

fn output_job_summary(
    jt: &openjd_model::template::JobTemplate,
    job: &job::Job,
    details: Option<StepDetails<'_>>,
    template_task_params: &std::collections::HashMap<String, Vec<(String, String)>>,
    control_flow: bool,
    output_format: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // Collect step summaries
    let mut step_envs_info: Vec<EnvInfo> = Vec::new();
    let graph = openjd_model::StepDependencyGraph::new(job)?;
    let step_summaries: Vec<StepInfo> = (0..graph.node_count())
        .filter_map(|n| graph.node(n))
        .map(|node| {
            if node.kind == openjd_model::step_dependency_graph::StepNodeKind::Loop {
                let l = &job.loops[node.step_index];
                let info = loop_info(jt, l, template_task_params);
                for b in &info.body {
                    step_envs_info.extend(b.envs.iter().cloned());
                }
                return Ok(StepInfo {
                    name: l.name.clone(),
                    description: l.description.clone(),
                    total_tasks: info.total_tasks(),
                    task_params: Vec::new(),
                    envs: Vec::new(),
                    deps: info.deps.clone(),
                    env_params: &[],
                    env_params_details: None,
                    state: control_flow.then(|| loop_state(l)),
                    binding_lines: Vec::new(),
                    binding_json: None,
                    loop_info: Some(info),
                });
            }
            let s = &job.steps[node.step_index];
            let total_tasks = step_total_tasks(s)?;
            let task_params = template_task_params
                .get(&s.name)
                .cloned()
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
                        parent_loop: None,
                    });
                }
            }
            let deps: Vec<String> = s
                .dependencies
                .as_ref()
                .map(|deps| deps.iter().map(|d| d.depends_on.clone()).collect())
                .unwrap_or_default();
            Ok(StepInfo {
                name: s.name.clone(),
                description: s.description.clone(),
                total_tasks,
                task_params,
                envs,
                deps,
                env_params: s.environment_parameters.as_deref().unwrap_or_default(),
                env_params_details: details.and_then(|d| d.of(node.step_index, s)),
                state: control_flow.then(|| step_state(s)),
                binding_lines: crate::common::binding_lines(s),
                binding_json: binding_json(s),
                loop_info: None,
            })
        })
        .collect::<Result<_, String>>()?;

    // Each step's count is an exact u64, but their sum can pass u64::MAX
    // (two steps of 2^63 tasks). Fail rather than print a wrapped total.
    let total_tasks = step_summaries
        .iter()
        .filter_map(|s| s.total_tasks)
        .try_fold(0u64, |acc, n| acc.checked_add(n))
        .ok_or_else(|| {
            format!(
                "Job '{}' has more than {} tasks in total, so the total cannot be reported.",
                job.name,
                u64::MAX
            )
        })?;
    let tasks_at_run_time = step_summaries.iter().any(|s| s.total_tasks.is_none());
    let step_envs = step_envs_info.len();
    let root_envs: Vec<EnvInfo> = job
        .job_environments
        .as_ref()
        .map(|envs| {
            envs.iter()
                .map(|e| EnvInfo {
                    name: e.name.clone(),
                    description: e.description.clone(),
                    parent: "root".into(),
                    parent_loop: None,
                })
                .collect()
        })
        .unwrap_or_default();
    let total_envs = root_envs.len() + step_envs;

    // Collect parameter summaries in template definition order
    // Preserve template parameter definition order
    let param_order: Vec<String> = jt
        .parameter_definitions_list()
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    let param_descriptions: std::collections::HashMap<&str, &str> = jt
        .parameter_definitions_list()
        .iter()
        .filter_map(|p| p.description().map(|d| (p.name(), d)))
        .collect();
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
        tasks_at_run_time,
        total_envs,
        job_outputs: job_output_infos(job),
    };
    crate::common::print_cli_result(&result, output_format);
    Ok(())
}

fn output_step_summary(
    job: &job::Job,
    details: Option<StepDetails<'_>>,
    step_name: &str,
    template_task_params: &std::collections::HashMap<String, Vec<(String, String)>>,
    control_flow: bool,
    output_format: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let step_index = job
        .steps
        .iter()
        .position(|s| s.name == step_name)
        .ok_or_else(|| format!("Step '{step_name}' does not exist in Job '{}'.", job.name))?;
    let step = &job.steps[step_index];

    let total_tasks = step_total_tasks(step)?;
    let task_params = template_task_params
        .get(&step.name)
        .cloned()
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
                    parent_loop: None,
                })
                .collect()
        })
        .unwrap_or_default();
    let deps: Vec<String> = step
        .dependencies
        .as_ref()
        .map(|deps| deps.iter().map(|d| d.depends_on.clone()).collect())
        .unwrap_or_default();

    let result = StepSummaryResult {
        job_name: job.name.clone(),
        step_name: step_name.to_string(),
        total_tasks,
        task_params,
        envs,
        deps,
        env_params: step.environment_parameters.as_deref().unwrap_or_default(),
        env_params_details: details.and_then(|d| d.of(step_index, step)),
        state: control_flow.then(|| step_state(step)),
        binding_lines: crate::common::binding_lines(step),
        binding_json: binding_json(step),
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
    /// The Tasks of every Step whose Tasks are known.
    total_tasks: u64,
    /// Whether some Step's Tasks are determined at run time.
    tasks_at_run_time: bool,
    total_envs: usize,
    job_outputs: Vec<JobOutputInfo>,
}

impl JobSummaryResult<'_> {
    /// The Steps of the template: each top-level Step, each loop, and each
    /// body Step counts once (RFC 0013 §Limits item 3), as
    /// `CallerLimits::max_step_count` counts them.
    fn total_steps(&self) -> usize {
        self.step_summaries
            .iter()
            .map(|s| 1 + s.loop_info.as_ref().map_or(0, |l| l.body.len()))
            .sum()
    }

    fn loop_count(&self) -> usize {
        self.step_summaries
            .iter()
            .filter(|s| s.loop_info.is_some())
            .count()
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
        obj.insert("total_steps".into(), self.total_steps().into());
        let loops = self.loop_count();
        if loops > 0 {
            obj.insert("total_loops".into(), loops.into());
        }
        obj.insert(
            "total_tasks".into(),
            serde_json::Value::Number(self.total_tasks.into()),
        );
        if self.tasks_at_run_time {
            obj.insert("tasks_determined_at_run_time".into(), true.into());
        }
        if self.total_envs > 0 {
            obj.insert("total_environments".into(), self.total_envs.into());
        }
        if !self.root_envs.is_empty() {
            obj.insert(
                "root_environments".into(),
                serde_json::json!(self
                    .root_envs
                    .iter()
                    .map(EnvInfo::to_json)
                    .collect::<Vec<_>>()),
            );
        }
        let steps_json: Vec<serde_json::Value> = self
            .step_summaries
            .iter()
            .map(|s| {
                if let Some(info) = &s.loop_info {
                    return info.to_json();
                }
                let mut m = serde_json::Map::new();
                m.insert("name".into(), s.name.clone().into());
                if let Some(d) = &s.description {
                    m.insert("description".into(), d.clone().into());
                }
                m.insert("total_tasks".into(), s.total_tasks.into());
                if let Some(state) = s.state {
                    m.insert("state".into(), state.into());
                }
                if let Some(binding) = &s.binding_json {
                    m.insert("binding".into(), binding.clone());
                }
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
        if !self.job_outputs.is_empty() {
            obj.insert(
                "job_outputs".into(),
                self.job_outputs
                    .iter()
                    .map(JobOutputInfo::to_json)
                    .collect::<Vec<_>>()
                    .into(),
            );
        }
        serde_json::Value::Object(obj)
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
        writeln!(f, "Total steps: {}", self.total_steps())?;
        let loops = self.loop_count();
        if loops > 0 {
            writeln!(f, "Total loops: {loops}")?;
        }
        if self.tasks_at_run_time {
            writeln!(
                f,
                "Total tasks: {} + (determined at run time)",
                self.total_tasks
            )?;
        } else {
            writeln!(f, "Total tasks: {}", self.total_tasks)?;
        }
        writeln!(f, "Total environments: {}", self.total_envs)?;
        writeln!(f)?;
        writeln!(f, "--- Steps in '{}' ---", self.name)?;
        writeln!(f)?;
        for (i, s) in self.step_summaries.iter().enumerate() {
            if let Some(info) = &s.loop_info {
                writeln!(f, "{}. '{}' ({})", i + 1, s.name, info.heading())?;
                info.write_details(f, "  ", true)?;
                writeln!(f)?;
                continue;
            }
            writeln!(f, "{}. '{}' ({})", i + 1, s.name, s.heading())?;
            for line in &s.binding_lines {
                writeln!(f, "  {line}")?;
            }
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
                writeln!(f, "  {} dependencies", s.deps.len())?;
            }
            if let Some(d) = &s.env_params_details {
                d.write(f, "  ")?;
            }
            write_env_params(f, s.env_params, "  ")?;
            writeln!(f)?;
        }
        if self.total_envs > 0 {
            writeln!(f)?;
            writeln!(f, "--- Environments in '{}' ---", self.name)?;
            for e in self.root_envs.iter().chain(&self.step_envs) {
                write!(f, "  - {}", e.heading())?;
                if let Some(d) = &e.description {
                    write!(f, "\n {d}")?;
                }
                writeln!(f)?;
            }
        }
        if !self.job_outputs.is_empty() {
            writeln!(f)?;
            writeln!(f, "--- Job outputs in '{}' ---", self.name)?;
            for o in &self.job_outputs {
                writeln!(f, "  - {}", o.line())?;
                if let Some(d) = &o.description {
                    writeln!(f, "    {d}")?;
                }
            }
        }
        Ok(())
    }
}

struct StepSummaryResult<'a> {
    job_name: String,
    step_name: String,
    total_tasks: Option<u64>,
    task_params: Vec<(String, String)>,
    envs: Vec<EnvInfo>,
    deps: Vec<String>,
    env_params: &'a [job::EnvironmentParameterValues],
    env_params_details: Option<EnvParamsDetails<'a>>,
    state: Option<&'static str>,
    binding_lines: Vec<String>,
    binding_json: Option<serde_json::Value>,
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
        if let Some(state) = self.state {
            obj.insert("state".into(), state.into());
        }
        if let Some(binding) = &self.binding_json {
            obj.insert("binding".into(), binding.clone());
        }
        obj.insert("total_parameters".into(), self.task_params.len().into());
        obj.insert("total_environments".into(), self.envs.len().into());
        if !self.deps.is_empty() {
            obj.insert(
                "dependencies".into(),
                serde_json::json!(self
                    .deps
                    .iter()
                    .map(|d| serde_json::json!({"step_name": d}))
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
        match (self.total_tasks, self.state) {
            (Some(n), Some("SKIPPED")) => writeln!(f, "Total tasks: {n} (SKIPPED)")?,
            (Some(n), _) => writeln!(f, "Total tasks: {n}")?,
            (None, _) => writeln!(f, "Total tasks: determined at run time")?,
        }
        for line in &self.binding_lines {
            writeln!(f, "{line}")?;
        }
        writeln!(f, "Total task parameters: {}", self.task_params.len())?;
        writeln!(f, "Total environments: {}", self.envs.len())?;
        if !self.deps.is_empty() {
            writeln!(f)?;
            writeln!(f, "Dependencies ({}):", self.deps.len())?;
            for d in &self.deps {
                writeln!(f, "- '{d}'")?;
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
                write!(f, "- {}", e.heading())?;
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
    /// `None` while the Step's Tasks are determined at run time.
    total_tasks: Option<u64>,
    task_params: Vec<(String, String)>,
    envs: Vec<String>,
    deps: Vec<String>,
    env_params: &'a [job::EnvironmentParameterValues],
    /// `Some` when the Job Template or an attached Environment Template
    /// lists `ENV_PARAMS`.
    env_params_details: Option<EnvParamsDetails<'a>>,
    /// The Step's state, for a template that lists `CONTROL_FLOW`.
    state: Option<&'static str>,
    /// What is known of a pending Step (`common::binding_lines`).
    binding_lines: Vec<String>,
    binding_json: Option<serde_json::Value>,
    /// For a loop, what the summary shows of it.
    loop_info: Option<LoopInfo>,
}

/// What the summary adds for a Step when the Job Template or an attached
/// Environment Template lists `ENV_PARAMS`: the Environments its Sessions
/// enter, the ones an `enableIf` disabled or an `exclusiveGroup`
/// superseded for it (Template Schemas §4 items 6 and 7), the ones it
/// declined (§3.2 item 3.2), its `required: false` entries that named
/// nothing (§3.2.1 item 2), its combined host requirements (§3.3.3), and
/// the requirements that resolved to nothing and were discarded (§3.3).
struct EnvParamsDetails<'a> {
    statuses: &'a job::StepEnvironmentStatuses,
    host_requirements: Option<&'a job::HostRequirements>,
    discarded: &'a [job::DiscardedHostRequirement],
    /// The Step Environments whose `enableIf` is not decided yet
    /// ([`undecided_step_envs`]).
    undecided_step_envs: Vec<(&'a str, bool)>,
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

/// The source of a Step's status item: its declaring document, or
/// `stepEnvironments` for the Step's own.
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
                .map(|s| named(&s.environment, status_source(s)))
                .chain(self.undecided_step_envs.iter().map(|(name, undecided)| {
                    let source = "stepEnvironments".to_string();
                    let (mut json, mut line) = named(name, source.clone());
                    if *undecided {
                        json["enable_if_undecided"] = true.into();
                        line = format!("{name} ({source}, if its enableIf is true)");
                    }
                    (json, line)
                })),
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
                None => format!("{kind} {} (Step)", d.name),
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

/// A Step's effective Environment parameter values (`ENV_PARAMS`), in the
/// order its Sessions enter the Environments, as `[{environment, document,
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

/// A loop in the summary (RFC 0013 §Iterations: a tool SHOULD show a loop's
/// bound and its body).
struct LoopInfo {
    name: String,
    description: Option<String>,
    state: &'static str,
    /// `while` or `until`.
    condition: &'static str,
    /// `maxIterations`, once known.
    max_iterations: Option<u32>,
    /// Whether the first `while` of every strand is false at Job creation.
    zero_iterations: bool,
    /// Each loop parameter's name and type, for a loop with a
    /// `parameterSpace` (RFC 0013 §Implementation Impact).
    parameters: Vec<(String, String)>,
    /// The number of strands, once known, for a loop with a
    /// `parameterSpace`.
    strands: Option<u64>,
    /// Each loop variable's name and type.
    variables: Vec<(String, String)>,
    outputs: Vec<LoopOutputInfo>,
    body: Vec<BodyStepInfo>,
    deps: Vec<String>,
    /// What is known of a pending loop (`common::loop_binding_lines`).
    binding_lines: Vec<String>,
    binding_json: Option<serde_json::Value>,
}

/// A loop output in the summary.
struct LoopOutputInfo {
    name: String,
    output_type: String,
    collect: &'static str,
    unit: Option<String>,
}

/// A body Step in the summary.
struct BodyStepInfo {
    name: String,
    task_params: Vec<(String, String)>,
    envs: Vec<EnvInfo>,
    deps: Vec<String>,
}

impl LoopInfo {
    /// The loop's Task count at Job creation: 0 when it is skipped or the
    /// first `while` of every strand is false, and `None` otherwise, since
    /// it is not known until the loop ends (RFC 0013 §Iterations).
    fn total_tasks(&self) -> Option<u64> {
        (self.state == "SKIPPED" || self.zero_iterations).then_some(0)
    }

    /// The parenthesized part of the loop's line in the human-readable
    /// summary.
    fn heading(&self) -> String {
        match self.state {
            "SKIPPED" => "loop; SKIPPED, 0 total Tasks".to_string(),
            "PENDING_INPUTS" => "loop; pending inputs; Tasks determined at run time".to_string(),
            _ if self.zero_iterations => "loop; 0 iterations, 0 total Tasks".to_string(),
            _ => "loop; Tasks determined at run time".to_string(),
        }
    }

    /// The loop's lines under its heading, each after `indent`, ending with
    /// its dependency count when `count_deps`.
    fn write_details(
        &self,
        f: &mut fmt::Formatter<'_>,
        indent: &str,
        count_deps: bool,
    ) -> fmt::Result {
        for line in &self.binding_lines {
            writeln!(f, "{indent}{line}")?;
        }
        writeln!(f, "{indent}Condition: {}", self.condition)?;
        if self.binding_lines.is_empty() {
            match self.max_iterations {
                Some(n) => writeln!(f, "{indent}maxIterations: {n}")?,
                None => writeln!(
                    f,
                    "{indent}maxIterations: not evaluated (the loop is skipped)"
                )?,
            }
        }
        if !self.parameters.is_empty() {
            writeln!(f, "{indent}Loop parameters (one strand per combination):")?;
            for (name, ty) in &self.parameters {
                writeln!(f, "{indent}  - {name} ({ty})")?;
            }
            if self.binding_lines.is_empty() {
                match self.strands {
                    Some(n) => writeln!(f, "{indent}Strands: {n}")?,
                    None => writeln!(f, "{indent}Strands: not evaluated (the loop is skipped)")?,
                }
            }
        }
        if !self.variables.is_empty() {
            writeln!(f, "{indent}Loop variables:")?;
            for (name, ty) in &self.variables {
                writeln!(f, "{indent}  - {name} ({ty})")?;
            }
        }
        if !self.outputs.is_empty() {
            writeln!(f, "{indent}Loop outputs:")?;
            for o in &self.outputs {
                match &o.unit {
                    Some(unit) => writeln!(
                        f,
                        "{indent}  - {} ({}, {}, {unit})",
                        o.name, o.output_type, o.collect
                    )?,
                    None => writeln!(
                        f,
                        "{indent}  - {} ({}, {})",
                        o.name, o.output_type, o.collect
                    )?,
                }
            }
        }
        writeln!(
            f,
            "{indent}Body Steps (Tasks determined at run time in each iteration):"
        )?;
        for b in &self.body {
            writeln!(f, "{indent}  - '{}'", b.name)?;
            if !b.task_params.is_empty() {
                writeln!(f, "{indent}    Task parameters:")?;
                for (name, tp) in &b.task_params {
                    writeln!(f, "{indent}      - {name} ({tp})")?;
                }
            }
            if !b.envs.is_empty() {
                writeln!(f, "{indent}    {} environments", b.envs.len())?;
            }
            if !b.deps.is_empty() {
                writeln!(f, "{indent}    {} dependencies", b.deps.len())?;
            }
        }
        if count_deps && !self.deps.is_empty() {
            writeln!(f, "{indent}{} dependencies", self.deps.len())?;
        }
        Ok(())
    }

    fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), self.name.clone().into());
        m.insert("kind".into(), "loop".into());
        if let Some(d) = &self.description {
            m.insert("description".into(), d.clone().into());
        }
        m.insert("total_tasks".into(), self.total_tasks().into());
        m.insert("state".into(), self.state.into());
        if let Some(binding) = &self.binding_json {
            m.insert("binding".into(), binding.clone());
        }
        m.insert("condition".into(), self.condition.into());
        if let Some(n) = self.max_iterations {
            m.insert("max_iterations".into(), n.into());
        }
        if !self.parameters.is_empty() {
            m.insert(
                "loop_parameters".into(),
                serde_json::json!(self
                    .parameters
                    .iter()
                    .map(|(n, t)| serde_json::json!({"name": n, "type": t}))
                    .collect::<Vec<_>>()),
            );
            if let Some(n) = self.strands {
                m.insert("strands".into(), n.into());
            }
        }
        if !self.variables.is_empty() {
            m.insert(
                "variables".into(),
                serde_json::json!(self
                    .variables
                    .iter()
                    .map(|(n, t)| serde_json::json!({"name": n, "type": t}))
                    .collect::<Vec<_>>()),
            );
        }
        if !self.outputs.is_empty() {
            m.insert(
                "outputs".into(),
                serde_json::json!(self
                    .outputs
                    .iter()
                    .map(|o| {
                        let mut v = serde_json::json!({
                            "name": o.name, "type": o.output_type, "collect": o.collect,
                        });
                        if let Some(unit) = &o.unit {
                            v["unit"] = unit.clone().into();
                        }
                        v
                    })
                    .collect::<Vec<_>>()),
            );
        }
        m.insert(
            "body".into(),
            serde_json::json!(self
                .body
                .iter()
                .map(|b| {
                    let mut v = serde_json::Map::new();
                    v.insert("name".into(), b.name.clone().into());
                    if !b.task_params.is_empty() {
                        v.insert(
                            "parameter_definitions".into(),
                            serde_json::json!(b
                                .task_params
                                .iter()
                                .map(|(n, t)| serde_json::json!({"name": n, "type": t}))
                                .collect::<Vec<_>>()),
                        );
                    }
                    if !b.envs.is_empty() {
                        v.insert("environments".into(), b.envs.len().into());
                    }
                    if !b.deps.is_empty() {
                        v.insert("dependencies".into(), b.deps.len().into());
                    }
                    serde_json::Value::Object(v)
                })
                .collect::<Vec<_>>()),
        );
        if !self.deps.is_empty() {
            m.insert("dependencies".into(), self.deps.len().into());
        }
        serde_json::Value::Object(m)
    }
}

/// `openjd summary --step <loop>`.
struct LoopSummaryResult {
    job_name: String,
    info: LoopInfo,
}

impl CliResult for LoopSummaryResult {
    fn to_json_value(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert("status".into(), "success".into());
        obj.insert(
            "message".into(),
            format!(
                "Summary for loop '{}' in Job '{}'",
                self.info.name, self.job_name
            )
            .into(),
        );
        obj.insert("job_name".into(), self.job_name.clone().into());
        obj.insert("step_name".into(), self.info.name.clone().into());
        if let serde_json::Value::Object(m) = self.info.to_json() {
            for (k, v) in m {
                if k != "name" {
                    obj.insert(k, v);
                }
            }
        }
        if !self.info.deps.is_empty() {
            obj.insert(
                "dependencies".into(),
                serde_json::json!(self
                    .info
                    .deps
                    .iter()
                    .map(|d| serde_json::json!({"step_name": d}))
                    .collect::<Vec<_>>()),
            );
        }
        serde_json::Value::Object(obj)
    }
}

impl fmt::Display for LoopSummaryResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f)?;
        writeln!(
            f,
            "--- Summary for loop '{}' in Job '{}' ---",
            self.info.name, self.job_name
        )?;
        writeln!(f)?;
        writeln!(f, "State: {} ({})", self.info.state, self.info.heading())?;
        // The dependencies are listed by name below.
        self.info.write_details(f, "", false)?;
        if !self.info.deps.is_empty() {
            writeln!(f)?;
            writeln!(f, "Dependencies ({}):", self.info.deps.len())?;
            for d in &self.info.deps {
                writeln!(f, "- '{d}'")?;
            }
        }
        Ok(())
    }
}

impl StepInfo<'_> {
    /// The parenthesized part of the Step's line in the human-readable
    /// summary.
    fn heading(&self) -> String {
        match (self.state, self.total_tasks) {
            (Some("SKIPPED"), _) => "SKIPPED, 0 total Tasks".to_string(),
            (Some("PENDING_INPUTS"), Some(n)) => format!("{n} total Tasks; pending inputs"),
            (Some("PENDING_INPUTS"), None) => {
                "pending inputs; Tasks determined at run time".to_string()
            }
            (_, n) => format!("{} total Tasks", n.unwrap_or(0)),
        }
    }
}

/// A job output in the summary.
struct JobOutputInfo {
    name: String,
    output_type: String,
    unit: Option<String>,
    description: Option<String>,
    /// Its value, when `create_job` evaluated it.
    value: Option<job::JobOutputValue>,
    /// The `Steps.*` symbols it waits on that are not concrete yet.
    waits_on: Vec<String>,
}

impl JobOutputInfo {
    /// `Name (TYPE, unit): value`, or `...: pending; waits for <symbols>`.
    fn line(&self) -> String {
        let kind = match &self.unit {
            Some(unit) => format!("{}, {unit}", self.output_type),
            None => self.output_type.clone(),
        };
        let value = match &self.value {
            Some(job::JobOutputValue::Value(v)) => crate::common::display_value(v),
            Some(job::JobOutputValue::Null) => "null (no value)".to_string(),
            None => format!("pending; waits for {}", self.waits_on.join(", ")),
        };
        format!("{} ({kind}): {value}", self.name)
    }

    fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), self.name.clone().into());
        m.insert("type".into(), self.output_type.clone().into());
        if let Some(unit) = &self.unit {
            m.insert("unit".into(), unit.clone().into());
        }
        if let Some(d) = &self.description {
            m.insert("description".into(), d.clone().into());
        }
        match &self.value {
            Some(job::JobOutputValue::Value(v)) => {
                m.insert("state".into(), "VALUE".into());
                m.insert("value".into(), crate::common::expr_value_to_json(v));
            }
            Some(job::JobOutputValue::Null) => {
                m.insert("state".into(), "NULL".into());
            }
            None => {
                m.insert("state".into(), "PENDING".into());
                m.insert("waits_on".into(), self.waits_on.clone().into());
            }
        }
        serde_json::Value::Object(m)
    }
}

struct ParamInfo {
    name: String,
    description: Option<String>,
    param_type: String,
    value: String,
}

#[derive(Clone)]
struct EnvInfo {
    name: String,
    description: Option<String>,
    parent: String,
    /// The loop of a body Step's Step Environment.
    parent_loop: Option<String>,
}

impl EnvInfo {
    /// `Name (from 'Parent')`.
    fn heading(&self) -> String {
        if let Some(l) = &self.parent_loop {
            format!(
                "{} (from body Step '{}' of loop '{l}')",
                self.name, self.parent
            )
        } else {
            format!("{} (from '{}')", self.name, self.parent)
        }
    }

    fn to_json(&self) -> serde_json::Value {
        // Only root Environments are listed in JSON, so `parent_loop` is
        // never set here.
        serde_json::json!({"name": self.name, "parent": self.parent})
    }
}
