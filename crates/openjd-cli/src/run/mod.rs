// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! `openjd run` command — run a job template locally.

mod execution;
mod params;
mod result;

pub use params::{float_parameter_names, parse_cli_parameters};

use clap::Args;
use openjd_model::job::{Document, Environment, EnvironmentParameterValues, Job, Step};
use openjd_model::template::parse;
use openjd_model::types::{JobParameterValues, ModelProfile, TaskParameterSet};
use openjd_model::StepDependencyGraph;
use openjd_sessions::action::ActionState;
use openjd_sessions::path_mapping::PathMappingRule;
use openjd_sessions::session::{Session, SessionCancelHandle};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use params::*;
use result::RunResult;

type RunError = Box<dyn std::error::Error>;

struct PreparedRun {
    /// The Job combined with the attached Environment Templates: their
    /// Environments lead `job_environments`, and each Step's
    /// `environment_parameters` covers them.
    job: Job,
    /// The document of each entry of `job.job_environments`, index for
    /// index.
    environment_documents: Vec<Document>,
    param_values: JobParameterValues,
    path_rules: Vec<PathMappingRule>,
    revision_profile: ModelProfile,
}

struct RunSelection {
    selected_step_idx: Option<usize>,
    explicit_task_params: Option<Vec<HashMap<String, String>>>,
    steps_to_run: Vec<usize>,
}

struct EnteredEnvironment {
    identifier: String,
    name: String,
    symtab: openjd_expr::SerializedSymbolTable,
    /// Which Job Environment this is, and the values it was entered with;
    /// `None` for a Step Environment.
    job_environment: Option<EnteredJobEnvironment>,
}

/// The identity of an entered Job Environment and the Environment
/// parameter values the Session entered it with (Template Schemas §3.2.2).
struct EnteredJobEnvironment {
    /// Index into the combined Job's `job_environments`, which names the
    /// Environment by `(document, name)`.
    job_environment_index: usize,
    values: Option<EnvironmentParameterValues>,
}

impl EnteredJobEnvironment {
    /// Whether a Step that enters `target` can keep this entry: the same
    /// Job Environment, entered with values equal to the Step's
    /// ([`EnvironmentParameterValues::values_equal`]), or without values on
    /// both sides.
    fn matches(&self, target: &JobEnvironmentTarget<'_>) -> bool {
        self.job_environment_index == target.job_environment_index
            && match (&self.values, target.values) {
                (None, None) => true,
                (Some(entered), Some(wanted)) => entered.values_equal(wanted),
                _ => false,
            }
    }
}

/// A Job Environment a Step enters, with the Step's values for it.
struct JobEnvironmentTarget<'a> {
    /// Index into the combined Job's `job_environments`.
    job_environment_index: usize,
    env: &'a Environment,
    values: Option<&'a EnvironmentParameterValues>,
}

/// What the signal handler and the run loop share.
#[derive(Default)]
struct InterruptState {
    /// An interruption signal has been received.
    interrupted: bool,
    /// The run loop is between [`Interruption::begin_work_action`] and
    /// [`Interruption::end_work_action`]: it is entering an Environment or
    /// running a Task, as opposed to exiting an Environment.
    in_work_action: bool,
}

/// Interruption state shared between the signal handler and the run loop.
///
/// A signal cancels the action running when it arrives, through a
/// [`openjd_sessions::session::SessionCancelHandle`], so later actions (the
/// Environment exits) still run. The first signal cancels only an enter or
/// Task action: one that arrives while an Environment exit runs, or between
/// actions, cancels nothing, so that exit finishes. Every later signal
/// cancels the action running then, an exit included.
///
/// A signal can arrive after the run loop has decided to start an enter or
/// Task action but before the Session has installed that action's cancel
/// token, when the handle has nothing to cancel. The handler then retries
/// until the action can be canceled or has ended. The one lock orders the
/// two sides: the run loop begins an enter or Task action
/// ([`Self::begin_work_action`]) only while `interrupted` is false, and the
/// handler cancels and retries while holding the lock, the first signal and
/// every retry only while `in_work_action` is true, so neither reaches an
/// exit action. An action the run loop began just before a signal can still
/// start its process after the signal, and one that ends within a retry
/// interval runs to completion.
#[derive(Clone, Default)]
struct Interruption(Arc<Mutex<InterruptState>>);

