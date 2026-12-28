//! The Hub's ed25519 public key as nodes pin it. A node checks with it what the Hub signs, such as the tickets of the
//! bulk lane, without asking the Hub. It is another key than the one Remote Control tokens are signed with
//! ([`crate::remote_control`]).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// The member of `node.converge` and `role.add` params that carries the Hub's ed25519 public key, unpadded base64url.
pub const HUB_KEY_PARAM: &str = "hub_public_key";

/// The variable of the agent's environment file that pins the Hub's ed25519 public key, unpadded base64url.
pub const HUB_KEY_VAR: &str = "ORBIT_HUB_PUBLIC_KEY";

/// Writes a Hub public key as [`HUB_KEY_VAR`] and [`HUB_KEY_PARAM`] carry it.
#[must_use]
pub fn encode_hub_key(key: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

/// Reads a Hub public key as [`HUB_KEY_VAR`] and [`HUB_KEY_PARAM`] carry it.
#[must_use]
pub fn parse_hub_key(text: &str) -> Option<[u8; 32]> {
    URL_SAFE_NO_PAD.decode(text.trim()).ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hub_key_is_32_bytes_of_unpadded_base64url() {
        assert_eq!(parse_hub_key(&"A".repeat(43)), Some([0; 32]));
        let key = [0xfb; 32];
        let text = encode_hub_key(&key);
        assert_eq!(text.len(), 43);
        assert!(text.contains('-') || text.contains('_'), "{text}");
        assert_eq!(parse_hub_key(&text), Some(key));
        let padded = format!("{}=", "A".repeat(43));
        let standard = text.replace('-', "+").replace('_', "/");
        for bad in [
            "",
            "AAAA",
            &"A".repeat(44),
            &"!".repeat(43),
            &padded,
            &standard,
        ] {
            assert_eq!(parse_hub_key(bad), None, "{bad}");
        }
    }
}
