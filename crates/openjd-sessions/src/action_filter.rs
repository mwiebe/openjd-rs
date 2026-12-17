// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Action monitoring filter — parses openjd directives from stdout lines.
//!
//! Mirrors Python `_action_filter.py`.

use regex::Regex;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};

/// The values and lines to redact from the output of the actions that share
/// one [`SharedRedactions`].
#[derive(Debug, Default)]
pub(crate) struct RedactionSet {
    /// Substrings replaced with `********` wherever they appear.
    pub(crate) values: HashSet<String>,
    /// Whole lines replaced with `********` (the inner lines of a multi-line
    /// value).
    pub(crate) lines: HashSet<String>,
}

/// One redaction set shared by the filters of every action of a Session
/// whose actions can run at the same time: a Service Session, whose `onRun`
/// and `onHealthCheck` invocations do (service-session.md). A value one
/// filter registers is redacted, in every form that filter holds it, from
/// the next line every one of them processes, including the filters of the
/// actions that run later.
pub(crate) type SharedRedactions = Arc<Mutex<RedactionSet>>;

/// The kind of an openjd directive message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionMessageKind {
    /// `openjd_progress`: the action's percent complete.
    Progress,
    /// `openjd_status`: a status message.
    Status,
    /// `openjd_fail`: a failure message.
    Fail,
    /// `openjd_env`: set an environment variable.
    Env,
    /// `openjd_redacted_env`: set an environment variable and redact its value.
    RedactedEnv,
    /// `openjd_unset_env`: unset an environment variable.
    UnsetEnv,
    /// `openjd_session_runtime_loglevel`: change the session's log level.
    SessionRuntimeLoglevel,
    /// `openjd_service_ready: <message>` (RFC 0009).
    ServiceReady,
}

/// The value associated with a directive callback.
#[derive(Debug, Clone, PartialEq)]
pub enum ActionMessageValue {
    /// A progress percentage.
    Float(f64),
    /// A message, the name of a variable to unset, or the error that
    /// canceled a malformed directive.
    String(String),
    /// A variable to set.
    EnvVar {
        /// The variable's name.
        name: String,
        /// The variable's value.
        value: String,
    },
    /// A log level.
    LogLevel(u32),
}

/// A parsed callback from the filter.
#[derive(Debug, Clone, PartialEq)]
pub struct FilterCallback {
    /// The directive.
    pub kind: ActionMessageKind,
    /// The directive's argument.
    pub value: ActionMessageValue,
    /// Whether the directive was malformed, so the action is canceled.
    pub cancel: bool,
}

const OPENJD_PREFIX: &str = "openjd_";

/// Known directive names mapped to their kind.
fn parse_directive(line: &str) -> Option<(ActionMessageKind, &str)> {
    let rest = line.strip_prefix(OPENJD_PREFIX)?;
    let colon_pos = rest.find(": ")?;
    let kind_str = &rest[..colon_pos];
    let payload = &rest[colon_pos + 2..];
    if payload.is_empty() {
        return None;
    }
    let kind = match kind_str {
        "progress" => ActionMessageKind::Progress,
        "status" => ActionMessageKind::Status,
        "fail" => ActionMessageKind::Fail,
        "env" => ActionMessageKind::Env,
        "redacted_env" => ActionMessageKind::RedactedEnv,
        "unset_env" => ActionMessageKind::UnsetEnv,
        "session_runtime_loglevel" => ActionMessageKind::SessionRuntimeLoglevel,
        "service_ready" => ActionMessageKind::ServiceReady,
        _ => return None,
    };
    Some((kind, payload))
}

/// Check if a line is a near-miss malformed env command (wrong case, missing space, etc.).
fn is_malformed_env_command(line: &str) -> bool {
    let lower = line.trim_start().to_lowercase();
    // Require the directive name to be followed by a colon (with or without space)
    // or end-of-string, to avoid false positives on lines like "openjd_environment_setup".
    lower.starts_with("openjd_env:")
        || lower.starts_with("openjd_env ")
        || lower == "openjd_env"
        || lower.starts_with("openjd_redacted_env:")
        || lower.starts_with("openjd_redacted_env ")
        || lower == "openjd_redacted_env"
        || lower.starts_with("openjd_unset_env:")
        || lower.starts_with("openjd_unset_env ")
        || lower == "openjd_unset_env"
}

static ENVVAR_SET_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^"?[A-Za-z_][A-Za-z0-9_]*=.*$"#).unwrap());

static ENVVAR_UNSET_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());

/// A Session's values to redact, shared with every action it runs, which
/// grows while they run (RFC 0014: a daemon runs alongside the Session's
/// other actions, and either may ask to redact a value the other prints).
/// Only ever appended to.
pub(crate) type LiveRedactions = std::sync::Arc<std::sync::Mutex<RedactionLog>>;

/// The values of a [`LiveRedactions`], each once, in the order first
/// recorded: a daemon whose health check prints the same value on every
/// invocation adds it once.
#[derive(Debug, Default)]
pub(crate) struct RedactionLog {
    values: Vec<String>,
    seen: HashSet<String>,
}

impl RedactionLog {
    /// Record `value`, unless it is empty or already recorded.
    pub(crate) fn push(&mut self, value: String) {
        if !value.is_empty() && self.seen.insert(value.clone()) {
            self.values.push(value);
        }
    }

    /// Record each of `values`.
    pub(crate) fn extend(&mut self, values: impl IntoIterator<Item = String>) {
        for value in values {
            self.push(value);
        }
    }

    /// The recorded values, in the order first recorded.
    pub(crate) fn values(&self) -> &[String] {
        &self.values
    }
}

/// Action monitoring filter that parses openjd directives from output lines.
///
/// Mirrors Python's `ActionMonitoringFilter`.
pub struct ActionFilter {
    session_id: String,
    echo_openjd_directives: bool,
    redactions_enabled: bool,
    redacted_values: HashSet<String>,
    redacted_lines: HashSet<String>,
    /// The set this filter shares with the filters of the Session's other
    /// actions, when it has one: every value it registers is added there
    /// too, and everything in it is redacted.
    shared_redactions: Option<SharedRedactions>,
    log_level: u32,
    /// The action name every output line (and process-control line) of this
    /// action is attributed to in the log, when the action runs concurrently
    /// with another action of the Session. See `session_action_log!`.
    action_tag: Option<String>,
    /// The Session-wide tag every record of this action carries, when the
    /// Session's log is merged with others' (see
    /// [`LogTag::session`](crate::logging::LogTag::session)).
    session_tag: Option<String>,
    /// A list to take new redacted values from before each line, and how
    /// many of its entries were taken.
    live_redactions: Option<(LiveRedactions, usize)>,
}

impl ActionFilter {
    /// A filter for `session_id`'s action output. `echo_openjd_directives`
    /// keeps directive lines in the log; `redactions_enabled` is whether the
    /// `REDACTED_ENV_VARS` extension is enabled (a malformed
    /// `openjd_redacted_env` then warns instead of canceling the action).
    pub fn new(session_id: &str, echo_openjd_directives: bool, redactions_enabled: bool) -> Self {
        Self {
            session_id: session_id.to_string(),
            echo_openjd_directives,
            redactions_enabled,
            redacted_values: HashSet::new(),
            redacted_lines: HashSet::new(),
            shared_redactions: None,
            log_level: 20, // INFO
            action_tag: None,
            session_tag: None,
            live_redactions: None,
        }
    }

    /// Redact, from every line filtered from now on, each value `live`
    /// holds when the line is filtered.
    pub(crate) fn set_live_redactions(&mut self, live: LiveRedactions) {
        self.live_redactions = Some((live, 0));
        self.take_live_redactions();
    }

    /// A filter for the same action's output read after its process
    /// exited (a daemon's drain, `subprocess::drain_after_exit`): the same
    /// settings, values to redact, shared redaction set and live list.
    pub(crate) fn fork(&self) -> ActionFilter {
        ActionFilter {
            session_id: self.session_id.clone(),
            echo_openjd_directives: self.echo_openjd_directives,
            redactions_enabled: self.redactions_enabled,
            redacted_values: self.redacted_values.clone(),
            redacted_lines: self.redacted_lines.clone(),
            shared_redactions: self.shared_redactions.clone(),
            log_level: self.log_level,
            action_tag: self.action_tag.clone(),
            session_tag: self.session_tag.clone(),
            live_redactions: self.live_redactions.clone(),
        }
    }

    /// Put `value` on the live list of values to redact, so every action
    /// that reads the list redacts it from its next line; without a live
    /// list, redact it from this filter's own later lines.
    pub(crate) fn push_live_redaction(&mut self, value: String) {
        match &self.live_redactions {
            Some((live, _)) => live.lock().unwrap_or_else(|p| p.into_inner()).push(value),
            None => {
                if !value.is_empty() {
                    self.redacted_values.insert(value);
                }
            }
        }
    }

    fn take_live_redactions(&mut self) {
        let Some((live, taken)) = &mut self.live_redactions else {
            return;
        };
        let log = live.lock().unwrap_or_else(|p| p.into_inner());
        let values = log.values();
        if let Some(new) = values.get(*taken..) {
            self.redacted_values.extend(new.iter().cloned());
        }
        *taken = values.len();
    }

