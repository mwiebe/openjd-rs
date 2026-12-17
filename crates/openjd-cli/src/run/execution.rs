// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Execution phases for the `openjd run` command.

use super::*;
use openjd_model::job::Service;
use openjd_model::template::EnvironmentTemplate;
use std::collections::BTreeSet;

pub(super) async fn execute(args: RunArgs) -> Result<(), RunError> {
    if args.verbose {
        log::set_max_level(log::LevelFilter::Debug);
    }

    let started_at = Instant::now();
    let _ = crate::SESSION_START.set(started_at);
    let _ = crate::TIMESTAMP_FORMAT.set(args.timestamp_format.clone());

    let prepared = prepare_run(&args)?;
    // Job creation has checked the RFC 0008 single-layer rule over every
    // Step's Environment set, attached Environments included; what is left
    // is the Service Sessions' stack.
    let selection = prepare_selection(&args, &prepared.job)?;
    refuse_with_consumers_services(&prepared.job, &selection)?;

    let cancel_token = CancellationToken::new();
    let teardown_cancel_token = CancellationToken::new();
    let host_ports = openjd_sessions::HostPorts::new();
    let session_settings = SessionSettings {
        param_values: prepared.param_values.clone(),
        path_rules: prepared.path_rules.clone(),
        preserve: args.preserve,
        profile: prepared.revision_profile.clone(),
        cancel_token: cancel_token.clone(),
        host_ports: host_ports.clone(),
    };
    let session = session_settings.create()?;
    let services = ServiceManager::new(services::ServiceRunConfig {
        job_parameter_values: prepared.param_values.clone(),
        path_mapping_rules: (!prepared.path_rules.is_empty()).then(|| prepared.path_rules.clone()),
        retain_working_dir: args.preserve,
        profile: prepared.revision_profile.clone(),
        attached_profiles: prepared.attached_profiles.clone(),
        requirement_bindings: prepared.requirement_bindings.clone(),
        host_ports,
        cancel_token: cancel_token.clone(),
        teardown_cancel_token: teardown_cancel_token.clone(),
        limits: openjd_sessions::SessionLimits::from(&crate::common::caller_limits()),
    });
    let interrupted = install_signal_handler(cancel_token, teardown_cancel_token);
    let mut ctx = RunContext {
        session,
        entered_envs: Vec::new(),
        interrupted,
        started_at,
        tasks_run: 0,
        session_failed: Default::default(),
        services,
        failed_services: Vec::new(),
        session_settings,
        preserved_working_dirs: Vec::new(),
        pending_rerun: None,
        step_walks: HashMap::new(),
    };

    println!("{}\tSession start", ctx.timestamp());
    println!("{}\tRunning job '{}'", ctx.timestamp(), prepared.job.name);
    let execution_result = run_workload(&mut ctx, &args, &prepared, &selection).await;

    // Once a Session exists, errors must not bypass environment cleanup —
    // nor Service teardown (How Jobs Are Run "Service lifecycle" constraint
    // 6: a Service whose scope completes has its Session ended whatever its
    // state), in reference order (constraint 4), after the Task Session has
    // left their Environments. Every scope has completed by now (on an
    // error, by failing), so every Service's end is decided before those
    // Environments exit. `execute_step` has done so already when the run's
    // last Task returned; this covers a run that ends with an error first.
    ctx.services.complete_all_scopes();
    ctx.exit_environments_down_to(0).await;
    let stopped = ctx.services.stop_all().await;
    ctx.record_stop_all(stopped);
    ctx.record_interruption();
    if let Err(e) = execution_result {
        ctx.end_session(args.preserve);
        ctx.print_preserved_dirs();
        return Err(e);
    }

    report_result(&mut ctx, &args, &prepared.job);
    if ctx.session_failed.is_set() {
        std::process::exit(1);
    }
    Ok(())
}

fn prepare_run(args: &RunArgs) -> Result<PreparedRun, RunError> {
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
    .map_err(|e| format!("{e}\n\n{}", crate::help::format_help(&job_template, path)))?;

    // Derive the profile and context from the template itself —
    // `create_job` requires the context's revision/extensions to cover
    // the template's — and carry the CLI's caller limits so job
    // creation enforces the same caps the decode ran under.
    let revision_profile = job_template.profile();
    let revision_ctx = crate::common::submission_context(&job_template);

    // Attach the --environment templates, in the order given (Template
    // Schemas §3.2.1, §1.2.2): job creation resolves `environment:` entries
    // that name no Job Environment, fixes each Step's Environment set, and
    // computes every Step's values for the attached Environments it enters
    // (ENV_PARAMS); the templates' Services become external Services placed
    // before the Job Template's services (each stamped with its document —
    // an external `Cache` and the Job Template's `Cache` are two Services),
    // each externalServices entry is matched to exactly one attached
    // Service, and the submission-time wrapper check runs against the
    // combined Job (SERVICE). The combined Job lists the attached
    // Environments first, so a Session enters them first. Each template is
    // labeled with its path in error messages and in the run log.
    let created = openjd_model::create_job(&job_template, &attached, &param_values, &revision_ctx)
        .map_err(|e| {
            let e = crate::common::with_attachment_hint(e, &job_template, &attached);
            format!("{e}\n\n{}", crate::help::format_help(&job_template, path))
        })?;
    let environment_documents = created
        .job_environment_documents
        .clone()
        .unwrap_or_else(|| {
            vec![
                openjd_model::job::Document::JobTemplate;
                created.job_environments.iter().flatten().count()
            ]
        });
    let requirement_bindings = created.requirement_bindings.clone();
    // Each attached template keeps its own profile: its Environment and
    // Services are evaluated at run time under the extensions *it* declares
    // (Template Schemas §1.2 item 3: a Job Template need not list the
    // extensions the Environment Templates applied to it use, and vice
    // versa).
    let attached_profiles = env_templates
        .iter()
        .map(EnvironmentTemplate::profile)
        .collect();

    Ok(PreparedRun {
        job: created,
        environment_documents,
        requirement_bindings,
        param_values,
        path_rules,
        revision_profile,
        attached_profiles,
    })
}

