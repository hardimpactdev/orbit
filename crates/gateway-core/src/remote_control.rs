//! Remote Control connect tokens, the Hub's side: the ed25519 signing key derived from `ORBIT_NATS_SEED`, its public
//! key, and minting. The format and the offline verifier are [`orbit_proto::remote_control`].
//!
//! The key is its own derivation (label [`KEY_LABEL`]): never the HMAC realtime grant key and never Conn's
//! `wsTicket`. Only the public half leaves the Hub.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::Signer as _;
use orbit_proto::host_link::{DevicesOrder, Identity};
use orbit_proto::remote_control::{
    Claims, CreateParam, DeviceScope, LIFETIME_SECS, NODE_VERSION, NodeClaims, Scope, VERSION,
    encode, encode_node,
};

use crate::db::conn::Environment;
use crate::nats_auth::Keys;

/// The HMAC label `Keys::from_seed` derives the signing key's 32-byte seed with.
pub const KEY_LABEL: &str = "orbit-remote-control:grant:v1";

/// A minted token and its expiry, Unix seconds.
#[derive(Clone, PartialEq, Eq)]
pub struct Token {
    pub token: String,
    pub expires_at: i64,
}

/// A fresh random 128-bit nonce, unpadded base64url.
fn jti() -> std::io::Result<String> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    Ok(URL_SAFE_NO_PAD.encode(nonce))
}

impl Keys {
    /// The 32-byte ed25519 public key a guest verifies connect tokens with. A new clone receives it in its
    /// `instance.create` ([`Keys::remote_control_create_param`]).
    pub fn remote_control_public_key(&self) -> [u8; 32] {
        self.remote_control.verifying_key().to_bytes()
    }

    /// The `remote_control` param of a macOS `instance.create`: the Remote Control port reserved in `conn` and the
    /// public key. None for a record without that port, such as a VM created before Remote Control had its own.
    pub fn remote_control_create_param(&self, conn: &Environment) -> Option<CreateParam> {
        conn.remote_control_port
            .map(|port| CreateParam::new(port, &self.remote_control_public_key()))
    }

    /// The identity the Mac `node` serves viewers under: its WireGuard address, and the key that verifies their tokens.
    /// None without a registered IPv4 address.
    pub fn mac_identity(&self, node: &crate::db::Node) -> Option<Identity> {
        let network = crate::access::WireGuardNetwork::configured();
        let address = network.address(node.wireguard_ip.as_deref()?)?;
        let std::net::IpAddr::V4(wireguard_ip) = address else {
            return None;
        };
        Some(Identity {
            target: orbit_proto::host_link::Node {
                node: node.name.clone(),
                wireguard_ip,
                wireguard_network: network.cidr(),
            },
            hub_key: self.remote_control_public_key(),
        })
    }

    /// The device order the Mac `node` should have applied. None before either device switch was ever set, and while
    /// Simulators are on without an address to serve them at.
    pub fn devices_order(&self, node: &crate::db::Node) -> Option<DevicesOrder> {
        let settings = node.settings.device_settings()?;
        let identity = if settings.enabled {
            Some(self.mac_identity(node)?)
        } else {
            None
        };
        Some(DevicesOrder { settings, identity })
    }

    /// Mints a `control` token for `node` at `wireguard_ip` to connect to Instance `instance_id`, valid for
    /// [`LIFETIME_SECS`] from `now` (Unix seconds), with a fresh random `jti`. Fails only when the OS has no randomness.
    pub fn mint_remote_control_token(
        &self,
        instance_id: i64,
        node: &str,
        wireguard_ip: &str,
        now: i64,
    ) -> std::io::Result<Token> {
        let claims = Claims {
            v: VERSION,
            instance_id,
            node: node.to_owned(),
            wireguard_ip: wireguard_ip.to_owned(),
            scope: Scope::Control,
            iat: now,
            exp: now + LIFETIME_SECS,
            jti: jti()?,
        };
        let token = encode(&claims, |body| self.remote_control.sign(body).to_bytes());
        Ok(Token {
            token,
            expires_at: claims.exp,
        })
    }

