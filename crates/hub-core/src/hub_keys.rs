//! The key the Hub signs Remote Control tokens and device orders with ([`crate::remote_control`]).
//!
//! It is derived from the seed in `ORBIT_NATS_SEED`, which keeps the name it had when it also made the keys of a broker.
//! Every node holds the public half, so neither the seed nor how the key comes from it may change.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac as _};
use sha2::Sha256;
use zeroize::Zeroizing;

/// The Hub's derived keys.
pub struct Keys {
    pub(crate) remote_control: ed25519_dalek::SigningKey,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Keys")
    }
}

impl Keys {
    /// The keys from `base64:` and 32 random bytes, made like `APP_KEY`.
    ///
    /// # Errors
    /// The seed is something else.
    pub fn from_seed(seed: &str) -> anyhow::Result<Self> {
        let raw = seed
            .strip_prefix("base64:")
            .and_then(|text| STANDARD.decode(text).ok())
            .map(Zeroizing::new)
            .filter(|raw| raw.len() == 32)
            .ok_or_else(|| anyhow::anyhow!("ORBIT_NATS_SEED must be base64: and 32 bytes"))?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&raw).expect("HMAC takes any key length");
        mac.update(crate::remote_control::KEY_LABEL.as_bytes());
        let key = Zeroizing::new(<[u8; 32]>::from(mac.finalize().into_bytes()));
        Ok(Self {
            remote_control: ed25519_dalek::SigningKey::from_bytes(&key),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The nodes hold the public half of this very key: another one would lock everybody out of Remote Control.
    #[test]
    fn the_key_the_nodes_know_never_changes() {
        let keys = Keys::from_seed("base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=").unwrap();
        let key = data_encoding::HEXLOWER.encode(&keys.remote_control.to_bytes());
        assert_eq!(
            key,
            "3f5d0e996022e7967531852d6b7b6de217accd92a986eccf279da49f70f15a02"
        );
        for bad in [
            "",
            "base64:AAEC",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ] {
            assert!(Keys::from_seed(bad).is_err(), "{bad}");
        }
    }
}
