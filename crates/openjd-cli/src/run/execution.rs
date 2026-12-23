// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Execution phases for the `openjd run` command.

use super::simulator::{Begin, IterationEnd, LoopBegin, Node, Simulator, Slot};
use super::*;

pub(super) async fn execute(args: RunArgs) -> Result<(), RunError> {
    if args.verbose {
        log::set_max_level(log::LevelFilter::Debug);
    }

    let started_at = Instant::now();
    let _ = crate::SESSION_START.set(started_at);
    let _ = crate::TIMESTAMP_FORMAT.set(args.timestamp_format.clone());

    let (prepared, job) = prepare_run(&args)?;
    // Job creation has checked the RFC 0008 single-layer rule over every
    // Step's Environment set, attached Environments included; with
    // CONTROL_FLOW, step input binding checks it for a Step whose
    // Environments are decided later.
    let selection = prepare_selection(&args, &job, &prepared.job_template)?;
    let mut sim = prepare_simulator(&args, &prepared, job, &selection)?;

    let cancel_token = CancellationToken::new();
    let session = create_session(&args, &prepared, cancel_token.clone())?;
    let interrupted = install_signal_handler(cancel_token);
    let mut ctx = RunContext {
        session,
        entered_envs: Vec::new(),
        interrupted,
        started_at,
        tasks_run: 0,
        session_failed: false,
        failed_environment: None,
        failures: SessionFailures::default(),
        preserved_dir: None,
        control_flow: sim.control_flow(),
    };

    println!("{}\tSession start", ctx.timestamp());
    println!("{}\tRunning job '{}'", ctx.timestamp(), prepared.job_name);
    let execution_result = run_workload(&mut ctx, &args, &prepared, &mut sim, &selection).await;

    // Once a Session exists, errors must not bypass environment cleanup.
    ctx.exit_environments_down_to(0).await;
    ctx.record_interruption();
    if let Err(e) = execution_result {
        ctx.end_session(args.preserve);
        ctx.print_preserved_dir();
        return Err(e);
    }

    report_result(&mut ctx, &args, &prepared, &sim);
    if ctx.session_failed {
        std::process::exit(1);
    }
    Ok(())
}

/// The run's inputs, and its Job, which the simulator takes, so that the run
/// holds one copy of it (a loop's `initial` values can be large).
fn prepare_run(args: &RunArgs) -> Result<(PreparedRun, Job), RunError> {
    let path = &args.path;
    let content = crate::common::read_input_file(path)?;
    let template_value = parse::document_string_to_object(
        &content,
        crate::common::document_type(path),
        &crate::common::caller_limits(),
    )?;
    let exts = crate::common::parse_extensions(&args.extensions)?;
    let supported_exts: Vec<&str> = exts.iter().map(String::as_str).collect();
    let job_template = parse::decode_job_template(
        template_value,
        Some(&supported_exts),
        &crate::common::caller_limits(),
    )?;

    let env_templates =
        crate::common::read_environment_templates(&args.environments, &supported_exts)?;

    let input_values = parse_cli_parameters(
        &args.parameters,
        &crate::run::float_parameter_names(&job_template, &env_templates),
    )?;
    let path_rules = load_path_mapping_rules(&args.path_mapping_rules)?;
    let canonical_path = std::fs::canonicalize(path)?;
    let job_template_dir = strip_extended_prefix(
        canonical_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new(".")),
    );
    let current_working_dir = strip_extended_prefix(&std::env::current_dir()?);
    // Attach the --environment templates, in the order given (Template
    // Schemas §3.2.1): job creation resolves `environment:` entries that
    // name no Job Environment, fixes each Step's Environment set, and
    // computes every Step's values for the attached Environments it
    // enters. The combined Job lists the attached Environments first, so a
    // Session enters them first. Preprocessing takes the same attachments,
    // so both name each document alike.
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
    )
    // A job parameter value that is missing or invalid: the template's help
    // text lists the parameters and how to give them.
    .map_err(|e| format!("{e}\n\n{}", crate::help::format_help(&job_template, path)))?;

    // Derive the profile and context from the template itself —
    // `create_job` requires the context's revision/extensions to cover
    // the template's — and carry the CLI's caller limits so job
    // creation enforces the same caps the decode ran under.
    let revision_profile = job_template.profile();
    let revision_ctx = crate::common::submission_context(&job_template);

    // An error here is not followed by the help text: the parameter values
    // were accepted above, so it is about something the help does not
    // describe.
    let created = openjd_model::create_job(&job_template, &attached, &param_values, &revision_ctx)?;
    let environment_documents = created
        .job_environment_documents
        .clone()
        .unwrap_or_else(|| {
            vec![
                openjd_model::job::Document::JobTemplate;
                created.job_environments.iter().flatten().count()
            ]
        });

    Ok((
        PreparedRun {
            job_template,
            validation_ctx: revision_ctx,
            job_name: created.name.clone(),
            environment_documents,
            param_values,
            path_rules,
            revision_profile,
        },
        created,
    ))
}