    /// Mints a single-use control token for a macOS host with the guest token's lifetime and signing key.
    pub fn mint_node_remote_control_token(
        &self,
        target_node: &str,
        node: &str,
        wireguard_ip: &str,
        now: i64,
    ) -> std::io::Result<Token> {
        self.mint_host_token(target_node, node, wireguard_ip, Scope::Control, now)
    }

    /// Mints a single-use token for a macOS host's device relay, with the Screen token's claims, lifetime and key. Its
    /// scope is no Screen scope, so neither service accepts the other's token.
    pub fn mint_device_token(
        &self,
        target_node: &str,
        node: &str,
        wireguard_ip: &str,
        scope: DeviceScope,
        now: i64,
    ) -> std::io::Result<Token> {
        self.mint_host_token(target_node, node, wireguard_ip, scope, now)
    }

    fn mint_host_token<S: serde::Serialize>(
        &self,
        target_node: &str,
        node: &str,
        wireguard_ip: &str,
        scope: S,
        now: i64,
    ) -> std::io::Result<Token> {
        let claims = NodeClaims {
            v: NODE_VERSION,
            target_node: target_node.to_owned(),
            node: node.to_owned(),
            wireguard_ip: wireguard_ip.to_owned(),
            scope,
            iat: now,
            exp: now + LIFETIME_SECS,
            jti: jti()?,
        };
        let token = encode_node(&claims, |body| self.remote_control.sign(body).to_bytes());
        Ok(Token {
            token,
            expires_at: claims.exp,
        })
    }
}

#[cfg(test)]
mod tests {
    use orbit_proto::remote_control::{CLOCK_SKEW_SECS, Rejection, verify};

    use super::*;
    use crate::nats_auth::tests::{SEED, keys};

    const NOW: i64 = 1_766_000_000;

    fn mint(keys: &Keys) -> Token {
        keys.mint_remote_control_token(263, "laptop", "10.44.0.13", NOW)
            .unwrap()
    }

    fn environment(remote_control_port: Option<u16>) -> Environment {
        Environment {
            instance_id: 263,
            node: "nick".into(),
            port: 3800,
            url: "http://10.44.0.20:3800".into(),
            environment_id: Some("env-mac".into()),
            remote_control_port,
        }
    }

    #[test]
    fn remote_control_create_param_carries_the_reserved_port_and_the_public_key() {
        let keys = keys();
        let param = keys
            .remote_control_create_param(&environment(Some(3801)))
            .unwrap();
        assert_eq!(param.port, 3801);
        assert_eq!(param.public_key(), Some(keys.remote_control_public_key()));
        // A VM created before Remote Control had its own port gets none.
        assert_eq!(keys.remote_control_create_param(&environment(None)), None);
    }