impl Interruption {
    fn lock(&self) -> std::sync::MutexGuard<'_, InterruptState> {
        // The state is two flags with no invariant across a panic.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_interrupted(&self) -> bool {
        self.lock().interrupted
    }

    /// Mark the start of an enter or Task action. Returns `false`, and
    /// marks nothing, once an interruption has been received; the caller
    /// then must not start the action.
    fn begin_work_action(&self) -> bool {
        let mut state = self.lock();
        if state.interrupted {
            return false;
        }
        state.in_work_action = true;
        true
    }

    /// Mark the end of the action [`Self::begin_work_action`] started.
    fn end_work_action(&self) {
        self.lock().in_work_action = false;
    }

    /// Record a signal and cancel the running action with `cancel`, which
    /// returns whether an action was running. The first signal calls
    /// `cancel` only during an enter or Task action, so an exit it lands in
    /// finishes; a later signal always calls it. Returns `true` when the
    /// caller must retry with [`Self::retry_cancel`]: nothing was running
    /// yet, but an enter or Task action has been started.
    fn on_signal(&self, cancel: impl FnOnce() -> bool) -> bool {
        let mut state = self.lock();
        let first = !state.interrupted;
        state.interrupted = true;
        if first && !state.in_work_action {
            return false;
        }
        !cancel() && state.in_work_action
    }

    /// Retry the cancel of the enter or Task action that [`Self::on_signal`]
    /// found starting. Returns `true` while the caller must keep retrying.
    fn retry_cancel(&self, cancel: impl FnOnce() -> bool) -> bool {
        let state = self.lock();
        state.in_work_action && !cancel()
    }
}

struct RunContext {
    session: Session,
    entered_envs: Vec<EnteredEnvironment>,
    interruption: Interruption,
    started_at: Instant,
    tasks_run: usize,
    session_failed: bool,
    /// The Session's working directory, once the Session has ended with
    /// `--preserve`.
    preserved_dir: Option<PathBuf>,
}

impl RunContext {
    fn timestamp(&self) -> String {
        crate::format_log_timestamp()
    }

    fn print_action_banner(&self, label: &str) {
        println!("{}\t", self.timestamp());
        self.print_banner(label);
    }

    fn print_banner(&self, label: &str) {
        println!(
            "{}\t==============================================",
            self.timestamp()
        );
        println!("{}\t--------- {label}", self.timestamp());
        println!(
            "{}\t==============================================",
            self.timestamp()
        );
    }

    fn is_stopping(&self) -> bool {
        self.session_failed || self.interruption.is_interrupted()
    }

    /// End the Session with [`Session::cleanup`], which keeps its working
    /// directory when `preserve` (the Session's `retain_working_dir`) and
    /// removes it otherwise. A kept directory is recorded for the result.
    fn end_session(&mut self, preserve: bool) {
        if preserve {
            self.preserved_dir = Some(self.session.working_directory().to_path_buf());
        }
        self.session.cleanup();
    }

    /// Print the preserved working directory, for a run that ends with an
    /// error before its result is reported.
    fn print_preserved_dir(&self) {
        if let Some(dir) = &self.preserved_dir {
            println!("Working directory preserved at: {}", dir.display());
        }
    }