/// The Services of `job` that this run may start: one whose scope is
/// every Step, or one whose scope holds a selected Step, when a selected
/// Step in its scope runs a Task (How Jobs Are Run "Service lifecycle"
/// constraint 9). This is the rule `run_workload`'s readiness gate
/// follows: it activates a Service for a Step only when that Step runs a
/// Task (`step_runs_tasks`).
fn services_that_may_start<'j>(
    job: &'j Job,
    selection: &RunSelection,
) -> impl Iterator<Item = &'j Service> {
    // The selected Steps that run a Task.
    let running: BTreeSet<&str> = selection
        .steps_to_run
        .iter()
        .filter(|&&i| step_runs_tasks(i, selection))
        .map(|&i| job.steps[i].name.as_str())
        .collect();
    job.services
        .iter()
        .flatten()
        .filter(move |s| match &s.scope {
            ServiceScope::AllSteps => !running.is_empty(),
            ServiceScope::Steps { .. } => running.iter().any(|name| s.scope.contains(name)),
        })
}

/// Refuse a run that may start a Service whose placement is
/// `WITH_CONSUMERS` (`COLOCATED_SERVICE`, RFC 0014, Template Schemas
/// §9.10), before any Session starts: `openjd run` does not run one yet.
/// The error names the first ten such Services and counts the rest. One the run would not start, such
/// as an attached Service whose scope is empty or one outside the
/// `--step` selection, does not stop it.
fn refuse_with_consumers_services(job: &Job, selection: &RunSelection) -> Result<(), RunError> {
    let names: Vec<String> = services_that_may_start(job, selection)
        .filter(|s| s.placement == openjd_model::job::ServicePlacement::WithConsumers)
        .map(|s| {
            if s.document == openjd_model::job::Document::JobTemplate {
                format!("'{}'", s.name)
            } else {
                format!("'{}' ({})", s.name, s.document)
            }
        })
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    // At most MAX_NAMED Services are named, so the message does not grow
    // with the number of attached Services (Q14).
    const MAX_NAMED: usize = 10;
    let mut listed = names[..names.len().min(MAX_NAMED)].join(", ");
    if names.len() > MAX_NAMED {
        listed.push_str(&format!(" and {} more", names.len() - MAX_NAMED));
    }
    let noun = if names.len() == 1 {
        "Service"
    } else {
        "Services"
    };
    Err(format!(
        "openjd run does not run a Service whose placement is WITH_CONSUMERS \
         (COLOCATED_SERVICE, RFC 0014) yet; this run would start {noun} {listed}. Nothing was run."
    )
    .into())
}

fn prepare_selection(args: &RunArgs, job: &Job) -> Result<RunSelection, RunError> {
    let selected_step_idx = if let Some(step_name) = &args.step {
        Some(
            job.steps
                .iter()
                .position(|step| step.name == *step_name)
                .ok_or_else(|| {
                    format!(
                        "No Step with name '{}' is defined in the given Job Template.",
                        step_name
                    )
                })?,
        )
    } else if job.steps.len() == 1 {
        Some(0)
    } else {
        if !args.task_params.is_empty() || args.tasks.is_some() {
            return Err(format!(
                "Providing task parameters requires a specified step or a job with a single step.\n{} steps: {:?}.",
                job.steps.len(),
                job.steps.iter().map(|step| &step.name).collect::<Vec<_>>()
            )
            .into());
        }
        None
    };

    let explicit_task_params = if !args.task_params.is_empty() {
        Some(vec![parse_task_params(&args.task_params)?])
    } else if let Some(tasks_arg) = &args.tasks {
        Some(parse_tasks_arg(tasks_arg)?)
    } else {
        None
    };
    if explicit_task_params.is_some() {
        let selected_idx = selected_step_idx.ok_or(
            "Providing task parameters requires a specified step or a job with a single step.",
        )?;
        if job.steps[selected_idx].parameter_space.is_none() {
            let option = if args.task_params.is_empty() {
                "--tasks"
            } else {
                "--task-param"
            };
            return Err(format!(
                "Step '{}' does not define a parameterSpace; {option} cannot be used.",
                job.steps[selected_idx].name
            )
            .into());
        }
    }
    // Order the Steps so that a Step in the scope of a Service with
    // `dependencies` runs after the Steps the Service depends on (Template
    // Schemas §9 item 4), in addition to its own dependencies.
    let ordered = with_implied_step_dependencies(job);
    let steps_to_run = if let Some(selected_idx) = selected_step_idx {
        if args.run_dependencies {
            resolve_step_dependencies(&ordered, selected_idx)
        } else {
            vec![selected_idx]
        }
    } else {
        StepDependencyGraph::new(&ordered)
            .and_then(|g| g.topo_sorted())
            .map_err(|e| {
                format!("{e}\n(Step dependencies include those implied by Services' dependencies)")
            })?
    };

    Ok(RunSelection {
        selected_step_idx,
        explicit_task_params,
        steps_to_run,
    })
}

