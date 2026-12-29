//! The subjects of an Orbit fleet, and who may use them. A fleet has a bus of its own, so no subject names the fleet.
//!
//! - `node.<node>.<what>`: the Hub asks or tells one node.
//! - `hub.<what>.<node>`: a node asks or tells the Hub. The node's identity is in the subject, and the directory lets a node use
//!   only its own, so the Hub reads from the subject who asks.
//! - [`CONN_EVENTS`]: the Hub tells people's apps that something changed. They read what over HTTP.

use crate::directory::Acl;
use crate::subject::is_subject;

/// Calls that carry a signed order ([`crate::order`]). The answer is the order's result.
pub const ORDER: &str = "order";
/// Calls that read a node's state, or signal it. Nothing remembers them.
pub const RPC: &str = "rpc";
/// Live logs.
pub const LOG: &str = "log";

/// Notices for people's apps.
pub const CONN_EVENTS: &str = "conn.events";

/// What the Hub tells a node about. A notice says only that something changed: the node asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Notice {
    /// The node's internet policy.
    Egress,
    /// The Instances the node hosts.
    Instances,
    /// What a Mac's settings should be.
    Managed,
    /// Who may use the AI router on the node, and how.
    ModelAccess,
    /// The apps of the node's websocket server.
    WebsocketApps,
}

impl Notice {
    /// Every notice.
    pub const ALL: [Self; 5] = [
        Self::Egress,
        Self::Instances,
        Self::Managed,
        Self::ModelAccess,
        Self::WebsocketApps,
    ];

    /// Its name in a subject.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Egress => "egress",
            Self::Instances => "instances",
            Self::Managed => "managed",
            Self::ModelAccess => "model-access",
            Self::WebsocketApps => "websocket-apps",
        }
    }

    /// The subject on which `node` hears it.
    #[must_use]
    pub fn subject(self, node: &str) -> String {
        format!("node.{node}.notice.{}", self.name())
    }
}

/// The subject of a [`ORDER`], [`RPC`] or [`LOG`] for `node`.
#[must_use]
pub fn to_node(node: &str, what: &str) -> String {
    format!("node.{node}.{what}")
}

/// The subject on which `node` tells or asks the Hub `what`.
#[must_use]
pub fn to_hub(what: &str, node: &str) -> String {
    format!("hub.{what}.{node}")
}

/// The pattern the Hub serves `what` for every node with.
#[must_use]
pub fn from_nodes(what: &str) -> String {
    format!("hub.{what}.*")
}

/// The node in a subject that [`to_hub`] made.
#[must_use]
pub fn node_of(subject: &str) -> Option<&str> {
    let (_, node) = subject.strip_prefix("hub.")?.split_once('.')?;
    (!node.is_empty() && !node.contains('.')).then_some(node)
}

/// What the directory lets `node` do: serve and hear its own subjects, and ask the Hub as itself. None for a name that is
/// not one token of a subject, which could reach another node's.
#[must_use]
pub fn node_acl(node: &str) -> Option<Acl> {
    let single = is_subject(node) && !node.contains('.');
    single.then(|| Acl {
        generation: Default::default(),
        publish: vec![format!("hub.*.{node}")],
        subscribe: vec![format!("node.{node}.>")],
    })
}

/// What the directory lets a person's app do: hear that something changed.
#[must_use]
pub fn user_acl() -> Acl {
    Acl {
        generation: Default::default(),
        publish: Vec::new(),
        subscribe: vec![CONN_EVENTS.to_owned()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_reaches_only_its_own_subjects() {
        let acl = node_acl("mini").unwrap();
        assert!(acl.may_publish(&to_hub("state", "mini")));
        assert!(acl.may_subscribe(&to_node("mini", ORDER)));
        for notice in Notice::ALL {
            assert!(acl.may_subscribe(&notice.subject("mini")));
        }
        for foreign in [
            to_hub("state", "beast"),
            to_node("mini", ORDER),
            to_node("beast", RPC),
            CONN_EVENTS.to_owned(),
        ] {
            assert!(!acl.may_publish(&foreign), "{foreign}");
        }
        for foreign in [
            to_node("beast", ORDER),
            from_nodes("state"),
            "node.*.order".to_owned(),
            ">".to_owned(),
            CONN_EVENTS.to_owned(),
            crate::directory::PRESENCE.to_owned(),
        ] {
            assert!(!acl.may_subscribe(&foreign), "{foreign}");
        }
    }

    #[test]
    fn a_name_that_could_reach_further_gets_no_rights() {
        for name in ["", "*", ">", "a.b", "a.>", "a b", "mini.*"] {
            assert_eq!(node_acl(name), None, "{name}");
        }
    }

    #[test]
    fn a_persons_app_only_listens() {
        let acl = user_acl();
        assert!(acl.publish.is_empty() && acl.may_subscribe(CONN_EVENTS));
        for other in ["node.mini.order", crate::directory::PRESENCE, ">"] {
            assert!(!acl.may_subscribe(other), "{other}");
        }
    }

    #[test]
    fn the_hub_reads_the_node_from_the_subject() {
        assert_eq!(node_of(&to_hub("state", "mini")), Some("mini"));
        for other in ["hub.state", "hub.state.", "hub.state.a.b", "node.a.order"] {
            assert_eq!(node_of(other), None, "{other}");
        }
    }
}
