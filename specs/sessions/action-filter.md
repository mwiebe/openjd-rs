# Action Filter

## Overview

`ActionFilter` in `action_filter.rs` parses `openjd_*` directives from subprocess stdout
lines. It is the Rust equivalent of the Python `ActionMonitoringFilter`, but implemented
as a standalone struct rather than a `logging.Filter` subclass.

## Directive Protocol

The OpenJD specification defines stdout messages that actions emit to communicate with
the runtime. Each directive is a single line matching `^openjd_<kind>: <payload>$`:

| Directive | Payload | Effect |
|-----------|---------|--------|
| `openjd_progress` | Float 0–100 | Update action progress percentage |
| `openjd_status` | String | Update human-readable status message |
| `openjd_fail` | String | Set failure reason, trigger cancelation |
| `openjd_env` | `NAME=VALUE` | Set environment variable for subsequent actions |
| `openjd_unset_env` | `NAME` | Unset environment variable |
| `openjd_redacted_env` | `NAME=VALUE` | Set env var + redact value in logs |
| `openjd_session_runtime_loglevel` | `DEBUG\|INFO\|WARNING\|ERROR` | Change log level |

## ActionFilter Interface

```rust
pub struct ActionFilter {
    session_id: String,
    echo_openjd_directives: bool,
    redactions_enabled: bool,
    redacted_values: HashSet<String>,
    redacted_lines: HashSet<String>,
    /// The set shared with the filters of concurrent actions, if any.
    shared_redactions: Option<SharedRedactions>,
    log_level: u32,
    /// Log attribution tag for an action that runs concurrently with
    /// another (Template Schemas §9.7.1 rule 3); `None` for every other
    /// action.
    action_tag: Option<String>,
}

impl ActionFilter {
    pub fn new(session_id: &str, echo_openjd_directives: bool, redactions_enabled: bool) -> Self;

    /// Set / read the attribution tag; see logging.md (`session_action_log!`).
    pub fn set_action_tag(&mut self, tag: Option<String>);
    pub fn action_tag(&self) -> Option<&str>;

    pub fn filter_message(&mut self, line: &str, session_id: &str)
        -> (Vec<FilterCallback>, bool, String);

    pub fn min_log_level(&self) -> u32;

    pub fn add_redacted_values(&mut self, values: &[String]);

    /// Share one redaction set with the filters of concurrent actions
    /// (crate-private).
    pub(crate) fn set_shared_redactions(&mut self, set: SharedRedactions);
}
```

### FilterCallback

Rather than returning `ActionMessage` values directly, the filter returns
`FilterCallback` structs that decouple the filter from the session's message types:

```rust
pub struct FilterCallback {
    pub kind: ActionMessageKind,
    pub value: ActionMessageValue,
    pub cancel: bool,
}
```

The `cancel` flag indicates that the action should be canceled and marked as failed
(e.g., due to a malformed directive). The caller in `subprocess.rs` maps these to
`ActionMessage` variants and sends them through the mpsc channel.

A malformed directive produces one callback with `cancel: true` and the error
text as its `String` value:

- An `openjd_env` or `openjd_unset_env` line whose payload does not parse has
  the directive's kind (`Env` or `UnsetEnv`). A malformed
  `openjd_redacted_env` line does the same with kind `Env` when redaction is
  not enabled; when it is, the filter only logs a warning.
  `process_line` does not apply it: an `Env` or `UnsetEnv` callback carrying a
  `String` sends no `SetEnv` or `UnsetEnv` message.
- A line that is not a directive but looks like an env directive (wrong case,
  or no space after the colon, such as `OPENJD_ENV: X=1` or `openjd_env:X=1`)
  has kind `Fail`, and `process_line` sends `Fail` with the error text.

For every `cancel: true` callback, `process_line` then sends
`CancelMarkFailed { fail_message: "Action canceled due to malformed command" }`.

### Why `session_id` is a parameter

The filter stores a `session_id` at construction and compares it against the
`session_id` parameter on each call. Lines from a different session are passed through
unmodified. This supports shared log streams where multiple sessions interleave output.

### Why `filter_message` returns a tuple

The return value `(Vec<FilterCallback>, bool, String)` contains:

1. `Vec<FilterCallback>` — Zero or more parsed callbacks (usually 0 or 1)
2. `bool` — Whether the line should be passed through to logging (`true` when
   `echo_openjd_directives` is true for recognised directives; always `true`
   for non-directive lines)
3. `String` — The (possibly redacted) line for logging

This three-part return avoids the Python pattern of mutating shared state from a logging
filter callback. The caller decides what to do with each part.