/// Create a Task Session, with the session ID `cli-<pid>`: the run's one
/// Task Session, or the one that replaces it after a `RERUN` (RFC 0009).
/// What every Task Session of a run is created with: the run's first, and
/// each that replaces one ([`RunContext::replace_task_session`]).
pub(super) struct SessionSettings {
    pub(super) param_values: JobParameterValues,
    pub(super) path_rules: Vec<PathMappingRule>,
    /// `--preserve`: keep each Session's working directory.
    pub(super) preserve: bool,
    pub(super) profile: ModelProfile,
    /// The run's interruption token, shared by every Session of the run.
    pub(super) cancel_token: CancellationToken,
    /// The record of the port numbers in use on the host (RFC 0014), shared
    /// by every Session of the run and by the Service port allocator.
    pub(super) host_ports: openjd_sessions::HostPorts,
}

impl SessionSettings {
    /// A new Task Session.
    pub(super) fn create(&self) -> Result<Session, RunError> {
        create_session(self)
    }
}

fn create_session(settings: &SessionSettings) -> Result<Session, RunError> {
    let session_config = openjd_sessions::session::SessionConfig {
        session_id: format!("cli-{}", std::process::id()),
        job_parameter_values: settings.param_values.clone(),
        path_mapping_rules: (!settings.path_rules.is_empty()).then(|| settings.path_rules.clone()),
        retain_working_dir: settings.preserve,
        callback: None,
        os_env_vars: None,
        session_root_directory: None,
        user: None,
        profile: Some(settings.profile.clone()),
        cancel_token: Some(settings.cancel_token.clone()),
        sticky_bit_policy: Default::default(),
        debug_collect_stdout: false,
        echo_openjd_directives: true,
        log_tag: None,
        // Run-time mirror of the CLI's caller-limits policy: derived from
        // the same `common::caller_limits()` value the decode/creation
        // stages use, so the two cannot drift.
        limits: openjd_sessions::SessionLimits::from(&crate::common::caller_limits()),
    };
    Session::with_config(session_config)
        .map(|s| s.with_host_ports(settings.host_ports.clone()))
        .map_err(|e| format!("Failed to create session: {e}").into())
}

/// Install the interruption handler. The first SIGINT or SIGTERM (Ctrl+C or
/// Ctrl+Break on Windows) marks the run interrupted and cancels
/// `cancel_token`, which cancels the Task Session's actions and decides
/// every Service's end; the Services are then stopped, each Service
/// Session's `onExit` and Environment exits running as lifecycle constraint
/// 7 says. A second one cancels `teardown_cancel_token`, every Service
/// Session's session-wide cancel token, so whatever Service Session action
/// runs then, or begins later, is canceled with its own cancelation method
/// (specs/cli/run.md "Stopping"). Later signals change nothing more.
fn install_signal_handler(
    cancel_token: CancellationToken,
    teardown_cancel_token: CancellationToken,
) -> Arc<AtomicBool> {
    let interrupted = Arc::new(AtomicBool::new(false));
    let handler_interrupted = interrupted.clone();
    tokio::spawn(async move {
        let mut signals = InterruptSignals::install();
        signals.recv().await;
        handler_interrupted.store(true, Ordering::SeqCst);
        cancel_token.cancel();
        signals.recv().await;
        println!(
            "{}\tSecond interruption signal received: canceling the Services' teardown",
            crate::format_log_timestamp()
        );
        teardown_cancel_token.cancel();
    });
    interrupted
}

/// The signals that interrupt `openjd run`, each kept installed for the
/// whole run so a later one is received too.
struct InterruptSignals {
    #[cfg(unix)]
    sigint: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
}

impl InterruptSignals {
    fn install() -> Self {
        Self {
            #[cfg(unix)]
            sigint: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("failed to install SIGINT handler"),
            #[cfg(unix)]
            sigterm: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to install SIGTERM handler"),
            // Ctrl+Break is the only console event another process can
            // target at this process group alone (CTRL_C_EVENT is
            // broadcast to every process on the console), so listening
            // for it gives worker tooling a graceful interruption channel.
            #[cfg(windows)]
            ctrl_c: tokio::signal::windows::ctrl_c().expect("failed to install Ctrl+C handler"),
            #[cfg(windows)]
            ctrl_break: tokio::signal::windows::ctrl_break()
                .expect("failed to install Ctrl+Break handler"),
        }
    }

