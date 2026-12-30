//! Instance and Process logs: the one-shot `instance.logs` read and live streams (`log.streams_apply`).
//!
//! Ported from the old Orbit agent's `apps/agent/src/logs/` (ADR 0153). One rule cuts and redacts every line, for the
//! one-shot read and for live streams alike:
//!
//! - an Instance's application log is read by [`laravel::LaravelTail`] (the one-shot read is the first lines of a
//!   stream);
//! - a Process's journal is followed by [`journal`], which cuts entries as `process.logs` does;
//! - a docker Process's container is followed by [`docker`] through the Docker Engine API.
//!
//! Orbit's agent fetched the Hub's stream list over HTTPS after a prompt on its Reverb channel. Here the Hub
//! sends the whole list as one `log.streams_apply` action over NATS (at least every 15 seconds while a viewer
//! watches), and the agent publishes each stream's events on `<prefix>.logs.<node>.<stream>`. Without a list for 60
//! seconds, every stream ends (`list_unavailable`).
//!
//! On the message bus each stream is a live log of its own ([`open`]), with the same source, limits and events. Its reader's
//! stay is what keeps it open, so it needs no list.

pub mod controller;
pub mod docker;
pub mod events;
pub mod journal;
pub mod laravel;
pub mod limits;

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use super::roles::runtime::Flavor;
use laravel::{LaravelTail, Unavailable};
use orbit_redact::Redactor;

pub use controller::{Hub, Stream};

/// The most streams one node runs at once.
pub const MAX_STREAMS: usize = 16;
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

/// Exactly 32 lowercase hexadecimal characters.
pub fn valid_stream_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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

#[derive(Debug, Deserialize)]
struct Entry {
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

/// The stream `id` of an entry `{lines, source}`. The reason why there is none holds no secret.
fn spec(ctx: &Context, id: &str, entry: &Value) -> Result<StreamSpec, String> {
    let spec = Entry::deserialize(entry)
        .map_err(|e| format!("invalid stream: {e}"))
        .and_then(|entry| {
            if !(1..=MAX_LINES).contains(&entry.lines) {
                return Err("lines is 1 to 1,000".into());
            }
            let lines = usize::try_from(entry.lines).map_err(|e| e.to_string())?;
            Ok(StreamSpec {
                id: id.to_owned(),
                lines,
                source: resolve(ctx, entry.source)?,
            })
        });
    spec.map_err(|reason| orbit_redact::redact_credentials(&reason))
}

/// Opens the live log that `request` names, `{lines, source}`, for one reader. Runs on a blocking thread.
pub fn open(ctx: &Context, request: &[u8]) -> Result<Stream, String> {
    // The parser's own words may quote the request.
    let entry = serde_json::from_slice(request).map_err(|_| "the request is no stream")?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    ctx.logs.open(spec(ctx, &id, &entry)?)
}

/// Parses the stream list. Invalid entries are skipped one by one, with their reason in `refused`; a repeated ID keeps
/// its first entry; at most 16 streams are kept.
fn parse_list(ctx: &Context, params: &Value) -> Result<(Vec<StreamSpec>, Vec<Value>), String> {
    let entries = params["streams"]
        .as_array()
        .ok_or("params.streams must be a list")?;
    let mut seen = BTreeSet::new();
    let mut streams = Vec::new();
    let mut refused = Vec::new();
    for value in entries {
        let id = value["id"].as_str().filter(|id| valid_stream_id(id));
        let Some(id) = id else {
            refused.push(json!({"id": null, "reason": "the stream id is 32 lowercase hexadecimal characters"}));
            continue;
        };
        match spec(ctx, id, value) {
            Ok(spec) if seen.insert(spec.id.clone()) => streams.push(spec),
            Ok(_) => {}
            Err(reason) => refused.push(json!({
                "id": id,
                "reason": reason,
            })),
        }
    }
    streams.truncate(MAX_STREAMS);
    Ok((streams, refused))
}

/// How many streams of a list are good, and why the others are not.
#[cfg(test)]
pub fn refusals(ctx: &Context, params: &Value) -> (usize, Vec<String>) {
    let (streams, refused) = parse_list(ctx, params).unwrap();
    let reason = |entry: &Value| entry["reason"].as_str().unwrap().to_owned();
    (streams.len(), refused.iter().map(reason).collect())
}

/// `log.streams_apply`: params `{streams: [{id, lines, source}]}`, the whole list of streams this node serves.
/// Answers `{streams: [{id, state, reason?}], refused: [{id, reason}]}`.
pub fn streams_apply(ctx: &Context, params: &Value) -> Result<Value, String> {
    let (specs, refused) = parse_list(ctx, params)?;
    let states = ctx.logs.apply(specs)?;
    Ok(json!({"streams": states, "refused": refused}))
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
    fn stream_ids_are_32_lowercase_hex() {
        let id = "3f9c2a6b0d1e4f5a8b7c6d5e4f3a2b1c";
        assert!(valid_stream_id(id));
        assert!(!valid_stream_id(&id.to_uppercase()));
        assert!(!valid_stream_id(&id[1..]));
        assert!(!valid_stream_id("3f9c2a6b0d1e4f5a8b7c6d5e4f3a2b1g"));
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
