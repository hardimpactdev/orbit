//! Shared rules for the apt files Orbit writes to a node.

use std::path::Path;

use sha2::{Digest, Sha256};

/// A login or password in apt's whitespace-delimited auth file.
pub fn auth_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.bytes().any(|b| b <= b' ' || b == 127)
}

/// The contents of the managed deb822 source file.
pub fn sources(
    uris: &[String],
    suites: &[String],
    components: &[String],
    architectures: &[String],
    keyring: &Path,
) -> String {
    let mut text = format!(
        "Types: deb\nURIs: {}\nSuites: {}\nComponents: {}\n",
        uris.join(" "),
        suites.join(" "),
        components.join(" "),
    );
    if !architectures.is_empty() {
        text.push_str(&format!("Architectures: {}\n", architectures.join(" ")));
    }
    text.push_str(&format!("Signed-By: {}\n", keyring.display()));
    text
}

fn hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut text = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    text
}

/// The primary key fingerprints in a binary OpenPGP keyring, as `gpg --show-keys` names them:
/// version 4 keys by SHA-1, version 6 keys by SHA-256 (RFC 9580 section 5.5.4). Ported from
/// Orbit's `App\Domain\Tools\OpenPgpPrimaryKeys::fingerprints`.
pub fn openpgp_primary_fingerprints(keyring: &[u8]) -> Vec<String> {
    let mut fingerprints = Vec::new();
    let mut offset = 0;
    while offset < keyring.len() {
        let header = keyring[offset];
        if header & 0x80 == 0 {
            return Vec::new();
        }
        let (tag, size, next) = if header & 0x40 != 0 {
            let tag = header & 0x3F;
            let Some((size, next)) = openpgp_new_length(keyring, offset + 1) else {
                return Vec::new();
            };
            (tag, size, next)
        } else {
            let tag = (header >> 2) & 0x0F;
            let len_bytes = match header & 0x03 {
                0 => 1,
                1 => 2,
                2 => 4,
                _ => return Vec::new(),
            };
            let start = offset + 1;
            if start + len_bytes > keyring.len() {
                return Vec::new();
            }
            let size = keyring[start..start + len_bytes]
                .iter()
                .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            (tag, size, start + len_bytes)
        };
        let Some(end) = next.checked_add(size) else {
            return Vec::new();
        };
        if end > keyring.len() {
            return Vec::new();
        }
        let body = &keyring[next..end];
        offset = end;
        if tag != 6 {
            continue;
        }
        let version = body.first().copied().unwrap_or(0);
        let fp = match version {
            4 => {
                let Ok(len) = u16::try_from(size) else {
                    return Vec::new();
                };
                let mut h = sha1_smol::Sha1::new();
                h.update(&[0x99]);
                h.update(&len.to_be_bytes());
                h.update(body);
                hex_upper(&h.digest().bytes())
            }
            6 => {
                let Ok(len) = u32::try_from(size) else {
                    return Vec::new();
                };
                let mut h = Sha256::new();
                h.update([0x9B]);
                h.update(len.to_be_bytes());
                h.update(body);
                hex_upper(&h.finalize())
            }
            _ => return Vec::new(),
        };
        fingerprints.push(fp);
    }
    fingerprints
}

fn openpgp_new_length(keyring: &[u8], offset: usize) -> Option<(usize, usize)> {
    let &first = keyring.get(offset)?;
    match first {
        0..=191 => Some((usize::from(first), offset + 1)),
        192..=223 => {
            let &second = keyring.get(offset + 1)?;
            Some((
                ((usize::from(first) - 192) << 8) + usize::from(second) + 192,
                offset + 2,
            ))
        }
        255 => {
            let bytes: [u8; 4] = keyring.get(offset + 1..offset + 5)?.try_into().ok()?;
            Some((usize::try_from(u32::from_be_bytes(bytes)).ok()?, offset + 5))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_primary_fingerprints_for_binary_v4_and_v6_keys() {
        let v4 = [0x98, 3, 4, 1, 2];
        let v6 = [0xc6, 3, 6, 1, 2];
        assert_eq!(
            openpgp_primary_fingerprints(&v4),
            ["E3F3A14983AEEF9991FC600ACD09311A905C9071"]
        );
        assert_eq!(
            openpgp_primary_fingerprints(&v6),
            ["C05A7C3CABCFCB4F3C13D6636A2552BC28BFFA6E9200CB4F6715651E87689E29"]
        );
        assert!(openpgp_primary_fingerprints(&v4[..4]).is_empty());
    }
}
