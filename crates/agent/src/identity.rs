//! Who this agent is on NATS, on the bulk lane and in its forwarding proof ([`Wire`]), on Linux and macOS alike.
//!
//! It is the node's identity, a UUID the Hub gave the node at its enrollment. An agent from before that knows itself by its
//! node's name, until it moves ([`move_to_identity`]): it finishes its work, asks the Hub for the identity, checks the answer
//! with the pinned Hub key, stores it for good, and starts again as that. There is no way back. A crash before the identity is
//! stored leaves the agent its name, and the next start begins anew. A crash after that finds the identity.
//!
//! The identity can be in the agent's settings and in its state. Two that differ stop the agent: it cannot know which node it
//! is ([`resolve`]).

use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use orbit_proto::identity::{self, BUSY, Reply, Request, UNAVAILABLE, is_node_id};

use crate::lane::HubKey;

/// How soon the agent asks again while its node has work under way.
const BUSY_PAUSE: Duration = Duration::from_secs(5);
/// How soon it asks again when nobody answered, and the most that grows to. A Hub from before identities never answers, and
/// refuses the question in a way that has the agent connect anew.
const FIRST_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(600);
/// How long the Hub may take to answer.
const ANSWER: Duration = Duration::from_secs(10);
/// The most bytes that [`whoami`] reads.
const WHOAMI_LIMIT: usize = 64 * 1024;

/// Who the agent is on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wire {
    /// The one token of its node in subjects, seals, certificates and its forwarding proof.
    pub token: String,
    /// The token is the node's name: the agent has yet to move.
    pub named: bool,
}

/// Who the agent of the node called `name` is, given each place that may hold its identity, with what is in it.
///
/// # Errors
/// A place holds no identity but something else, or two places differ.
pub fn resolve(name: &str, places: &[(&str, Option<&str>)]) -> anyhow::Result<Wire> {
    let mut found: Option<(&str, &str)> = None;
    for (place, held) in places {
        let Some(id) = held else { continue };
        ensure!(is_node_id(id), "{place} must hold the node's UUID");
        if let Some((other, first)) = found {
            ensure!(
                first == *id,
                "{other} and {place} hold different node identities; the agent does not start until one of them is right"
            );
        }
        found = Some((place, id));
    }
    Ok(match found {
        Some((_, id)) => Wire {
            token: id.to_owned(),
            named: false,
        },
        None => Wire {
            token: name.to_owned(),
            named: true,
        },
    })
}

/// The identity in the file at `path`; none without the file.
///
/// # Errors
/// The file cannot be read, is a link, or holds something else.
pub fn load(path: &Path) -> anyhow::Result<Option<String>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path);
    let file = match file {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    let mut text = String::new();
    file.take(256)
        .read_to_string(&mut text)
        .with_context(|| format!("read {}", path.display()))?;
    let id = text.trim();
    ensure!(
        is_node_id(id),
        "{} does not hold the node's UUID",
        path.display()
    );
    Ok(Some(id.to_owned()))
}

/// Stores the identity `id` in the file at `path`, privately, whole and for good.
///
/// # Errors
/// The file holds another identity, or could not be written.
pub fn store(path: &Path, id: &str) -> anyhow::Result<()> {
    ensure!(is_node_id(id), "the node's identity is no UUID");
    let written = orbit_atomic_file::Publish::new(0o600)
        .no_replace()
        .write(path, format!("{id}\n").as_bytes());
    match written {
        Ok(()) => Ok(()),
        Err(error) => match load(path)? {
            Some(held) if held == id => Ok(()),
            Some(_) => bail!("{} holds another node identity", path.display()),
            None => Err(error).with_context(|| format!("write {}", path.display())),
        },
    }
}