    /// Attribute this action's log records to `tag` (Template Schemas
    /// §9.7.1 rule 3). `None` (the default) leaves them untagged.
    pub fn set_action_tag(&mut self, tag: Option<String>) {
        self.action_tag = tag;
    }

    /// The action tag set with [`set_action_tag`](Self::set_action_tag).
    pub fn action_tag(&self) -> Option<&str> {
        self.action_tag.as_deref()
    }

    /// Prefix every record of this action with the Session-wide `tag` (see
    /// [`SessionConfig::log_tag`](crate::session::SessionConfig::log_tag)).
    /// `None` (the default) adds no session tag.
    pub fn set_session_tag(&mut self, tag: Option<String>) {
        self.session_tag = tag;
    }

    /// The session tag set with [`set_session_tag`](Self::set_session_tag).
    pub fn session_tag(&self) -> Option<&str> {
        self.session_tag.as_deref()
    }

    /// The attribution of this action's records: its session and action
    /// tags together, as the subprocess loop applies them to every line.
    pub fn log_tag(&self) -> crate::logging::LogTag<'_> {
        crate::logging::LogTag {
            session: self.session_tag(),
            action: self.action_tag(),
        }
    }

    /// Current minimum log level for command output (10=DEBUG, 20=INFO, 30=WARNING, 40=ERROR).
    pub fn min_log_level(&self) -> u32 {
        self.log_level
    }

    /// Seed the filter with previously collected redacted values.
    pub fn add_redacted_values(&mut self, values: &[String]) {
        for v in values {
            if !v.is_empty() {
                self.insert_redacted_value(v.clone());
            }
        }
    }

    /// Share `set` with the filters of the Session's other actions
    /// ([`SharedRedactions`]). The values this filter already holds are
    /// added to it.
    pub(crate) fn set_shared_redactions(&mut self, set: SharedRedactions) {
        {
            let mut shared = lock_redactions(&set);
            shared.values.extend(self.redacted_values.iter().cloned());
            shared.lines.extend(self.redacted_lines.iter().cloned());
        }
        self.shared_redactions = Some(set);
    }

    fn insert_redacted_value(&mut self, value: String) {
        if let Some(set) = &self.shared_redactions {
            lock_redactions(set).values.insert(value.clone());
        }
        self.redacted_values.insert(value);
    }

    fn insert_redacted_line(&mut self, line: String) {
        if let Some(set) = &self.shared_redactions {
            lock_redactions(set).lines.insert(line.clone());
        }
        self.redacted_lines.insert(line);
    }

    /// Process a log line. Returns (callbacks, pass_through, modified_message).
    /// - callbacks: directives parsed from the line
    /// - pass_through: whether the message should be kept in the log
    /// - modified_message: the message after redaction/error annotation
    pub fn filter_message(
        &mut self,
        message: &str,
        session_id: &str,
    ) -> (Vec<FilterCallback>, bool, String) {
        if session_id != self.session_id {
            return (vec![], true, message.to_string());
        }
        self.take_live_redactions();

        let mut callbacks = Vec::new();
        let mut msg = message.to_string();
        let mut pass_through = true;

        if let Some((kind, payload)) = parse_directive(message) {
            match kind {
                ActionMessageKind::Progress => match self.handle_progress(payload) {
                    Ok(cb) => callbacks.push(cb),
                    Err(err) => {
                        msg = format!("{message} -- ERROR: {err}");
                        return (callbacks, true, self.apply_redaction(&msg));
                    }
                },
                // The status and failure texts travel beyond the log — into
                // `ActionStatus`, a Service failure's reason, the Results —
                // so a redacted value is removed from them here, as from the
                // echoed line.
                ActionMessageKind::Status => {
                    callbacks.push(FilterCallback {
                        kind: ActionMessageKind::Status,
                        value: ActionMessageValue::String(self.apply_redaction(payload)),
                        cancel: false,
                    });
                }
                ActionMessageKind::Fail => {
                    callbacks.push(FilterCallback {
                        kind: ActionMessageKind::Fail,
                        value: ActionMessageValue::String(self.apply_redaction(payload)),
                        cancel: false,
                    });
                }
                ActionMessageKind::Env => match self.handle_env(payload) {
                    Ok(cb) => callbacks.push(cb),
                    Err(err) => {
                        msg = format!("{message} -- ERROR: {err}");
                        callbacks.push(FilterCallback {
                            kind: ActionMessageKind::Env,
                            value: ActionMessageValue::String(err),
                            cancel: true,
                        });
                        return (callbacks, true, self.apply_redaction(&msg));
                    }
                },
                ActionMessageKind::RedactedEnv => {
                    let (cbs, new_msg) = self.handle_redacted_env(payload, message);
                    callbacks.extend(cbs);
                    msg = new_msg;
                    // The line itself has already been redacted by
                    // `handle_redacted_env` (the secret is replaced with
                    // `********`), so it is safe to display when echoing is
                    // enabled. Treat the same as other directives:
                    // `pass_through = echo_openjd_directives`. Matches Python's
                    // `_action_filter.py`, which routes every recognised
                    // directive — including `openjd_redacted_env` — through
                    // `return not self._suppress_filtered`.
                    pass_through = self.echo_openjd_directives;
                    return (callbacks, pass_through, msg);
                }
                ActionMessageKind::UnsetEnv => match self.handle_unset_env(payload) {
                    Ok(cb) => callbacks.push(cb),
                    Err(err) => {
                        msg = format!("{message} -- ERROR: {err}");
                        callbacks.push(FilterCallback {
                            kind: ActionMessageKind::UnsetEnv,
                            value: ActionMessageValue::String(err),
                            cancel: true,
                        });
                        return (callbacks, true, self.apply_redaction(&msg));
                    }
                },
                ActionMessageKind::SessionRuntimeLoglevel => {
                    if let Some(cb) = self.handle_loglevel(payload) {
                        callbacks.push(cb);
                    }
                }
                ActionMessageKind::ServiceReady => {
                    // RFC 0009: the message is informational; whether it is
                    // honored (the STDOUT health check of a Service's onRun) is the
                    // consumer's decision, like `Status` — and, like `Status`, it
                    // travels into the health state and the `is READY: …` log
                    // line, so it is redacted here.
                    callbacks.push(FilterCallback {
                        kind: ActionMessageKind::ServiceReady,
                        value: ActionMessageValue::String(self.apply_redaction(payload)),
                        cancel: false,
                    });
                }
            }
            pass_through = self.echo_openjd_directives;
        } else {
            // Check for "almost" matching env commands
            if is_malformed_env_command(message) {
                let err = format!(
                    "Open Job Description: Incorrectly formatted openjd env command ({message})"
                );
                msg = format!("{message} -- ERROR: {err}");
                callbacks.push(FilterCallback {
                    kind: ActionMessageKind::Fail,
                    value: ActionMessageValue::String(err),
                    cancel: true,
                });
                return (callbacks, true, self.apply_redaction(&msg));
            }
        }

        msg = self.apply_redaction(&msg);
        (callbacks, pass_through, msg)
    }

    /// Apply redaction to a message string: this filter's values and lines,
    /// and those of its [`SharedRedactions`], if it has one.
    pub fn apply_redaction(&self, message: &str) -> String {
        match &self.shared_redactions {
            None => redact(message, &self.redacted_values, &self.redacted_lines),
            Some(set) => {
                let shared = lock_redactions(set);
                // Every value this filter registers is in the shared set
                // too (`insert_redacted_value`), and so is every value it
                // held when the set was shared (`set_shared_redactions`).
                redact(message, &shared.values, &shared.lines)
            }
        }
    }

    /// Get the set of redacted values collected during filtering.
    #[allow(dead_code)]
    pub fn redacted_values(&self) -> &HashSet<String> {
        &self.redacted_values
    }

    fn handle_progress(&self, payload: &str) -> Result<FilterCallback, String> {
        let trimmed = payload.trim();
        match trimmed.parse::<f64>() {
            Ok(v) if (0.0..=100.0).contains(&v) => Ok(FilterCallback {
                kind: ActionMessageKind::Progress,
                value: ActionMessageValue::Float(v),
                cancel: false,
            }),
            _ => Err(
                "Progress must be a floating point value between 0.0 and 100.0, inclusive."
                    .to_string(),
            ),
        }
    }

    fn parse_env_variable(message: &str) -> Result<(String, String), String> {
        let trimmed = message.trim_start();
        if !ENVVAR_SET_REGEX.is_match(trimmed) {
            if trimmed.contains('=') {
                return Err("Failed to parse environment variable assignment.".to_string());
            }
            return Err("Failed to parse environment variable assignment.".to_string());
        }

        // Handle JSON-encoded format
        if trimmed.starts_with('"') {
            let decoded: String =
                serde_json::from_str(trimmed).map_err(|e| format!("JSON decode error: {e}"))?;
            let (name, value) = decoded
                .split_once('=')
                .ok_or("Failed to parse environment variable assignment.")?;
            // The JSON branch decodes after the regex match, so escapes like
            // \u0000 bypass the regex. Validate the decoded name and value.
            Self::reject_nul(name, value)?;
            return Ok((name.to_string(), value.to_string()));
        }

        let (name, value) = trimmed
            .split_once('=')
            .ok_or("Failed to parse environment variable assignment.")?;
        Self::reject_nul(name, value)?;
        Ok((name.to_string(), value.to_string()))
    }

    /// Reject a NUL byte in an environment variable name or value.
    ///
    /// A NUL cannot be represented in a POSIX `execve` envp array or a Windows
    /// environment block.  Accepting one silently poisons the session's
    /// environment map and causes every subsequent `Command::spawn` to fail
    /// with `"nul byte found in provided data"` — including the environment's
    /// own `onExit` teardown, which is a denial-of-cleanup.
    fn reject_nul(name: &str, value: &str) -> Result<(), String> {
        if name.contains('\0') {
            return Err(
                "Environment variable name contains a NUL byte and cannot be set.".to_string(),
            );
        }
        if value.contains('\0') {
            return Err(format!(
                "Environment variable '{}' value contains a NUL byte and cannot be set.",
                name
            ));
        }
        Ok(())
    }

    fn handle_env(&self, payload: &str) -> Result<FilterCallback, String> {
        let (name, value) = Self::parse_env_variable(payload)?;
        Ok(FilterCallback {
            kind: ActionMessageKind::Env,
            value: ActionMessageValue::EnvVar { name, value },
            cancel: false,
        })
    }

    fn handle_unset_env(&self, payload: &str) -> Result<FilterCallback, String> {
        let trimmed = payload.trim_start();
        if !ENVVAR_UNSET_REGEX.is_match(trimmed) {
            return Err("Failed to parse environment variable name.".to_string());
        }
        Ok(FilterCallback {
            kind: ActionMessageKind::UnsetEnv,
            value: ActionMessageValue::String(trimmed.to_string()),
            cancel: false,
        })
    }

    fn handle_loglevel(&mut self, payload: &str) -> Option<FilterCallback> {
        let level = match payload.trim().to_uppercase().as_str() {
            "DEBUG" => 10,
            "INFO" => 20,
            "WARNING" => 30,
            "ERROR" => 40,
            _ => return None,
        };
        self.log_level = level;
        Some(FilterCallback {
            kind: ActionMessageKind::SessionRuntimeLoglevel,
            value: ActionMessageValue::LogLevel(level),
            cancel: false,
        })
    }

    fn handle_redacted_env(
        &mut self,
        payload: &str,
        original_message: &str,
    ) -> (Vec<FilterCallback>, String) {
        let trimmed = payload.trim_start();
        let mut callbacks = Vec::new();

        let parse_result = Self::parse_env_variable(trimmed);

        match &parse_result {
            Ok((name, value)) => {
                // Add value to redaction set
                if !value.is_empty() {
                    self.insert_redacted_value(value.clone());
                    // Put it on the Session's live list now, as the line is
                    // filtered, so an action running beside this one (a
                    // daemon) redacts it from its next line; the message
                    // that also carries it reaches the Session later.
                    if self.redactions_enabled {
                        if let Some((live, _)) = &self.live_redactions {
                            live.lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push(value.clone());
                        }
                    }
                    // Handle multiline values
                    let parts: Vec<&str> = value.split('\n').collect();
                    for (i, part) in parts.iter().enumerate() {
                        if !part.is_empty() {
                            if i == 0 || i == parts.len() - 1 {
                                self.insert_redacted_value(part.to_string());
                            } else {
                                self.insert_redacted_line(part.to_string());
                            }
                        }
                    }
                }

                if !self.redactions_enabled {
                    // The directive is dropped (the Session sets no variable
                    // under this document's profile), but the line is still
                    // redacted below, so without a notice the author sees
                    // `NAME=********` and believes the variable was set. Say
                    // so in the action's own output stream — a WARN
                    // `COMMAND_OUTPUT` record, as Python's `_action_filter.py`
                    // does — naming the variable only, never its value. It
                    // carries the action's tags like every other line of the
                    // action, and honors `openjd_session_runtime_loglevel`
                    // like the command output it accompanies.
                    if self.log_level <= 30 {
                        crate::session_tagged_log!(
                            warn,
                            &self.session_id,
                            self.log_tag(),
                            crate::logging::LogContent::COMMAND_OUTPUT,
                            "Received openjd_redacted_env for '{}' but the REDACTED_ENV_VARS \
                             extension is not declared; the variable is not set.",
                            name
                        );
                    }
                    // Still notify session about the redacted value for log redaction,
                    // but don't set the env var (handled by session based on extension flag)
                    callbacks.push(FilterCallback {
                        kind: ActionMessageKind::RedactedEnv,
                        value: ActionMessageValue::EnvVar {
                            name: name.clone(),
                            value: value.clone(),
                        },
                        cancel: false,
                    });
                    let msg = self.redact_env_message(original_message, trimmed);
                    return (callbacks, msg);
                }

                // Set env var via callback
                callbacks.push(FilterCallback {
                    kind: ActionMessageKind::RedactedEnv,
                    value: ActionMessageValue::EnvVar {
                        name: name.clone(),
                        value: value.clone(),
                    },
                    cancel: false,
                });
                let msg = self.redact_env_message(original_message, trimmed);
                (callbacks, msg)
            }
            Err(_) => {
                // Invalid format — still redact what we can
                if let Some(eq_pos) = trimmed.find('=') {
                    let val = &trimmed[eq_pos + 1..];
                    if !val.is_empty() {
                        self.insert_redacted_value(val.to_string());
                    }
                } else if !trimmed.is_empty() {
                    self.insert_redacted_value(trimmed.to_string());
                }

                let msg = self.redact_env_message(original_message, trimmed);

                if self.redactions_enabled {
                    // When REDACTED_ENV_VARS extension is enabled, malformed
                    // redacted_env directives are warnings — no env var is set
                    // but the action is NOT canceled (matches Python behavior).
                    log::warn!(
                        target: "openjd.sessions",
                        "Malformed openjd_redacted_env command: invalid format. No environment variable will be set."
                    );
                } else {
                    callbacks.push(FilterCallback {
                        kind: ActionMessageKind::Env,
                        value: ActionMessageValue::String(
                            "Failed to parse environment variable assignment.".to_string(),
                        ),
                        cancel: true,
                    });
                }
                (callbacks, msg)
            }
        }
    }

    /// Redact the value portion of a redacted_env message.
    fn redact_env_message(&self, original: &str, payload: &str) -> String {
        if let Some(eq_pos) = payload.find('=') {
            let prefix_end = original.find(payload).unwrap_or(0) + eq_pos + 1;
            format!("{}********", &original[..prefix_end])
        } else {
            // No equals sign — redact everything after the prefix
            let token = "openjd_redacted_env: ";
            if let Some(pos) = original.find(token) {
                format!("{}********", &original[..pos + token.len()])
            } else {
                "openjd_redacted_env: ********".to_string()
            }
        }
    }
}

