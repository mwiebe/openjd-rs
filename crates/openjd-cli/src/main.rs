// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! OpenJD CLI — validate, summarize, and run job templates.

mod check;
mod common;
mod help;
pub mod run;
mod summary;

use clap::{Parser, Subcommand};
use log::{LevelFilter, Log, Metadata, Record};
use openjd_sessions::logging::{LogContent, LogTag};
use std::sync::OnceLock;
use std::time::Instant;

/// Global session start time and timestamp format for the logger.
static SESSION_START: OnceLock<Instant> = OnceLock::new();
static TIMESTAMP_FORMAT: OnceLock<String> = OnceLock::new();

/// Worker threads for `run` unless `TOKIO_WORKER_THREADS` is set. The Task
/// Session runs one action at a time, and one worker per core makes every
/// task start slower on a many-core host. Service Session drivers (RFC 0009)
/// run on spawned tasks too; what the run decides does not depend on the
/// count (specs/cli/architecture.md, "Runtime").
const RUN_WORKER_THREADS: usize = 2;

fn format_log_timestamp() -> String {
    let fmt = TIMESTAMP_FORMAT
        .get()
        .map(|s| s.as_str())
        .unwrap_or("relative");
    match fmt {
        "local" => jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%dT%H:%M:%S%.3f")
            .to_string(),
        "utc" => jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
        _ => {
            let start = SESSION_START.get().copied().unwrap_or_else(Instant::now);
            let d = start.elapsed();
            let h = d.as_secs() / 3600;
            let m = (d.as_secs() % 3600) / 60;
            let s = d.as_secs() % 60;
            let ms = d.subsec_millis();
            format!("{h}:{m:02}:{s:02}.{ms:03}")
        }
    }
}

/// Logger that prints, with timestamps, subprocess command output and the
/// warnings and errors openjd reports about the session itself (see
/// [`shows_record`]), plus the section banners of a Session that carries a
/// log tag (`openjd_session_tag`) — a Service Session, whose banners the CLI
/// cannot print itself since the sessions runtime enters its Environments
/// and runs its actions internally (see [`shows_tagged_record`]). The Task
/// Session has no tag; the CLI prints its banners directly, so its BANNER
/// records stay filtered. The Service Session's outermost banners,
/// `Starting Service:` and `Ending Service:`, are filtered too: the CLI
/// prints its own framed `Starting Service:` / `Stopping Service:` banners
/// around the Session, and a second copy of each said nothing new.
struct SessionLogger;

/// Whether [`SessionLogger`] prints a record: command output
/// (`COMMAND_OUTPUT`), or a problem openjd reports about the session, such as
/// a working directory it could not delete (`EXCEPTION_INFO` at `Warn` or
/// more severe). Records with no `openjd_log_content` are internal and hidden.
fn shows_record(content_bits: Option<u64>, level: log::Level) -> bool {
    let Some(bits) = content_bits else {
        return false;
    };
    let has = |flag: LogContent| bits & u64::from(flag.bits()) != 0;
    has(LogContent::COMMAND_OUTPUT)
        || (has(LogContent::EXCEPTION_INFO) && level <= log::Level::Warn)
}

/// The tagged Session banners the CLI's own framed banners already cover.
const DUPLICATE_SESSION_BANNERS: &[&str] =
    &["--------- Starting Service: ", "--------- Ending Service: "];

/// Whether [`SessionLogger`] also prints a record of a tagged Session (a
/// Service Session, RFC 0009) with text `text` and attribution `tag`: a
/// section banner (`BANNER`), other than the outermost ones the CLI frames
/// itself ([`DUPLICATE_SESSION_BANNERS`]); and, with `verbose`
/// (`--verbose`), a health probe result ([`is_probe_result`]), which the
/// sessions runtime records at DEBUG, WARN and INFO, so the probe timeline
/// of a TCP_CONNECT or STDOUT check, which has no command output of its
/// own, is visible.
fn shows_tagged_record(
    content_bits: Option<u64>,
    text: &str,
    tag: LogTag<'_>,
    verbose: bool,
) -> bool {
    let Some(bits) = content_bits else {
        return false;
    };
    let has = |flag: LogContent| bits & u64::from(flag.bits()) != 0;
    if has(LogContent::BANNER) {
        return !DUPLICATE_SESSION_BANNERS.iter().any(|b| text.contains(b));
    }
    verbose && has(LogContent::PROCESS_CONTROL) && is_probe_result(text, tag)
}