`echo_openjd_directives` is the same flag that appears on
[`SessionConfig::echo_openjd_directives`] — it flows all the way down from
the public API to the filter without inversion. When `true` (the default),
every recognised directive line passes through to the log
(`pass_through = true`). When `false`, recognised directives are still
parsed and acted on (progress, status, env-var changes, redacted-value
registration, …) but the lines themselves are filtered out
(`pass_through = false`). This applies uniformly to **every** directive,
including `openjd_redacted_env`. `RedactedEnv` is not special-cased to always
pass through, because that would diverge from Python's `_action_filter.py`,
which routes every recognised directive through
`return not self._suppress_filtered`.

### Why Vec instead of Option for callbacks

A single line produces zero or one callback today (a malformed directive is one
callback with `cancel: true`, not two). `Vec` keeps the signature open for
directives that need more without changing callers.

### Dynamic log level via openjd_session_runtime_loglevel

The filter tracks a `log_level` (default: 20 = INFO) that can be changed at runtime
by the `openjd_session_runtime_loglevel` directive. The subprocess stdout loop checks
`filter.min_log_level()` before logging command output lines, allowing actions to
suppress verbose output by raising the level to WARNING or ERROR.

## String-Based Parsing

Directive parsing uses `str::strip_prefix` and exact string matching rather than regex:

```rust
fn parse_directive(line: &str) -> Option<(ActionMessageKind, &str)> {
    let rest = line.strip_prefix("openjd_")?;
    let colon_pos = rest.find(": ")?;
    let kind_str = &rest[..colon_pos];
    let payload = &rest[colon_pos + 2..];
    if payload.is_empty() { return None; }
    match kind_str {
        "progress" => ...,
        "status" => ...,
        "fail" => ...,
        "env" => ...,
        "redacted_env" => ...,
        "unset_env" => ...,
        "session_runtime_loglevel" => ...,
        _ => None,
    }
}
```

This is simpler and faster than regex for the fixed set of known directives. The
`openjd_` prefix and `: ` separator are checked structurally.

Additional regexes validate env var names:

```rust
static ENVVAR_SET_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^"?[A-Za-z_][A-Za-z0-9_]*=.*$"#).unwrap()
});
static ENVVAR_UNSET_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap()
});
```

### Why string matching instead of regex

Using `strip_prefix` + `find` + `match` avoids compiling a complex regex for the fixed
set of known directives. The regex approach was considered but string matching is simpler,
faster, and easier to maintain for this use case. `LazyLock` (std) is used for the env
var validation regexes which do need pattern matching.

## Malformed Command Detection

If a line looks like an `openjd_*` directive but doesn't match any known pattern (e.g.,
`openjd_ENV: FOO=bar` with wrong case, or `openjd_env:FOO=bar` missing the space), the
filter checks specifically for env-related directives:

1. Performs a case-insensitive check for `openjd_env`, `openjd_redacted_env`, or
   `openjd_unset_env` followed by a colon, space, or end-of-string
2. If it matches, returns a `Fail` callback with `cancel: true` whose value is the
   error text; `process_line` sends `ActionMessage::Fail` with that text, then
   `ActionMessage::CancelMarkFailed` with the fixed message described above
3. The session cancels the action with `Failed` state

Only env-related directives are checked for malformation because they have side effects
(setting/unsetting environment variables). Malformed `openjd_progress`, `openjd_status`,
and `openjd_fail` are silently ignored — they don't affect session state, so a false
positive would be more harmful than a missed directive.

## Redaction

### How redaction works

When `openjd_redacted_env: NAME=VALUE` is processed:

1. The value is added to `redacted_values: HashSet<String>`
2. For multiline values, the first and last lines are added to `redacted_values`,
   and middle lines are added to `redacted_lines: HashSet<String>`
3. All subsequent log lines are checked against both sets
4. Matches are replaced with `"********"` (fixed-length, 8 asterisks)

A filter given a `SharedRedactions` (`Arc<Mutex<RedactionSet>>`, crate-private) with
`set_shared_redactions` adds its own values to the set, adds every value it registers to it as
well as to its own sets, and redacts with the shared set's values and lines. Each action has
its own filter, so this is how actions that run at the same time redact each other's values:
a Service's `onRun` and its `onHealthCheck` invocations, and an Environment's daemon beside the
Session's other actions. A Service Session gives one set to every action it runs
([service-session.md](service-session.md)), and so does any Session from the moment it starts a
daemon ([daemons.md](daemons.md)); `ActionFilter::fork` keeps it for a daemon's drain after the
exit (`shared_redactions_reach_every_filter_that_shares_them`). The set also carries a multi-line
value's parts and inner lines to the actions that run later, which a value passed to
`add_redacted_values` (a whole value only) does not. `ScriptRunnerBase::shared_redactions`
carries the set to the filter of each action its runner runs.