fn lock_redactions(set: &SharedRedactions) -> std::sync::MutexGuard<'_, RedactionSet> {
    set.lock().unwrap_or_else(|p| p.into_inner())
}

/// Replace every occurrence of each of `values`, and each whole line of
/// `lines`, in `message` with `********`.
fn redact(message: &str, values: &HashSet<String>, lines: &HashSet<String>) -> String {
    if values.is_empty() && lines.is_empty() {
        return message.to_string();
    }

    // Check line-level redaction
    if lines.contains(message) {
        return "********".to_string();
    }

    // Find all byte-offset segments to redact
    let mut segments: Vec<(usize, usize)> = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        // Step past the match's first char, not one byte: a value that
        // starts with a multibyte char would put `start` mid-char and
        // panic the slice. Stepping one char still finds overlapping
        // matches.
        let first_len = value.chars().next().map_or(1, char::len_utf8);
        let mut start = 0;
        while let Some(pos) = message[start..].find(value.as_str()) {
            let abs_pos = start + pos;
            segments.push((abs_pos, abs_pos + value.len()));
            start = abs_pos + first_len;
        }
    }

    if segments.is_empty() {
        return message.to_string();
    }

    // Sort and merge overlapping segments
    segments.sort();
    let mut merged = vec![segments[0]];
    for &(s, e) in &segments[1..] {
        let last = merged.last_mut().unwrap();
        if s <= last.1 {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }

    // Apply redactions from end to start using byte offsets
    let mut result = message.to_string();
    for &(s, e) in merged.iter().rev() {
        result.replace_range(s..e, "********");
    }
    result
}

/// Redact sensitive information in command strings before execution.
///
/// Mirrors Python `redact_openjd_redacted_env_requests`.
pub fn redact_openjd_redacted_env_requests(command: &str) -> String {
    let token = "openjd_redacted_env:";
    match command.find(token) {
        None => command.to_string(),
        Some(pos) => format!("{} ********", &command[..pos + token.len()]),
    }
}

#[cfg(test)]
mod tests {
    /// A value recorded twice, or empty, is kept once, or not at all, in
    /// the order first recorded.
    #[test]
    fn a_redaction_log_keeps_each_value_once() {
        let mut log = RedactionLog::default();
        log.push("b".into());
        log.extend(["a".to_string(), "b".to_string(), String::new()]);
        log.push("a".into());
        assert_eq!(log.values(), ["b".to_string(), "a".to_string()]);
    }