    /// Wait for the next interruption signal.
    async fn recv(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.sigint.recv() => {}
            _ = self.sigterm.recv() => {}
        }
        #[cfg(windows)]
        tokio::select! {
            _ = self.ctrl_c.recv() => {}
            _ = self.ctrl_break.recv() => {}
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// Whether `step` will run at least one Task under this selection — How
/// Jobs Are Run "Service lifecycle" constraint 9 lets the runner decline to
/// start a Service whose scope schedules no Task (a `--tasks '[]'`
/// selection, say).
fn step_runs_tasks(step_idx: usize, selection: &RunSelection) -> bool {
    if selection.selected_step_idx == Some(step_idx) {
        if let Some(explicit) = &selection.explicit_task_params {
            return !explicit.is_empty();
        }
    }
    // A parameter space always yields at least one Task, and a Step
    // without one runs exactly one; `--maximum-tasks 0` means "no limit".
    true
}

/// How a Step's attempt ended.
enum StepOutcome {
    /// The Step's Tasks are done (or the run is stopping).
    Done,
    /// A Service with `completedTasks: RERUN` failed: the completed Tasks
    /// of every Step in its scope return to the queue.
    Rerun(ServiceScope),
}

/// How a Step's Task iteration ended.
enum TasksOutcome {
    Done,
    Rerun(ServiceScope),
}

/// `'A'`, or `'A', 'B'`, for log lines.
fn quoted_list<'a>(names: impl Iterator<Item = &'a String>) -> String {
    names
        .map(|n| format!("'{n}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Run the selected Steps, in order, in the run's Task Session. Before each
/// Step, move the Session's Job Environments to the ones the Step enters
/// ([`job_environment_targets`]): exit the entered ones, in the reverse of
/// the order the Session entered them, down to the longest prefix the Step
/// also enters with equal values ([`EnteredEnvironment::matches`]), then
/// enter the rest of the Step's in order (How Jobs Are Run, Environment Parameters). A Job
/// without `activation: ON_REQUEST`, Environment `enableIf`, disabled
/// `environment:` entries, or Environment parameter values gives every
/// Step the same targets, so the Session enters each Job Environment once,
/// as for a Job without `ENV_PARAMS`. With `SERVICE` (RFC 0009), Services are started
/// and gated around the Steps, and a `RERUN` returns Steps to the queue and
/// replaces the Task Session.
async fn run_workload(
    ctx: &mut RunContext,
    args: &RunArgs,
    prepared: &PreparedRun,
    selection: &RunSelection,
) -> Result<(), RunError> {
    let job = &prepared.job;
    let steps_to_run = &selection.steps_to_run;
    let selected: BTreeSet<String> = steps_to_run
        .iter()
        .map(|&i| job.steps[i].name.clone())
        .collect();
    // Every Service of the combined Job is registered; those whose scope is
    // every Step are activated now (How Jobs Are Run "Service lifecycle"
    // constraint 9: unless the selection schedules no Task), the rest when
    // the first Step of their scope is about to run.
    ctx.services
        .register(job, &prepared.environment_documents, steps_to_run);
    let job_runs_tasks = steps_to_run
        .iter()
        .any(|&idx| step_runs_tasks(idx, selection));
    // Two Services of this run pinning one port number can never both
    // start: fail now, before either is launched, rather than after the
    // first is READY.
    let may_start: Vec<Service> = services_that_may_start(job, selection).cloned().collect();
    if let Err(e) = ctx.services.reserve_requested_ports(&may_start) {
        return Err(e.into());
    }
    let job_wide_count = ctx.services.job_wide_count();
    if job_runs_tasks {
        ctx.services.activate_job_wide();
    } else if job_wide_count > 0 {
        println!(
            "{}\tNot starting the {job_wide_count} Service(s) whose scope is every Step: no Task \
             of this Job will run",
            ctx.timestamp()
        );
    }

    // The Steps whose Tasks have completed in this run; a RERUN removes the
    // Steps it returns to the queue.
    let mut completed: BTreeSet<String> = BTreeSet::new();
    loop {
        // Constraints 2–3: Job-wide Services are READY before any Task;
        // here, before the Task Session even enters the Job's Environments
        // (a TASK-scoped one may reference their endpoints).
        if !ctx.is_stopping() {
            ctx.gate_services().await?;
        }

        let mut rerun: Option<ServiceScope> = None;
        for (pos, &step_idx) in steps_to_run.iter().enumerate() {
            let step = &job.steps[step_idx];
            if completed.contains(&step.name) || ctx.is_stopping() {
                continue;
            }
            // A Service scoped to this Step (among others) is UNREADY from
            // the time the Step is about to run and its own `dependencies`
            // have completed (constraint 3 gates the Step's Tasks on it). It
            // is activated here and started by the gate before the Task
            // Session enters the Step's Environments, Job Environments
            // included: one that lists it cannot be entered until it is
            // READY. A Step re-running its Tasks after a RERUN finds its
            // Services still active, or starts them again if their scope
            // had completed. A Job Environment kept from the previous Step
            // may list a Service this gate relaunches in a new Service
            // Session, and the gate then ends the Task Session. A gate that
            // holds a Service of this Step's scope until a Step being
            // returned has completed again makes the Step wait for the
            // requeue before any of its Environments is entered.
            let runs_tasks = step_runs_tasks(step_idx, selection);
            if runs_tasks {
                ctx.services
                    .activate_for_step(&step.name, &completed, &selected)?;
                if let Some(scope) = ctx.gate_services_for_step(&step.name).await? {
                    rerun = Some(scope);
                    break;
                }
            } else {
                let inactive = ctx.services.inactive_for_step(&step.name);
                if !inactive.is_empty() {
                    println!(
                        "{}\tNot starting {} for Step '{}': no Task of this Step will run",
                        ctx.timestamp(),
                        inactive.join(", "),
                        step.name
                    );
                }
            }
            if ctx.is_stopping() {
                continue;
            }
            // Move the Task Session's Job Environments to the ones this
            // Step enters, keeping the longest prefix it also enters with
            // equal values (How Jobs Are Run, Environment Parameters;
            // Template Schemas §3.2.2 defines equality).
            // A Service can fail while the move's exits run, after this
            // Step's gate (the exit watcher defers a failure with attempts
            // left to the gate, `ServiceManager::defer_failure`). Before
            // any Environment of this Step is entered, a gate runs again to
            // handle it, so none is entered while a Service it lists is not
            // READY (lifecycle constraint 3).
            let mut targets = job_environment_targets(prepared, step);
            // A Step that runs no Task enters no Environment that lists a
            // Service, nor a Step Environment of a Step that lists one, nor
            // any Environment after such a one in the Session's order: lifecycle
            // constraint 3 enters none of them before the Service is READY,
            // and constraint 9 lets the runner decline to start a Service
            // whose scope schedules no Task (specs/cli/run.md "A Step that
            // runs no Task"). The Environments before the first such one are
            // entered, as for a Job without Services.
            let enter_step_environments = runs_tasks || {
                let first_listing = targets.iter().position(|t| {
                    ctx.services
                        .lists_a_service(t.document, &|name| t.env.depends_on_service(name))
                });
                let step_lists = ctx
                    .services
                    .lists_a_service(&Document::JobTemplate, &|name| {
                        super::StepRef::of(step).services.iter().any(|s| s == name)
                    });
                if let Some(i) = first_listing {
                    targets.truncate(i);
                }
                first_listing.is_none() && !step_lists
            };
            ctx.exit_job_environments_not_in(&targets).await;
            if runs_tasks && !ctx.is_stopping() && ctx.services.needs_gate() {
                if let Some(scope) = ctx.gate_services_for_step(&step.name).await? {
                    rerun = Some(scope);
                    break;
                }
            }
            if ctx.is_stopping() {
                continue;
            }
            // An Environment that lists a Service that is not READY to be
            // relied on (one that failed while an earlier Environment was
            // entered, invariant W) is entered only after a gate.
            let mut gated = None;
            while let Some(i) = ctx.move_to_job_environments(&targets, gated).await {
                if ctx.is_stopping() {
                    break;
                }
                if let Some(scope) = ctx.gate_services_for_step(&step.name).await? {
                    rerun = Some(scope);
                    break;
                }
                gated = Some(i);
            }
            if rerun.is_some() {
                break;
            }
            if ctx.is_stopping() {
                continue;
            }
            // The Steps still to run after this one that run a Task: a
            // Service whose scope contains none of them is stopped when this
            // Step completes. A Step that runs no Task (`--tasks '[]'`) is
            // not among them: lifecycle constraint 6 completes a scope once
            // "no Step in the scope has a Task that could still run".
            let remaining: BTreeSet<String> = steps_to_run[pos + 1..]
                .iter()
                .copied()
                .filter(|&i| {
                    !completed.contains(&job.steps[i].name) && step_runs_tasks(i, selection)
                })
                .map(|i| job.steps[i].name.clone())
                .collect();
            // Whether this Step's Tasks are the last of the round.
            let last_tasks = remaining.is_empty();
            let step_run = StepRun {
                step,
                step_idx,
                remaining: &remaining,
                last_tasks,
                enter_step_environments,
            };
            match execute_step(ctx, args, selection, step_run).await? {
                StepOutcome::Done => {
                    completed.insert(step.name.clone());
                    // A `RERUN` relaunch observed while this Step — outside
                    // the Service's scope — ran: its Tasks were not
                    // canceled, and the scope's completed Tasks return to
                    // the queue now that the Step has completed.
                    if let Some(scope) = ctx.take_pending_rerun() {
                        rerun = Some(scope);
                        break;
                    }
                }
                StepOutcome::Rerun(scope) => {
                    rerun = Some(scope);
                    break;
                }
            }
        }
        if rerun.is_none() || ctx.is_stopping() {
            // The run's last Task has returned, or the run has stopped:
            // every remaining scope is complete (constraint 6), before the
            // Job Environments exit. Every route here has decided already
            // (`execute_step` after the run's last Task, `fail_run` on a
            // failure, the stop tokens on an interruption); this keeps the
            // Job Environments from ever exiting with a Service undecided.
            ctx.services.complete_all_scopes();
        }
        ctx.exit_environments_down_to(0).await;
        let Some(scope) = rerun.filter(|_| !ctx.is_stopping()) else {
            return Ok(());
        };
        // The requeue happens only if the Service is actually relaunched:
        // await the restart decision (and the relaunch) first. A Service
        // whose attempts are exhausted is FAILED instead, the gate records
        // the failure, and the Job fails without pretending to requeue
        // anything. This gate starts no Service, first time or again, while
        // a Step it lists is among those the requeue returns, as at every
        // gate while a RERUN is pending or observed.
        ctx.gate_services_for_requeue(&scope).await?;
        if ctx.is_stopping() {
            return Ok(());
        }
        // A second `RERUN` Service that failed during the same Task is
        // observed by that gate (the in-Task watcher stopped at the first):
        // the scopes are returned together, as one requeue.
        let scope = match ctx.take_pending_rerun() {
            Some(pending) => merge_scopes(Some(scope), &pending),
            None => scope,
        };
        // "Service failure and restart" step 7: every Step in the scope
        // returns to pending, and with it every Step that depends on one of
        // them; dependencies are resolved again from scratch. A Service
        // that was stopped because its scope completed, and whose scope
        // includes a returned Step, starts again in a new Service Session
        // when that Step is next activated. A Service that lists a returned
        // Step consumed its results: one with a Session is stopped to start
        // again once the Step has completed again, and the `completedTasks`
        // of each, or of one stopped because its scope completed, may return
        // its scope's Steps too, which may in turn be listed by another
        // Service (`ServiceManager::restart_dependents` follows that chain).
        let (more, returned) = ctx.stop_services_listing_returned_steps(&scope).await?;
        let scope = match more {
            Some(more) => merge_scopes(Some(scope), &more),
            None => scope,
        };
        if ctx.is_stopping() {
            return Ok(());
        }
        let in_scope: Vec<&String> = returned.iter().filter(|n| scope.contains(n)).collect();
        let dependents: Vec<&String> = returned.iter().filter(|n| !scope.contains(n)).collect();
        // The scope may be the union of several Services' (each named, with
        // its scope, on its own `Relaunching Service …` line above), and a
        // returned Step may have had no Task complete yet.
        let mut msg = format!(
            "Returning Step(s) {} to the queue (their completed Tasks run again): \
             Service(s) with completedTasks: RERUN covering them were relaunched",
            quoted_list(in_scope.into_iter())
        );
        if !dependents.is_empty() {
            msg.push_str(&format!(
                "; dependent Step(s) {} return to the queue too (their completed Tasks run \
                 again: they consumed the returned Steps' results)",
                quoted_list(dependents.into_iter())
            ));
        }
        println!("{}\t{msg}", ctx.timestamp());
        // A returned Step runs again from its first Task; a Step that
        // waited for the requeue part-way through and is not returned
        // resumes where it stopped.
        for name in &returned {
            completed.remove(name);
            ctx.step_walks.remove(name);
        }
        // The requeued Tasks run in a new Task Session: a canceled action
        // leaves a Session ending-only (see specs/sessions/session.md
        // "Brittle Sessions"), and a scheduler would form new Sessions for
        // requeued Tasks anyway. The new Session enters the Job's
        // Environments again, so one that lists a Service resolves its
        // (possibly new) endpoints.
        let replacement = ctx.session_settings.create()?;
        ctx.replace_task_session(replacement, "the requeued Tasks");
    }
}

/// The Job Environments of the combined Job (the attached ones, then the
/// Job Template's own) that `step` enters ([`Step::enters_job_environment`],
/// Template Schemas §4 item 4 `activation`, item 6 `enableIf`, and item 7
/// `exclusiveGroup`), in Job
/// order, each with the Step's Environment parameter values for it, if any.
/// An attached Environment is evaluated under its own template's profile,
/// the Job Template's own under the Session's. A Job without `activation:
/// ON_REQUEST`, Environment `enableIf`, or Environment parameter values
/// gives every Step the same targets, so the Task Session enters each Job
/// Environment once, as for a Job without `ENV_PARAMS`.
fn job_environment_targets<'a>(
    prepared: &'a PreparedRun,
    step: &'a Step,
) -> Vec<JobEnvironmentTarget<'a>> {
    prepared
        .job
        .job_environments
        .iter()
        .flatten()
        .zip(&prepared.environment_documents)
        .enumerate()
        .filter(|(_, (env, document))| step.enters_job_environment(document, &env.name))
        .map(
            |(job_environment_index, (env, document))| JobEnvironmentTarget {
                job_environment_index,
                env,
                document,
                profile: (!matches!(document, Document::JobTemplate))
                    .then(|| prepared.profile_for(document)),
                // Keyed by (document, name): an attached Environment may share
                // its name with a Job Environment (§3.2.1 item 4).
                values: step.environment_parameters_for(document, &env.name),
            },
        )
        .collect()
}

/// One Step as `run_workload` hands it to [`execute_step`].
struct StepRun<'a> {
    step: &'a Step,
    step_idx: usize,
    /// The Steps still to run after this one that run a Task.
    remaining: &'a BTreeSet<String>,
    /// Whether this Step's Tasks are the last of the round: `remaining` is
    /// empty.
    last_tasks: bool,
    /// Whether the Step's Step Environments are entered: always for a Step
    /// that runs a Task; for one that runs none, only when neither the Step
    /// nor a Job Environment it enters lists a Service.
    enter_step_environments: bool,
}

async fn execute_step(
    ctx: &mut RunContext,
    args: &RunArgs,
    selection: &RunSelection,
    run: StepRun<'_>,
) -> Result<StepOutcome, RunError> {
    let StepRun {
        step,
        step_idx,
        remaining,
        last_tasks,
        enter_step_environments,
    } = run;
    println!("{}\tRunning step '{}'", ctx.timestamp(), step.name);
    // The Step's Services were activated and gated, and its Job
    // Environments entered, by `run_workload`, so the `Running step` line
    // follows their log lines and the Environment banners.
    let environment_baseline = ctx.entered_envs.len();
    let step_ref = super::StepRef::of(step);
    // A Step Environment lists the Step's Services: one that failed while an
    // earlier Environment was entered (invariant W) is handled by a gate
    // before the next Step Environment is entered (`gate_before_enter`: a published
    // failure always, a start under way once per Environment).
    let mut held: Option<ServiceScope> = None;
    let step_environments = step
        .step_environments
        .iter()
        .flatten()
        .filter(|_| enter_step_environments);
    'envs: for env in step_environments {
        let mut gated = false;
        loop {
            if ctx.is_stopping() {
                break 'envs;
            }
            let readiness = ctx
                .services
                .listed_readiness(&Document::JobTemplate, &|name| {
                    step_ref.services.iter().any(|s| s == name)
                });
            if !super::gate_before_enter(readiness, gated) {
                break;
            }
            if let Some(scope) = ctx.gate_services_for_step(&step.name).await? {
                held = Some(scope);
                break 'envs;
            }
            gated = true;
        }
        // A Step Environment's own symbol table, from the Step's scope.
        ctx.enter_environment(
            env,
            env.resolved_symtab.clone(),
            Document::JobTemplate,
            None,
            Some(&step_ref),
            None,
            None,
        )
        .await;
    }

