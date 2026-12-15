//! Sealed orders: an order's params travel as a libsodium sealed box to the node's X25519 key, so
//! no secret (a database password, a user password, `REVERB_APP_SECRET`, an Instance `.env` value)
//! is ever plain text on the orders stream. Ported from Orbit's `orbit-nats` `seal.rs` and the
//! agent's bound database credential (`database_run.rs`): the box holds the params with a binding
//! to the order's clear fields, so a box lifted into another order, kind or node does not open.
//!
//! The node makes its key pair the first time its agent starts (at node add) and keeps the secret
//! half; its heartbeat carries the public half, which the Gateway records once.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use crypto_box::aead::OsRng;
use crypto_box::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::{Zeroize as _, Zeroizing};

use crate::Order;

/// A key or a box that does not work. It never says more, so no error carries secret material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealError {
    /// The recipient is not a base64 X25519 key that contributes to a key agreement.
    RecipientInvalid,
    /// The box does not open with this key, or opens to something other than this order's params.
    Refused,
}

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::RecipientInvalid => "seal.recipient_invalid",
            Self::Refused => "seal.refused",
        })
    }
}

impl std::error::Error for SealError {}

/// A node's secret seal key.
pub struct SealKey(SecretKey);

impl std::fmt::Debug for SealKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SealKey(..)")
    }
}

impl SealKey {
    /// A new random key.
    pub fn generate() -> Self {
        Self(SecretKey::generate(&mut OsRng))
    }

    /// The key from its 32 secret bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(SecretKey::from_bytes(bytes))
    }

    /// The 32 secret bytes, to store on the node.
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    /// The public half in base64, as the heartbeat carries it.
    pub fn public(&self) -> String {
        STANDARD.encode(self.0.public_key().as_bytes())
    }

    /// Opens a box [`seal`] made for this key's public half, such as a token an agent sealed to a key the Gateway named in
    /// an order.
    pub fn open_sealed(&self, sealed: &str) -> Result<Vec<u8>, SealError> {
        let mut plaintext = self.unseal(sealed)?;
        Ok(std::mem::take(&mut *plaintext))
    }

    fn unseal(&self, sealed: &str) -> Result<Zeroizing<Vec<u8>>, SealError> {
        let bytes = STANDARD.decode(sealed).map_err(|_| SealError::Refused)?;
        let ephemeral: [u8; 32] = bytes
            .get(..32)
            .ok_or(SealError::Refused)?
            .try_into()
            .map_err(|_| SealError::Refused)?;
        if curve25519_dalek::MontgomeryPoint(ephemeral)
            .mul_clamped(self.0.to_bytes())
            .to_bytes()
            == [0; 32]
        {
            return Err(SealError::Refused);
        }
        self.0
            .unseal(&bytes)
            .map(Zeroizing::new)
            .map_err(|_| SealError::Refused)
    }
}

/// Whether `recipient` is a base64 X25519 key that contributes to a key agreement: a fresh
/// secret's shared secret with it is not all zeros. A low-order point, such as all zeros, gives
/// every secret the same all-zero shared secret, so a box sealed to it would open with a key anyone
/// knows.
pub fn contributory(recipient: &str) -> bool {
    let Ok(Ok(bytes)) = STANDARD.decode(recipient).map(<[u8; 32]>::try_from) else {
        return false;
    };
    let secret = SecretKey::generate(&mut OsRng);
    let shared = curve25519_dalek::MontgomeryPoint(bytes).mul_clamped(secret.to_bytes());
    shared.to_bytes() != [0; 32]
}

/// Seals `plaintext` to `recipient`, a base64 X25519 public key; answers the box in base64.
pub fn seal(recipient: &str, plaintext: &[u8]) -> Result<String, SealError> {
    if !contributory(recipient) {
        return Err(SealError::RecipientInvalid);
    }
    let bytes: [u8; 32] = STANDARD
        .decode(recipient)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(SealError::RecipientInvalid)?;
    let sealed = PublicKey::from(bytes)
        .seal(&mut OsRng, plaintext)
        .map_err(|_| SealError::RecipientInvalid)?;
    Ok(STANDARD.encode(sealed))
}

/// What a box binds the params to: every clear field of the order and the node it is for.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Binding {
    id: String,
    kind: String,
    node: String,
    expires_at: DateTime<Utc>,
}