    /// A filter given a live list redacts a value appended to it after the
    /// filter was made, from the next line.
    #[test]
    fn a_live_list_redacts_values_appended_later() {
        let live = LiveRedactions::default();
        let mut f = ActionFilter::new("s", false, true);
        f.set_live_redactions(live.clone());
        assert_eq!(f.filter_message("x hush1", "s").2, "x hush1");
        live.lock().unwrap().push("hush1".into());
        assert_eq!(f.filter_message("x hush1", "s").2, "x ********");
    }

    /// A value an action asks to redact is on the live list as soon as its
    /// line is filtered, so another action's filter redacts it from its next
    /// line, before the message carrying it reaches the Session; not when
    /// redactions are off.
    #[test]
    fn a_redacted_env_line_puts_its_value_on_the_live_list_at_once() {
        let live = LiveRedactions::default();
        let mut task = ActionFilter::new("s", false, true);
        task.set_live_redactions(live.clone());
        let mut daemon = ActionFilter::new("s", false, true);
        daemon.set_live_redactions(live.clone());
        task.filter_message("openjd_redacted_env: K=sekrit5", "s");
        assert_eq!(daemon.filter_message("x sekrit5", "s").2, "x ********");

        let off = LiveRedactions::default();
        let mut task = ActionFilter::new("s", false, false);
        task.set_live_redactions(off.clone());
        task.filter_message("openjd_redacted_env: K=sekrit6", "s");
        assert!(off.lock().unwrap().values().is_empty());
    }

    use super::*;

    #[test]
    fn action_tag_defaults_to_none_and_round_trips() {
        let mut f = ActionFilter::new("sid", true, false);
        assert_eq!(f.action_tag(), None);
        f.set_action_tag(Some("onHealthCheck".into()));
        assert_eq!(f.action_tag(), Some("onHealthCheck"));
        f.set_action_tag(None);
        assert_eq!(f.action_tag(), None);
    }

    fn make_filter(echo: bool, redactions_enabled: bool) -> ActionFilter {
        ActionFilter::new("foo", echo, redactions_enabled)
    }

    // === directives suppressed when echo_openjd_directives=false ===

