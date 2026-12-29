# Session Logger

## Purpose

The CLI implements a custom `log::Log` to display real-time subprocess output during
`run` command execution. The logger filters log records by structured metadata to show
subprocess command output and `EXCEPTION_INFO` warnings and errors (not internal debug/info
messages), and formats each line
with a timestamp.

## Architecture

```
openjd-sessions subprocess loop
  │
  ├── Reads stdout line from child process
  ├── Passes through ActionFilter (openjd_* directive parsing)
  └── log::info!(openjd_log_content = LogContent::COMMAND_OUTPUT.bits(); "{line}")
      │
      └── SessionLogger::log(&record)
          ├── Extract openjd_log_content (and whether openjd_session_tag is present)
          │   from record's key-value pairs
          ├── Check if COMMAND_OUTPUT bit (0x08) is set, or EXCEPTION_INFO
          │   (0x10) is set and the level is Warn or more severe, or, on a
          │   session-tagged record, BANNER (0x01) other than the Service
          │   start/end banners, or with --verbose a PROCESS_CONTROL health
          │   probe record
          └── If so: println!("{timestamp}\t{message}")
```

## LogContent Filtering

The sessions crate uses `log`'s key-value feature to attach structured metadata to log
records. The `openjd_log_content` key carries a `LogContent` bitflag value that classifies
the log line's content type.

The CLI's `SessionLogger` displays two kinds of line (`shows_record` in `main.rs`), and
for a session-tagged record a third (below):

1. Lines with the `COMMAND_OUTPUT` bit set (bit 3, value 8): subprocess output.
2. Lines with the `EXCEPTION_INFO` bit set (bit 4, value 16) at `Warn` or more severe:
   problems openjd reports about the session itself, such as "Action failed to run" or a
   working directory that could not be deleted and the processes still holding its files.

Everything else is filtered out: internal session lifecycle messages, action status
updates, and other metadata that would clutter the user's terminal output.

The logger routes by content, not by level: a `warn`-level record with the
`COMMAND_OUTPUT` bit is printed exactly like an `info` output line (same timestamp,
no level marker), because it is addressed to the template author about their action's
output — today the sessions runtime's `Received openjd_redacted_env for 'NAME' but the
REDACTED_ENV_VARS extension is not declared; the variable is not set.` — while the
runtime's operational `log::warn!` records, which carry no `openjd_log_content`, are
dropped. See `specs/sessions/logging.md` § Log levels and classification.

One exception: a record that carries the `openjd_session_tag` key-value — one logged by a
Session created with `SessionConfig::log_tag`, which `openjd run` does for every Service
Session (`Service <name>`) — is also displayed when its `BANNER` bit is set. The sessions
runtime enters a Service Session's Environments and runs its actions internally, so the
CLI cannot print `Entering Environment: …` / `Service onEnter: …` banners for it the way it
does for the Task Session; a tagged Session's section banners are single tagged `BANNER`
lines (`[Service Files] --------- Entering Environment: Shared`), and the logger lets them
through, except `Starting Service: …` and `Ending Service: …`, which the CLI frames itself
(`DUPLICATE_SESSION_BANNERS`). With `--verbose` it also lets through a tagged Session's
health-probe records (`health probe ok`, `health probe failed (n of m): …`, `is not yet
READY: …`, with the `PROCESS_CONTROL` bit), so a `TCP_CONNECT` or `STDOUT` check's timeline,
which has no command output of its own, is visible (`shows_tagged_record` in `main.rs`; how
`is_probe_result` recognizes a probe result after removing the record's own tag prefix is in
[run.md § Output](run.md#output)). The
Task Session has no tag, so its four-line `BANNER` records stay filtered and the CLI's own
banners are not duplicated. See [run.md § Output](run.md#output).

### Visitor Pattern

The `log::Log::log()` method receives a `&Record` whose key-value pairs must be extracted
via the visitor pattern:

```rust
struct Visitor {
    bits: Option<u64>,
    session_tag: Option<String>,
    action_tag: Option<String>,
}

