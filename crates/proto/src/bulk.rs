//! The bulk lane's control messages, and the Hub's ed25519 public key as nodes pin it. A node checks with that key what
//! the Hub signs, such as the lane's tickets, without asking the Hub. It is another key than the one Remote Control
//! tokens are signed with ([`crate::remote_control`]).
//!
//! The bytes never cross NATS: they go over mutual TLS between the two ends of a signed ticket (`crates/bulk`). A node
//! asks the Hub on its own subject ([`crate::subject::object_read`]), so the Hub knows who asks. That subject also takes
//! the reads of the NATS object buckets ([`crate::object::ReadRequest`]); [`ObjectRequest::read`] tells the two apart.

use std::net::Ipv4Addr;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::object::ReadRequest;

/// Which way an artifact moves between a node and the Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Download,
    Upload,
}

/// What a node asks the Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// A certificate for the node over this public key, a PEM `PUBLIC KEY`.
    Certify { public_key: String },
    /// A ticket for an artifact in the Hub's store.
    Ticket {
        artifact: String,
        direction: Direction,
    },
}

/// What a payload on [`crate::subject::object_read`] asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectRequest {
    /// Chunks of an object in the node's NATS in-bucket, answered with headers and chunks.
    Read(ReadRequest),
    /// Something of the bulk lane, answered with a [`Reply`].
    Bulk(Request),
    /// Neither, but named like a [`Request`]: its sender reads a [`Reply`].
    MalformedBulk,
    /// Neither.
    Malformed,
}

impl ObjectRequest {
    /// Reads `payload`. Whatever reads as a [`ReadRequest`] is one, as it was before the bulk lane.
    #[must_use]
    pub fn read(payload: &[u8]) -> Self {
        if let Ok(read) = serde_json::from_slice(payload) {
            return Self::Read(read);
        }
        if let Ok(bulk) = serde_json::from_slice(payload) {
            return Self::Bulk(bulk);
        }
        match serde_json::from_slice::<serde_json::Value>(payload) {
            Ok(other) if other.get("certify").is_some() || other.get("ticket").is_some() => {
                Self::MalformedBulk
            }
            _ => Self::Malformed,
        }
    }
}

/// A ticket's signed text. It opens a transfer for whoever also proves to be its end, so `Debug` leaves it out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignedTicket(pub String);

impl std::fmt::Debug for SignedTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignedTicket(..)")
    }
}

/// The [`Reply::Refused`] code of a Hub that cannot answer now. Asking again may help.
pub const UNAVAILABLE: &str = "bulk.unavailable";

/// What the Hub answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// The node's certificate and the Fleet Root CA certificate, both PEM.
    Certificate {
        certificate: String,
        root: String,
    },
    Ticket {
        ticket: SignedTicket,
    },
    Refused {
        code: String,
        message: String,
    },
}

/// What moves an artifact between the Hub and a node or between two nodes. The Hub chooses it for each transfer from what
/// every node that takes part reports: [`crate::BULK_LANE_CAPABILITY`] and the Hub key it pinned. An order that names none
/// is for the NATS object buckets, the only way there is on an agent that does not announce the capability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Carrier {
    /// The NATS object buckets ([`crate::object`]).
    #[default]
    Nats,
    /// The bulk lane, with a signed ticket.
    Bulk,
}

impl Carrier {
    /// The member of an order's params, or of the object in them that describes the artifact, that names its carrier.
    pub const PARAM: &str = "carrier";

    /// Whether an order leaves the carrier out.
    #[must_use]
    pub const fn is_nats(&self) -> bool {
        matches!(self, Self::Nats)
    }
}

/// The member of a transfer export's params over [`Carrier::Bulk`] that is `false` when the destination has no address to
/// read from the source at. The source then starts no export (`bulk.no_path`), but one that is under way under the
/// order's id, which may go over NATS, still gets its answer. Only the source can tell the two apart.
pub const PEER_PATH: &str = "peer_path";

/// The params of [`crate::action::BULK_OFFER`]: what a source node needs to let the ticket's destination read a staged
/// artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub ticket: SignedTicket,
    /// The destination's addresses, which the source's firewall admits to its bulk port
    /// ([`crate::firewall::TransportPorts::bulk`]) for this transfer alone.
    pub from: Vec<Ipv4Addr>,
}

/// The params of [`crate::action::BULK_FETCH`]: what a destination node needs to read the artifact of `ticket`, `bytes`
/// bytes of SHA-256 `sha256`, and keep it for the order that uses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetch {
    pub ticket: SignedTicket,
    pub sha256: String,
    pub bytes: u64,
}

/// The params of [`crate::action::BULK_RELEASE`]: what a node staged or received under the name goes, with its offer and
/// firewall rules. An artifact that is not there is released already.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub artifact: String,
}

