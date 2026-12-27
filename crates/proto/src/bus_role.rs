//! What the Hub sends the node that runs the message bus (`orbit-bus`), as `bus` in its `role.add` and `node.converge` params.

use std::fmt;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::server_binary::BinaryPin;

/// The private key of the bus server. Nothing prints it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Key(pub String);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// The config file of the bus server. It has the fields `orbit_bus::Config` reads.
///
/// Each order brings a new certificate. The node keeps the one it has while that one is under the same root, for the same
/// address, and good for 30 more days: a change restarts the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// The server's certificate under the Fleet Root CA, PEM.
    pub certificate: String,
    /// Its PKCS #8 key, PEM.
    pub key: Key,
    /// The Fleet Root CA certificate, PEM.
    pub root: String,
    /// The UDP address to listen on: the node's own in the fleet's network.
    pub listen: SocketAddr,
}

/// The `bus` role's part of an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusRole {
    /// The build to run. Without one the node keeps the build it has, and refuses the role when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<BinaryPin>,
    /// Its config.
    pub server: Server,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_no_key() {
        let role = BusRole {
            release: None,
            server: Server {
                certificate: "public".into(),
                key: Key("hunter2".into()),
                root: "root".into(),
                listen: "10.6.0.1:4470".parse().unwrap(),
            },
        };
        assert!(!format!("{role:?}").contains("hunter2"));
        let wire = serde_json::to_value(&role).unwrap();
        assert_eq!(wire["server"]["key"], "hunter2");
        assert_eq!(serde_json::from_value::<BusRole>(wire).unwrap(), role);
    }
}
