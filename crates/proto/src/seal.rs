//! Text sealed to a node's X25519 key, for what passes through somebody who must not read it: the ticket one node gives
//! another through the Hub, and a session token its node hands to one reader. It is a libsodium sealed box.
//!
//! The node makes its key pair the first time its agent starts and keeps the secret half. Its state carries the public half,
//! which the Hub records once.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crypto_box::aead::OsRng;
use crypto_box::{PublicKey, SecretKey};
use zeroize::Zeroizing;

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

    /// Opens a box [`seal`] made for this key's public half, such as a token an agent sealed to a key the Hub named in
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_key_survives_its_bytes() {
        let key = SealKey::generate();
        let again = SealKey::from_bytes(key.to_bytes());
        assert_eq!(key.public(), again.public());
        let sealed = seal(&key.public(), b"text").unwrap();
        assert_eq!(again.open_sealed(&sealed).unwrap(), b"text");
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
            let sealed = STANDARD.encode(forged);
            assert_eq!(
                key.open_sealed(&sealed),
                Err(SealError::Refused),
                "{point:?}"
            );
        }
    }
}