impl<'kvs> log::kv::VisitSource<'kvs> for Visitor {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        match key.as_str() {
            "openjd_log_content" => self.bits = value.to_u64(),
            "openjd_session_tag" => self.session_tag = Some(value.to_string()),
            "openjd_action" => self.action_tag = Some(value.to_string()),
            _ => {}
        }
        Ok(())
    }
}
```

This is verbose but necessary — `log`'s kv API doesn't provide direct key lookup. The
visitor iterates all key-value pairs and captures the ones we care about. The two tags
rebuild the record's `LogTag`, whose prefix `is_probe_result` removes (`displayed_text` in
`main.rs`).

## Timestamp Formatting

Three timestamp formats are supported, controlled by the `--timestamp-format` argument:

### Relative (default)

Elapsed time since session start in `H:MM:SS.mmm` format:

```
0:00:00.000    Session start
0:00:01.234    Hello from task
0:01:30.567    Task complete
```

Uses `SESSION_START` global (`OnceLock<Instant>`) set at the beginning of `run::execute()`.
If the global hasn't been set (shouldn't happen in normal flow), falls back to `Instant::now()`.

### Local

Local timezone timestamp in ISO 8601 format:

```
2024-03-15T14:30:45.123    Session start
2024-03-15T14:30:46.357    Hello from task
```

Uses `jiff::ZonedDateTime::now()`, which takes the time zone from the `TZ` environment variable when
it is set (an IANA name, a POSIX rule, or a TZif path; an empty `TZ` means UTC), and otherwise
from the operating system. If `TZ` is set but names no time zone jiff can resolve, or the system
time zone cannot be determined, local timestamps fall back to UTC (still without the `Z` suffix).

### UTC

UTC timestamp in ISO 8601 format with Z suffix:

```
2024-03-15T21:30:45.123Z    Session start
2024-03-15T21:30:46.357Z    Hello from task
```

Uses `jiff::Timestamp::now()`, which `strftime` formats in UTC.

## Global State

Two `OnceLock` globals store logger configuration:

```rust
static SESSION_START: OnceLock<Instant> = OnceLock::new();
static TIMESTAMP_FORMAT: OnceLock<String> = OnceLock::new();
```

These are set once by `run::execute()` and read by `format_log_timestamp()` on every log
call. `OnceLock` ensures thread-safe initialization without runtime overhead after the
first write.

`RunContext::timestamp()` delegates to the same `format_log_timestamp()` function for
directly printed status messages (for example, "Session start" and "Running step 'X'").
Logger output and command status output therefore use identical timestamp formatting.

## Log Level Control

The logger is initialized with `LevelFilter::Info` in `main()`. When `--verbose` is
passed, `run::execute()` upgrades to `LevelFilter::Debug`:

```rust
if args.verbose {
    log::set_max_level(log::LevelFilter::Debug);
}
```

This affects all log records globally, including internal sessions crate debug messages.
The `SessionLogger` still filters on `openjd_log_content`, so verbose mode primarily
affects whether debug-level subprocess output lines are displayed.

## Differences from Python CLI

| Aspect | Python | Rust |
|--------|--------|------|
| Logger type | `LocalSessionLogHandler` (logging.Handler subclass) | `SessionLogger` (log::Log impl) |
| State | Instance fields (start_time, format, entries list) | Global OnceLock statics |
| Log storage | Stores `LogEntry` objects in memory for result output | No storage; prints directly to stdout |
| Real-time output | Configurable via `print_to_stdout` flag | Always prints to stdout |
| Timestamp | `LoggingTimestampFormat` enum with `format_timestamp()` | `format_log_timestamp()` free function |

The Python CLI stores all log entries in memory and includes them in the structured result
output (`OpenJDRunResult.logs`). The Rust CLI prints logs in real-time but doesn't store
them — the structured result output includes task count and duration but not log content.
