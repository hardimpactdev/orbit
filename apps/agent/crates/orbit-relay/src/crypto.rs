//! Signing, verification and sealed output.
use crate::machine::{OrderPayload, MAX_EXPIRY_AHEAD_MS, MAX_ORDER_BYTES};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
#[path = "seal.rs"]
pub mod seal;
/// The Gateway's public keys that this Node pins: one, or two during a rotation.
#[derive(Debug, Clone)]
pub struct PinnedKeys(Vec<VerifyingKey>);

/// Why the pinned key file is unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PinnedKeysError {
    /// The file holds no key.
    #[error("no pinned Gateway key")]
    Empty,
    /// The file holds more than two keys.
    #[error("more than two pinned Gateway keys")]
    TooMany,
    /// A line is not a base64 Ed25519 public key.
    #[error("line {line} is not a base64 Ed25519 public key")]
    BadKey {
        /// The 1-based line.
        line: usize,
    },
}

impl PinnedKeys {
    /// Parses `/etc/orbit/executor/gateway.pub`: one base64 public key per line, at most two.
    ///
    /// # Errors
    ///
    /// Returns [`PinnedKeysError`] when the file holds no key, more than two, or a line that is not a valid
    /// Ed25519 public key.
    pub fn parse(text: &str) -> Result<Self, PinnedKeysError> {
        let mut keys = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = || PinnedKeysError::BadKey { line: index + 1 };
            let bytes: [u8; 32] = STANDARD
                .decode(line)
                .map_err(|_| bad())?
                .try_into()
                .map_err(|_| bad())?;
            keys.push(VerifyingKey::from_bytes(&bytes).map_err(|_| bad())?);
        }
        match keys.len() {
            0 => Err(PinnedKeysError::Empty),
            1 | 2 => Ok(Self(keys)),
            _ => Err(PinnedKeysError::TooMany),
        }
    }

    fn verify(&self, payload: &[u8], signature: &Signature) -> bool {
        self.0
            .iter()
            .any(|key| key.verify_strict(payload, signature).is_ok())
    }
}

/// Stateless signed-order failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[expect(
    clippy::exhaustive_enums,
    reason = "Executor maps each refusal to a stable code"
)]
pub enum VerifyError {
    /// The order is larger than 4 KB.
    #[error("order is larger than {MAX_ORDER_BYTES} bytes")]
    TooLarge,
    /// The order is not `base64(payload).base64(signature)`.
    #[error("order is not base64(payload).base64(signature)")]
    Malformed,
    /// No pinned key verifies the signature.
    #[error("bad signature")]
    BadSignature,
    /// The signed payload is not the order's JSON shape.
    #[error("payload does not match the order shape")]
    BadPayload,
    /// The order has expired.
    #[error("order expired")]
    Expired,
    /// The expiry is more than 10 s ahead of the Node's clock.
    #[error("expiry too far ahead")]
    ExpiryTooFar,
}
/// Verifies the signature over the original bytes before parsing the payload.
/// # Errors
/// Returns the first wire, signature or shape error.
pub fn verify_signature(wire: &[u8], keys: &PinnedKeys) -> Result<OrderPayload, VerifyError> {
    if wire.len() > MAX_ORDER_BYTES {
        return Err(VerifyError::TooLarge);
    }
    let text = std::str::from_utf8(wire).map_err(|_| VerifyError::Malformed)?;
    let (payload_b64, signature_b64) = text
        .trim_end()
        .split_once('.')
        .ok_or(VerifyError::Malformed)?;
    let payload = STANDARD
        .decode(payload_b64)
        .map_err(|_| VerifyError::Malformed)?;
    let signature: [u8; 64] = STANDARD
        .decode(signature_b64)
        .map_err(|_| VerifyError::Malformed)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    if !keys.verify(&payload, &Signature::from_bytes(&signature)) {
        return Err(VerifyError::BadSignature);
    }

    serde_json::from_slice(&payload).map_err(|_| VerifyError::BadPayload)
}
/// Checks the signed expiry against the receiving clock.
/// # Errors
/// Rejects expired orders and expiries beyond the allowed window.
pub fn verify_expiry(expires_ms: u64, now_ms: u64) -> Result<(), VerifyError> {
    if expires_ms <= now_ms {
        return Err(VerifyError::Expired);
    }
    if expires_ms - now_ms > MAX_EXPIRY_AHEAD_MS {
        return Err(VerifyError::ExpiryTooFar);
    }
    Ok(())
}

