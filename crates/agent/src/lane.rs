//! The Hub's public key this node pinned: what its end of the bulk lane trusts. The agent reads it from its environment
//! file at start, or pins the one the first configuring order brings.

use std::sync::{Arc, RwLock};

use orbit_proto::ActionError;
use orbit_proto::bulk::{encode_hub_key, parse_hub_key};

/// The Hub's ed25519 public key this node pinned at its enrollment, or at the first converge after. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct HubKey(Arc<RwLock<Option<[u8; 32]>>>);

impl HubKey {
    #[must_use]
    pub fn new(key: Option<[u8; 32]>) -> Self {
        Self(Arc::new(RwLock::new(key)))
    }

    #[must_use]
    pub fn get(&self) -> Option<[u8; 32]> {
        *self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The pinned key as the agent reports it, unpadded base64url.
    #[must_use]
    pub fn text(&self) -> Option<String> {
        self.get().as_ref().map(encode_hub_key)
    }

    /// Pins `text`, an unpadded base64url key, through `save` when this node has none yet. The pinned key stays; `false`
    /// says it was there already.
    ///
    /// # Errors
    /// `hub_key.invalid` for a malformed key, `hub_key.mismatch` for another key than the pinned one: only a new
    /// enrollment replaces it. An error from `save` pins nothing.
    pub fn pin(
        &self,
        text: &str,
        save: impl FnOnce(&str) -> Result<(), ActionError>,
    ) -> Result<bool, ActionError> {
        let key = parse_hub_key(text).ok_or_else(|| {
            ActionError::coded("hub_key.invalid", "the Hub's public key is malformed")
        })?;
        let mut pinned = self.0.write().unwrap_or_else(|e| e.into_inner());
        match *pinned {
            Some(held) if held == key => Ok(false),
            Some(_) => Err(mismatch()),
            None => {
                save(&encode_hub_key(&key))?;
                *pinned = Some(key);
                Ok(true)
            }
        }
    }
}

/// The refusal of a Hub key other than the pinned one.
#[must_use]
pub fn mismatch() -> ActionError {
    ActionError::coded(
        "hub_key.mismatch",
        "the order names another Hub key than the one this node pinned",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_pins_the_first_hub_key_and_refuses_another() {
        let key = HubKey::default();
        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        let error = key
            .pin("short", |_| panic!("a malformed key is not saved"))
            .unwrap_err();
        assert_eq!(error.code(), "hub_key.invalid");
        // A key that was not saved is not pinned either.
        assert!(key.pin(&one, |_| Err("disk full".into())).is_err());
        assert_eq!((key.get(), key.text()), (None, None));

        // What reports the key shares the pin.
        let reporter = key.clone();
        let saved = |text: &str| {
            assert_eq!(text, one);
            Ok(())
        };
        assert_eq!(key.pin(&format!("{one}\n"), saved), Ok(true));
        assert_eq!(key.pin(&one, |_| panic!("it is saved")), Ok(false));
        let error = key
            .pin(&two, |_| panic!("another key is not saved"))
            .unwrap_err();
        assert_eq!(error.code(), "hub_key.mismatch");
        assert_eq!(key.get(), Some([0; 32]));
        assert_eq!(reporter.text(), Some(one));
    }
}