    let result = if let Some(scope) = held {
        Ok(TasksOutcome::Rerun(scope))
    } else if ctx.session_failed.is_set() {
        Ok(TasksOutcome::Done)
    } else {
        execute_step_tasks(ctx, args, step, step_idx, selection).await
    };
    // Constraint 6: the scope of a Service with no Step left to run is
    // complete the moment this Step's last Task returns. Signal it now, before
    // the Step Environments exit, so a relaunch still in flight returns
    // Stopped rather than deciding FAILED during those exits ("an exit
    // observed after the scope has completed is not a failure").
    if !matches!(result, Ok(TasksOutcome::Rerun(_))) || ctx.is_stopping() {
        ctx.services.complete_scopes(remaining);
    }
    // The run goes on to no other Task when this Step's Tasks were its last
    // (no later Step runs one, and no RERUN, this Step's own or a pending
    // one, returns Steps to the queue), or when the Tasks ended with an
    // error. Every
    // scope, a job-wide one included, is then complete, and every Service's
    // end is decided before this Step's Environments exit, so an
    // Environment that lists one still finds it up (lifecycle constraint
    // 6). A run that has stopped has decided already: a failure through
    // `fail_run`, an interruption through the Services' stop tokens, which
    // are children of the run's cancel token.
    let run_goes_on = match &result {
        Ok(TasksOutcome::Rerun(_)) => true,
        // No RERUN can be pending when these were the run's last Tasks: a
        // pending one is a Service whose scope has not completed, so a Step
        // in `remaining` is in it.
        Ok(TasksOutcome::Done) => !last_tasks,
        Err(_) => false,
    };
    if !run_goes_on {
        ctx.services.complete_all_scopes();
    }
    // A start or relaunch that reached FAILED while this Step ran, or as
    // its last Task returned, and that no gate has collected: the run fails
    // with it now, before this Step's Environments exit.
    ctx.collect_finished_service_failures().await;
    // This unwind happens before propagating task setup/runtime errors.
    ctx.exit_environments_down_to(environment_baseline).await;
    match result? {
        TasksOutcome::Rerun(scope) if !ctx.is_stopping() => {
            // The Services stay registered (the failed one is relaunching);
            // the returned Steps run again from the start.
            Ok(StepOutcome::Rerun(scope))
        }
        TasksOutcome::Done | TasksOutcome::Rerun(_) => {
            // Constraint 6: a Service whose scope has no Step left to run
            // is stopped, after the Task Session has exited the Job
            // Environments that list it. One whose attempts ran out during
            // the Step's last Task fails the scope ("Service failure and
            // restart" step 4); a relaunch still in flight is cut short.
            ctx.collect_finished_service_failures().await;
            ctx.exit_environments_of_completing_scopes(remaining).await;
            for failure in ctx.services.stop_completed_scopes(remaining).await? {
                ctx.record_service_failure(failure);
            }
            ctx.collect_service_teardown_errors();
            Ok(StepOutcome::Done)
        }
    }
}