fn prepare_selection(
    args: &RunArgs,
    job: &Job,
    job_template: &openjd_model::template::JobTemplate,
) -> Result<RunSelection, RunError> {
    // The top-level entries, Steps and loops, by name.
    let entry = |name: &str| {
        job.steps
            .iter()
            .position(|step| step.name == name)
            .map(Node::Step)
            .or_else(|| {
                job.loops
                    .iter()
                    .position(|l| l.name == name)
                    .map(Node::Loop)
            })
    };
    // In template order.
    let graph = StepDependencyGraph::new(job)?;
    let entry_names: Vec<&str> = (0..graph.node_count())
        .filter_map(|n| graph.node(n))
        .map(|n| n.name.as_str())
        .collect();
    let selected = if let Some(step_name) = &args.step {
        match entry(step_name) {
            Some(node) => Some(node),
            None => {
                // RFC 0013 §Implementation Impact: a body Step runs only
                // within its loop's iterations.
                if let Some(l) = job
                    .loops
                    .iter()
                    .find(|l| l.body.iter().any(|b| b == step_name))
                {
                    return Err(format!(
                        "Step '{step_name}' is a body Step of loop '{}', so it runs only within the loop's iterations. Use --step {} to run the whole loop.",
                        l.name, l.name
                    )
                    .into());
                }
                return Err(format!(
                    "No Step with name '{}' is defined in the given Job Template.",
                    step_name
                )
                .into());
            }
        }
    } else if entry_names.len() == 1 {
        Some(if job.steps.len() == 1 {
            Node::Step(0)
        } else {
            Node::Loop(0)
        })
    } else {
        if !args.task_params.is_empty() || args.tasks.is_some() {
            return Err(format!(
                "Providing task parameters requires a specified step or a job with a single step.\n{} steps: {:?}.",
                entry_names.len(),
                entry_names
            )
            .into());
        }
        None
    };

    let option = if args.task_params.is_empty() {
        "--tasks"
    } else {
        "--task-param"
    };
    if let Some(Node::Loop(li)) = selected {
        // RFC 0013 §Implementation Impact: a loop has no Task parameters or
        // Tasks of its own.
        let name = &job.loops[li].name;
        if !args.task_params.is_empty() || args.tasks.is_some() {
            return Err(if job.loops[li].has_parameter_space {
                // Its parameterSpace's combinations are strands, not Tasks
                // (RFC 0013 §Implementation Impact: a loop parameter selects
                // a strand, not a Task).
                format!(
                    "Loop '{name}' has no Tasks of its own: the combinations of its parameterSpace are strands, not Tasks; {option} cannot be used."
                )
            } else {
                format!(
                    "Loop '{name}' has no Task parameters or Tasks of its own; {option} cannot be used."
                )
            }
            .into());
        }
        if args.step.is_some() && args.maximum_tasks.is_some() {
            return Err(format!(
                "Loop '{name}' has no Tasks of its own; --maximum-tasks cannot be used with --step naming a loop. Without --step, --maximum-tasks applies to each body Step instance."
            )
            .into());
        }
    }

    let explicit_task_params = if !args.task_params.is_empty() {
        Some(vec![parse_task_params(&args.task_params)?])
    } else if let Some(tasks_arg) = &args.tasks {
        Some(parse_tasks_arg(tasks_arg)?)
    } else {
        None
    };
    if explicit_task_params.is_some() {
        let Some(Node::Step(selected_idx)) = selected else {
            return Err(
                "Providing task parameters requires a specified step or a job with a single step."
                    .into(),
            );
        };
        let selected = &job.steps[selected_idx];
        if matches!(selected.binding, openjd_model::job::StepBinding::Skipped) {
            return Err(format!(
                "Step '{}' is skipped by its enableIf; {option} cannot be used.",
                selected.name
            )
            .into());
        }
        // Whether the Step has a parameterSpace is fixed by the template,
        // even for a Step pending inputs, whose space is not materialized.
        let has_space = job_template
            .top_level_steps()
            .nth(selected_idx)
            .map_or(selected.parameter_space.is_some(), |t| {
                t.parameter_space.is_some()
            });
        if !has_space {
            return Err(no_parameter_space(&selected.name, option).into());
        }
    }
    let to_run = match selected {
        Some(node) if args.run_dependencies => resolve_step_dependencies(job, node),
        Some(node) => vec![node],
        None => graph
            .topo_sorted()?
            .into_iter()
            .map(|i| {
                let n = graph.node(i).expect("a node of the graph");
                match n.kind {
                    openjd_model::step_dependency_graph::StepNodeKind::Step => {
                        Node::Step(n.step_index)
                    }
                    openjd_model::step_dependency_graph::StepNodeKind::Loop => {
                        Node::Loop(n.step_index)
                    }
                }
            })
            .collect(),
    };

    Ok(RunSelection {
        selected,
        explicit_task_params,
        to_run,
    })
}

fn no_parameter_space(step: &str, option: &str) -> String {
    format!("Step '{step}' does not define a parameterSpace; {option} cannot be used.")
}

/// The scheduler simulator for the run, with the `--step-inputs` values given
/// to a Step run alone, and every `Steps.*` value it reads checked to be
/// concrete before the Session starts.
fn prepare_simulator(
    args: &RunArgs,
    prepared: &PreparedRun,
    job: Job,
    selection: &RunSelection,
) -> Result<Simulator, RunError> {
    let alone = selection.selected.filter(|_| !args.run_dependencies);
    let step_inputs = match (&args.step_inputs, alone) {
        (None, _) => None,
        (Some(arg), Some(_)) => Some(parse_step_inputs(arg)?),
        (Some(_), None) => return Err(
            "--step-inputs requires --step (or a Job with one Step or loop) without --run-dependencies."
                .into(),
        ),
    };
    let mut sim = Simulator::new(
        prepared.job_template.clone(),
        prepared.param_values.clone(),
        prepared.validation_ctx.clone(),
        job,
        &selection.to_run,
    )?;
    if let Some(target) = alone {
        sim.give_step_inputs(target, step_inputs.as_ref())?;
    }
    Ok(sim)
}

fn create_session(
    args: &RunArgs,
    prepared: &PreparedRun,
    cancel_token: CancellationToken,
) -> Result<Session, RunError> {
    let session_config = openjd_sessions::session::SessionConfig {
        session_id: format!("cli-{}", std::process::id()),
        job_parameter_values: prepared.param_values.clone(),
        path_mapping_rules: (!prepared.path_rules.is_empty()).then(|| prepared.path_rules.clone()),
        retain_working_dir: args.preserve,
        callback: None,
        os_env_vars: None,
        session_root_directory: None,
        user: None,
        profile: Some(prepared.revision_profile.clone()),
        cancel_token: Some(cancel_token),
        sticky_bit_policy: Default::default(),
        debug_collect_stdout: false,
        echo_openjd_directives: true,
        // `revision_profile` is the Job Template's own profile, so this is
        // whether the template lists CONTROL_FLOW.
        control_flow: prepared
            .revision_profile
            .has_extension(openjd_model::types::ModelExtension::ControlFlow),
        output_callback: None,
        // Run-time mirror of the CLI's caller-limits policy: derived from
        // the same `common::caller_limits()` value the decode/creation
        // stages use, so the two cannot drift.
        limits: openjd_sessions::SessionLimits::from(&crate::common::caller_limits()),
    };
    Session::with_config(session_config)
        .map_err(|e| format!("Failed to create session: {e}").into())
}

fn install_signal_handler(cancel_token: CancellationToken) -> Arc<AtomicBool> {
    let interrupted = Arc::new(AtomicBool::new(false));
    let handler_interrupted = interrupted.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigint =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                    .expect("failed to install SIGINT handler");
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("failed to install SIGTERM handler");
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(windows)]
        {
            // Ctrl+Break is the only console event another process can
            // target at this process group alone (CTRL_C_EVENT is
            // broadcast to every process on the console), so listening
            // for it gives worker tooling a graceful interruption channel.
            let mut ctrl_c =
                tokio::signal::windows::ctrl_c().expect("failed to install Ctrl+C handler");
            let mut ctrl_break =
                tokio::signal::windows::ctrl_break().expect("failed to install Ctrl+Break handler");
            tokio::select! {
                _ = ctrl_c.recv() => {}
                _ = ctrl_break.recv() => {}
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        handler_interrupted.store(true, Ordering::SeqCst);
        cancel_token.cancel();
    });
    interrupted
}

