//! WireGuard keys in pure Rust: a new private key from the kernel's CSPRNG (`getrandom(2)`), its Curve25519 public
//! key, and the base64 form `wg genkey` and `wg pubkey` print. No `wg` runs.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use curve25519_dalek::MontgomeryPoint;
use zeroize::Zeroizing;

use super::kernel::Key;

/// A new private key, clamped as `wg genkey` clamps it.
pub fn generate() -> std::io::Result<Zeroizing<Key>> {
    let mut key = Zeroizing::new([0u8; 32]);
    let mut filled = 0;
    while filled < key.len() {
        match rustix::rand::getrandom(&mut key[filled..], rustix::rand::GetRandomFlags::empty()) {
            Ok(n) => filled += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    clamp(&mut key);
    Ok(key)
}

fn clamp(key: &mut Key) {
    key[0] &= 248;
    key[31] = (key[31] & 127) | 64;
}

/// The public key of a private key (X25519 with the base point).
pub fn public(private: &Key) -> Key {
    MontgomeryPoint::mul_base_clamped(*private).to_bytes()
}

/// A key as `wg` prints it: 44 characters of standard base64.
pub fn encode(key: &Key) -> String {
    STANDARD.encode(key)
}

/// A key from its base64 form, or `None` unless it is exactly 32 bytes.
pub fn decode(text: &str) -> Option<Zeroizing<Key>> {
    let bytes = Zeroizing::new(STANDARD.decode(text.trim()).ok()?);
    let mut key = Zeroizing::new([0u8; 32]);
    if bytes.len() != key.len() {
        return None;
    }
    key.copy_from_slice(&bytes);
    Some(key)
}

/// A public key from its base64 form.
pub fn decode_public(text: &str) -> Option<Key> {
    decode(text).map(|key| *key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Key {
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn the_public_key_follows_rfc_7748() {
        // RFC 7748 section 6.1: Alice's and Bob's key pairs.
        let alice = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        assert_eq!(
            public(&alice),
            hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
        );
        let bob = hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        assert_eq!(
            public(&bob),
            hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
        );
    }

    #[test]
    fn new_keys_are_clamped_distinct_and_round_trip_through_base64() {
        let a = generate().unwrap();
        let b = generate().unwrap();
        assert_ne!(*a, *b);
        assert_eq!(a[0] & 7, 0);
        assert_eq!(a[31] & 0xc0, 0x40);
        let text = encode(&a);
        assert_eq!(text.len(), 44);
        assert!(super::super::host::is_key(&text));
        assert_eq!(*decode(&text).unwrap(), *a);
        assert!(decode("AAAA").is_none());
        assert!(decode("not base64!").is_none());
    }
}
