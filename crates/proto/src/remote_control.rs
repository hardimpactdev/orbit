//! Remote Control connect tokens: the short-lived, single-use proof that the Hub approved one viewer connection to a
//! macOS Instance's or host's screen and input. Hosts use [`verify_node`] for v2, and [`verify_device`] for the v2
//! tokens of the device relay ([`crate::device_relay`]): the same claims with a [`DeviceScope`].
//!
//! The Hub issues a token from `POST /api/v1/instances/{instance}/remote-control/token` (`remote-control:token`) and
//! signs it with an ed25519 key derived from its NATS seed. The guest never calls the Hub: it holds only the matching
//! public key and checks every token offline with [`verify`]. See `docs/concepts/remote-control-tokens.mdx`.
//!
//! The format is compact and not a JWT:
//!
//! ```text
//! base64url(claims JSON) "." base64url(ed25519 signature over the first part's ASCII bytes)
//! ```
//!
//! base64url is unpadded (RFC 4648 §5). [`verify`] checks the signature, the version, the scope, the Instance and the
//! expiry. It does not remember tokens: the consumer enforces single use by keeping each accepted [`Claims::jti`] until
//! its [`Claims::exp`] has passed.

use std::{collections::BTreeSet, net::Ipv4Addr};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use orbit_hub_operations::device_relay::DeviceScope;

/// The claims version for a VM guest.
pub const VERSION: u8 = 1;
/// The claims version for a macOS host.
pub const NODE_VERSION: u8 = 2;
/// Remote Control listens on this port on the host's WireGuard address.
pub const HOST_PORT: u16 = 3780;

/// How long a token lasts after the Hub issues it, in seconds.
pub const LIFETIME_SECS: i64 = 60;

/// How far past `exp` a token is still accepted, in seconds, to absorb clock skew between the Hub and the guest.
pub const CLOCK_SKEW_SECS: i64 = 5;

/// How long a Mac host refuses a peer's new Remote Control connections to an Instance after
/// `remote_control.drop_peer`, in seconds: a token minted just before the revoke lives [`LIFETIME_SECS`], the verifier
/// accepts it [`CLOCK_SKEW_SECS`] longer, and 5 s of margin covers the Hub's and the host's clocks.
pub const DROP_REFUSAL_SECS: i64 = LIFETIME_SECS + CLOCK_SKEW_SECS + 5;
const _: () = assert!(DROP_REFUSAL_SECS == 70);

/// What a token lets its viewer do. A grant to the Instance's node means full control: watch, input and clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Watch the screen, send input and share the clipboard.
    Control,
}

/// The signed claims of a connect token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
    /// The claims version, [`VERSION`].
    pub v: u8,
    /// The Instance the token connects to.
    pub instance_id: i64,
    /// The name of the node the viewer connects from.
    pub node: String,
    /// That node's WireGuard address, as the Hub registered it.
    pub wireguard_ip: String,
    /// What the viewer may do.
    pub scope: Scope,
    /// When the Hub issued the token, Unix seconds.
    pub iat: i64,
    /// When the token expires, Unix seconds: `iat` + [`LIFETIME_SECS`].
    pub exp: i64,
    /// A random 128-bit nonce, unpadded base64url (22 characters). The consumer accepts each one once.
    pub jti: String,
}

/// A v2 host connection. The viewer is still `node`, as in [`Claims`]. `S` is what the host serves: its screen
/// ([`Scope`]) or its devices ([`DeviceClaims`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeClaims<S = Scope> {
    pub v: u8,
    pub target_node: String,
    pub node: String,
    pub wireguard_ip: String,
    pub scope: S,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
}

/// A v2 connection to a host's device relay.
pub type DeviceClaims = NodeClaims<DeviceScope>;

