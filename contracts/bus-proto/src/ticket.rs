//! Tickets for people's apps. The Hub signs one with its Ed25519 key, and the bus checks it with the Hub's public keys
//! from its directory, so nobody asks the Hub. A ticket is opaque to the app that carries it.
//!
//! The signature covers [`CONTEXT`] too. The same key signs transfer tickets and orders, and none of them can pass for a
//! ticket of the bus.

use serde::{Deserialize, Serialize};

/// What the signature covers before the claims.
pub const CONTEXT: &[u8] = b"orbit-bus-conn-ticket:v1\0";
/// The longest ticket.
pub const MAX_LEN: usize = 1024;
/// How far the bus's clock may run behind the Hub's, in seconds.
pub const CLOCK_SKEW: i64 = 60;

/// What a ticket says. Times are Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// The ticket's own id, for logs.
    pub id: crate::Id,
    /// The user it is for ([`Principal::ConnUser`](crate::Principal::ConnUser)).
    pub user: String,
    /// The directory's epoch it was signed in. It counts in no other: a Hub that was restored from a backup may not know
    /// whom it revoked before.
    pub fleet_epoch: u64,
    /// When the Hub signed it.
    pub issued_at: i64,
    /// When it stops counting. A connection ends then, unless a newer ticket came.
    pub expires_at: i64,
}

#[cfg(feature = "authority")]
mod authority {
    use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};

    use super::{CLOCK_SKEW, CONTEXT, Claims, MAX_LEN};
    use crate::directory::{PublicKey, from_bytes};
    use crate::{Refusal, code};

    fn signed(claims: &[u8]) -> Vec<u8> {
        [CONTEXT, claims].concat()
    }

    impl Claims {
        /// The ticket. Only the Hub holds `key`.
        #[must_use]
        pub fn sign(&self, key: &SigningKey) -> Vec<u8> {
            // Encoding into memory cannot fail.
            let claims = postcard::to_allocvec(self).unwrap_or_default();
            [&key.sign(&signed(&claims)).to_bytes(), &claims[..]].concat()
        }

        /// The claims of `ticket`, and which of the Hub's `keys` signed it, at Unix time `now`.
        ///
        /// # Errors
        /// [`code::TICKET_INVALID`] or [`code::TICKET_EXPIRED`].
        pub fn verify<'k>(
            ticket: &[u8],
            keys: impl IntoIterator<Item = &'k PublicKey>,
            now: i64,
        ) -> Result<(Self, PublicKey), Refusal> {
            let invalid = |why: &str| Refusal::new(code::TICKET_INVALID, why);
            let (signature, claims) = ticket
                .split_first_chunk::<64>()
                .filter(|_| ticket.len() <= MAX_LEN)
                .ok_or_else(|| invalid("the ticket is malformed"))?;
            let (message, signature) = (signed(claims), Signature::from_bytes(signature));
            let key = keys
                .into_iter()
                .find(|key| {
                    VerifyingKey::from_bytes(key)
                        .is_ok_and(|key| key.verify_strict(&message, &signature).is_ok())
                })
                .ok_or_else(|| invalid("the signature is not the Hub's"))?;
            let claims: Self =
                from_bytes(claims).map_err(|_| invalid("the ticket is malformed"))?;
            if now >= claims.expires_at || now < claims.issued_at - CLOCK_SKEW {
                return Err(Refusal::new(
                    code::TICKET_EXPIRED,
                    "the ticket is not valid now",
                ));
            }
            Ok((claims, *key))
        }
    }
}

#[cfg(all(test, feature = "authority"))]
mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;
    use crate::code;

    #[test]
    fn only_the_hubs_signature_over_the_bus_context_counts() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = [[1; 32], key.verifying_key().to_bytes()];
        let claims = Claims {
            id: crate::Id([1; 16]),
            user: "42".into(),
            fleet_epoch: 1,
            issued_at: 1000,
            expires_at: 1060,
        };
        let ticket = claims.sign(&key);
        let (read, signer) = Claims::verify(&ticket, &public, 1059).unwrap();
        assert_eq!((read, signer), (claims.clone(), public[1]));

        let refused = |ticket: &[u8], now| Claims::verify(ticket, &public, now).unwrap_err().code;
        assert_eq!(refused(&ticket, 1060), code::TICKET_EXPIRED);
        assert_eq!(refused(&ticket, 900), code::TICKET_EXPIRED);
        let mut changed = ticket.clone();
        changed[70] ^= 1;
        assert_eq!(refused(&changed, 1000), code::TICKET_INVALID);
        assert_eq!(refused(b"short", 1000), code::TICKET_INVALID);
        for context in [&b"orbit-transfer-ticket:v1\0"[..], b""] {
            let body = &ticket[64..];
            let signature = key.sign(&[context, body].concat()).to_bytes();
            let other = [&signature[..], body].concat();
            assert_eq!(refused(&other, 1000), code::TICKET_INVALID);
        }
        let none = Claims::verify(&ticket, &public[..1], 1000);
        assert_eq!(none.unwrap_err().code, code::TICKET_INVALID);
    }
}
