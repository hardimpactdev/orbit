//! How a node proves that a changed firewall table still lets it reach the Hub: over a connection it opened after the
//! table was loaded, it asks the Hub to confirm the snapshot the table comes from. Without the answer it puts the last
//! confirmed table back.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Applied;

/// How long a node tries to reach the Hub before it puts the confirmed table back.
pub const LIMIT: Duration = Duration::from_secs(20);

/// How long a change of the firewall waits for its turn on the node. A change ahead of it can wait [`LIMIT`] for the Hub
/// and then put the former table back.
pub const TURN: Duration = Duration::from_secs(60);

/// The name of the connection a node opens for one confirmation. It is not the agent's main one, which says whether the
/// node is online.
pub const CONNECTION: &str = "orbit-agent firewall confirmation";

/// The member of a `node.converge` order that an operator asked for. The agent then tries the facts of the node again
/// that the Hub did not confirm before, such as the roles a failed order left behind. An order without it leaves them.
pub const RETRY_PARAM: &str = "retry_firewall";

/// Only the authenticated agent may publish on its node's subject.
pub fn subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.firewall_confirm")
}

/// One question, asked over one new connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    nonce: Uuid,
    /// The snapshot the loaded table comes from.
    pub applied: Applied,
}

/// The Hub sends it only for a snapshot it gave out to that node. There is no other answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    node: String,
    #[serde(flatten)]
    request: Request,
}

impl Request {
    /// Never reuse a request: an answer to an earlier one proves nothing about this connection.
    pub fn fresh(applied: Applied) -> Self {
        Self {
            nonce: Uuid::new_v4(),
            applied,
        }
    }

    /// The responder takes the node from the validated subject alone.
    pub fn confirm(self, node: &str) -> Reply {
        Reply {
            node: node.to_owned(),
            request: self,
        }
    }

    /// Whether `payload` answers exactly this request of `node`.
    pub fn confirmed_by(&self, node: &str, payload: &[u8]) -> bool {
        serde_json::from_slice::<Reply>(payload)
            .is_ok_and(|reply| reply.node == node && reply.request == *self)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;
    use crate::firewall::{Snapshot, TransportPorts};

    #[test]
    fn a_wrong_nonce_node_revision_or_digest_is_refused() {
        assert_eq!(subject("alt", "n1"), "alt.agent.n1.firewall_confirm");
        let applied = |revision, port| {
            let ports = TransportPorts::bootstrap(NonZeroU16::new(port).unwrap());
            Snapshot::new(revision, Vec::new(), ports, Vec::new()).applied()
        };
        let request = Request::fresh(applied(4, 4253));
        let answer = |request: Request, node: &str| {
            let sent: Request =
                serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
            serde_json::to_vec(&sent.confirm(node)).unwrap()
        };
        assert!(request.confirmed_by("n1", &answer(request, "n1")));
        let with = |applied| Request { applied, ..request };
        for (wrong, node) in [
            (Request::fresh(request.applied), "n1"),
            (request, "n2"),
            (with(applied(5, 4253)), "n1"),
            (with(applied(4, 4254)), "n1"),
        ] {
            assert!(
                !request.confirmed_by("n1", &answer(wrong, node)),
                "{wrong:?}"
            );
        }
        for malformed in ["", "{}", "null"] {
            assert!(!request.confirmed_by("n1", malformed.as_bytes()));
        }
    }
}
