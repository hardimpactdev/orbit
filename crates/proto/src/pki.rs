//! A node's Caddy PKI: the Fleet Root CA certificate and the node's own intermediate CA. The Hub holds the one Fleet
//! Root CA and signs each node an intermediate. It sends both certificates and the intermediate's key in the sealed
//! params of `role.add` and `node.converge`. The agent loads them into Caddy's PKI app, which issues the certificates
//! of the node's private sites, and bakes the root into the node's Instance images.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// The certificates and key a node's Caddy signs its private sites with.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePki {
    /// The Fleet Root CA certificate (PEM). Public.
    pub root: String,
    /// The node's intermediate CA certificate (PEM), signed by the root. Public.
    pub intermediate: String,
    /// The intermediate's private key (PKCS #8 PEM). Secret.
    pub key: Zeroizing<String>,
}

impl std::fmt::Debug for NodePki {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodePki")
            .field("root", &sha256_hex(self.root.as_bytes()))
            .field("intermediate", &sha256_hex(self.intermediate.as_bytes()))
            .finish_non_exhaustive()
    }
}

impl NodePki {
    /// The digest the node reports in its state and the Hub compares: SHA-256 over both certificates. A new root or
    /// a new intermediate changes it; the key belongs to the intermediate, so it needs no part.
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.root.as_bytes());
        h.update([0]);
        h.update(self.intermediate.as_bytes());
        hex(&h.finalize())
    }

    /// SHA-256 of the root certificate's PEM text: the part of an Instance image's name that changes with the root.
    pub fn root_sha256(&self) -> String {
        sha256_hex(self.root.as_bytes())
    }
}

/// A publicly trusted certificate that the Hub obtained for one private Route, and its key. Only the node that answers the
/// Route's clients gets it, in sealed params.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicCertificate {
    /// The leaf, then its issuers (PEM). Public.
    pub chain: String,
    /// The leaf's private key (PKCS #8 PEM). Secret.
    pub key: Zeroizing<String>,
}

impl std::fmt::Debug for PublicCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicCertificate")
            .field("chain", &sha256_hex(self.chain.as_bytes()))
            .finish_non_exhaustive()
    }
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pki(root: &str, intermediate: &str, key: &str) -> NodePki {
        NodePki {
            root: root.into(),
            intermediate: intermediate.into(),
            key: Zeroizing::new(key.into()),
        }
    }

    #[test]
    fn the_digest_follows_the_certificates_and_never_shows_the_key() {
        let a = pki("R", "I", "secret-key");
        assert_eq!(a.digest(), pki("R", "I", "other").digest());
        assert_ne!(a.digest(), pki("R2", "I", "secret-key").digest());
        assert_ne!(a.digest(), pki("R", "I2", "secret-key").digest());
        assert_ne!(pki("RI", "", "k").digest(), pki("R", "I", "k").digest());
        assert!(!format!("{a:?}").contains("secret-key"));
        assert_eq!(a.root_sha256(), sha256_hex(b"R"));
    }

    #[test]
    fn a_public_certificate_never_shows_its_key() {
        let certificate = PublicCertificate {
            chain: "CHAIN".into(),
            key: Zeroizing::new("secret-key".into()),
        };
        assert!(!format!("{certificate:?}").contains("secret-key"));
    }
}
