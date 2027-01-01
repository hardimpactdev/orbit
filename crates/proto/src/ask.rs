//! What a node tells or asks the Hub over the message bus, beside NATS while the fleet moves from one to the other. Each is a
//! call on `hub.<name>.<node>` (`orbit_bus_proto::fleet::to_hub`), answered once the Hub took it. The bus checks who the node
//! is.
//!
//! A node sends what it sends on its NATS subject, and gets the same bytes back. Where the Hub leaves a NATS request without
//! an answer, a call is refused with a code. [`NODE_ENDPOINTS`] says what stands for which NATS subject.

/// The node's whole [`crate::state::NodeState`], which it puts into a KV bucket on NATS ([`crate::kv`]). Over the bus it also
/// says which connection it is about ([`state_report`]). A node reports again, with a new `seq`, on each connection: what the
/// Hub knew from the one before counts no more.
pub const STATE: &str = "state";
/// One [`crate::Progress`] of a running order. The result repeats it, so nothing depends on this one.
pub const PROGRESS: &str = "progress";
/// One [`crate::Receipt`] of an order from the bus that ends the node's own agent: a `node.remove` that worked. The result of every
/// order is the answer to it, but this one's only other copy goes with the agent. So the agent ends only once the Hub said that it
/// stored the receipt, and nothing else, no refusal either, means that it did. The same receipt may come again.
pub const RECEIPT: &str = "receipt";
/// One [`Chat`]. It is answered once every extension took it; until then the node sends it again, and
/// nothing later of the same Instance. A node keeps no list of what happened: it tells what is true of each chat now, all of
/// it again on each connection and to each run of the Hub, so the Hub may miss the end of a run that another one followed.
/// The last of a chat is its [`crate::conn::Event::Current`], which the Hub takes each time it is told.
pub const CHAT: &str = "chat";
/// One ended [`crate::ScheduleRun`]. The node keeps it until the Hub answered.
pub const SCHEDULE_RUN: &str = "schedule-run";
/// One [`crate::process_states::Report`]. What a node sees now replaces what it told before, so it keeps none of them.
pub const PROCESS_STATES: &str = "process-states";
/// One [`crate::PowerNotice`], or the question whether an Instance may sleep.
pub const POWER: &str = "power";
/// One [`crate::object::ReadRequest`], answered with one chunk ([`crate::object::BusChunk`]).
pub const OBJECT: &str = "object";
/// One [`crate::bulk::Request`].
pub const BULK: &str = "bulk";
/// One [`crate::github_credentials::Request`].
pub const GITHUB_CREDENTIAL: &str = "github-credential";
/// The node's internet policy, or a part of it: an empty request or one `egress::Request`.
pub const EGRESS: &str = "egress";
/// One [`crate::websocket_apps::PageRequest`].
pub const WEBSOCKET_APPS: &str = "websocket-apps";
/// The Instances whose chats the node follows ([`crate::conn::Inventory`]).
pub const CONN_INVENTORY: &str = "conn-inventory";
/// Every Instance the Hub records on the node ([`crate::instance_inventory`]).
pub const INSTANCES: &str = "instances";
/// One [`crate::firewall::confirm::Request`]. It proves that the node still reaches the Hub only over a connection that the
/// node opened after it loaded the table.
pub const FIREWALL_CONFIRM: &str = "firewall-confirm";
/// The database servers that the node measures ([`crate::database_servers::Servers`]).
pub const DATABASE_SERVERS: &str = "database-servers";
/// What a Mac's settings should be ([`crate::managed`]).
pub const MANAGED: &str = "managed";
/// Whether the node forwards model requests.
pub const MODEL_FORWARDING: &str = "model-forwarding";
/// Who may use the AI router on the node, and its key.
pub const MODEL_ACCESS: &str = "model-access";
/// The credential of one Instance for the AI router.
pub const MODEL_CREDENTIAL: &str = "model-credential";

/// One [`crate::conn::Observation`] as a node tells it over the bus: only its status, without what Conn Server is free to write
/// ([`crate::conn::Event::status`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Chat {
    #[serde(flatten)]
    pub observation: crate::conn::Observation,
    /// The [`crate::conn::Observation::identity`] of the whole observation, when something was left out of it. By this digest the
    /// Hub finds that it had the same one over NATS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    whole: Option<String>,
}

impl Chat {
    /// What a node may tell of `observation`. `word` is as in [`crate::conn::Event::status`].
    #[must_use]
    pub fn of(
        observation: &crate::conn::Observation,
        word: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let event = observation.event.status(word);
        let whole = (event != observation.event).then(|| observation.identity());
        Self {
            observation: crate::conn::Observation {
                event,
                ..observation.clone()
            },
            whole,
        }
    }

    /// The identity of the observation as Conn Server caused it.
    #[must_use]
    pub fn identity(&self) -> String {
        self.whole
            .clone()
            .unwrap_or_else(|| self.observation.identity())
    }

    /// Whether what stands for the whole observation is a digest.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let digit = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        self.whole
            .as_ref()
            .is_none_or(|whole| whole.len() == 64 && whole.bytes().all(digit))
    }
}