/// Why [`verify`] refused a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// Not two unpadded base64url parts, or the claims are not the expected JSON object.
    Malformed,
    /// The signature does not verify with the public key: tampered, or signed by another key.
    BadSignature,
    /// The claims carry a version this verifier does not read.
    UnknownVersion,
    /// The claims carry a scope this verifier does not know.
    UnknownScope,
    /// The token names another Instance.
    WrongInstance,
    /// The token names another host.
    WrongNode,
    /// The token is more than [`CLOCK_SKEW_SECS`] past its `exp`.
    Expired,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed remote control token",
            Self::BadSignature => "remote control token signature does not verify",
            Self::UnknownVersion => "unknown remote control token version",
            Self::UnknownScope => "unknown remote control token scope",
            Self::WrongInstance => "remote control token names another instance",
            Self::WrongNode => "remote control token names another node",
            Self::Expired => "remote control token expired",
        })
    }
}

impl std::error::Error for Rejection {}

/// Encodes signed claims as a token: `body.signature`. `sign` signs the body's ASCII bytes and returns the 64-byte
/// ed25519 signature. The Hub signs; this crate holds no private key.
pub fn encode(claims: &Claims, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> String {
    encode_signed(claims, sign)
}

/// Encodes v2 host claims with the same signature and framing as [`encode`].
pub fn encode_node<S: Serialize>(
    claims: &NodeClaims<S>,
    sign: impl FnOnce(&[u8]) -> [u8; 64],
) -> String {
    encode_signed(claims, sign)
}

fn encode_signed(claims: &impl Serialize, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> String {
    let body = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(claims).unwrap_or_else(|_| unreachable!("claims always serialize")),
    );
    let signature = sign(body.as_bytes());
    format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature))
}

/// Checks `token` against the Hub's 32-byte ed25519 `public_key`, the Instance the guest serves, and the current Unix
/// time in seconds. Returns its claims when every check passes. Single use is the caller's: keep each accepted
/// [`Claims::jti`] until its `exp` + [`CLOCK_SKEW_SECS`].
pub fn verify(
    token: &str,
    public_key: &[u8; 32],
    instance_id: i64,
    now: i64,
) -> Result<Claims, Rejection> {
    let claims: Claims = verified_claims::<_, Scope>(token, public_key, VERSION)?;
    if claims.instance_id != instance_id {
        return Err(Rejection::WrongInstance);
    }
    check_expiry(claims.exp, now)?;
    Ok(claims)
}

/// Verifies a host token offline. As with [`verify`], the consumer must remember accepted
/// `jti` values through expiry plus [`CLOCK_SKEW_SECS`] to enforce single use.
pub fn verify_node(
    token: &str,
    public_key: &[u8; 32],
    target_node: &str,
    now: i64,
) -> Result<NodeClaims, Rejection> {
    verify_host(token, public_key, target_node, now)
}

/// [`verify_node`] for the device relay. A Remote Control token is [`Rejection::UnknownScope`] here, and a device token
/// is there. The caller also compares the peer's address with `wireguard_ip` and remembers each `jti`.
pub fn verify_device(
    token: &str,
    public_key: &[u8; 32],
    target_node: &str,
    now: i64,
) -> Result<DeviceClaims, Rejection> {
    verify_host(token, public_key, target_node, now)
}

fn verify_host<S: serde::de::DeserializeOwned>(
    token: &str,
    public_key: &[u8; 32],
    target_node: &str,
    now: i64,
) -> Result<NodeClaims<S>, Rejection> {
    let claims: NodeClaims<S> = verified_claims::<_, S>(token, public_key, NODE_VERSION)?;
    if claims.target_node != target_node {
        return Err(Rejection::WrongNode);
    }
    check_expiry(claims.exp, now)?;
    Ok(claims)
}

fn check_expiry(exp: i64, now: i64) -> Result<(), Rejection> {
    if now > exp.saturating_add(CLOCK_SKEW_SECS) {
        return Err(Rejection::Expired);
    }
    Ok(())
}