/// Run the selected Steps, in order, in the run's one Session. Before each
/// Step, move the Session's Job Environments to the ones the Step enters
/// ([`job_environment_targets`]): exit the entered ones, in the reverse of
/// the order the Session entered them, down to the longest prefix the Step
/// also enters with equal values ([`EnteredJobEnvironment::matches`]), then
/// enter the rest of the Step's in order (How Jobs Are Run, Environment Parameters). A Job
/// without `activation: ON_REQUEST`, Environment `enableIf`, disabled
/// `environment:` entries, or Environment parameter values gives every
/// Step the same targets, so the
/// Session enters each Job Environment once, as for a Job without
/// `ENV_PARAMS`.
async fn run_workload(
    ctx: &mut RunContext,
    args: &RunArgs,
    prepared: &PreparedRun,
    sim: &mut Simulator,
    selection: &RunSelection,
) -> Result<(), RunError> {
    sim.report_initial();
    // `--step-inputs` values can bind the Step run alone, and a job output
    // can read them.
    if sim.settle()? {
        ctx.session_failed = true;
    }
    for &node in &selection.to_run {
        if ctx.is_stopping() {
            break;
        }
        match node {
            Node::Step(step_idx) => {
                let explicit = selection
                    .explicit_task_params
                    .as_deref()
                    .filter(|_| selection.selected == Some(node));
                match sim.begin_step(step_idx, explicit.is_some())? {
                    Begin::Failed => {
                        ctx.session_failed = true;
                        break;
                    }
                    Begin::NotRun => {}
                    Begin::Run(step) if runs_no_tasks(sim, &step, explicit) => {
                        finish_without_tasks(ctx, sim, &step.name, Slot::Top(step_idx))?;
                    }
                    Begin::Run(step) => {
                        let slot = Slot::Top(step_idx);
                        let entered = run_bound_step(
                            ctx, args, prepared, sim, &step, &step.name, slot, explicit,
                        )
                        .await?;
                        if !entered {
                            break;
                        }
                    }
                }
            }
            Node::Loop(li) => match sim.begin_loop(li)? {
                LoopBegin::Failed => {
                    ctx.session_failed = true;
                    break;
                }
                LoopBegin::NotRun => {}
                LoopBegin::Run => {
                    run_loop(ctx, args, prepared, sim, li).await?;
                    sim.end_loop(li);
                }
            },
        }
        if !ctx.is_stopping() && sim.settle()? {
            ctx.session_failed = true;
        }
    }
    sim.block_unreachable(ctx.interrupted.load(Ordering::SeqCst));
    Ok(())
}

/// The Job Environments of the combined Job (the attached ones, then the
/// Job Template's own) that `step` enters ([`Step::enters_job_environment`],
/// Template Schemas §4 item 4 `activation`, item 6 `enableIf`, and item 7
/// `exclusiveGroup`), in Job
/// order, each with the Step's Environment parameter values for it, if any.
fn job_environment_targets<'a>(
    job_environments: &'a [Environment],
    environment_documents: &'a [Document],
    step: &'a Step,
) -> Vec<JobEnvironmentTarget<'a>> {
    job_environments
        .iter()
        .zip(environment_documents)
        .enumerate()
        .filter(|(_, (env, document))| step.enters_job_environment(document, &env.name))
        .map(
            |(job_environment_index, (env, document))| JobEnvironmentTarget {
                job_environment_index,
                env,
                // Keyed by (document, name): an attached Environment may share
                // its name with a Job Environment (§3.2.1 item 4).
                values: step.environment_parameters_for(document, &env.name),
                // An Environment Template has not opted in to CONTROL_FLOW, so a
                // directive in its actions is ordinary output.
                origin: if matches!(document, openjd_model::job::Document::JobTemplate) {
                    EnvironmentOrigin::JobTemplate
                } else {
                    EnvironmentOrigin::EnvironmentTemplate
                },
            },
        )
        .collect()
}

/// Run bound Step `step` (`name` in the log) in `slot`: move the Session to
/// its Job Environments, run it ([`execute_step`]), and record how it
/// finished. Returns `false` when the move failed an Environment action or
/// was interrupted, and the Step's `onFailure` did not catch it: the Step
/// has then failed without running. A Step whose `onFailure` is `CONTINUE`
/// catches an Environment that fails to enter, which fails each of its Tasks
/// (RFC 0011 §Continuing after Task failures item 2), and then succeeds.
#[allow(clippy::too_many_arguments)]
async fn run_bound_step(
    ctx: &mut RunContext,
    args: &RunArgs,
    prepared: &PreparedRun,
    sim: &mut Simulator,
    step: &Step,
    name: &str,
    slot: Slot,
    explicit: Option<&[HashMap<String, String>]>,
) -> Result<bool, RunError> {
    // The Job Environments do not change while the Job runs; a copy lets
    // the simulator record the Step's progress while they are entered.
    let job_environments = sim.job.job_environments.clone().unwrap_or_default();
    let targets = job_environment_targets(&job_environments, &prepared.environment_documents, step);
    ctx.move_to_job_environments(&targets).await;
    if ctx.is_stopping() {
        if ctx.catches_failure(step) {
            println!("{}\tRunning step '{name}'", ctx.timestamp());
            if fail_every_task(ctx, name).await {
                let ran_all = runs_every_task(ctx, args, step, explicit)?;
                sim.finish_step(slot, false, ran_all)?;
                return Ok(true);
            }
        }
        ctx.record_failure_reason(sim, slot);
        sim.finish_step(slot, true, false)?;
        return Ok(false);
    }
    let ran_all = execute_step(ctx, args, step, name, slot, explicit, sim, &targets).await?;
    ctx.record_failure_reason(sim, slot);
    sim.finish_step(slot, ctx.session_failed, ran_all)?;
    Ok(true)
}

/// Whether this run would have run every Task of `step`, none of which has
/// run: an Environment failed to enter before its first Task, so each Task
/// the run was to run has failed, and the Step is complete only if those
/// are all of its Tasks. As for a run whose Tasks run, that is not so after
/// `--maximum-tasks` leaves some, or for Tasks given with `--tasks` or
/// `--task-param` that are not known to be every Task
/// ([`explicit_tasks_complete`]). The given Tasks are checked as when they
/// run.
fn runs_every_task(
    ctx: &RunContext,
    args: &RunArgs,
    step: &Step,
    explicit: Option<&[HashMap<String, String>]>,
) -> Result<bool, RunError> {
    let Some(space) = &step.parameter_space else {
        // Preflight refuses Tasks given for a Step without a parameterSpace
        // (prepare_selection), so none reach here.
        if explicit.is_some() {
            return Err(format!(
                "internal error: Tasks were given for Step '{}', which has no parameterSpace",
                step.name
            )
            .into());
        }
        return Ok(true);
    };
    let mut iter = openjd_model::StepParameterSpaceIterator::new(space)?;
    if let Some(sets) = explicit {
        let typed = typed_task_sets(sets, space, &iter)?;
        return Ok(explicit_tasks_complete(ctx, step, space, &iter, &typed));
    }
    let maximum_tasks = args.maximum_tasks.unwrap_or(-1);
    Ok(covers_the_rest(
        ctx,
        step,
        maximum_tasks,
        maximum_tasks,
        &mut iter,
    ))
}

