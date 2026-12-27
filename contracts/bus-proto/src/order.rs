//! Orders for a node. The Hub signs each one with its Ed25519 key, and the node checks it with the key it pinned before it
//! writes anything down. The bus carries an order as a payload it cannot read, so a faulty bus can neither make one nor
//! change it.
//!
//! The parameters are not encrypted here: QUIC does that on the wire, and the bus keeps nothing. They may hold passwords,
//! so nothing shows them.
//!
//! The signature covers [`CONTEXT`] too. The same key signs transfer tickets and the tickets for people's apps
//! ([`crate::ticket`]), and none of them can pass for an order.

use serde::{Deserialize, Serialize};

/// What the signature covers before the order.
pub const CONTEXT: &[u8] = b"orbit-bus-order:v1\0";
/// How far ahead an order may expire, in seconds. A node remembers its orders for much longer, so an order that somebody
/// kept and sends again finds that it ran, or has expired.
pub const LONGEST: i64 = 24 * 60 * 60;

/// One order.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    /// Names the order for good: the Hub sends the same one again under the same id.
    pub order_id: String,
    /// What to do.
    pub kind: String,
    /// The one node that shall do it.
    pub node: String,
    /// When the node must not begin it any more, in Unix seconds.
    pub expires_at: i64,
    /// How, in the kind's own format.
    pub params: Vec<u8>,
}

impl std::fmt::Debug for Order {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Order")
            .field("order_id", &self.order_id)
            .field("kind", &self.kind)
            .field("node", &self.node)
            .field("expires_at", &self.expires_at)
            .field("params_bytes", &self.params.len())
            .finish()
    }
}

#[cfg(feature = "authority")]
mod authority {
    use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};

    use super::{CONTEXT, LONGEST, Order};
    use crate::directory::{PublicKey, from_bytes, to_bytes};
    use crate::ticket::CLOCK_SKEW;
    use crate::{FrameError, MAX_PAYLOAD, Refusal, code};

    impl Order {
        /// The signed order. Only the Hub holds `key`.
        ///
        /// # Errors
        /// [`FrameError::TooLarge`] when it does not fit one payload.
        pub fn sign(&self, key: &SigningKey) -> Result<Vec<u8>, FrameError> {
            let body = to_bytes(self)?;
            let signature = key.sign(&[CONTEXT, &body].concat()).to_bytes();
            let signed = [&signature[..], &body].concat();
            if signed.len() > MAX_PAYLOAD {
                return Err(FrameError::TooLarge);
            }
            Ok(signed)
        }

        /// The order in `signed`, when the Hub's `key` signed it for `node` and it has not expired at Unix time `now`.
        ///
        /// # Errors
        /// [`code::ORDER_INVALID`], [`code::ORDER_WRONG_NODE`] or [`code::ORDER_EXPIRED`].
        pub fn verify(
            signed: &[u8],
            key: &PublicKey,
            node: &str,
            now: i64,
        ) -> Result<Self, Refusal> {
            let invalid = |why: &str| Refusal::new(code::ORDER_INVALID, why);
            let (signature, body) = signed
                .split_first_chunk::<64>()
                .filter(|_| signed.len() <= MAX_PAYLOAD)
                .ok_or_else(|| invalid("the order is malformed"))?;
            VerifyingKey::from_bytes(key)
                .and_then(|key| {
                    key.verify_strict(&[CONTEXT, body].concat(), &Signature::from_bytes(signature))
                })
                .map_err(|_| invalid("the signature is not the Hub's"))?;
            let order: Self = from_bytes(body).map_err(|_| invalid("the order is malformed"))?;
            if order.node != node {
                let other = "the order is for another node";
                return Err(Refusal::new(code::ORDER_WRONG_NODE, other));
            }
            if now >= order.expires_at {
                return Err(Refusal::new(code::ORDER_EXPIRED, "the order has expired"));
            }
            if order.expires_at.saturating_sub(now) > LONGEST + CLOCK_SKEW {
                return Err(invalid("the order expires too late"));
            }
            Ok(order)
        }
    }
}

#[cfg(all(test, feature = "authority"))]
mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;
    use crate::{code, ticket};

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    fn order() -> Order {
        Order {
            order_id: "op.process-create.0".into(),
            kind: "process.create".into(),
            node: "studio".into(),
            expires_at: 1600,
            params: br#"{"password":"hunter2"}"#.to_vec(),
        }
    }

    fn refused(signed: &[u8], node: &str, now: i64) -> String {
        let public = key().verifying_key().to_bytes();
        let refusal = Order::verify(signed, &public, node, now).map(drop);
        let refusal = refusal.err().map(|refusal| refusal.code);
        refusal.unwrap_or_default()
    }

    #[test]
    fn a_signed_order_counts_for_its_node_until_it_expires() {
        let signed = order().sign(&key()).unwrap();
        let public = key().verifying_key().to_bytes();
        assert_eq!(Order::verify(&signed, &public, "studio", 1599), Ok(order()));
        assert_eq!(refused(&signed, "beast", 1000), code::ORDER_WRONG_NODE);
        assert_eq!(refused(&signed, "studio", 1600), code::ORDER_EXPIRED);
        let early = 1600 - LONGEST - ticket::CLOCK_SKEW - 1;
        assert_eq!(refused(&signed, "studio", early), code::ORDER_INVALID);
        // Whichever byte changes: the id, the kind, the node, the expiry or the parameters.
        for at in 0..signed.len() {
            let mut changed = signed.clone();
            changed[at] ^= 1;
            assert_eq!(refused(&changed, "studio", 1000), code::ORDER_INVALID);
        }
        for cut in [&signed[64..], b""] {
            assert_eq!(refused(cut, "studio", 1000), code::ORDER_INVALID);
        }
        let stranger = order().sign(&SigningKey::from_bytes(&[8; 32])).unwrap();
        assert_eq!(refused(&stranger, "studio", 1000), code::ORDER_INVALID);
    }

    #[test]
    fn nothing_else_the_hub_signs_passes_for_an_order() {
        let signed = order().sign(&key()).unwrap();
        let body = &signed[64..];
        for context in [ticket::CONTEXT, b"orbit-transfer-ticket:v1\0", b""] {
            let signature = key().sign(&[context, body].concat()).to_bytes();
            let other = [&signature[..], body].concat();
            assert_eq!(refused(&other, "studio", 1000), code::ORDER_INVALID);
        }
        let ticket = ticket::Claims {
            id: crate::Id([1; 16]),
            user: "42".into(),
            generation: [0; 16],
            issued_at: 1000,
            expires_at: 1600,
        }
        .sign(&key());
        assert_eq!(refused(&ticket, "studio", 1000), code::ORDER_INVALID);
        // And an order is no ticket.
        let public = [key().verifying_key().to_bytes()];
        let ticket = ticket::Claims::verify(&signed, &public, 1000);
        assert_eq!(ticket.unwrap_err().code, code::TICKET_INVALID);
    }

    #[test]
    fn an_order_never_shows_its_parameters() {
        let shown = format!("{:?}", order());
        assert!(shown.contains("process.create") && !shown.contains("hunter2"));
        // Nor does a refusal.
        let public = key().verifying_key().to_bytes();
        let signed = order().sign(&key()).unwrap();
        let refusal = Order::verify(&signed, &public, "beast", 1000).unwrap_err();
        assert!(!refusal.to_string().contains("hunter2"));
    }
}