async fn execute_step_tasks(
    ctx: &mut RunContext,
    args: &RunArgs,
    step: &Step,
    step_idx: usize,
    selection: &RunSelection,
) -> Result<TasksOutcome, RunError> {
    let resumed = ctx.step_walks.remove(&step.name);
    if let Some(walk) = &resumed {
        println!(
            "{}\tStep '{}' resumes at its first Task that has not completed: its {} completed \
             Task(s) keep their results",
            ctx.timestamp(),
            step.name,
            walk.completed
        );
    }
    let Some(parameter_space) = &step.parameter_space else {
        return Ok(match ctx.run_task(step, None, &[]).await? {
            TaskRun::Rerun(scope) => TasksOutcome::Rerun(scope),
            TaskRun::Completed(_) | TaskRun::Aborted => TasksOutcome::Done,
        });
    };

    let iter = openjd_model::StepParameterSpaceIterator::new(parameter_space)?;
    if selection.selected_step_idx == Some(step_idx) {
        if let Some(task_param_sets) = selection.explicit_task_params.as_deref() {
            return execute_explicit_tasks(ctx, step, parameter_space, task_param_sets, &iter)
                .await;
        }
    }
    let walk = resumed.unwrap_or_else(|| TaskWalk::new(iter, args.maximum_tasks));
    execute_parameter_space_tasks(ctx, step, walk).await
}