/// The last token of each NATS subject `<prefix>.agent.<node>.<endpoint>` on which a node tells or asks the Hub something,
/// and what does the same over the bus. The Hub subscribes to no other one, so none can be without its counterpart.
pub const NODE_ENDPOINTS: [(&str, &[&str]); 17] = [
    ("progress", &[PROGRESS]),
    ("receipts", &[RECEIPT]),
    ("conn_observations", &[CHAT]),
    ("schedule_runs", &[SCHEDULE_RUN]),
    ("process_states", &[PROCESS_STATES]),
    ("power", &[POWER]),
    // One subject takes three kinds of request on NATS.
    ("object", &[OBJECT, BULK, GITHUB_CREDENTIAL]),
    ("egress_policy", &[EGRESS]),
    ("websocket_apps", &[WEBSOCKET_APPS]),
    ("conn_inventory", &[CONN_INVENTORY]),
    ("instance_inventory", &[INSTANCES]),
    ("firewall_confirm", &[FIREWALL_CONFIRM]),
    ("database_servers", &[DATABASE_SERVERS]),
    ("managed", &[MANAGED]),
    ("model_forwarding", &[MODEL_FORWARDING]),
    ("model_access", &[MODEL_ACCESS]),
    ("ai_router_credential", &[MODEL_CREDENTIAL]),
];

/// What the bus takes for the NATS `endpoint`; none for one that is not in [`NODE_ENDPOINTS`].
#[must_use]
pub fn for_endpoint(endpoint: &str) -> Option<&'static [&'static str]> {
    NODE_ENDPOINTS
        .iter()
        .find(|(name, _)| *name == endpoint)
        .map(|(_, asks)| *asks)
}

/// The NATS endpoint on which a node tells or asks `what`; none for one that has no subject of its kind there, as [`STATE`].
#[must_use]
pub fn endpoint(what: &str) -> Option<&'static str> {
    NODE_ENDPOINTS
        .iter()
        .find(|(_, asks)| asks.contains(&what))
        .map(|(name, _)| *name)
}

/// The code of a Hub that refuses what a node asks because it is not for that node.
pub const DENIED: &str = "hub.request_denied";

/// The code of a Hub that refuses a request because it is not what its name says. The same request never counts, so a node does
/// not send it again.
pub const INVALID: &str = "hub.request_invalid";

/// Everything a node tells or asks the Hub.
pub fn all() -> impl Iterator<Item = &'static str> {
    let endpoints = NODE_ENDPOINTS.iter().flat_map(|(_, asks)| *asks);
    std::iter::once(STATE).chain(endpoints.copied())
}

/// The member of a [`STATE`] report that names the node's connection to the bus.
const BUS_CONNECTION: &str = "bus_connection";

/// `report` as a node tells it over `connection`, the id the bus gave that connection. The report itself is the same as over
/// NATS. One that names no connection says nothing about what holds only while the node is connected.
///
/// # Errors
/// The report is no JSON object.
pub fn state_report(
    report: &crate::state::NodeState,
    connection: &str,
) -> serde_json::Result<Vec<u8>> {
    let mut report = serde_json::to_value(report)?;
    let members = report.as_object_mut().ok_or_else(|| {
        <serde_json::Error as serde::ser::Error>::custom("a node state is an object")
    })?;
    members.insert(BUS_CONNECTION.to_owned(), connection.into());
    serde_json::to_vec(&report)
}

/// The connection that a [`state_report`] is about.
#[must_use]
pub fn state_connection(report: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Over {
        bus_connection: Option<String>,
    }
    serde_json::from_slice::<Over>(report).ok()?.bus_connection
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn every_ask_has_one_name_that_is_one_token() {
        let names: Vec<_> = all().collect();
        let distinct: BTreeSet<_> = names.iter().collect();
        assert_eq!(distinct.len(), names.len());
        for name in names {
            assert!(crate::is_subject_token(name), "{name}");
        }
        let endpoints: BTreeSet<_> = NODE_ENDPOINTS.iter().map(|(name, _)| name).collect();
        assert_eq!(endpoints.len(), NODE_ENDPOINTS.len());
    }

    #[test]
    fn a_state_report_names_its_connection_beside_the_same_state() {
        let state = serde_json::json!({
            "node": "a", "observed_at": "2026-12-28T00:00:00Z", "roles": {}, "tools": {}, "settings": "s",
            "instance_power": {"7": "awake"},
        });
        let state: crate::state::NodeState = serde_json::from_value(state).unwrap();
        let report = state_report(&state, "00ff").unwrap();
        assert_eq!(state_connection(&report).as_deref(), Some("00ff"));
        assert_eq!(
            serde_json::from_slice::<crate::state::NodeState>(&report).unwrap(),
            state
        );
        let over_nats = serde_json::to_vec(&state).unwrap();
        assert_eq!(state_connection(&over_nats), None);
        assert_eq!(state_connection(b"x"), None);
    }

    #[test]
    fn an_endpoint_leads_to_what_stands_for_it() {
        assert_eq!(for_endpoint("power"), Some(&[POWER][..]));
        let relay = for_endpoint("object").unwrap();
        assert_eq!(relay, [OBJECT, BULK, GITHUB_CREDENTIAL]);
        assert_eq!(for_endpoint("orders"), None);
        for (name, asks) in NODE_ENDPOINTS {
            assert!(asks.iter().all(|what| endpoint(what) == Some(name)));
        }
        assert_eq!(endpoint(STATE), None);
    }
}