/// The most Actions of an adaptively chunked space [`covers_the_rest`]
/// walks to count them, about 0.1 s of walking.
const ADAPTIVE_WALK_CAP: u64 = 1_000_000;

/// Whether the Actions of `iter` that a run with `--maximum-tasks`
/// `maximum_tasks` (`-1`, or any value not above 0, for all) still had
/// `budget` of are all of them, for Step `step`. Nothing is walked without
/// a maximum, nor for a space whose remaining count is known. An
/// adaptively chunked space has no count, so its Actions are walked,
/// without running them, up to `budget` or [`ADAPTIVE_WALK_CAP`], whichever
/// is fewer: past the cap the run does not decide, says so, and takes the
/// Step as not having run all of its Tasks.
fn covers_the_rest(
    ctx: &RunContext,
    step: &Step,
    maximum_tasks: i64,
    budget: i64,
    iter: &mut openjd_model::StepParameterSpaceIterator,
) -> bool {
    if maximum_tasks <= 0 {
        return true;
    }
    let budget = u64::try_from(budget.max(0)).unwrap_or(0);
    if !iter.chunks_adaptive() {
        // Exact whenever it fits a usize; a larger count is more than any
        // budget.
        let remaining = match iter.size_hint() {
            (n, Some(m)) if n == m => n as u64,
            _ => u64::MAX,
        };
        return remaining <= budget;
    }
    let cap = budget.min(ADAPTIVE_WALK_CAP);
    let walked = iter
        .by_ref()
        .take(usize::try_from(cap).unwrap_or(usize::MAX))
        .count() as u64;
    if walked < cap || iter.next().is_none() {
        return true;
    }
    if cap < budget {
        println!(
            "{}\tStep '{}' is not known to have run all of its Tasks: after its Environment failed to enter, openjd run counted at least {} Actions of its adaptive chunks left, its limit for counting them, and does not decide whether --maximum-tasks {maximum_tasks} covers them",
            ctx.timestamp(),
            step.name,
            cap + 1
        );
    }
    false
}

/// The option that gives this run's Tasks: `--task-param` or `--tasks`.
fn given_tasks_option(args: &RunArgs) -> &'static str {
    if args.task_params.is_empty() {
        "--tasks"
    } else {
        "--task-param"
    }
}

/// Say that the Session failed to enter an Environment for Step `name`,
/// whose `onFailure` is `CONTINUE`, so each of its Tasks that has not run
/// fails and the failure is caught, and end the Session's work
/// ([`RunContext::end_caught_session`]). Returns whether that succeeded.
async fn fail_every_task(ctx: &mut RunContext, name: &str) -> bool {
    println!(
        "{}\tStep '{name}': an Environment failed to enter, so each of its Tasks that has not run \
         fails; its onFailure is CONTINUE",
        ctx.timestamp()
    );
    ctx.end_caught_session().await
}