/// Whether `text`, a record attributed to `tag`, is a health probe result
/// of [`shows_tagged_record`]: once the record's own prefix
/// ([`LogTag::prefix`], from its `openjd_session_tag` and `openjd_action`
/// fields) is removed, `Service '<name>' `, or for a daemon (RFC 0014)
/// `Environment '<Environment>' daemon ` where the record's action tag is
/// `<Environment> onDaemonRun` (`<Environment> onWrapDaemonRun` when a
/// wrapping Environment's hook runs the daemon), followed by one of
///
/// - `health probe ok`, alone or with `; failure count reset from <n>`;
/// - `health probe failed (<n> of <m>): …`;
/// - `is not yet READY: …`.
///
/// The match is anchored at the start of the message, so text the Service
/// wrote, which the runtime's other records carry after the name (`Service
/// 'S' is READY: <message>`, `Canceling Service 'S' onRun: it reported
/// openjd_fail: <reason>`), never makes a record a probe result, and the
/// prefix is the record's own, so a tag holding `] ` or quotes (an
/// `--environment` label) changes nothing. A `<ServiceName>` is an
/// `<Identifier>` (Template Schemas §9.2), so the name ends at the first
/// `'`. The UNHEALTHY verdict (`Service 'S' is UNHEALTHY: …`) is not a
/// probe result, since the CLI prints its own UNHEALTHY line.
fn is_probe_result(text: &str, tag: LogTag<'_>) -> bool {
    let Some(message) = text.strip_prefix(tag.prefix().as_str()) else {
        return false;
    };
    let after_service = message
        .strip_prefix("Service '")
        .and_then(|rest| rest.split_once('\''))
        .and_then(|(_name, rest)| rest.strip_prefix(' '));
    // A daemon's subject (`daemon_subject` in openjd-sessions' daemon.rs)
    // names its Environment, which the record's action tag also names
    // (`daemon_action_tag`, with `onDaemonRun`, or `onWrapDaemonRun` when a
    // wrapper's hook runs it), so the subject is matched whole rather than
    // split at a `'` the name may hold.
    let after_daemon = || {
        let action = tag.action?;
        let environment = action
            .strip_suffix(" onDaemonRun")
            .or_else(|| action.strip_suffix(" onWrapDaemonRun"))?;
        message.strip_prefix(format!("Environment '{environment}' daemon ").as_str())
    };
    let Some(after_name) = after_service.or_else(after_daemon) else {
        return false;
    };
    after_name == "health probe ok"
        || after_name.starts_with("health probe ok; failure count reset from ")
        || after_name.starts_with("health probe failed (")
        || after_name.starts_with("is not yet READY: ")
}

/// The line [`SessionLogger`] prints for `record`, without its timestamp,
/// or `None` when it prints nothing. `verbose` is whether `--verbose` is on
/// (the logger passes `log::max_level() >= Debug`).
fn displayed_text(record: &Record, verbose: bool) -> Option<String> {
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
    let mut v = Visitor {
        bits: None,
        session_tag: None,
        action_tag: None,
    };
    let _ = record.key_values().visit(&mut v);
    let text = record.args().to_string();
    let tag = LogTag {
        session: v.session_tag.as_deref(),
        action: v.action_tag.as_deref(),
    };
    let shown = shows_record(v.bits, record.level())
        || (tag.session.is_some() && shows_tagged_record(v.bits, &text, tag, verbose));
    shown.then_some(text)
}

