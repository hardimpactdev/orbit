//! Instance and Process logs: the one-shot `instance.logs` read and live logs ([`follow`]).
//!
//! Ported from the old Orbit agent's `apps/agent/src/logs/` (ADR 0153). One rule cuts and redacts every line, for the
//! one-shot read and for live streams alike:
//!
//! - an Instance's application log is read by [`laravel::LaravelTail`] (the one-shot read is the first lines of a
//!   stream);
//! - a Process's journal is followed by [`journal`], which cuts entries as `process.logs` does;
//! - a docker Process's container is followed by [`docker`] through the Docker Engine API.
//!
//! The Hub opens one live log on the message bus per viewer, with the source and the number of first lines. The node refuses
//! it, or sends an empty frame and then the log's events. The log ends with its source, or when the viewer leaves.

pub mod controller;
pub mod docker;
pub mod events;
pub mod journal;
pub mod laravel;
pub mod limits;

use std::sync::Arc;

use bytes::Bytes;
use orbit_bus_client::client::LogWriter;
use orbit_bus_client::link::{CONNECTION_WINDOW, STREAM_WINDOW};
use orbit_bus_proto::Refusal;
use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use super::roles::runtime::Flavor;
use laravel::{LaravelTail, Unavailable};
use orbit_redact::Redactor;

pub use controller::Streams;

/// The most streams one node runs at once. All of them may stand still, and the rest of the node's connection goes on.
pub const MAX_STREAMS: usize = 6;
const _: () = assert!(MAX_STREAMS * STREAM_WINDOW < CONNECTION_WINDOW);
/// The most first lines a stream or a one-shot read asks for.
pub const MAX_LINES: u64 = 1_000;

/// What one stream reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// An Instance's application log, inside its container's root folder on this node (a production release's
    /// shared volume through `mount`).
    Laravel {
        root: String,
        mount: Option<laravel::Mount>,
        application: String,
        forbidden: Vec<u32>,
    },
    /// A Process's journal unit on this node.
    Journal {
        unit: String,
        guest: Option<journal::Guest>,
    },
    /// A docker Process's container on this node.
    Docker { container: String, process_id: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSpec {
    pub id: String,
    pub lines: usize,
    pub source: Source,
}

/// A stream's source as the Hub names it. The agent resolves it to what it reads; the Hub never names a path
/// on the node.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Named {
    /// An Instance's application log: a development container's, or a production Instance's live release's.
    Instance {
        instance_id: u64,
        application: String,
        /// `production` for a live release; a development container's log when absent.
        #[serde(default)]
        flavor: Flavor,
    },
    /// A Process's journal.
    Process {
        process_id: u64,
        name: String,
        instance_id: Option<u64>,
        #[serde(default)]
        production: bool,
    },
    /// A docker Process's container output.
    Docker { process_id: u64, name: String },
}

/// What the Hub opens a live log with.
#[derive(Debug, Deserialize)]
struct Opened {
    lines: u64,
    source: Named,
}

fn resolve(ctx: &Context, named: Named) -> Result<Source, String> {
    match named {
        Named::Instance {
            instance_id,
            application,
            flavor,
        } => {
            let at = super::instance::log_root(ctx, instance_id, &application, flavor)?;
            Ok(Source::Laravel {
                root: at.root,
                mount: at.mount,
                application,
                forbidden: at.forbidden,
            })
        }
        Named::Process {
            process_id,
            name,
            instance_id,
            production,
        } => {
            let (unit, guest) =
                super::processes::owned_journal(ctx, process_id, &name, instance_id, production)?;
            Ok(Source::Journal { unit, guest })
        }
        Named::Docker { process_id, name } => Ok(Source::Docker {
            container: super::processes::docker::owned_container(
                &super::processes::docker::Docker,
                &ctx.roles.prefix,
                process_id,
                &name,
            )
            .map_err(|e| e.to_string())?,
            process_id,
        }),
    }
}

/// The log a request names. No message quotes the request.
fn opened(ctx: &Context, request: &[u8]) -> Result<StreamSpec, String> {
    let opened: Opened =
        serde_json::from_slice(request).map_err(|_| "log.invalid: the request names no log")?;
    if !(1..=MAX_LINES).contains(&opened.lines) {
        return Err("log.invalid: lines is 1 to 1,000".into());
    }
    Ok(StreamSpec {
        id: uuid::Uuid::new_v4().simple().to_string(),
        lines: usize::try_from(opened.lines).map_err(|e| e.to_string())?,
        source: resolve(ctx, opened.source)?,
    })
}

/// Why the node opens no log. A reason without a code of its own gets one.
fn refusal(reason: &str) -> Refusal {
    let reason = orbit_redact::redact_credentials(reason);
    let coded = reason.split_once(": ").filter(|(code, _)| {
        code.contains('.')
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_' || b == b'.')
    });
    match coded {
        Some((code, message)) => Refusal::new(code, message),
        None => Refusal::new("log.refused", reason),
    }
}