/// Where a Step's walk over its parameter space stopped when the Step
/// waited for a requeue part-way through ([`RunContext::gate_services_for_step`]),
/// kept in [`RunContext`]'s `step_walks` so that, unless the requeue returns
/// the Step, it resumes at its first Task that has not completed: its
/// completed Tasks keep their results (How Jobs Are Run "Service failure and
/// restart" steps 3 and 8 under `KEEP`; only Tasks a `RERUN` returns run
/// again).
///
/// The explicit Task sets of `--task-param` and `--tasks` keep no walk. They
/// are given for the run's selected Step, and every other Step of that run
/// is one of its dependencies, so it runs before it. A Service whose scope
/// has no Step left to run has its scope completed (`complete_scopes`),
/// and an exit after that is not a failure, so a `RERUN` observed while the
/// selected Step runs has that Step in its scope, and the requeue returns
/// it ([`ServiceManager::returned_steps`](super::services::ServiceManager::returned_steps)):
/// it runs again from its first set.
pub(super) struct TaskWalk {
    /// The iterator, past every Task taken from it.
    iter: openjd_model::StepParameterSpaceIterator,
    /// A Task taken from `iter` that has not run: the one the Step stopped
    /// at, which runs first when the walk resumes.
    next: Option<TaskParameterSet>,
    /// How many more Tasks `--maximum-tasks` allows (`i64::MAX` without it).
    remaining_tasks: i64,
    /// The adaptive chunking state: chunk items completed and their total
    /// duration in seconds.
    completed_task_count: u64,
    completed_task_duration: f64,
    /// The number of Tasks that completed.
    completed: u64,
}

