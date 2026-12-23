//! WireGuard relay contract for Orbit-owned simulators on a physical Mac.
pub use orbit_hub_operations::devices::{DevicePlatforms, DeviceScope, DeviceStatus};
use serde::{Deserialize, Serialize};

/// Reserved on the Mac's WireGuard address, outside the VM allocation range.
pub const RELAY_PORT: u16 = 3782;

/// Device fields of a Mac node.converge order. Apply these Tools in the supplied order.
/// Only the Hub's verification key leaves the Hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSetup {
    pub tools: Vec<crate::state::DesiredTool>,
    pub hub_public_key: [u8; 32],
}

/// A relay shares this set across connections and scopes. Consume only verified grants.
#[derive(Default)]
pub struct DeviceNonces(std::collections::HashMap<String, i64>);

impl DeviceNonces {
    /// Accept a signed nonce once, keeping it until the grant expires.
    pub fn consume(
        &mut self,
        claims: &crate::remote_control::NodeClaims<DeviceScope>,
        now: i64,
    ) -> bool {
        self.0.retain(|_, exp| *exp > now);
        if claims.exp <= now {
            return false;
        }
        let std::collections::hash_map::Entry::Vacant(slot) = self.0.entry(claims.jti.clone())
        else {
            return false;
        };
        slot.insert(claims.exp);
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Ios,
    Android,
}

/// The relay resolves identifiers against its own inventory and the viewer's sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceOperation {
    Inventory,
    Session {
        platform: Platform,
        device_id: String,
    },
    Action {
        session_id: String,
        action: DeviceAction,
    },
    Screenshot {
        session_id: String,
    },
    Close {
        session_id: String,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceAction {
    Tap { x: u32, y: u32 },
    Type { text: String },
    Home,
}

impl std::fmt::Debug for DeviceAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Tap { .. } => "Tap",
            Self::Type { .. } => "Type([redacted])",
            Self::Home => "Home",
        })
    }
}

impl DeviceOperation {
    /// Check current policy on every operation, including already connected sessions.
    pub fn allowed(&self, scope: DeviceScope, settings: &crate::RoleSettings) -> bool {
        settings.devices == Some(true)
            && match scope {
                DeviceScope::DevicesRead => {
                    matches!(self, Self::Inventory | Self::Screenshot { .. })
                }
                DeviceScope::DevicesOperate => true,
                DeviceScope::DevicesAgent => settings.devices_allow_agents == Some(true),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_agents_off_preserves_viewers_and_rejects_proxy_input() {
        let mut settings = crate::RoleSettings {
            devices: Some(true),
            devices_allow_agents: Some(true),
            ..Default::default()
        };
        let close = DeviceOperation::Close {
            session_id: "s".into(),
        };
        assert!(close.allowed(DeviceScope::DevicesAgent, &settings));
        settings.devices_allow_agents = Some(false);
        assert!(!close.allowed(DeviceScope::DevicesAgent, &settings));
        assert!(close.allowed(DeviceScope::DevicesOperate, &settings));
        assert!(!close.allowed(DeviceScope::DevicesRead, &settings));
        assert!(DeviceOperation::Inventory.allowed(DeviceScope::DevicesRead, &settings));
        assert!(serde_json::from_str::<DeviceOperation>(r#"{"operation":"session","platform":"ios","device_id":"d","url":"http://example.test"}"#).is_err());
    }
}