/// Asks the Hub at `hub` over HTTPS which identity the node called `node` has, from the node's own `address`, by which the Hub
/// knows who asks. None from a Hub that gives nodes no identity yet.
///
/// # Errors
/// The Hub did not answer, or about another node.
pub async fn whoami(
    hub: &str,
    address: Option<std::net::IpAddr>,
    node: &str,
) -> Result<Option<String>, String> {
    let unanswered = |why: &dyn std::fmt::Display| {
        format!("node.identity_unavailable: the Hub did not say which node this is: {why}")
    };
    let client = orbit_http::HardenedClient::new(ANSWER, ANSWER)
        .builder()
        .local_address(address)
        .timeout(ANSWER)
        .build()
        .map_err(|error| unanswered(&error))?;
    let hub = hub.trim_end_matches('/');
    let ask = client.get(format!("{hub}/api/v1/nodes/whoami"));
    let answer = ask.send().await;
    let answer = answer.map_err(|error| unanswered(&error.without_url()))?;
    let status = answer.status();
    if !status.is_success() {
        return Err(unanswered(&status));
    }
    let answer: serde_json::Value = orbit_http::read_bounded_json(answer, WHOAMI_LIMIT)
        .await
        .map_err(|_| unanswered(&"its answer cannot be read"))?;
    let answer = &answer["data"];
    if answer["node"] != node {
        return Err(unanswered(&"its answer is about another node"));
    }
    match &answer["id"] {
        serde_json::Value::Null => Ok(None),
        id => id
            .as_str()
            .filter(|id| is_node_id(id))
            .map(|id| Some(id.to_owned()))
            .ok_or_else(|| unanswered(&"its answer holds no UUID")),
    }
}

/// What an agent asks for its identity with.
pub struct Mover {
    /// Its connection as `node`.
    pub client: async_nats::Client,
    pub prefix: String,
    /// Its node's name.
    pub node: String,
    /// The public half of its NATS key.
    pub nats_key: String,
    pub hub_key: HubKey,
}

/// What came of one question.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    Identity(String),
    /// The node has work under way.
    Busy,
    /// Nobody answered, or not with an answer that counts.
    Unanswered(String),
}

impl Mover {
    async fn ask(&self) -> Asked {
        let request = Request::new();
        let Ok(payload) = serde_json::to_vec(&request) else {
            return Asked::Unanswered("the question cannot be written".into());
        };
        let subject = identity::subject(&self.prefix, &self.node);
        let asked = tokio::time::timeout(ANSWER, self.client.request(subject, payload.into()));
        let answer = match asked.await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => return Asked::Unanswered(error.to_string()),
            Err(_) => return Asked::Unanswered("the Hub did not answer in time".into()),
        };
        self.read(&request, &answer.payload)
    }

    /// Reads the Hub's answer to `request`. One that the pinned Hub did not sign for this agent and this question counts for
    /// nothing. An agent that pinned no key yet takes what the broker brings, as it does with its orders.
    fn read(&self, request: &Request, answer: &[u8]) -> Asked {
        let identity = match serde_json::from_slice(answer) {
            Ok(Reply::Identity(identity)) => identity,
            Ok(Reply::Refused { code, .. }) if code == BUSY => return Asked::Busy,
            Ok(Reply::Refused { code, .. }) if code == UNAVAILABLE => {
                return Asked::Unanswered("the Hub could not answer".into());
            }
            Ok(Reply::Refused { .. }) => {
                return Asked::Unanswered("the Hub refused to name the node's identity".into());
            }
            Err(_) => return Asked::Unanswered("the Hub's answer cannot be read".into()),
        };
        let counts = match self.hub_key.get() {
            Some(hub) => identity.verify(&hub, request, &self.node, &self.nats_key),
            None => is_node_id(&identity.node_id),
        };
        if counts {
            Asked::Identity(identity.node_id)
        } else {
            Asked::Unanswered("the answer is not one the pinned Hub signed for this agent".into())
        }
    }
}

/// Moves the agent to its node's identity: asks for it as long as it takes, each time only once `idle` returned, and stores it
/// with `store`. The caller then ends every connection and starts again: the Hub sends the name nothing more.
///
/// # Errors
/// The identity could not be stored. The Hub waits for the agent by now, so the agent has to start again, under its name.
pub async fn move_to_identity<Idle: Future<Output = ()>>(
    mover: &Mover,
    idle: impl Fn() -> Idle,
    store: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    let mut pause = FIRST_PAUSE;
    loop {
        idle().await;
        match mover.ask().await {
            Asked::Identity(id) => {
                store(&id).context("store the node's identity")?;
                tracing::info!(node = %mover.node, %id, "the agent has its node's identity; it starts again as that");
                return Ok(id);
            }
            Asked::Busy => {
                pause = FIRST_PAUSE;
                tokio::time::sleep(BUSY_PAUSE).await;
            }
            Asked::Unanswered(why) => {
                tracing::debug!(%why, again_in = ?pause, "the agent keeps its node's name for now");
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
        }
    }
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod tests;