    /// Move the Session's entered Job Environments to `targets`, in order
    /// (How Jobs Are Run, Environment Parameters): exit entered Environments, from the most
    /// recently entered, until what remains is a prefix of `targets` whose
    /// every entry [`matches`](EnteredJobEnvironment::matches), then enter
    /// the rest of `targets` in order. Entering stops at the first failure
    /// or an interruption ([`is_stopping`](Self::is_stopping)), so the
    /// entered set then falls short of `targets` and the caller must not
    /// run the Step. Called between Steps, when no Step Environment is
    /// entered. Exits go through
    /// [`exit_environments_down_to`](Self::exit_environments_down_to), so
    /// an Environment entered under a wrapper is exited through its
    /// `onWrapEnvExit` while the wrapper is still entered.
    async fn move_to_job_environments(&mut self, targets: &[JobEnvironmentTarget<'_>]) {
        let kept = self
            .entered_envs
            .iter()
            .zip(targets)
            .take_while(|(entered, target)| {
                entered
                    .job_environment
                    .as_ref()
                    .is_some_and(|job_env| job_env.matches(target))
            })
            .count();
        self.exit_environments_down_to(kept).await;
        for target in &targets[kept..] {
            if self.is_stopping() {
                break;
            }
            // The Environment's own symbol table carries the symbols job
            // creation resolved for it (`Job.Name`, `Job.EnvNames`, and an
            // attached Environment's own `Param.*`). The Session builds
            // none of them, so it is passed, and kept for the exit, so
            // the enter and the exit name the same symbol table.
            self.enter_environment(
                target.env,
                &target.env.name,
                target.env.resolved_symtab.clone(),
                Some(EnteredJobEnvironment {
                    job_environment_index: target.job_environment_index,
                    values: target.values.cloned(),
                }),
            )
            .await;
        }
    }

    /// Enter `env` with `symtab`. `job_environment` names the Job
    /// Environment it is and carries its Environment parameter values
    /// (`ENV_PARAMS`), if it declares parameters; it is `None` for a Step
    /// Environment, which declares none. The values are printed after the
    /// banner, as given (before path mapping), and travel to the Session in
    /// the symbol table it enters with
    /// ([`EnvironmentParameterValues::environment_symbol_table`]).
    ///
    /// Once an interruption has been received it enters nothing and
    /// records nothing.
    async fn enter_environment(
        &mut self,
        env: &Environment,
        name: &str,
        symtab: openjd_expr::SerializedSymbolTable,
        job_environment: Option<EnteredJobEnvironment>,
    ) {
        if !self.interruption.begin_work_action() {
            return;
        }
        let values = job_environment.as_ref().and_then(|j| j.values.as_ref());
        self.print_action_banner(&format!("Entering Environment: {name}"));
        let symtab = match values {
            None => symtab,
            Some(values) => {
                println!("{}\tEnvironment parameter values:", self.timestamp());
                for (name, ty, value) in crate::common::environment_parameter_entries(values) {
                    println!("{}\t{name}({ty}) = {value}", self.timestamp());
                }
                match values.environment_symbol_table(&symtab) {
                    Ok(table) => table,
                    Err(e) => {
                        // `run` gets its Job only from `create_job`, whose
                        // values always give a symbol table (the fuzz crate's model
                        // target checks this on every Job it creates), so
                        // this is not reached; it fails the run rather than
                        // enter without the values.
                        eprintln!("ERROR: Environment setup failed: {e}");
                        self.session_failed = true;
                        self.interruption.end_work_action();
                        return;
                    }
                }
            }
        };
        let entered = self
            .session
            .enter_environment(env, &symtab, None, None)
            .await;
        self.interruption.end_work_action();
        match entered {
            Ok(identifier) => self.entered_envs.push(EnteredEnvironment {
                identifier,
                name: name.to_string(),
                symtab,
                job_environment,
            }),
            Err(e) => {
                eprintln!("ERROR: Environment setup failed: {e}");
                if let Some(code) = self.session.action_status().and_then(|s| s.exit_code) {
                    println!("{}\tProcess exited with code: {code}", self.timestamp());
                }

                // Failed enter actions remain on the Session stack and must
                // still be exited. Rejections before entry do not.
                if let Some(identifier) = self.session.environments_entered().last() {
                    if !self
                        .entered_envs
                        .iter()
                        .any(|entered| &entered.identifier == identifier)
                    {
                        self.entered_envs.push(EnteredEnvironment {
                            identifier: identifier.clone(),
                            name: name.to_string(),
                            symtab,
                            job_environment,
                        });
                    }
                }
                self.session_failed = true;
            }
        }
    }

    async fn exit_environments_down_to(&mut self, baseline: usize) {
        while self.entered_envs.len() > baseline {
            let entered = self
                .entered_envs
                .pop()
                .expect("environment count checked by loop guard");
            self.print_action_banner(&format!("Exiting Environment: {}", entered.name));
            if let Err(e) = self
                .session
                .exit_environment(&entered.identifier, Some(&entered.symtab), true, None)
                .await
            {
                eprintln!("ERROR: Environment teardown failed: {e}");
                self.session_failed = true;
            }
        }
    }

    /// Run one Task and return its duration in seconds. Once an interruption
    /// has been received it runs nothing and returns `Ok(0.0)`; callers stop
    /// at their next `is_stopping()` check.
    async fn run_task(
        &mut self,
        step: &Step,
        task_values: Option<&TaskParameterSet>,
    ) -> Result<f64, RunError> {
        if !self.interruption.begin_work_action() {
            return Ok(0.0);
        }
        let task_start = Instant::now();
        let result = self
            .session
            .run_task(
                &step.name,
                &step.script,
                task_values,
                &step.resolved_symtab,
                None,
            )
            .await;
        self.interruption.end_work_action();
        let result = result.map_err(|e| format!("Step '{}': {e}", step.name))?;
        let task_duration = task_start.elapsed().as_secs_f64();

        println!(
            "{}\tProcess exited with code: {}",
            self.timestamp(),
            result.exit_code.unwrap_or(-1)
        );
        self.tasks_run += 1;
        if result.state != ActionState::Success {
            self.session_failed = true;
        }
        Ok(task_duration)
    }

    fn record_interruption(&mut self) {
        if self.interruption.is_interrupted() {
            println!("{}\tInterruption signal received.", self.timestamp());
            self.session_failed = true;
        }
    }
}

/// Strip the `\\?\` extended-length path prefix that Rust's `canonicalize()` and
/// `current_dir()` add on Windows. Most tools (bash, Python, etc.) don't understand it.
pub fn strip_extended_prefix(path: &std::path::Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

#[derive(Args)]
#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub struct RunArgs {
    /// Path to the job template file
    pub path: PathBuf,

    /// The name of the Step to run (if omitted, runs all steps; auto-selects if only one step)
    #[arg(long)]
    pub step: Option<String>,

    /// Job parameters (Key=Value, file://path, or inline JSON '{"Key": "Value"}')
    #[arg(short = 'p', long = "job-param", alias = "parameter")]
    pub parameters: Vec<String>,

    /// Run a single task with explicit parameter values (PARAM=VALUE, repeatable).
    /// Mutually exclusive with --tasks and --maximum-tasks.
    #[arg(long = "task-param", short = 't', action = clap::ArgAction::Append, conflicts_with_all = ["tasks", "maximum_tasks"])]
    pub task_params: Vec<String>,

    /// Run specific tasks from a JSON/YAML file (file://path) or inline JSON array.
    /// Mutually exclusive with --task-param and --maximum-tasks.
    #[arg(long = "tasks", conflicts_with_all = ["task_params", "maximum_tasks"])]
    pub tasks: Option<String>,

    /// Environment Template files, attached in the order given; their
    /// Environments are entered before the Job's own (repeatable)
    #[arg(long = "environment", alias = "env")]
    pub environments: Vec<PathBuf>,

    /// Path mapping rules (file://path or inline JSON). Must have version 'pathmapping-1.0'.
    #[arg(long = "path-mapping-rules")]
    pub path_mapping_rules: Option<String>,

    /// Run dependency steps before the target step
    #[arg(long = "run-dependencies")]
    pub run_dependencies: bool,

    /// Do not run dependency steps (default)
    #[arg(long = "no-run-dependencies")]
    pub no_run_dependencies: bool,

    /// Maximum number of tasks to run (-1 for all).
    /// Mutually exclusive with --task-param and --tasks.
    #[arg(long = "maximum-tasks", default_value = "-1")]
    pub maximum_tasks: i64,

    /// Extensions to support (comma-separated or repeated). Empty string disables all.
    #[arg(long = "extensions")]
    pub extensions: Option<String>,

    /// Preserve session working directory after completion
    #[arg(long)]
    pub preserve: bool,

    /// Enable verbose logging while running the Session
    #[arg(long)]
    pub verbose: bool,

    /// How to format log output timestamps
    #[arg(long = "timestamp-format", value_parser = ["relative", "local", "utc"], default_value = "relative")]
    pub timestamp_format: String,

    /// How to format the command's output
    #[arg(long = "output", value_parser = ["human-readable", "json", "yaml"], default_value = "human-readable")]
    pub output: String,
}

#[allow(
    missing_docs,
    reason = "missing-docs burn-down: predates the lint; document these items, then delete this attribute"
)]
pub async fn execute(args: RunArgs) -> Result<(), RunError> {
    execution::execute(args).await
}