/// Overwrites every string inside `value` in place so transient JSON trees carrying secrets
/// (such as one-use JIT configs or tokens) do not linger in heap memory after sealing or decoding.
pub fn zeroize_value(value: &mut Value) {
    match value {
        Value::String(s) => s.zeroize(),
        Value::Array(items) => {
            for item in items {
                zeroize_value(item);
            }
        }
        Value::Object(map) => {
            for child in map.values_mut() {
                zeroize_value(child);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[derive(Serialize)]
struct EnvelopeRef<'a> {
    binding: Binding,
    params: &'a Value,
}

#[derive(Deserialize)]
struct Envelope {
    binding: Binding,
    params: Value,
}

impl Order {
    /// The order with `params` sealed to `recipient`, the node's public seal key.
    pub fn sealed(
        id: String,
        kind: String,
        node: &str,
        params: &Value,
        expires_at: DateTime<Utc>,
        recipient: &str,
    ) -> Result<Self, SealError> {
        let envelope = EnvelopeRef {
            binding: Binding {
                id: id.clone(),
                kind: kind.clone(),
                node: node.to_owned(),
                expires_at,
            },
            params,
        };
        let plaintext =
            Zeroizing::new(serde_json::to_vec(&envelope).map_err(|_| SealError::Refused)?);
        Ok(Self {
            id,
            kind,
            sealed: seal(recipient, &plaintext)?,
            expires_at,
        })
    }

    /// The order's params, opened with `node`'s key. Refused when the box does not open with the
    /// key or was sealed for another order, kind, node or expiry.
    pub fn open(&self, node: &str, key: &SealKey) -> Result<Value, SealError> {
        let plaintext = key.unseal(&self.sealed)?;
        let envelope: Envelope =
            serde_json::from_slice(&plaintext).map_err(|_| SealError::Refused)?;
        let expected = Binding {
            id: self.id.clone(),
            kind: self.kind.clone(),
            node: node.to_owned(),
            expires_at: self.expires_at,
        };
        if envelope.binding != expected {
            return Err(SealError::Refused);
        }
        Ok(envelope.params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_box_sealed_to_a_key_opens_only_with_it() {
        let key = SealKey::generate();
        let sealed = seal(&key.public(), b"{\"token\":\"t\"}").unwrap();
        assert_eq!(key.open_sealed(&sealed).unwrap(), b"{\"token\":\"t\"}");
        assert_eq!(
            SealKey::generate().open_sealed(&sealed),
            Err(SealError::Refused)
        );
    }

    fn order(key: &SealKey, params: &Value) -> Order {
        Order::sealed(
            "op.0".into(),
            "database_user.create".into(),
            "a",
            params,
            "2026-12-07T12:00:00Z".parse().unwrap(),
            &key.public(),
        )
        .unwrap()
    }

    /// A newer Gateway may put more in the box than this agent knows. The agent ignores that and
    /// still checks every field it knows, so an agent one version behind opens its orders.
    #[test]
    fn a_box_with_members_added_later_still_opens_only_for_its_order() {
        let key = SealKey::generate();
        let order = order(&key, &json!({}));
        let envelope = json!({
            "binding": {
                "id": order.id, "kind": order.kind, "node": "a", "expires_at": order.expires_at,
                "added_later": 1
            },
            "params": {"n": 1},
            "added_later": true
        });
        let newer = Order {
            sealed: seal(&key.public(), &serde_json::to_vec(&envelope).unwrap()).unwrap(),
            ..order
        };
        assert_eq!(newer.open("a", &key).unwrap(), json!({"n": 1}));
        assert_eq!(newer.open("b", &key), Err(SealError::Refused));
    }

    #[test]
    fn a_sealed_order_holds_no_param_in_the_clear_and_opens_for_its_node() {
        let key = SealKey::generate();
        let params = json!({"username": "app", "password": "hunter2-secret"});
        let order = order(&key, &params);
        let wire = serde_json::to_string(&order).unwrap();
        assert!(!wire.contains("hunter2-secret"), "{wire}");
        assert!(!wire.contains("username"), "{wire}");
        assert_eq!(order.open("a", &key).unwrap(), params);
    }

    #[test]
    fn another_key_or_node_cannot_open_it() {
        let key = SealKey::generate();
        let order = order(&key, &json!({"password": "x"}));
        assert_eq!(
            order.open("a", &SealKey::generate()),
            Err(SealError::Refused)
        );
        assert_eq!(order.open("b", &key), Err(SealError::Refused));
    }

    #[test]
    fn a_box_moved_to_another_order_does_not_open() {
        let key = SealKey::generate();
        let sealed = order(&key, &json!({"password": "x"}));
        for moved in [
            Order {
                id: "op.1".into(),
                ..sealed.clone()
            },
            Order {
                kind: "database.destroy".into(),
                ..sealed.clone()
            },
            Order {
                expires_at: sealed.expires_at + chrono::TimeDelta::hours(1),
                ..sealed.clone()
            },
        ] {
            assert_eq!(moved.open("a", &key), Err(SealError::Refused));
        }
    }

    #[test]
    fn a_key_survives_its_bytes() {
        let key = SealKey::generate();
        let again = SealKey::from_bytes(key.to_bytes());
        assert_eq!(key.public(), again.public());
        assert_eq!(order(&key, &json!(1)).open("a", &again).unwrap(), json!(1));
    }

    #[test]
    fn only_a_contributory_recipient_is_accepted() {
        assert!(contributory(&SealKey::generate().public()));
        let hex = |text: &str| -> [u8; 32] {
            (0..32)
                .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap()
        };
        let mut one = [0; 32];
        one[0] = 1;
        // All zeros, one, and the two points of order 8 (RFC 7748's small-subgroup inputs).
        for point in [
            [0; 32],
            one,
            hex("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800"),
            hex("5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157"),
        ] {
            assert!(!contributory(&STANDARD.encode(point)), "{point:?}");
            assert_eq!(
                seal(&STANDARD.encode(point), b"x"),
                Err(SealError::RecipientInvalid)
            );
        }
        assert!(!contributory("short"));
        assert!(!contributory(&STANDARD.encode([1_u8; 31])));
    }

    #[test]
    fn opening_rejects_noncontributory_ephemeral_points() {
        let key = SealKey::generate();
        let hex = |text: &str| -> [u8; 32] {
            (0..32)
                .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap()
        };
        let mut one = [0; 32];
        one[0] = 1;
        for point in [
            [0; 32],
            one,
            hex("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800"),
            hex("5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157"),
        ] {
            let mut forged = point.to_vec();
            forged.extend_from_slice(&[0; 48]);
            let order = Order {
                id: "op.0".into(),
                kind: crate::action::DATABASE_CREATE.into(),
                sealed: STANDARD.encode(forged),
                expires_at: "2026-12-07T12:00:00Z".parse().unwrap(),
            };
            assert_eq!(order.open("a", &key), Err(SealError::Refused), "{point:?}");
        }
    }

    #[test]
    fn every_order_kind_seals_every_known_secret_field_on_the_wire() {
        let key = SealKey::generate();
        let other_key = SealKey::generate();
        let expires_at = "2026-12-07T12:00:00Z".parse().unwrap();
        let secret_fields = [
            ("password", "owner-pw-canary-9f8e7d"),
            ("owner_password", "owner-alt-canary-8e7d6c"),
            ("root_password", "admin-pw-canary-7d6c5b"),
            ("secret", "ws-secret-canary-6c5b4a"),
            ("previous_secret", "ws-prev-canary-5b4a39"),
            ("token", "gh-token-canary-4a3928"),
            ("source_token", "gh-src-canary-4a392a"),
            ("private_key", "priv-key-canary-392817"),
            ("auth", "apt-auth-canary-281706"),
            ("environment", "env-val-canary-1706f5"),
            ("command", "cmd-secret-canary-06f5e4"),
            ("sql", "sql-secret-canary-f5e4d3"),
            ("jit_config", "jit-config-canary-e4d3c2"),
        ];
        let mut params = serde_json::Map::new();
        for (field, value) in secret_fields {
            params.insert(field.into(), json!(value));
        }
        let params = Value::Object(params);

        for kind in crate::action::ALL {
            let order = Order::sealed(
                format!("op-{kind}.0"),
                (*kind).into(),
                "node-a",
                &params,
                expires_at,
                &key.public(),
            )
            .unwrap();
            let wire_value = serde_json::to_value(&order).unwrap();
            let mut keys: Vec<&str> = wire_value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["expires_at", "id", "kind", "sealed"],
                "order {kind} must carry only clear header fields and sealed box"
            );
            let wire = serde_json::to_string(&order).unwrap();
            for (field, value) in secret_fields {
                assert!(
                    !wire.contains(value),
                    "order {kind} leaked plaintext {field} on the wire"
                );
                assert!(
                    !wire.contains(&format!("\"{field}\"")),
                    "order {kind} exposed unsealed field {field} on the wire"
                );
            }
            assert_eq!(order.open("node-a", &key).unwrap(), params);
            assert_eq!(order.open("node-a", &other_key), Err(SealError::Refused));
            assert_eq!(order.open("node-b", &key), Err(SealError::Refused));
        }
    }
}