impl Log for SessionLogger {
    fn enabled(&self, _metadata: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        if let Some(text) = displayed_text(record, log::max_level() >= LevelFilter::Debug) {
            let ts = format_log_timestamp();
            println!("{ts}\t{text}");
        }
    }

    fn flush(&self) {}
}

#[derive(Parser)]
#[command(name = "openjd", about = "Open Job Description CLI (Rust)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check a template for validation errors
    Check(check::CheckArgs),
    /// Print summary information about a Job Template
    Summary(summary::SummaryArgs),
    /// Run a job template locally
    #[command(after_help = help::SERVICE_ACCESS_NOTE)]
    Run(run::RunArgs),
}

fn main() {
    log::set_boxed_logger(Box::new(SessionLogger)).expect("failed to set logger");
    log::set_max_level(LevelFilter::Info);

    // Intercept `run <path> -h/--help` for context-aware help
    let args: Vec<String> = std::env::args().collect();
    if help::try_context_aware_help(&args) {
        return;
    }

    // Rewrite -tp to --task-param for Python CLI compatibility
    // (clap doesn't support multi-char short flags)
    let rewritten: Vec<String> = args
        .iter()
        .map(|a| {
            if a == "-tp" {
                "--task-param".to_string()
            } else {
                a.clone()
            }
        })
        .collect();
    let cli = Cli::parse_from(rewritten);
    let result = match cli.command {
        Commands::Check(args) => check::execute(args),
        Commands::Summary(args) => summary::execute(args),
        // Only `run` is async, so `check` and `summary` do not start a
        // runtime and its worker threads.
        Commands::Run(args) => {
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
                builder.worker_threads(RUN_WORKER_THREADS);
            }
            let rt = match builder.enable_all().build() {
                Ok(rt) => rt,
                Err(e) => exit_with_error(format!("Failed to start the async runtime: {e}")),
            };
            // Exit while the runtime is alive: dropping it waits for
            // blocking-pool work, such as a stdout read abandoned on Windows.
            if let Err(e) = rt.block_on(run::execute(args)) {
                exit_with_error(e);
            }
            Ok(())
        }
    };
    if let Err(e) = result {
        exit_with_error(e);
    }
}