/// Resolve step dependencies transitively, returning indices in execution order.
fn resolve_step_dependencies(job: &openjd_model::job::Job, target_idx: usize) -> Vec<usize> {
    let step_name_to_idx: HashMap<String, usize> = job
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.clone(), i))
        .collect();
    let mut visited = std::collections::HashSet::new();
    let mut order = Vec::new();
    fn visit(
        job: &openjd_model::job::Job,
        idx: usize,
        name_to_idx: &HashMap<String, usize>,
        visited: &mut std::collections::HashSet<usize>,
        order: &mut Vec<usize>,
    ) {
        if !visited.insert(idx) {
            return;
        }
        if let Some(deps) = &job.steps[idx].dependencies {
            for dep in deps {
                if let Some(&dep_idx) = name_to_idx.get(&dep.depends_on) {
                    visit(job, dep_idx, name_to_idx, visited, order);
                }
            }
        }
        order.push(idx);
    }
    visit(job, target_idx, &step_name_to_idx, &mut visited, &mut order);
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_context(root: &std::path::Path, interruption: &Interruption) -> RunContext {
        let session = Session::with_config(openjd_sessions::session::SessionConfig {
            session_id: "interrupt-test".to_string(),
            job_parameter_values: HashMap::new(),
            path_mapping_rules: None,
            retain_working_dir: false,
            callback: None,
            os_env_vars: None,
            session_root_directory: Some(root.to_path_buf()),
            user: None,
            profile: None,
            cancel_token: None,
            sticky_bit_policy: Default::default(),
            debug_collect_stdout: false,
            echo_openjd_directives: true,
            limits: Default::default(),
        })
        .unwrap();
        RunContext {
            session,
            entered_envs: Vec::new(),
            interruption: interruption.clone(),
            started_at: Instant::now(),
            tasks_run: 0,
            session_failed: false,
            preserved_dir: None,
        }
    }

    /// A Job whose Job Environment's `onEnter` and whose Task run a command
    /// that does not exist, so each action fails at once on every platform.
    fn missing_command_job() -> Job {
        let yaml = r#"
specificationVersion: 'jobtemplate-2023-09'
name: J
jobEnvironments:
  - name: E
    script:
      actions:
        onEnter:
          command: openjd-cli-test-command-that-does-not-exist
steps:
  - name: S
    script:
      actions:
        onRun:
          command: openjd-cli-test-command-that-does-not-exist
"#;
        let limits = crate::common::caller_limits();
        let value =
            parse::document_string_to_object(yaml, parse::DocumentType::Yaml, &limits).unwrap();
        let template = parse::decode_job_template(value, Some(&[]), &limits).unwrap();
        let ctx = template.default_validation_context();
        openjd_model::create_job(&template, &[], &HashMap::new(), &ctx).unwrap()
    }

    #[test]
    fn observed_interruption_marks_run_failed() {
        let root = tempfile::tempdir().unwrap();
        let interruption = Interruption::default();
        let mut ctx = test_context(root.path(), &interruption);

        ctx.record_interruption();
        assert!(!ctx.session_failed);

        assert!(!interruption.on_signal(|| false));
        ctx.record_interruption();
        assert!(ctx.session_failed);
        ctx.session.cleanup();
    }

    /// `end_session` ends the Session through `cleanup()` in both modes,
    /// and with `preserve` records the directory that cleanup kept.
    #[test]
    fn end_session_cleans_up_and_keeps_a_preserved_dir() {
        for preserve in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let session = Session::with_config(openjd_sessions::session::SessionConfig {
                session_id: "end-session-test".to_string(),
                job_parameter_values: HashMap::new(),
                path_mapping_rules: None,
                retain_working_dir: preserve,
                callback: None,
                os_env_vars: None,
                session_root_directory: Some(root.path().to_path_buf()),
                user: None,
                profile: None,
                cancel_token: None,
                sticky_bit_policy: Default::default(),
                debug_collect_stdout: false,
                echo_openjd_directives: true,
                limits: Default::default(),
            })
            .unwrap();
            let dir = session.working_directory().to_path_buf();
            let mut ctx = RunContext {
                session,
                entered_envs: Vec::new(),
                interruption: Interruption::default(),
                started_at: Instant::now(),
                tasks_run: 0,
                session_failed: false,
                preserved_dir: None,
            };

            ctx.end_session(preserve);

            assert_eq!(
                ctx.session.state(),
                openjd_sessions::session::SessionState::Ended,
                "preserve={preserve}"
            );
            assert_eq!(dir.is_dir(), preserve, "preserve={preserve}");
            assert_eq!(
                ctx.preserved_dir.as_deref(),
                preserve.then_some(dir.as_path()),
                "preserve={preserve}"
            );
        }
    }

    #[test]
    fn cancel_runs_under_the_interruption_lock() {
        // The handler's cancel must hold the lock that `begin_work_action`
        // and `end_work_action` take, or a retry could cancel an exit that
        // started after the work action ended.
        let interruption = Interruption::default();
        assert!(interruption.begin_work_action());
        assert!(interruption.on_signal(|| {
            assert!(interruption.0.try_lock().is_err());
            false
        }));
        let mut called = false;
        assert!(!interruption.retry_cancel(|| {
            assert!(interruption.0.try_lock().is_err());
            called = true;
            true
        }));
        assert!(called);
    }

    #[tokio::test]
    async fn work_actions_mark_their_start_and_end() {
        let root = tempfile::tempdir().unwrap();
        let interruption = Interruption::default();
        let mut ctx = test_context(root.path(), &interruption);
        let job = missing_command_job();
        let env = &job.job_environments.as_ref().unwrap()[0];

        ctx.enter_environment(env, &env.name, env.resolved_symtab.clone(), None)
            .await;
        assert!(ctx.session.action_status().is_some(), "the enter ran");
        assert!(!interruption.lock().in_work_action);
        ctx.session.cleanup();

        let mut ctx = test_context(root.path(), &interruption);
        let _ = ctx.run_task(&job.steps[0], None).await;
        assert!(ctx.session.action_status().is_some(), "the Task ran");
        assert!(!interruption.lock().in_work_action);
        ctx.session.cleanup();
    }

    #[tokio::test]
    async fn no_work_action_starts_after_a_signal() {
        let root = tempfile::tempdir().unwrap();
        let interruption = Interruption::default();
        let mut ctx = test_context(root.path(), &interruption);
        let job = missing_command_job();
        let env = &job.job_environments.as_ref().unwrap()[0];
        assert!(!interruption.on_signal(|| false));

        ctx.enter_environment(env, &env.name, env.resolved_symtab.clone(), None)
            .await;
        assert!(ctx.entered_envs.is_empty());
        assert_eq!(ctx.run_task(&job.steps[0], None).await.unwrap(), 0.0);
        assert_eq!(ctx.tasks_run, 0);
        assert!(ctx.session.action_status().is_none(), "no action ran");
        assert!(!interruption.lock().in_work_action);
        ctx.session.cleanup();
    }

    #[test]
    fn signal_cancels_the_running_work_action() {
        let interruption = Interruption::default();
        assert!(interruption.begin_work_action());
        let mut calls = 0;
        assert!(!interruption.on_signal(|| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 1);
        assert!(interruption.is_interrupted());
    }

    #[test]
    fn first_signal_outside_a_work_action_cancels_nothing() {
        // An Environment exit (between Steps or at teardown) or no action
        // at all is running: the first signal lets it finish.
        let interruption = Interruption::default();
        let mut called = false;
        assert!(!interruption.on_signal(|| {
            called = true;
            true
        }));
        assert!(!called);
        assert!(interruption.is_interrupted());
    }

    #[test]
    fn later_signal_cancels_a_running_exit() {
        let interruption = Interruption::default();
        assert!(interruption.begin_work_action());
        assert!(!interruption.on_signal(|| true));
        interruption.end_work_action();
        // The run loop now exits Environments; each later signal cancels
        // the exit running then, without a retry.
        for _ in 0..2 {
            let mut calls = 0;
            assert!(!interruption.on_signal(|| {
                calls += 1;
                true
            }));
            assert_eq!(calls, 1);
        }
        // A later signal that finds nothing running does not retry.
        assert!(!interruption.on_signal(|| false));
    }

    #[test]
    fn second_signal_after_a_first_outside_work_cancels_the_exit() {
        // The first signal landed in an exit and canceled nothing; the
        // second cancels the exit running then.
        let interruption = Interruption::default();
        assert!(!interruption.on_signal(|| panic!("the first signal must not cancel an exit")));
        let mut calls = 0;
        assert!(!interruption.on_signal(|| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 1);
    }

    #[test]
    fn signal_between_actions_needs_no_retry() {
        // No action running and none starting: the run loop sees the flag
        // before it starts another enter or Task action.
        let interruption = Interruption::default();
        assert!(!interruption.on_signal(|| false));
        assert!(!interruption.begin_work_action());
    }

    #[test]
    fn signal_before_a_started_work_action_installs_its_token_retries() {
        let interruption = Interruption::default();
        assert!(interruption.begin_work_action());
        // The Session has not installed the action's token yet.
        assert!(interruption.on_signal(|| false));
        assert!(interruption.retry_cancel(|| false));
        // The token is installed: the retry delivers the cancel and stops.
        assert!(!interruption.retry_cancel(|| true));
    }

    #[test]
    fn retry_stops_once_the_work_action_ends_and_never_reaches_an_exit() {
        let interruption = Interruption::default();
        assert!(interruption.begin_work_action());
        assert!(interruption.on_signal(|| false));
        interruption.end_work_action();
        // The run loop now exits Environments; a retry must not cancel the
        // exit action that is running.
        let mut called = false;
        assert!(!interruption.retry_cancel(|| {
            called = true;
            true
        }));
        assert!(!called);
    }
}