/// Before the next Task of Step `step` (`name` in the log), whose
/// `onFailure` caught an earlier Task's failure and ended that Session's
/// work: enter its Job Environments `job_targets` and its Step Environments
/// again, as a new Session does.
async fn resume_after_caught_failure(
    ctx: &mut RunContext,
    step: &Step,
    name: &str,
    job_targets: &[JobEnvironmentTarget<'_>],
) -> Resume {
    ctx.move_to_job_environments(job_targets).await;
    if !ctx.is_stopping() {
        enter_step_environments(ctx, step).await;
    }
    if !ctx.is_stopping() {
        return Resume::Continue;
    }
    if ctx.catches_failure(step) && fail_every_task(ctx, name).await {
        return Resume::RestFailed;
    }
    Resume::Stopped
}

/// What [`resume_after_caught_failure`] did.
enum Resume {
    /// The Environments are entered: run the next Task.
    Continue,
    /// An Environment failed to enter, which fails each Task not yet run;
    /// the Step's `onFailure` caught it.
    RestFailed,
    /// The run failed or was interrupted.
    Stopped,
}

/// After a Task of Step `step` (`name` in the log) failed: whether its
/// `onFailure` caught the failure, in which case it is said and the
/// Session's work is ended ([`RunContext::end_caught_session`]), so its
/// Environments must be entered again before its next Task. `None` when the
/// run is to stop: the failure was not caught, or ending the Session's work
/// failed.
async fn catch_task_failure(ctx: &mut RunContext, step: &Step, name: &str) -> Option<()> {
    if !ctx.catches_failure(step) {
        return None;
    }
    println!(
        "{}\tTask failed; Step '{name}' continues with its other Tasks: its onFailure is CONTINUE",
        ctx.timestamp()
    );
    ctx.end_caught_session().await.then_some(())
}

/// Enter `step`'s Step Environments in order, stopping at the first that
/// fails or at an interruption.
async fn enter_step_environments(ctx: &mut RunContext, step: &Step) {
    if let Some(step_envs) = &step.step_environments {
        // In a `CONTROL_FLOW` run a Step Environment's own table is empty:
        // job creation writes none, and binding writes the Step's inputs
        // only into the Step's table. Its Step Environments are entered with
        // the Step's table, one copy shared between them. Otherwise each is
        // entered with its own table, which job creation writes from the
        // Step's scope.
        let table = ctx
            .control_flow
            .then(|| std::rc::Rc::new(step.resolved_symtab.clone()));
        for env in step_envs {
            if ctx.is_stopping() {
                break;
            }
            let symtab = match &table {
                Some(table) => table.clone(),
                None => std::rc::Rc::new(env.resolved_symtab.clone()),
            };
            ctx.enter_environment(
                env,
                &env.name,
                symtab,
                None,
                EnvironmentOrigin::JobTemplate,
                &step.path_inputs,
            )
            .await;
        }
    }
}

/// Run the iterations of loop `li`, one after another (RFC 0013
/// §Iterations, plan L8): start each, run its body Step instances in body
/// dependency order through the same path as a top-level Step, and evaluate
/// its boundary, until the loop succeeds, fails, or is blocked by an
/// incomplete instance.
async fn run_loop(
    ctx: &mut RunContext,
    args: &RunArgs,
    prepared: &PreparedRun,
    sim: &mut Simulator,
    li: usize,
) -> Result<(), RunError> {
    println!(
        "{}\tRunning loop '{}'",
        ctx.timestamp(),
        sim.job.loops[li].name
    );
    let order = sim.body_order(li)?;
    loop {
        if ctx.is_stopping() {
            sim.stop_loop(li, "the run stopped before its iteration completed");
            return Ok(());
        }
        let started = match sim.start_next_iteration(li)? {
            None => sim.settle_iteration()?,
            end => end,
        };
        match started {
            None => {}
            Some(IterationEnd::Failed) => {
                ctx.session_failed = true;
                return Ok(());
            }
            Some(_) => return Ok(()),
        }
        for &j in &order {
            if ctx.is_stopping() || !sim.is_running(li) {
                break;
            }
            let step = match sim.begin_instance(j)? {
                Begin::NotRun => continue,
                Begin::Failed => {
                    ctx.session_failed = true;
                    return Ok(());
                }
                Begin::Run(step) => step,
            };
            let slot = Slot::Body(j);
            let name = sim.instance_name(j);
            if runs_no_tasks(sim, &step, None) {
                finish_without_tasks(ctx, sim, &name, slot)?;
                match sim.settle_iteration()? {
                    None => {}
                    Some(IterationEnd::Failed) => {
                        ctx.session_failed = true;
                        return Ok(());
                    }
                    Some(_) => return Ok(()),
                }
                continue;
            }
            // Step input binding has checked the RFC 0008 single-layer rule
            // for the instance (RFC 0011 `<Environment>` item 6). A move
            // that fails an Environment action or is interrupted fails the
            // instance, as a top-level Step, and so its loop, unless the
            // instance's onFailure catches it.
            if !run_bound_step(ctx, args, prepared, sim, &step, &name, slot, None).await? {
                return Ok(());
            }
            if ctx.session_failed {
                return Ok(());
            }
            match sim.settle_iteration()? {
                None => {}
                Some(IterationEnd::Failed) => {
                    ctx.session_failed = true;
                    return Ok(());
                }
                Some(_) => return Ok(()),
            }
        }
        if !sim.is_running(li) {
            return Ok(());
        }
        if ctx.is_stopping() {
            sim.stop_loop(li, "the run stopped before its iteration completed");
            return Ok(());
        }
        match sim.end_iteration(li)? {
            IterationEnd::Continue => {}
            IterationEnd::Succeeded | IterationEnd::Blocked => return Ok(()),
            IterationEnd::Failed => {
                ctx.session_failed = true;
                return Ok(());
            }
        }
    }
}

/// Whether `step` has zero Tasks in a `CONTROL_FLOW` run and none are
/// given for it (`explicit`, the Tasks given with `--tasks` or
/// `--task-param`, is absent or empty; a given Task is checked against the
/// space and refused): it then succeeds without entering any Environment
/// (RFC 0011 §How a Step is bound item 4, §Empty parameter spaces). Without
/// `CONTROL_FLOW` the run enters its Environments as the base CLI does.
fn runs_no_tasks(
    sim: &Simulator,
    step: &Step,
    explicit: Option<&[HashMap<String, String>]>,
) -> bool {
    sim.control_flow() && explicit.is_none_or(<[_]>::is_empty) && step.tasks_known() == Some(0)
}

/// Finish `step` (`name` in the log), which has zero Tasks, as succeeded,
/// without entering its Environments.
fn finish_without_tasks(
    ctx: &RunContext,
    sim: &mut Simulator,
    name: &str,
    slot: Slot,
) -> Result<(), RunError> {
    println!("{}\tRunning step '{name}'", ctx.timestamp());
    println!("{}\tStep '{name}' has 0 tasks", ctx.timestamp());
    sim.finish_step(slot, false, true)
}

/// Run `step` (`name` in the log: `<Loop>[<N>].<Step>` for a body Step
/// instance): enter its enabled Step Environments, run its Tasks (those of
/// `explicit` when given), and exit them. Returns whether every one of its
/// Tasks ran. `job_targets` are the Job Environments the Session has
/// entered for it, which a Step whose `onFailure` is `CONTINUE` enters again
/// after a caught failure.
#[allow(clippy::too_many_arguments)]
async fn execute_step(
    ctx: &mut RunContext,
    args: &RunArgs,
    step: &Step,
    name: &str,
    slot: Slot,
    explicit: Option<&[HashMap<String, String>]>,
    sim: &mut Simulator,
    job_targets: &[JobEnvironmentTarget<'_>],
) -> Result<bool, RunError> {
    println!("{}\tRunning step '{name}'", ctx.timestamp());
    // A Step Environment whose enableIf is false is left out of the Step
    // (RFC 0011 `<Environment>` item 4); say so, since with CONTROL_FLOW
    // the decision may have been made only at step input binding.
    if sim.control_flow() {
        for disabled in sim.disabled_step_environments(&step.name, step) {
            println!(
                "{}\tStep Environment '{disabled}' is disabled by its enableIf; not entering it",
                ctx.timestamp()
            );
        }
    }
    let environment_baseline = ctx.entered_envs.len();
    enter_step_environments(ctx, step).await;

    let result = if ctx.session_failed {
        // A Step Environment failed to enter: each Task fails, which
        // onFailure: CONTINUE catches.
        if ctx.catches_failure(step) && fail_every_task(ctx, name).await {
            runs_every_task(ctx, args, step, explicit)
        } else {
            Ok(false)
        }
    } else {
        execute_step_tasks(ctx, args, step, name, slot, explicit, sim, job_targets).await
    };
    // This unwind happens before propagating task setup/runtime errors.
    ctx.exit_environments_down_to(environment_baseline).await;
    result
}

/// Run the Step's Tasks, returning whether every one of them ran (not so
/// after `--maximum-tasks`, or for Tasks given with `--tasks` or
/// `--task-param`). With `onFailure: CONTINUE`, a Task that fails is caught
/// and the Step goes on to its next Task ([`catch_task_failure`]).
#[allow(clippy::too_many_arguments)]
async fn execute_step_tasks(
    ctx: &mut RunContext,
    args: &RunArgs,
    step: &Step,
    name: &str,
    slot: Slot,
    explicit: Option<&[HashMap<String, String>]>,
    sim: &mut Simulator,
    job_targets: &[JobEnvironmentTarget<'_>],
) -> Result<bool, RunError> {
    let Some(parameter_space) = &step.parameter_space else {
        if explicit.is_some() {
            return Err(no_parameter_space(&step.name, given_tasks_option(args)).into());
        }
        ctx.print_banner("Running Task");
        let run = ctx.run_task(step, None).await?;
        if run.succeeded {
            sim.record_action(slot, None, None, run.outputs)?;
        } else {
            // Its only Task: nothing to enter again for.
            return Ok(catch_task_failure(ctx, step, name).await.is_some());
        }
        return Ok(true);
    };

    let mut iter = openjd_model::StepParameterSpaceIterator::new(parameter_space)?;
    if let Some(task_param_sets) = explicit {
        return execute_explicit_tasks(
            ctx,
            step,
            name,
            slot,
            parameter_space,
            task_param_sets,
            &iter,
            sim,
            job_targets,
        )
        .await;
    }
    // `iter.len()` is not the Task count of an adaptively chunked space.
    if step.tasks_known() == Some(0) {
        // Printed only for CONTROL_FLOW, so other templates' output is
        // unchanged.
        if sim.control_flow() {
            println!("{}\tStep '{name}' has 0 tasks", ctx.timestamp());
        }
        return Ok(true);
    }
    let maximum_tasks = args.maximum_tasks.unwrap_or(-1);
    execute_parameter_space_tasks(
        ctx,
        maximum_tasks,
        step,
        name,
        slot,
        &mut iter,
        sim,
        job_targets,
    )
    .await
}

/// Run the Tasks given with `--tasks` or `--task-param`, returning whether
/// they are known to be every Task of the Step ([`given_tasks_complete`]).
/// When that is not decided, a `CONTROL_FLOW` run says so, and the Step is
/// taken as not having run all of its Tasks.
#[allow(clippy::too_many_arguments)]
async fn execute_explicit_tasks(
    ctx: &mut RunContext,
    step: &Step,
    name: &str,
    slot: Slot,
    parameter_space: &openjd_model::job::StepParameterSpace,
    task_param_sets: &[HashMap<String, String>],
    iter: &openjd_model::StepParameterSpaceIterator,
    sim: &mut Simulator,
    job_targets: &[JobEnvironmentTarget<'_>],
) -> Result<bool, RunError> {
    let typed_sets = typed_task_sets(task_param_sets, parameter_space, iter)?;

    let mut ran = 0;
    let mut resume = false;
    for (params, values) in task_param_sets.iter().zip(&typed_sets) {
        if ctx.is_stopping() {
            break;
        }
        if std::mem::take(&mut resume) {
            match resume_after_caught_failure(ctx, step, name, job_targets).await {
                Resume::Continue => {}
                Resume::RestFailed => {
                    ran = typed_sets.len();
                    break;
                }
                Resume::Stopped => break,
            }
        }
        ran += 1;
        ctx.print_banner("Running Task");
        println!("{}\tParameter values:", ctx.timestamp());
        for (param, value) in params {
            println!("{}\t{param} = {value}", ctx.timestamp());
        }
        let run = ctx.run_task(step, Some(values)).await?;
        if run.succeeded {
            sim.record_action(slot, Some(values), None, run.outputs)?;
        } else {
            sim.record_failed_action(slot, Some(values), None)?;
            if catch_task_failure(ctx, step, name).await.is_some() {
                resume = true;
            }
        }
    }
    // Only a CONTROL_FLOW run gives a Step's outputs to its consumers and
    // job outputs, so without CONTROL_FLOW nothing is decided or printed.
    // Only the Tasks that ran count: a run that
    // stops early has not run the rest. A failed run fails the Step, so
    // whether its Tasks are all of them is moot.
    if !sim.control_flow() || ctx.session_failed {
        return Ok(false);
    }
    Ok(explicit_tasks_complete(
        ctx,
        step,
        parameter_space,
        iter,
        &typed_sets[..ran],
    ))
}

/// The Task parameter sets given with `--tasks` or `--task-param`, each
/// coerced to the space's types and checked to be one of its Tasks.
fn typed_task_sets(
    task_param_sets: &[HashMap<String, String>],
    parameter_space: &openjd_model::job::StepParameterSpace,
    iter: &openjd_model::StepParameterSpaceIterator,
) -> Result<Vec<TaskParameterSet>, RunError> {
    let mut typed_sets = Vec::with_capacity(task_param_sets.len());
    for (index, params) in task_param_sets.iter().enumerate() {
        let values = coerce_task_params(params, parameter_space)?;
        iter.validate_containment(&values)
            .map_err(|e| format!("Task parameter set {index}: {e}"))?;
        typed_sets.push(values);
    }
    Ok(typed_sets)
}

/// Whether the given Tasks `ran`, which ran or failed, are every Task of
/// `step` ([`given_tasks_complete`]); when that is not decided, say so and
/// take the Step as not having run all of its Tasks.
fn explicit_tasks_complete(
    ctx: &RunContext,
    step: &Step,
    parameter_space: &openjd_model::job::StepParameterSpace,
    iter: &openjd_model::StepParameterSpaceIterator,
    ran: &[TaskParameterSet],
) -> bool {
    match given_tasks_complete(parameter_space, iter, ran) {
        Some(complete) => complete,
        None => {
            println!(
                "{}\tStep '{}' is not known to have run all of its Tasks: openjd run does not \
                 decide whether the Tasks given with --tasks or --task-param are all of them \
                 for a parameter space with adaptive chunks or a repeated value",
                ctx.timestamp(),
                step.name
            );
            false
        }
    }
}

/// Whether the Task parameter sets `given`, each accepted by
/// `validate_containment`, are every Task of `space`, or `None` when this
/// is not decided:
///
/// * With adaptive chunks, a given chunk may be any subset of the chunk
///   parameter's range, and with a repeated value in a list range the
///   space holds a Task more than once. Neither is decided, so the Step is
///   never taken as complete in error.
/// * Otherwise each given set is one of the iterator's Actions, and the
///   Actions are distinct, so the sets are every Task exactly when the
///   distinct ones are as many as the Actions. The cost is bounded by what
///   was given and by the space's list ranges, which are in memory.
fn given_tasks_complete(
    space: &openjd_model::job::StepParameterSpace,
    iter: &openjd_model::StepParameterSpaceIterator,
    given: &[TaskParameterSet],
) -> Option<bool> {
    if iter.chunks_adaptive() || !values_are_distinct(space) {
        return None;
    }
    let distinct: std::collections::HashSet<Vec<String>> =
        given.iter().map(super::simulator::set_key).collect();
    Some(distinct.len() as u64 == iter.len())
}

/// Whether every Task parameter of `space` has distinct values: a range
/// expression's are; a list's are when it repeats none (a FLOAT compared by
/// number).
fn values_are_distinct(space: &openjd_model::job::StepParameterSpace) -> bool {
    use openjd_model::job::{TaskParamRange, TaskParameter};
    fn unique<T: Eq + std::hash::Hash>(items: impl IntoIterator<Item = T>) -> bool {
        let mut seen = std::collections::HashSet::new();
        items.into_iter().all(|x| seen.insert(x))
    }
    space.task_parameter_definitions.values().all(|p| match p {
        TaskParameter::Int { range, .. } | TaskParameter::ChunkInt { range, .. } => match range {
            TaskParamRange::RangeExpr(_) => true,
            TaskParamRange::List(v) => unique(v),
        },
        TaskParameter::Float { range } => unique(range.iter().map(|f| f.value().to_bits())),
        TaskParameter::String { range } | TaskParameter::Path { range } => unique(range),
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_parameter_space_tasks(
    ctx: &mut RunContext,
    maximum_tasks: i64,
    step: &Step,
    name: &str,
    slot: Slot,
    iter: &mut openjd_model::StepParameterSpaceIterator,
    sim: &mut Simulator,
    job_targets: &[JobEnvironmentTarget<'_>],
) -> Result<bool, RunError> {
    let is_adaptive = iter.chunks_adaptive();
    let chunks_param_name = iter.chunks_parameter_name().map(String::from);
    let target_runtime_seconds = adaptive_target_runtime(step, is_adaptive);
    let mut completed_task_count = 0u64;
    let mut completed_task_duration = 0.0;
    let mut remaining_tasks = if maximum_tasks > 0 {
        maximum_tasks
    } else {
        i64::MAX
    };

    let mut exhausted = false;
    let mut resume = false;
    while remaining_tasks > 0 && !ctx.is_stopping() {
        let Some(task_params) = iter.next() else {
            exhausted = true;
            break;
        };
        if std::mem::take(&mut resume) {
            match resume_after_caught_failure(ctx, step, name, job_targets).await {
                Resume::Continue => {}
                // Every Task this run was still to run failed, this one
                // included: the Step ran all of its Tasks unless
                // --maximum-tasks leaves some it would not have run.
                Resume::RestFailed => {
                    return Ok(covers_the_rest(
                        ctx,
                        step,
                        maximum_tasks,
                        remaining_tasks - 1,
                        iter,
                    ));
                }
                Resume::Stopped => return Ok(false),
            }
        }
        ctx.print_banner("Running Task");
        println!("{}\tParameter values:", ctx.timestamp());
        for (param, value) in &task_params {
            println!(
                "{}\t{}({}) = {}",
                ctx.timestamp(),
                param,
                value.param_type.as_spec_str(),
                value.value.to_display_string()
            );
        }
        let task_values: TaskParameterSet = task_params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let run = ctx.run_task(step, Some(&task_values)).await?;
        // The iterator has not moved on, so it still locates this Action's
        // Tasks.
        if run.succeeded {
            sim.record_action(slot, Some(&task_values), Some(&*iter), run.outputs)?;
        } else {
            sim.record_failed_action(slot, Some(&task_values), Some(&*iter))?;
            if catch_task_failure(ctx, step, name).await.is_some() {
                resume = true;
            }
        }
        let task_duration = run.duration;
        remaining_tasks -= 1;

        if is_adaptive && !ctx.is_stopping() {
            let chunk_items = chunks_param_name
                .as_ref()
                .and_then(|name| task_params.get(name))
                .map(|value| match &value.value {
                    openjd_expr::ExprValue::RangeExpr(range) => range.len(),
                    _ => 1,
                })
                .unwrap_or(1);
            completed_task_count = completed_task_count.saturating_add(chunk_items);
            completed_task_duration += task_duration;
            adjust_adaptive_chunk_size(
                ctx,
                iter,
                completed_task_count,
                completed_task_duration,
                target_runtime_seconds,
            );
        }
    }
    // A run stopped by --maximum-tasks may still have run every Task.
    if !exhausted && remaining_tasks == 0 && !ctx.is_stopping() {
        exhausted = iter.next().is_none();
    }
    Ok(exhausted)
}

fn adaptive_target_runtime(step: &Step, is_adaptive: bool) -> f64 {
    if !is_adaptive {
        return 0.0;
    }
    step.parameter_space
        .as_ref()
        .and_then(|space| {
            space
                .task_parameter_definitions
                .values()
                .find_map(|definition| match definition {
                    openjd_model::job::TaskParameter::ChunkInt { chunks, .. } => {
                        chunks.target_runtime_seconds.map(|seconds| seconds as f64)
                    }
                    _ => None,
                })
        })
        .unwrap_or(0.0)
}

fn calculate_adaptive_chunk_size(
    current_chunk_size: u64,
    completed_task_count: u64,
    completed_task_duration: f64,
    target_runtime_seconds: f64,
) -> Option<u64> {
    if completed_task_count == 0
        || completed_task_duration <= 0.0
        || !completed_task_duration.is_finite()
    {
        return None;
    }

    let duration_per_task = completed_task_duration / completed_task_count as f64;
    let mut adaptive_chunk_size = target_runtime_seconds / duration_per_task;
    if completed_task_count < 10 && adaptive_chunk_size > current_chunk_size as f64 {
        adaptive_chunk_size = 0.75 * current_chunk_size as f64 + 0.25 * adaptive_chunk_size;
    }

    // A float-to-int `as` saturates (NaN becomes 0), so this cannot wrap.
    Some((adaptive_chunk_size as u64).max(1))
}

fn adjust_adaptive_chunk_size(
    ctx: &RunContext,
    iter: &mut openjd_model::StepParameterSpaceIterator,
    completed_task_count: u64,
    completed_task_duration: f64,
    target_runtime_seconds: f64,
) {
    let current_chunk_size = iter.chunks_default_task_count().unwrap_or(1);
    let Some(adaptive_chunk_size) = calculate_adaptive_chunk_size(
        current_chunk_size,
        completed_task_count,
        completed_task_duration,
        target_runtime_seconds,
    ) else {
        return;
    };

    if Some(adaptive_chunk_size) != iter.chunks_default_task_count() {
        println!(
            "{}\tAdjusting chunk size to {adaptive_chunk_size}",
            ctx.timestamp()
        );
        iter.set_chunks_default_task_count(adaptive_chunk_size);
    }
}

fn report_result(ctx: &mut RunContext, args: &RunArgs, prepared: &PreparedRun, sim: &Simulator) {
    sim.report_not_evaluated();
    println!("{}\t", ctx.timestamp());
    if ctx.session_failed {
        println!("{}\tSession ended with errors.", ctx.timestamp());
    } else {
        println!("{}\tAll actions completed successfully!", ctx.timestamp());
    }
    println!("{}\tLocal session ended.", ctx.timestamp());

    let duration = ctx.started_at.elapsed().as_secs_f64();
    ctx.end_session(args.preserve);
    let preserved_msg = ctx
        .preserved_dir
        .as_ref()
        .map(|dir| format!("\nWorking directory preserved at: {}", dir.display()))
        .unwrap_or_default();
    let (status, message) = if ctx.session_failed {
        (
            "error",
            format!("Session ended with errors; see Task logs for details{preserved_msg}"),
        )
    } else {
        (
            "success",
            format!("Session ended successfully{preserved_msg}"),
        )
    };
    let result = RunResult {
        status: status.to_string(),
        message,
        job_name: prepared.job_name.clone(),
        step_name: args.step.clone(),
        duration,
        chunks_run: ctx.tasks_run,
        control_flow: prepared
            .revision_profile
            .has_extension(openjd_model::types::ModelExtension::ControlFlow)
            .then(|| result::ControlFlowResult {
                // Only `--output json|yaml` prints the Step entries.
                steps: if matches!(args.output.as_str(), "json" | "yaml") {
                    sim.steps_json()
                } else {
                    Vec::new()
                },
                job_outputs: sim.job_outputs_json(),
                job_output_lines: sim.job_output_lines(),
                not_evaluated: sim.not_evaluated(),
            }),
    };
    match args.output.as_str() {
        "json" => println!(
            "{}",
            serde_json::to_string_pretty(&result.into_json_value()).unwrap_or_default()
        ),
        "yaml" => print!(
            "{}",
            serde_saphyr::to_string(&result.into_json_value()).unwrap_or_default()
        ),
        _ => crate::common::print_cli_result(&result, &args.output),
    }
}

#[cfg(test)]
mod tests {
    use super::calculate_adaptive_chunk_size;

    /// The loop-stopping path of `run_loop`: a run interrupted between
    /// actions, so no action failed, stops the loop it is running with
    /// `Simulator::stop_loop`.
    mod stopping_a_loop {
        use super::super::*;
        use crate::run::simulator::SimStepState;
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            run: RunArgs,
        }

        const REASON: &str = "the run stopped before its iteration completed";

        /// Run loop `L` of `template`, the Job's only top-level entry, with
        /// `interrupted` as the run's interruption flag, and return the
        /// loop's state and reason and whether the run's Session failed.
        async fn run_the_loop(
            template: &str,
            dir: &std::path::Path,
            interrupted: Arc<AtomicBool>,
        ) -> (SimStepState, Option<String>, bool) {
            let path = dir.join("job.yaml");
            std::fs::write(&path, template).unwrap();
            let args = Cli::parse_from(["openjd", path.to_str().unwrap()]).run;
            let (prepared, job) = prepare_run(&args).unwrap();
            let selection = prepare_selection(&args, &job, &prepared.job_template).unwrap();
            let mut sim = prepare_simulator(&args, &prepared, job, &selection).unwrap();
            let session = create_session(&args, &prepared, CancellationToken::new()).unwrap();
            let mut ctx = RunContext {
                session,
                entered_envs: Vec::new(),
                interrupted,
                started_at: Instant::now(),
                tasks_run: 0,
                session_failed: false,
                failed_environment: None,
                failures: SessionFailures::default(),
                preserved_dir: None,
                control_flow: sim.control_flow(),
            };
            assert!(matches!(sim.begin_loop(0).unwrap(), LoopBegin::Run));
            run_loop(&mut ctx, &args, &prepared, &mut sim, 0)
                .await
                .unwrap();
            ctx.exit_environments_down_to(0).await;
            ctx.session.cleanup();
            let record = &sim.loop_records[0];
            (record.state, record.reason.clone(), ctx.session_failed)
        }

        fn template(body_command: &str) -> String {
            format!(
                "specificationVersion: jobtemplate-2023-09
extensions: [EXPR, ENV_PARAMS, CONTROL_FLOW]
name: Stop
steps:
- name: L
  loop:
    until: 'false'
    maxIterations: 3
    steps:
    - name: B
      script: {{actions: {{onRun: {{command: python, args: ['-c', {body_command:?}]}}}}}}
"
            )
        }

        /// Interrupted before an iteration starts: the loop fails with the
        /// reason, and no body Step instance runs.
        #[tokio::test]
        async fn before_an_iteration() {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("ran");
            let command = format!("open({:?}, 'w').close()", marker.to_str().unwrap());
            let (state, reason, failed) = run_the_loop(
                &template(&command),
                dir.path(),
                Arc::new(AtomicBool::new(true)),
            )
            .await;
            assert_eq!(state, SimStepState::Failed);
            assert_eq!(reason.as_deref(), Some(REASON));
            assert!(!failed);
            assert!(!marker.exists());
        }

        /// Interrupted while the iteration's last body Step instance runs,
        /// which then succeeds: the iteration does not end, and the loop
        /// fails with the reason.
        #[tokio::test]
        async fn after_the_last_instance_of_an_iteration() {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let go = dir.path().join("go");
            let count = dir.path().join("count");
            // Record each run, say it is running, and wait (at most 60 s)
            // until the run has been interrupted.
            let command = format!(
                "import os, time\nopen({count:?}, 'a').write('x')\nopen({ready:?}, 'w').close()\n\
                 for _ in range(600):\n    if os.path.exists({go:?}): break\n    time.sleep(0.1)",
                count = count.to_str().unwrap(),
                ready = ready.to_str().unwrap(),
                go = go.to_str().unwrap(),
            );
            let interrupted = Arc::new(AtomicBool::new(false));
            let flag = interrupted.clone();
            let watcher = std::thread::spawn(move || {
                for _ in 0..600 {
                    if ready.exists() {
                        flag.store(true, Ordering::SeqCst);
                        std::fs::write(&go, "").unwrap();
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                panic!("the body Step instance did not start");
            });
            let (state, reason, failed) =
                run_the_loop(&template(&command), dir.path(), interrupted).await;
            watcher.join().unwrap();
            assert_eq!(state, SimStepState::Failed);
            assert_eq!(reason.as_deref(), Some(REASON));
            assert!(!failed);
            // One instance ran, in iteration 0.
            assert_eq!(std::fs::read_to_string(&count).unwrap(), "x");
        }
    }

    #[test]
    fn zero_duration_defers_adaptive_chunk_adjustment() {
        assert_eq!(calculate_adaptive_chunk_size(1, 1, 0.0, 60.0), None);
    }

    #[test]
    fn measurable_duration_preserves_early_sample_blending() {
        assert_eq!(calculate_adaptive_chunk_size(1, 1, 1.0, 9.0), Some(3));
    }

    #[test]
    fn adaptive_chunk_size_is_kept_beyond_2_pow_32() {
        // 16 tasks in 2^-28 s is 2^-32 s per task, so a 1 s target asks
        // for exactly 2^32 tasks per chunk (powers of two keep the float
        // math exact). A 32-bit usize would truncate that to 0, then 1.
        assert_eq!(
            calculate_adaptive_chunk_size(1, 16, 2f64.powi(-28), 1.0),
            Some(1 << 32)
        );
        // Larger sizes saturate at u64::MAX rather than wrap.
        assert_eq!(
            calculate_adaptive_chunk_size(1, 16, 2f64.powi(-28), 1e30),
            Some(u64::MAX)
        );
    }
}