    #[test]
    fn remote_control_key_is_derived_from_the_seed_with_its_own_label() {
        let keys = keys();
        assert_eq!(
            keys.remote_control_public_key(),
            Keys::from_seed(SEED).unwrap().remote_control_public_key(),
            "the same seed derives the same key"
        );
        let other = Keys::from_seed("base64:AQECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=").unwrap();
        assert_ne!(
            keys.remote_control_public_key(),
            other.remote_control_public_key()
        );
        // Not the realtime grant key's bytes, nor any NATS key's seed.
        let raw = base64::engine::general_purpose::STANDARD
            .decode(SEED.strip_prefix("base64:").unwrap())
            .unwrap();
        let derive = |label: &str| {
            use hmac::Mac as _;
            let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&raw).unwrap();
            mac.update(label.as_bytes());
            <[u8; 32]>::from(mac.finalize().into_bytes())
        };
        assert_eq!(
            ed25519_dalek::SigningKey::from_bytes(&derive(KEY_LABEL))
                .verifying_key()
                .to_bytes(),
            keys.remote_control_public_key()
        );
        assert_ne!(derive(KEY_LABEL), derive("orbit-nats-realtime:grant:v1"));
        assert!(!format!("{keys:?}").contains("remote_control"));
    }

    #[test]
    fn remote_control_minted_token_verifies_offline_with_the_public_key() {
        let keys = keys();
        let minted = mint(&keys);
        assert_eq!(minted.expires_at, NOW + 60);
        let claims = verify(&minted.token, &keys.remote_control_public_key(), 263, NOW).unwrap();
        assert_eq!(claims.v, 1);
        assert_eq!(claims.instance_id, 263);
        assert_eq!(claims.node, "laptop");
        assert_eq!(claims.wireguard_ip, "10.44.0.13");
        assert_eq!(claims.scope, Scope::Control);
        assert_eq!((claims.iat, claims.exp), (NOW, NOW + 60));
        assert_eq!(URL_SAFE_NO_PAD.decode(&claims.jti).unwrap().len(), 16);
    }

    #[test]
    fn node_tokens_have_a_fresh_nonce_and_the_same_lifetime() {
        let keys = keys();
        let issue = || {
            let minted = keys
                .mint_node_remote_control_token("mini", "viewer", "10.44.0.2", NOW)
                .unwrap();
            let claims = orbit_proto::remote_control::verify_node(
                &minted.token,
                &keys.remote_control_public_key(),
                "mini",
                NOW,
            )
            .unwrap();
            assert_eq!(claims.exp, minted.expires_at);
            assert_eq!(claims.exp - claims.iat, 60);
            assert_eq!(URL_SAFE_NO_PAD.decode(&claims.jti).unwrap().len(), 16);
            claims.jti
        };
        assert_ne!(issue(), issue());
    }

    #[test]
    fn devices_tokens_carry_the_requested_scope_and_a_fresh_nonce() {
        use orbit_proto::remote_control::{verify_device, verify_node};
        let keys = keys();
        let public = keys.remote_control_public_key();
        let mut nonces = std::collections::HashSet::new();
        for scope in [DeviceScope::Read, DeviceScope::Operate] {
            let minted = keys
                .mint_device_token("mini", "viewer", "10.44.0.2", scope, NOW)
                .unwrap();
            let claims = verify_device(&minted.token, &public, "mini", NOW).unwrap();
            assert_eq!(claims.scope, scope);
            assert_eq!(claims.node, "viewer");
            assert_eq!(claims.wireguard_ip, "10.44.0.2");
            assert_eq!((claims.iat, claims.exp), (NOW, minted.expires_at));
            assert_eq!(claims.exp - claims.iat, 60);
            nonces.insert(claims.jti);
            assert_eq!(
                verify_node(&minted.token, &public, "mini", NOW),
                Err(Rejection::UnknownScope)
            );
        }
        assert_eq!(nonces.len(), 2);
    }

    #[test]
    fn remote_control_every_token_has_a_fresh_jti() {
        let keys = keys();
        let public = keys.remote_control_public_key();
        let jtis: std::collections::HashSet<String> = (0..32)
            .map(|_| verify(&mint(&keys).token, &public, 263, NOW).unwrap().jti)
            .collect();
        assert_eq!(jtis.len(), 32);
    }

    #[test]
    fn remote_control_expired_token_is_refused() {
        let keys = keys();
        let minted = mint(&keys);
        let public = keys.remote_control_public_key();
        let last = minted.expires_at + CLOCK_SKEW_SECS;
        assert!(verify(&minted.token, &public, 263, last).is_ok());
        assert_eq!(
            verify(&minted.token, &public, 263, last + 1),
            Err(Rejection::Expired)
        );
    }

    #[test]
    fn remote_control_token_for_another_instance_is_refused() {
        let keys = keys();
        assert_eq!(
            verify(
                &mint(&keys).token,
                &keys.remote_control_public_key(),
                264,
                NOW
            ),
            Err(Rejection::WrongInstance)
        );
    }

    #[test]
    fn remote_control_tampered_payload_is_refused() {
        let keys = keys();
        let minted = mint(&keys);
        let (body, signature) = minted.token.split_once('.').unwrap();
        let mut claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
        claims["exp"] = serde_json::json!(NOW + 3600);
        let forged = format!("{}.{signature}", URL_SAFE_NO_PAD.encode(claims.to_string()));
        assert_eq!(
            verify(&forged, &keys.remote_control_public_key(), 263, NOW),
            Err(Rejection::BadSignature)
        );
    }

    #[test]
    fn remote_control_token_from_another_key_is_refused() {
        let other = Keys::from_seed("base64:AQECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=").unwrap();
        assert_eq!(
            verify(
                &mint(&other).token,
                &keys().remote_control_public_key(),
                263,
                NOW
            ),
            Err(Rejection::BadSignature)
        );
    }
}