fn verified_claims<T: serde::de::DeserializeOwned, S: serde::de::DeserializeOwned>(
    token: &str,
    public_key: &[u8; 32],
    version: u8,
) -> Result<T, Rejection> {
    let (body, signature) = token.split_once('.').ok_or(Rejection::Malformed)?;
    let signature: [u8; 64] = URL_SAFE_NO_PAD
        .decode(signature)
        .ok()
        .and_then(|s| s.try_into().ok())
        .ok_or(Rejection::Malformed)?;
    let key = VerifyingKey::from_bytes(public_key).map_err(|_| Rejection::BadSignature)?;
    key.verify_strict(body.as_bytes(), &Signature::from_bytes(&signature))
        .map_err(|_| Rejection::BadSignature)?;
    let body = URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|_| Rejection::Malformed)?;
    let value: Value = serde_json::from_slice(&body).map_err(|_| Rejection::Malformed)?;
    if value.get("v").and_then(Value::as_u64) != Some(u64::from(version)) {
        return Err(Rejection::UnknownVersion);
    }
    if serde_json::from_value::<S>(value.get("scope").cloned().unwrap_or(Value::Null)).is_err() {
        return Err(Rejection::UnknownScope);
    }
    serde_json::from_value(value).map_err(|_| Rejection::Malformed)
}

/// The guest port Remote Control listens on. Orbit Agent forwards the Instance's reserved Remote Control host port to it
/// and publishes that host port on its private route, as it does Conn Server's.
pub const GUEST_PORT: u16 = 3780;

/// Where a new clone holds the Hub's public key, relative to the guest account's home: the key as unpadded base64url
/// (43 characters) and a newline.
pub const HUB_KEY_PATH: &str = ".orbit/remote-control/hub.pub";

/// Where a new clone holds its own identity, relative to the guest account's home: an [`InstanceFile`] as JSON.
pub const INSTANCE_FILE_PATH: &str = ".orbit/remote-control/instance.json";

/// The `remote_control` param of a macOS `instance.create`: the host port reserved for the guest's Remote Control and
/// the Hub's public key. An Instance created before Remote Control had its own port carries none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateParam {
    /// The host port that forwards to [`GUEST_PORT`] and that the private route publishes.
    pub port: u16,
    /// The Hub's 32-byte ed25519 public key, unpadded base64url.
    pub hub_public_key: String,
}

impl CreateParam {
    /// The param for `port` and the Hub's `public_key`.
    #[must_use]
    pub fn new(port: u16, public_key: &[u8; 32]) -> Self {
        Self {
            port,
            hub_public_key: URL_SAFE_NO_PAD.encode(public_key),
        }
    }

    /// The public key, when [`CreateParam::hub_public_key`] is exactly 32 bytes of unpadded base64url.
    #[must_use]
    pub fn public_key(&self) -> Option<[u8; 32]> {
        URL_SAFE_NO_PAD
            .decode(&self.hub_public_key)
            .ok()?
            .try_into()
            .ok()
    }

    /// The contents of [`HUB_KEY_PATH`].
    #[must_use]
    pub fn hub_key_file(&self) -> String {
        format!("{}\n", self.hub_public_key)
    }
}

/// The contents of [`INSTANCE_FILE_PATH`]: the Instance the guest serves, which every token must name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceFile {
    pub instance_id: i64,
}

/// The TCP port of a node's Remote Control Terminal, on its WireGuard address.
pub const REMOTE_CONTROL_TERMINAL_PORT: u16 = 7297;

/// Which connections of a peer a drop ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropPeerScope {
    /// Every connection of the peer.
    #[default]
    All,
    /// Its connections to the host's screen, devices and VMs, so all but Terminal.
    Host,
    /// Its Terminal connections alone.
    Terminal,
}

/// The params of [`crate::action::REMOTE_CONTROL_TERMINAL_CONVERGE`]: the whole wanted state of a node's Terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteControlTerminalOrder {
    /// Serve the Terminal.
    pub enabled: bool,
    /// The OS account every Terminal runs as: present exactly while enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_user: Option<String>,
    /// The node's WireGuard address, the only one to listen on: present exactly while enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_ip: Option<Ipv4Addr>,
    /// The WireGuard addresses that may connect, ascending and each once. Empty admits nobody.
    #[serde(default)]
    pub allowed_peers: Vec<Ipv4Addr>,
}