/// Serves one live log to `log`, as the Hub's `request` names it.
///
/// # Errors
/// The node opens no such log.
pub async fn follow(ctx: Arc<Context>, request: Bytes, log: LogWriter) -> Result<(), Refusal> {
    let streams = ctx.logs.clone();
    let spec = tokio::task::spawn_blocking(move || opened(&ctx, &request))
        .await
        .map_err(|_| refusal("the log's source could not be read"))?
        .map_err(|reason| refusal(&reason))?;
    streams.send(spec, &log).await
}

#[derive(Debug, Deserialize)]
struct InstanceLogsParams {
    instance_id: u64,
    application: String,
    /// `production` for a live release; a development container's log when absent.
    #[serde(default)]
    flavor: Flavor,
    lines: u64,
}

/// `instance.logs`: the newest `lines` lines of the Instance's application log, from at most its last 256 KiB, each
/// line cut to 8 KiB and redacted, as a stream's first lines are. Answers `{lines, logs}`; an Instance without a log
/// answers an empty `logs`.
pub fn instance_logs(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: InstanceLogsParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid params: {e}"))?;
    if !(1..=MAX_LINES).contains(&p.lines) {
        return Err("params.lines is 1 to 1,000".into());
    }
    let lines = usize::try_from(p.lines).map_err(|e| e.to_string())?;
    let at = super::instance::log_root(ctx, p.instance_id, &p.application, p.flavor)?;
    let raw = LaravelTail::new(&at.root, &p.application, at.forbidden)
        .mounted(at.mount)
        .start(lines)
        .map_err(|Unavailable(what)| format!("instance.log_unreadable: {what}"))?;
    Ok(json!({"lines": p.lines, "logs": redacted_text(raw)}))
}

/// Lines as one text, each cut to 8 KiB and redacted with the stream rule, ending with a newline when not empty.
fn redacted_text(raw: Vec<String>) -> String {
    let mut redactor = Redactor::default();
    let mut text = String::new();
    for line in raw {
        if let Some(line) = redactor.line(&line) {
            text.push_str(&limits::cut_line(&line, limits::MAX_LINE_BYTES));
            text.push('\n');
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Hub names `flavor` only for a production Instance: a log without it is a development container's.
    #[test]
    fn a_log_without_a_flavor_is_a_development_container_s() {
        let p: InstanceLogsParams = serde_json::from_value(
            json!({"instance_id": 3, "application": "/srv/workspace/shop", "lines": 5}),
        )
        .unwrap();
        assert_eq!(p.flavor, Flavor::Development);
        let named: Named = serde_json::from_value(
            json!({"type": "instance", "instance_id": 3, "application": "/srv/workspace/shop"}),
        )
        .unwrap();
        assert!(matches!(
            named,
            Named::Instance {
                flavor: Flavor::Development,
                ..
            }
        ));
        let p: InstanceLogsParams = serde_json::from_value(
            json!({"instance_id": 3, "application": "/srv/workspace/shop", "lines": 5, "flavor": "production"}),
        )
        .unwrap();
        assert_eq!(p.flavor, Flavor::Production);
    }

    #[test]
    fn a_refused_log_says_why_and_quotes_nothing() {
        let ctx = crate::executor::tests::ctx();
        let source = json!({"type": "docker", "process_id": 1, "name": "hunter2"});
        for request in [
            json!({"source": source}),
            json!({"lines": 0, "source": source}),
            json!({"lines": 1_001, "source": source}),
            json!({"lines": 5, "source": {"type": "file", "path": "/hunter2"}}),
        ] {
            let reason = opened(&ctx, request.to_string().as_bytes()).unwrap_err();
            let refused = refusal(&reason);
            assert_eq!(refused.code, "log.invalid", "{request}");
            assert!(!refused.message.contains("hunter2"), "{refused}");
        }
        let inactive = refusal("process.target_inactive: the Process does not run");
        assert_eq!(inactive.code, "process.target_inactive");
        assert_eq!(refusal("open: failed").code, "log.refused");
    }

    #[test]
    fn the_one_shot_text_is_redacted_and_cut_like_a_stream() {
        let text = redacted_text(vec![
            "plain".into(),
            "DB_PASSWORD=hunter2hunter2".into(),
            "x".repeat(9000),
        ]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "plain");
        assert!(!lines[1].contains("hunter2"), "{}", lines[1]);
        assert!(lines[1].contains(orbit_redact::REDACTED));
        assert!(lines[2].ends_with(limits::TRUNCATED));
        assert!(lines[2].len() <= limits::MAX_LINE_BYTES);
        assert_eq!(redacted_text(vec![]), "");
    }
}