The payloads of `openjd_status` and `openjd_fail` are redacted the same way before they go
into their `FilterCallback`, for every kind of action: a Task's, an Environment's, and a
Service's. Those texts travel beyond the log, into the action's `ActionStatus`
(`status_message`, `fail_message`) and a Service failure's reason, so a value registered with
`openjd_redacted_env` reaches none of them. Tests: `test_session.rs`
`test_task_status_and_fail_messages_are_redacted` (a Task) and `test_service_session.rs`
`reported_failure_message_is_redacted` (a Service).

### Why fixed-length replacement

Variable-length replacement (matching the original value's length) would leak information
about the value's size. Fixed-length replacement is a security best practice for
credential redaction.

### When the document does not declare `REDACTED_ENV_VARS`

`ActionFilter::new`'s `redactions_enabled` argument is the gate of
Python's `_redactions_enabled()`: true when the spec revision is newer than
2023-09 or the running action's *document* declares `REDACTED_ENV_VARS`. The
runner sets it per action from that document's profile
(`Session::env_redactions_enabled` for an entered Environment's `onEnter` /
`onExit`, the Session's own profile for Tasks and for a Service Session's
actions — see [session.md § Enter](session.md#enter)), so an attached
Environment Template without the extension is gated by *its* `extensions`, not
the Job Template's, and vice versa.

With `redactions_enabled = false` a well-formed `openjd_redacted_env: NAME=VALUE`
is still parsed: the value joins the redaction set, the line is rewritten to
`NAME=********`, and the `RedactedEnv` callback is still returned (so the
Session can redact the value from later output) — but no variable is set.
Since the log then shows exactly what a successful directive shows, the filter
also emits a **WARN** record in the action's own output stream:

```
Received openjd_redacted_env for 'NAME' but the REDACTED_ENV_VARS extension is not declared; the variable is not set.
```

- It names the variable only, never the value.
- It is a `LogContent::COMMAND_OUTPUT` record (Python logs its
  `Received openjd_redacted_env message but REDACTED_ENV_VARS extension is not
  enabled` warning as `COMMAND_OUTPUT` too), so consumers that show an action's
  output — the CLI's `SessionLogger`, a worker's session log — show it with the
  redacted line it explains; see [logging.md § Log levels and
  classification](logging.md#log-levels-and-classification).
- It is emitted through `session_tagged_log!` with the filter's `log_tag()`
  (its session and action tags), so in a Service Session it reads
  `[Service <name>] Received openjd_redacted_env for 'NAME' …` like every other
  line of that Session, and `[<session>] [onHealthCheck] …` for the
  concurrent check.
- It is emitted at most once per directive line, by the filter alone: the
  Session's `apply_message` and the Service Session's `apply_foreground_message`
  drop the variable silently (the latter's `log_env_message_ignored` is the
  different "env message from `onRun` / `onExit`" case).
- It honors `openjd_session_runtime_loglevel` like the command output it
  accompanies: suppressed once the action has raised the level above WARNING.
- A well-formed directive with the extension declared logs no warning. (The
  other WARN the filter emits — `Malformed openjd_redacted_env command: invalid
  format. No environment variable will be set.` — is the `redactions_enabled =
  true` handling of an unparseable payload, which does not cancel the action;
  without the extension a malformed payload cancels it instead, see
  [Malformed Command Detection](#malformed-command-detection).)

### Redaction ordering and the `echo_openjd_directives` flag

When `openjd_redacted_env: NAME=VALUE` is processed, the secret is added to
`redacted_values` *before* the originating line is considered for pass-through.
The line that the filter returns has `NAME=VALUE` rewritten to `NAME=********`
already, so it is safe to log when `echo_openjd_directives = true` (the
default). Any
later log line that happens to contain the secret value verbatim is also
redacted on the way through `apply_redaction`. This means
`echo_openjd_directives = false` is *not* a security feature — it just removes
directive lines from operator-facing output. Redaction is what protects the
secret, and it is in effect regardless of the echo flag.

### JSON-encoded env var format

Environment variable values can be JSON-encoded (e.g., `openjd_env: {"NAME": "VALUE"}`).
The filter detects JSON format and decodes it, supporting values that contain newlines
or special characters that can't be represented in the simple `NAME=VALUE` format.

## Integration with Subprocess

The subprocess stdout loop calls `filter.filter_message(line, session_id)` for each line:

```rust
let (callbacks, pass_through, modified_line) = filter.filter_message(&line, session_id);
for cb in callbacks {
    let msg = map_callback_to_message(cb);  // FilterCallback → ActionMessage
    let _ = message_tx.send(msg);
}
if pass_through {
    session_log!(info, session_id, LogContent::COMMAND_OUTPUT, "{}", modified_line);
}
```

Messages flow through the mpsc channel to `Session::drive_action()`. Non-directive lines
are logged with redaction applied.
