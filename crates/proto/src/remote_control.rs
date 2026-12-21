//! Remote Control connect tokens: the short-lived, single-use proof that the Hub approved one viewer connection to a
//! macOS Instance's screen and input.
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

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The only claims version this verifier reads.
pub const VERSION: u8 = 1;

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
            Self::Expired => "remote control token expired",
        })
    }
}

impl std::error::Error for Rejection {}

/// Encodes signed claims as a token: `body.signature`. `sign` signs the body's ASCII bytes and returns the 64-byte
/// ed25519 signature. The Hub signs; this crate holds no private key.
pub fn encode(claims: &Claims, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> String {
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
    if value.get("v").and_then(Value::as_u64) != Some(u64::from(VERSION)) {
        return Err(Rejection::UnknownVersion);
    }
    if serde_json::from_value::<Scope>(value.get("scope").cloned().unwrap_or(Value::Null)).is_err()
    {
        return Err(Rejection::UnknownScope);
    }
    let claims: Claims = serde_json::from_value(value).map_err(|_| Rejection::Malformed)?;
    if claims.instance_id != instance_id {
        return Err(Rejection::WrongInstance);
    }
    if now > claims.exp.saturating_add(CLOCK_SKEW_SECS) {
        return Err(Rejection::Expired);
    }
    Ok(claims)
}

/// The guest port Remote Control listens on. Technician forwards the Instance's reserved Remote Control host port to it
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
                Err(Rejection::Malformed),
                "{bad}"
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
}
