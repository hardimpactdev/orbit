//! The standalone private DNS server (`orbit-dns`) build the Gateway hands the `dns` role owner.
//!
//! The Gateway sends a [`DnsBinaryPin`] in `node.converge` params as `dns` when the node holds the `dns` role. The
//! `url` is a short-lived download grant for the Gateway's own agent-asset route, bound to the node; the agent
//! verifies the download against `sha256` before it stages the binary. The Gateway never hands out GitHub
//! credentials: it downloads and verifies the published build itself.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The release binary name, as CI publishes it: `orbit-dns-<commit>-linux-x86_64`.
pub const BINARY: &str = "orbit-dns";

/// One verified `orbit-dns` build and the grant to download it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DnsBinaryPin {
    /// The main commit the binary was built from (`orbit-dns --version` prints it).
    pub commit: String,
    /// SHA-256 of the binary.
    pub sha256: String,
    /// Short-lived HTTPS download URL; never persisted or logged.
    pub url: String,
}

impl fmt::Debug for DnsBinaryPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DnsBinaryPin")
            .field("commit", &self.commit)
            .field("sha256", &self.sha256)
            .field("url", &"<redacted>")
            .finish()
    }
}

impl DnsBinaryPin {
    /// Checks the commit, digest and URL.
    ///
    /// # Errors
    ///
    /// Returns a message that never echoes the URL.
    pub fn validate(&self) -> Result<(), String> {
        if !crate::station::is_valid_commit(&self.commit) {
            return Err("dns.commit must be a 40-character lowercase hex commit".into());
        }
        if !crate::station::is_valid_sha256(&self.sha256) {
            return Err("dns.sha256 must be a 64-character lowercase hex digest".into());
        }
        crate::station::validate_url(&self.url)
            .map_err(|message| message.replacen("station.url", "dns.url", 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin() -> DnsBinaryPin {
        DnsBinaryPin {
            commit: "a".repeat(40),
            sha256: "b".repeat(64),
            url: "https://gateway.orbit/api/v1/gateway/agent-assets/x/download?binary=orbit-dns"
                .into(),
        }
    }

    #[test]
    fn dns_binary_pins_validate_and_redact_the_url() {
        assert_eq!(pin().validate(), Ok(()));
        assert!(!format!("{:?}", pin()).contains("gateway.orbit"));
        for broken in [
            DnsBinaryPin {
                commit: "A".repeat(40),
                ..pin()
            },
            DnsBinaryPin {
                sha256: "b".repeat(63),
                ..pin()
            },
            DnsBinaryPin {
                url: "http://gateway.orbit/x".into(),
                ..pin()
            },
        ] {
            let error = broken.validate().unwrap_err();
            assert!(error.starts_with("dns."), "{error}");
        }
        let json = serde_json::to_value(pin()).unwrap();
        assert_eq!(serde_json::from_value::<DnsBinaryPin>(json).unwrap(), pin());
    }
}
