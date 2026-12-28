//! The builds of Orbit's own servers that the Hub hands the node that runs them: private DNS (`orbit-dns`) and the message
//! bus (`orbit-bus`).
//!
//! The Hub sends a [`BinaryPin`] in the `role.add` and `node.converge` params of the role's holder. Its `url` is a
//! short-lived download grant for the Hub's own agent-asset route, bound to the node. The agent checks the download against
//! `sha256` before it stages the binary. The Hub never hands out GitHub credentials: it downloads and verifies the
//! published build itself.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The private DNS server's release binary, as CI publishes it: `orbit-dns-<commit>-linux-x86_64`.
pub const DNS: &str = "orbit-dns";
/// The message bus's release binary: `orbit-bus-<commit>-linux-x86_64`.
pub const BUS: &str = "orbit-bus";

/// One of Orbit's own servers. One Linux node runs each: the holder of its role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Server {
    Dns,
    Bus,
}

impl Server {
    /// The release binary.
    #[must_use]
    pub const fn binary(self) -> &'static str {
        match self {
            Self::Dns => DNS,
            Self::Bus => BUS,
        }
    }

    /// The role whose holder runs it.
    #[must_use]
    pub const fn role(self) -> &'static str {
        match self {
            Self::Dns => "dns",
            Self::Bus => crate::BUS_ROLE,
        }
    }
}

/// One verified build and the grant to download it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinaryPin {
    /// The main commit the binary was built from (`<binary> --version` prints it).
    pub commit: String,
    /// SHA-256 of the binary.
    pub sha256: String,
    /// Short-lived HTTPS download URL; never persisted or logged.
    pub url: String,
}

impl fmt::Debug for BinaryPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinaryPin")
            .field("commit", &self.commit)
            .field("sha256", &self.sha256)
            .field("url", &"<redacted>")
            .finish()
    }
}

impl BinaryPin {
    /// Checks the commit, digest and URL.
    ///
    /// # Errors
    ///
    /// Returns a message that never echoes the URL.
    pub fn validate(&self) -> Result<(), String> {
        if !crate::conn_server::is_valid_commit(&self.commit) {
            return Err("commit must be a 40-character lowercase hex commit".into());
        }
        if !crate::conn_server::is_valid_sha256(&self.sha256) {
            return Err("sha256 must be a 64-character lowercase hex digest".into());
        }
        crate::conn_server::validate_url(&self.url)
            .map_err(|message| message.replacen("conn_server.url", "url", 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin() -> BinaryPin {
        BinaryPin {
            commit: "a".repeat(40),
            sha256: "b".repeat(64),
            url: "https://hub.orbit/api/v1/hub/agent-assets/x/download?binary=orbit-dns".into(),
        }
    }

    #[test]
    fn a_pin_is_checked_and_its_url_redacted() {
        assert_eq!(pin().validate(), Ok(()));
        assert!(!format!("{:?}", pin()).contains("hub.orbit"));
        for (field, broken) in [
            (
                "commit",
                BinaryPin {
                    commit: "A".repeat(40),
                    ..pin()
                },
            ),
            (
                "sha256",
                BinaryPin {
                    sha256: "b".repeat(63),
                    ..pin()
                },
            ),
            (
                "url",
                BinaryPin {
                    url: "http://hub.orbit/x".into(),
                    ..pin()
                },
            ),
        ] {
            let error = broken.validate().unwrap_err();
            assert!(error.starts_with(field), "{error}");
        }
        let json = serde_json::to_value(pin()).unwrap();
        assert_eq!(serde_json::from_value::<BinaryPin>(json).unwrap(), pin());
    }
}