impl RemoteControlTerminalOrder {
    /// Serves no Terminal.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            login_user: None,
            listen_ip: None,
            allowed_peers: Vec::new(),
        }
    }

    /// Serves the Terminal as `login_user` on `listen_ip` to `allowed_peers`, given in any order.
    #[must_use]
    pub fn enabled(
        login_user: impl Into<String>,
        listen_ip: Ipv4Addr,
        allowed_peers: impl IntoIterator<Item = Ipv4Addr>,
    ) -> Self {
        let allowed_peers: BTreeSet<Ipv4Addr> = allowed_peers.into_iter().collect();
        Self {
            enabled: true,
            login_user: Some(login_user.into()),
            listen_ip: Some(listen_ip),
            allowed_peers: allowed_peers.into_iter().collect(),
        }
    }

    /// Checks that a node may apply this order.
    ///
    /// # Errors
    ///
    /// Returns why the node refuses the order.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.enabled {
            return if *self == Self::disabled() {
                Ok(())
            } else {
                Err("a disabled Terminal takes no login_user, listen_ip or allowed_peers")
            };
        }
        if !self.login_user.as_deref().is_some_and(crate::is_login_user) {
            return Err("an enabled Terminal needs a login_user other than root");
        }
        // The unspecified address would listen on every interface.
        if self.listen_ip.is_none_or(|ip| ip.is_unspecified()) {
            return Err("an enabled Terminal needs the node's own listen_ip");
        }
        if !self.allowed_peers.is_sorted_by(|a, b| a < b) {
            return Err("allowed_peers must be ascending without duplicates");
        }
        Ok(())
    }

    /// What a node that applied this order reports as [`crate::state::NodeState::remote_control_terminal_digest`]: the
    /// SHA-256 hex of the whole order.
    #[must_use]
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let bytes = serde_json::to_vec(self).expect("a Terminal order serializes");
        format!("{:x}", Sha256::digest(bytes))
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};
    use serde_json::json;

    use super::*;

    const NOW: i64 = 1_766_000_000;

    fn key(byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[byte; 32])
    }

    fn claims() -> Claims {
        Claims {
            v: VERSION,
            instance_id: 263,
            node: "laptop".into(),
            wireguard_ip: "10.44.0.13".into(),
            scope: Scope::Control,
            iat: NOW,
            exp: NOW + LIFETIME_SECS,
            jti: "AAECAwQFBgcICQoLDA0ODw".into(),
        }
    }

    fn sign(key: &SigningKey, claims: &Claims) -> String {
        encode(claims, |body| key.sign(body).to_bytes())
    }

    /// Signs arbitrary claims JSON, to reach the checks after the signature.
    fn sign_json(key: &SigningKey, claims: &Value) -> String {
        let body = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signature = key.sign(body.as_bytes()).to_bytes();
        format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    fn public(key: &SigningKey) -> [u8; 32] {
        key.verifying_key().to_bytes()
    }

    #[test]
    fn v1_signed_bytes_are_stable() {
        use sha2::{Digest, Sha256};
        // Pin every byte without storing or printing a bearer token.
        let digest = Sha256::digest(sign(&key(7), &claims()));
        assert_eq!(
            format!("{digest:x}"),
            "a849dbfbc98890743ed4e03e739343bec67c2a91a0880be736dd5104a2cce9da"
        );
    }

    #[test]
    fn host_and_guest_tokens_are_disjoint() {
        let key = key(7);
        let public = public(&key);
        let v1 = claims();
        let host = NodeClaims {
            v: NODE_VERSION,
            target_node: "mini".into(),
            node: v1.node.clone(),
            wireguard_ip: v1.wireguard_ip.clone(),
            scope: v1.scope,
            iat: NOW,
            exp: v1.exp,
            jti: v1.jti.clone(),
        };
        let token = encode_node(&host, |body| key.sign(body).to_bytes());
        let last = host.exp + CLOCK_SKEW_SECS;
        assert_eq!(verify_node(&token, &public, "mini", last), Ok(host.clone()));
        assert_eq!(
            verify_node(&token, &public, "mini", last + 1),
            Err(Rejection::Expired)
        );
        assert_eq!(
            verify_node(&token, &public, "studio", NOW),
            Err(Rejection::WrongNode)
        );
        assert_eq!(
            verify(&token, &public, 263, NOW),
            Err(Rejection::UnknownVersion)
        );
        assert_eq!(
            verify_node(&sign(&key, &v1), &public, "mini", NOW),
            Err(Rejection::UnknownVersion)
        );
        let mut mixed = json!(host);
        mixed["instance_id"] = json!(263);
        assert_eq!(
            verify_node(&sign_json(&key, &mixed), &public, "mini", NOW),
            Err(Rejection::Malformed)
        );
    }

    #[test]
    fn devices_tokens_bind_the_target_and_never_open_a_screen() {
        let key = key(7);
        let public = public(&key);
        for scope in [DeviceScope::Read, DeviceScope::Operate, DeviceScope::Agent] {
            let device = DeviceClaims {
                v: NODE_VERSION,
                target_node: "mini".into(),
                node: "laptop".into(),
                wireguard_ip: "10.44.0.13".into(),
                scope,
                iat: NOW,
                exp: NOW + LIFETIME_SECS,
                jti: "AAECAwQFBgcICQoLDA0ODw".into(),
            };
            let token = encode_node(&device, |body| key.sign(body).to_bytes());
            let last = device.exp + CLOCK_SKEW_SECS;
            assert_eq!(
                verify_device(&token, &public, "mini", last),
                Ok(device.clone())
            );
            assert_eq!(
                verify_device(&token, &public, "mini", last + 1),
                Err(Rejection::Expired)
            );
            assert_eq!(
                verify_device(&token, &public, "studio", NOW),
                Err(Rejection::WrongNode)
            );
            assert_eq!(
                verify_node(&token, &public, "mini", NOW),
                Err(Rejection::UnknownScope)
            );
            assert_eq!(
                verify(&token, &public, 263, NOW),
                Err(Rejection::UnknownVersion)
            );
        }
        let screen = NodeClaims {
            v: NODE_VERSION,
            target_node: "mini".into(),
            node: "laptop".into(),
            wireguard_ip: "10.44.0.13".into(),
            scope: Scope::Control,
            iat: NOW,
            exp: NOW + LIFETIME_SECS,
            jti: "AAECAwQFBgcICQoLDA0ODw".into(),
        };
        let screen = encode_node(&screen, |body| key.sign(body).to_bytes());
        assert_eq!(
            verify_device(&screen, &public, "mini", NOW),
            Err(Rejection::UnknownScope)
        );
        assert_eq!(
            verify_device(&sign(&key, &claims()), &public, "mini", NOW),
            Err(Rejection::UnknownVersion)
        );
    }

    #[test]
    fn devices_relay_port_is_its_own() {
        use crate::device_relay::PORT;
        assert_ne!(PORT, HOST_PORT);
        assert!(!(3800..=3999).contains(&PORT), "the default Conn range");
    }

    #[test]
    fn remote_control_valid_token_verifies_until_exp_plus_skew() {
        let key = key(7);
        let token = sign(&key, &claims());
        for now in [
            NOW,
            NOW + LIFETIME_SECS,
            NOW + LIFETIME_SECS + CLOCK_SKEW_SECS,
        ] {
            assert_eq!(verify(&token, &public(&key), 263, now), Ok(claims()));
        }
    }

    #[test]
    fn remote_control_expired_token_is_refused_after_five_seconds_of_skew() {
        let key = key(7);
        let token = sign(&key, &claims());
        assert_eq!(
            verify(
                &token,
                &public(&key),
                263,
                NOW + LIFETIME_SECS + CLOCK_SKEW_SECS + 1
            ),
            Err(Rejection::Expired)
        );
    }

    #[test]
    fn remote_control_token_for_another_instance_is_refused() {
        let key = key(7);
        let token = sign(&key, &claims());
        assert_eq!(
            verify(&token, &public(&key), 264, NOW),
            Err(Rejection::WrongInstance)
        );
    }

    #[test]
    fn remote_control_tampered_payload_fails_the_signature() {
        let key = key(7);
        let token = sign(&key, &claims());
        let (_, signature) = token.split_once('.').unwrap();
        let mut forged = claims();
        forged.instance_id = 264;
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        assert_eq!(
            verify(&format!("{body}.{signature}"), &public(&key), 264, NOW),
            Err(Rejection::BadSignature)
        );
        // One flipped character in the body fails too.
        let mut bytes = token.into_bytes();
        bytes[3] = if bytes[3] == b'A' { b'B' } else { b'A' };
        let flipped = String::from_utf8(bytes).unwrap();
        assert_eq!(
            verify(&flipped, &public(&key), 263, NOW),
            Err(Rejection::BadSignature)
        );
    }

    #[test]
    fn remote_control_token_signed_by_another_key_is_refused() {
        let token = sign(&key(8), &claims());
        assert_eq!(
            verify(&token, &public(&key(7)), 263, NOW),
            Err(Rejection::BadSignature)
        );
    }

    #[test]
    fn remote_control_unknown_version_and_scope_are_refused() {
        let key = key(7);
        let mut value = serde_json::to_value(claims()).unwrap();
        value["v"] = json!(2);
        assert_eq!(
            verify(&sign_json(&key, &value), &public(&key), 263, NOW),
            Err(Rejection::UnknownVersion)
        );
        let mut value = serde_json::to_value(claims()).unwrap();
        value["scope"] = json!("watch");
        assert_eq!(
            verify(&sign_json(&key, &value), &public(&key), 263, NOW),
            Err(Rejection::UnknownScope)
        );
        let mut value = serde_json::to_value(claims()).unwrap();
        value["extra"] = json!(true);
        assert_eq!(
            verify(&sign_json(&key, &value), &public(&key), 263, NOW),
            Err(Rejection::Malformed)
        );
    }

    #[test]
    fn remote_control_malformed_tokens_are_refused() {
        let key = key(7);
        let token = sign(&key, &claims());
        let (body, _) = token.split_once('.').unwrap();
        for bad in [
            "",
            "abc",
            &format!("{body}."),
            &format!("{body}.!!"),
            &format!("{token}="),
        ] {
            assert_eq!(
                verify(bad, &public(&key), 263, NOW),
                Err(Rejection::Malformed)
            );
        }
    }

    #[test]
    fn remote_control_claims_serialize_in_the_documented_shape() {
        let value = serde_json::to_value(claims()).unwrap();
        assert_eq!(
            value,
            json!({
                "v": 1, "instance_id": 263, "node": "laptop", "wireguard_ip": "10.44.0.13", "scope": "control",
                "iat": NOW, "exp": NOW + 60, "jti": "AAECAwQFBgcICQoLDA0ODw",
            })
        );
    }

    #[test]
    fn remote_control_create_param_carries_the_public_key_as_base64url() {
        let key = public(&key(7));
        let param = CreateParam::new(3801, &key);
        assert_eq!(param.hub_public_key.len(), 43);
        assert_eq!(param.public_key(), Some(key));
        assert_eq!(param.hub_key_file(), format!("{}\n", param.hub_public_key));
        let value = serde_json::to_value(&param).unwrap();
        assert_eq!(
            value,
            json!({"port": 3801, "hub_public_key": param.hub_public_key})
        );
        assert_eq!(serde_json::from_value::<CreateParam>(value).unwrap(), param);
        for bad in [
            "",
            "AAAA",
            "not base64!",
            &URL_SAFE_NO_PAD.encode([0u8; 31]),
        ] {
            let param = CreateParam {
                port: 3801,
                hub_public_key: bad.into(),
            };
            assert_eq!(param.public_key(), None, "{bad}");
        }
    }

    fn terminal() -> RemoteControlTerminalOrder {
        RemoteControlTerminalOrder::enabled(
            "orbit",
            Ipv4Addr::new(10, 44, 0, 12),
            [10, 2, 10].map(|last| Ipv4Addr::new(10, 44, 0, last)),
        )
    }

    #[test]
    fn terminal_orders_keep_their_json_and_digest() {
        assert_eq!(REMOTE_CONTROL_TERMINAL_PORT, 7297);
        for (order, golden, digest) in [
            (
                RemoteControlTerminalOrder::disabled(),
                r#"{"enabled":false,"allowed_peers":[]}"#,
                "08ef67d02f3db2909fae880e954acbac94e574bfc11538caaa518e7c05c99926",
            ),
            (
                terminal(),
                r#"{"enabled":true,"login_user":"orbit","listen_ip":"10.44.0.12","allowed_peers":["10.44.0.2","10.44.0.10"]}"#,
                "7574bb97a0caf2b0817f45a20b563af694fde6e3b56ded9095e28f403b1016a8",
            ),
        ] {
            assert_eq!(serde_json::to_string(&order).unwrap(), golden);
            assert_eq!(order.digest(), digest);
            assert_eq!(order.validate(), Ok(()));
            let read: RemoteControlTerminalOrder = serde_json::from_str(golden).unwrap();
            assert_eq!(read, order);
        }
        let bare = serde_json::from_value(json!({"enabled": false}));
        assert_eq!(bare.ok(), Some(RemoteControlTerminalOrder::disabled()));
    }

    #[test]
    fn a_terminal_digest_changes_with_every_field() {
        let changed = |change: fn(&mut RemoteControlTerminalOrder)| {
            let mut order = terminal();
            change(&mut order);
            order.digest()
        };
        let digests = BTreeSet::from([
            terminal().digest(),
            changed(|order| order.enabled = false),
            changed(|order| order.login_user = Some("nick".into())),
            changed(|order| order.listen_ip = Some(Ipv4Addr::new(10, 44, 0, 13))),
            changed(|order| order.allowed_peers.truncate(1)),
        ]);
        assert_eq!(digests.len(), 5);
    }

    #[test]
    fn an_inconsistent_terminal_order_is_refused() {
        let unknown = json!({"enabled": false, "allowed_peers": [], "port": 7297});
        assert!(serde_json::from_value::<RemoteControlTerminalOrder>(unknown).is_err());
        let changes: [fn(&mut RemoteControlTerminalOrder); 9] = [
            |order| order.login_user = None,
            |order| order.login_user = Some("root".into()),
            |order| order.login_user = Some("orbit;id".into()),
            |order| order.listen_ip = None,
            |order| order.listen_ip = Some(Ipv4Addr::UNSPECIFIED),
            |order| order.allowed_peers.reverse(),
            |order| order.allowed_peers = vec![Ipv4Addr::new(10, 44, 0, 2); 2],
            // Off, and still naming an account, an address and peers.
            |order| order.enabled = false,
            |order| {
                *order = RemoteControlTerminalOrder::disabled();
                order.allowed_peers = vec![Ipv4Addr::new(10, 44, 0, 2)];
            },
        ];
        for (at, change) in changes.into_iter().enumerate() {
            let mut order = terminal();
            change(&mut order);
            assert!(order.validate().is_err(), "change {at}: {order:?}");
        }
        let nobody = RemoteControlTerminalOrder::enabled("orbit", Ipv4Addr::new(10, 44, 0, 12), []);
        assert_eq!(nobody.validate(), Ok(()));
    }

    #[test]
    fn a_peer_drop_covers_everything_unless_it_says_otherwise() {
        assert_eq!(DropPeerScope::default(), DropPeerScope::All);
        for (scope, name) in [
            (DropPeerScope::All, "all"),
            (DropPeerScope::Host, "host"),
            (DropPeerScope::Terminal, "terminal"),
        ] {
            assert_eq!(serde_json::to_value(scope).unwrap(), json!(name));
            assert_eq!(
                serde_json::from_value::<DropPeerScope>(json!(name)).unwrap(),
                scope
            );
        }
        assert!(serde_json::from_value::<DropPeerScope>(json!("Terminal")).is_err());
    }
}