/// The member of `node.converge` and `role.add` params that carries the Hub's ed25519 public key, unpadded base64url.
pub const HUB_KEY_PARAM: &str = "hub_public_key";

/// The variable of the agent's environment file that pins the Hub's ed25519 public key, unpadded base64url.
pub const HUB_KEY_VAR: &str = "ORBIT_HUB_PUBLIC_KEY";

/// Writes a Hub public key as [`HUB_KEY_VAR`] and [`HUB_KEY_PARAM`] carry it.
#[must_use]
pub fn encode_hub_key(key: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

/// Reads a Hub public key as [`HUB_KEY_VAR`] and [`HUB_KEY_PARAM`] carry it.
#[must_use]
pub fn parse_hub_key(text: &str) -> Option<[u8; 32]> {
    URL_SAFE_NO_PAD.decode(text.trim()).ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_hub_key_is_32_bytes_of_unpadded_base64url() {
        assert_eq!(parse_hub_key(&"A".repeat(43)), Some([0; 32]));
        let key = [0xfb; 32];
        let text = encode_hub_key(&key);
        assert_eq!(text.len(), 43);
        assert!(text.contains('-') || text.contains('_'), "{text}");
        assert_eq!(parse_hub_key(&text), Some(key));
        let padded = format!("{}=", "A".repeat(43));
        let standard = text.replace('-', "+").replace('_', "/");
        for bad in [
            "",
            "AAAA",
            &"A".repeat(44),
            &"!".repeat(43),
            &padded,
            &standard,
        ] {
            assert_eq!(parse_hub_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn one_subject_takes_object_reads_and_bulk_requests() {
        let read = |payload: serde_json::Value| ObjectRequest::read(payload.to_string().as_bytes());
        // What agents send today, the single-chunk form included.
        for payload in [
            json!({"name": "dump-0001", "after": 0}),
            json!({"name": "dump-0001", "after": 7, "batch": 8, "max_bytes": 4_194_304, "inbox": "_INBOX.a.x"}),
            // A member the reader does not know never turns a read into something else.
            json!({"name": "dump-0001", "after": 0, "ticket": {"artifact": "x", "direction": "download"}}),
        ] {
            let ObjectRequest::Read(request) = read(payload.clone()) else {
                panic!("{payload}");
            };
            assert_eq!(request.name, "dump-0001");
            assert_eq!(request.after, payload["after"]);
        }
        for (payload, request) in [
            (
                json!({"certify": {"public_key": "PEM"}}),
                Request::Certify {
                    public_key: "PEM".into(),
                },
            ),
            (
                json!({"ticket": {"artifact": "dump-0001", "direction": "upload"}}),
                Request::Ticket {
                    artifact: "dump-0001".into(),
                    direction: Direction::Upload,
                },
            ),
        ] {
            assert_eq!(serde_json::to_value(&request).unwrap(), payload);
            assert_eq!(read(payload), ObjectRequest::Bulk(request));
        }
        for payload in [
            json!({"certify": 5}),
            json!({"ticket": {"artifact": "a", "direction": "sideways"}}),
        ] {
            assert_eq!(read(payload), ObjectRequest::MalformedBulk);
        }
        for payload in [json!({}), json!({"name": "dump-0001"}), json!(7)] {
            assert_eq!(read(payload), ObjectRequest::Malformed);
        }
        assert_eq!(ObjectRequest::read(b"no json"), ObjectRequest::Malformed);
    }

    /// An agent from before the bulk lane reads no carrier, and an order without one keeps its meaning.
    #[test]
    fn an_order_names_its_carrier_only_when_it_is_the_bulk_lane() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Order {
            #[serde(default, skip_serializing_if = "Carrier::is_nats")]
            carrier: Carrier,
        }
        for (carrier, wire) in [
            (Carrier::Nats, json!({})),
            (Carrier::Bulk, json!({"carrier": "bulk"})),
        ] {
            let order = Order { carrier };
            assert_eq!(serde_json::to_value(&order).unwrap(), wire);
            assert_eq!(serde_json::from_value::<Order>(wire).unwrap(), order);
        }
    }

    #[test]
    fn a_ticket_crosses_the_wire_as_text_and_shows_in_no_debug_output() {
        let ticket = || SignedTicket("synthetic-ticket".into());
        let offer = Offer {
            ticket: ticket(),
            from: vec![Ipv4Addr::new(10, 44, 0, 2)],
        };
        assert_eq!(
            serde_json::to_value(&offer).unwrap(),
            json!({"ticket": "synthetic-ticket", "from": ["10.44.0.2"]})
        );
        let fetch = Fetch {
            ticket: ticket(),
            sha256: "a".repeat(64),
            bytes: 1,
        };
        let reply = Reply::Ticket { ticket: ticket() };
        let shown = format!("{offer:?} {fetch:?} {reply:?}");
        assert!(!shown.contains("synthetic-ticket"), "{shown}");
    }
}