impl TaskWalk {
    fn new(iter: openjd_model::StepParameterSpaceIterator, maximum_tasks: i64) -> Self {
        Self {
            iter,
            next: None,
            remaining_tasks: if maximum_tasks > 0 {
                maximum_tasks
            } else {
                i64::MAX
            },
            completed_task_count: 0,
            completed_task_duration: 0.0,
            completed: 0,
        }
    }
}

async fn execute_explicit_tasks(
    ctx: &mut RunContext,
    step: &Step,
    parameter_space: &openjd_model::job::StepParameterSpace,
    task_param_sets: &[HashMap<String, String>],
    iter: &openjd_model::StepParameterSpaceIterator,
) -> Result<TasksOutcome, RunError> {
    let mut typed_sets = Vec::with_capacity(task_param_sets.len());
    for (index, params) in task_param_sets.iter().enumerate() {
        let values = coerce_task_params(params, parameter_space)?;
        iter.validate_containment(&values)
            .map_err(|e| format!("Task parameter set {index}: {e}"))?;
        typed_sets.push(values);
    }

    for (params, values) in task_param_sets.iter().zip(&typed_sets) {
        if ctx.is_stopping() {
            break;
        }
        let lines: Vec<String> = params
            .iter()
            .map(|(name, value)| format!("{name} = {value}"))
            .collect();
        match ctx.run_task(step, Some(values), &lines).await? {
            TaskRun::Completed(_) => {}
            TaskRun::Rerun(scope) => return Ok(TasksOutcome::Rerun(scope)),
            TaskRun::Aborted => break,
        }
    }
    Ok(TasksOutcome::Done)
}

async fn execute_parameter_space_tasks(
    ctx: &mut RunContext,
    step: &Step,
    mut walk: TaskWalk,
) -> Result<TasksOutcome, RunError> {
    let is_adaptive = walk.iter.chunks_adaptive();
    let chunks_param_name = walk.iter.chunks_parameter_name().map(String::from);
    let target_runtime_seconds = adaptive_target_runtime(step, is_adaptive);

    while walk.remaining_tasks > 0 && !ctx.is_stopping() {
        let Some(task_params) = walk.next.take().or_else(|| walk.iter.next()) else {
            break;
        };
        let lines: Vec<String> = task_params
            .iter()
            .map(|(name, value)| {
                format!(
                    "{}({}) = {}",
                    name,
                    value.param_type.as_spec_str(),
                    value.value.to_display_string()
                )
            })
            .collect();
        let task_duration = match ctx.run_task(step, Some(&task_params), &lines).await? {
            TaskRun::Completed(duration) => duration,
            TaskRun::Rerun(scope) => {
                // The Task did not complete: it runs first if the walk
                // resumes.
                walk.next = Some(task_params);
                ctx.step_walks.insert(step.name.clone(), walk);
                return Ok(TasksOutcome::Rerun(scope));
            }
            TaskRun::Aborted => break,
        };
        walk.remaining_tasks -= 1;
        walk.completed = walk.completed.saturating_add(1);

        if is_adaptive && !ctx.is_stopping() {
            let chunk_items = chunks_param_name
                .as_ref()
                .and_then(|name| task_params.get(name))
                .map(|value| match &value.value {
                    openjd_expr::ExprValue::RangeExpr(range) => range.len(),
                    _ => 1,
                })
                .unwrap_or(1);
            walk.completed_task_count = walk.completed_task_count.saturating_add(chunk_items);
            walk.completed_task_duration += task_duration;
            adjust_adaptive_chunk_size(
                ctx,
                &mut walk.iter,
                walk.completed_task_count,
                walk.completed_task_duration,
                target_runtime_seconds,
            );
        }
    }
    Ok(TasksOutcome::Done)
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

fn report_result(ctx: &mut RunContext, args: &RunArgs, job: &Job) {
    println!("{}\t", ctx.timestamp());
    if ctx.session_failed.is_set() {
        println!("{}\tSession ended with errors.", ctx.timestamp());
    } else {
        println!("{}\tAll actions completed successfully!", ctx.timestamp());
    }
    println!("{}\tLocal session ended.", ctx.timestamp());

    let duration = ctx.started_at.elapsed().as_secs_f64();
    ctx.end_session(args.preserve);
    let preserved_msg: String = ctx
        .preserved_working_dirs
        .iter()
        .map(|dir| format!("\nWorking directory preserved at: {}", dir.display()))
        .collect();
    let (status, message) = if let Some(failure) = ctx.failed_services.first() {
        ("error", format!("{failure}{preserved_msg}"))
    } else if ctx.session_failed.is_set() {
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
        job_name: job.name.clone(),
        step_name: args.step.clone(),
        duration,
        chunks_run: ctx.tasks_run,
        failed_services: ctx
            .failed_services
            .iter()
            .map(|f| result::FailedService {
                name: f.name.clone(),
                document: (!matches!(f.document, Document::JobTemplate))
                    .then(|| f.document.to_string()),
                scope: f.scope.to_string(),
                reason: f.reason.clone(),
            })
            .collect(),
    };
    crate::common::print_cli_result(&result, &args.output);
}

#[cfg(test)]
mod tests {
    use super::calculate_adaptive_chunk_size;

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