fn exit_with_error(e: impl std::fmt::Display) -> ! {
    eprintln!("ERROR: {e}");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Level;

    // The bit values are written as literals so a changed flag fails here:
    // COMMAND_OUTPUT = 8, EXCEPTION_INFO = 16, FILE_PATH = 2, PROCESS_CONTROL = 32.

    #[test]
    fn command_output_is_shown_at_any_level() {
        for level in [
            Level::Error,
            Level::Warn,
            Level::Info,
            Level::Debug,
            Level::Trace,
        ] {
            assert!(shows_record(Some(8), level), "{level}");
            assert!(shows_record(Some(8 | 2), level), "{level}");
        }
    }

    #[test]
    fn exception_info_is_shown_only_at_warn_or_more_severe() {
        assert!(shows_record(Some(16), Level::Error));
        assert!(shows_record(Some(16), Level::Warn));
        assert!(
            shows_record(Some(50), Level::Warn),
            "the cleanup warning's flags"
        );
        assert!(!shows_record(Some(16), Level::Info));
        assert!(!shows_record(Some(16), Level::Debug));
    }

    #[test]
    fn other_records_are_hidden() {
        assert!(!shows_record(None, Level::Error));
        assert!(!shows_record(Some(0), Level::Error));
        assert!(!shows_record(Some(2 | 32), Level::Error));
        assert!(!shows_record(Some(1), Level::Warn));
    }

    /// What [`displayed_text`] gives for a record with message `text` and
    /// key-values `kvs`, as the sessions runtime's `session_tagged_log!`
    /// would log it.
    fn shown(text: &str, kvs: &[(&str, log::kv::Value<'_>)], verbose: bool) -> Option<String> {
        displayed_text(
            &Record::builder()
                .level(Level::Info)
                .args(format_args!("{text}"))
                .key_values(&kvs)
                .build(),
            verbose,
        )
    }

    /// The tags of the tests below, as `openjd run` makes them (`Service
    /// <name>` plus ` (from <label>)` for an attached Service): plain, with
    /// a label holding `] `, and with quotes and spaces.
    const TAGS: &[&str] = &[
        "Service S",
        "Service S (from /a] b/env.yaml)",
        "Service S (from /it's \"quoted\" ] [x] y/env.yaml)",
    ];

    /// Every health probe result shape, with the record's own tag prefix:
    /// shown with `--verbose` and only then, with a session tag alone or
    /// with an action tag as well.
    #[test]
    fn probe_results_are_shown_with_verbose_whatever_the_tag() {
        let pc = log::kv::Value::from(32u64);
        for tag in TAGS {
            for body in [
                "Service 'S' health probe ok",
                "Service 'S' health probe ok; failure count reset from 2",
                "Service 'S' health probe failed (1 of 3): onHealthCheck exit code: 1",
                "Service 'S' is not yet READY: TCP connect to port 'main' (127.0.0.1:1) refused",
            ] {
                let text = format!("[{tag}] {body}");
                let kvs = [
                    ("openjd_log_content", pc.clone()),
                    ("openjd_session_tag", log::kv::Value::from(*tag)),
                ];
                assert_eq!(shown(&text, &kvs, true), Some(text.clone()), "{text}");
                assert_eq!(shown(&text, &kvs, false), None, "{text}");

                let text = format!("[{tag}] [onHealthCheck] {body}");
                let kvs = [
                    ("openjd_log_content", pc.clone()),
                    ("openjd_session_tag", log::kv::Value::from(*tag)),
                    ("openjd_action", log::kv::Value::from("onHealthCheck")),
                ];
                assert_eq!(shown(&text, &kvs, true), Some(text.clone()), "{text}");
            }
        }
    }

    /// The runtime's READY and `openjd_fail` records carry text the
    /// Service wrote after its name. A probe phrase in that text does not
    /// make them probe results, so `--verbose` does not print them beside
    /// the CLI's own line; nor does it the UNHEALTHY verdict.
    #[test]
    fn service_text_with_a_probe_phrase_is_not_a_probe_result() {
        let pc = log::kv::Value::from(32u64);
        for tag in TAGS {
            for phrase in [
                "health probe ok",
                "health probe failed (1 of 2): x",
                "is not yet READY: x",
            ] {
                for body in [
                    format!("Service 'S' is READY: {phrase}"),
                    format!("Canceling Service 'S' onRun: it reported openjd_fail: {phrase}"),
                    format!(
                        "Service 'S' is UNHEALTHY: 2 consecutive health probes failed \
                         (failureThreshold: 2); last probe: {phrase}"
                    ),
                ] {
                    let text = format!("[{tag}] {body}");
                    let kvs = [
                        ("openjd_log_content", pc.clone()),
                        ("openjd_session_tag", log::kv::Value::from(*tag)),
                    ];
                    assert_eq!(shown(&text, &kvs, true), None, "{text}");
                }
            }
        }
    }

    /// The prefix stripped is the record's own: a record whose text does
    /// not start with it, or that has no session tag, is not a probe
    /// result, and a message that only resembles a probe shape is not one.
    #[test]
    fn a_probe_result_needs_its_own_prefix_and_shape() {
        let pc = log::kv::Value::from(32u64);
        let tagged = |tag: &'static str| {
            [
                ("openjd_log_content", pc.clone()),
                ("openjd_session_tag", log::kv::Value::from(tag)),
            ]
        };
        // Another tag's prefix.
        assert_eq!(
            shown(
                "[Service T] Service 'S' health probe ok",
                &tagged("Service S"),
                true
            ),
            None
        );
        // A prefix that ends early: the label holds `] `.
        assert_eq!(
            shown(
                "[Service S (from /a] Service 'S' health probe ok",
                &tagged("Service S (from /a] b/env.yaml)"),
                true
            ),
            None
        );
        // No session tag: the Task Session's records are never probe results.
        assert_eq!(
            shown(
                "Service 'S' health probe ok",
                &[("openjd_log_content", pc.clone())],
                true
            ),
            None
        );
        for body in [
            "Service 'S' health probe okay",
            "Service 'S'health probe ok",
            "Service S health probe ok",
            "Service 'S' is not yet READY",
            "Service 'S' health probe failedX",
            "Service 'S' health probe ok; x",
            "Note: Service 'S' health probe ok",
        ] {
            let text = format!("[Service S] {body}");
            assert_eq!(shown(&text, &tagged("Service S"), true), None, "{text}");
        }
        // Not PROCESS_CONTROL.
        assert_eq!(
            shown(
                "[Service S] Service 'S' health probe ok",
                &[
                    ("openjd_log_content", log::kv::Value::from(4u64)),
                    ("openjd_session_tag", log::kv::Value::from("Service S")),
                ],
                true
            ),
            None
        );
    }

    /// A daemon (RFC 0014) in a Service Session: its probe results carry
    /// the Session's tag and the daemon's `[<Environment> onDaemonRun]`
    /// tag (`onWrapDaemonRun` when a wrapper's hook runs it), and the subject `Environment '<Environment>' daemon ` names the
    /// Environment the action tag names, even when that name holds `'` or
    /// a probe phrase. The daemon's READY and UNHEALTHY records, a subject
    /// naming another Environment, another action's tag, and no action tag
    /// are not probe results.
    #[test]
    fn a_daemons_probe_results_are_shown_with_verbose() {
        let pc = log::kv::Value::from(32u64);
        let record = |tag: &str, action: &str, body: &str, verbose: bool| {
            let text = format!("[{tag}] [{action}] {body}");
            let kvs = [
                ("openjd_log_content", pc.clone()),
                ("openjd_session_tag", log::kv::Value::from(tag)),
                ("openjd_action", log::kv::Value::from(action)),
            ];
            (text.clone(), shown(&text, &kvs, verbose))
        };
        for tag in TAGS {
            for (env, hook) in [
                ("Helper", "onDaemonRun"),
                ("Helper", "onWrapDaemonRun"),
                ("it's ] [x] y", "onDaemonRun"),
                ("E' daemon health probe ok", "onWrapDaemonRun"),
            ] {
                let action = format!("{env} {hook}");
                let subject = format!("Environment '{env}' daemon");
                for probe in [
                    "health probe ok",
                    "health probe ok; failure count reset from 2",
                    "health probe failed (1 of 2): onDaemonHealthCheck exit code: 1",
                    "is not yet READY: onDaemonHealthCheck exit code: 1",
                ] {
                    let body = format!("{subject} {probe}");
                    let (text, got) = record(tag, &action, &body, true);
                    assert_eq!(got, Some(text.clone()), "{text}");
                    assert_eq!(record(tag, &action, &body, false).1, None, "{text}");
                    for other in ["Other onDaemonRun", &format!("{env} onDaemonHealthCheck")] {
                        let (text, got) = record(tag, other, &body, true);
                        assert_eq!(got, None, "{text}");
                    }
                    let other_subject = format!("Environment 'Other' daemon {probe}");
                    let (text, got) = record(tag, &action, &other_subject, true);
                    assert_eq!(got, None, "{text}");
                }
                for body in [
                    format!("{subject} is READY: health probe ok"),
                    format!(
                        "{subject} is UNHEALTHY: 2 consecutive health probes failed \
                         (failureThreshold: 2); last probe: health probe ok"
                    ),
                    format!("{subject} health probe okay"),
                ] {
                    let (text, got) = record(tag, &action, &body, true);
                    assert_eq!(got, None, "{text}");
                }
                // No action tag: the subject alone is not enough.
                let text = format!("[{tag}] {subject} health probe ok");
                let kvs = [
                    ("openjd_log_content", pc.clone()),
                    ("openjd_session_tag", log::kv::Value::from(*tag)),
                ];
                assert_eq!(shown(&text, &kvs, true), None, "{text}");
            }
        }
    }
}