/// Gateway signing key.
#[derive(Debug)]
pub struct OrderSigner(ed25519_dalek::SigningKey);
/// Base64 payload and detached signature joined by a dot.
pub struct SignedOrder(pub String);

impl std::fmt::Debug for SignedOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedOrder").finish_non_exhaustive()
    }
}
/// Why an order could not be signed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SignError {
    /// JSON encoding failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Wire exceeds the executor limit.
    #[error("order exceeds {MAX_ORDER_BYTES} bytes")]
    TooLarge,
}
impl OrderSigner {
    /// Loads the Gateway's Ed25519 seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self(ed25519_dalek::SigningKey::from_bytes(seed))
    }
    /// Signs an order for the machine bus.
    /// # Errors
    /// Returns an encoding error or a size refusal.
    pub fn sign(&self, order: &OrderPayload) -> Result<SignedOrder, SignError> {
        self.sign_bytes(&serde_json::to_vec(order)?)
    }

    /// Signs an already encoded payload, retaining JSON key order and escapes.
    /// # Errors
    /// Returns an error for an invalid payload or an oversized wire order.
    pub fn sign_encoded(&self, payload: &[u8]) -> Result<SignedOrder, SignError> {
        if payload.len() > MAX_ORDER_BYTES {
            return Err(SignError::TooLarge);
        }
        serde_json::from_slice::<OrderPayload>(payload)?;
        self.sign_bytes(payload)
    }

    fn sign_bytes(&self, bytes: &[u8]) -> Result<SignedOrder, SignError> {
        use ed25519_dalek::Signer as _;
        let signature = self.0.sign(bytes);
        let wire = format!(
            "{}.{}",
            STANDARD.encode(bytes),
            STANDARD.encode(signature.to_bytes())
        );
        if wire.len() > MAX_ORDER_BYTES {
            return Err(SignError::TooLarge);
        }
        Ok(SignedOrder(wire))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verifies_gateway_bytes_and_reencodes_the_same_payload() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contract/fixtures/executor-order.json"
        ))
        .expect("fixture");
        let keys =
            PinnedKeys::parse(fixture["public_key"].as_str().expect("public key")).expect("key");
        let wire = fixture["wire"].as_str().expect("wire");
        let payload = verify_signature(wire.as_bytes(), &keys).expect("signature");
        verify_expiry(
            payload.expires_ms,
            fixture["now_ms"].as_u64().expect("clock"),
        )
        .expect("time");
        let signed = OrderSigner::from_seed(&[7; 32])
            .sign(&payload)
            .expect("order");
        assert_eq!(
            signed.0.split_once('.').expect("signed").0,
            wire.split_once('.').expect("signed").0
        );
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key();
        let pinned = PinnedKeys::parse(&STANDARD.encode(key.as_bytes())).expect("key");
        verify_signature(signed.0.as_bytes(), &pinned).expect("signature");
    }
    #[test]
    fn signs_the_exact_gateway_encoding_of_nested_input() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contract/fixtures/executor-instance-work-read.json"
        ))
        .expect("fixture");
        let wire = fixture["wire"].as_str().expect("signed order");
        let original = wire.split_once('.').expect("signature").0;
        let bytes = STANDARD.decode(original).expect("payload");
        let signed = OrderSigner::from_seed(&[7; 32])
            .sign_encoded(&bytes)
            .expect("order");
        assert_eq!(signed.0.split_once('.').expect("signature").0, original);
    }
}