    /// A redacted value starting with a multibyte char panicked the scan
    /// (it stepped one byte into the char). Found by the
    /// `sessions_directives` fuzz target.
    #[test]
    fn test_redaction_of_multibyte_leading_value() {
        let mut f = make_filter(true, true);
        let (_, _, msg) = f.filter_message("openjd_redacted_env: K=éé", "foo");
        assert_eq!(msg, "openjd_redacted_env: K=********");
        let (_, _, msg) = f.filter_message("aééé é", "foo");
        assert_eq!(msg, "a******** é");
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_progress() {
        let mut f = make_filter(false, false);
        let (cbs, pass, _) = f.filter_message("openjd_progress: 50.0", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Progress);
        assert_eq!(cbs[0].value, ActionMessageValue::Float(50.0));
        assert!(!cbs[0].cancel);
        assert!(!pass, "Directive should not pass through when echo is off");
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_status() {
        let mut f = make_filter(false, false);
        let (cbs, pass, _) = f.filter_message("openjd_status: a status string", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Status);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::String("a status string".into())
        );
        assert!(!pass);
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_fail() {
        let mut f = make_filter(false, false);
        let (cbs, pass, _) = f.filter_message("openjd_fail: an error message", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Fail);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::String("an error message".into())
        );
        assert!(!pass);
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_env() {
        let mut f = make_filter(false, false);
        let (cbs, pass, _) = f.filter_message("openjd_env: foo=bar", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Env);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "foo".into(),
                value: "bar".into()
            }
        );
        assert!(!pass);
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_env_allowable_chars() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_env: F_F_12=bar", "foo");
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "F_F_12".into(),
                value: "bar".into()
            }
        );
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_env_assign_empty() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_env: foo=", "foo");
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "foo".into(),
                value: "".into()
            }
        );
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_env_assign_whitespace() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_env: foo= ", "foo");
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "foo".into(),
                value: " ".into()
            }
        );
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_env_leading_whitespace() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_env:  \t foo=bar", "foo");
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "foo".into(),
                value: "bar".into()
            }
        );
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_unset_env() {
        let mut f = make_filter(false, false);
        let (cbs, pass, _) = f.filter_message("openjd_unset_env: foo", "foo");
        assert_eq!(cbs[0].kind, ActionMessageKind::UnsetEnv);
        assert_eq!(cbs[0].value, ActionMessageValue::String("foo".into()));
        assert!(!pass);
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_unset_env_allowable_chars() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_unset_env: F_F_12", "foo");
        assert_eq!(cbs[0].value, ActionMessageValue::String("F_F_12".into()));
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_unset_env_leading_whitespace() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_unset_env:  \t foo", "foo");
        assert_eq!(cbs[0].value, ActionMessageValue::String("foo".into()));
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_loglevel_debug() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_session_runtime_loglevel: DEBUG", "foo");
        assert_eq!(cbs[0].kind, ActionMessageKind::SessionRuntimeLoglevel);
        assert_eq!(cbs[0].value, ActionMessageValue::LogLevel(10));
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_loglevel_info() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_session_runtime_loglevel: INFO", "foo");
        assert_eq!(cbs[0].value, ActionMessageValue::LogLevel(20));
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_loglevel_warning() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_session_runtime_loglevel: WARNING", "foo");
        assert_eq!(cbs[0].value, ActionMessageValue::LogLevel(30));
    }

    #[test]
    fn test_directives_suppressed_when_echo_false_loglevel_error() {
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_session_runtime_loglevel: ERROR", "foo");
        assert_eq!(cbs[0].value, ActionMessageValue::LogLevel(40));
    }

    // === test_ignores_different_session ===

    #[test]
    fn test_ignores_different_session() {
        let mut f = make_filter(false, false);
        let (cbs, pass, _) = f.filter_message("openjd_fail: an error message", "other_session");
        assert!(cbs.is_empty());
        assert!(pass);
    }

    // === directives parsed when echo_openjd_directives=true ===

    #[test]
    fn test_directives_parsed_when_echo_true_progress() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_progress: 50.0", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].value, ActionMessageValue::Float(50.0));
        assert!(pass, "Message should pass through");
        assert_eq!(msg, "openjd_progress: 50.0");
    }

    #[test]
    fn test_directives_parsed_when_echo_true_env() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_env: foo=bar", "foo");
        assert_eq!(cbs.len(), 1);
        assert!(pass);
        assert_eq!(msg, "openjd_env: foo=bar");
    }

    // === openjd_service_ready (RFC 0009) ===

    #[test]
    fn test_service_ready_parsed() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_service_ready: listening on 8080", "foo");
        assert_eq!(
            cbs,
            vec![FilterCallback {
                kind: ActionMessageKind::ServiceReady,
                value: ActionMessageValue::String("listening on 8080".into()),
                cancel: false,
            }]
        );
        assert!(pass);
        assert_eq!(msg, "openjd_service_ready: listening on 8080");
    }

    #[test]
    fn test_service_ready_suppressed_when_echo_false() {
        let mut f = make_filter(false, false);
        let (cbs, pass, _) = f.filter_message("openjd_service_ready: up", "foo");
        assert_eq!(cbs.len(), 1);
        assert!(!pass);
    }

    #[test]
    fn test_service_ready_requires_space_and_payload() {
        // Same syntax as every other `openjd_*` message: `: ` then a
        // non-empty payload. Near misses are ordinary output.
        let mut f = make_filter(true, false);
        let (cbs, pass, _) = f.filter_message("openjd_service_ready:up", "foo");
        assert!(cbs.is_empty());
        assert!(pass);
        let (cbs, pass, _) = f.filter_message("openjd_service_ready: ", "foo");
        assert!(cbs.is_empty());
        assert!(pass);
    }

    // === test_malformed_does_not_match_no_callback ===

    #[test]
    fn test_malformed_progress_no_space() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_progress:50.0", "foo");
        assert!(cbs.is_empty());
    }

    #[test]
    fn test_malformed_progress_uppercase() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("OPENJD_PROGRESS: 50.0", "foo");
        assert!(cbs.is_empty());
    }

    #[test]
    fn test_malformed_progress_leading_whitespace() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message(" openjd_progress: 50.0", "foo");
        assert!(cbs.is_empty());
    }

    #[test]
    fn test_malformed_status_no_space() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_status:a status string", "foo");
        assert!(cbs.is_empty());
    }

    #[test]
    fn test_malformed_fail_no_space() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_fail:an error message", "foo");
        assert!(cbs.is_empty());
    }

    // === test_malformed_set_env_assignment ===

    #[test]
    fn test_malformed_env_missing_assignment() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_env: foo", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Env);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::String("Failed to parse environment variable assignment.".into())
        );
        assert!(cbs[0].cancel);
    }

    #[test]
    fn test_malformed_env_extra_whitespace() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_env: foo =value", "foo");
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::String("Failed to parse environment variable assignment.".into())
        );
        assert!(cbs[0].cancel);
    }

    #[test]
    fn test_malformed_env_start_with_digit() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_env: 1F_F_12=bar", "foo");
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::String("Failed to parse environment variable assignment.".into())
        );
        assert!(cbs[0].cancel);
    }

    #[test]
    fn test_malformed_redacted_env_missing_assignment() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_redacted_env: foo", "foo");
        // When redactions not enabled, should get env error callback
        assert!(!cbs.is_empty());
    }

    // === test_malformed_openjd_regex ===

    #[test]
    fn test_malformed_env_no_space_after_colon() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_env:foo=bar", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Fail);
        assert!(cbs[0].cancel);
        if let ActionMessageValue::String(ref s) = cbs[0].value {
            assert!(s.contains("Incorrectly formatted openjd env command"));
        }
    }

    #[test]
    fn test_malformed_env_uppercase() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("OPENJD_ENV: foo=bar", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Fail);
        assert!(cbs[0].cancel);
    }

    #[test]
    fn test_malformed_env_leading_whitespace() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message(" openjd_env: foo=bar", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Fail);
        assert!(cbs[0].cancel);
    }

    #[test]
    fn test_malformed_unset_env_no_space() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_unset_env:foo", "foo");
        assert_eq!(cbs[0].kind, ActionMessageKind::Fail);
        assert!(cbs[0].cancel);
    }

    #[test]
    fn test_malformed_unset_env_uppercase() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("OPENJD_UNSET_ENV: foo", "foo");
        assert_eq!(cbs[0].kind, ActionMessageKind::Fail);
        assert!(cbs[0].cancel);
    }

    // === test_malformed_does_not_match_unset_env ===

    #[test]
    fn test_malformed_unset_env_bad_value() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_unset_env: foo=bar", "foo");
        assert_eq!(cbs[0].kind, ActionMessageKind::UnsetEnv);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::String("Failed to parse environment variable name.".into())
        );
        assert!(cbs[0].cancel);
    }

    #[test]
    fn test_malformed_unset_env_start_with_digit() {
        let mut f = make_filter(true, false);
        let (cbs, _, _) = f.filter_message("openjd_unset_env: 1F_F_12", "foo");
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::String("Failed to parse environment variable name.".into())
        );
        assert!(cbs[0].cancel);
    }

    // === test_progress_appends_error ===

    #[test]
    fn test_progress_not_a_float() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_progress: fifty", "foo");
        assert!(cbs.is_empty());
        assert!(pass);
        assert!(msg.contains("ERROR: Progress must be a floating point value"));
    }

    #[test]
    fn test_progress_too_small() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_progress: -0.01", "foo");
        assert!(cbs.is_empty());
        assert!(pass);
        assert!(msg.contains("ERROR:"));
    }

    #[test]
    fn test_progress_too_big() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_progress: 100.1", "foo");
        assert!(cbs.is_empty());
        assert!(pass);
        assert!(msg.contains("ERROR:"));
    }

    // === test_redacted_env_redacts_value ===

    #[test]
    fn test_redacted_env_redacts_value() {
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message("openjd_redacted_env: PASSWORD=secret123", "foo");
        // Should callback with redacted env var
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::RedactedEnv);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "PASSWORD".into(),
                value: "secret123".into()
            }
        );
        // Message should be redacted
        assert!(msg.contains("PASSWORD=********"));
        assert!(!msg.contains("secret123"));
    }

    // === test_redacted_env_with_warning ===

    #[test]
    fn test_redacted_env_with_warning_no_extension() {
        testing_logger::setup();
        let mut f = make_filter(true, false);
        let (cbs, _, msg) = f.filter_message("openjd_redacted_env: SECRET_VAR=secret_value", "foo");
        // RedactedEnv callback returned so session can track value for redaction
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::RedactedEnv);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "SECRET_VAR".into(),
                value: "secret_value".into(),
            }
        );
        assert!(!cbs[0].cancel);
        // Message should still be redacted
        assert!(msg.contains("SECRET_VAR=********"));
        assert!(!msg.contains("secret_value"));
        // The dropped directive is announced in the action's output stream
        // (a WARN COMMAND_OUTPUT record, like Python), naming the variable
        // but never its value.
        testing_logger::validate(|logs| {
            let warns: Vec<_> = logs
                .iter()
                .filter(|l| l.level == log::Level::Warn)
                .collect();
            assert_eq!(warns.len(), 1);
            assert_eq!(
                warns[0].body,
                "Received openjd_redacted_env for 'SECRET_VAR' but the REDACTED_ENV_VARS \
                 extension is not declared; the variable is not set."
            );
            assert_eq!(warns[0].target, "openjd.sessions");
            assert!(!warns[0].body.contains("secret_value"));
        });
    }

    #[test]
    fn test_redacted_env_without_extension_warning_carries_the_actions_tags() {
        testing_logger::setup();
        let mut f = make_filter(true, false);
        f.set_session_tag(Some("Service Vault".into()));
        f.set_action_tag(Some("onHealthCheck".into()));
        f.filter_message("openjd_redacted_env: TOKEN=hunter2", "foo");
        testing_logger::validate(|logs| {
            let warns: Vec<_> = logs
                .iter()
                .filter(|l| l.level == log::Level::Warn)
                .collect();
            assert_eq!(warns.len(), 1);
            assert_eq!(
                warns[0].body,
                "[Service Vault] [onHealthCheck] Received openjd_redacted_env for 'TOKEN' but \
                 the REDACTED_ENV_VARS extension is not declared; the variable is not set."
            );
            assert!(!warns[0].body.contains("hunter2"));
        });
    }

    #[test]
    fn test_redacted_env_without_extension_warning_honors_runtime_loglevel() {
        testing_logger::setup();
        let mut f = make_filter(true, false);
        f.filter_message("openjd_session_runtime_loglevel: ERROR", "foo");
        f.filter_message("openjd_redacted_env: TOKEN=hunter2", "foo");
        testing_logger::validate(|logs| {
            assert!(
                !logs.iter().any(|l| l.level == log::Level::Warn),
                "no warning at ERROR level"
            );
        });
    }

    #[test]
    fn test_redacted_env_with_extension_does_not_warn() {
        testing_logger::setup();
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message("openjd_redacted_env: TOKEN=hunter2", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::RedactedEnv);
        assert_eq!(msg, "openjd_redacted_env: TOKEN=********");
        testing_logger::validate(|logs| {
            assert!(
                !logs.iter().any(|l| l.level == log::Level::Warn),
                "no warning when the extension is declared"
            );
        });
    }

    // === test_redacted_env_uses_fixed_length_redaction ===

    #[test]
    fn test_redacted_env_uses_fixed_length_redaction() {
        let mut f = make_filter(true, false);
        let (_, _, msg1) = f.filter_message("openjd_redacted_env: KEY=x", "foo");
        let (_, _, msg2) = f.filter_message(
            "openjd_redacted_env: TOKEN=abcdefghijklmnopqrstuvwxyz1234567890",
            "foo",
        );
        assert_eq!(msg1, "openjd_redacted_env: KEY=********");
        assert_eq!(msg2, "openjd_redacted_env: TOKEN=********");
    }

    // === test_redacted_env_redacts_subsequent_occurrences ===

    #[test]
    fn test_redacted_env_redacts_subsequent_occurrences() {
        let mut f = make_filter(true, true);
        let (_, _, msg1) = f.filter_message("openjd_redacted_env: PASSWORD=supersecret123", "foo");
        assert!(!msg1.contains("supersecret123"));

        let (_, _, msg2) = f.filter_message(
            "Here is the password: supersecret123 for your reference",
            "foo",
        );
        assert!(!msg2.contains("supersecret123"));
        assert!(msg2.contains("Here is the password: ********"));
    }

    // === test_redacted_env_handles_multiple_values ===

    #[test]
    fn test_redacted_env_handles_multiple_values() {
        let mut f = make_filter(true, true);
        f.filter_message("openjd_redacted_env: PASSWORD=password123", "foo");
        f.filter_message("openjd_redacted_env: API_KEY=abcdef123456", "foo");

        let (_, _, msg) = f.filter_message(
            "Using PASSWORD=password123 and API_KEY=abcdef123456 for authentication",
            "foo",
        );
        assert!(!msg.contains("password123"));
        assert!(!msg.contains("abcdef123456"));
        assert!(msg.contains("Using PASSWORD=******** and API_KEY=******** for authentication"));
    }

    // === test_redacted_env_with_extension ===

    #[test]
    fn test_redacted_env_with_extension() {
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message("openjd_redacted_env: PASSWORD=secret123", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "PASSWORD".into(),
                value: "secret123".into()
            }
        );
        assert!(msg.contains("PASSWORD=********"));
        assert!(!msg.contains("secret123"));
    }

    // === test_malformed_redacted_env_commands ===

    #[test]
    fn test_malformed_redacted_env_space_after_key() {
        let mut f = make_filter(true, true);
        let (_, _, msg) = f.filter_message("openjd_redacted_env: PASSWORD =secret123", "foo");
        assert!(msg.contains("PASSWORD =********"));
        assert!(!msg.contains("secret123"));
    }

    #[test]
    fn test_malformed_redacted_env_missing_equals() {
        let mut f = make_filter(true, true);
        let (_, _, msg) = f.filter_message("openjd_redacted_env: SECRETsensitivedata", "foo");
        assert!(msg.contains("openjd_redacted_env: ********"));
        assert!(!msg.contains("SECRETsensitivedata"));
    }

    // === test_redact_openjd_redacted_env_requests ===

    #[test]
    fn test_redact_command_no_redaction_needed() {
        assert_eq!(
            redact_openjd_redacted_env_requests("echo hello world"),
            "echo hello world"
        );
    }

    #[test]
    fn test_redact_command_with_redacted_env() {
        let cmd = "python -c \"print('openjd_redacted_env: PASSWORD=secret123')\"";
        assert_eq!(
            redact_openjd_redacted_env_requests(cmd),
            "python -c \"print('openjd_redacted_env: ********"
        );
    }

    #[test]
    fn test_redact_command_multiple_redacted_env() {
        let cmd = r#"echo "openjd_redacted_env: PASSWORD=secret123"; echo "openjd_redacted_env: API_KEY=abc123""#;
        assert_eq!(
            redact_openjd_redacted_env_requests(cmd),
            r#"echo "openjd_redacted_env: ********"#
        );
    }

    // === test_basic_redacted_env ===

    #[test]
    fn test_basic_redacted_env() {
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message("openjd_redacted_env: KEY=VALUE", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "KEY".into(),
                value: "VALUE".into()
            }
        );
        assert!(!msg.contains("VALUE") || msg.contains("********"));
    }

    #[test]
    fn test_redacted_values_accessor() {
        let mut f = make_filter(true, true);
        assert!(f.redacted_values().is_empty());
        f.filter_message("openjd_redacted_env: SECRET=hunter2", "foo");
        assert!(f.redacted_values().contains("hunter2"));
    }

    /// A malformed `openjd_redacted_env` with no `=` still registers its
    /// whole payload for redaction.
    #[test]
    fn a_malformed_redacted_env_without_equals_redacts_its_payload() {
        let mut f = make_filter(true, true);
        f.filter_message("openjd_redacted_env: lonetoken", "foo");
        assert_eq!(f.apply_redaction("a lonetoken b"), "a ******** b");
    }

    /// Filters that share a [`SharedRedactions`] redact what any of them
    /// registers, values and the inner lines of a multi-line value alike,
    /// and a filter's own earlier values join the set when it is shared.
    #[test]
    fn shared_redactions_reach_every_filter_that_shares_them() {
        let set = SharedRedactions::default();
        let mut a = make_filter(true, true);
        a.add_redacted_values(&["seeded".to_string()]);
        a.set_shared_redactions(set.clone());
        let mut b = make_filter(true, true);
        b.set_shared_redactions(set.clone());
        let unshared = make_filter(true, true);

        a.filter_message("openjd_redacted_env: A=alpha", "foo");
        b.filter_message(r#"openjd_redacted_env: "B=first\nmiddle\nlast""#, "foo");

        assert_eq!(b.apply_redaction("alpha seeded"), "******** ********");
        assert_eq!(a.apply_redaction("middle"), "********");
        assert_eq!(a.apply_redaction("first and last"), "******** and ********");
        assert_eq!(unshared.apply_redaction("alpha seeded"), "alpha seeded");
    }

    // === test_redacted_env_edge_cases ===

    #[test]
    fn test_edge_case_space_after_equals() {
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message("openjd_redacted_env: KEY= VALUE", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "KEY".into(),
                value: " VALUE".into()
            }
        );
        // Subsequent log should redact
        let (_, _, msg2) = f.filter_message("The value is:  VALUE", "foo");
        assert!(!msg2.contains(" VALUE") || msg2.contains("********"));
        let _ = msg;
    }

    #[test]
    fn test_edge_case_space_before_equals() {
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message("openjd_redacted_env: KEY =VALUE", "foo");
        // Should not set env var (invalid format)
        let env_cbs: Vec<_> = cbs
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert!(env_cbs.is_empty());
        // But should still redact VALUE in subsequent logs
        let (_, _, msg2) = f.filter_message("The value is: VALUE", "foo");
        assert!(!msg2.contains("VALUE") || msg2.contains("********"));
        let _ = msg;
    }

    #[test]
    fn test_edge_case_no_equals() {
        let mut f = make_filter(true, true);
        let (cbs, _, _) = f.filter_message("openjd_redacted_env: KEYVALUE", "foo");
        let env_cbs: Vec<_> = cbs
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert!(env_cbs.is_empty());
    }

    #[test]
    fn test_edge_case_multiple_equals() {
        let mut f = make_filter(true, true);
        let (cbs, _, _) = f.filter_message("openjd_redacted_env: KEY=VALUE=MORE", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "KEY".into(),
                value: "VALUE=MORE".into()
            }
        );
    }

    #[test]
    fn test_edge_case_empty_value() {
        let mut f = make_filter(true, true);
        let (cbs, _, _) = f.filter_message("openjd_redacted_env: KEY=", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "KEY".into(),
                value: "".into()
            }
        );
    }

    // === test_redacted_env_special_values ===

    #[test]
    fn test_special_chars() {
        let mut f = make_filter(true, true);
        let val = "p@$$w0rd!*&^%";
        let (cbs, _, msg) =
            f.filter_message(&format!("openjd_redacted_env: TEST_VAR={val}"), "foo");
        assert_eq!(cbs.len(), 1);
        assert!(!msg.contains(val));
        assert!(msg.contains("********"));
    }

    #[test]
    fn test_windows_paths() {
        let mut f = make_filter(true, true);
        let val = "C:\\Program Files\\App\\bin;D:\\Tools";
        let (cbs, _, msg) =
            f.filter_message(&format!("openjd_redacted_env: TEST_VAR={val}"), "foo");
        assert_eq!(cbs.len(), 1);
        assert!(!msg.contains(val));
    }

    // === test_redacted_env_json_format ===

    #[test]
    fn test_json_format_standard() {
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message(r#"openjd_redacted_env: "FOO=BAR""#, "foo");
        let env_cbs: Vec<_> = cbs
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert!(!env_cbs.is_empty());
        assert!(!msg.contains("BAR") || msg.contains("********"));
    }

    #[test]
    fn test_json_format_with_newline() {
        let mut f = make_filter(true, true);
        let (cbs, _, msg) = f.filter_message(r#"openjd_redacted_env: "FOO=BAR\nBAZ""#, "foo");
        let env_cbs: Vec<_> = cbs
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert!(!env_cbs.is_empty());
        assert!(!msg.contains("BAR"));
        assert!(!msg.contains("BAZ"));
    }

    #[test]
    fn test_json_format_empty_value() {
        let mut f = make_filter(true, true);
        let (cbs, _, _) = f.filter_message(r#"openjd_redacted_env: "FOO=""#, "foo");
        let env_cbs: Vec<_> = cbs
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert!(!env_cbs.is_empty());
    }

    #[test]
    fn test_echo_openjd_directives_true_redacts_redacted_env_in_log_json_unicode() {
        // The directive line uses JSON encoding with \u escapes for an emoji.
        // The decoded secret (containing the emoji) must be redacted both in
        // the echoed directive line and in subsequent output that prints it.
        let mut f = make_filter(true, true);

        // "SECRET=pass\u{1F600}word" — the emoji 😀 is U+1F600, encoded as
        // a JSON surrogate pair \uD83D\uDE00.
        let directive = r#"openjd_redacted_env: "SECRET=pass\uD83D\uDE00word""#;
        let (cbs, pass, msg) = f.filter_message(directive, "foo");

        // Directive is parsed successfully
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::RedactedEnv);
        if let ActionMessageValue::EnvVar {
            ref name,
            ref value,
        } = cbs[0].value
        {
            assert_eq!(name, "SECRET");
            assert_eq!(value, "pass\u{1F600}word");
        } else {
            panic!("Expected EnvVar callback");
        }

        // echo=true so the line passes through
        assert!(pass);
        // The decoded secret must not appear in the logged line
        assert!(
            !msg.contains("pass") && !msg.contains("word"),
            "Decoded secret fragments must be redacted in echoed directive: {msg}"
        );
        assert!(msg.contains("********"), "Redaction marker expected: {msg}");

        // A subsequent line that prints the decoded value gets redacted too
        let (_, _, subsequent) = f.filter_message("got pass\u{1F600}word from vault", "foo");
        assert!(
            !subsequent.contains("pass\u{1F600}word"),
            "Subsequent line must redact the decoded secret: {subsequent}"
        );
        assert!(subsequent.contains("got ******** from vault"));
    }

    // === test_subsequent_redaction ===

    #[test]
    fn test_subsequent_redaction() {
        let mut f = make_filter(true, true);
        f.filter_message("openjd_redacted_env: API_KEY=abcdef123456", "foo");
        let (_, _, msg) = f.filter_message("Using API key: abcdef123456", "foo");
        assert!(!msg.contains("abcdef123456"));
        assert!(msg.contains("Using API key: ********"));
    }

    // === test_redaction_persists_after_unset ===

    #[test]
    fn test_redaction_persists_after_unset() {
        let mut f = make_filter(true, true);
        f.filter_message("openjd_redacted_env: SECRETVAR=SECRETVAL", "foo");
        // Unset the variable
        let (cbs, _, _) = f.filter_message("openjd_unset_env: SECRETVAR", "foo");
        assert_eq!(cbs[0].kind, ActionMessageKind::UnsetEnv);
        // Value should still be redacted
        let (_, _, msg) = f.filter_message("The value is: SECRETVAL", "foo");
        assert!(msg.contains("The value is: ********"));
        assert!(!msg.contains("SECRETVAL"));
    }

    // === test_redacted_env_with_linebreak ===

    #[test]
    fn test_redacted_env_with_linebreak() {
        let mut f = make_filter(true, true);
        f.filter_message(r#"openjd_redacted_env: "SECRETVAR2=line\nbreak""#, "foo");
        let (_, _, msg) = f.filter_message("We set SECRETVAR2 to line\nbreak", "foo");
        assert!(!msg.contains("line"));
        assert!(!msg.contains("break"));
    }

    // === test_redacted_env_with_multiline_redaction ===

    #[test]
    fn test_multiline_first_part_redacted() {
        let mut f = make_filter(true, true);
        f.filter_message(
            r#"openjd_redacted_env: "SECRETVAR=first_line\nsecond_line\nthird_line""#,
            "foo",
        );
        let (_, _, msg) = f.filter_message("The first part is: first_line", "foo");
        assert!(!msg.contains("first_line"));
        assert!(msg.contains("The first part is: ********"));
    }

    #[test]
    fn test_multiline_middle_line_exact_match() {
        let mut f = make_filter(true, true);
        f.filter_message(
            r#"openjd_redacted_env: "SECRETVAR=first_line\nsecond_line\nthird_line""#,
            "foo",
        );
        // Middle line by itself should be fully redacted (line-level redaction)
        let (_, _, msg) = f.filter_message("second_line", "foo");
        assert_eq!(msg, "********");
    }

    #[test]
    fn test_multiline_middle_line_with_prefix_not_redacted() {
        let mut f = make_filter(true, true);
        f.filter_message(
            r#"openjd_redacted_env: "SECRETVAR=first_line\nsecond_line\nthird_line""#,
            "foo",
        );
        // Middle line with prefix should NOT be redacted (only exact match)
        let (_, _, msg) = f.filter_message("Prefix second_line", "foo");
        assert!(msg.contains("Prefix second_line"));
    }

    // === test_redacted_env_with_multiline_redaction_last_part ===

    #[test]
    fn test_multiline_last_part_with_prefix() {
        let mut f = make_filter(true, true);
        f.filter_message(
            r#"openjd_redacted_env: "SECRETVAR=first_line\nmiddle_line\nlast_line""#,
            "foo",
        );
        // Last line with prefix should be redacted (first/last go in regular redaction set)
        let (_, _, msg) = f.filter_message("Prefix last_line", "foo");
        assert!(!msg.contains("last_line"));
        assert!(msg.contains("Prefix ********"));
    }

    #[test]
    fn test_multiline_middle_with_prefix_not_redacted() {
        let mut f = make_filter(true, true);
        f.filter_message(
            r#"openjd_redacted_env: "SECRETVAR=first_line\nmiddle_line\nlast_line""#,
            "foo",
        );
        // Middle line with prefix should NOT be redacted
        let (_, _, msg) = f.filter_message("Prefix middle_line", "foo");
        assert!(msg.contains("Prefix middle_line"));
    }

    // === test_env_redacted_env_consistency ===

    #[test]
    fn test_consistency_standard_format() {
        let mut f_env = ActionFilter::new("foo", true, false);
        let mut f_red = ActionFilter::new("foo", true, true);

        let (cbs_env, _, _) = f_env.filter_message("openjd_env: KEY=VALUE", "foo");
        let (cbs_red, _, _) = f_red.filter_message("openjd_redacted_env: KEY=VALUE", "foo");

        // Both should produce env var callbacks with same name/value
        let env_vars: Vec<_> = cbs_env
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        let red_vars: Vec<_> = cbs_red
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert_eq!(env_vars.len(), 1);
        assert_eq!(red_vars.len(), 1);
        assert_eq!(env_vars[0].value, red_vars[0].value);
    }

    #[test]
    fn test_consistency_failure_cases() {
        let mut f_env = ActionFilter::new("foo", true, false);
        let mut f_red = ActionFilter::new("foo", true, true);

        // Invalid format: space before equals
        let (cbs_env, _, _) = f_env.filter_message("openjd_env: KEY =VALUE", "foo");
        let (cbs_red, _, _) = f_red.filter_message("openjd_redacted_env: KEY =VALUE", "foo");

        let env_vars: Vec<_> = cbs_env
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        let red_vars: Vec<_> = cbs_red
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert!(env_vars.is_empty());
        assert!(red_vars.is_empty());
    }

    #[test]
    fn test_redact_no_redaction() {
        assert_eq!(
            redact_openjd_redacted_env_requests("echo hello world"),
            "echo hello world"
        );
    }

    #[test]
    fn test_redact_with_redacted_env() {
        let cmd = "python -c \"print('openjd_redacted_env: PASSWORD=secret123')\"";
        assert_eq!(
            redact_openjd_redacted_env_requests(cmd),
            "python -c \"print('openjd_redacted_env: ********"
        );
    }

    // === test_redaction_with_string_formatting ===
    // In Rust, we don't have Python's % formatting, but we test the equivalent:
    // apply_redaction on pre-formatted strings

    #[test]
    fn test_redaction_after_formatting() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: PASSWORD=secret123", "s");

        // Simulate formatted string
        let (_, _, msg) = f.filter_message("Command: echo secret123", "s");
        assert_eq!(msg, "Command: echo ********");
    }

    #[test]
    fn test_redaction_multiple_occurrences() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: PASSWORD=secret123", "s");

        let (_, _, msg) = f.filter_message("First: secret123, Second: hello", "s");
        assert_eq!(msg, "First: ********, Second: hello");
    }

    // === TestRedactionCore::test_redaction_preserves_spaces ===

    #[test]
    fn test_redaction_preserves_spaces() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: SECRETVAR=SECRETVAL", "s");

        let (_, _, msg) = f.filter_message("SECRETVAR is . SECRETVAL ;", "s");
        assert!(msg.contains("SECRETVAR is . ******** ;"));
        assert!(!msg.contains("SECRETVAL"));
    }

    // === TestRedactionCore::test_overlapping_redactions ===

    #[test]
    fn test_overlapping_redactions_at_boundary() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: KEY1=FOOOBAR", "s");
        f.filter_message("openjd_redacted_env: KEY2=BARKEY", "s");

        let (_, _, msg) = f.filter_message("The value is: FOOOBARKEY", "s");
        assert!(msg.contains("The value is: ********"));
        assert!(!msg.contains("FOOOBARKEY"));
    }

    #[test]
    fn test_overlapping_redactions_nested() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: KEY3=SUPERSECRETPASSWORD", "s");
        f.filter_message("openjd_redacted_env: KEY4=SECRET", "s");

        let (_, _, msg) = f.filter_message("The value is: SUPERSECRETPASSWORD", "s");
        assert!(msg.contains("The value is: ********"));
        assert!(!msg.contains("SUPERSECRETPASSWORD"));
    }

    #[test]
    fn test_session_runtime_loglevel_changes_min_level() {
        let mut f = ActionFilter::new("s", false, false);
        assert_eq!(f.min_log_level(), 20); // default INFO
        f.filter_message("openjd_session_runtime_loglevel: DEBUG", "s");
        assert_eq!(f.min_log_level(), 10);
        f.filter_message("openjd_session_runtime_loglevel: WARNING", "s");
        assert_eq!(f.min_log_level(), 30);
        f.filter_message("openjd_session_runtime_loglevel: ERROR", "s");
        assert_eq!(f.min_log_level(), 40);
    }

    #[test]
    fn test_session_runtime_loglevel_unknown_ignored() {
        let mut f = ActionFilter::new("s", false, false);
        f.filter_message("openjd_session_runtime_loglevel: BOGUS", "s");
        assert_eq!(f.min_log_level(), 20); // unchanged
    }

    // === Multibyte UTF-8 redaction tests ===

    #[test]
    fn test_redaction_with_multibyte_prefix() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: KEY=secret", "s");
        let (_, _, msg) = f.filter_message("Ünïcödé secret here", "s");
        assert_eq!(msg, "Ünïcödé ******** here");
    }

    #[test]
    fn test_redaction_with_many_multibyte_chars() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: KEY=secret", "s");
        let (_, _, msg) = f.filter_message("ääääääääää secret", "s");
        assert_eq!(msg, "ääääääääää ********");
    }

    #[test]
    fn test_redaction_multibyte_value() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: KEY=sëcrét", "s");
        let (_, _, msg) = f.filter_message("the password is sëcrét ok", "s");
        assert_eq!(msg, "the password is ******** ok");
    }

    #[test]
    fn test_redaction_multibyte_both() {
        let mut f = ActionFilter::new("s", false, true);
        f.filter_message("openjd_redacted_env: KEY=pässwörd", "s");
        let (_, _, msg) = f.filter_message("ünïcödé pässwörd täïl", "s");
        assert_eq!(msg, "ünïcödé ******** täïl");
    }

    #[test]
    fn test_malformed_env_command_no_false_positive_on_prefix() {
        // "openjd_environment_setup" starts with "openjd_env" but is NOT a malformed
        // env command — it's a legitimate log line. Should pass through with no callbacks.
        let mut f = make_filter(true, false);
        let (cbs, pass, _) = f.filter_message("openjd_environment_setup complete", "foo");
        assert!(
            cbs.is_empty(),
            "should not trigger malformed detection: {cbs:?}"
        );
        assert!(pass);
    }

    #[test]
    fn test_malformed_redacted_env_when_redactions_enabled() {
        // When redactions ARE enabled, a malformed openjd_redacted_env should NOT
        // cancel the action — it just logs a warning (matches Python behavior).
        testing_logger::setup();
        let mut f = make_filter(true, true);
        let (cbs, _, _) = f.filter_message("openjd_redacted_env: bad_no_equals", "foo");
        assert!(
            !cbs.iter().any(|cb| cb.cancel),
            "malformed redacted_env with redactions enabled should NOT cancel: {cbs:?}"
        );
        testing_logger::validate(|captured_logs| {
            assert!(
                captured_logs.iter().any(|log| {
                    log.level == log::Level::Warn
                        && log.body.contains("Malformed openjd_redacted_env command")
                }),
                "Expected a warning about malformed openjd_redacted_env"
            );
        });
    }

    // === echo (echo_openjd_directives=true) behavior — directives flow through to the log ===
    //
    // These complement the `test_directives_suppressed_when_echo_false_*` tests and pin down the
    // pass-through semantics that `SessionConfig::echo_openjd_directives = true`
    // depends on. Mirrors Python's default `suppress_filtered = False` behavior
    // in `_action_filter.py`.

    #[test]
    fn test_captures_echo_progress() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_progress: 50.0", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Progress);
        assert!(pass, "Directive should pass through when echoing");
        assert_eq!(msg, "openjd_progress: 50.0");
    }

    #[test]
    fn test_captures_echo_status() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_status: working", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Status);
        assert!(pass);
        assert_eq!(msg, "openjd_status: working");
    }

    #[test]
    fn test_captures_echo_fail() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_fail: oops", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Fail);
        assert!(pass);
        assert_eq!(msg, "openjd_fail: oops");
    }

    #[test]
    fn test_captures_echo_env() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_env: FOO=bar", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::Env);
        assert!(pass);
        assert_eq!(msg, "openjd_env: FOO=bar");
    }

    #[test]
    fn test_captures_echo_unset_env() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_unset_env: FOO", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::UnsetEnv);
        assert!(pass);
        assert_eq!(msg, "openjd_unset_env: FOO");
    }

    #[test]
    fn test_captures_echo_loglevel() {
        let mut f = make_filter(true, false);
        let (cbs, pass, msg) = f.filter_message("openjd_session_runtime_loglevel: DEBUG", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::SessionRuntimeLoglevel);
        assert!(pass);
        assert_eq!(msg, "openjd_session_runtime_loglevel: DEBUG");
    }

    // === redacted_env honors suppress_filtered like every other directive ===
    //
    // `RedactedEnv` must not be special-cased to *always* pass through, which
    // would diverge from Python (where `_action_filter.py` applies
    // `return not self._suppress_filtered` uniformly, including for
    // `openjd_redacted_env`). These tests pin the uniform behavior.

    #[test]
    fn test_redacted_env_echo_passes_through_with_value_redacted() {
        // echo=true (suppress=false): the directive line is logged, but the
        // secret has already been replaced with "********" before pass-through.
        let mut f = make_filter(true, true);
        let (cbs, pass, msg) = f.filter_message("openjd_redacted_env: PASSWORD=hunter2", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::RedactedEnv);
        assert!(pass, "When echoing, redacted_env line should pass through");
        assert!(
            !msg.contains("hunter2"),
            "Pass-through line must not contain the raw secret: {msg}"
        );
        assert!(
            msg.contains("PASSWORD=********"),
            "Pass-through line should show NAME=********: {msg}"
        );
    }

    #[test]
    fn test_redacted_env_suppressed_does_not_pass_through() {
        // echo=false (suppress=true): the directive line is suppressed and
        // never reaches the log, matching how openjd_env / openjd_progress /
        // etc. behave under suppression.
        let mut f = make_filter(false, true);
        let (cbs, pass, _) = f.filter_message("openjd_redacted_env: PASSWORD=hunter2", "foo");
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0].kind, ActionMessageKind::RedactedEnv);
        assert!(
            !pass,
            "When suppressing directives, redacted_env line must not pass through"
        );
    }

    #[test]
    fn test_redacted_env_suppressed_still_redacts_subsequent_lines() {
        // Even when the originating directive is suppressed, the secret is
        // still added to the redaction set so that any later log line that
        // happens to echo the secret value gets redacted.
        let mut f = make_filter(false, true);
        let (_, pass_directive, _) =
            f.filter_message("openjd_redacted_env: TOKEN=abc-secret-xyz", "foo");
        assert!(!pass_directive);

        // A subsequent non-directive line that contains the secret must be
        // pass-through but redacted.
        let (cbs, pass, msg) =
            f.filter_message("Connecting with token abc-secret-xyz to host", "foo");
        assert!(cbs.is_empty());
        assert!(
            pass,
            "Non-directive lines pass through regardless of suppression"
        );
        assert!(
            !msg.contains("abc-secret-xyz"),
            "Subsequent occurrence of the secret must be redacted: {msg}"
        );
        assert!(msg.contains("********"));
    }

    // === NUL byte rejection ===

    #[test]
    fn test_env_nul_in_value_plain_is_rejected() {
        // A raw NUL in the value of a plain `openjd_env` directive must be
        // rejected and the action must be canceled.
        let mut f = make_filter(false, false);
        let (cbs, pass, msg) = f.filter_message("openjd_env: POISON=A\0B", "foo");
        assert_eq!(cbs.len(), 1);
        assert!(cbs[0].cancel, "NUL in value must cancel the action");
        assert_eq!(cbs[0].kind, ActionMessageKind::Env);
        assert!(pass, "Error-annotated directive lines pass through");
        assert!(
            msg.contains(
                "Environment variable 'POISON' value contains a NUL byte and cannot be set."
            ),
            "Error message must name the variable: {msg}"
        );
    }

    #[test]
    fn test_env_nul_in_value_json_is_rejected() {
        // JSON-encoded `\u0000` is decoded AFTER the regex match, so
        // the NUL must be caught in the post-decode validation.
        let mut f = make_filter(false, false);
        let (cbs, pass, msg) = f.filter_message(r#"openjd_env: "POISON=A\u0000B""#, "foo");
        assert_eq!(cbs.len(), 1);
        assert!(
            cbs[0].cancel,
            "JSON-decoded NUL in value must cancel the action"
        );
        assert_eq!(cbs[0].kind, ActionMessageKind::Env);
        assert!(pass);
        assert!(
            msg.contains(
                "Environment variable 'POISON' value contains a NUL byte and cannot be set."
            ),
            "Error message must name the variable: {msg}"
        );
    }

    #[test]
    fn test_env_nul_in_name_json_is_rejected() {
        // A NUL in the name: the JSON-encoded form `"P\u0000X=val"` is
        // first matched by ENVVAR_SET_REGEX. After `"?` consumes the
        // leading quote, the NUL breaks `[A-Za-z0-9_]*` so the regex
        // fails — the parse error fires before JSON decoding is reached.
        let mut f = make_filter(false, false);
        let (cbs, _, msg) = f.filter_message(r#"openjd_env: "P\u0000X=val""#, "foo");
        assert_eq!(cbs.len(), 1);
        assert!(cbs[0].cancel);
        assert!(
            msg.contains("Failed to parse environment variable assignment."),
            "NUL in name should fail the regex: {msg}"
        );
    }

    #[test]
    fn test_redacted_env_nul_in_value_plain_is_rejected() {
        // The redacted_env path also uses parse_env_variable, so a NUL
        // must be rejected there too — preventing session poisoning.
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message("openjd_redacted_env: SECRET=A\0B", "foo");
        // When redactions are not enabled, the error path emits cancel: true
        let cancel_cbs: Vec<_> = cbs.iter().filter(|c| c.cancel).collect();
        assert!(
            !cancel_cbs.is_empty(),
            "NUL in redacted_env value must cancel the action when redactions are off"
        );
    }

    #[test]
    fn test_redacted_env_nul_in_value_with_extension_is_rejected() {
        // With the REDACTED_ENV_VARS extension enabled, malformed directives
        // are warnings (no cancel), but the value is never set — the session
        // env map is safe.
        let mut f = make_filter(false, true);
        let (cbs, _, _) = f.filter_message("openjd_redacted_env: SECRET=A\0B", "foo");
        // No env var callback should be emitted
        let env_cbs: Vec<_> = cbs
            .iter()
            .filter(|c| matches!(c.value, ActionMessageValue::EnvVar { .. }))
            .collect();
        assert!(
            env_cbs.is_empty(),
            "NUL in value must not produce an EnvVar callback: {env_cbs:?}"
        );
    }

    #[test]
    fn test_env_newline_in_value_is_accepted() {
        // Negative control: a newline in the value is legal in POSIX env vars
        // and must continue to be accepted.  This test ensures the NUL
        // rejection does not over-reach.
        let mut f = make_filter(false, false);
        let (cbs, _, _) = f.filter_message(r#"openjd_env: "MULTI=line1\nline2""#, "foo");
        assert_eq!(cbs.len(), 1);
        assert!(!cbs[0].cancel, "Newline in value must not cancel");
        assert_eq!(cbs[0].kind, ActionMessageKind::Env);
        assert_eq!(
            cbs[0].value,
            ActionMessageValue::EnvVar {
                name: "MULTI".into(),
                value: "line1\nline2".into(),
            }
        );
    }
}
